use std::borrow::Borrow;
use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ref_cast::{RefCastCustom, ref_cast_custom};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::{Error, Result};

/// A relative path with no empty, `.` or `..` components, so joining it onto a
/// directory can never leave that directory. The empty path is allowed.
#[repr(transparent)]
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, Hash, RefCastCustom)]
pub struct RelPath(Path);

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPathBuf(PathBuf);

/// A [`RelPath`] from a string literal, checked when the code is compiled.
#[macro_export]
macro_rules! rel_path {
    ($path:literal) => {{
        const _: () = assert!(
            $crate::rel_path::is_normalized_relative(str::as_bytes($path)),
            "not a relative path without empty, `.` or `..` components"
        );
        $crate::rel_path::RelPath::from_checked_literal($path)
    }};
}

#[doc(hidden)]
#[must_use]
pub const fn is_normalized_relative(path: &[u8]) -> bool {
    if path.is_empty() {
        return true;
    }
    let mut remaining = path;
    let mut component_length = 0;
    let mut component_dots = 0;
    loop {
        match remaining {
            [] | [b'/', ..] => {
                if component_length == 0
                    || (component_dots == component_length && component_length <= 2)
                {
                    return false;
                }
                let [_, rest @ ..] = remaining else {
                    return true;
                };
                remaining = rest;
                component_length = 0;
                component_dots = 0;
            }
            [byte, rest @ ..] => {
                component_length += 1;
                if *byte == b'.' {
                    component_dots += 1;
                }
                remaining = rest;
            }
        }
    }
}

impl RelPath {
    #[ref_cast_custom]
    const fn unchecked_new(path: &Path) -> &Self;

    #[doc(hidden)]
    #[must_use]
    pub fn from_checked_literal(path: &'static str) -> &'static Self {
        Self::unchecked_new(Path::new(path))
    }

    /// # Errors
    /// Returns [`Error::NotRelative`] if the path starts with `/` or has an empty,
    /// `.` or `..` component.
    pub fn new<P: AsRef<Path> + ?Sized>(path: &P) -> Result<&Self> {
        let path = path.as_ref();
        if !is_normalized_relative(path.as_os_str().as_encoded_bytes()) {
            return Err(Error::NotRelative(path.to_path_buf()));
        }
        Ok(Self::unchecked_new(path))
    }

    #[must_use]
    pub const fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn to_buf(&self) -> RelPathBuf {
        RelPathBuf(self.0.to_path_buf())
    }

    #[must_use]
    pub fn join(&self, other: &Self) -> RelPathBuf {
        if other.0.as_os_str().is_empty() {
            return self.to_buf();
        }
        RelPathBuf(self.0.join(&other.0))
    }
}

impl RelPathBuf {
    /// # Errors
    /// Returns [`Error::NotRelative`] if the path starts with `/` or has an empty,
    /// `.` or `..` component.
    pub fn new(path: PathBuf) -> Result<Self> {
        RelPath::new(&path)?;
        Ok(Self(path))
    }
}

impl Deref for RelPathBuf {
    type Target = RelPath;

    fn deref(&self) -> &RelPath {
        RelPath::unchecked_new(&self.0)
    }
}

impl Borrow<RelPath> for RelPathBuf {
    fn borrow(&self) -> &RelPath {
        self
    }
}

impl AsRef<RelPath> for RelPathBuf {
    fn as_ref(&self) -> &RelPath {
        self
    }
}

impl AsRef<Path> for RelPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for RelPathBuf {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

impl fmt::Display for RelPathBuf {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.display().fmt(f)
    }
}

impl FromStr for RelPathBuf {
    type Err = Error;

    fn from_str(path: &str) -> Result<Self> {
        Self::new(PathBuf::from(path))
    }
}

impl Serialize for RelPathBuf {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RelPathBuf {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Self::new(PathBuf::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;
    use std::path::Path;

    use crate::Result;
    use crate::rel_path::{RelPath, RelPathBuf};

    #[test]
    fn accepts_normalized_relative_paths() {
        assert!(RelPath::new("").is_ok());
        assert!(RelPath::new("refs/heads/main").is_ok());
        assert!(RelPath::new(OsStr::from_bytes(b"non/\xff/utf8")).is_ok());
    }

    #[test]
    fn rejects_paths_that_could_escape_or_are_not_normalized() {
        assert!(RelPath::new("/etc/passwd").is_err());
        assert!(RelPath::new("..").is_err());
        assert!(RelPath::new("a/../b").is_err());
        assert!(RelPath::new("./a").is_err());
        assert!(RelPath::new("a//b").is_err());
        assert!(RelPath::new("a/").is_err());
    }

    #[test]
    fn accepts_names_made_only_of_dots_beyond_two() {
        assert!(RelPath::new("...").is_ok());
    }

    #[test]
    fn the_literal_macro_builds_the_same_path_as_new() -> Result<()> {
        assert_eq!(
            RelPath::new("objects/pack")?,
            crate::rel_path!("objects/pack")
        );
        Ok(())
    }

    #[test]
    fn joining_an_empty_path_adds_no_trailing_slash() -> Result<()> {
        let refs = RelPath::new("refs")?;

        assert_eq!(Path::new("refs"), refs.join(RelPath::new("")?).as_path());
        assert_eq!(Path::new("refs"), RelPath::new("")?.join(refs).as_path());
        assert_eq!(
            Path::new("refs/heads"),
            refs.join(RelPath::new("heads")?).as_path()
        );
        Ok(())
    }

    #[test]
    fn deserializing_rejects_an_absolute_path() {
        assert!(serde_json::from_str::<RelPathBuf>(r#""/etc""#).is_err());
    }

    #[test]
    #[expect(clippy::unwrap_used)]
    fn serde_round_trips() -> Result<()> {
        let path = RelPath::new("src/lib.rs")?.to_buf();
        let json = serde_json::to_string(&path).unwrap();

        assert_eq!(r#""src/lib.rs""#, json);
        assert_eq!(path, serde_json::from_str::<RelPathBuf>(&json).unwrap());
        Ok(())
    }
}
