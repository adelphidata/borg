//! `artifacts` and `artifact_versions`: what Borg has made for the person to
//! look at and use, and every state each one has been in.
//!
//! A row here is the record; the content of a version is a file under the
//! data dir ([`crate::artifacts::store`]). A version is written once and
//! never changed, so going back to an earlier one is always possible.

use anyhow::{Context, Result};
use libsql::params;

use super::Database;

/// One row of `artifacts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRow {
    pub id: String,
    /// The conversation it was made in.
    pub session_id: String,
    /// `view` or `page`.
    pub kind: String,
    pub title: String,
    /// The newest version.
    pub version: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// One row of `artifact_versions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactVersionRow {
    pub version: i64,
    /// The title the artifact had at this version.
    pub title: String,
    pub bytes: i64,
    pub created_at: i64,
}

const ARTIFACT_COLUMNS: &str =
    "id, session_id, kind, title, current_version, created_at, updated_at";

fn artifact_row(row: &libsql::Row) -> Result<ArtifactRow> {
    Ok(ArtifactRow {
        id: row.get(0)?,
        session_id: row.get(1)?,
        kind: row.get(2)?,
        title: row.get(3)?,
        version: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
    })
}

impl Database {
    /// Record a new artifact at version 1.
    pub async fn insert_artifact(
        &self,
        id: &str,
        session_id: &str,
        kind: &str,
        title: &str,
        bytes: usize,
    ) -> Result<ArtifactRow> {
        let now = chrono::Utc::now().timestamp();
        self.conn.execute_batch("BEGIN IMMEDIATE").await?;
        let result = async {
            self.conn
                .execute(
                    "INSERT INTO artifacts
                         (id, session_id, kind, title, current_version, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5, ?5)",
                    params!(id, session_id, kind, title, now),
                )
                .await?;
            self.conn
                .execute(
                    "INSERT INTO artifact_versions (artifact_id, version, title, bytes, created_at)
                     VALUES (?1, 1, ?2, ?3, ?4)",
                    params!(id, title, bytes as i64, now),
                )
                .await?;
            Ok(())
        }
        .await;
        self.finish_immediate_tx(result, "insert artifact").await?;
        Ok(ArtifactRow {
            id: id.to_owned(),
            session_id: session_id.to_owned(),
            kind: kind.to_owned(),
            title: title.to_owned(),
            version: 1,
            created_at: now,
            updated_at: now,
        })
    }

    /// Record the next version of an artifact, under `title`. Returns the
    /// artifact as it now stands, or `None` when there is no such artifact.
    pub async fn add_artifact_version(
        &self,
        id: &str,
        title: &str,
        bytes: usize,
    ) -> Result<Option<ArtifactRow>> {
        let now = chrono::Utc::now().timestamp();
        self.conn.execute_batch("BEGIN IMMEDIATE").await?;
        let result = async {
            let n = self
                .conn
                .execute(
                    "UPDATE artifacts
                     SET current_version = current_version + 1, title = ?2, updated_at = ?3
                     WHERE id = ?1",
                    params!(id, title, now),
                )
                .await?;
            if n == 0 {
                return Ok(false);
            }
            self.conn
                .execute(
                    "INSERT INTO artifact_versions (artifact_id, version, title, bytes, created_at)
                     SELECT id, current_version, title, ?2, ?3 FROM artifacts WHERE id = ?1",
                    params!(id, bytes as i64, now),
                )
                .await?;
            Ok(true)
        }
        .await;
        if !self
            .finish_immediate_tx(result, "add artifact version")
            .await?
        {
            return Ok(None);
        }
        self.get_artifact(id).await
    }

    pub async fn get_artifact(&self, id: &str) -> Result<Option<ArtifactRow>> {
        let mut rows = self
            .conn
            .query(
                &format!("SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE id = ?1"),
                params!(id),
            )
            .await?;
        rows.next().await?.as_ref().map(artifact_row).transpose()
    }

