//! Filesystem applicator — takes parsed patches and applies them to disk.

use anyhow::{bail, Context, Result};
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use tracing::{debug, info, warn};

use crate::fs_atomic::UTF8_BOM;
use crate::parser::{Hunk, Patch, PatchOperation};
use crate::seek_sequence::{find_nearest_context, seek_sequence, MatchOutcome};

/// Maximum size (in bytes) for any single file created or modified by a patch.
/// 10 MB caps disk exhaustion from runaway LLM patches while staying well above
/// any legitimate source file.
const MAX_PATCH_FILE_SIZE: usize = 10 * 1024 * 1024;

/// Categorized list of files affected by a patch application.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AffectedPaths {
    /// Files that were newly created.
    pub added: Vec<String>,
    /// Files that were updated in place.
    pub modified: Vec<String>,
    /// Files that were removed.
    pub deleted: Vec<String>,
    /// Files that were moved (from, to).
    pub moved: Vec<(String, String)>,
    /// Files whose update op was a no-op because every hunk's post-patch
    /// text was already present — the #1 real-world patch-failure class is
    /// re-sending an applied patch, and success-as-no-op breaks the
    /// re-read/re-patch loop that an error here would cause.
    pub already_applied: Vec<String>,
}

impl AffectedPaths {
    /// Format as a human-readable summary with prefixed lines.
    pub fn format_summary(&self) -> String {
        let mut lines = Vec::new();
        for p in &self.added {
            lines.push(format!("A {p}"));
        }
        for p in &self.modified {
            lines.push(format!("M {p}"));
        }
        for p in &self.deleted {
            lines.push(format!("D {p}"));
        }
        for (from, to) in &self.moved {
            lines.push(format!("R {from} \u{2192} {to}"));
        }
        for p in &self.already_applied {
            lines.push(format!("= {p} (already applied — no changes made)"));
        }
        lines.join("\n")
    }
}

/// Successful patch application details.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyPatchResult {
    /// Files affected by the patch.
    pub affected: AffectedPaths,
    /// Unified-diff style rendering of applied changes.
    pub diff: String,
}

impl ApplyPatchResult {
    /// Format the affected paths summary.
    pub fn format_summary(&self) -> String {
        self.affected.format_summary()
    }
}

impl Deref for ApplyPatchResult {
    type Target = AffectedPaths;

    fn deref(&self) -> &Self::Target {
        &self.affected
    }
}

/// Validate that `path` stays within `base_dir` after canonicalization, and
/// return the resolved absolute path.
///
/// The resolved path is the caller's dedup key: two operations can spell the
/// same file differently (`a.txt` and `./a.txt`, or a symlink and its target)
/// and only the resolved form reveals that they collide. It is deliberately
/// *not* used as the write path — [`reject_symlink`] must still see the
/// literal spelling, or a patch that writes through a symlink would resolve to
/// the target and slip past that guard.
///
/// NOTE: This function enforces base_dir containment. Cross-directory support
/// is handled at the tool handler layer by setting base_dir="/" and pre-validating
/// paths against blocked_paths. Do not loosen this check here.
fn validate_patch_path(path: &str, base_dir: &Path) -> Result<PathBuf> {
    if path.is_empty() {
        bail!("Empty file path in patch operation");
    }
    let full = base_dir.join(path);
    let canonical_base = std::fs::canonicalize(base_dir).with_context(|| {
        format!(
            "Failed to canonicalize base directory: {}",
            base_dir.display()
        )
    })?;
    let resolved = if full.exists() {
        std::fs::canonicalize(&full)?
    } else {
        let mut existing = full;
        let mut tail = Vec::new();
        while !existing.exists() {
            if let Some(file_name) = existing.file_name() {
                tail.push(file_name.to_os_string());
            } else {
                break;
            }
            if let Some(parent) = existing.parent() {
                existing = parent.to_path_buf();
            } else {
                break;
            }
        }
        let mut resolved = if existing.exists() {
            std::fs::canonicalize(&existing)?
        } else {
            existing
        };
        for component in tail.into_iter().rev() {
            resolved = resolved.join(component);
        }
        resolved
    };
    if !resolved.starts_with(&canonical_base) {
        bail!("Path traversal detected: '{path}' escapes base directory");
    }
    Ok(resolved)
}

/// What a single patch operation does to one file.
#[derive(Clone, Copy)]
enum TargetRole {
    /// The file's content is produced: an add, an in-place update, or a move
    /// destination.
    Written,
    /// The file ceases to exist: a delete, or the source side of a move.
    Removed,
}

impl TargetRole {
    fn verb(self) -> &'static str {
        match self {
            Self::Written => "write",
            Self::Removed => "remove",
        }
    }
}

/// Tracks which file each operation has already written or removed, keyed by
/// resolved path.
#[derive(Default)]
struct ClaimedTargets {
    written: HashMap<PathBuf, String>,
    removed: HashMap<PathBuf, String>,
}

impl ClaimedTargets {
    /// Record that the operation spelled `literal` plays `role` for `resolved`.
    ///
    /// Rejects only the two genuinely incoherent cases: writing one file twice,
    /// or removing it twice. Both are silent data loss today, because the
    /// overlay is keyed by the *literal* spelling — `a.txt` and `./a.txt` (or a
    /// symlink and its target) occupy separate entries, so each operation
    /// derives its content from the pre-patch file and the later write discards
    /// the earlier one. [`commit_prepared_patch`] compounds it by snapshotting
    /// the file twice for rollback, the second time after the first write has
    /// already landed.
    ///
    /// A file may still be removed and then written, or written and then
    /// removed. That is what makes a move chain (`a`→`b`, `c`→`a`) legal: `a`
    /// is a move source and then a move destination, which is coherent and
    /// applies in order.
    fn claim(
        &mut self,
        role: TargetRole,
        resolved: PathBuf,
        literal: &str,
    ) -> std::result::Result<(), String> {
        let slot = match role {
            TargetRole::Written => &mut self.written,
            TargetRole::Removed => &mut self.removed,
        };
        match slot.get(&resolved) {
            Some(first) if first == literal => {
                Err(format!("Multiple operations {} '{literal}'", role.verb()))
            }
            Some(first) => Err(format!(
                "Multiple operations {} the same file: '{first}' and '{literal}'",
                role.verb()
            )),
            None => {
                slot.insert(resolved, literal.to_string());
                Ok(())
            }
        }
    }
}

/// Snapshot of a file's state before patch application, for rollback.
enum FileSnapshot {
    /// File existed with this content and these permissions. The writer
    /// keeps the mode of a file it overwrites, but a file the patch deleted
    /// or moved away is created anew on rollback and would come back without
    /// its exec bit.
    Existed {
        content: String,
        permissions: std::fs::Permissions,
    },
    /// File did not exist (was created by the patch).
    DidNotExist,
    /// The entry was a symbolic link with this target. Rollback recreates
    /// the link itself; the target is never read or written.
    #[cfg(unix)]
    Symlink(PathBuf),
}

enum CommitAction {
    Write {
        path: String,
        content: String,
        /// Whether the original on-disk file began with a UTF-8 BOM that must
        /// be re-prepended when this content is written. Content is held
        /// BOM-free in memory so hunk matching stays exact.
        had_bom: bool,
    },
    Delete {
        path: String,
    },
}

struct PreparedPatch {
    result: ApplyPatchResult,
    actions: Vec<CommitAction>,
}

/// Apply a parsed patch to the filesystem under `base_dir`.
pub fn apply_patch(patch: &Patch, base_dir: &Path) -> Result<ApplyPatchResult> {
    plan_patch(patch, base_dir)?.commit()
}

/// What a patch leaves at one path once it is applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    /// The path as the patch spells it, relative to the base directory.
    pub path: String,
    /// The file's text after the patch; `None` when the patch removes it.
    pub content: Option<String>,
}

/// A patch that passed every pre-write check and has written nothing yet.
///
/// A caller that must judge the *result* of a patch (not its text) reads
/// [`PlannedPatch::files`] and then either commits or drops the plan. A
/// dropped plan leaves the directory untouched.
pub struct PlannedPatch {
    prepared: PreparedPatch,
    base_dir: PathBuf,
}

impl PlannedPatch {
    /// The end state of every path the patch writes or removes, in the order
    /// the patch first names it. A path named more than once (a move chain)
    /// appears once, with its final state. A hunk that is already applied
    /// writes nothing and is not listed.
    pub fn files(&self) -> Vec<PlannedFile> {
        let mut files: Vec<PlannedFile> = Vec::new();
        for action in &self.prepared.actions {
            let (path, content) = match action {
                CommitAction::Write { path, content, .. } => (path, Some(content.clone())),
                CommitAction::Delete { path } => (path, None),
            };
            match files.iter_mut().find(|f| &f.path == path) {
                Some(seen) => seen.content = content,
                None => files.push(PlannedFile {
                    path: path.clone(),
                    content,
                }),
            }
        }
        files
    }

    /// Write the plan to disk. A failure part-way rolls back what was written.
    pub fn commit(self) -> Result<ApplyPatchResult> {
        commit_prepared_patch(self.prepared, &self.base_dir)
    }
}

/// Run every pre-write check of `patch` against `base_dir` and return the
/// plan, with nothing written.
pub fn plan_patch(patch: &Patch, base_dir: &Path) -> Result<PlannedPatch> {
    Ok(PlannedPatch {
        prepared: prepare_patch(patch, base_dir)?,
        base_dir: base_dir.to_path_buf(),
    })
}

/// What occupies `path` in its directory, without following a symlink.
///
/// `Path::exists` follows links, so it reports a dangling symlink as absent
/// although the name is taken. Every existence decision here must see the
/// entry itself.
fn entry_kind(path: &Path) -> std::io::Result<Option<std::fs::FileType>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta.file_type())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        // A parent component is a regular file, so no entry can be there. The
        // write that follows reports the real problem.
        Err(err) if err.kind() == std::io::ErrorKind::NotADirectory => Ok(None),
        Err(err) => Err(err),
    }
}

/// Read the text of the file at `path`, following a symlink.
///
/// A pipe, socket or device is refused before it is opened: opening a pipe
/// with no writer blocks, with no way for the caller to cancel it.
fn read_file_text(path: &Path) -> std::io::Result<String> {
    let kind = std::fs::metadata(path)?.file_type();
    // A directory goes on to the read, whose own error says what it is.
    if !kind.is_file() && !kind.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "it is a pipe, socket or device, not a regular file",
        ));
    }
    std::fs::read_to_string(path)
}

fn is_symlink(path: &Path) -> std::io::Result<bool> {
    Ok(entry_kind(path)?.is_some_and(|kind| kind.is_symlink()))
}

/// Refuse to write through symlinks to prevent TOCTOU attacks. A dangling
/// link is refused too: a write would replace the link with a regular file.
fn reject_symlink(path: &std::path::Path) -> Result<()> {
    if is_symlink(path)? {
        anyhow::bail!("Refusing to write through symlink: {}", path.display());
    }
    Ok(())
}

