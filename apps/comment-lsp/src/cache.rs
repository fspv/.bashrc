use std::fs;
use std::path::PathBuf;

use common::abs_path::{AbsPath, AbsPathBuf};
use common::rel_path::RelPath;
use common::{Error, Result, rel_path};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// One agent-written comment attached to a 1-based source line.
#[derive(Clone, Serialize, Deserialize)]
pub struct Comment {
    pub line: usize,
    pub comment: String,
}

pub fn default_root() -> Result<AbsPathBuf> {
    if let Some(xdg_cache_home) = std::env::var_os("XDG_CACHE_HOME") {
        return Ok(AbsPathBuf::new(PathBuf::from(xdg_cache_home))?.join(rel_path!("comment-lsp")));
    }
    let home = std::env::var_os("HOME").ok_or_else(|| Error::Parse("HOME is not set".into()))?;
    Ok(AbsPathBuf::new(PathBuf::from(home))?.join(rel_path!(".cache/comment-lsp")))
}

pub fn content_hash(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    format!("{digest:x}")
}

/// Cache entries mirror the project tree: `<root>/<relative path>/<hash>.json`.
pub fn comment_file(
    cache_root: &AbsPath,
    relative_path: &RelPath,
    hash: &str,
) -> Result<AbsPathBuf> {
    Ok(cache_root
        .join(relative_path)
        .join(RelPath::new(&format!("{hash}.json"))?))
}

pub fn load(path: &AbsPath) -> Option<Vec<Comment>> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn store(path: &AbsPath, comments: &[Comment]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let raw = serde_json::to_string_pretty(comments)
        .map_err(|source| Error::Parse(source.to_string()))?;
    fs::write(path, raw)?;
    Ok(())
}
