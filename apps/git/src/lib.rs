//! A typed wrapper over the `git` CLI, scoped to a specific repository.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use common::abs_path::{AbsPath, AbsPathBuf};
use common::files::{self, CopyReport};
use common::{Error, Result, ToolVersion, rel_path, run_output_sync};
use serde::{Deserialize, Serialize};

/// Where git keeps its state in a checkout.
#[derive(Debug, Clone)]
pub struct GitDirectory(AbsPathBuf);

impl GitDirectory {
    #[must_use]
    pub fn in_checkout(root: &AbsPath) -> Self {
        Self(root.join(rel_path!(".git")))
    }

    #[must_use]
    pub fn path(&self) -> &AbsPath {
        &self.0
    }

    #[must_use]
    pub fn objects(&self) -> AbsPathBuf {
        self.0.join(rel_path!("objects"))
    }

    #[must_use]
    pub fn packs(&self) -> AbsPathBuf {
        self.objects().join(rel_path!("pack"))
    }

    #[must_use]
    pub fn reflogs(&self) -> AbsPathBuf {
        self.0.join(rel_path!("logs"))
    }

    #[must_use]
    pub fn submodules(&self) -> AbsPathBuf {
        self.0.join(rel_path!("modules"))
    }

    #[must_use]
    pub fn local_excludes(&self) -> AbsPathBuf {
        self.0.join(rel_path!("info"))
    }

    #[must_use]
    pub fn config(&self) -> AbsPathBuf {
        self.0.join(rel_path!("config"))
    }

    #[must_use]
    pub fn packed_refs(&self) -> AbsPathBuf {
        self.0.join(rel_path!("packed-refs"))
    }

    #[must_use]
    pub fn loose_refs(&self) -> AbsPathBuf {
        self.0.join(rel_path!("refs"))
    }

    #[must_use]
    pub fn head(&self) -> AbsPathBuf {
        self.0.join(rel_path!("HEAD"))
    }
}

/// Adds `source`'s objects to `destination`, leaving what is already there alone.
///
/// Everything under `objects` except `info` is content-addressed: loose objects
/// and packs are named by the hash of what they hold. An entry the destination
/// already holds is therefore the same object — its bytes may still differ, since
/// a loose object's size depends on the compression that wrote it — so presence
/// alone decides. `info` is derived state and stays local.
///
/// # Errors
/// Returns an error if an entry cannot be read or written.
pub fn add_absent_objects(source: &GitDirectory, destination: &GitDirectory) -> Result<CopyReport> {
    let mut report = CopyReport::default();
    for name in files::list_directory(&source.objects())? {
        if name.as_path() == Path::new("info") {
            continue;
        }
        let from = source.objects().join(&name);
        let to = destination.objects().join(&name);
        files::create_directory_and_parents(&to)?;
        for entry in files::list_directory(&from)? {
            add_if_absent(&from.join(&entry), &to.join(&entry), &mut report)?;
        }
    }
    Ok(report)
}

fn add_if_absent(source: &AbsPath, destination: &AbsPath, report: &mut CopyReport) -> Result<()> {
    if files::read_metadata_without_following_symlinks(destination).is_ok() {
        return Ok(());
    }
    let length = files::read_metadata_without_following_symlinks(source)?.len();
    files::copy_file_preserving_modification_time(source, destination)?;
    report.copied_files += 1;
    report.copied_bytes += length;
    Ok(())
}

/// The hash of a git object.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ObjectId(String);

impl ObjectId {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for ObjectId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let hex = text.trim();
        if (hex.len() == 40 || hex.len() == 64) && hex.chars().all(|c| c.is_ascii_hexdigit()) {
            Ok(Self(hex.to_string()))
        } else {
            Err(Error::Parse(format!("`{hex}` is not an object id")))
        }
    }
}

impl fmt::Display for ObjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct PullRequestNumber(u64);

impl PullRequestNumber {
    #[must_use]
    pub const fn new(number: u64) -> Self {
        Self(number)
    }
}

impl FromStr for PullRequestNumber {
    type Err = std::num::ParseIntError;

    fn from_str(number: &str) -> std::result::Result<Self, Self::Err> {
        number.parse().map(Self)
    }
}

