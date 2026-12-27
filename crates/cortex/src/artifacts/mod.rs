//! Artifacts: what Borg makes for the person to look at and use, beside the
//! conversation it was made in.
//!
//! An artifact has a kind, a title and versions. Every change is a new
//! version and no version is ever rewritten, so the person can step back to
//! any state it has been in. The record is in the database
//! ([`crate::db::ArtifactRow`]); the content of each version is a file in
//! the Borg's home ([`store`]).
//!
//! A `view` is data sets and a layout over a closed catalog of widgets
//! ([`spec`]), drawn by the clients' own components. A `page` is one HTML
//! file the model wrote ([`page`]), shown as untrusted content in a frame.

pub mod checks;
pub mod document;
pub mod page;
pub mod planner;
pub mod requests;
pub mod share;
pub mod spec;
pub mod store;

use std::path::Path;

use anyhow::{Context, Result};

use crate::db::{ArtifactRow, Database};

/// How many versions of one artifact are kept. Past that the oldest go.
pub const MAX_VERSIONS: u32 = 30;
/// The title of an artifact nobody named.
pub const UNTITLED: &str = "Untitled";

/// What an artifact is, which decides how its content is written and drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A [`spec::ViewSpec`] as JSON.
    View,
    /// One self-contained HTML file.
    Page,
}

impl Kind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::View => "view",
            Self::Page => "page",
        }
    }

    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "view" => Some(Self::View),
            "page" => Some(Self::Page),
            _ => None,
        }
    }

    /// The extension of a version's file.
    const fn extension(self) -> &'static str {
        match self {
            Self::View => "json",
            Self::Page => "html",
        }
    }
}

/// A title as it is stored: trimmed, on one line, and not empty.
pub fn clean_title(raw: &str) -> String {
    let title: String = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(spec::MAX_TITLE_CHARS)
        .collect();
    if title.is_empty() {
        UNTITLED.to_owned()
    } else {
        title
    }
}

/// Make an artifact whose first version is `content`.
pub async fn create(
    db: &Database,
    root: &Path,
    session_id: &str,
    kind: Kind,
    title: &str,
    content: &[u8],
) -> Result<ArtifactRow> {
    let id = store::new_id();
    store::write(root, &id, 1, kind, content)?;
    match db
        .insert_artifact(&id, session_id, kind.as_str(), title, content.len())
        .await
    {
        Ok(row) => Ok(row),
        Err(e) => {
            // Content nothing records is not an artifact.
            store::remove(root, &id);
            Err(e)
        }
    }
}

/// Add `content` as the next version of `artifact`, under `title`. Returns
/// the artifact as it now stands, or `None` when it was deleted meanwhile.
pub async fn add_version(
    db: &Database,
    root: &Path,
    artifact: &ArtifactRow,
    title: &str,
    content: &[u8],
) -> Result<Option<ArtifactRow>> {
    let kind = Kind::parse(&artifact.kind).with_context(|| {
        format!(
            "artifact {} has the unknown kind {}",
            artifact.id, artifact.kind
        )
    })?;
    // The database gives out the version number, so the content waits under
    // a name of its own until the number is known.
    let pending = store::write_pending(root, &artifact.id, content)?;
    let row = match db
        .add_artifact_version(&artifact.id, title, content.len())
        .await
    {
        Ok(Some(row)) => row,
        other => {
            let _ = std::fs::remove_file(&pending);
            return other;
        }
    };
    store::keep_pending(root, &pending, &artifact.id, row.version, kind)?;
    for version in db
        .prune_artifact_versions(&artifact.id, MAX_VERSIONS)
        .await?
    {
        store::remove_version(root, &artifact.id, version, kind);
    }
    Ok(Some(row))
}

/// The content of one version of an artifact: the newest when `version` is
/// `None`. `None` when there is no such artifact or version.
pub async fn content(
    db: &Database,
    root: &Path,
    id: &str,
    version: Option<i64>,
) -> Result<Option<(ArtifactRow, i64, Vec<u8>)>> {
    if !store::is_id(id) {
        return Ok(None);
    }
    let Some(row) = db.get_artifact(id).await? else {
        return Ok(None);
    };
    let Some(kind) = Kind::parse(&row.kind) else {
        return Ok(None);
    };
    let version = version.unwrap_or(row.version);
    Ok(store::read(root, id, version, kind).map(|bytes| (row, version, bytes)))
}

