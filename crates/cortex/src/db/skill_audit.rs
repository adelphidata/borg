use anyhow::Result;
use libsql::params;

use super::Database;

/// Outcome of recording one observed user skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillAuditOutcome {
    /// This skill name has not been seen before — its hash is now recorded.
    FirstSeen,
    /// The stored hash matches the observed one.
    Unchanged,
    /// The stored hash differs from the observed one; the stored hash has
    /// been updated to the new value. `prev_sha256` is the hash we had
    /// before this observation.
    Modified { prev_sha256: String },
}

/// Who first put a skill on disk. Kept in the database, not in the skill's
/// frontmatter: the file is text the agent can write, the row is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillOrigin {
    /// The user wrote it, or it was on disk before Borg kept this record.
    User,
    /// The agent wrote it through the skill-patch tool.
    Learned,
}

impl SkillOrigin {
    fn as_db(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Learned => "learned",
        }
    }

    /// An unknown value reads as `User`: "learned" is the claim that needs
    /// proof, and a row cannot gain it by being garbled.
    fn from_db(value: &str) -> Self {
        if value == "learned" {
            Self::Learned
        } else {
            Self::User
        }
    }
}

/// A write to a user skill that Borg itself carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillWrite<'a> {
    /// The user saved a skill that was already on disk. The content is what
    /// they submitted, so the stored hash follows it.
    UserSaved,
    /// The user made a skill that was not on disk.
    UserCreated,
    /// The agent made a skill that was not on disk.
    AgentCreated,
    /// The agent changed a skill that was on disk. `before` is the hash its
    /// `SKILL.md` had when the change began.
    AgentPatched { before: &'a str },
}

/// One row from the `skill_audit` table.
#[derive(Debug, Clone)]
pub struct SkillAuditRow {
    pub name: String,
    pub sha256: String,
    pub first_seen_at: i64,
    pub last_seen_at: i64,
    pub origin: SkillOrigin,
    /// Times the skill was used in a turn. Kept at zero: nothing counts
    /// uses yet.
    pub use_count: i64,
    /// Times the agent changed the skill after it existed.
    pub patch_count: i64,
    /// When the skill was last used. `None`: nothing records uses yet.
    pub last_used_at: Option<i64>,
    /// The agent may not change a pinned skill.
    pub pinned: bool,
}

impl Database {
    /// Record that a user skill was observed with the given content hash.
    /// Returns an outcome describing whether the hash is new, unchanged,
    /// or diverged from a prior observation.
    ///
    /// Always updates `last_seen_at`. For a divergent hash, updates
    /// `sha256` as well so the next call with the same content reports
    /// `Unchanged`.
    pub async fn record_skill_seen(&self, name: &str, sha256: &str) -> Result<SkillAuditOutcome> {
        let now = chrono::Utc::now().timestamp();
        let mut rows = self
            .conn
            .query(
                "SELECT sha256 FROM skill_audit WHERE name = ?1",
                params!(name),
            )
            .await?;
        let existing: Option<String> = match rows.next().await? {
            Some(row) => Some(row.get::<String>(0)?),
            None => None,
        };
        drop(rows);

        match existing {
            None => {
                self.conn
                    .execute(
                        "INSERT INTO skill_audit (name, sha256, first_seen_at, last_seen_at)
                     VALUES (?1, ?2, ?3, ?3)",
                        params!(name, sha256, now),
                    )
                    .await?;
                Ok(SkillAuditOutcome::FirstSeen)
            }
            Some(prev) if prev == sha256 => {
                self.conn
                    .execute(
                        "UPDATE skill_audit SET last_seen_at = ?1 WHERE name = ?2",
                        params!(now, name),
                    )
                    .await?;
                Ok(SkillAuditOutcome::Unchanged)
            }
            Some(prev) => {
                self.conn
                    .execute(
                        "UPDATE skill_audit SET sha256 = ?1, last_seen_at = ?2 WHERE name = ?3",
                        params!(sha256, now, name),
                    )
                    .await?;
                Ok(SkillAuditOutcome::Modified { prev_sha256: prev })
            }
        }
    }