impl fmt::Display for PullRequestNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(formatter)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct PullRequestId(String);

impl PullRequestId {
    #[must_use]
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }
}

/// What a pull request's stack link should become.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StackLink {
    Unchanged,
    Clear,
    LinkToPullRequest(PullRequestNumber),
    LinkToBranch(BranchName),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct AuthorName(String);

impl AuthorName {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AuthorName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Clone, Copy)]
pub enum Provider {
    GitHub,
    Origin,
}

impl Provider {
    /// # Errors
    /// Returns an error if the remote has no supported GitHub or Origin host.
    pub fn from_remote(remote: &str) -> Result<Self> {
        let authority = match remote.split_once("://") {
            Some(("http" | "https" | "ssh" | "git", address)) => {
                address.split(['/', '?', '#']).next()
            }
            None => remote
                .split_once(':')
                .filter(|(host, _)| !host.contains('/'))
                .map(|(host, _)| host),
            Some(_) => None,
        }
        .filter(|authority| !authority.contains(char::is_whitespace))
        .unwrap_or_default();
        let host = authority.rsplit('@').next().unwrap_or_default();
        match host.split(':').next().unwrap_or_default() {
            host if host.eq_ignore_ascii_case("origin.cursor.com") => Ok(Self::Origin),
            host if host.eq_ignore_ascii_case("github.com") => Ok(Self::GitHub),
            _ => Err(Error::Parse(
                "cannot determine remote provider: expected a remote URL with host github.com or origin.cursor.com"
                    .to_string(),
            )),
        }
    }
}

/// A git branch name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(transparent)]
pub struct BranchName(String);

impl BranchName {
    #[must_use]
    pub fn new(name: impl Into<String>) -> Self {
        Self(name.into())
    }
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for BranchName {
    type Err = std::convert::Infallible;

    fn from_str(name: &str) -> std::result::Result<Self, Self::Err> {
        Ok(Self::new(name))
    }
}

impl fmt::Display for BranchName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A fully qualified ref name, such as `refs/heads/main`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RefName(String);

impl RefName {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for RefName {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        let name = text.trim();
        if name.starts_with("refs/") && !name.contains(char::is_whitespace) {
            Ok(Self(name.to_string()))
        } else {
            Err(Error::Parse(format!(
                "`{name}` is not a qualified ref name"
            )))
        }
    }
}

impl fmt::Display for RefName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Ref {
    pub name: RefName,
    pub target: ObjectId,
}

/// Where `HEAD` points: at a branch, or straight at a commit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Head {
    Branch(RefName),
    Detached(ObjectId),
}

impl Head {
    /// The `HEAD` file contents denoting this position.
    #[must_use]
    pub fn file_contents(&self) -> String {
        match self {
            Self::Branch(name) => format!("ref: {name}\n"),
            Self::Detached(commit) => format!("{commit}\n"),
        }
    }
}

impl fmt::Display for Head {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Branch(name) => write!(f, "{name}"),
            Self::Detached(commit) => write!(f, "{commit} (detached)"),
        }
    }
}

/// How git is pointed at the repository it should act on.
#[derive(Debug, Clone)]
enum Location {
    Worktree(AbsPathBuf),
    GitDir(AbsPathBuf),
}

#[derive(Debug, Clone)]
pub struct Repo {
    location: Location,
}

impl Repo {
    /// A repository addressed through its working copy, so worktree-aware
    /// commands (`reset`, `restore`) operate on the checked-out files.
    #[must_use]
    pub fn in_worktree(root: &AbsPath) -> Self {
        Self {
            location: Location::Worktree(root.to_buf()),
        }
    }

    /// A repository addressed through its git directory alone, which is how a
    /// mirrored copy with no working copy is inspected.
    #[must_use]
    pub fn in_git_directory(path: &AbsPath) -> Self {
        Self {
            location: Location::GitDir(path.to_buf()),
        }
    }

    fn git(&self, arguments: &[&str]) -> Result<String> {
        let all = self.arguments_addressing_this_repo(arguments)?;
        run_output_sync(
            "git",
            &all.iter().map(String::as_str).collect::<Vec<&str>>(),
        )
    }