fn prepare_patch(patch: &Patch, base_dir: &Path) -> Result<PreparedPatch> {
    let mut errors = Vec::new();
    let mut overlay: HashMap<String, Option<String>> = HashMap::new();
    // Keyed by resolved path because the overlay above is keyed by the literal
    // one, which is what lets two spellings of one file diverge; see
    // [`ClaimedTargets::claim`].
    let mut claimed = ClaimedTargets::default();
    let mut actions = Vec::new();
    let mut affected = AffectedPaths::default();
    let mut diffs = Vec::new();

    for op in &patch.operations {
        match op {
            PatchOperation::AddFile { path, content } => {
                let resolved = match validate_patch_path(path, base_dir) {
                    Ok(resolved) => resolved,
                    Err(err) => {
                        errors.push(err.to_string());
                        continue;
                    }
                };
                if let Err(err) = claimed.claim(TargetRole::Written, resolved, path) {
                    errors.push(err);
                    continue;
                }
                if content.len() > MAX_PATCH_FILE_SIZE {
                    errors.push(format!(
                        "File '{path}' exceeds maximum size ({} bytes > {} bytes)",
                        content.len(),
                        MAX_PATCH_FILE_SIZE
                    ));
                    continue;
                }

                match virtual_file_state(path, base_dir, &overlay) {
                    Ok(previous) => {
                        overlay.insert(path.clone(), Some(content.clone()));
                        actions.push(CommitAction::Write {
                            path: path.clone(),
                            content: content.clone(),
                            had_bom: false,
                        });
                        affected.added.push(path.clone());
                        let from = if previous.is_some() {
                            format!("a/{path}")
                        } else {
                            "/dev/null".to_string()
                        };
                        diffs.push(render_unified_diff(
                            previous.as_deref(),
                            Some(content),
                            &from,
                            &format!("b/{path}"),
                        ));
                    }
                    Err(err) => errors.push(format!("{err:#}")),
                }
            }
            PatchOperation::UpdateFile {
                path,
                move_to,
                hunks,
            } => {
                let resolved = match validate_patch_path(path, base_dir) {
                    Ok(resolved) => resolved,
                    Err(err) => {
                        errors.push(err.to_string());
                        continue;
                    }
                };
                // A rename retires the source and produces the destination. A
                // move onto itself names one file twice, so it stays a plain
                // in-place write.
                let renames = move_to.as_ref().is_some_and(|dest| dest != path);
                let source_role = if renames {
                    TargetRole::Removed
                } else {
                    TargetRole::Written
                };
                if let Err(err) = claimed.claim(source_role, resolved, path) {
                    errors.push(err);
                    continue;
                }
                if let Some(dest) = move_to {
                    let resolved_dest = match validate_patch_path(dest, base_dir) {
                        Ok(resolved) => resolved,
                        Err(err) => {
                            errors.push(err.to_string());
                            continue;
                        }
                    };
                    if renames {
                        if let Err(err) = claimed.claim(TargetRole::Written, resolved_dest, dest) {
                            errors.push(err);
                            continue;
                        }
                    }
                }

                let original_raw = match virtual_file_state(path, base_dir, &overlay) {
                    Ok(Some(content)) => content,
                    Ok(None) => {
                        errors.push(format!("Cannot update non-existent file: {path}"));
                        continue;
                    }
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };

                // Strip a leading BOM so hunk context matches a BOM-prefixed
                // file's first line; re-prepend it on write below.
                let (had_bom, original_body) = crate::fs_atomic::split_bom(&original_raw);
                let original = original_body.to_string();

                let (updated, op_already_applied) = match apply_hunks(&original, hunks, path) {
                    Ok(outcome) => outcome,
                    Err(err) => {
                        errors.push(format!("{err:#}"));
                        continue;
                    }
                };

                // Whole op already applied and no move requested: success as
                // a no-op — nothing to write, nothing to diff. (With a
                // `move_to`, the rename itself is still pending work, so the
                // op proceeds below with unchanged content.)
                if op_already_applied && move_to.is_none() {
                    affected.already_applied.push(path.clone());
                    continue;
                }

                if updated.len() > MAX_PATCH_FILE_SIZE {
                    errors.push(format!(
                        "Updated file '{path}' exceeds maximum size ({} bytes > {} bytes)",
                        updated.len(),
                        MAX_PATCH_FILE_SIZE
                    ));
                    continue;
                }

                if let Some(dest) = move_to {
                    if dest != path {
                        match virtual_file_state(dest, base_dir, &overlay) {
                            Ok(Some(_)) => {
                                errors.push(format!(
                                    "Move destination already exists: {dest} (refusing to overwrite)"
                                ));
                                continue;
                            }
                            Ok(None) => {}
                            Err(err) => {
                                errors.push(format!("{err:#}"));
                                continue;
                            }
                        }
                    }

                    overlay.insert(path.clone(), None);
                    overlay.insert(dest.clone(), Some(updated.clone()));
                    actions.push(CommitAction::Write {
                        path: dest.clone(),
                        content: updated.clone(),
                        // A moved file inherits the source file's BOM.
                        had_bom,
                    });
                    if dest != path {
                        actions.push(CommitAction::Delete { path: path.clone() });
                        affected.moved.push((path.clone(), dest.clone()));
                    } else {
                        affected.modified.push(path.clone());
                    }

                    let mut diff = String::new();
                    if dest != path {
                        diff.push_str(&format!("# Moved: {path} -> {dest}\n"));
                    }
                    let rendered = render_unified_diff(
                        Some(&original),
                        Some(&updated),
                        &format!("a/{path}"),
                        &format!("b/{dest}"),
                    );
                    if !rendered.is_empty() {
                        diff.push_str(&rendered);
                    }
                    if !diff.trim().is_empty() {
                        diffs.push(diff.trim_end().to_string());
                    }
                } else {
                    overlay.insert(path.clone(), Some(updated.clone()));
                    actions.push(CommitAction::Write {
                        path: path.clone(),
                        content: updated.clone(),
                        had_bom,
                    });
                    affected.modified.push(path.clone());
                    diffs.push(render_unified_diff(
                        Some(&original),
                        Some(&updated),
                        &format!("a/{path}"),
                        &format!("b/{path}"),
                    ));
                }
            }
            PatchOperation::DeleteFile { path } => {
                let resolved = match validate_patch_path(path, base_dir) {
                    Ok(resolved) => resolved,
                    Err(err) => {
                        errors.push(err.to_string());
                        continue;
                    }
                };
                if let Err(err) = claimed.claim(TargetRole::Removed, resolved, path) {
                    errors.push(err);
                    continue;
                }

                match deletable_file_state(path, base_dir, &overlay) {
                    Ok(Some(previous)) => {
                        overlay.insert(path.clone(), None);
                        actions.push(CommitAction::Delete { path: path.clone() });
                        affected.deleted.push(path.clone());
                        diffs.push(render_unified_diff(
                            Some(&previous),
                            None,
                            &format!("a/{path}"),
                            "/dev/null",
                        ));
                    }
                    Ok(None) => {
                        debug!("File already absent during preflight: {path}");
                        affected.deleted.push(path.clone());
                    }
                    Err(err) => errors.push(format!("{err:#}")),
                }
            }
        }
    }

    if !errors.is_empty() {
        bail!(
            "Patch validation failed (no files were modified):\n{}",
            errors
                .into_iter()
                .map(|err| format!("  • {err}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
    }

    Ok(PreparedPatch {
        result: ApplyPatchResult {
            affected,
            diff: diffs
                .into_iter()
                .filter(|diff| !diff.trim().is_empty())
                .collect::<Vec<_>>()
                .join("\n\n"),
        },
        actions,
    })
}

fn commit_prepared_patch(prepared: PreparedPatch, base_dir: &Path) -> Result<ApplyPatchResult> {
    let mut snapshots: Vec<(String, FileSnapshot)> = Vec::new();
    let mut snapshotted = HashSet::new();

    for action in &prepared.actions {
        let path = match action {
            CommitAction::Write { path, .. } | CommitAction::Delete { path } => path,
        };
        if snapshotted.insert(path.clone()) {
            snapshots.push((path.clone(), snapshot_file_state(path, base_dir)?));
        }
    }

    let result = (|| -> Result<()> {
        for action in &prepared.actions {
            match action {
                CommitAction::Write {
                    path,
                    content,
                    had_bom,
                } => {
                    let full_path = base_dir.join(path);
                    reject_symlink(&full_path)
                        .with_context(|| format!("Symlink check failed for {path}"))?;
                    if let Some(parent) = full_path.parent() {
                        std::fs::create_dir_all(parent)
                            .with_context(|| format!("Failed to create directory for {path}"))?;
                    }
                    let bytes = if *had_bom {
                        let mut buf = String::with_capacity(content.len() + UTF8_BOM.len_utf8());
                        buf.push(UTF8_BOM);
                        buf.push_str(content);
                        buf.into_bytes()
                    } else {
                        content.clone().into_bytes()
                    };
                    crate::fs_atomic::atomic_write(&full_path, &bytes)
                        .with_context(|| format!("Failed to write {path}"))?;
                    info!("Wrote file: {path}");
                }
                CommitAction::Delete { path } => {
                    let full_path = base_dir.join(path);
                    // `remove_file` removes a symlink itself, never its
                    // target, so a dangling link is deleted like a file.
                    let occupied = entry_kind(&full_path)
                        .with_context(|| format!("Failed to inspect {path}"))?
                        .is_some();
                    if occupied {
                        std::fs::remove_file(&full_path)
                            .with_context(|| format!("Failed to delete {path}"))?;
                        info!("Deleted file: {path}");
                    }
                }
            }
        }
        Ok(())
    })();

    if let Err(e) = result {
        info!(
            "Patch failed during commit, rolling back {} files",
            snapshots.len()
        );
        // Paths the rollback could not put back: the tree is then neither
        // the pre-patch nor the post-patch state, and the caller must know.
        let mut not_restored: Vec<String> = Vec::new();
        for (path, snapshot) in snapshots.into_iter().rev() {
            let full_path = base_dir.join(&path);
            match snapshot {
                FileSnapshot::Existed {
                    content,
                    permissions,
                } => {
                    if let Some(parent) = full_path.parent() {
                        if let Err(err) = std::fs::create_dir_all(parent) {
                            warn!(
                                "Rollback: failed to recreate parent for {}: {err}",
                                full_path.display()
                            );
                            not_restored.push(path);
                            continue;
                        }
                    }
                    // Same atomic writer the forward path uses: a rollback that
                    // half-writes leaves the file in a third state that is
                    // neither the pre-patch nor the post-patch content. A file
                    // the patch removed is made anew, with the mode it had.
                    let restored = crate::fs_atomic::atomic_write_restoring(
                        &full_path,
                        content.as_bytes(),
                        &permissions,
                    );
                    if let Err(err) = restored {
                        warn!("Rollback: failed to restore {}: {err}", full_path.display());
                        not_restored.push(path);
                    }
                }
                FileSnapshot::DidNotExist => {
                    if let Err(err) = std::fs::remove_file(&full_path) {
                        if err.kind() != std::io::ErrorKind::NotFound {
                            warn!("Rollback: failed to remove {}: {err}", full_path.display());
                            // Only a file that is still there is left behind;
                            // one whose parent never came to exist is not.
                            if std::fs::symlink_metadata(&full_path).is_ok() {
                                not_restored.push(path);
                            }
                        }
                    }
                }
                #[cfg(unix)]
                FileSnapshot::Symlink(target) => {
                    if let Err(err) = restore_symlink(&full_path, &target) {
                        warn!(
                            "Rollback: failed to restore symlink {}: {err}",
                            full_path.display()
                        );
                        not_restored.push(path);
                    }
                }
            }
        }
        return Err(with_rollback_report(e, &not_restored));
    }

    Ok(prepared.result)
}

fn virtual_file_state(
    path: &str,
    base_dir: &Path,
    overlay: &HashMap<String, Option<String>>,
) -> Result<Option<String>> {
    if let Some(value) = overlay.get(path) {
        return Ok(value.clone());
    }
    let full_path = base_dir.join(path);
    let Some(kind) = entry_kind(&full_path).with_context(|| format!("Failed to inspect {path}"))?
    else {
        return Ok(None);
    };
    if kind.is_symlink() && !full_path.exists() {
        bail!("{path} is a symlink with no target; refusing to treat it as a new file");
    }
    Ok(Some(
        read_file_text(&full_path).with_context(|| format!("Failed to read {path}"))?,
    ))
}

/// State of `path` for a delete. Unlike a write, a delete of a symlink is
/// valid: it removes the link and leaves the target alone. The returned text
/// only feeds the diff, so a link whose target cannot be read yields an empty
/// previous content.
fn deletable_file_state(
    path: &str,
    base_dir: &Path,
    overlay: &HashMap<String, Option<String>>,
) -> Result<Option<String>> {
    if !overlay.contains_key(path) {
        let full_path = base_dir.join(path);
        if is_symlink(&full_path).with_context(|| format!("Failed to inspect {path}"))? {
            return Ok(Some(match read_file_text(&full_path) {
                Ok(content) => content,
                Err(err) => {
                    debug!("Symlink target of {path} is not readable for the diff: {err}");
                    String::new()
                }
            }));
        }
    }
    virtual_file_state(path, base_dir, overlay)
}

/// The commit failure `error`, with the paths a rollback could not put back
/// named in it. The failure's own text stays in front, unchanged.
fn with_rollback_report(error: anyhow::Error, not_restored: &[String]) -> anyhow::Error {
    if not_restored.is_empty() {
        return error;
    }
    anyhow::anyhow!(
        "{error:#}\nThe patch was not fully undone. These paths are not as they were \
         before it: {}",
        not_restored.join(", ")
    )
}

fn snapshot_file_state(path: &str, base_dir: &Path) -> Result<FileSnapshot> {
    let full_path = base_dir.join(path);
    let Some(kind) = entry_kind(&full_path).with_context(|| format!("Failed to inspect {path}"))?
    else {
        return Ok(FileSnapshot::DidNotExist);
    };
    #[cfg(unix)]
    if kind.is_symlink() {
        return Ok(FileSnapshot::Symlink(
            std::fs::read_link(&full_path)
                .with_context(|| format!("Failed to read symlink {path}"))?,
        ));
    }
    #[cfg(not(unix))]
    let _ = kind;
    Ok(FileSnapshot::Existed {
        content: read_file_text(&full_path)
            .with_context(|| format!("Failed to read existing {path}"))?,
        permissions: std::fs::metadata(&full_path)
            .with_context(|| format!("Failed to inspect {path}"))?
            .permissions(),
    })
}

/// Put a symlink back at `path`. A link that is still in place with the same
/// target is left alone.
#[cfg(unix)]
fn restore_symlink(path: &Path, target: &Path) -> std::io::Result<()> {
    if is_symlink(path)? && std::fs::read_link(path)? == target {
        return Ok(());
    }
    if entry_kind(path)?.is_some() {
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::os::unix::fs::symlink(target, path)
}

struct Replacement {
    start_idx: usize,
    old_line_count: usize,
    new_lines: Vec<String>,
}

/// Apply `hunks` to `content`. The `bool` in the success tuple is true when
/// the WHOLE op was a no-op because every hunk's post-patch text was already
/// present (content is returned unchanged). A mix of already-applied and
/// still-pending hunks is an error: silently applying half a patch on top of
/// a half-applied file is how wrong edits persist as success.
fn apply_hunks(content: &str, hunks: &[Hunk], file_path: &str) -> Result<(String, bool)> {
    if hunks.is_empty() {
        return Ok((content.to_string(), false));
    }

    let content_lines: Vec<String> = content.lines().map(String::from).collect();
    let mut replacements: Vec<Replacement> = Vec::new();
    let mut already_applied_at: Vec<usize> = Vec::new();
    let mut cursor = 0usize;

    for hunk in hunks {
        if hunk.search.is_empty() {
            let insertion_idx = match hunk.context_anchors.split_last() {
                // Outer anchors narrow the search; the innermost must resolve
                // to exactly one line, since it decides where content lands.
                Some((innermost, outer)) => {
                    let from =
                        resolve_anchor_stack(&content_lines, outer, cursor)?.unwrap_or(cursor);
                    find_context_anchor(&content_lines, innermost, from).with_context(|| {
                        format!("In file '{file_path}' (patch line {})", hunk.source_line)
                    })? + 1
                }
                None => content_lines.len(),
            };

            let new_lines: Vec<String> = hunk.replace.lines().map(String::from).collect();
            // Insertion already present at the insertion point → re-applying
            // would duplicate it. Count as already applied instead.
            if !new_lines.is_empty()
                && content_lines
                    .get(insertion_idx..insertion_idx + new_lines.len())
                    .is_some_and(|slice| slice == new_lines.as_slice())
            {
                already_applied_at.push(hunk.source_line);
                cursor = insertion_idx + new_lines.len();
                continue;
            }
            cursor = insertion_idx;
            replacements.push(Replacement {
                start_idx: insertion_idx,
                old_line_count: 0,
                new_lines,
            });
            continue;
        }

        // A whitespace-only (but non-empty) search pattern matches blank
        // regions in almost any file via the trim-tolerant strategies and
        // would land the edit at an arbitrary wrong location. Empty search
        // stays valid — it is the append/insertion form handled above — and
        // `@@` context anchors pin the match to one scope, so anchored
        // blank-line hunks stay valid too.
        if hunk.context_anchors.is_empty() && hunk.search.chars().all(char::is_whitespace) {
            bail!(
                "In file '{file_path}' (patch line {}): hunk search text is whitespace-only \
                 (spaces/tabs/blank lines). It would match an arbitrary blank region; include \
                 at least one line of real code or text as context.",
                hunk.source_line
            );
        }

        let search_lines: Vec<String> = hunk.search.lines().map(String::from).collect();
        let new_lines_vec: Vec<String> = hunk.replace.lines().map(String::from).collect();
        let search_start = if hunk.context_anchors.is_empty() {
            cursor
        } else {
            resolve_anchor_stack(&content_lines, &hunk.context_anchors, cursor)
                .with_context(|| {
                    format!(
                        "In file '{file_path}' (patch line {}) while resolving context anchors",
                        hunk.source_line
                    )
                })?
                .unwrap_or(cursor)
        };

        let (matched_idx, matched_search, matched_replace) = match locate_hunk_match(
            &content_lines,
            &search_lines,
            &new_lines_vec,
            search_start,
            hunk,
        ) {
            Ok(found) => found,
            Err(err) => {
                // Search text absent — check whether the hunk's POST-patch
                // text is already in place before erroring. Re-sending an
                // applied patch is the single most common patch failure in
                // practice, and "success, no-op" ends the retry loop that a
                // hard error would start. Pure deletions (empty replace) and
                // no-op hunks (search == replace) never qualify. The probe is
                // EXACT line equality only — the fuzzy strategies the search
                // path uses (whitespace/unicode/indentation tolerance) would
                // declare a whitespace-fixing patch "already applied" when the
                // file merely matches modulo whitespace, reporting success for
                // an edit that never happened.
                if !new_lines_vec.is_empty() && new_lines_vec != search_lines {
                    if let Some(idx) =
                        find_exact_window(&content_lines, &new_lines_vec, search_start)
                    {
                        already_applied_at.push(hunk.source_line);
                        cursor = idx + new_lines_vec.len();
                        continue;
                    }
                }
                return Err(err).with_context(|| {
                    format!("In file '{file_path}' (patch line {})", hunk.source_line)
                });
            }
        };

        cursor = matched_idx + matched_search.len();
        replacements.push(Replacement {
            start_idx: matched_idx,
            old_line_count: matched_search.len(),
            new_lines: matched_replace.to_vec(),
        });
    }

    if !already_applied_at.is_empty() {
        if replacements.is_empty() {
            return Ok((content.to_string(), true));
        }
        let lines: Vec<String> = already_applied_at.iter().map(usize::to_string).collect();
        bail!(
            "Patch for '{file_path}' is PARTIALLY applied: hunk(s) at patch line(s) {} \
             are already present in the file while other hunks are not. Nothing was \
             written. Re-read the file and send a fresh patch containing only the \
             changes that are still missing.",
            lines.join(", ")
        );
    }

    // Descending: applying from the bottom up keeps earlier indices valid.
    replacements.sort_by_key(|r| std::cmp::Reverse(r.start_idx));
    for window in replacements.windows(2) {
        let earlier = &window[1];
        let later = &window[0];
        if earlier.start_idx + earlier.old_line_count > later.start_idx {
            bail!(
                "Overlapping hunks detected in '{}': lines {}..{} and {}..{}",
                file_path,
                earlier.start_idx,
                earlier.start_idx + earlier.old_line_count,
                later.start_idx,
                later.start_idx + later.old_line_count,
            );
        }
    }

    let mut result_lines = content_lines;
    for replacement in replacements {
        let end = replacement.start_idx + replacement.old_line_count;
        result_lines.splice(replacement.start_idx..end, replacement.new_lines);
    }

    // Rejoin with the file's own terminator. `str::lines()` strips `\r`, so
    // joining unconditionally with "\n" rewrote every line of a CRLF file on
    // any one-line edit — the whole file shows as changed in `git diff` and
    // the real edit is invisible.
    let newline = dominant_line_ending(content);
    let mut result = result_lines.join(newline);
    if content.ends_with('\n') && !result.ends_with('\n') {
        result.push_str(newline);
    }
    Ok((result, false))
}

/// The line terminator a rewritten file should use: CRLF only when CRLF
/// endings outnumber bare LF ones, so a mixed file settles on its majority
/// style and an all-LF file is never given carriage returns.
fn dominant_line_ending(content: &str) -> &'static str {
    let crlf = content.matches("\r\n").count();
    let lf = content.matches('\n').count() - crlf;
    if crlf > lf {
        "\r\n"
    } else {
        "\n"
    }
}

/// First index at or after `start` where `pattern` matches `lines` with
/// EXACT (byte-for-byte) line equality. Used by the already-applied probe,
/// which must never borrow the search path's fuzzy tolerance.
fn find_exact_window(lines: &[String], pattern: &[String], start: usize) -> Option<usize> {
    if pattern.is_empty() || pattern.len() > lines.len() {
        return None;
    }
    (start..=lines.len() - pattern.len()).find(|&i| lines[i..i + pattern.len()] == *pattern)
}

fn locate_hunk_match<'a>(
    content_lines: &[String],
    search_lines: &'a [String],
    replacement_lines: &'a [String],
    search_start: usize,
    hunk: &Hunk,
) -> Result<(usize, &'a [String], &'a [String])> {
    let mut outcome = seek_sequence(
        content_lines,
        search_lines,
        search_start,
        hunk.is_end_of_file,
    );
    let mut effective_search = search_lines;
    let mut effective_replace = replacement_lines;

    if matches!(outcome, MatchOutcome::NotFound)
        && effective_search.last().is_some_and(String::is_empty)
    {
        effective_search = &search_lines[..search_lines.len() - 1];
        if effective_replace.last().is_some_and(String::is_empty) {
            effective_replace = &replacement_lines[..replacement_lines.len() - 1];
        }
        outcome = seek_sequence(
            content_lines,
            effective_search,
            search_start,
            hunk.is_end_of_file,
        );
    }

    match outcome {
        MatchOutcome::Unique(idx) => Ok((idx, effective_search, effective_replace)),
        MatchOutcome::Ambiguous {
            count,
            strategy,
            positions,
        } => {
            let candidates = format_ambiguous_candidates(content_lines, &positions, count);
            bail!(
                "Search text matched {count} locations via {strategy}; provide more \
                 surrounding context or anchor the hunk with `@@ <enclosing symbol>`:\n{candidates}---\n{}\n---",
                hunk.search
            )
        }
        MatchOutcome::NotFound => {
            if let Some(rendered) = format_whitespace_near_miss(content_lines, effective_search) {
                bail!(
                    "Could not find search text: the closest candidate differs ONLY in \
                     whitespace. Differing lines shown with whitespace visualized \
                     ({WS_LEGEND}):\n{rendered}Adjust the search lines to match the file's \
                     exact whitespace."
                )
            }
            let hint = format_nearest_context_hint(content_lines, effective_search);
            bail!(
                "Could not find search text (tried strategies: exact, trim_trailing_whitespace, trim_surrounding_whitespace, unicode_normalized, indentation_flexible, block_anchor):\n---\n{}\n---{hint}",
                hunk.search
            )
        }
    }
}

/// Render ambiguous-match candidates as `  L<line>: <snippet>` lines so the
/// model can anchor its retry instead of re-reading the file. `positions` are
/// 0-based match starts (already capped by the seeker); `count` is the full
/// match count.
fn format_ambiguous_candidates(
    content_lines: &[String],
    positions: &[usize],
    count: usize,
) -> String {
    if positions.is_empty() {
        return String::new();
    }
    let mut out = String::from("candidates:\n");
    for &idx in positions {
        let snippet: String = content_lines
            .get(idx)
            .map(|l| l.trim_end().chars().take(80).collect())
            .unwrap_or_default();
        out.push_str(&format!("  L{}: {snippet}\n", idx + 1));
    }
    if count > positions.len() {
        out.push_str(&format!("  … and {} more\n", count - positions.len()));
    }
    out
}

/// Legend explaining the whitespace visualization used by
/// [`format_whitespace_near_miss`]. Kept as a distinct constant so tests can
/// assert its presence in whitespace-shaped failures and its absence in
/// genuine no-match errors.
const WS_LEGEND: &str = "'\u{2192}' = tab, '\u{00B7}' = space";

/// Per-line whitespace normalization for near-miss detection: collapse every
/// run of whitespace to a single space and drop leading/trailing runs, so
/// tab-vs-space and single-vs-double-space differences compare equal while
/// any content difference does not.
fn ws_normalized(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Make whitespace visible: tabs as `→`, spaces as `·`.
fn visualize_whitespace(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\t' => '\u{2192}',
            ' ' => '\u{00B7}',
            other => other,
        })
        .collect()
}

/// When a failed hunk has a candidate window in the file that equals the
/// search pattern after whitespace normalization but is not byte-equal, the
/// miss is whitespace-shaped: render that candidate with whitespace made
/// visible so the retry can copy the file's exact indentation instead of
/// guessing. Byte-equal lines within the window are printed plainly; only
/// differing lines get the file/patch visualization pair. Returns `None` for
/// genuine no-matches so unrelated errors gain no noise.
fn format_whitespace_near_miss(content_lines: &[String], pattern: &[String]) -> Option<String> {
    /// The near-miss scan is O(file_lines × pattern_lines) with per-line
    /// normalization allocations; past this many file lines the scan costs
    /// more than the retry hint is worth, so the plain not-found error stands.
    const NEAR_MISS_MAX_FILE_LINES: usize = 100_000;

    if pattern.is_empty()
        || pattern.len() > content_lines.len()
        || content_lines.len() > NEAR_MISS_MAX_FILE_LINES
    {
        return None;
    }
    // Normalize the pattern once, not once per candidate window.
    let normalized_pattern: Vec<String> = pattern.iter().map(|p| ws_normalized(p)).collect();
    let start = (0..=content_lines.len() - pattern.len()).find(|&i| {
        let window = &content_lines[i..i + pattern.len()];
        window != pattern
            && window
                .iter()
                .zip(&normalized_pattern)
                .all(|(line, pat_norm)| ws_normalized(line) == *pat_norm)
    })?;

    let mut out = String::new();
    for (offset, pat) in pattern.iter().enumerate() {
        let line = &content_lines[start + offset];
        let line_no = start + offset + 1;
        if line == pat {
            out.push_str(&format!("  L{line_no}: {line}\n"));
        } else {
            out.push_str(&format!(
                "  L{line_no} file:  {}\n",
                visualize_whitespace(line)
            ));
            out.push_str(&format!("       patch: {}\n", visualize_whitespace(pat)));
        }
    }
    Some(out)
}

fn format_nearest_context_hint(content_lines: &[String], search_lines: &[String]) -> String {
    let Some(snippet) = find_nearest_context(content_lines, search_lines) else {
        return String::new();
    };
    let mut out = String::from("\nNearest content in file:\n");
    for (line_no, text) in snippet {
        out.push_str(&format!("  {line_no}: {text}\n"));
    }
    out
}

/// Resolve a stack of `@@` anchors outermost-to-innermost.
///
/// The outermost anchor must be unambiguous on its own; each inner anchor is
/// then matched from where its parent landed, taking the first hit. That is
/// the whole point of stacking: `fn bar` may occur in several impls, but
/// `@@ impl Foo` / `@@ fn bar` names the one inside `Foo`. A lone anchor
/// behaves exactly as an unstacked hint.
///
/// `None` means the stack could not be resolved — the caller falls back to a
/// plain search from the cursor, same as an unmatched single hint.
fn resolve_anchor_stack(
    lines: &[String],
    anchors: &[String],
    cursor: usize,
) -> Result<Option<usize>> {
    let mut at = cursor;
    let mut resolved = None;
    for (depth, anchor) in anchors.iter().enumerate() {
        let found = if depth == 0 {
            find_optional_context_anchor(lines, anchor, at)?
        } else {
            let needle = anchor.trim();
            lines
                .iter()
                .enumerate()
                .skip(at)
                .find(|(_, line)| line.trim().contains(needle))
                .map(|(idx, _)| idx)
        };
        match found {
            Some(idx) => {
                at = idx;
                resolved = Some(idx);
            }
            None => return Ok(None),
        }
    }
    Ok(resolved)
}

fn find_context_anchor(lines: &[String], hint: &str, cursor: usize) -> Result<usize> {
    let hint_trimmed = hint.trim();
    let mut positions = Vec::new();
    for (idx, line) in lines.iter().enumerate().skip(cursor) {
        if line.trim().contains(hint_trimmed) {
            positions.push(idx);
        }
    }

    match positions.as_slice() {
        [idx] => Ok(*idx),
        [] => bail!("addition-only hunk context hint '{hint_trimmed}' not found"),
        many => bail!(
            "addition-only hunk context hint '{hint_trimmed}' is ambiguous ({} occurrences); provide a more unique hint",
            many.len()
        ),
    }
}

fn find_optional_context_anchor(
    lines: &[String],
    hint: &str,
    cursor: usize,
) -> Result<Option<usize>> {
    let hint_trimmed = hint.trim();
    let mut positions = Vec::new();
    for (idx, line) in lines.iter().enumerate().skip(cursor) {
        if line.trim().contains(hint_trimmed) {
            positions.push(idx);
        }
    }

    match positions.as_slice() {
        [] => Ok(None),
        [idx] => Ok(Some(*idx)),
        many => {
            debug!(
                "Context hint '{}' matched {} locations; falling back to full-file search",
                hint_trimmed,
                many.len()
            );
            Ok(None)
        }
    }
}

/// Render a unified diff between two file contents.
///
/// Uses `similar::TextDiff::unified_diff` so non-adjacent edits become separate
/// `@@` hunks with the conventional 3-line context window, rather than one
/// mega-hunk spanning everything between them.
fn render_unified_diff(
    old: Option<&str>,
    new: Option<&str>,
    from_file: &str,
    to_file: &str,
) -> String {
    let old_text = old.unwrap_or("");
    let new_text = new.unwrap_or("");
    // No change ⇒ empty diff so callers don't emit a no-op hunk.
    if old_text == new_text {
        return String::new();
    }

    let diff = similar::TextDiff::from_lines(old_text, new_text);
    let body = diff
        .unified_diff()
        .context_radius(3)
        .header(from_file, to_file)
        .to_string();
    body.trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::{Hunk, Patch, PatchOperation};
    use tempfile::TempDir;

    fn make_patch(ops: Vec<PatchOperation>) -> Patch {
        Patch { operations: ops }
    }

    fn simple_hunk(search: &str, replace: &str) -> Hunk {
        Hunk {
            context_anchors: Vec::new(),
            search: search.to_string(),
            replace: replace.to_string(),
            is_end_of_file: false,
            source_line: 0,
        }
    }

    #[test]
    fn add_new_file() {
        let dir = TempDir::new().unwrap();
        let patch = make_patch(vec![PatchOperation::AddFile {
            path: "sub/dir/hello.txt".to_string(),
            content: "hello world".to_string(),
        }]);
        let affected = apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(affected.added, vec!["sub/dir/hello.txt"]);
        let content = std::fs::read_to_string(dir.path().join("sub/dir/hello.txt")).unwrap();
        assert_eq!(content, "hello world");
    }

    /// Two updates spelled differently resolve to one file. Before the claim
    /// gate both keyed the overlay separately, each rebased on the pre-patch
    /// content, and the second write silently discarded the first.
    #[test]
    fn two_updates_of_one_file_via_different_spellings_are_rejected() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\n").unwrap();

        let patch = make_patch(vec![
            PatchOperation::UpdateFile {
                path: "f.txt".to_string(),
                move_to: None,
                hunks: vec![simple_hunk("a", "b")],
            },
            PatchOperation::UpdateFile {
                path: "./f.txt".to_string(),
                move_to: None,
                hunks: vec![simple_hunk("a", "c")],
            },
        ]);

        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("write the same file") && err.contains("f.txt"),
            "collision must name the conflicting spellings, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "a\n",
            "a rejected patch must not touch the filesystem"
        );
    }

    /// Opening a pipe with no writer blocks for good, and nothing can cancel
    /// it. Every operation on one, or on a link to one, must fail at once.
    #[cfg(unix)]
    #[test]
    fn a_patch_on_a_named_pipe_is_refused_without_opening_it() {
        let update = |path: &str| PatchOperation::UpdateFile {
            path: path.to_string(),
            move_to: None,
            hunks: vec![simple_hunk("a", "b")],
        };
        let delete = PatchOperation::DeleteFile {
            path: "pipe".to_string(),
        };
        for (name, op) in [
            ("update", update("pipe")),
            ("update through a link", update("link")),
            ("delete", delete),
        ] {
            let dir = TempDir::new().unwrap();
            let pipe = dir.path().join("pipe");
            let made = std::process::Command::new("mkfifo")
                .arg(&pipe)
                .status()
                .expect("run mkfifo");
            assert!(made.success(), "mkfifo failed");
            std::os::unix::fs::symlink(&pipe, dir.path().join("link")).unwrap();

            let (done, result) = std::sync::mpsc::channel();
            let root = dir.path().to_path_buf();
            std::thread::spawn(move || {
                let outcome = apply_patch(&make_patch(vec![op]), &root);
                // The receiver is gone only after the test already failed.
                let _ = done.send(outcome.map(|_| ()).map_err(|e| format!("{e:#}")));
            });
            let err = result
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("{name}: the patch blocked on the pipe"))
                .expect_err(name);
            assert!(err.contains("not a regular file"), "{name}: {err}");
            assert!(pipe.exists(), "{name}: the pipe must be left alone");
        }
    }

    /// The same defect reached through a symlink: two different names, one
    /// underlying file. Only comparing *resolved* paths catches this.
    #[cfg(unix)]
    #[test]
    fn writes_through_a_symlink_and_its_target_are_rejected() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("real.txt"), "a\n").unwrap();
        std::os::unix::fs::symlink(dir.path().join("real.txt"), dir.path().join("link.txt"))
            .unwrap();

        let patch = make_patch(vec![
            PatchOperation::UpdateFile {
                path: "real.txt".to_string(),
                move_to: None,
                hunks: vec![simple_hunk("a", "b")],
            },
            PatchOperation::UpdateFile {
                path: "link.txt".to_string(),
                move_to: None,
                hunks: vec![simple_hunk("a", "c")],
            },
        ]);

        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("write the same file"),
            "symlink and target must collide, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("real.txt")).unwrap(),
            "a\n"
        );
    }

    #[test]
    fn two_deletes_of_one_file_via_different_spellings_are_rejected() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\n").unwrap();

        let patch = make_patch(vec![
            PatchOperation::DeleteFile {
                path: "f.txt".to_string(),
            },
            PatchOperation::DeleteFile {
                path: "./f.txt".to_string(),
            },
        ]);

        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("remove the same file"),
            "double delete must be reported as a removal collision, got: {err}"
        );
        assert!(
            dir.path().join("f.txt").exists(),
            "a rejected patch must not delete anything"
        );
    }

    /// Repeating one spelling is the same defect, and must name it plainly
    /// rather than claiming two different files collided.
    #[test]
    fn two_adds_of_the_same_spelling_are_rejected() {
        let dir = TempDir::new().unwrap();
        let patch = make_patch(vec![
            PatchOperation::AddFile {
                path: "new.txt".to_string(),
                content: "first".to_string(),
            },
            PatchOperation::AddFile {
                path: "new.txt".to_string(),
                content: "second".to_string(),
            },
        ]);

        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("Multiple operations write 'new.txt'"),
            "got: {err}"
        );
        assert!(!dir.path().join("new.txt").exists());
    }

    /// Regression guard for the claim gate's role split: a file may be a move
    /// *source* and then a move *destination* in one patch. Rejecting that
    /// would forbid rotating files through a shared name.
    #[test]
    fn move_chain_reusing_a_name_still_applies() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "from a\n").unwrap();
        std::fs::write(dir.path().join("c.txt"), "from c\n").unwrap();

        let patch = make_patch(vec![
            PatchOperation::UpdateFile {
                path: "a.txt".to_string(),
                move_to: Some("b.txt".to_string()),
                hunks: Vec::new(),
            },
            PatchOperation::UpdateFile {
                path: "c.txt".to_string(),
                move_to: Some("a.txt".to_string()),
                hunks: Vec::new(),
            },
        ]);

        apply_patch(&patch, dir.path()).expect("a move chain must still apply");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("b.txt")).unwrap(),
            "from a\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "from c\n"
        );
        assert!(!dir.path().join("c.txt").exists());
    }

    /// Removing a file and then recreating it is coherent and stays allowed.
    #[test]
    fn delete_then_add_of_one_file_still_applies() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "old\n").unwrap();

        let patch = make_patch(vec![
            PatchOperation::DeleteFile {
                path: "f.txt".to_string(),
            },
            PatchOperation::AddFile {
                path: "f.txt".to_string(),
                content: "new\n".to_string(),
            },
        ]);

        apply_patch(&patch, dir.path()).expect("delete then re-add must apply");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "new\n"
        );
    }

    /// A rename onto the file's own name is a plain in-place update, not a
    /// self-collision.
    #[test]
    fn move_onto_the_same_path_still_applies() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: Some("f.txt".to_string()),
            hunks: vec![simple_hunk("a", "b")],
        }]);

        apply_patch(&patch, dir.path()).expect("self-move must apply");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "b\n"
        );
    }

    #[test]
    fn delete_existing_file() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("doomed.txt");
        std::fs::write(&file_path, "bye").unwrap();
        assert!(file_path.exists());

        let patch = make_patch(vec![PatchOperation::DeleteFile {
            path: "doomed.txt".to_string(),
        }]);
        let affected = apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(affected.deleted, vec!["doomed.txt"]);
        assert!(!file_path.exists());
    }

    #[test]
    fn delete_nonexistent_file_succeeds() {
        let dir = TempDir::new().unwrap();
        let patch = make_patch(vec![PatchOperation::DeleteFile {
            path: "ghost.txt".to_string(),
        }]);
        let affected = apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(affected.deleted, vec!["ghost.txt"]);
    }

    #[test]
    fn update_file_exact_match() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("main.rs");
        std::fs::write(&file_path, "fn main() {\n    old();\n}\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "main.rs".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("    old();", "    new();")],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(&file_path).unwrap();
        assert!(content.contains("new();"));
        assert!(!content.contains("old();"));
    }

    #[test]
    fn reapplying_an_applied_patch_is_a_success_noop() {
        // The #1 real-world patch failure class: the model re-sends a patch
        // that already landed. Second apply must succeed as a no-op — not
        // error and trigger a re-read/re-patch loop — and must not modify
        // the file again.
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("main.rs");
        std::fs::write(&file_path, "fn main() {\n    old();\n}\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "main.rs".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("    old();", "    new();")],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        let after_first = std::fs::read_to_string(&file_path).unwrap();

        let second = apply_patch(&patch, dir.path()).expect("re-apply must be a success no-op");
        assert_eq!(second.affected.already_applied, vec!["main.rs"]);
        assert!(second.affected.modified.is_empty());
        assert!(
            second.format_summary().contains("already applied"),
            "summary must state the no-op: {}",
            second.format_summary()
        );
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            after_first,
            "no-op re-apply must not touch the file"
        );
    }

    #[test]
    fn already_applied_probe_requires_exact_match_not_fuzzy() {
        // A whitespace-fixing patch whose search context is stale must HARD
        // ERROR, not report "already applied": the file matches the replace
        // text only modulo indentation, i.e. the fix the patch exists to
        // make has NOT been made. Fuzzy tolerance here would report success
        // for an edit that never happened.
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("indent.rs");
        // File has the 2-space variant; patch wants 4-space.
        std::fs::write(&file_path, "fn main() {\n  new();\n}\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "indent.rs".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("  old();", "    new();")],
        }]);
        let err = apply_patch(&patch, dir.path())
            .expect_err("indentation-differing content must not count as already applied");
        assert!(
            format!("{err:#}").contains("Could not find search text"),
            "must surface the not-found error: {err:#}"
        );
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "fn main() {\n  new();\n}\n",
            "file must be untouched"
        );
    }

    #[test]
    fn partially_applied_patch_errors_naming_the_applied_hunks() {
        // One hunk already landed, the other did not: writing the pending
        // half on top of a half-applied file is how wrong edits persist, so
        // this must be a hard error that names the already-applied hunk.
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("mixed.rs");
        // First hunk's post-state ("    new();") is already present; the
        // second hunk's search text is still pending.
        std::fs::write(
            &file_path,
            "fn a() {\n    new();\n}\nfn b() {\n    stale();\n}\n",
        )
        .unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "mixed.rs".to_string(),
            move_to: None,
            hunks: vec![
                simple_hunk("    old();", "    new();"),
                simple_hunk("    stale();", "    fresh();"),
            ],
        }]);
        let err = apply_patch(&patch, dir.path()).expect_err("mixed state must error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("PARTIALLY applied"),
            "error must name the mixed state: {msg}"
        );
        assert!(
            std::fs::read_to_string(&file_path)
                .unwrap()
                .contains("stale();"),
            "nothing may be written on the mixed-state error path"
        );
    }

    #[test]
    fn ambiguous_search_error_lists_candidate_line_numbers() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("dup.rs");
        std::fs::write(
            &file_path,
            "fn alpha() {\n    x = 1;\n}\nfn beta() {\n    x = 1;\n}\n",
        )
        .unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "dup.rs".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("    x = 1;", "    x = 2;")],
        }]);
        let err = apply_patch(&patch, dir.path()).expect_err("ambiguous search must error");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("L2:") && msg.contains("L5:"),
            "error must list candidate locations as L<line>: {msg}"
        );
        assert!(
            msg.contains("@@"),
            "error must point at the @@ anchor remedy: {msg}"
        );
    }

    #[test]
    fn update_file_whitespace_normalized_match() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("ws.rs");
        // File has leading/trailing whitespace differences
        std::fs::write(&file_path, "  fn run() {  \n\t do_thing() ;\t\n}\n").unwrap();

        // Search lines differ only in leading/trailing whitespace — seek_sequence trim handles this
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "ws.rs".to_string(),
            move_to: None,
            hunks: vec![simple_hunk(
                "fn run() {\ndo_thing() ;",
                "fn run() {\n    do_thing();",
            )],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(&file_path).unwrap();
        assert!(content.contains("    do_thing();"));
    }

    #[test]
    fn update_file_search_not_found_errors() {
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("nope.rs");
        std::fs::write(&file_path, "fn main() {}").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "nope.rs".to_string(),
            move_to: None,
            hunks: vec![simple_hunk(
                "this text does not exist anywhere",
                "replacement",
            )],
        }]);
        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("Could not find search text") || msg.contains("Failed to apply hunk"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn update_nonexistent_file_errors() {
        let dir = TempDir::new().unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "missing.rs".to_string(),
            move_to: None,
            hunks: vec![],
        }]);
        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("non-existent"));
    }

    #[test]
    fn add_file_path_traversal_blocked() {
        let dir = TempDir::new().unwrap();
        let patch = make_patch(vec![PatchOperation::AddFile {
            path: "../../etc/evil.txt".to_string(),
            content: "malicious".to_string(),
        }]);
        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("Path traversal"),
            "expected path traversal error"
        );
    }

    #[test]
    fn update_file_path_traversal_blocked() {
        let dir = TempDir::new().unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "../../../etc/passwd".to_string(),
            move_to: None,
            hunks: vec![],
        }]);
        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("Path traversal"),
            "expected path traversal error"
        );
    }

    #[test]
    fn delete_file_path_traversal_blocked() {
        let dir = TempDir::new().unwrap();
        let patch = make_patch(vec![PatchOperation::DeleteFile {
            path: "../../dangerous.txt".to_string(),
        }]);
        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        assert!(
            result.unwrap_err().to_string().contains("Path traversal"),
            "expected path traversal error"
        );
    }

    /// End-to-end test: parse + apply a patch that creates a file whose content
    /// contains embedded patch DSL markers (e.g., a README documenting the DSL).
    #[test]
    fn end_to_end_add_file_with_embedded_patch_markers() {
        let dir = TempDir::new().unwrap();
        let patch_text = "\
*** Begin Patch
*** Add File: README.md
+# My Project
+
+## Patch DSL
+
+Example:
+
+*** Begin Patch
+*** Add File: tool-name/tool.toml
++content here
+*** End Patch
+
+That's it.
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();

        assert_eq!(affected.added, vec!["README.md"]);
        assert!(dir.path().join("README.md").exists());

        assert!(
            !dir.path().join("tool-name").exists(),
            "Should not create tool-name/ directory from embedded patch example"
        );

        let content = std::fs::read_to_string(dir.path().join("README.md")).unwrap();
        assert!(content.contains("# My Project"));
        assert!(content.contains("*** Begin Patch"));
        assert!(content.contains("*** Add File: tool-name/tool.toml"));
        assert!(content.contains("That's it."));
    }

    /// End-to-end: parse + apply a full patch with add, update, and delete.
    #[test]
    fn end_to_end_full_patch() {
        let dir = TempDir::new().unwrap();

        std::fs::write(dir.path().join("update.txt"), "foo\nbar\nbaz\n").unwrap();
        std::fs::write(dir.path().join("delete.txt"), "gone").unwrap();

        let patch_text = "\
*** Begin Patch
*** Add File: new.txt
+hello world
*** Update File: update.txt
@@
 foo
-bar
+BAR
*** Delete File: delete.txt
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(affected.added.len(), 1);
        assert_eq!(affected.modified.len(), 1);
        assert_eq!(affected.deleted.len(), 1);

        let content = std::fs::read_to_string(dir.path().join("new.txt")).unwrap();
        assert_eq!(content, "hello world");

        let content = std::fs::read_to_string(dir.path().join("update.txt")).unwrap();
        assert!(content.contains("BAR"));
        assert!(!content.contains("\nbar\n"));

        assert!(!dir.path().join("delete.txt").exists());
    }

    #[test]
    fn move_file_operation() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("old.txt"), "hello\nworld\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: old.txt
