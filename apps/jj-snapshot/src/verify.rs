//! Checking that a generation contains everything it names.
//!
//! Only what is new is walked. Everything below `trunk()` arrived with the clone,
//! and everything a previous generation already proved — checked file by file to
//! still be in the repository — is shared with this one by hardlink, so re-reading
//! it would cost a minute of network round trips to learn nothing.

use common::abs_path::AbsPath;
use common::files;
use common::{Error, Result};
use git::{GitDirectory, ObjectId, Repo};
use jj::{JjDirectory, OperationId};
use serde::{Deserialize, Serialize};
use snapshot_store::GenerationId;

use crate::manifest::Manifest;

/// How far back a generation's own check reached.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verified {
    /// Every object ahead of `trunk()` was walked.
    Fully,
    /// Objects newer than what this generation already proved were walked; the
    /// rest is the same content, shared by hardlink.
    Since(GenerationId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    pub object_count: usize,
    pub scope: Verified,
}

/// The pointers a generation claims to hold content for.
#[derive(Debug, Clone)]
pub struct Expectation {
    pub operation_heads: Vec<OperationId>,
    pub mutable_heads: Vec<ObjectId>,
    /// Commits whose objects need no walking: `trunk()`, plus the heads of a
    /// generation this one shares its object store with.
    pub known_present: Vec<ObjectId>,
    pub scope: Verified,
}

impl Expectation {
    /// Everything ahead of `trunk()`, as the standalone `verify` command checks it.
    #[must_use]
    pub fn covering_everything_ahead_of_trunk(manifest: &Manifest) -> Self {
        Self {
            operation_heads: manifest.operation_heads.clone(),
            mutable_heads: manifest.mutable_heads.clone(),
            known_present: vec![manifest.trunk.clone()],
            scope: Verified::Fully,
        }
    }
}

/// Checks a generation by reading its own files in the store.
///
/// # Errors
/// Returns [`Error::State`] if an operation is absent, or a git error if any
/// object that should be reachable is missing.
pub fn generation(generation: &AbsPath, expected: &Expectation) -> Result<Checked> {
    require_operation_heads(generation, expected)?;
    walk_expected_objects(&GitDirectory::in_checkout(generation), expected)
}

/// Checks a generation whose object files have just been copied from the git
/// directory `source_git`, reading `source_git`'s copies of them rather than the
/// generation's own in the store.
///
/// Git walks a temporary git directory that has a symlink into `source_git` for
/// each object file the generation holds, and for nothing else, so an object file
/// the generation lacks is missing from the walk too. The name of an object file
/// pins its contents, which is what lets `source_git`'s file stand in for the
/// generation's. That is not so under `objects/info`, which is left out.
///
/// The generation's own files are walked after all if `source_git` no longer
/// holds each of them at the same size, which is the case after a copy that was
/// cut short and after a repack of the repository.
///
/// # Errors
/// Returns [`Error::State`] if an operation is absent, or a git error if any
/// object that should be reachable is missing.
pub fn generation_copied_from(
    generation: &AbsPath,
    source_git: &GitDirectory,
    expected: &Expectation,
) -> Result<Checked> {
    require_operation_heads(generation, expected)?;
    let generation_git = GitDirectory::in_checkout(generation);
    if !files::all_files_are_still_present_in(&generation_git.objects(), &source_git.objects())? {
        return walk_expected_objects(&generation_git, expected);
    }
    let temporary_checkout = tempfile::tempdir()?;
    let stand_in = GitDirectory::in_checkout(AbsPath::new(temporary_checkout.path())?);
    make_recognisable_as_a_repository(&stand_in)?;
    for object_file in files::list_files_below(&generation_git.objects())? {
        if object_file.as_path().starts_with("info") {
            continue;
        }
        let link = stand_in.objects().join(&object_file);
        if let Some(parent) = link.parent() {
            files::create_directory_and_parents(parent)?;
        }
        files::create_symlink_replacing_existing(
            source_git.objects().join(&object_file).as_path(),
            &link,
        )?;
    }
    walk_expected_objects(&stand_in, expected)
}

/// Gives the git directory `git` the `HEAD` and the `refs` directory without
/// which git does not treat a directory as a repository.
fn make_recognisable_as_a_repository(git: &GitDirectory) -> Result<()> {
    files::write_file_creating_parents(&git.head(), b"ref: refs/heads/main\n")?;
    files::create_directory_and_parents(&git.loose_refs())
}

/// Fails unless `generation` contains every operation head `expected` names.
fn require_operation_heads(generation: &AbsPath, expected: &Expectation) -> Result<()> {
    let jj_state = JjDirectory::in_checkout(generation);
    for operation in &expected.operation_heads {
        if !jj_state.operation(operation)?.as_path().exists() {
            return Err(Error::State(format!(
                "{generation} names operation {operation} but does not contain it"
            )));
        }
    }
    Ok(())
}

/// Walks the objects `expected` names in the object store of `git`, failing if
/// one of them is missing.
fn walk_expected_objects(git: &GitDirectory, expected: &Expectation) -> Result<Checked> {
    let object_count = Repo::in_git_directory(git.path())
        .count_objects_reachable_from(&expected.mutable_heads, &expected.known_present)?;
    Ok(Checked {
        object_count,
        scope: expected.scope.clone(),
    })
}
