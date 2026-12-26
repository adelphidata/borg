//! Where the content of artifacts is kept: one file per version under
//! `artifacts/<id>/` in the Borg's home, so it travels with the home's
//! snapshots and outlives the conversation it was made in.
//!
//! Ids are written as [`crate::published::letters`], for the reason given
//! there: an id reaches the person through the model, and a redactor on the
//! way must find nothing in it that reads as a number.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::Kind;
use crate::config::Config;

/// What a version's file is called on disk is its name and this. A snapshot
/// of the home leaves out files by name, and a version must not be one.
const ON_DISK_SUFFIX: &str = ".pub";

/// Where this Borg keeps the content of its artifacts.
pub fn dir() -> Result<PathBuf> {
    Ok(Config::data_dir()?.join("artifacts"))
}

pub fn new_id() -> String {
    crate::published::letters(uuid::Uuid::new_v4().as_bytes())
}

/// Whether `id` is one of ours. Ids come from links and from models, so this
/// is checked before one touches the disk.
pub fn is_id(id: &str) -> bool {
    crate::published::is_id(id)
}

fn version_path(root: &Path, id: &str, version: i64, kind: Kind) -> PathBuf {
    root.join(id)
        .join(format!("v{version}.{}{ON_DISK_SUFFIX}", kind.extension()))
}

pub(super) fn write(root: &Path, id: &str, version: i64, kind: Kind, bytes: &[u8]) -> Result<()> {
    let path = version_path(root, id, version, kind);
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    std::fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))
}

/// Keep `bytes` beside an artifact's versions until its version number is
/// known. Returns where they wait.
pub(super) fn write_pending(root: &Path, id: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dir = root.join(id);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("pending-{}.tmp", uuid::Uuid::new_v4().simple()));
    std::fs::write(&path, bytes).with_context(|| format!("write {}", path.display()))?;
    Ok(path)
}

/// Give content that waited its place as `version`.
pub(super) fn keep_pending(
    root: &Path,
    pending: &Path,
    id: &str,
    version: i64,
    kind: Kind,
) -> Result<()> {
    let path = version_path(root, id, version, kind);
    std::fs::rename(pending, &path).with_context(|| format!("keep {}", path.display()))
}

/// The content of one version, if it is kept.
pub(super) fn read(root: &Path, id: &str, version: i64, kind: Kind) -> Option<Vec<u8>> {
    if !is_id(id) || version < 1 {
        return None;
    }
    std::fs::read(version_path(root, id, version, kind)).ok()
}

pub(super) fn remove_version(root: &Path, id: &str, version: i64, kind: Kind) {
    let _ = std::fs::remove_file(version_path(root, id, version, kind));
}

/// Remove everything kept for an artifact.
pub(super) fn remove(root: &Path, id: &str) {
    if is_id(id) {
        let _ = std::fs::remove_dir_all(root.join(id));
    }
}