*** Move to: new.txt
@@
-hello
+HELLO
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(
            affected.moved,
            vec![("old.txt".to_string(), "new.txt".to_string())]
        );
        assert!(!dir.path().join("old.txt").exists());
        let content = std::fs::read_to_string(dir.path().join("new.txt")).unwrap();
        assert!(content.contains("HELLO"));
        assert!(content.contains("world"));
    }

    #[test]
    fn move_only_patch_renames_preserving_content() {
        // Pure rename via the public string-based API: parse + apply with
        // only `*** Move to:` and zero hunks. Catches regressions where
        // empty-hunks paths silently no-op or where content is mangled.
        let dir = TempDir::new().unwrap();
        let original = "line one\nline two\nline three\n";
        std::fs::write(dir.path().join("old.txt"), original).unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: old.txt
*** Move to: new.txt
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(
            affected.moved,
            vec![("old.txt".to_string(), "new.txt".to_string())]
        );
        assert!(affected.modified.is_empty(), "rename must not also modify");
        assert!(!dir.path().join("old.txt").exists());
        let content = std::fs::read_to_string(dir.path().join("new.txt")).unwrap();
        assert_eq!(content, original, "content must be preserved byte-for-byte");
    }

    #[test]
    fn move_file_path_traversal_blocked() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("src.txt"), "data").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "src.txt".to_string(),
            move_to: Some("../../etc/evil.txt".to_string()),
            hunks: vec![],
        }]);
        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Path traversal"));
    }

    #[test]
    fn eof_marker_matches_at_end() {
        let dir = TempDir::new().unwrap();
        // Two occurrences of "foo\nbar" — one early, one at the very end
        std::fs::write(
            dir.path().join("f.txt"),
            "header\nfoo\nbar\nmiddle\nfoo\nbar",
        )
        .unwrap();

        // This patch should match the second "foo\nbar" (at end) due to EOF marker
        let patch_text = "\
*** Begin Patch
*** Update File: f.txt
@@
-foo
-bar
+FOO
+BAR
*** End of File
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(affected.modified, vec!["f.txt"]);
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        // The second occurrence (at end) should be replaced
        assert!(content.contains("FOO\nBAR"));
        // First occurrence should still be lowercase
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines[1], "foo");
        assert_eq!(lines[2], "bar");
    }

    #[test]
    fn context_hint_disambiguates_hunks() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("f.txt"),
            "fn alpha() {\n    x = 1;\n}\nfn beta() {\n    x = 1;\n}\n",
        )
        .unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: f.txt
