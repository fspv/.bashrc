//! A store of point-in-time generations on durable storage.
//!
//! A generation is only ever published by renaming a fully written staging
//! directory into place and then atomically re-pointing `current` at it, so an
//! interrupted run can never damage the last good generation.

use std::fmt;
use std::path::Path;
use std::str::FromStr;

use common::abs_path::{AbsPath, AbsPathBuf};
use common::files;
use common::rel_path::RelPath;
use common::{Error, Hostname, Result, rel_path};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

pub mod retention;

pub use retention::Retention;

const STAGING_PREFIX: &str = ".incomplete-";

/// The directory a store lives in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreRoot(AbsPathBuf);

impl StoreRoot {
    #[must_use]
    pub fn path(&self) -> &AbsPath {
        &self.0
    }
}

impl From<AbsPathBuf> for StoreRoot {
    fn from(path: AbsPathBuf) -> Self {
        Self(path)
    }
}

impl FromStr for StoreRoot {
    type Err = Error;

    fn from_str(path: &str) -> Result<Self> {
        AbsPathBuf::from_str(path).map(Self)
    }
}

impl fmt::Display for StoreRoot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Identifies a generation by the second at which it was started. Its `Display`
/// form is an RFC 3339 timestamp, which is also the directory name and sorts
/// chronologically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct GenerationId(Timestamp);

impl GenerationId {
    #[must_use]
    pub fn at(moment: Timestamp) -> Self {
        Self(moment - SignedDuration::from_nanos(moment.subsec_nanosecond().into()))
    }

    #[must_use]
    pub fn now() -> Self {
        Self::at(Timestamp::now())
    }

    #[must_use]
    pub const fn moment(&self) -> Timestamp {
        self.0
    }
}

impl fmt::Display for GenerationId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:.0}", self.0)
    }
}

impl FromStr for GenerationId {
    type Err = Error;

    fn from_str(text: &str) -> Result<Self> {
        text.parse::<Timestamp>()
            .map(Self::at)
            .map_err(|_| Error::Parse(format!("`{text}` is not a generation id")))
    }
}

impl TryFrom<String> for GenerationId {
    type Error = Error;

    fn try_from(text: String) -> Result<Self> {
        text.parse()
    }
}

impl From<GenerationId> for String {
    fn from(id: GenerationId) -> Self {
        id.to_string()
    }
}

/// A published generation.
#[derive(Debug, Clone)]
pub struct Generation {
    id: GenerationId,
    path: AbsPathBuf,
}

impl Generation {
    #[must_use]
    pub const fn id(&self) -> GenerationId {
        self.id
    }

    #[must_use]
    pub fn path(&self) -> &AbsPath {
        &self.path
    }
}

/// A generation being written.
///
/// It becomes visible only through [`Staging::publish`]; if the run dies first
/// the directory is left behind for inspection, and the store keeps serving the
/// previous generation.
#[derive(Debug)]
pub struct Staging {
    id: GenerationId,
    path: AbsPathBuf,
    store: AbsPathBuf,
}

impl Staging {
    #[must_use]
    pub const fn id(&self) -> GenerationId {
        self.id
    }

    #[must_use]
    pub fn path(&self) -> &AbsPath {
        &self.path
    }

    /// Renames the staging directory into place and re-points `current` at it.
    ///
    /// # Errors
    /// Returns [`Error::File`] if either rename fails.
    pub fn publish(self) -> Result<Generation> {
        let published = self.store.join(RelPath::new(&self.id.to_string())?);
        files::rename(&self.path, &published)?;

        let pending = self.store.join(rel_path!(".current-pending"));
        files::create_symlink_replacing_existing(Path::new(&self.id.to_string()), &pending)?;
        files::rename(&pending, &self.store.join(rel_path!("current")))?;

        Ok(Generation {
            id: self.id,
            path: published,
        })
    }
}

/// Whoever holds the store lock, so a refusal names the process to look at.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Holder {
    pub host: Hostname,
    pub pid: u32,
    pub since: Timestamp,
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} pid {} since {:.0}", self.host, self.pid, self.since)
    }
}

/// Exclusive access to a store, released on drop.
///
/// A process that dies without dropping it leaves the lock behind on purpose:
/// the next run then fails loudly instead of writing alongside a run whose state
/// is unknown.
#[derive(Debug)]
pub struct Lock {
    path: AbsPathBuf,
}

impl Drop for Lock {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.path) {
            tracing::warn!("failed to release {}: {error}", self.path);
        }
    }
}

#[derive(Debug, Clone)]
pub struct Store {
    root: StoreRoot,
}

impl Store {
    /// # Errors
    /// Returns [`Error::State`] if the root is not an existing directory.
    pub fn open(root: StoreRoot) -> Result<Self> {
        if root.path().as_path().is_dir() {
            Ok(Self { root })
        } else {
            Err(Error::State(format!(
                "`{root}` is not a directory; create it to initialise the store"
            )))
        }
    }

    #[must_use]
    pub const fn root(&self) -> &StoreRoot {
        &self.root
    }