    fn arguments_addressing_this_repo(&self, arguments: &[&str]) -> Result<Vec<String>> {
        let mut all = match &self.location {
            Location::Worktree(root) => vec!["-C".to_string(), require_utf8_path(root)?],
            Location::GitDir(path) => vec![format!("--git-dir={}", require_utf8_path(path)?)],
        };
        all.extend(arguments.iter().map(|argument| (*argument).to_string()));
        Ok(all)
    }

    /// # Errors
    /// Returns an error if `git remote get-url` fails.
    pub fn remote_url(&self, name: &str) -> Result<String> {
        self.git(&["remote", "get-url", name])
    }

    /// Every ref in the repository, loose and packed alike, sorted by name.
    ///
    /// # Errors
    /// Returns an error if `git for-each-ref` fails or emits an unreadable line.
    pub fn refs(&self) -> Result<Vec<Ref>> {
        let listing = self.git(&["for-each-ref", "--format=%(objectname) %(refname)"])?;
        let mut refs = listing
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let (target, name) = line
                    .split_once(' ')
                    .ok_or_else(|| Error::Parse(format!("unexpected for-each-ref line: {line}")))?;
                Ok(Ref {
                    name: name.parse()?,
                    target: target.parse()?,
                })
            })
            .collect::<Result<Vec<Ref>>>()?;
        refs.sort();
        Ok(refs)
    }

    /// # Errors
    /// Returns an error if `HEAD` cannot be resolved.
    pub fn head(&self) -> Result<Head> {
        match self.git(&["symbolic-ref", "--quiet", "HEAD"]) {
            Ok(name) => Ok(Head::Branch(name.parse()?)),
            Err(_) => Ok(Head::Detached(self.resolve("HEAD")?)),
        }
    }

    /// # Errors
    /// Returns an error if `revision` does not resolve to an object.
    pub fn resolve(&self, revision: &str) -> Result<ObjectId> {
        self.git(&["rev-parse", "--verify", revision])?.parse()
    }

    /// Walks every object reachable from `heads` but not from `excluded`,
    /// failing if any of them is absent from the object store.
    ///
    /// The commit graph is left unused: git takes a commit listed there as
    /// present without looking for the object.
    ///
    /// # Errors
    /// Returns an error if an object is missing or `git rev-list` fails.
    pub fn count_objects_reachable_from(
        &self,
        heads: &[ObjectId],
        excluded: &[ObjectId],
    ) -> Result<usize> {
        if heads.is_empty() {
            return Ok(0);
        }
        let mut arguments = vec![
            "-c".to_string(),
            "core.commitGraph=false".to_string(),
            "rev-list".to_string(),
            "--objects".to_string(),
        ];
        arguments.extend(heads.iter().map(ObjectId::to_string));
        arguments.push("--not".to_string());
        arguments.extend(excluded.iter().map(ObjectId::to_string));
        let borrowed: Vec<&str> = arguments.iter().map(String::as_str).collect();
        Ok(self.git(&borrowed)?.lines().count())
    }

    /// Points the index and working copy at `commit`, leaving `HEAD` for
    /// [`Repo::set_head`] to place.
    ///
    /// # Errors
    /// Returns an error if `git reset` fails.
    pub fn reset_hard(&self, commit: &ObjectId) -> Result<()> {
        self.git(&["reset", "--hard", commit.as_str()]).map(drop)
    }

    /// # Errors
    /// Returns an error if the ref update fails.
    pub fn set_head(&self, head: &Head) -> Result<()> {
        match head {
            Head::Branch(name) => self.git(&["symbolic-ref", "HEAD", name.as_str()]),
            Head::Detached(commit) => {
                self.git(&["update-ref", "--no-deref", "HEAD", commit.as_str()])
            }
        }?;
        Ok(())
    }

    /// # Errors
    /// Returns an error if `git status` fails.
    pub fn is_worktree_clean(&self) -> Result<bool> {
        Ok(self.git(&["status", "--porcelain"])?.is_empty())
    }
}

fn require_utf8_path(path: &AbsPath) -> Result<String> {
    path.as_path()
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| Error::Parse(format!("path is not utf-8: {path}")))
}

/// # Errors
/// Returns an error if `git --version` fails.
pub fn version() -> Result<ToolVersion> {
    Ok(ToolVersion::new(run_output_sync("git", &["--version"])?))
}