@@ fn beta()
     x = 1;
-}
+    y = 2;
+}
*** End Patch";

        crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        // beta should have y = 2 inserted
        assert!(content.contains("fn beta() {\n    x = 1;\n    y = 2;\n}"));
        // alpha should be untouched
        assert!(content.contains("fn alpha() {\n    x = 1;\n}"));
    }

    #[test]
    fn crlf_file_keeps_crlf_endings_after_a_one_line_edit() {
        // Regression: `str::lines()` drops `\r` and the rejoin used "\n"
        // unconditionally, so editing one line of a CRLF file rewrote every
        // line. `git diff` then shows the whole file changed and the actual
        // edit is unreadable.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "alpha\r\nbeta\r\ngamma\r\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: f.txt
@@
 alpha
-beta
+BETA
 gamma
*** End Patch";
        crate::apply_patch_to_dir(patch_text, dir.path()).expect("patch applies");

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            content, "alpha\r\nBETA\r\ngamma\r\n",
            "untouched lines must keep their CRLF endings"
        );
    }

    #[test]
    fn lf_file_is_never_given_carriage_returns() {
        // The other half: the CRLF fix must not leak `\r` into LF files.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f.txt");
        std::fs::write(&path, "alpha\nbeta\ngamma\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: f.txt
@@
 alpha
-beta
+BETA
 gamma
*** End Patch";
        crate::apply_patch_to_dir(patch_text, dir.path()).expect("patch applies");

        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "alpha\nBETA\ngamma\n");
        assert!(!content.contains('\r'));
    }

    #[test]
    fn stacked_anchors_select_the_nested_scope() {
        // `fn bar` appears in both impls, so a single anchor cannot pick one.
        // `@@ impl Foo` narrows first, then `@@ fn bar` resolves inside it —
        // the case the tool description advertises.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("f.rs"),
            "impl Zed {\n    fn bar() {\n        keep();\n    }\n}\n\
             impl Foo {\n    fn bar() {\n        keep();\n    }\n}\n",
        )
        .unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: f.rs
