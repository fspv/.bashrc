//! Filesystem operations that report which path failed, and say in their name how
//! they differ from their `std::fs` counterparts.

use std::collections::HashMap;
use std::fs::{self, Metadata};
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};

use crate::abs_path::AbsPath;
use crate::rel_path::{RelPath, RelPathBuf};
use crate::{Error, Result};

/// Attaches the operation and path to an [`std::io::Error`], which on its own
/// says only what went wrong and never where.
trait PathContext<T> {
    fn add_path(self, operation: &'static str, path: &AbsPath) -> Result<T>;
}

impl<T> PathContext<T> for std::io::Result<T> {
    fn add_path(self, operation: &'static str, path: &AbsPath) -> Result<T> {
        self.map_err(|source| Error::File {
            operation,
            path: path.as_path().to_path_buf(),
            source,
        })
    }
}

/// # Errors
/// Returns [`Error::File`] if the path cannot be read.
pub fn read_metadata_without_following_symlinks(path: &AbsPath) -> Result<Metadata> {
    fs::symlink_metadata(path).add_path("stat", path)
}

/// The names directly inside `path`, in the order the filesystem reports them.
///
/// # Errors
/// Returns [`Error::File`] if the directory cannot be read.
pub fn list_directory(path: &AbsPath) -> Result<Vec<RelPathBuf>> {
    let mut names = Vec::new();
    for entry in fs::read_dir(path).add_path("list", path)? {
        let name = entry.add_path("list", path)?.file_name();
        names.push(RelPath::new(&name)?.to_buf());
    }
    Ok(names)
}

/// Everything at any depth below `root` that is not a directory, as paths relative
/// to `root`.
///
/// # Errors
/// Returns [`Error::File`] if a directory cannot be read.
pub fn list_files_below(root: &AbsPath) -> Result<Vec<RelPathBuf>> {
    let tree = TreeListing::read(root)?;
    Ok(tree
        .directories_by_depth
        .into_iter()
        .flatten()
        .flat_map(|directory| directory.files)
        .collect())
}

/// What one directory of a tree holds. Every path is relative to the root of the
/// tree.
struct TreeDirectory {
    /// Empty for the root itself.
    path: RelPathBuf,
    subdirectories: Vec<RelPathBuf>,
    /// Everything else directly inside: files, and symlinks whatever they point at.
    files: Vec<RelPathBuf>,
}

impl TreeDirectory {
    /// Lists the directory at `path` below `root`.
    fn read(root: &AbsPath, path: &RelPath) -> Result<Self> {
        let location = root.join(path);
        let mut subdirectories = Vec::new();
        let mut files = Vec::new();
        for entry in fs::read_dir(&location).add_path("list", &location)? {
            let entry = entry.add_path("list", &location)?;
            let entry_path = path.join(RelPath::new(&entry.file_name())?);
            if entry.file_type().add_path("list", &location)?.is_dir() {
                subdirectories.push(entry_path);
            } else {
                files.push(entry_path);
            }
        }
        Ok(Self {
            path: path.to_buf(),
            subdirectories,
            files,
        })
    }
}

/// Every directory of a tree, the root included.
struct TreeListing {
    /// The directories grouped by how many levels below the root they are,
    /// starting with the group that holds the root alone.
    directories_by_depth: Vec<Vec<TreeDirectory>>,
}

impl TreeListing {
    /// Reads every directory at and below `root`, several at a time, and returns
    /// once all of them have been read to the end.
    fn read(root: &AbsPath) -> Result<Self> {
        let mut directories_by_depth = Vec::new();
        let mut paths_at_this_depth = vec![crate::rel_path!("").to_buf()];
        while !paths_at_this_depth.is_empty() {
            let directories =
                try_map_concurrently(&paths_at_this_depth, |path| TreeDirectory::read(root, path))?;
            paths_at_this_depth = directories
                .iter()
                .flat_map(|directory| directory.subdirectories.clone())
                .collect();
            directories_by_depth.push(directories);
        }
        Ok(Self {
            directories_by_depth,
        })
    }