    /// Artifacts, the most recently changed first: those of one conversation,
    /// or all of them.
    pub async fn list_artifacts(
        &self,
        session_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<ArtifactRow>> {
        let mut rows = self
            .conn
            .query(
                &format!(
                    "SELECT {ARTIFACT_COLUMNS} FROM artifacts
                     WHERE ?1 IS NULL OR session_id = ?1
                     ORDER BY updated_at DESC, id
                     LIMIT ?2"
                ),
                params!(session_id, i64::from(limit)),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(artifact_row(&row)?);
        }
        Ok(out)
    }

    /// The versions of an artifact that are still kept, newest first.
    pub async fn list_artifact_versions(&self, id: &str) -> Result<Vec<ArtifactVersionRow>> {
        let mut rows = self
            .conn
            .query(
                "SELECT version, title, bytes, created_at FROM artifact_versions
                 WHERE artifact_id = ?1 ORDER BY version DESC",
                params!(id),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(ArtifactVersionRow {
                version: row.get(0)?,
                title: row.get(1)?,
                bytes: row.get(2)?,
                created_at: row.get(3)?,
            });
        }
        Ok(out)
    }

    /// Forget all but the newest `keep` versions. Returns the versions
    /// forgotten, whose files the caller removes.
    pub async fn prune_artifact_versions(&self, id: &str, keep: u32) -> Result<Vec<i64>> {
        let mut rows = self
            .conn
            .query(
                "DELETE FROM artifact_versions
                 WHERE artifact_id = ?1
                   AND version <= (SELECT current_version FROM artifacts WHERE id = ?1) - ?2
                 RETURNING version",
                params!(id, i64::from(keep)),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(row.get::<i64>(0).context("pruned version")?);
        }
        Ok(out)
    }

    /// Remove an artifact, its versions and its share links. Returns whether
    /// it existed.
    pub async fn delete_artifact(&self, id: &str) -> Result<bool> {
        self.conn.execute_batch("BEGIN IMMEDIATE").await?;
        let result = async {
            // Children first: the cascade needs `foreign_keys`, and this must
            // not depend on a pragma.
            for table in ["artifact_shares", "artifact_versions"] {
                self.conn
                    .execute(
                        &format!("DELETE FROM {table} WHERE artifact_id = ?1"),
                        params!(id),
                    )
                    .await?;
            }
            let n = self
                .conn
                .execute("DELETE FROM artifacts WHERE id = ?1", params!(id))
                .await?;
            Ok(n > 0)
        }
        .await;
        self.finish_immediate_tx(result, "delete artifact").await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn each_version_keeps_the_title_it_was_made_under() {
        let db = Database::test_db().await;
        let made = db
            .insert_artifact("a", "s1", "view", "Sales", 10)
            .await
            .unwrap();
        assert_eq!(made.version, 1);

        let next = db
            .add_artifact_version("a", "Sales by region", 20)
            .await
            .unwrap()
            .expect("the artifact exists");
        assert_eq!((next.version, next.title.as_str()), (2, "Sales by region"));

        let versions = db.list_artifact_versions("a").await.unwrap();
        let seen: Vec<(i64, &str, i64)> = versions
            .iter()
            .map(|v| (v.version, v.title.as_str(), v.bytes))
            .collect();
        assert_eq!(seen, [(2, "Sales by region", 20), (1, "Sales", 10)]);
    }

    #[tokio::test]
    async fn a_version_of_nothing_is_not_recorded() {
        let db = Database::test_db().await;
        assert!(db
            .add_artifact_version("gone", "x", 1)
            .await
            .unwrap()
            .is_none());
        assert!(db.list_artifact_versions("gone").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pruning_forgets_the_oldest_and_says_which() {
        let db = Database::test_db().await;
        db.insert_artifact("a", "s1", "view", "t", 1).await.unwrap();
        for _ in 0..4 {
            db.add_artifact_version("a", "t", 1).await.unwrap();
        }
        let mut gone = db.prune_artifact_versions("a", 3).await.unwrap();
        gone.sort_unstable();
        assert_eq!(gone, [1, 2]);
        let kept: Vec<i64> = db
            .list_artifact_versions("a")
            .await
            .unwrap()
            .iter()
            .map(|v| v.version)
            .collect();
        assert_eq!(kept, [5, 4, 3]);
    }

    #[tokio::test]
    async fn a_list_is_one_conversation_or_all_of_them() {
        let db = Database::test_db().await;
        db.insert_artifact("a", "s1", "view", "A", 1).await.unwrap();
        db.insert_artifact("b", "s2", "view", "B", 1).await.unwrap();
        let ids = |rows: Vec<ArtifactRow>| -> Vec<String> {
            let mut ids: Vec<String> = rows.into_iter().map(|r| r.id).collect();
            ids.sort();
            ids
        };
        assert_eq!(ids(db.list_artifacts(Some("s1"), 10).await.unwrap()), ["a"]);
        assert_eq!(ids(db.list_artifacts(None, 10).await.unwrap()), ["a", "b"]);
    }

    #[tokio::test]
    async fn deleting_takes_the_versions_with_it() {
        let db = Database::test_db().await;
        db.insert_artifact("a", "s1", "view", "A", 1).await.unwrap();
        assert!(db.delete_artifact("a").await.unwrap());
        assert!(db.get_artifact("a").await.unwrap().is_none());
        assert!(db.list_artifact_versions("a").await.unwrap().is_empty());
        assert!(
            !db.delete_artifact("a").await.unwrap(),
            "it is gone already"
        );
    }
}