@@ impl Foo
@@     fn bar
         keep();
+        added();
*** End Patch";

        crate::apply_patch_to_dir(patch_text, dir.path()).expect("stacked anchors must apply");
        let content = std::fs::read_to_string(dir.path().join("f.rs")).unwrap();

        assert!(
            content.contains("impl Foo {\n    fn bar() {\n        keep();\n        added();"),
            "the edit must land inside impl Foo; got:\n{content}"
        );
        assert!(
            content.contains("impl Zed {\n    fn bar() {\n        keep();\n    }\n}"),
            "impl Zed must be untouched; got:\n{content}"
        );
    }

    #[test]
    fn unicode_fuzzy_matching_in_file() {
        let dir = TempDir::new().unwrap();
        // File uses em dash and smart quotes
        std::fs::write(
            dir.path().join("f.txt"),
            "value \u{2014} \u{201C}hello\u{201D}\n",
        )
        .unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![Hunk {
                context_anchors: Vec::new(),
                search: "value - \"hello\"".to_string(),
                replace: "value - \"world\"".to_string(),
                is_end_of_file: false,
                source_line: 1,
            }],
        }]);

        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        assert!(content.contains("world"));
    }

    #[test]
    fn two_phase_descending_replacement() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "aaa\nbbb\nccc\nddd\neee\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("bbb", "BBB\nBBB2"), simple_hunk("ddd", "DDD")],
        }]);

        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        assert_eq!(content, "aaa\nBBB\nBBB2\nccc\nDDD\neee\n");
    }

    #[test]
    fn error_message_includes_source_line() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "hello\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![Hunk {
                context_anchors: Vec::new(),
                search: "nonexistent".to_string(),
                replace: "x".to_string(),
                is_end_of_file: false,
                source_line: 42,
            }],
        }]);

        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("patch line 42"),
            "error should contain line number: {err}"
        );
        assert!(
            err.contains("f.txt"),
            "error should contain filename: {err}"
        );
    }

    #[test]
    fn affected_paths_format_summary() {
        let paths = AffectedPaths {
            added: vec!["a.txt".to_string()],
            modified: vec!["b.txt".to_string()],
            deleted: vec!["c.txt".to_string()],
            moved: vec![("d.txt".to_string(), "e.txt".to_string())],
            already_applied: vec!["f.txt".to_string()],
        };
        let summary = paths.format_summary();
        assert!(summary.contains("A a.txt"));
        assert!(summary.contains("M b.txt"));
        assert!(summary.contains("D c.txt"));
        assert!(summary.contains("R d.txt"));
        assert!(summary.contains("e.txt"));
    }

    #[test]
    fn trailing_newline_preserved() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "aaa\nbbb\nccc\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("bbb", "BBB")],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        assert!(
            content.ends_with('\n'),
            "trailing newline should be preserved"
        );
        assert_eq!(content, "aaa\nBBB\nccc\n");
    }

    #[test]
    fn no_trailing_newline_not_added() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "aaa\nbbb").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("bbb", "BBB")],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        assert!(!content.ends_with('\n'), "should not add trailing newline");
        assert_eq!(content, "aaa\nBBB");
    }

    #[test]
    fn rollback_on_multi_op_failure() {
        let dir = TempDir::new().unwrap();
        // First op: add file (will succeed)
        // Second op: update non-matching hunk (will fail)
        std::fs::write(dir.path().join("existing.txt"), "hello\n").unwrap();

        let patch = make_patch(vec![
            PatchOperation::AddFile {
                path: "new.txt".to_string(),
                content: "new content".to_string(),
            },
            PatchOperation::UpdateFile {
                path: "existing.txt".to_string(),
                move_to: None,
                hunks: vec![simple_hunk("nonexistent search text", "replacement")],
            },
        ]);

        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        // The added file should be rolled back
        assert!(
            !dir.path().join("new.txt").exists(),
            "added file should be rolled back on failure"
        );
        // The existing file should be untouched
        let content = std::fs::read_to_string(dir.path().join("existing.txt")).unwrap();
        assert_eq!(content, "hello\n");
    }

    #[test]
    fn move_with_failed_hunk_rolls_back() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("src.txt"), "hello\nworld\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: src.txt
*** Move to: dest.txt
@@
-nonexistent
+replacement
*** End Patch";

        let result = crate::apply_patch_to_dir(patch_text, dir.path());
        assert!(result.is_err());
        // Source should still exist, destination should not
        assert!(dir.path().join("src.txt").exists());
        assert!(!dir.path().join("dest.txt").exists());
    }

    #[test]
    fn append_hunk_empty_search() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "existing\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("", "appended line")],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        assert!(content.contains("appended line"));
    }

    #[test]
    fn context_hint_with_trailing_at_signs() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("f.txt"),
            "fn alpha() {\n    x = 1;\n}\nfn beta() {\n    x = 1;\n}\n",
        )
        .unwrap();

        // Use @@ fn beta() @@ format (trailing @@)
        let patch_text = "\
*** Begin Patch
*** Update File: f.txt
@@ fn beta() @@
     x = 1;
-}
+    y = 2;
+}
*** End Patch";

        crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        assert!(content.contains("fn beta() {\n    x = 1;\n    y = 2;\n}"));
    }

    #[test]
    fn move_to_subdirectory() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("old.txt"), "content\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: old.txt
*** Move to: sub/dir/new.txt
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(
            affected.moved,
            vec![("old.txt".to_string(), "sub/dir/new.txt".to_string())]
        );
        assert!(!dir.path().join("old.txt").exists());
        let content = std::fs::read_to_string(dir.path().join("sub/dir/new.txt")).unwrap();
        assert_eq!(content, "content\n");
    }

    #[test]
    fn end_to_end_move_with_hunks() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("old.rs"), "fn old() {\n    1\n}\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: old.rs
*** Move to: new.rs
@@
-fn old() {
+fn new() {
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(
            affected.moved,
            vec![("old.rs".to_string(), "new.rs".to_string())]
        );
        assert!(!dir.path().join("old.rs").exists());
        let content = std::fs::read_to_string(dir.path().join("new.rs")).unwrap();
        assert!(content.contains("fn new()"));
    }

    /// End-to-end: LLM erroneously prefixes *** End Patch with +.
    /// The marker must NOT leak into the created file.
    #[test]
    fn end_to_end_add_file_plus_end_patch_stripped() {
        let dir = TempDir::new().unwrap();
        let patch_text = "\
*** Begin Patch
*** Add File: snake.py
+import sys
+print('hello')
+*** End Patch
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(affected.added, vec!["snake.py"]);

        let content = std::fs::read_to_string(dir.path().join("snake.py")).unwrap();
        assert!(content.contains("import sys"));
        assert!(content.contains("print('hello')"));
        assert!(
            !content.contains("End Patch"),
            "DSL marker leaked into file: {content}"
        );
    }

    /// End-to-end: +*** End Patch in Update File hunk must not leak to disk.
    #[test]
    fn end_to_end_update_file_plus_end_patch_stripped() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("app.py"), "old_line\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: app.py
@@
-old_line
+new_line
+*** End Patch
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(affected.modified, vec!["app.py"]);

        let content = std::fs::read_to_string(dir.path().join("app.py")).unwrap();
        assert!(content.contains("new_line"));
        assert!(
            !content.contains("End Patch"),
            "DSL marker leaked into file: {content}"
        );
    }

    #[test]
    fn test_add_file_exceeds_size_limit() {
        let dir = TempDir::new().unwrap();
        let oversized = "x".repeat(MAX_PATCH_FILE_SIZE + 1);
        let patch = make_patch(vec![PatchOperation::AddFile {
            path: "big.txt".to_string(),
            content: oversized,
        }]);
        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("exceeds maximum size"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_update_file_exceeds_size_limit() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "small\n").unwrap();
        let big_replacement = "x".repeat(MAX_PATCH_FILE_SIZE + 1);
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("small", &big_replacement)],
        }]);
        let result = apply_patch(&patch, dir.path());
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(
            msg.contains("exceeds maximum size"),
            "unexpected error: {msg}"
        );
    }

    #[test]
    fn test_file_within_size_limit() {
        let dir = TempDir::new().unwrap();
        // Just under the limit should succeed
        let content = "x".repeat(MAX_PATCH_FILE_SIZE);
        let patch = make_patch(vec![PatchOperation::AddFile {
            path: "ok.txt".to_string(),
            content: content.clone(),
        }]);
        let affected = apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(affected.added, vec!["ok.txt"]);
        let read = std::fs::read_to_string(dir.path().join("ok.txt")).unwrap();
        assert_eq!(read.len(), MAX_PATCH_FILE_SIZE);
    }

    #[test]
    fn trailing_empty_line_retry() {
        let dir = TempDir::new().unwrap();
        // File ends with newline — content.lines() won't produce trailing empty
        std::fs::write(dir.path().join("f.txt"), "aaa\nbbb\n").unwrap();

        // Search pattern that split('\n') would produce: ["bbb", ""]
        // This trailing empty should be retried without.
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![Hunk {
                context_anchors: Vec::new(),
                search: "bbb\n".to_string(), // produces ["bbb", ""] via lines+split
                replace: "BBB\n".to_string(),
                is_end_of_file: false,
                source_line: 1,
            }],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.txt")).unwrap();
        assert!(
            content.contains("BBB"),
            "trailing empty line retry should match"
        );
    }

    #[test]
    fn end_to_end_heredoc_patch() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("main.py"), "x = 1\ny = 2\n").unwrap();

        let patch_text = "<<'EOF'\n\
*** Begin Patch\n\
*** Update File: main.py\n\
@@\n\
-x = 1\n\
+x = 10\n\
*** End Patch\n\
EOF";

        // Heredoc-wrapped input requires Lenient mode: the public API defaults
        // to Strict (sentinels at the outermost layer), so callers that need
        // shell-heredoc tolerance must opt in.
        let affected =
            crate::apply_patch_to_dir_with_mode(patch_text, dir.path(), crate::ParseMode::Lenient)
                .unwrap();
        assert_eq!(affected.modified, vec!["main.py"]);
        let content = std::fs::read_to_string(dir.path().join("main.py")).unwrap();
        assert!(content.contains("x = 10"));
        assert!(!content.contains("x = 1\n"));
    }

    #[test]
    fn end_to_end_first_chunk_without_at() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.py"), "import os\nx = 1\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: f.py
 import os