    /// Published generations, oldest first.
    ///
    /// # Errors
    /// Returns [`Error::File`] if the store cannot be listed.
    pub fn generations(&self) -> Result<Vec<Generation>> {
        let mut generations: Vec<Generation> = self
            .entry_names()?
            .iter()
            .filter_map(|name| name.parse::<GenerationId>().ok())
            .map(|id| self.generation_at(id))
            .collect::<Result<_>>()?;
        generations.sort_by_key(Generation::id);
        Ok(generations)
    }

    /// Staging directories left behind by runs that did not finish.
    ///
    /// # Errors
    /// Returns [`Error::File`] if the store cannot be listed.
    pub fn unfinished_staging_directories(&self) -> Result<Vec<AbsPathBuf>> {
        self.entry_names()?
            .iter()
            .filter(|name| name.starts_with(STAGING_PREFIX))
            .map(|name| Ok(self.root.path().join(RelPath::new(name)?)))
            .collect()
    }

    /// # Errors
    /// Returns [`Error::File`] if `current` exists but cannot be read, or
    /// [`Error::Parse`] if it does not name a generation.
    pub fn current_generation(&self) -> Result<Option<Generation>> {
        let link = self.root.path().join(rel_path!("current"));
        if files::read_metadata_without_following_symlinks(&link).is_err() {
            return Ok(None);
        }
        let target = files::read_symlink_target(&link)?;
        let name = target
            .to_str()
            .ok_or_else(|| Error::Parse(format!("`{}` is not utf-8", target.display())))?;
        self.find_generation(name.parse()?).map(Some)
    }

    /// # Errors
    /// Returns [`Error::State`] if the generation is not in the store.
    pub fn find_generation(&self, id: GenerationId) -> Result<Generation> {
        let generation = self.generation_at(id)?;
        if generation.path.as_path().is_dir() {
            Ok(generation)
        } else {
            Err(Error::State(format!(
                "generation {id} is not in {}",
                self.root
            )))
        }
    }

    /// # Errors
    /// Returns [`Error::State`] naming the [`Holder`] if the store is already
    /// locked, including by a run that crashed.
    pub fn lock(&self) -> Result<Lock> {
        let path = self.lock_path();
        let holder = Holder {
            host: Hostname::of_this_machine()?,
            pid: std::process::id(),
            since: Timestamp::now(),
        };
        let recorded = toml::to_string(&holder)
            .map_err(|error| Error::State(format!("cannot record the lock holder: {error}")))?;
        if files::write_file_if_absent(&path, recorded.as_bytes())? {
            return Ok(Lock { path });
        }
        let current = self.lock_holder()?.map_or_else(
            || "a run that has just released it".to_string(),
            |holder| holder.to_string(),
        );
        Err(Error::State(format!(
            "store is locked by {current}: run `snapshot-store unlock` once that run is known to be gone"
        )))
    }

    /// # Errors
    /// Returns an error if the lock file exists but cannot be read.
    pub fn lock_holder(&self) -> Result<Option<Holder>> {
        let path = self.lock_path();
        if files::read_metadata_without_following_symlinks(&path).is_err() {
            return Ok(None);
        }
        let recorded = files::read_file_text(&path)?;
        toml::from_str(&recorded)
            .map(Some)
            .map_err(|error| Error::Parse(format!("cannot read {path}: {error}")))
    }

    /// Removes the lock file, for one left behind by a run that died.
    ///
    /// # Errors
    /// Returns [`Error::File`] if the lock file cannot be removed.
    pub fn discard_lock(&self) -> Result<()> {
        files::remove_file_or_directory_if_present(&self.lock_path())
    }

    /// Generations are identified to the second, so at most one can be taken per
    /// second.
    ///
    /// # Errors
    /// Returns [`Error::State`] if `id` is already published, or [`Error::File`]
    /// if a staging directory for it exists or cannot be created.
    pub fn stage(&self, id: GenerationId) -> Result<Staging> {
        if self.generation_at(id)?.path.as_path().exists() {
            return Err(Error::State(format!(
                "generation {id} is already in {}",
                self.root
            )));
        }
        let path = self
            .root
            .path()
            .join(RelPath::new(&format!("{STAGING_PREFIX}{id}"))?);
        std::fs::create_dir(&path).map_err(|source| Error::File {
            operation: "create",
            path: path.as_path().to_path_buf(),
            source,
        })?;
        Ok(Staging {
            id,
            path,
            store: self.root.path().to_buf(),
        })
    }

    /// Removes the generations `retention` does not keep, never the current one.
    ///
    /// # Errors
    /// Returns [`Error::File`] if a generation cannot be removed.
    pub fn prune(&self, retention: &Retention, now: Timestamp) -> Result<Vec<GenerationId>> {
        let published: Vec<GenerationId> = self.generations()?.iter().map(Generation::id).collect();
        let current = self.current_generation()?.as_ref().map(Generation::id);
        let mut removed = Vec::new();
        for id in retention.expired(&published, now) {
            if Some(id) == current {
                continue;
            }
            let trash_path = self
                .root
                .path()
                .join(RelPath::new(&format!(".trash-{id}"))?);
            files::rename(&self.generation_at(id)?.path, &trash_path)?;
            files::remove_directory_if_present(&trash_path)?;
            removed.push(id);
        }
        Ok(removed)
    }

