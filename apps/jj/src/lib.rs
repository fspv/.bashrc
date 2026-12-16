use std::collections::{HashSet, VecDeque};
use std::fmt;
use std::fs;
use std::path::PathBuf;
use std::str::FromStr;

use common::abs_path::{AbsPath, AbsPathBuf};
use common::files;
use common::rel_path::RelPath;
use common::{
    Error, Result, ToolVersion, rel_path, run_output_sync, run_streaming_checked_sync,
    run_streaming_sync,
};
use git::ObjectId;
use serde::{Deserialize, Serialize};

/// A jj change id: the stable identifier of a change across rewrites.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeId(String);

impl ChangeId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ChangeId {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Self(s.to_string()))
    }
}

impl fmt::Display for ChangeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A local bookmark (branch) name.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BookmarkName(String);

impl BookmarkName {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for BookmarkName {
    type Err = std::convert::Infallible;

    fn from_str(name: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Self(name.to_string()))
    }
}

impl fmt::Display for BookmarkName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A jj revset expression (e.g. `trunk()`, `@`, `ci | exclude`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Revset(String);

impl Revset {
    #[must_use]
    pub fn new(expr: impl Into<String>) -> Self {
        Self(expr.into())
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for Revset {
    type Err = std::convert::Infallible;

    fn from_str(expression: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Self::new(expression))
    }
}

const BOOKMARK_NAMES: &str = "local_bookmarks.map(|b| b.name()).join(\" \")";

fn names(output: &str) -> Vec<BookmarkName> {
    output
        .split_whitespace()
        .map(|name| BookmarkName(name.to_string()))
        .collect()
}

fn bookmark_list(extra_args: &[&str], template: &str) -> Result<Vec<BookmarkName>> {
    let mut args = vec!["--ignore-working-copy", "bookmark", "list"];
    args.extend_from_slice(extra_args);
    args.extend_from_slice(&["-T", template]);
    let output = run_output_sync("jj", &args)?;
    Ok(output
        .lines()
        .filter(|line| !line.is_empty())
        .map(|line| BookmarkName(line.to_string()))
        .collect())
}

/// Local bookmarks pointing at the given change, in jj template order.
///
/// # Errors
/// Returns an error if the `jj` command fails.
pub fn bookmarks(change_id: &ChangeId) -> Result<Vec<BookmarkName>> {
    let output = run_output_sync(
        "jj",
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            change_id.as_str(),
            "-T",
            BOOKMARK_NAMES,
        ],
    )?;
    Ok(names(&output))
}

#[derive(Deserialize)]
struct StackCommit {
    id: ObjectId,
    parents: Vec<ObjectId>,
    empty: bool,
    bookmarks: Vec<BookmarkName>,
}

/// The commits in `trunk..tips`, ordered bottom (near trunk) to top, read with
/// a single `jj log` so that per-bookmark questions need no further commands.
pub struct StackGraph {
    commits: Vec<StackCommit>,
}

impl StackGraph {
    /// # Errors
    /// Returns an error if the `jj` command fails or its output cannot be parsed.
    pub fn load(trunk: &Revset, tips: &Revset) -> Result<Self> {
        let revset = format!("({})..({})", trunk.as_str(), tips.as_str());
        let output = run_output_sync(
            "jj",
            &[
                "--ignore-working-copy",
                "log",
                "--no-graph",
                "--reversed",
                "-r",
                &revset,
                "-T",
                r#"'{"id":' ++ json(commit_id) ++ ',"parents":' ++ json(parents.map(|p| p.commit_id())) ++ ',"empty":' ++ json(empty) ++ ',"bookmarks":' ++ json(local_bookmarks.map(|b| b.name())) ++ "}\n""#,
            ],
        )?;
        let commits = output
            .lines()
            .map(serde_json::from_str)
            .collect::<serde_json::Result<_>>()
            .map_err(|e| Error::Parse(e.to_string()))?;
        Ok(Self { commits })
    }

    /// Local bookmarks in the stack, ordered bottom (near trunk) to top.
    #[must_use]
    pub fn bookmarks(&self) -> Vec<Bookmark> {
        self.commits
            .iter()
            .flat_map(|commit| {
                commit.bookmarks.iter().map(|name| Bookmark {
                    name: name.clone(),
                    target: commit.id.clone(),
                })
            })
            .collect()
    }

    /// The nearest bookmarked ancestor of `bookmark` above trunk, if any.
    #[must_use]
    pub fn parent_bookmark(&self, bookmark: &Bookmark) -> Option<Bookmark> {
        self.ancestors_below(&bookmark.target, None)
            .into_iter()
            .find_map(|commit| {
                commit.bookmarks.first().map(|name| Bookmark {
                    name: name.clone(),
                    target: commit.id.clone(),
                })
            })
    }

    /// Whether every commit between `from` (trunk when `None`) and `bookmark`
    /// is empty, so a PR between them would show no changes.
    #[must_use]
    pub fn is_diff_empty(&self, from: Option<&Bookmark>, bookmark: &Bookmark) -> bool {
        let stop = from.map(|from| &from.target);
        self.commit(&bookmark.target).empty
            && self
                .ancestors_below(&bookmark.target, stop)
                .iter()
                .all(|commit| commit.empty)
    }

    fn commit(&self, id: &ObjectId) -> &StackCommit {
        self.commits
            .iter()
            .find(|commit| &commit.id == id)
            .unwrap_or_else(|| unreachable!("{id} is in the stack"))
    }

    /// Ancestors of `id` within the stack, nearest first, stopping at `stop`.
    fn ancestors_below(&self, id: &ObjectId, stop: Option<&ObjectId>) -> Vec<&StackCommit> {
        let mut pending: VecDeque<&ObjectId> = self.commit(id).parents.iter().collect();
        let mut seen: HashSet<&ObjectId> = HashSet::new();
        let mut ancestors = Vec::new();
        while let Some(id) = pending.pop_front() {
            if Some(id) == stop || !seen.insert(id) {
                continue;
            }
            if let Some(commit) = self.commits.iter().find(|commit| &commit.id == id) {
                ancestors.push(commit);
                pending.extend(commit.parents.iter());
            }
        }
        ancestors
    }
}

/// The change id of the working-copy commit.
///
/// # Errors
/// Returns an error if the `jj` command fails.
pub fn working_copy_change() -> Result<ChangeId> {
    let id = run_output_sync(
        "jj",
        &[
            "--ignore-working-copy",
            "log",
            "--no-graph",
            "-r",
            "@",
            "-T",
            "change_id",
        ],
    )?;
    Ok(ChangeId(id))
}

/// Revset matching every leaf of the stack the `anchor` commit is on.
#[must_use]
pub fn current_stack_tips(trunk: &Revset, anchor: &str) -> Revset {
    Revset(format!(
        "heads(roots(({})..{}):: & mutable())",
        trunk.as_str(),
        anchor
    ))
}

/// Bookmarks that point at more than one commit (divergent / conflicted).
///
/// # Errors
/// Returns an error if the `jj` command fails.
pub fn conflicted_bookmarks() -> Result<Vec<BookmarkName>> {
    bookmark_list(&[], "if(conflict, name ++ \"\\n\", \"\")")
}

/// All local bookmark names, in jj template order.
///
/// # Errors
/// Returns an error if the `jj` command fails.
pub fn local_bookmarks() -> Result<Vec<BookmarkName>> {
    bookmark_list(&[], "name ++ \"\\n\"")
}

/// Local bookmarks whose `@origin` remote exists but is not tracked.
///
/// # Errors
/// Returns an error if the `jj` command fails.
pub fn untracked_origin_bookmarks() -> Result<Vec<BookmarkName>> {
    bookmark_list(
        &["--all-remotes"],
        "if(remote == \"origin\" && !tracked, name ++ \"\\n\", \"\")",
    )
}

/// Push the given bookmarks to origin (force-updates rewrites).
///
/// # Errors
/// Returns an error if the `jj git push` command fails.
pub fn git_push(bookmarks: &[BookmarkName]) -> Result<()> {
    let mut args: Vec<String> = vec![
        "--no-pager".into(),
        "--ignore-working-copy".into(),
        "git".into(),
        "push".into(),
    ];
    for bookmark in bookmarks {
        args.push("--bookmark".into());
        args.push(bookmark.as_str().to_string());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_streaming_checked_sync("jj", &arg_refs)
}

/// Fetch only the given bookmarks from origin, updating their remote-tracking refs.
///
/// Branches that do not exist on the remote are ignored by `jj`.
///
/// # Errors
/// Returns an error if the `jj git fetch` command fails.
pub fn git_fetch(bookmarks: &[BookmarkName]) -> Result<()> {
    let mut args: Vec<String> = vec![
        "--no-pager".into(),
        "--ignore-working-copy".into(),
        "git".into(),
        "fetch".into(),
    ];
    for bookmark in bookmarks {
        args.push("--branch".into());
        args.push(bookmark.as_str().to_string());
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_streaming_checked_sync("jj", &arg_refs)
}

/// Start tracking the `@origin` remote of each given bookmark.
///
/// # Errors
/// Returns an error if the `jj bookmark track` command fails.
pub fn git_track(bookmarks: &[BookmarkName]) -> Result<()> {
    if bookmarks.is_empty() {
        return Ok(());
    }
    let mut args: Vec<String> = vec![
        "--ignore-working-copy".into(),
        "bookmark".into(),
        "track".into(),
    ];
    for bookmark in bookmarks {
        args.push(format!("{}@origin", bookmark.as_str()));
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_streaming_checked_sync("jj", &arg_refs)
}

/// Export jj bookmarks to the colocated git refs (works on a stale workspace).
///
/// # Errors
/// Returns an error if the `jj git export` command fails.
pub fn git_export() -> Result<()> {
    run_streaming_checked_sync(
        "jj",
        &["--no-pager", "--ignore-working-copy", "git", "export"],
    )
}

/// The main (colocated) workspace root, which holds `.git`. Works from any workspace.
///
/// # Errors
/// Returns an error if `jj workspace root` fails, the `.jj/repo` pointer cannot be
/// read, or the resolved path has an unexpected shape.
pub fn colocated_repo_root() -> Result<AbsPathBuf> {
    let workspace_root = AbsPathBuf::new(PathBuf::from(run_output_sync(
        "jj",
        &["workspace", "root"],
    )?))?;
    let repo_pointer = workspace_root.join(rel_path!(".jj/repo"));
    if repo_pointer.as_path().is_dir() {
        return Ok(workspace_root);
    }
    let content = fs::read_to_string(&repo_pointer)?;
    let target = workspace_root.as_path().join(".jj").join(content.trim());
    let target = AbsPathBuf::new(target.canonicalize().unwrap_or(target))?;
    target
        .parent()
        .and_then(AbsPath::parent)
        .map(AbsPath::to_buf)
        .ok_or_else(|| Error::Parse(format!("unexpected .jj/repo target: {target}")))
}

/// Run `jj show` for a change with inherited stdio; returns the exit code.
///
/// # Errors
/// Returns an error if `jj show` cannot be started.
pub fn show(change_id: &ChangeId) -> Result<i32> {
    run_streaming_sync(
        "jj",
        &["show", "--color", "always", "-r", change_id.as_str()],
    )
}

/// # Errors
/// Returns an error if `jj --version` fails.
pub fn version() -> Result<ToolVersion> {
    Ok(ToolVersion::new(run_output_sync("jj", &["--version"])?))
}

/// Where jj keeps its state in a workspace.
#[derive(Debug, Clone)]
pub struct JjDirectory(AbsPathBuf);

impl JjDirectory {
    #[must_use]
    pub fn in_checkout(root: &AbsPath) -> Self {
        Self(root.join(rel_path!(".jj")))
    }

    #[must_use]
    pub fn path(&self) -> &AbsPath {
        &self.0
    }

    #[must_use]
    pub fn operation_heads(&self) -> AbsPathBuf {
        self.0.join(rel_path!("repo/op_heads/heads"))
    }

    /// # Errors
    /// Returns an error if the operation id is not a relative path.
    pub fn operation(&self, operation: &OperationId) -> Result<AbsPathBuf> {
        Ok(self
            .0
            .join(rel_path!("repo/op_store/operations"))
            .join(RelPath::new(operation.as_str())?))
    }

    #[must_use]
    pub fn working_copy_checkout(&self) -> AbsPathBuf {
        self.0.join(rel_path!("working_copy/checkout"))
    }

    /// What jj last saw of the files in the working copy, and its sparse
    /// patterns. jj rewrites it without recording an operation.
    #[must_use]
    pub fn working_copy_tree_state(&self) -> AbsPathBuf {
        self.0.join(rel_path!("working_copy/tree_state"))
    }
}

/// An entry in the operation log.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OperationId(String);

impl OperationId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for OperationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The commit jj is currently editing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkingCopy {
    pub change: ChangeId,
    pub commit: ObjectId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bookmark {
    pub name: BookmarkName,
    pub target: ObjectId,
}

/// The directory a jj workspace lives in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceRoot(AbsPathBuf);

impl WorkspaceRoot {
    #[must_use]
    pub fn path(&self) -> &AbsPath {
        &self.0
    }
}

impl From<AbsPathBuf> for WorkspaceRoot {
    fn from(path: AbsPathBuf) -> Self {
        Self(path)
    }
}

impl FromStr for WorkspaceRoot {
    type Err = Error;

    fn from_str(path: &str) -> Result<Self> {
        AbsPathBuf::from_str(path).map(Self)
    }
}

impl fmt::Display for WorkspaceRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A jj workspace at a known path, for acting on a repository other than the one
/// in the current directory.
#[derive(Debug, Clone)]
pub struct Workspace {
    root: WorkspaceRoot,
    at_operation: Option<OperationId>,
}

impl Workspace {
    #[must_use]
    pub const fn at(root: WorkspaceRoot) -> Self {
        Self {
            root,
            at_operation: None,
        }
    }

    /// The same workspace with every read pinned to `operation`, so a series of
    /// queries describes one moment rather than whatever jj moves to in between.
    #[must_use]
    pub fn pinned_at(&self, operation: OperationId) -> Self {
        Self {
            root: self.root.clone(),
            at_operation: Some(operation),
        }
    }

    #[must_use]
    pub const fn root(&self) -> &WorkspaceRoot {
        &self.root
    }

    /// The repo directory, resolving the `.jj/repo` pointer file that secondary
    /// workspaces use.
    ///
    /// # Errors
    /// Returns an error if the pointer file cannot be read.
    pub fn repo_dir(&self) -> Result<AbsPathBuf> {
        let pointer = self.root.path().join(rel_path!(".jj/repo"));
        if pointer.as_path().is_dir() {
            return Ok(pointer);
        }
        let target = self
            .root
            .path()
            .as_path()
            .join(".jj")
            .join(files::read_file_text(&pointer)?.trim());
        AbsPathBuf::new(target.canonicalize().unwrap_or(target))
    }

    /// The operations the repo currently has as heads.
    ///
    /// # Errors
    /// Returns an error if the op heads directory cannot be listed.
    pub fn op_heads(&self) -> Result<Vec<OperationId>> {
        let heads = self.repo_dir()?.join(rel_path!("op_heads/heads"));
        let mut ids: Vec<OperationId> = files::list_directory(&heads)?
            .iter()
            .map(|name| OperationId(name.as_path().to_string_lossy().into_owned()))
            .collect();
        ids.sort();
        Ok(ids)
    }

    /// # Errors
    /// Returns an error if `jj log` fails or its output cannot be parsed.
    pub fn working_copy(&self) -> Result<WorkingCopy> {
        let line = self.log_revset("@", "change_id ++ \" \" ++ commit_id")?;
        let (change, commit) = line
            .split_once(' ')
            .ok_or_else(|| Error::Parse(format!("unexpected working copy line: {line}")))?;
        Ok(WorkingCopy {
            change: ChangeId(change.to_string()),
            commit: commit.parse()?,
        })
    }

    /// # Errors
    /// Returns an error if `trunk()` does not resolve to a single commit.
    pub fn trunk(&self) -> Result<ObjectId> {
        self.log_revset("trunk()", "commit_id")?.parse()
    }

    /// The tips of everything not yet immutable: the work a backup must cover.
    ///
    /// # Errors
    /// Returns an error if `jj log` fails.
    pub fn mutable_heads(&self) -> Result<Vec<ObjectId>> {
        self.commit_ids_in_revset("heads(mutable())")
    }

    /// # Errors
    /// Returns an error if `jj log` fails.
    pub fn divergent_changes(&self) -> Result<Vec<ChangeId>> {
        Ok(self
            .log_revset("divergent()", "change_id ++ \"\\n\"")?
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| ChangeId(line.to_string()))
            .collect())
    }

    /// Local bookmarks pointing into `revset`, with the commit each names.
    ///
    /// # Errors
    /// Returns an error if `jj bookmark list` fails or its output cannot be parsed.
    pub fn bookmarks(&self, within: &Revset) -> Result<Vec<Bookmark>> {
        let listing = self.jj(&[
            "bookmark",
            "list",
            "-r",
            within.as_str(),
            "-T",
            r#"if(remote, "", if(normal_target, name ++ " " ++ normal_target.commit_id() ++ "\n", ""))"#,
        ])?;
        listing
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let (name, target) = line
                    .split_once(' ')
                    .ok_or_else(|| Error::Parse(format!("unexpected bookmark line: {line}")))?;
                Ok(Bookmark {
                    name: BookmarkName(name.to_string()),
                    target: target.parse()?,
                })
            })
            .collect()
    }

    /// # Errors
    /// Returns an error if `jj bookmark list` fails.
    pub fn conflicted_bookmarks(&self) -> Result<Vec<BookmarkName>> {
        Ok(self
            .jj(&[
                "bookmark",
                "list",
                "-T",
                "if(conflict, name ++ \"\\n\", \"\")",
            ])?
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| BookmarkName(line.to_string()))
            .collect())
    }

    /// The id of the operation the repo is currently at.
    ///
    /// # Errors
    /// Returns an error if `jj op log` fails.
    pub fn latest_operation(&self) -> Result<OperationId> {
        let id = self.jj(&["op", "log", "--no-graph", "-n", "1", "-T", "id"])?;
        Ok(OperationId(id))
    }

    /// Records the working copy's current contents in `@`.
    ///
    /// jj has no command dedicated to this: every invocation that does not pass
    /// `--ignore-working-copy` snapshots first, so this asks for the one that
    /// then does the least.
    ///
    /// # Errors
    /// Returns an error if the snapshot fails.
    pub fn snapshot_working_copy(&self) -> Result<()> {
        run_output_sync(
            "jj",
            &[
                "-R",
                self.path()?,
                "--no-pager",
                "log",
                "-r",
                "none()",
                "-T",
                "",
            ],
        )
        .map(drop)
    }

    fn commit_ids_in_revset(&self, revset: &str) -> Result<Vec<ObjectId>> {
        self.log_revset(revset, "commit_id ++ \"\\n\"")?
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::parse)
            .collect()
    }

    fn log_revset(&self, revset: &str, template: &str) -> Result<String> {
        self.jj(&["log", "--no-graph", "-r", revset, "-T", template])
    }

    fn jj(&self, arguments: &[&str]) -> Result<String> {
        let mut all = vec!["-R", self.path()?, "--no-pager", "--ignore-working-copy"];
        if let Some(operation) = &self.at_operation {
            all.extend_from_slice(&["--at-operation", operation.as_str()]);
        }
        all.extend_from_slice(arguments);
        run_output_sync("jj", &all)
    }

    fn path(&self) -> Result<&str> {
        self.root
            .path()
            .as_path()
            .to_str()
            .ok_or_else(|| Error::Parse(format!("path is not utf-8: {}", self.root)))
    }
}