-x = 1
+x = 2
*** End Patch";

        let affected = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert_eq!(affected.modified, vec!["f.py"]);
        let content = std::fs::read_to_string(dir.path().join("f.py")).unwrap();
        assert!(content.contains("x = 2"));
        assert!(!content.contains("x = 1"));
    }

    #[cfg(unix)]
    fn dangling_link(dir: &TempDir, name: &str) -> (PathBuf, PathBuf) {
        let target = dir.path().join("missing-target.txt");
        let link = dir.path().join(name);
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(!link.exists(), "precondition: the link has no target");
        (link, target)
    }

    #[cfg(unix)]
    #[test]
    fn add_file_onto_a_dangling_symlink_is_refused_without_writes() {
        let dir = TempDir::new().unwrap();
        let (link, target) = dangling_link(&dir, "link.txt");

        let patch = make_patch(vec![
            PatchOperation::AddFile {
                path: "other.txt".to_string(),
                content: "other".to_string(),
            },
            PatchOperation::AddFile {
                path: "link.txt".to_string(),
                content: "payload".to_string(),
            },
        ]);
        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();

        assert!(err.contains("symlink with no target"), "got: {err}");
        assert!(err.contains("no files were modified"), "got: {err}");
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert!(!target.exists(), "nothing may be written through the link");
        assert!(!dir.path().join("other.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn move_onto_a_dangling_symlink_is_refused() {
        let dir = TempDir::new().unwrap();
        let (link, target) = dangling_link(&dir, "dest.txt");
        std::fs::write(dir.path().join("src.txt"), "hello\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "src.txt".to_string(),
            move_to: Some("dest.txt".to_string()),
            hunks: vec![],
        }]);
        assert!(apply_patch(&patch, dir.path()).is_err());

        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src.txt")).unwrap(),
            "hello\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_file_on_a_dangling_symlink_removes_the_link() {
        let dir = TempDir::new().unwrap();
        let (link, _) = dangling_link(&dir, "link.txt");

        let patch = make_patch(vec![PatchOperation::DeleteFile {
            path: "link.txt".to_string(),
        }]);
        let result = apply_patch(&patch, dir.path()).unwrap();

        assert_eq!(result.affected.deleted, vec!["link.txt".to_string()]);
        assert!(
            std::fs::symlink_metadata(&link).is_err(),
            "the link must be gone from the directory"
        );
    }

    #[cfg(unix)]
    #[test]
    fn delete_file_on_a_live_symlink_keeps_the_target() {
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("real.txt");
        std::fs::write(&target, "keep me").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let patch = make_patch(vec![PatchOperation::DeleteFile {
            path: "link.txt".to_string(),
        }]);
        apply_patch(&patch, dir.path()).unwrap();

        assert!(std::fs::symlink_metadata(&link).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep me");
    }

    /// A plan shows what the patch would leave on disk and writes nothing:
    /// a caller that refuses the result must find the directory untouched.
    #[test]
    fn a_plan_lists_the_end_state_and_a_dropped_plan_writes_nothing() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("keep.md"), "one\ntwo\n").unwrap();
        std::fs::write(dir.path().join("gone.md"), "bye\n").unwrap();
        let text = "*** Begin Patch\n\
                    *** Add File: new/SKILL.md\n+hello\n\
                    *** Update File: keep.md\n@@\n one\n-two\n+three\n\
                    *** Delete File: gone.md\n\
                    *** End Patch";

        let plan = crate::plan_patch_in_dir(text, dir.path()).unwrap();
        assert_eq!(
            plan.files(),
            vec![
                PlannedFile {
                    path: "new/SKILL.md".to_string(),
                    content: Some("hello".to_string()),
                },
                PlannedFile {
                    path: "keep.md".to_string(),
                    content: Some("one\nthree\n".to_string()),
                },
                PlannedFile {
                    path: "gone.md".to_string(),
                    content: None,
                },
            ]
        );
        drop(plan);

        assert!(!dir.path().join("new").exists());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("keep.md")).unwrap(),
            "one\ntwo\n"
        );
        assert!(dir.path().join("gone.md").exists());
    }

    /// A committed plan is the same write `apply_patch` makes.
    #[test]
    fn a_committed_plan_writes_what_it_listed() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("keep.md"), "one\ntwo\n").unwrap();
        let text = "*** Begin Patch\n\
                    *** Update File: keep.md\n@@\n one\n-two\n+three\n\
                    *** End Patch";

        let plan = crate::plan_patch_in_dir(text, dir.path()).unwrap();
        let result = plan.commit().unwrap();

        assert_eq!(result.modified, vec!["keep.md".to_string()]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("keep.md")).unwrap(),
            "one\nthree\n"
        );
    }

    /// A path a patch names twice (moved away, then written again) is listed
    /// once, with the state the last operation leaves.
    #[test]
    fn a_plan_lists_a_path_named_twice_with_its_final_state() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.md"), "alpha\n").unwrap();
        std::fs::write(dir.path().join("c.md"), "gamma\n").unwrap();
        let text = "*** Begin Patch\n\
                    *** Update File: a.md\n*** Move to: b.md\n@@\n-alpha\n+alpha2\n\
                    *** Update File: c.md\n*** Move to: a.md\n@@\n-gamma\n+gamma2\n\
                    *** End Patch";

        let files = crate::plan_patch_in_dir(text, dir.path()).unwrap().files();

        let state = |path: &str| {
            let hits: Vec<_> = files.iter().filter(|f| f.path == path).collect();
            assert_eq!(hits.len(), 1, "{path} listed {} times", hits.len());
            hits[0].content.clone()
        };
        assert_eq!(state("a.md"), Some("gamma2\n".to_string()));
        assert_eq!(state("b.md"), Some("alpha2\n".to_string()));
        assert_eq!(state("c.md"), None);
    }

    /// An already-applied hunk writes nothing, so the plan does not list it.
    #[test]
    fn a_plan_does_not_list_a_hunk_that_is_already_applied() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("keep.md"), "one\nthree\n").unwrap();
        let text = "*** Begin Patch\n\
                    *** Update File: keep.md\n@@\n one\n-two\n+three\n\
                    *** End Patch";

        let plan = crate::plan_patch_in_dir(text, dir.path()).unwrap();

        assert_eq!(plan.files(), Vec::new());
    }

    /// A deleted file is created anew on rollback. It comes back with the
    /// mode it had: a script that loses its exec bit is not "as it was".
    #[cfg(unix)]
    #[test]
    fn rollback_restores_a_deleted_file_with_its_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new().unwrap();
        let script = dir.path().join("run.sh");
        std::fs::write(&script, "#!/bin/sh\necho hi\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o750)).unwrap();
        // The second operation passes preflight and fails in the commit
        // phase: a write through a live symlink is refused there.
        let real = dir.path().join("real.txt");
        std::fs::write(&real, "original").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("live.txt")).unwrap();

        let patch = make_patch(vec![
            PatchOperation::DeleteFile {
                path: "run.sh".to_string(),
            },
            PatchOperation::AddFile {
                path: "live.txt".to_string(),
                content: "hacked".to_string(),
            },
        ]);
        let err = apply_patch(&patch, dir.path()).unwrap_err();

        assert_eq!(
            std::fs::read_to_string(&script).unwrap(),
            "#!/bin/sh\necho hi\n"
        );
        let mode = std::fs::metadata(&script).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o750, "the mode was not restored: {mode:o}");
        assert!(
            !format!("{err:#}").contains("not fully undone"),
            "a clean rollback reports nothing left behind: {err:#}"
        );
    }

    /// A path the rollback cannot put back is named in the error. Here the
    /// patch removes a link and then builds a folder where it was; the folder
    /// is not empty when the link should return.
    #[cfg(unix)]
    #[test]
    fn a_path_the_rollback_cannot_put_back_is_named() {
        let dir = TempDir::new().unwrap();
        let (link, _target) = dangling_link(&dir, "spot");
        std::fs::write(dir.path().join("keep.txt"), "kept").unwrap();
        let real = dir.path().join("real.txt");
        std::fs::write(&real, "original").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("live.txt")).unwrap();

        let patch = make_patch(vec![
            PatchOperation::DeleteFile {
                path: "spot".to_string(),
            },
            PatchOperation::AddFile {
                path: "spot/inside.txt".to_string(),
                content: "new".to_string(),
            },
            PatchOperation::DeleteFile {
                path: "keep.txt".to_string(),
            },
            PatchOperation::AddFile {
                path: "live.txt".to_string(),
                content: "hacked".to_string(),
            },
        ]);
        let err = format!("{:#}", apply_patch(&patch, dir.path()).unwrap_err());

        if std::fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
            // The link went back after all: nothing was left behind to name.
            assert!(!err.contains("not fully undone"), "{err}");
        } else {
            assert!(
                err.contains("not fully undone") && err.contains("spot"),
                "the error must name the path left behind: {err}"
            );
        }
        assert_eq!(
            std::fs::read_to_string(dir.path().join("keep.txt")).unwrap(),
            "kept",
            "what could be put back was"
        );
    }

    /// A rollback that leaves paths behind says which, after the failure's
    /// own text; a clean one adds nothing.
    #[test]
    fn a_partial_rollback_is_named_in_the_error() {
        let failure = || anyhow::anyhow!("Failed to write b.txt");

        assert_eq!(
            with_rollback_report(failure(), &[]).to_string(),
            "Failed to write b.txt"
        );
        assert_eq!(
            with_rollback_report(failure(), &["a.txt".to_string(), "d/c.txt".to_string()])
                .to_string(),
            "Failed to write b.txt\nThe patch was not fully undone. These paths are not as \
             they were before it: a.txt, d/c.txt"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rollback_restores_a_deleted_symlink_as_a_symlink() {
        let dir = TempDir::new().unwrap();
        let (link, target) = dangling_link(&dir, "link.txt");
        // The second operation passes preflight and fails in the commit
        // phase: a write through a live symlink is refused there.
        let real = dir.path().join("real.txt");
        std::fs::write(&real, "original").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("live.txt")).unwrap();

        let patch = make_patch(vec![
            PatchOperation::DeleteFile {
                path: "link.txt".to_string(),
            },
            PatchOperation::AddFile {
                path: "live.txt".to_string(),
                content: "hacked".to_string(),
            },
        ]);
        let err = apply_patch(&patch, dir.path()).unwrap_err();
        assert!(format!("{err:#}").contains("symlink"), "got: {err:#}");

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "rollback must put a link back, not a regular file"
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), target);
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "original");
        assert!(std::fs::symlink_metadata(dir.path().join("live.txt"))
            .unwrap()
            .file_type()
            .is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlink_target() {
        use std::os::unix::fs::symlink;
        let dir = TempDir::new().unwrap();
        let target = dir.path().join("real.txt");
        std::fs::write(&target, "original").unwrap();
        let link = dir.path().join("link.txt");
        symlink(&target, &link).unwrap();

        // A patch that tries to write through a symlink should fail
        let patch = format!(
            "*** Begin Patch\n*** Update File: link.txt\n@@\n-original\n+hacked\n*** End Patch"
        );
        let result = crate::apply_patch_to_dir(&patch, dir.path());
        assert!(result.is_err(), "should reject write through symlink");
    }

    #[test]
    fn ambiguous_search_text_is_rejected() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("dup.txt"),
            "alpha\nsame\nomega\nbeta\nsame\nomega\n",
        )
        .unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: dup.txt
@@
 same
-omega
+OMEGA
*** End Patch";

        let err = crate::apply_patch_to_dir(patch_text, dir.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("matched 2 locations"), "got: {err}");
        assert!(
            err.contains("provide more surrounding context"),
            "got: {err}"
        );
        let content = std::fs::read_to_string(dir.path().join("dup.txt")).unwrap();
        assert!(content.contains("same\nomega"));
        assert!(!content.contains("OMEGA"));
    }

    /// A hunk whose only context is a blank line carries no search text: the
    /// parser yields an addition-only hunk, which appends at EOF rather than
    /// matching the first blank line it can find. Pinned because the
    /// alternative — treating a blank line as a searchable anchor — would let
    /// a model that dropped its real context lines land the edit at an
    /// arbitrary blank line instead of a predictable place.
    #[test]
    fn blank_context_line_appends_at_eof_rather_than_matching_any_blank_line() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("blanks.txt"), "alpha\n\nbeta\n\ngamma\n").unwrap();

        // A single space is a context line whose content is empty.
        let patch_text = "\
*** Begin Patch
*** Update File: blanks.txt
@@