    fn generation_at(&self, id: GenerationId) -> Result<Generation> {
        Ok(Generation {
            id,
            path: self.root.path().join(RelPath::new(&id.to_string())?),
        })
    }

    fn lock_path(&self) -> AbsPathBuf {
        self.root.path().join(rel_path!(".lock"))
    }

    fn entry_names(&self) -> Result<Vec<String>> {
        Ok(files::list_directory(self.root.path())?
            .iter()
            .filter_map(|name| name.as_path().to_str().map(str::to_string))
            .collect())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use common::abs_path::AbsPathBuf;
    use common::rel_path;
    use jiff::{SignedDuration, Timestamp};

    use super::{GenerationId, Store, StoreRoot};

    fn store() -> (tempfile::TempDir, Store) {
        let root = tempfile::tempdir().unwrap();
        let store = Store::open(StoreRoot::from(
            AbsPathBuf::new(root.path().to_path_buf()).unwrap(),
        ))
        .unwrap();
        (root, store)
    }

    fn fixed_now() -> Timestamp {
        Timestamp::from_second(1_800_000_000).unwrap()
    }

    #[test]
    fn generation_ids_round_trip_through_their_directory_name() {
        let id = GenerationId::at(fixed_now());
        assert_eq!(id.to_string(), "2027-01-15T08:00:00Z");
        assert_eq!(id.to_string().parse::<GenerationId>().unwrap(), id);
        assert_eq!(
            "2027-01-15T08:00:00.5Z".parse::<GenerationId>().unwrap(),
            id,
            "parsing truncates to the second, as directory names do"
        );
    }

    #[test]
    fn publishing_moves_the_staging_directory_and_advances_current() {
        let (_root, store) = store();
        let id = GenerationId::now();
        let staging = store.stage(id).unwrap();
        std::fs::write(
            staging.path().join(rel_path!("manifest.toml")),
            "generation = 1",
        )
        .unwrap();

        let generation = staging.publish().unwrap();

        assert_eq!(generation.id(), id);
        assert_eq!(store.current_generation().unwrap().unwrap().id(), id);
        assert_eq!(
            store.unfinished_staging_directories().unwrap(),
            Vec::<AbsPathBuf>::new()
        );
        assert!(
            generation
                .path()
                .join(rel_path!("manifest.toml"))
                .as_path()
                .is_file()
        );
    }

    #[test]
    fn an_unpublished_generation_is_invisible_and_leaves_current_alone() {
        let (_root, store) = store();
        let published = store.stage(GenerationId::now()).unwrap().publish().unwrap();

        let abandoned = store
            .stage(GenerationId::at(
                Timestamp::now() + SignedDuration::from_secs(30),
            ))
            .unwrap();
        std::fs::write(abandoned.path().join(rel_path!("half-written")), "...").unwrap();
        drop(abandoned);

        assert_eq!(
            store.current_generation().unwrap().unwrap().id(),
            published.id()
        );
        assert_eq!(store.generations().unwrap().len(), 1);
        assert_eq!(store.unfinished_staging_directories().unwrap().len(), 1);
    }

    #[test]
    fn a_second_lock_is_refused_and_names_the_holder() {
        let (_root, store) = store();
        let held = store.lock().unwrap();

        let refused = store.lock().unwrap_err().to_string();
        assert!(refused.contains("locked by"));
        assert!(refused.contains(&std::process::id().to_string()));
        assert_eq!(
            store.lock_holder().unwrap().unwrap().pid,
            std::process::id()
        );

        drop(held);
        assert!(store.lock_holder().unwrap().is_none());
        assert!(store.lock().is_ok());
    }

    #[test]
    fn discarding_the_lock_lets_the_next_run_proceed() {
        let (_root, store) = store();
        std::mem::forget(store.lock().unwrap());

        store.discard_lock().unwrap();

        assert!(store.lock_holder().unwrap().is_none());
    }

    #[test]
    fn pruning_keeps_the_current_generation_even_when_it_has_expired() {
        let (_root, store) = store();
        let now = fixed_now();
        let newest = GenerationId::at(now - SignedDuration::from_hours(24 * 400));
        let middle = GenerationId::at(now - SignedDuration::from_hours(24 * 401));
        let oldest = GenerationId::at(now - SignedDuration::from_hours(24 * 402));
        store.stage(newest).unwrap().publish().unwrap();
        store.stage(middle).unwrap().publish().unwrap();
        store.stage(oldest).unwrap().publish().unwrap();

        let removed = store.prune(&super::Retention::default(), now).unwrap();

        assert_eq!(removed, vec![middle]);
        assert_eq!(store.current_generation().unwrap().unwrap().id(), oldest);
        assert_eq!(store.generations().unwrap().len(), 2);
    }
}