    /// Every directory, each one after the directory it is in.
    fn directories(&self) -> Vec<&TreeDirectory> {
        self.directories_by_depth.iter().flatten().collect()
    }
}

/// Calls `action` on every item and returns what the calls returned, in the order
/// of `items`. Up to 32 calls run at the same time, on as many threads.
///
/// Once a call fails no further call is started, and the failure of one such call
/// is returned instead of the results. A panic in `action` reaches the caller.
fn try_map_concurrently<Item: Sync, Output: Send>(
    items: &[Item],
    action: impl Fn(&Item) -> Result<Output> + Sync,
) -> Result<Vec<Output>> {
    let worker_count = 32.min(items.len());
    let next_index = AtomicUsize::new(0);
    let take_items_until_none_is_left = || {
        let mut outputs_by_index = Vec::new();
        loop {
            let index = next_index.fetch_add(1, Ordering::Relaxed);
            let Some(item) = items.get(index) else {
                return Ok(outputs_by_index);
            };
            match action(item) {
                Ok(output) => outputs_by_index.push((index, output)),
                Err(error) => {
                    next_index.store(items.len(), Ordering::Relaxed);
                    return Err(error);
                }
            }
        }
    };
    let mut outputs_by_index = thread::scope(|scope| -> Result<Vec<(usize, Output)>> {
        let workers: Vec<_> = (0..worker_count)
            .map(|_| scope.spawn(take_items_until_none_is_left))
            .collect();
        let mut outputs_by_index = Vec::new();
        for worker in workers {
            match worker.join() {
                Ok(outputs_of_worker) => outputs_by_index.append(&mut outputs_of_worker?),
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
        Ok(outputs_by_index)
    })?;
    outputs_by_index.sort_unstable_by_key(|(index, _)| *index);
    Ok(outputs_by_index
        .into_iter()
        .map(|(_, output)| output)
        .collect())
}

/// # Errors
/// Returns [`Error::File`] if the file cannot be read.
pub fn read_file_bytes(path: &AbsPath) -> Result<Vec<u8>> {
    fs::read(path).add_path("read", path)
}

/// # Errors
/// Returns [`Error::File`] if the file cannot be read or is not utf-8.
pub fn read_file_text(path: &AbsPath) -> Result<String> {
    fs::read_to_string(path).add_path("read", path)
}

/// # Errors
/// Returns [`Error::File`] if the file or its parent directories cannot be written.
pub fn write_file_creating_parents(path: &AbsPath, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        create_directory_and_parents(parent)?;
    }
    fs::write(path, contents).add_path("write", path)
}

/// Creates `path` with `contents` only if nothing is there yet.
///
/// The check and the creation are one atomic step, so two contenders cannot
/// both succeed. Returns whether the file was created.
///
/// # Errors
/// Returns [`Error::File`] if the file cannot be created or written.
pub fn write_file_if_absent(path: &AbsPath, contents: &[u8]) -> Result<bool> {
    match fs::File::create_new(path) {
        Ok(mut file) => {
            file.write_all(contents).add_path("write", path)?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(source) => Err(Error::File {
            operation: "create",
            path: path.as_path().to_path_buf(),
            source,
        }),
    }
}

/// Succeeds if the directory is already there.
///
/// # Errors
/// Returns [`Error::File`] if the directory cannot be created.
pub fn create_directory_and_parents(path: &AbsPath) -> Result<()> {
    fs::create_dir_all(path).add_path("create", path)
}

/// Removes `path` and everything below it: first the files, several directories
/// at a time, then the emptied directories from the deepest up.
///
/// The tree is listed in full before anything is removed, because removing
/// entries from a directory that is still being read makes a network filesystem
/// skip some of the rest.
///
/// # Errors
/// Returns [`Error::File`] if the directory exists but cannot be removed.
pub fn remove_directory_if_present(path: &AbsPath) -> Result<()> {
    if !path.as_path().is_dir() {
        return Ok(());
    }
    let tree = TreeListing::read(path)?;
    try_map_concurrently(&tree.directories(), |directory| {
        for file in &directory.files {
            let file_path = path.join(file);
            fs::remove_file(&file_path).add_path("remove", &file_path)?;
        }
        Ok(())
    })?;
    for directories_at_one_depth in tree.directories_by_depth.iter().rev() {
        try_map_concurrently(directories_at_one_depth, |directory| {
            let directory_path = path.join(&directory.path);
            fs::remove_dir(&directory_path).add_path("remove", &directory_path)
        })?;
    }
    Ok(())
}

/// # Errors
/// Returns [`Error::File`] if the path exists but cannot be removed.
pub fn remove_file_or_directory_if_present(path: &AbsPath) -> Result<()> {
    if path.as_path().is_dir() {
        return remove_directory_if_present(path);
    }
    if fs::symlink_metadata(path).is_ok() {
        return fs::remove_file(path).add_path("remove", path);
    }
    Ok(())
}

/// # Errors
/// Returns [`Error::File`] if the rename fails.
pub fn rename(from: &AbsPath, to: &AbsPath) -> Result<()> {
    fs::rename(from, to).add_path("rename", from)
}

/// Copies contents, permissions and modification time, so a later comparison can
/// tell that the two are the same file.
///
/// # Errors
/// Returns [`Error::File`] if the copy fails.
pub fn copy_file_preserving_modification_time(
    source: &AbsPath,
    destination: &AbsPath,
) -> Result<()> {
    fs::copy(source, destination).add_path("copy", source)?;
    let metadata = read_metadata_without_following_symlinks(source)?;
    set_modification_time(
        destination,
        Signature::of(&metadata).modified,
        AtFlags::empty(),
    )
}

fn set_modification_time(path: &AbsPath, modified: Timestamp, flags: AtFlags) -> Result<()> {
    let time = Timespec {
        tv_sec: modified.seconds,
        tv_nsec: modified.nanoseconds,
    };
    let times = Timestamps {
        last_access: time,
        last_modification: time,
    };
    utimensat(CWD, path.as_path(), &times, flags).map_err(|errno| Error::File {
        operation: "set the modification time of",
        path: path.as_path().to_path_buf(),
        source: errno.into(),
    })
}

/// # Errors
/// Returns [`Error::File`] if the link cannot be created.
pub fn create_hard_link_replacing_existing(existing: &AbsPath, link: &AbsPath) -> Result<()> {
    replacing_existing(link, || fs::hard_link(existing, link)).add_path("hardlink", link)
}

/// # Errors
/// Returns [`Error::File`] if the link cannot be created.
pub fn create_symlink_replacing_existing(target: &Path, link: &AbsPath) -> Result<()> {
    replacing_existing(link, || std::os::unix::fs::symlink(target, link)).add_path("symlink", link)
}

/// # Errors
/// Returns [`Error::File`] if the link cannot be read.
pub fn read_symlink_target(link: &AbsPath) -> Result<PathBuf> {
    fs::read_link(link).add_path("read the target of", link)
}

/// Creating a link fails when the path is taken, which happens when placing over
/// an existing tree. Retrying costs a syscall only in that case, whereas checking
/// beforehand would cost one every time.
fn replacing_existing(
    link: &AbsPath,
    create: impl Fn() -> std::io::Result<()>,
) -> std::io::Result<()> {
    match create() {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            fs::remove_file(link)?;
            create()
        }
        result => result,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CopyReport {
    pub linked_files: usize,
    pub copied_files: usize,
    pub linked_bytes: u64,
    pub copied_bytes: u64,
}

impl std::ops::AddAssign for CopyReport {
    fn add_assign(&mut self, other: Self) {
        self.linked_files += other.linked_files;
        self.copied_files += other.copied_files;
        self.linked_bytes += other.linked_bytes;
        self.copied_bytes += other.copied_bytes;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Timestamp {
    seconds: i64,
    nanoseconds: i64,
}

/// What makes two entries interchangeable, so one can stand in for the other as a
/// hardlink.
#[derive(Debug, Clone, Copy)]
struct Signature {
    directory: bool,
    symlink: bool,
    length: u64,
    modified: Timestamp,
    changed: Timestamp,
}

impl Signature {
    fn of(metadata: &Metadata) -> Self {
        Self {
            directory: metadata.is_dir(),
            symlink: metadata.is_symlink(),
            length: metadata.len(),
            modified: Timestamp {
                seconds: metadata.mtime(),
                nanoseconds: metadata.mtime_nsec(),
            },
            changed: Timestamp {
                seconds: metadata.ctime(),
                nanoseconds: metadata.ctime_nsec(),
            },
        }
    }

    fn of_path(path: &AbsPath) -> Result<Self> {
        Ok(Self::of(&read_metadata_without_following_symlinks(path)?))
    }

    const fn has_same_shape(&self, other: &Self) -> bool {
        self.directory == other.directory
            && self.symlink == other.symlink
            && self.length == other.length
    }

    fn is_indistinguishable_from(&self, other: &Self) -> bool {
        self.has_same_shape(other) && self.modified == other.modified
    }
}

fn is_unchanged_copy(
    source: &AbsPath,
    source_signature: Signature,
    candidate: &AbsPath,
    candidate_signature: Option<Signature>,
) -> Result<bool> {
    let Some(existing) = candidate_signature else {
        return Ok(false);
    };
    if !existing.is_indistinguishable_from(&source_signature) {
        return Ok(false);
    }
    if source_signature.modified < existing.changed {
        return Ok(true);
    }
    if source_signature.symlink {
        return Ok(read_symlink_target(source)? == read_symlink_target(candidate)?);
    }
    Ok(read_file_bytes(source)? == read_file_bytes(candidate)?)
}

/// Copies `source` and everything below it to `destination`, hardlinking any entry
/// that `reuse` holds unchanged rather than copying it. Absent reuse, or an entry
/// missing from it, means a plain copy.
///
/// Directories are walked in lockstep, so deciding what can be reused costs one
/// directory read per directory rather than one lookup per file — on a network
/// filesystem that is the difference between seconds and minutes. Several
/// directories are copied at a time.
///
/// # Errors
/// Returns [`Error::File`] if an entry cannot be read or written.
pub fn copy_tree(
    source: &AbsPath,
    destination: &AbsPath,
    reuse: Option<&AbsPath>,
) -> Result<CopyReport> {
    if let Some(parent) = destination.parent() {
        create_directory_and_parents(parent)?;
    }
    let mut report = CopyReport::default();
    let signature = Signature::of_path(source)?;
    if signature.directory {
        report += copy_directory(source, destination, reuse)?;
    } else {
        copy_file(source, destination, reuse, signature, &mut report)?;
    }
    Ok(report)
}

/// Copies `source` only if it is there, for state a repository accumulates but
/// need not have.
///
/// # Errors
/// Returns [`Error::File`] if an entry cannot be read or written.
pub fn copy_tree_if_present(
    source: &AbsPath,
    destination: &AbsPath,
    reuse: Option<&AbsPath>,
) -> Result<CopyReport> {
    if fs::symlink_metadata(source).is_err() {
        return Ok(CopyReport::default());
    }
    copy_tree(source, destination, reuse)
}

/// Whether `candidate` still holds every file below `source`, at the same size.
///
/// Extra files in `candidate` are fine: this asks whether a copy of `candidate`
/// would contain everything `source` does. Neither bytes nor times are compared,
/// so this is for content-addressed trees, where a name pins what a file holds
/// but its modification time may be freshened in place.
///
/// # Errors
/// Returns [`Error::File`] if `source` cannot be read.
pub fn all_files_are_still_present_in(source: &AbsPath, candidate: &AbsPath) -> Result<bool> {
    let tree = TreeListing::read(source)?;
    let present_by_directory = try_map_concurrently(&tree.directories(), |directory| {
        files_directly_inside_are_present_in(
            &source.join(&directory.path),
            &candidate.join(&directory.path),
        )
    })?;
    Ok(present_by_directory.into_iter().all(|present| present))
}

/// Whether the directory `candidate` holds, at the same size, every file directly
/// inside the directory `source`.
fn files_directly_inside_are_present_in(source: &AbsPath, candidate: &AbsPath) -> Result<bool> {
    let held = signatures_by_name(candidate)?;
    for name in list_directory(source)? {
        let signature = Signature::of_path(&source.join(&name))?;
        if signature.directory {
            continue;
        }
        match held.get(&name) {
            Some(existing) if existing.has_same_shape(&signature) => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Whether `copy`, made from `original` earlier, still holds everything
/// `original` does now.
///
/// It does if [`copy_tree`] of `original`, given `copy` as the tree to reuse,
/// would hardlink every file and copy none. `original` is a file or a directory.
/// What only `copy` has does not count against it, and an `original` that is not
/// there leaves nothing for `copy` to lack.
///
/// # Errors
/// Returns [`Error::File`] if an entry cannot be read.
pub fn is_copy_up_to_date(original: &AbsPath, copy: &AbsPath) -> Result<bool> {
    if fs::symlink_metadata(original).is_err() {
        return Ok(true);
    }
    let signature = Signature::of_path(original)?;
    if !signature.directory {
        return is_unchanged_copy(original, signature, copy, Signature::of_path(copy).ok());
    }
    let tree = TreeListing::read(original)?;
    let up_to_date_by_directory = try_map_concurrently(&tree.directories(), |directory| {
        files_directly_inside_are_unchanged_in(
            &original.join(&directory.path),
            &copy.join(&directory.path),
        )
    })?;
    Ok(up_to_date_by_directory
        .into_iter()
        .all(|up_to_date| up_to_date))
}

/// Whether the directory `copy` holds, unchanged, every file directly inside the
/// directory `original`.
fn files_directly_inside_are_unchanged_in(original: &AbsPath, copy: &AbsPath) -> Result<bool> {
    let held = signatures_by_name(copy)?;
    for name in list_directory(original)? {
        let file = original.join(&name);
        let signature = Signature::of_path(&file)?;
        if signature.directory {
            continue;
        }
        if !is_unchanged_copy(
            &file,
            signature,
            &copy.join(&name),
            held.get(&name).copied(),
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Copies the directory `source` and everything below it, several directories at
/// a time.
fn copy_directory(
    source: &AbsPath,
    destination: &AbsPath,
    reuse: Option<&AbsPath>,
) -> Result<CopyReport> {
    let tree = TreeListing::read(source)?;
    let reports = try_map_concurrently(&tree.directories(), |directory| {
        copy_files_directly_inside(
            &source.join(&directory.path),
            &destination.join(&directory.path),
            reuse.map(|reuse| reuse.join(&directory.path)).as_deref(),
        )
    })?;
    let mut report = CopyReport::default();
    for directory_report in reports {
        report += directory_report;
    }
    Ok(report)
}

/// Copies the files directly inside the directory `source` into `destination`,
/// which it creates, hardlinking those the directory `reuse` holds unchanged. The
/// directories inside `source` are left alone.
fn copy_files_directly_inside(
    source: &AbsPath,
    destination: &AbsPath,
    reuse: Option<&AbsPath>,
) -> Result<CopyReport> {
    create_directory_and_parents(destination)?;
    let reusable = match reuse {
        Some(path) => signatures_by_name(path)?,
        None => HashMap::new(),
    };
    let mut report = CopyReport::default();
    for name in list_directory(source)? {
        let entry = source.join(&name);
        let signature = Signature::of_path(&entry)?;
        if signature.directory {
            continue;
        }
        let placed = destination.join(&name);
        let candidate = reuse.map(|path| path.join(&name));
        let identical = match candidate {
            Some(existing) => {
                is_unchanged_copy(&entry, signature, &existing, reusable.get(&name).copied())?
                    .then_some(existing)
            }
            None => None,
        };
        match identical {
            Some(existing) => {
                create_hard_link_replacing_existing(&existing, &placed)?;
                report.linked_files += 1;
                report.linked_bytes += signature.length;
            }
            None => copy_file(&entry, &placed, None, signature, &mut report)?,
        }
    }
    Ok(report)
}

fn copy_file(
    source: &AbsPath,
    destination: &AbsPath,
    reuse: Option<&AbsPath>,
    signature: Signature,
    report: &mut CopyReport,
) -> Result<()> {
    let identical = match reuse {
        Some(path) => is_unchanged_copy(source, signature, path, Signature::of_path(path).ok())?
            .then_some(path),
        None => None,
    };
    if let Some(existing) = identical {
        create_hard_link_replacing_existing(existing, destination)?;
        report.linked_files += 1;
        report.linked_bytes += signature.length;
        return Ok(());
    }
    if signature.symlink {
        create_symlink_replacing_existing(&read_symlink_target(source)?, destination)?;
        set_modification_time(destination, signature.modified, AtFlags::SYMLINK_NOFOLLOW)?;
    } else {
        copy_file_preserving_modification_time(source, destination)?;
    }
    report.copied_files += 1;
    report.copied_bytes += signature.length;
    Ok(())
}

/// A directory that is not there simply offers nothing to reuse.
fn signatures_by_name(directory: &AbsPath) -> Result<HashMap<RelPathBuf, Signature>> {
    if !directory.as_path().is_dir() {
        return Ok(HashMap::new());
    }
    let mut signatures = HashMap::new();
    for name in list_directory(directory)? {
        signatures.insert(name.clone(), Signature::of_path(&directory.join(&name))?);
    }
    Ok(signatures)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use std::fs;
    use std::os::unix::fs::MetadataExt as _;
    use std::path::Path;

    use crate::Error;
    use crate::abs_path::AbsPath;
    use crate::files::{
        CopyReport, all_files_are_still_present_in, copy_tree, copy_tree_if_present,
        is_copy_up_to_date, list_files_below, remove_directory_if_present, try_map_concurrently,
    };
    use crate::rel_path::RelPath;

    fn abs(path: &Path) -> &AbsPath {
        AbsPath::new(path).unwrap()
    }

    fn write(path: &Path, contents: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, contents).unwrap();
    }

    fn inode(path: &Path) -> u64 {
        fs::metadata(path).unwrap().ino()
    }

    #[test]
    fn copies_a_tree_and_preserves_modification_times() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("source/pack/one"), "first");
        write(&root.path().join("source/loose"), "second");

        let report = copy_tree(
            abs(&root.path().join("source")),
            abs(&root.path().join("destination")),
            None,
        )
        .unwrap();

        assert_eq!(report.copied_files, 2);
        assert_eq!(report.linked_files, 0);
        for name in ["pack/one", "loose"] {
            let original = fs::metadata(root.path().join("source").join(name)).unwrap();
            let placed = fs::metadata(root.path().join("destination").join(name)).unwrap();
            assert_eq!(original.modified().unwrap(), placed.modified().unwrap());
        }
    }

    #[test]
    fn hardlinks_unchanged_entries_and_copies_the_rest() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        write(&source.join("pack/one"), "first");
        write(&source.join("refs/main"), "old");
        let first = root.path().join("first");
        copy_tree(abs(&source), abs(&first), None).unwrap();

        write(&source.join("refs/main"), "new");
        let second = root.path().join("second");
        let report = copy_tree(abs(&source), abs(&second), Some(abs(&first))).unwrap();

        assert_eq!((report.linked_files, report.copied_files), (1, 1));
        assert_eq!(
            inode(&first.join("pack/one")),
            inode(&second.join("pack/one"))
        );
        assert_ne!(
            inode(&first.join("refs/main")),
            inode(&second.join("refs/main"))
        );
        assert_eq!(fs::read_to_string(second.join("refs/main")).unwrap(), "new");
    }

    #[test]
    fn a_rewritten_file_of_equal_size_is_not_reused() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("state");
        write(&source, "aaa");
        let first = root.path().join("first");
        copy_tree(abs(&source), abs(&first), None).unwrap();

        write(&source, "bbb");
        let second = root.path().join("second");
        let report = copy_tree(abs(&source), abs(&second), Some(abs(&first))).unwrap();

        assert_eq!(
            report,
            CopyReport {
                copied_files: 1,
                copied_bytes: 3,
                ..CopyReport::default()
            }
        );
        assert_eq!(fs::read_to_string(second).unwrap(), "bbb");
    }

    #[test]
    fn copies_what_the_reuse_tree_does_not_have() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("source/one"), "contents");

        let report = copy_tree(
            abs(&root.path().join("source")),
            abs(&root.path().join("destination")),
            Some(abs(&root.path().join("absent"))),
        )
        .unwrap();

        assert_eq!((report.linked_files, report.copied_files), (0, 1));
    }

    #[test]
    fn skips_a_tree_that_is_not_there() {
        let root = tempfile::tempdir().unwrap();

        let report = copy_tree_if_present(
            abs(&root.path().join("absent")),
            abs(&root.path().join("destination")),
            None,
        )
        .unwrap();

        assert_eq!(report, CopyReport::default());
        assert!(!root.path().join("destination").exists());
    }

    #[test]
    fn keeps_symlinks_as_symlinks() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("source/target"), "contents");
        std::os::unix::fs::symlink("target", root.path().join("source/link")).unwrap();

        copy_tree(
            abs(&root.path().join("source")),
            abs(&root.path().join("destination")),
            None,
        )
        .unwrap();

        assert_eq!(
            fs::read_link(root.path().join("destination/link")).unwrap(),
            Path::new("target")
        );
    }

    #[test]
    fn preserves_empty_directories() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir_all(root.path().join("source/op_heads/heads")).unwrap();

        copy_tree(
            abs(&root.path().join("source")),
            abs(&root.path().join("destination")),
            None,
        )
        .unwrap();

        assert!(root.path().join("destination/op_heads/heads").is_dir());
    }

    #[test]
    fn reports_whether_every_file_is_still_present_elsewhere() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        write(&source.join("pack/one.pack"), "contents");
        let copy = root.path().join("copy");
        copy_tree(abs(&source), abs(&copy), None).unwrap();

        assert!(all_files_are_still_present_in(abs(&copy), abs(&source)).unwrap());

        write(&source.join("two.pack"), "added later");
        assert!(
            all_files_are_still_present_in(abs(&copy), abs(&source)).unwrap(),
            "new files in the source do not invalidate what the copy holds"
        );

        fs::remove_file(source.join("pack/one.pack")).unwrap();
        assert!(!all_files_are_still_present_in(abs(&copy), abs(&source)).unwrap());
    }

    #[test]
    fn a_copy_is_up_to_date_until_a_file_of_the_original_is_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original");
        write(&original.join("logs/HEAD"), "aaa");
        let copy = root.path().join("copy");
        copy_tree(abs(&original), abs(&copy), None).unwrap();

        assert!(is_copy_up_to_date(abs(&original), abs(&copy)).unwrap());

        write(&original.join("logs/HEAD"), "bbb");
        assert!(!is_copy_up_to_date(abs(&original), abs(&copy)).unwrap());
    }