    /// Record a write to a user skill that Borg itself carried out, so the
    /// tamper check does not report it: the stored hash becomes `sha256`.
    ///
    /// - A skill that was made (`UserCreated`, `AgentCreated`) is a new
    ///   skill. A row left by an earlier skill of the same name starts over:
    ///   origin by who made it, unpinned, counts at zero.
    /// - `UserSaved` keeps the origin and the pin; a skill with no row yet is
    ///   the user's.
    /// - `AgentPatched` counts one patch and keeps origin and pin. It moves
    ///   the stored hash only when that hash is the one the skill had before
    ///   the patch. Otherwise the file was changed outside Borg since the
    ///   last check, and the row is left alone so the tamper check still
    ///   reports it: an agent patch must not launder someone else's edit. A
    ///   skill with no row yet gets one as the user's, with one patch.
    pub async fn record_skill_write(
        &self,
        name: &str,
        sha256: &str,
        write: SkillWrite<'_>,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        match write {
            SkillWrite::UserCreated | SkillWrite::AgentCreated => {
                let origin = if write == SkillWrite::AgentCreated {
                    SkillOrigin::Learned
                } else {
                    SkillOrigin::User
                };
                self.conn
                    .execute(
                        "INSERT INTO skill_audit
                             (name, sha256, first_seen_at, last_seen_at, origin)
                         VALUES (?1, ?2, ?3, ?3, ?4)
                         ON CONFLICT(name) DO UPDATE SET
                             sha256 = excluded.sha256,
                             first_seen_at = excluded.first_seen_at,
                             last_seen_at = excluded.last_seen_at,
                             origin = excluded.origin,
                             use_count = 0,
                             patch_count = 0,
                             last_used_at = NULL,
                             pinned = 0",
                        params!(name, sha256, now, origin.as_db()),
                    )
                    .await?;
            }
            SkillWrite::UserSaved => {
                self.conn
                    .execute(
                        "INSERT INTO skill_audit
                             (name, sha256, first_seen_at, last_seen_at, origin)
                         VALUES (?1, ?2, ?3, ?3, 'user')
                         ON CONFLICT(name) DO UPDATE SET
                             sha256 = excluded.sha256,
                             last_seen_at = excluded.last_seen_at",
                        params!(name, sha256, now),
                    )
                    .await?;
            }
            SkillWrite::AgentPatched { before } => {
                self.conn
                    .execute(
                        "INSERT INTO skill_audit
                             (name, sha256, first_seen_at, last_seen_at, origin, patch_count)
                         VALUES (?1, ?2, ?3, ?3, 'user', 1)
                         ON CONFLICT(name) DO UPDATE SET
                             sha256 = CASE WHEN skill_audit.sha256 = ?4
                                           THEN excluded.sha256
                                           ELSE skill_audit.sha256 END,
                             last_seen_at = excluded.last_seen_at,
                             patch_count = skill_audit.patch_count + 1",
                        params!(name, sha256, now, before),
                    )
                    .await?;
            }
        }
        Ok(())
    }

    /// The agent moved a skill to a new folder: its row follows it, with
    /// origin, pin and counts, and one more patch. Who made a skill does not
    /// change because its folder was renamed.
    ///
    /// `before` and `sha256` are the `SKILL.md` hashes before and after, with
    /// the rule of [`SkillWrite::AgentPatched`]: a stored hash that is not
    /// `before` stays, so the tamper check reports the skill under its new
    /// name. A row already at `to` belonged to a skill that is gone. A skill
    /// with no row at `from` gets one at `to` as the user's.
    pub async fn move_skill_record(
        &self,
        from: &str,
        to: &str,
        before: &str,
        sha256: &str,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        self.conn.execute_batch("BEGIN IMMEDIATE").await?;
        let result: Result<()> = async {
            self.conn
                .execute("DELETE FROM skill_audit WHERE name = ?1", params!(to))
                .await?;
            let moved = self
                .conn
                .execute(
                    "UPDATE skill_audit SET
                         name = ?1,
                         sha256 = CASE WHEN sha256 = ?2 THEN ?3 ELSE sha256 END,
                         last_seen_at = ?4,
                         patch_count = patch_count + 1
                     WHERE name = ?5",
                    params!(to, before, sha256, now, from),
                )
                .await?;
            if moved == 0 {
                self.conn
                    .execute(
                        "INSERT INTO skill_audit
                             (name, sha256, first_seen_at, last_seen_at, origin, patch_count)
                         VALUES (?1, ?2, ?3, ?3, 'user', 1)",
                        params!(to, sha256, now),
                    )
                    .await?;
            }
            Ok(())
        }
        .await;
        self.finish_immediate_tx(result, "skill record move").await
    }

    /// Pin or unpin a recorded skill. Returns `false` when the name has no
    /// row; nothing is written then.
    pub async fn set_skill_pinned(&self, name: &str, pinned: bool) -> Result<bool> {
        let count = self
            .conn
            .execute(
                "UPDATE skill_audit SET pinned = ?1 WHERE name = ?2",
                params!(i64::from(pinned), name),
            )
            .await?;
        Ok(count > 0)
    }

    /// The names of all pinned skills.
    pub async fn pinned_skill_names(&self) -> Result<Vec<String>> {
        let mut rows = self
            .conn
            .query(
                "SELECT name FROM skill_audit WHERE pinned != 0 ORDER BY name",
                (),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(row.get::<String>(0)?);
        }
        Ok(out)
    }

    /// List every row in `skill_audit`, ordered by name.
    pub async fn list_skill_audit(&self) -> Result<Vec<SkillAuditRow>> {
        let stmt = self
            .conn
            .prepare(
                "SELECT name, sha256, first_seen_at, last_seen_at,
                        origin, use_count, patch_count, last_used_at, pinned
             FROM skill_audit ORDER BY name",
            )
            .await?;
        let mut rows = stmt.query(()).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(SkillAuditRow {
                name: row.get::<String>(0)?,
                sha256: row.get::<String>(1)?,
                first_seen_at: row.get::<i64>(2)?,
                last_seen_at: row.get::<i64>(3)?,
                origin: SkillOrigin::from_db(&row.get::<String>(4)?),
                use_count: row.get::<i64>(5)?,
                patch_count: row.get::<i64>(6)?,
                last_used_at: row.get::<Option<i64>>(7)?,
                pinned: row.get::<i64>(8)? != 0,
            });
        }
        Ok(out)
    }

    /// Remove a skill from the audit table (used when a skill is
    /// uninstalled so the next reinstall is treated as first-seen).
    pub async fn forget_skill_audit(&self, name: &str) -> Result<bool> {
        let count = self
            .conn
            .execute("DELETE FROM skill_audit WHERE name = ?1", params!(name))
            .await?;
        Ok(count > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn db() -> Database {
        Database::test_db().await
    }

    #[tokio::test]
    async fn record_skill_seen_first_time_inserts_row() {
        let db = db().await;
        let outcome = db.record_skill_seen("my-skill", "aaaa").await.unwrap();
        assert_eq!(outcome, SkillAuditOutcome::FirstSeen);

        let rows = db.list_skill_audit().await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "my-skill");
        assert_eq!(rows[0].sha256, "aaaa");
        // first_seen_at == last_seen_at on initial insert
        assert_eq!(rows[0].first_seen_at, rows[0].last_seen_at);
    }

    #[tokio::test]
    async fn record_skill_seen_unchanged_updates_last_seen_only() {
        let db = db().await;
        db.record_skill_seen("my-skill", "aaaa").await.unwrap();
        let first_ts = db.list_skill_audit().await.unwrap()[0].first_seen_at;

        // Sleep 1s so last_seen_at can advance (timestamps are second-resolution).
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;

        let outcome = db.record_skill_seen("my-skill", "aaaa").await.unwrap();
        assert_eq!(outcome, SkillAuditOutcome::Unchanged);

        let rows = db.list_skill_audit().await.unwrap();
        let row = &rows[0];
        assert_eq!(row.sha256, "aaaa");
        assert_eq!(row.first_seen_at, first_ts, "first_seen_at must be stable");
        assert!(
            row.last_seen_at > first_ts,
            "last_seen_at must advance on re-observation (first={first_ts}, last={})",
            row.last_seen_at,
        );
    }

    #[tokio::test]
    async fn record_skill_seen_modified_returns_previous_hash() {
        let db = db().await;
        db.record_skill_seen("my-skill", "aaaa").await.unwrap();
        let first_ts = db.list_skill_audit().await.unwrap()[0].first_seen_at;

        let outcome = db.record_skill_seen("my-skill", "bbbb").await.unwrap();
        assert_eq!(
            outcome,
            SkillAuditOutcome::Modified {
                prev_sha256: "aaaa".to_string()
            }
        );

        let rows = db.list_skill_audit().await.unwrap();
        let row = &rows[0];
        assert_eq!(row.sha256, "bbbb");
        assert_eq!(
            row.first_seen_at, first_ts,
            "first_seen_at must be preserved across modifications"
        );
    }

    async fn row(db: &Database, name: &str) -> SkillAuditRow {
        db.list_skill_audit()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.name == name)
            .unwrap_or_else(|| panic!("no audit row for {name}"))
    }

    /// A skill the tamper check finds on disk was not made by the agent.
    #[tokio::test]
    async fn a_skill_seen_on_disk_is_the_users_and_unpinned() {
        let db = db().await;
        db.record_skill_seen("my-skill", "aaaa").await.unwrap();

        let row = row(&db, "my-skill").await;
        assert_eq!(row.origin, SkillOrigin::User);
        assert_eq!((row.use_count, row.patch_count), (0, 0));
        assert_eq!(row.last_used_at, None);
        assert!(!row.pinned);
    }

    /// The origin is fixed by who made the skill; a creation is not a patch.
    #[tokio::test]
    async fn the_maker_fixes_the_origin() {
        let db = db().await;
        db.record_skill_write("mine", "aaaa", SkillWrite::UserCreated)
            .await
            .unwrap();
        db.record_skill_write("borgs", "bbbb", SkillWrite::AgentCreated)
            .await
            .unwrap();

        let mine = row(&db, "mine").await;
        assert_eq!(mine.origin, SkillOrigin::User);
        assert_eq!(mine.patch_count, 0);
        assert_eq!(mine.sha256, "aaaa");
        let borgs = row(&db, "borgs").await;
        assert_eq!(borgs.origin, SkillOrigin::Learned);
        assert_eq!(borgs.patch_count, 0);
        assert_eq!(borgs.sha256, "bbbb");
    }

    /// An agent patch of the user's skill does not make it "learned", and a
    /// user edit of a learned skill does not make it the user's.
    #[tokio::test]
    async fn later_writes_keep_the_origin_and_count_agent_patches() {
        let db = db().await;
        db.record_skill_write("mine", "a1", SkillWrite::UserCreated)
            .await
            .unwrap();
        db.record_skill_write("mine", "a2", SkillWrite::AgentPatched { before: "a1" })
            .await
            .unwrap();
        db.record_skill_write("mine", "a3", SkillWrite::AgentPatched { before: "a2" })
            .await
            .unwrap();
        db.record_skill_write("borgs", "b1", SkillWrite::AgentCreated)
            .await
            .unwrap();
        db.record_skill_write("borgs", "b2", SkillWrite::UserSaved)
            .await
            .unwrap();

        let mine = row(&db, "mine").await;
        assert_eq!(mine.origin, SkillOrigin::User);
        assert_eq!(mine.patch_count, 2);
        assert_eq!(mine.sha256, "a3");
        let borgs = row(&db, "borgs").await;
        assert_eq!(borgs.origin, SkillOrigin::Learned);
        assert_eq!(borgs.patch_count, 0, "a user edit is not an agent patch");
        assert_eq!(borgs.sha256, "b2");
    }

    /// A skill on disk that Borg never recorded (hand-made, no health check
    /// since) is the user's: an agent patch of it must not read as "the
    /// agent made this". The same holds for a first save by the user.
    #[tokio::test]
    async fn a_write_to_an_unrecorded_skill_leaves_it_the_users() {
        let db = db().await;
        db.record_skill_write("hand-made", "a1", SkillWrite::AgentPatched { before: "a0" })
            .await
            .unwrap();
        db.record_skill_write("saved", "s1", SkillWrite::UserSaved)
            .await
            .unwrap();

        let hand_made = row(&db, "hand-made").await;
        assert_eq!(hand_made.origin, SkillOrigin::User);
        assert_eq!(hand_made.patch_count, 1);
        assert_eq!(hand_made.sha256, "a1");
        let saved = row(&db, "saved").await;
        assert_eq!(saved.origin, SkillOrigin::User);
        assert_eq!(saved.patch_count, 0);
    }

    /// Someone edits a skill outside Borg; before the next health check the
    /// agent patches it. The patch must not make the outside edit look
    /// expected: the stored hash stays, so the check still reports the skill.
    #[tokio::test]
    async fn an_agent_patch_does_not_launder_a_change_made_outside_borg() {
        let db = db().await;
        db.record_skill_seen("my-skill", "known").await.unwrap();

        // On disk the file is now "edited-by-hand"; the agent turns it into
        // "after-patch".
        db.record_skill_write(
            "my-skill",
            "after-patch",
            SkillWrite::AgentPatched {
                before: "edited-by-hand",
            },
        )
        .await
        .unwrap();

        let row_now = row(&db, "my-skill").await;
        assert_eq!(row_now.sha256, "known");
        assert_eq!(row_now.patch_count, 1, "the patch is still counted");
        let outcome = db
            .record_skill_seen("my-skill", "after-patch")
            .await
            .unwrap();
        assert_eq!(
            outcome,
            SkillAuditOutcome::Modified {
                prev_sha256: "known".to_string()
            }
        );
    }

    /// A row can outlive its skill (the folder was removed by hand). A skill
    /// then made under that name is a new skill: its origin is its maker's,
    /// and it has its own counts and no pin.
    #[tokio::test]
    async fn a_skill_that_is_made_starts_over_a_stale_row() {
        for (write, origin) in [
            (SkillWrite::AgentCreated, SkillOrigin::Learned),
            (SkillWrite::UserCreated, SkillOrigin::User),
        ] {
            let db = db().await;
            // The stale row: the other maker's, pinned, with history.
            let stale = if origin == SkillOrigin::Learned {
                SkillWrite::UserCreated
            } else {
                SkillWrite::AgentCreated
            };
            db.record_skill_write("reused", "a1", stale).await.unwrap();
            db.conn
                .execute(
                    "UPDATE skill_audit
                     SET use_count = 7, patch_count = 3, last_used_at = 5,
                         first_seen_at = 1, pinned = 1
                     WHERE name = 'reused'",
                    (),
                )
                .await
                .unwrap();

            db.record_skill_write("reused", "b1", write).await.unwrap();

            let row = row(&db, "reused").await;
            assert_eq!(row.origin, origin, "{write:?}");
            assert_eq!((row.use_count, row.patch_count), (0, 0), "{write:?}");
            assert_eq!(row.last_used_at, None, "{write:?}");
            assert_eq!(row.sha256, "b1", "{write:?}");
            assert!(row.first_seen_at > 1, "{write:?}: its own first-seen time");
            assert!(
                !row.pinned,
                "{write:?}: the pin was on the skill that is gone"
            );
        }
    }

    /// The point of recording a write: the tamper check that follows sees
    /// the content it expects.
    #[tokio::test]
    async fn a_recorded_write_is_not_reported_as_modified() {
        let db = db().await;
        db.record_skill_seen("my-skill", "old").await.unwrap();
        db.record_skill_write(
            "my-skill",
            "new",
            SkillWrite::AgentPatched { before: "old" },
        )
        .await
        .unwrap();

        let outcome = db.record_skill_seen("my-skill", "new").await.unwrap();
        assert_eq!(outcome, SkillAuditOutcome::Unchanged);
    }

    #[tokio::test]
    async fn a_pin_is_set_and_cleared_on_a_recorded_skill_only() {
        let db = db().await;
        db.record_skill_seen("kept", "aaaa").await.unwrap();
        db.record_skill_seen("free", "bbbb").await.unwrap();

        assert!(db.set_skill_pinned("kept", true).await.unwrap());
        assert!(row(&db, "kept").await.pinned);
        assert_eq!(db.pinned_skill_names().await.unwrap(), vec!["kept"]);

        assert!(db.set_skill_pinned("kept", false).await.unwrap());
        assert!(!row(&db, "kept").await.pinned);
        assert!(db.pinned_skill_names().await.unwrap().is_empty());

        assert!(!db.set_skill_pinned("never-seen", true).await.unwrap());
        assert_eq!(db.list_skill_audit().await.unwrap().len(), 2);
    }

    /// A save or a patch through Borg must not drop the pin or the origin.
    #[tokio::test]
    async fn a_save_and_a_patch_keep_the_pin() {
        let db = db().await;
        db.record_skill_write("kept", "a1", SkillWrite::AgentCreated)
            .await
            .unwrap();
        db.set_skill_pinned("kept", true).await.unwrap();
        db.record_skill_write("kept", "a2", SkillWrite::UserSaved)
            .await
            .unwrap();
        db.record_skill_write("kept", "a3", SkillWrite::AgentPatched { before: "a2" })
            .await
            .unwrap();

        let kept = row(&db, "kept").await;
        assert!(kept.pinned);
        assert_eq!(kept.origin, SkillOrigin::Learned);
        assert_eq!(kept.sha256, "a3");
    }

    /// A renamed folder is the same skill: who made it, its pin and its
    /// counts go with it, and nothing stays under the old name.
    #[tokio::test]
    async fn a_moved_skill_keeps_its_record() {
        let db = db().await;
        db.record_skill_write("old-name", "a1", SkillWrite::UserCreated)
            .await
            .unwrap();
        db.conn
            .execute(
                "UPDATE skill_audit SET use_count = 4, first_seen_at = 9 WHERE name = 'old-name'",
                (),
            )
            .await
            .unwrap();
        // A row left at the target by a skill that is gone.
        db.record_skill_write("new-name", "zz", SkillWrite::AgentCreated)
            .await
            .unwrap();

        db.move_skill_record("old-name", "new-name", "a1", "a2")
            .await
            .unwrap();

        let rows = db.list_skill_audit().await.unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        let moved = &rows[0];
        assert_eq!(moved.name, "new-name");
        assert_eq!(
            moved.origin,
            SkillOrigin::User,
            "a rename does not make it learned"
        );
        assert_eq!(moved.sha256, "a2");
        assert_eq!((moved.use_count, moved.patch_count), (4, 1));
        assert_eq!(moved.first_seen_at, 9);
    }

    /// The move has the patch's rule for a file changed outside Borg, and a
    /// skill with no row is the user's under its new name.
    #[tokio::test]
    async fn a_move_does_not_launder_and_an_unrecorded_skill_stays_the_users() {
        let db = db().await;
        db.record_skill_seen("old-name", "known").await.unwrap();
        db.move_skill_record("old-name", "new-name", "edited-by-hand", "after")
            .await
            .unwrap();
        assert_eq!(row(&db, "new-name").await.sha256, "known");

        db.move_skill_record("never-seen", "landed", "x", "y")
            .await
            .unwrap();
        let landed = row(&db, "landed").await;
        assert_eq!(landed.origin, SkillOrigin::User);
        assert_eq!((landed.sha256.as_str(), landed.patch_count), ("y", 1));
    }

    /// A garbled origin never reads as "learned".
    #[tokio::test]
    async fn an_unknown_origin_reads_as_the_users() {
        let db = db().await;
        db.record_skill_seen("odd", "aaaa").await.unwrap();
        db.conn
            .execute(
                "UPDATE skill_audit SET origin = 'LEARNED ' WHERE name = 'odd'",
                (),
            )
            .await
            .unwrap();

        assert_eq!(row(&db, "odd").await.origin, SkillOrigin::User);
    }

    #[tokio::test]
    async fn forget_skill_audit_removes_row() {
        let db = db().await;
        db.record_skill_seen("my-skill", "aaaa").await.unwrap();
        assert!(db.forget_skill_audit("my-skill").await.unwrap());
        assert!(db.list_skill_audit().await.unwrap().is_empty());
        // second forget is a no-op
        assert!(!db.forget_skill_audit("my-skill").await.unwrap());
    }

    #[tokio::test]
    async fn forget_does_not_reset_first_seen_on_reinsert() {
        // After `forget`, a re-observation should be treated as FirstSeen,
        // not as an unchanged continuation — this is the contract that
        // lets uninstall/reinstall cleanly reset audit state.
        let db = db().await;
        db.record_skill_seen("my-skill", "aaaa").await.unwrap();
        db.forget_skill_audit("my-skill").await.unwrap();
        let outcome = db.record_skill_seen("my-skill", "aaaa").await.unwrap();
        assert_eq!(outcome, SkillAuditOutcome::FirstSeen);
    }
}