+INSERTED
*** End Patch";

        crate::apply_patch_to_dir(patch_text, dir.path()).expect("addition-only hunk applies");
        let content = std::fs::read_to_string(dir.path().join("blanks.txt")).unwrap();
        assert!(
            content.ends_with("INSERTED\n") || content.ends_with("INSERTED"),
            "addition must land at EOF, got: {content:?}"
        );
        assert_eq!(
            content.matches("INSERTED").count(),
            1,
            "must not fan out across every blank line, got: {content:?}"
        );
    }

    #[test]
    fn not_found_error_includes_nearest_context_snippet() {
        // Regression guard: when a hunk fails because the file content has
        // drifted, the error must include (a) the strategies that were
        // attempted and (b) a 3-line snippet of the file lines closest to the
        // search anchor — so the LLM can fix the patch without re-reading the
        // whole file.
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("file.txt"),
            "line one\nfn renamed_target() {\n    body();\n}\nline five\n",
        )
        .unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: file.txt
@@
-fn original_target() {
-    body();
+fn original_target() {
+    new_body();
 }
*** End Patch";

        let err = crate::apply_patch_to_dir(patch_text, dir.path())
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("Could not find search text"),
            "missing primary message: {err}"
        );
        assert!(
            err.contains("tried strategies: exact"),
            "missing strategy list: {err}"
        );
        assert!(
            err.contains("Nearest content in file:"),
            "missing nearest-context block: {err}"
        );
        assert!(
            err.contains("renamed_target"),
            "snippet should surface the actual file content the LLM should align to: {err}"
        );
        assert!(
            !err.contains(WS_LEGEND),
            "genuine no-match (content drift, not whitespace) must not carry the \
             whitespace legend: {err}"
        );
    }

    #[test]
    fn whitespace_near_miss_error_visualizes_indentation() {
        // A hunk that fails ONLY because of a tab-vs-spaces difference must
        // render the closest candidate with whitespace made visible (tabs as
        // →, spaces as ·) so the model can copy the file's exact whitespace
        // instead of retrying blind. Byte-equal lines in the window stay
        // plain; only the differing line gets the file/patch pair.
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("tabs.rs");
        // File uses an interior TAB between `=` and `1;`.
        std::fs::write(&file_path, "fn main() {\n    let x =\t1;\n}\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "tabs.rs".to_string(),
            move_to: None,
            // Patch uses a space where the file has a tab.
            hunks: vec![simple_hunk(
                "fn main() {\n    let x = 1;",
                "fn main() {\n    let x = 2;",
            )],
        }]);
        let err = format!("{:#}", apply_patch(&patch, dir.path()).unwrap_err());

        assert!(
            err.contains("differs ONLY in whitespace"),
            "must name the failure as whitespace-shaped: {err}"
        );
        assert!(err.contains(WS_LEGEND), "must include the legend: {err}");
        assert!(
            err.contains(
                "L2 file:  \u{00B7}\u{00B7}\u{00B7}\u{00B7}let\u{00B7}x\u{00B7}=\u{2192}1;"
            ),
            "file side of the differing line must show the tab as \u{2192}: {err}"
        );
        assert!(
            err.contains("patch: \u{00B7}\u{00B7}\u{00B7}\u{00B7}let\u{00B7}x\u{00B7}=\u{00B7}1;"),
            "patch side must show its space as \u{00B7} at the same position: {err}"
        );
        assert!(
            err.contains("L1: fn main() {"),
            "byte-equal context lines must render plainly, not visualized: {err}"
        );
    }

    #[test]
    fn whitespace_only_search_pattern_is_rejected() {
        // A whitespace-only search matches a blank region in almost any file
        // via the trim-tolerant strategies and would land the edit at an
        // arbitrary wrong location — reject it up front and tell the model to
        // include real context. (Truly empty search stays valid: it is the
        // append form, covered by append_hunk_empty_search.)
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("blank.txt");
        let original = "alpha\n\nbeta\n";
        std::fs::write(&file_path, original).unwrap();

        for search in ["    ", "\t", "\n  \n\t\n"] {
            let patch = make_patch(vec![PatchOperation::UpdateFile {
                path: "blank.txt".to_string(),
                move_to: None,
                hunks: vec![simple_hunk(search, "injected")],
            }]);
            let err = format!("{:#}", apply_patch(&patch, dir.path()).unwrap_err());
            assert!(
                err.contains("whitespace-only"),
                "search {search:?} must be rejected as whitespace-only: {err}"
            );
            assert!(
                err.contains("real code or text as context"),
                "error must tell the model to add real context lines: {err}"
            );
            assert_eq!(
                std::fs::read_to_string(&file_path).unwrap(),
                original,
                "rejected patch must not touch the file"
            );
        }

        // A structurally empty update op (no hunks at all) is still rejected
        // at parse time — the whitespace-only guard must not have loosened it.
        let empty = "*** Begin Patch\n*** Update File: blank.txt\n*** End Patch";
        crate::apply_patch_to_dir(empty, dir.path())
            .expect_err("empty update op must still be rejected");
    }

    #[test]
    fn anchored_whitespace_only_search_is_still_applied() {
        // An `@@` anchor pins the hunk to one scope, so a whitespace-only
        // search under an anchor is unambiguous by construction and must keep
        // working — the whitespace-only rejection is for UNANCHORED hunks
        // that could land anywhere.
        let dir = TempDir::new().unwrap();
        let file_path = dir.path().join("two.rs");
        let original = "fn alpha() {\n    \n}\nfn beta() {\n    \n}\n";
        std::fs::write(&file_path, original).unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "two.rs".to_string(),
            move_to: None,
            hunks: vec![Hunk {
                context_anchors: vec!["fn beta".to_string()],
                search: "    ".to_string(),
                replace: "    let x = 1;".to_string(),
                is_end_of_file: false,
                source_line: 0,
            }],
        }]);
        apply_patch(&patch, dir.path()).expect("anchored blank-line hunk must apply");
        assert_eq!(
            std::fs::read_to_string(&file_path).unwrap(),
            "fn alpha() {\n    \n}\nfn beta() {\n    let x = 1;\n}\n",
            "the anchor must direct the edit into fn beta, leaving fn alpha untouched"
        );
    }

    #[test]
    fn multi_hunk_matching_uses_original_file_content() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("chain.txt"), "a\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "chain.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("a", "b"), simple_hunk("b", "c")],
        }]);

        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(err.contains("Could not find search text"), "got: {err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("chain.txt")).unwrap(),
            "a\n"
        );
    }

    #[test]
    fn addition_only_hunk_with_unique_hint_inserts_at_anchor() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("app.py"), "def main():\n    pass\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: app.py
@@ def main @@
+def helper():
+    return 42
*** End Patch";

        let result = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("app.py")).unwrap();
        assert!(content.contains("def main():\ndef helper():\n    return 42\n    pass"));
        assert!(result.diff.contains("+++ b/app.py"));
    }

    #[test]
    fn addition_only_hunk_with_ambiguous_hint_fails() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("app.py"),
            "def main():\n    pass\n\ndef main():\n    pass\n",
        )
        .unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: app.py
@@ def main @@
+def helper():
+    return 42
*** End Patch";

        let err = crate::apply_patch_to_dir(patch_text, dir.path())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("addition-only hunk context hint 'def main' is ambiguous"),
            "got: {err}"
        );
    }

    #[test]
    fn duplicated_context_hint_falls_back_to_full_file_search() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("main.py"),
            "def main():\n    alpha()\n\ndef main_helper():\n    beta()\n",
        )
        .unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "main.py".to_string(),
            move_to: None,
            hunks: vec![Hunk {
                context_anchors: vec!["def main".to_string()],
                search: "def main_helper():\n    beta()".to_string(),
                replace: "def main_helper():\n    gamma()".to_string(),
                is_end_of_file: false,
                source_line: 9,
            }],
        }]);

        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("main.py")).unwrap();
        assert!(content.contains("def main_helper():\n    gamma()"));
        assert!(content.contains("def main():\n    alpha()"));
    }

    #[test]
    fn move_destination_overwrite_is_rejected() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("src.txt"), "source\n").unwrap();
        std::fs::write(dir.path().join("dest.txt"), "dest\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: src.txt
*** Move to: dest.txt
@@
-source
+SOURCE
*** End Patch";

        let err = crate::apply_patch_to_dir(patch_text, dir.path())
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Move destination already exists"),
            "got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src.txt")).unwrap(),
            "source\n"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("dest.txt")).unwrap(),
            "dest\n"
        );
    }

    #[test]
    fn preflight_aggregates_errors_without_writing_files() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("dup.txt"), "same\nblock\nsame\nblock\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Add File: new.txt
+new file
*** Update File: dup.txt
@@
 same