    #[test]
    fn a_copy_lacking_a_file_of_the_original_is_not_up_to_date() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("original");
        write(&original.join("logs/HEAD"), "contents");
        let copy = root.path().join("copy");
        copy_tree(abs(&original), abs(&copy), None).unwrap();

        write(&original.join("logs/refs/main"), "added later");

        assert!(!is_copy_up_to_date(abs(&original), abs(&copy)).unwrap());
    }

    #[test]
    fn a_copy_of_a_single_file_is_up_to_date_until_the_file_is_rewritten() {
        let root = tempfile::tempdir().unwrap();
        let original = root.path().join("config");
        write(&original, "aaa");
        let copy = root.path().join("copy");
        copy_tree(abs(&original), abs(&copy), None).unwrap();

        assert!(is_copy_up_to_date(abs(&original), abs(&copy)).unwrap());

        write(&original, "bbb");
        assert!(!is_copy_up_to_date(abs(&original), abs(&copy)).unwrap());
    }

    #[test]
    fn any_copy_is_up_to_date_with_an_original_that_is_not_there() {
        let root = tempfile::tempdir().unwrap();

        assert!(
            is_copy_up_to_date(
                abs(&root.path().join("absent")),
                abs(&root.path().join("copy"))
            )
            .unwrap()
        );
    }

    #[test]
    fn a_concurrent_map_returns_its_results_in_the_order_of_the_items() {
        let items: Vec<u32> = (0..200).collect();

        let doubled = try_map_concurrently(&items, |item| Ok(item * 2)).unwrap();

        assert_eq!(
            doubled,
            items.iter().map(|item| item * 2).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_concurrent_map_fails_when_one_of_its_calls_fails() {
        let failure = try_map_concurrently(&[1, 2, 3], |item| {
            if *item == 2 {
                Err(Error::State("two is refused".to_string()))
            } else {
                Ok(*item)
            }
        })
        .unwrap_err()
        .to_string();

        assert_eq!(failure, "two is refused");
    }

    #[test]
    fn lists_the_files_at_every_depth_but_not_the_directories() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("pack/one"), "first");
        write(&root.path().join("loose"), "second");
        fs::create_dir_all(root.path().join("empty")).unwrap();

        let mut files = list_files_below(abs(root.path())).unwrap();
        files.sort();

        assert_eq!(
            files,
            vec![
                RelPath::new("loose").unwrap().to_buf(),
                RelPath::new("pack/one").unwrap().to_buf()
            ]
        );
    }

    #[test]
    fn removes_a_tree_without_following_symlinks_out_of_it() {
        let root = tempfile::tempdir().unwrap();
        write(&root.path().join("outside/kept"), "contents");
        write(&root.path().join("tree/nested/file"), "contents");
        std::os::unix::fs::symlink(root.path().join("outside"), root.path().join("tree/link"))
            .unwrap();

        remove_directory_if_present(abs(&root.path().join("tree"))).unwrap();

        assert!(!root.path().join("tree").exists());
        assert!(root.path().join("outside/kept").is_file());
    }

    #[test]
    fn an_unchanged_symlink_is_hardlinked_on_the_next_copy() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        write(&source.join("file"), "contents");
        std::os::unix::fs::symlink("file", source.join("link")).unwrap();
        let first = root.path().join("first");
        copy_tree(abs(&source), abs(&first), None).unwrap();

        let second = root.path().join("second");
        let report = copy_tree(abs(&source), abs(&second), Some(abs(&first))).unwrap();

        assert_eq!((report.linked_files, report.copied_files), (2, 0));
        assert_eq!(
            fs::read_link(second.join("link")).unwrap(),
            Path::new("file")
        );
    }
}