/// One version of an artifact as it was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Saved {
    pub artifact: ArtifactRow,
    pub kind: Kind,
    pub version: i64,
    /// The title the artifact had at this version. A later version can
    /// carry another one, and whoever is shown this version is shown this
    /// title.
    pub title: String,
    pub content: Vec<u8>,
}

/// One version of an artifact with the title it was saved under: the newest
/// when `version` is `None`. `None` when there is no such artifact or
/// version.
pub async fn saved(
    db: &Database,
    root: &Path,
    id: &str,
    version: Option<i64>,
) -> Result<Option<Saved>> {
    let Some((artifact, version, content)) = content(db, root, id, version).await? else {
        return Ok(None);
    };
    let Some(kind) = Kind::parse(&artifact.kind) else {
        return Ok(None);
    };
    let title = if version == artifact.version {
        artifact.title.clone()
    } else {
        db.list_artifact_versions(id)
            .await?
            .into_iter()
            .find(|held| held.version == version)
            .map_or_else(|| artifact.title.clone(), |held| held.title)
    };
    Ok(Some(Saved {
        artifact,
        kind,
        version,
        title,
        content,
    }))
}

/// Remove an artifact and everything kept for it. Returns whether it existed.
pub async fn delete(db: &Database, root: &Path, id: &str) -> Result<bool> {
    if !store::is_id(id) {
        return Ok(false);
    }
    let existed = db.delete_artifact(id).await?;
    store::remove(root, id);
    Ok(existed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_is_one_line_and_never_empty() {
        assert_eq!(clean_title("  Sales\n by  region "), "Sales by region");
        assert_eq!(clean_title(" \n "), UNTITLED);
        assert_eq!(
            clean_title(&"x".repeat(500)).chars().count(),
            spec::MAX_TITLE_CHARS
        );
    }

    #[tokio::test]
    async fn every_version_reads_back_as_it_was_written() {
        let db = Database::test_db().await;
        let root = tempfile::tempdir().unwrap();
        let made = create(&db, root.path(), "s1", Kind::View, "Sales", b"one")
            .await
            .unwrap();
        let next = add_version(&db, root.path(), &made, "Sales 2", b"two")
            .await
            .unwrap()
            .expect("the artifact exists");
        assert_eq!(next.version, 2);

        let read = |version| {
            let (db, root, id) = (&db, root.path(), made.id.as_str());
            async move {
                content(db, root, id, version)
                    .await
                    .unwrap()
                    .map(|(_, version, bytes)| (version, bytes))
            }
        };
        assert_eq!(read(None).await, Some((2, b"two".to_vec())));
        assert_eq!(read(Some(1)).await, Some((1, b"one".to_vec())));
        assert_eq!(read(Some(3)).await, None);
    }

    #[tokio::test]
    async fn versions_past_the_cap_lose_their_files_too() {
        let db = Database::test_db().await;
        let root = tempfile::tempdir().unwrap();
        let mut row = create(&db, root.path(), "s1", Kind::View, "t", b"v1")
            .await
            .unwrap();
        for n in 0..MAX_VERSIONS {
            row = add_version(
                &db,
                root.path(),
                &row,
                "t",
                format!("v{}", n + 2).as_bytes(),
            )
            .await
            .unwrap()
            .unwrap();
        }
        assert!(content(&db, root.path(), &row.id, Some(1))
            .await
            .unwrap()
            .is_none());
        let files = std::fs::read_dir(root.path().join(&row.id))
            .unwrap()
            .count();
        assert_eq!(files, MAX_VERSIONS as usize);
    }

    #[tokio::test]
    async fn a_deleted_artifact_leaves_nothing_behind() {
        let db = Database::test_db().await;
        let root = tempfile::tempdir().unwrap();
        let row = create(&db, root.path(), "s1", Kind::View, "t", b"v1")
            .await
            .unwrap();
        assert!(delete(&db, root.path(), &row.id).await.unwrap());
        assert!(!root.path().join(&row.id).exists());
        assert!(content(&db, root.path(), &row.id, None)
            .await
            .unwrap()
            .is_none());
        // An id that is not one of ours never reaches the disk.
        assert!(!delete(&db, root.path(), "../etc").await.unwrap());
    }
}