-block
+BLOCK
*** Update File: missing.txt
@@
-old
+new
*** End Patch";

        let err = crate::apply_patch_to_dir(patch_text, dir.path())
            .unwrap_err()
            .to_string();
        assert!(err.contains("matched 2 locations"), "got: {err}");
        assert!(
            err.contains("Cannot update non-existent file: missing.txt"),
            "got: {err}"
        );
        assert!(
            !dir.path().join("new.txt").exists(),
            "preflight should prevent partial writes"
        );
    }

    #[test]
    fn apply_result_includes_diff() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {\n    old();\n}\n").unwrap();

        let patch_text = "\
*** Begin Patch
*** Update File: main.rs
@@
-    old();
+    new();
*** End Patch";

        let result = crate::apply_patch_to_dir(patch_text, dir.path()).unwrap();
        assert!(
            result.diff.contains("--- a/main.rs"),
            "got: {}",
            result.diff
        );
        assert!(
            result.diff.contains("+++ b/main.rs"),
            "got: {}",
            result.diff
        );
        assert!(result.diff.contains("-    old();"), "got: {}", result.diff);
        assert!(result.diff.contains("+    new();"), "got: {}", result.diff);
    }

    #[test]
    fn apply_result_diff_uses_one_based_hunk_headers() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("diff-lines.txt"), "one\ntwo\nthree\nfour\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "diff-lines.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("three", "THREE")],
        }]);

        let result = apply_patch(&patch, dir.path()).unwrap();
        // similar's unified-diff emits 1-based, conventional `@@ -<old_start>,<old_len> +<new_start>,<new_len> @@`
        // headers; with 3 lines of context the change to line 3 becomes `@@ -1,4 +1,4 @@`.
        // The invariant we care about is that headers are 1-based and counts cover the visible window.
        assert!(
            result.diff.contains("@@ -1,4 +1,4 @@"),
            "got diff: {}",
            result.diff
        );
        assert!(result.diff.contains("-three"), "got: {}", result.diff);
        assert!(result.diff.contains("+THREE"), "got: {}", result.diff);
    }

    #[test]
    fn apply_result_diff_groups_non_contiguous_edits_into_separate_hunks() {
        // Regression: the previous hand-rolled diff collapsed every change in
        // a file into one mega-hunk by stripping common prefix/suffix; two
        // edits 30 lines apart would render as one hunk spanning everything
        // between them. `similar::TextDiff::unified_diff` produces two
        // separate `@@` blocks with the standard 3-line context window.
        let dir = TempDir::new().unwrap();
        let mut original = String::new();
        for i in 0..40 {
            original.push_str(&format!("line{i}\n"));
        }
        std::fs::write(dir.path().join("multi.txt"), &original).unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "multi.txt".to_string(),
            move_to: None,
            hunks: vec![
                simple_hunk("line2", "LINE2"),
                simple_hunk("line35", "LINE35"),
            ],
        }]);

        let result = apply_patch(&patch, dir.path()).unwrap();
        let hunk_headers = result
            .diff
            .lines()
            .filter(|l| l.starts_with("@@") && l.ends_with("@@"))
            .count();
        assert_eq!(
            hunk_headers, 2,
            "expected two grouped hunks, got diff: {}",
            result.diff
        );
    }

    #[test]
    fn update_matches_through_leading_bom_and_preserves_it() {
        // A file authored on Windows starts with a UTF-8 BOM. The patch's first
        // context line ("old line") has no BOM, so without BOM-aware matching
        // the hunk would fail to locate. After the edit the BOM must survive.
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("bom.txt");
        std::fs::write(&path, "\u{FEFF}old line\nkeep\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "bom.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("old line", "new line")],
        }]);

        apply_patch(&patch, dir.path()).expect("hunk must match through the BOM");

        let raw = std::fs::read(&path).unwrap();
        assert!(
            raw.starts_with(b"\xef\xbb\xbf"),
            "BOM must be preserved on write, got bytes: {raw:?}"
        );
        let text = String::from_utf8(raw).unwrap();
        assert_eq!(text, "\u{FEFF}new line\nkeep\n");
    }

    #[test]
    fn update_without_bom_does_not_introduce_one() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("plain.txt");
        std::fs::write(&path, "old line\nkeep\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "plain.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("old line", "new line")],
        }]);

        apply_patch(&patch, dir.path()).unwrap();

        let raw = std::fs::read(&path).unwrap();
        assert!(
            !raw.starts_with(b"\xef\xbb\xbf"),
            "a BOM must not be invented for a file that never had one"
        );
        assert_eq!(String::from_utf8(raw).unwrap(), "new line\nkeep\n");
    }

    #[test]
    fn moved_file_inherits_source_bom() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("src.txt"), "\u{FEFF}source\n").unwrap();

        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "src.txt".to_string(),
            move_to: Some("dest.txt".to_string()),
            hunks: vec![simple_hunk("source", "SOURCE")],
        }]);

        apply_patch(&patch, dir.path()).unwrap();

        assert!(!dir.path().join("src.txt").exists());
        let raw = std::fs::read(dir.path().join("dest.txt")).unwrap();
        assert!(
            raw.starts_with(b"\xef\xbb\xbf"),
            "moved file should carry the source BOM, got: {raw:?}"
        );
        assert_eq!(String::from_utf8(raw).unwrap(), "\u{FEFF}SOURCE\n");
    }

    /// The size cap is 10 MB. A 2 MiB file sits comfortably inside it and must
    /// be accepted; the byte count is hardcoded so a wrongly-computed limit
    /// (e.g. additions in place of multiplications) fails here instead of
    /// silently shrinking the cap.
    #[test]
    fn size_limit_admits_a_two_megabyte_file() {
        let dir = TempDir::new().unwrap();
        let content = "x".repeat(2_097_152);
        let patch = make_patch(vec![PatchOperation::AddFile {
            path: "big.txt".to_string(),
            content,
        }]);
        let affected = apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(affected.added, vec!["big.txt"]);
        assert_eq!(
            std::fs::metadata(dir.path().join("big.txt")).unwrap().len(),
            2_097_152
        );
    }

    /// The cap is exclusive: an updated file of exactly the maximum size is
    /// still legal — only strictly larger results are rejected.
    #[test]
    fn update_result_at_exactly_the_size_limit_is_allowed() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\n").unwrap();
        // Result is the replacement plus the preserved trailing newline, so
        // the updated content lands on the limit exactly.
        let replacement = "x".repeat(MAX_PATCH_FILE_SIZE - 1);
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("a", &replacement)],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(
            std::fs::metadata(dir.path().join("f.txt")).unwrap().len() as usize,
            MAX_PATCH_FILE_SIZE
        );
    }

    /// The source of a rename ceases to exist, so a second operation removing
    /// the same file is incoherent and must be rejected up front.
    #[test]
    fn move_source_cannot_also_be_deleted() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
        let patch = make_patch(vec![
            PatchOperation::UpdateFile {
                path: "a.txt".to_string(),
                move_to: Some("b.txt".to_string()),
                hunks: vec![simple_hunk("x", "y")],
            },
            PatchOperation::DeleteFile {
                path: "a.txt".to_string(),
            },
        ]);
        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("Multiple operations remove"),
            "double-removal must be rejected, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "x\n",
            "a rejected patch must not touch the filesystem"
        );
    }

    /// A move with content edits reports both halves in the diff: the rename
    /// header and the unified-diff body of the edit.
    #[test]
    fn move_with_hunks_diff_has_header_and_body() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("old.rs"), "fn main() {\n    old();\n}\n").unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "old.rs".to_string(),
            move_to: Some("new.rs".to_string()),
            hunks: vec![simple_hunk("    old();", "    new();")],
        }]);
        let result = apply_patch(&patch, dir.path()).unwrap();
        assert!(
            result.diff.contains("# Moved: old.rs -> new.rs"),
            "diff must announce the rename, got: {}",
            result.diff
        );
        assert!(
            result.diff.contains("-    old();") && result.diff.contains("+    new();"),
            "diff must include the edit body, got: {}",
            result.diff
        );
    }

    /// Records the message of every tracing event emitted during a test.
    #[derive(Clone, Default)]
    struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<String>>>);

    impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogCapture {
        fn on_event(
            &self,
            event: &tracing::Event<'_>,
            _ctx: tracing_subscriber::layer::Context<'_, S>,
        ) {
            struct MessageVisitor<'a>(&'a mut String);
            impl tracing::field::Visit for MessageVisitor<'_> {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        use std::fmt::Write as _;
                        let _ = write!(self.0, "{value:?}");
                    }
                }
            }
            let mut msg = String::new();
            event.record(&mut MessageVisitor(&mut msg));
            self.0.lock().unwrap().push(msg);
        }
    }

    /// A failed commit rolls back files the patch created. When that removal
    /// itself fails for a real reason (here the parent path component is a
    /// regular file, so unlink reports NotADirectory) the failure must surface
    /// as a warning — only "already gone" is silence-worthy.
    #[test]
    fn rollback_warns_when_created_file_cannot_be_removed() {
        use tracing_subscriber::layer::SubscriberExt as _;
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("blocker"), "i am a file").unwrap();

        let logs = LogCapture::default();
        let subscriber = tracing_subscriber::registry().with(logs.clone());
        let _guard = tracing::subscriber::set_default(subscriber);

        let patch = make_patch(vec![PatchOperation::AddFile {
            path: "blocker/new.txt".to_string(),
            content: "content".to_string(),
        }]);
        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("Failed to create directory"),
            "commit should fail on the file-as-directory component, got: {err}"
        );

        let captured = logs.0.lock().unwrap();
        assert!(
            captured
                .iter()
                .any(|m| m.contains("Rollback: failed to remove")),
            "a non-NotFound removal failure during rollback must be warned about, got: {captured:?}"
        );
    }

    /// Re-sending a patch of anchored insertions whose lines already sit at
    /// their insertion points is a success no-op — and the cursor still
    /// advances past each recognized block so later anchors resolve in the
    /// right region instead of re-scanning from the top.
    #[test]
    fn reapplying_anchored_insertions_is_a_noop() {
        let dir = TempDir::new().unwrap();
        let original = "fn alpha\none\ntwo fn beta junk\nfn beta\nadded\n";
        std::fs::write(dir.path().join("f.rs"), original).unwrap();
        let anchored_insert = |anchor: &str, replace: &str, line: usize| Hunk {
            context_anchors: vec![anchor.to_string()],
            search: String::new(),
            replace: replace.to_string(),
            is_end_of_file: false,
            source_line: line,
        };
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.rs".to_string(),
            move_to: None,
            hunks: vec![
                // Already present right after `fn alpha`. Recognizing it must
                // move the cursor past BOTH inserted lines; otherwise the
                // second hunk's `fn beta` anchor also sees the decoy on the
                // "two fn beta junk" line and becomes ambiguous.
                anchored_insert("fn alpha", "one\ntwo fn beta junk", 1),
                anchored_insert("fn beta", "added", 2),
            ],
        }]);
        let affected = apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(affected.already_applied, vec!["f.rs"]);
        assert!(affected.modified.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.rs")).unwrap(),
            original,
            "an already-applied insertion must not be duplicated"
        );
    }

    /// A hunk whose replace equals its search can never count as "already
    /// applied": when its text matches ambiguously the error must stand.
    #[test]
    fn noop_hunk_with_ambiguous_match_still_errors() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "x = 1;\nx = 1;\n").unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("x = 1;", "x = 1;")],
        }]);
        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("matched 2 locations"),
            "a no-op hunk must not be excused as already applied, got: {err}"
        );
    }

    /// When a hunk is recognized as already applied, the cursor resumes AFTER
    /// its replacement block — a later hunk must not re-match text that sits
    /// inside the earlier block.
    #[test]
    fn already_applied_probe_resumes_after_the_previous_hunk() {
        let dir = TempDir::new().unwrap();
        let original = "head\nN1\nN2\nR2\ntail\n";
        std::fs::write(dir.path().join("f.txt"), original).unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![
                // Search text gone, replacement present at lines 2-3.
                simple_hunk("gone1", "N1\nN2"),
                // "N2" only exists INSIDE the previous hunk's replacement.
                // With the cursor correctly past that block this hunk is also
                // already applied (its "R2" sits at line 4); a stale cursor
                // would instead match "N2" and report the patch as half-applied.
                simple_hunk("N2", "R2"),
            ],
        }]);
        let affected = apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(affected.already_applied, vec!["f.txt"]);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            original
        );
    }

    /// After a hunk matches, the next hunk's search resumes after the matched
    /// lines — an earlier duplicate of the second search text must be skipped
    /// rather than reported as ambiguous.
    #[test]
    fn hunk_cursor_advances_past_the_matched_lines() {
        let dir = TempDir::new().unwrap();
        std::fs::write(
            dir.path().join("f.txt"),
            "alpha\nmark\nbeta\ngap\nbeta\ntail\n",
        )
        .unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![
                simple_hunk("mark\nbeta", "MARK\nBETA"),
                // "beta" also occurs inside hunk 1's match; only the later
                // occurrence is visible from the advanced cursor.
                simple_hunk("beta", "BETA2"),
            ],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "alpha\nMARK\nBETA\ngap\nBETA2\ntail\n"
        );
    }

    /// An end-of-file hunk may land before the cursor, so genuine overlap with
    /// an earlier hunk's replaced range must be detected and rejected.
    #[test]
    fn eof_hunk_overlapping_an_earlier_hunk_is_rejected() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\nb\nc\n").unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![
                simple_hunk("a\nb", "A\nB"),
                Hunk {
                    context_anchors: Vec::new(),
                    search: "b\nc".to_string(),
                    replace: "B2\nC2".to_string(),
                    is_end_of_file: true,
                    source_line: 2,
                },
            ],
        }]);
        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("Overlapping hunks"),
            "hunks touching the same line must be rejected, got: {err}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "a\nb\nc\n",
            "a rejected patch must not touch the file"
        );
    }

    /// Overlap is exclusive at the boundary: a hunk that starts exactly where
    /// the previous one ends is legal.
    #[test]
    fn back_to_back_hunks_do_not_count_as_overlapping() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "a\nb\nc\nd\n").unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            hunks: vec![
                simple_hunk("a\nb", "A\nB"),
                Hunk {
                    context_anchors: Vec::new(),
                    search: "c\nd".to_string(),
                    replace: "C\nD".to_string(),
                    is_end_of_file: true,
                    source_line: 2,
                },
            ],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "A\nB\nC\nD\n"
        );
    }

    /// CRLF wins only a strict majority: a tie stays LF, so an edit never
    /// introduces carriage returns the file didn't already prefer.
    #[test]
    fn line_ending_tie_resolves_to_lf() {
        assert_eq!(dominant_line_ending("a\r\nb\nc"), "\n");
        assert_eq!(dominant_line_ending("a\r\nb\r\nc\n"), "\r\n");
    }

    /// Boundary behavior of the exact-window probe that backs already-applied
    /// detection.
    #[test]
    fn find_exact_window_edge_cases() {
        let lines: Vec<String> = ["a", "b", "c"].iter().map(ToString::to_string).collect();
        // An empty pattern never matches — otherwise the already-applied
        // probe would declare any hunk applied on a zero-line window.
        assert!(find_exact_window(&lines, &[], 0).is_none());
        // A pattern longer than the file has no window (and must not panic).
        let long: Vec<String> = ["a", "b", "c", "d"]
            .iter()
            .map(ToString::to_string)
            .collect();
        assert!(find_exact_window(&lines, &long, 0).is_none());
        // A pattern exactly as long as the file is still a legal window.
        assert_eq!(find_exact_window(&lines, &lines, 0), Some(0));
        // Matches strictly before `start` are invisible.
        assert!(find_exact_window(&lines, &lines[1..2], 2).is_none());
    }

    /// A trailing empty line in the search pattern is dropped on retry — and
    /// the replacement's trailing empty line goes with it, so the rewrite does
    /// not smuggle in an extra blank line.
    #[test]
    fn trailing_empty_search_and_replace_lines_are_dropped_together() {
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("f.txt"), "aaa\nbbb\nccc\n").unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.txt".to_string(),
            move_to: None,
            // lines() yields ["bbb", ""] / ["BBB", ""] — the trailing empties
            // must be trimmed as a pair for the hunk to land cleanly.
            hunks: vec![simple_hunk("bbb\n\n", "BBB\n\n")],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("f.txt")).unwrap(),
            "aaa\nBBB\nccc\n"
        );
    }

    /// Ambiguity errors list at most five candidates; any overflow is
    /// summarized — and the summary line appears ONLY when candidates were
    /// actually elided.
    #[test]
    fn ambiguous_candidates_beyond_the_cap_are_summarized() {
        let dir = TempDir::new().unwrap();
        let mut content = String::new();
        for i in 0..7 {
            content.push_str(&format!("fn f{i}() {{\n    dup();\n}}\n"));
        }
        std::fs::write(dir.path().join("many.rs"), &content).unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "many.rs".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("    dup();", "    unique();")],
        }]);
        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("matched 7 locations") && err.contains("and 2 more"),
            "7 matches must list 5 candidates and summarize 2, got: {err}"
        );

        std::fs::write(dir.path().join("two.rs"), "    dup();\ngap\n    dup();\n").unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "two.rs".to_string(),
            move_to: None,
            hunks: vec![simple_hunk("    dup();", "    unique();")],
        }]);
        let err = apply_patch(&patch, dir.path()).unwrap_err().to_string();
        assert!(
            err.contains("matched 2 locations") && !err.contains("and 0 more"),
            "fully-listed candidates must not grow a summary line, got: {err}"
        );
    }

    /// Guard boundaries of the whitespace near-miss scan.
    #[test]
    fn whitespace_near_miss_guard_boundaries() {
        let to_lines =
            |strs: &[&str]| -> Vec<String> { strs.iter().map(ToString::to_string).collect() };
        // A pattern spanning the whole file is still a valid candidate window.
        let lines = to_lines(&["fn a() {", "\tx = 1;", "}"]);
        let pattern = to_lines(&["fn a() {", "    x = 1;", "}"]);
        assert!(
            format_whitespace_near_miss(&lines, &pattern).is_some(),
            "a whole-file window must still be considered"
        );
        // A pattern longer than the file has no window (and must not panic).
        assert!(format_whitespace_near_miss(&lines[..2], &pattern).is_none());
        // The size cap is exclusive: a file of exactly the cap is scanned.
        let mut big = vec!["\tx = 1;".to_string()];
        big.extend((1..100_000).map(|i| format!("filler {i}")));
        assert_eq!(big.len(), 100_000);
        let pat = vec!["    x = 1;".to_string()];
        assert!(
            format_whitespace_near_miss(&big, &pat).is_some(),
            "a file of exactly the cap size must still get the near-miss hint"
        );
    }

    /// Inner anchors of a stack take the FIRST hit after their parent — that
    /// tolerance for later duplicates is the whole point of stacking, while
    /// the outermost anchor keeps its ambiguity handling.
    #[test]
    fn inner_anchor_takes_first_match_after_parent_despite_later_duplicates() {
        let dir = TempDir::new().unwrap();
        let original = "impl Zed {\n    fn bar() {\n        keep();\n    }\n}\n\
                        impl Foo {\n    fn bar() {\n        keep();\n    }\n}\n\
                        impl Baz {\n    fn bar() {\n        other();\n    }\n}\n";
        std::fs::write(dir.path().join("f.rs"), original).unwrap();
        let patch = make_patch(vec![PatchOperation::UpdateFile {
            path: "f.rs".to_string(),
            move_to: None,
            hunks: vec![Hunk {
                // `fn bar` occurs again in `impl Baz` after Foo; the inner
                // anchor must take Foo's occurrence, not give up as ambiguous.
                context_anchors: vec!["impl Foo".to_string(), "fn bar".to_string()],
                search: "        keep();".to_string(),
                replace: "        keep();\n        added();".to_string(),
                is_end_of_file: false,
                source_line: 1,
            }],
        }]);
        apply_patch(&patch, dir.path()).unwrap();
        let content = std::fs::read_to_string(dir.path().join("f.rs")).unwrap();
        assert!(
            content.contains("impl Foo {\n    fn bar() {\n        keep();\n        added();"),
            "the edit must land inside impl Foo, got:\n{content}"
        );
        assert!(
            content.contains("impl Zed {\n    fn bar() {\n        keep();\n    }\n}"),
            "impl Zed must stay untouched, got:\n{content}"
        );
    }
}
