use std::borrow::Borrow;
use std::ffi::OsStr;
use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ref_cast::{RefCastCustom, ref_cast_custom};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::rel_path::RelPath;
use crate::{Error, Result};

#[repr(transparent)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, RefCastCustom)]
pub struct AbsPath(Path);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AbsPathBuf(PathBuf);

impl AbsPath {
    #[ref_cast_custom]
    const fn unchecked_new(path: &Path) -> &Self;

    /// # Errors
    /// Returns [`Error::NotAbsolute`] if the path does not start with `/`.
    pub fn new<P: AsRef<Path> + ?Sized>(path: &P) -> Result<&Self> {
        let path = path.as_ref();
        if !path.is_absolute() {
            return Err(Error::NotAbsolute(path.to_path_buf()));
        }
        Ok(Self::unchecked_new(path))
    }

    #[must_use]
    pub const fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn to_buf(&self) -> AbsPathBuf {
        AbsPathBuf(self.0.to_path_buf())
    }

    #[must_use]
    pub fn join(&self, relative: &RelPath) -> AbsPathBuf {
        if relative.as_path().as_os_str().is_empty() {
            return self.to_buf();
        }
        AbsPathBuf(self.0.join(relative))
    }

    /// `None` only for `/`.
    #[must_use]
    pub fn parent(&self) -> Option<&Self> {
        self.0.parent().map(Self::unchecked_new)
    }

    /// `None` if `self` is not below `base`, or the rest has a `.` or `..` component.
    #[must_use]
    pub fn strip_prefix(&self, base: &Self) -> Option<&RelPath> {
        let rest = self.0.strip_prefix(&base.0).ok()?;
        RelPath::new(rest).ok()
    }

    #[must_use]
    pub fn with_extension<S: AsRef<OsStr>>(&self, extension: S) -> AbsPathBuf {
        AbsPathBuf(self.0.with_extension(extension))
    }
}

impl AbsPathBuf {
    /// # Errors
    /// Returns [`Error::NotAbsolute`] if the path does not start with `/`.
    pub fn new(path: PathBuf) -> Result<Self> {
        AbsPath::new(&path)?;
        Ok(Self(path))
    }

    /// Makes a relative path absolute against the current directory, without
    /// touching the filesystem, so `..` and symlinks are kept as written.
    ///
    /// # Errors
    /// Returns [`Error::File`] if the path is empty or the current directory is gone.
    pub fn resolve(path: &Path) -> Result<Self> {
        std::path::absolute(path)
            .map(Self)
            .map_err(|source| Error::File {
                operation: "resolve",
                path: path.to_path_buf(),
                source,
            })
    }

    /// # Errors
    /// Returns [`Error::Io`] if the current directory is gone.
    pub fn current_dir() -> Result<Self> {
        Self::new(std::env::current_dir()?)
    }
}

impl Deref for AbsPathBuf {
    type Target = AbsPath;

    fn deref(&self) -> &AbsPath {
        AbsPath::unchecked_new(&self.0)
    }
}

impl Borrow<AbsPath> for AbsPathBuf {
    fn borrow(&self) -> &AbsPath {
        self
    }
}

impl AsRef<AbsPath> for AbsPathBuf {
    fn as_ref(&self) -> &AbsPath {
        self
    }
}

impl AsRef<Path> for AbsPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for AbsPathBuf {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl fmt::Display for AbsPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

impl fmt::Display for AbsPathBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

/// Resolves relative input against the current directory, so command-line
/// arguments can be given either way.
impl FromStr for AbsPathBuf {
    type Err = Error;

    fn from_str(path: &str) -> Result<Self> {
        Self::resolve(Path::new(path))
    }
}

impl Serialize for AbsPathBuf {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AbsPathBuf {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::new(PathBuf::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::str::FromStr;

    use crate::Result;
    use crate::abs_path::{AbsPath, AbsPathBuf};
    use crate::rel_path::RelPath;

    #[test]
    fn rejects_a_relative_path() {
        assert!(AbsPath::new("home/user").is_err());
    }

    #[test]
    fn parsing_resolves_a_relative_path_against_the_current_directory() -> Result<()> {
        assert_eq!(
            AbsPathBuf::current_dir()?.join(RelPath::new("store")?),
            AbsPathBuf::from_str("store")?
        );
        Ok(())
    }

    #[test]
    fn joins_a_relative_path() -> Result<()> {
        let home = AbsPath::new("/home/user")?;

        assert_eq!(
            Path::new("/home/user/.cache"),
            home.join(RelPath::new(".cache")?).as_path()
        );
        assert_eq!(home.to_buf(), home.join(RelPath::new("")?));
        Ok(())
    }

    #[test]
    fn the_root_has_no_parent() -> Result<()> {
        assert_eq!(None, AbsPath::new("/")?.parent());
        Ok(())
    }

    #[test]
    fn strips_a_prefix_into_a_relative_path() -> Result<()> {
        let file = AbsPath::new("/project/src/lib.rs")?;

        assert_eq!(
            Some(RelPath::new("src/lib.rs")?),
            file.strip_prefix(AbsPath::new("/project")?)
        );
        assert_eq!(None, file.strip_prefix(AbsPath::new("/other")?));
        Ok(())
    }

    #[test]
    fn deserializing_rejects_a_relative_path() {
        assert!(serde_json::from_str::<AbsPathBuf>(r#""relative""#).is_err());
    }

    #[test]
    #[expect(clippy::unwrap_used)]
    fn serde_round_trips() -> Result<()> {
        let path = AbsPath::new("/var/lib/store")?.to_buf();
        let json = serde_json::to_string(&path).unwrap();

        assert_eq!(r#""/var/lib/store""#, json);
        assert_eq!(path, serde_json::from_str::<AbsPathBuf>(&json).unwrap());
        Ok(())
    }
}
