use super::models::{
    ClaimedTask, FailedRunGroup, NewTask, ScheduledTaskRow, TaskCreateOptions, TaskRunRow,
    UpdateTask,
};
use super::Database;
use anyhow::Result;
use libsql::params;

/// How far back [`Database::consecutive_failed_runs`] looks. Bounds the scan
/// on a task with a long run history; any alert threshold is far below this.
const CONSECUTIVE_FAILURE_WINDOW: i64 = 64;

/// Column list shared by all scheduled-task SELECT queries.
/// Slack past a task's timeout before a `running` row stops counting as a
/// run in flight (see `Database::live_run_floor`). Covers the time between
/// the executor's timeout firing and the run row being settled.
const LIVE_RUN_GRACE_SECS: i64 = 10 * 60;

const TASK_COLUMNS: &str = "id, name, prompt, schedule_type, schedule_expr, timezone, status, next_run, created_at, max_retries, retry_count, retry_after, last_error, timeout_ms, delivery_channel, delivery_target, allowed_tools, task_type, pre_run_command, pre_run_cwd, pre_run_timeout_ms, bypass_quiet_hours_once, min_interval_secs, last_response_hash, model, model_provider, monitor_mode, last_pre_run_hash, continuity, run_now_requested, failure_delivery_channel, failure_delivery_target";

/// Returns true if `pid` is alive on this host: it exists and is not a
/// zombie. A crashed runner whose parent has not reaped it yet still owns a
/// pid, and treating that as alive would hold the task lock until the
/// heartbeat fallback expires. EPERM is treated as alive (conservative:
/// never starve a live daemon).
///
/// Assumes a single PID namespace (borgd is a single-host agent, DB lives at
/// `~/.borg/borg.db`). Inside a sandboxed PID-namespace container the probe
/// would see only namespace-local processes, which is still correct because
/// the recorded PID was also written from that namespace.
fn pid_alive(pid: u32) -> bool {
    crate::util::process_tree::pid_is_running(pid)
}

/// Whether the daemon that wrote a lock row (`pid`, `heartbeat_at`) can
/// still be running. A heartbeat earlier than this boot cannot have come
/// from any process alive now, whatever `pid_alive` says about the number:
/// after a reboot the kernel reissues PIDs from the start, and a root-owned
/// process on the reused number answers the probe with `EPERM`, which reads
/// as alive. Without a readable boot time the PID probe stands alone.
///
/// The comparison carries one refresh interval of slack
/// ([`crate::constants::DAEMON_LOOP_INTERVAL`]): boot time is reported as
/// wall-clock minus uptime, so an NTP step forward after boot (hosts with no
/// RTC) moves it later than the last heartbeat a *live* daemon wrote up to
/// one interval ago. Without the slack `doctor --repair` or the maintenance
/// sweep could delete that live lock and bounce the daemon. A real reboot
/// takes longer than one interval to reach the lock, so the slack costs
/// nothing there.
fn lock_owner_alive(pid: u32, heartbeat_at: i64, boot_time: Option<i64>) -> bool {
    let slack = crate::constants::DAEMON_LOOP_INTERVAL.as_secs() as i64;
    if boot_time.is_some_and(|boot| heartbeat_at < boot - slack) {
        return false;
    }
    pid_alive(pid)
}

fn map_task_row(row: &libsql::Row) -> Result<ScheduledTaskRow> {
    Ok(ScheduledTaskRow {
        id: row.get::<String>(0)?,
        name: row.get::<String>(1)?,
        prompt: row.get::<String>(2)?,
        schedule_type: row.get::<String>(3)?,
        schedule_expr: row.get::<String>(4)?,
        timezone: row.get::<String>(5)?,
        status: row.get::<String>(6)?,
        next_run: row.get::<Option<i64>>(7)?,
        created_at: row.get::<i64>(8)?,
        max_retries: row.get::<i64>(9)? as i32,
        retry_count: row.get::<i64>(10)? as i32,
        retry_after: row.get::<Option<i64>>(11)?,
        last_error: row.get::<Option<String>>(12)?,
        timeout_ms: row.get::<i64>(13)?,
        delivery_channel: row.get::<Option<String>>(14)?,
        delivery_target: row.get::<Option<String>>(15)?,
        allowed_tools: row.get::<Option<String>>(16)?,
        task_type: row
            .get::<Option<String>>(17)?
            .unwrap_or_else(|| "prompt".to_string()),
        pre_run_command: row.get::<Option<String>>(18)?,
        pre_run_cwd: row.get::<Option<String>>(19)?,
        pre_run_timeout_ms: row
            .get::<Option<i64>>(20)?
            .unwrap_or(crate::constants::PRE_RUN_DEFAULT_TIMEOUT_MS as i64),
        bypass_quiet_hours_once: row.get::<Option<i64>>(21)?.unwrap_or(0) != 0,
        min_interval_secs: row.get::<Option<i64>>(22)?,
        last_response_hash: row.get::<Option<String>>(23)?,
        model: row.get::<Option<String>>(24)?,
        model_provider: row.get::<Option<String>>(25)?,
        monitor_mode: row.get::<Option<i64>>(26)?.unwrap_or(0) != 0,
        last_pre_run_hash: row.get::<Option<String>>(27)?,
        continuity: row.get::<Option<i64>>(28)?.unwrap_or(0) != 0,
        run_now_requested: row.get::<Option<i64>>(29)?.unwrap_or(0) != 0,
        failure_delivery_channel: row.get::<Option<String>>(30)?,
        failure_delivery_target: row.get::<Option<String>>(31)?,
    })
}

impl Database {
    /// Insert a new scheduled task into the database, active and with the
    /// default failure route. See [`Self::create_task_with_options`].
    pub async fn create_task(&self, task: &NewTask<'_>) -> Result<()> {
        self.create_task_with_options(task, &TaskCreateOptions::default())
            .await
    }

    /// Insert a new scheduled task with [`TaskCreateOptions`] applied in the
    /// same write — a `paused` task is born paused, never active for a tick.
    pub async fn create_task_with_options(
        &self,
        task: &NewTask<'_>,
        options: &TaskCreateOptions<'_>,
    ) -> Result<()> {
        let now = chrono::Utc::now().timestamp();
        let status = if options.paused {
            crate::tasks::TASK_STATUS_PAUSED
        } else {
            crate::tasks::TASK_STATUS_ACTIVE
        };
        let max_retries = task.max_retries.unwrap_or(3);
        let timeout_ms = task
            .timeout_ms
            .unwrap_or(crate::constants::SCHEDULED_TASK_DEFAULT_TIMEOUT_MS as i64);
        let pre_run_timeout_ms = task
            .pre_run_timeout_ms
            .unwrap_or(crate::constants::PRE_RUN_DEFAULT_TIMEOUT_MS as i64);
        self.conn.execute(
            "INSERT INTO scheduled_tasks (id, name, prompt, schedule_type, schedule_expr, timezone, status, next_run, created_at, max_retries, timeout_ms, delivery_channel, delivery_target, allowed_tools, task_type, pre_run_command, pre_run_cwd, pre_run_timeout_ms, min_interval_secs, continuity, failure_delivery_channel, failure_delivery_target)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?20, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?21, ?22)",
            params!(task.id, task.name, task.prompt, task.schedule_type, task.schedule_expr, task.timezone, task.next_run, now, max_retries, timeout_ms, task.delivery_channel, task.delivery_target, task.allowed_tools, task.task_type, task.pre_run_command, task.pre_run_cwd, pre_run_timeout_ms, task.min_interval_secs, i64::from(task.continuity), status, options.failure_delivery_channel, options.failure_delivery_target),
        ).await?;
        Ok(())
    }

    /// Ask the scheduler to fire a task on its next tick without moving its
    /// `next_run`. The claim path clears the flag; see
    /// [`Self::claim_due_tasks`]. Returns false when no such task exists.
    /// Returns false when no such task exists **or** it is not active.
    ///
    /// The active gate lives in the `UPDATE` itself so no caller can skip
    /// it. A marker set on a paused task would sit in the row invisibly and
    /// fire the instant someone resumed it, which is not what either lane's
    /// operator asked for.
    pub async fn request_task_run_now(&self, task_id: &str) -> Result<bool> {
        let updated = self
            .conn
            .execute(
                "UPDATE scheduled_tasks SET run_now_requested = 1 \
                 WHERE id = ?1 AND status = ?2",
                params!(task_id, crate::tasks::TASK_STATUS_ACTIVE),
            )
            .await?;
        Ok(updated > 0)
    }

    /// Set (or clear, with `None`) where a task's failure notices go. Returns
    /// false when no such task exists. See
    /// [`ScheduledTaskRow::failure_delivery_channel`].
    pub async fn set_task_failure_delivery(
        &self,
        task_id: &str,
        channel: Option<&str>,
        target: Option<&str>,
    ) -> Result<bool> {
        let updated = self
            .conn
            .execute(
                "UPDATE scheduled_tasks SET failure_delivery_channel = ?1, \
                 failure_delivery_target = ?2 WHERE id = ?3",
                params!(channel, target, task_id),
            )
            .await?;
        Ok(updated > 0)
    }

    /// Ids of every task that currently has a run in the `running` state.
    /// Tasks with a `running` run row that started at or after
    /// `started_at_min`.
    ///
    /// The floor is what makes this usable as "is this task in flight right
    /// now". A daemon killed mid-run leaves its `running` row behind until
    /// the nightly sweep heals it, and an unbounded query would report that
    /// corpse as a live run — hiding the very task whose outage the caller
    /// is looking for.
    pub async fn tasks_with_running_runs(
        &self,
        started_at_min: i64,
    ) -> Result<std::collections::HashSet<String>> {
        let mut rows = self
            .conn
            .query(
                "SELECT DISTINCT task_id FROM task_runs WHERE status = ?1 AND started_at >= ?2",
                params!(crate::tasks::RUN_STATUS_RUNNING, started_at_min),
            )
            .await?;
        let mut out = std::collections::HashSet::new();
        while let Some(row) = rows.next().await? {
            out.insert(row.get::<String>(0)?);
        }
        Ok(out)
    }

    /// Turn run-to-run continuity on or off for a task.
    pub async fn set_task_continuity(&self, task_id: &str, continuity: bool) -> Result<()> {
        self.conn
            .execute(
                "UPDATE scheduled_tasks SET continuity = ?1 WHERE id = ?2",
                params!(i64::from(continuity), task_id),
            )
            .await?;
        Ok(())
    }

    /// List all scheduled tasks ordered by creation time descending.
    pub async fn list_tasks(&self) -> Result<Vec<ScheduledTaskRow>> {
        let sql = format!("SELECT {TASK_COLUMNS} FROM scheduled_tasks ORDER BY created_at DESC");
        let mut rows = self.conn.query(&sql, ()).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(map_task_row(&row)?);
        }
        Ok(out)
    }

    /// Fetch active tasks whose next_run is at or before `now` and not pending retry.
    pub async fn get_due_tasks(&self, now: i64) -> Result<Vec<ScheduledTaskRow>> {
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM scheduled_tasks \
             WHERE status = 'active' AND next_run IS NOT NULL AND next_run <= ?1 \
             AND retry_after IS NULL \
             ORDER BY next_run ASC"
        );
        let mut rows = self.conn.query(&sql, params!(now)).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(map_task_row(&row)?);
        }
        Ok(out)
    }

    /// Update a task's status. Returns true if the task was found.
    pub async fn update_task_status(&self, id: &str, status: &str) -> Result<bool> {
        // Leaving `active` drops a pending run-now: a marker armed before a
        // pause would otherwise fire the instant the task is resumed — the
        // same unrequested run `request_task_run_now` refuses to arm on a
        // paused task.
        let updated = self
            .conn
            .execute(
                "UPDATE scheduled_tasks SET status = ?1, \
                 run_now_requested = CASE WHEN ?1 = ?3 THEN run_now_requested ELSE 0 END \
                 WHERE id = ?2",
                params!(status, id, crate::tasks::TASK_STATUS_ACTIVE),
            )
            .await?;
        Ok(updated > 0)
    }

    /// Set a task's next scheduled run time.
    pub async fn update_task_next_run(&self, id: &str, next_run: Option<i64>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE scheduled_tasks SET next_run = ?1 WHERE id = ?2",
                params!(next_run, id),
            )
            .await?;
        Ok(())
    }

    /// Record a completed task execution in the task_runs table.
    pub async fn record_task_run(
        &self,
        task_id: &str,
        started_at: i64,
        duration_ms: i64,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Result<()> {
        let status = if error.is_some() {
            crate::tasks::RUN_STATUS_FAILED
        } else {
            crate::tasks::RUN_STATUS_SUCCESS
        };
        self.conn
            .execute(
                "INSERT INTO task_runs (task_id, started_at, duration_ms, result, error, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params!(task_id, started_at, duration_ms, result, error, status),
            )
            .await?;
        Ok(())
    }

    /// Fetch recent execution history for a task, newest first.
    pub async fn task_run_history(&self, task_id: &str, limit: usize) -> Result<Vec<TaskRunRow>> {
        let mut rows = self
            .conn
            .query(
                "SELECT id, task_id, started_at, duration_ms, result, error, status
             FROM task_runs WHERE task_id = ?1 ORDER BY started_at DESC LIMIT ?2",
                params!(task_id, limit as i64),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(TaskRunRow {
                id: row.get::<i64>(0)?,
                task_id: row.get::<String>(1)?,
                started_at: row.get::<i64>(2)?,
                duration_ms: row.get::<i64>(3)?,
                result: row.get::<Option<String>>(4)?,
                error: row.get::<Option<String>>(5)?,
                status: row.get::<String>(6)?,
            });
        }
        Ok(out)
    }

    /// Fetch recent runs that actually produced a result, newest first.
    ///
    /// Unlike [`Self::task_run_history`], rows without a non-empty `result`
    /// (the currently-running row, failed runs, missed-run audit rows) do not
    /// consume `limit` slots — continuity always sees up to `limit` real
    /// prior outputs, not whatever happens to survive a post-hoc filter.
    pub async fn task_result_history(
        &self,
        task_id: &str,
        limit: usize,
    ) -> Result<Vec<TaskRunRow>> {
        let mut rows = self
            .conn
            .query(
                "SELECT id, task_id, started_at, duration_ms, result, error, status
             FROM task_runs
             WHERE task_id = ?1 AND result IS NOT NULL AND TRIM(result) != ''
             ORDER BY started_at DESC LIMIT ?2",
                params!(task_id, limit as i64),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(TaskRunRow {
                id: row.get::<i64>(0)?,
                task_id: row.get::<String>(1)?,
                started_at: row.get::<i64>(2)?,
                duration_ms: row.get::<i64>(3)?,
                result: row.get::<Option<String>>(4)?,
                error: row.get::<Option<String>>(5)?,
                status: row.get::<String>(6)?,
            });
        }
        Ok(out)
    }

    /// Look up a single task by its ID.
    pub async fn get_task_by_id(&self, id: &str) -> Result<Option<ScheduledTaskRow>> {
        let sql = format!("SELECT {TASK_COLUMNS} FROM scheduled_tasks WHERE id = ?1");
        let mut rows = self.conn.query(&sql, params!(id)).await?;
        match rows.next().await? {
            Some(row) => Ok(Some(map_task_row(&row)?)),
            None => Ok(None),
        }
    }

    /// Mark a task for retry with backoff timing and error details.
    pub async fn set_task_retry(
        &self,
        task_id: &str,
        retry_count: i32,
        last_error: &str,
        retry_after: i64,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE scheduled_tasks SET retry_count = ?1, last_error = ?2, retry_after = ?3 WHERE id = ?4",
            params!(retry_count, last_error, retry_after, task_id),
        ).await?;
        Ok(())
    }

    /// Reset retry state after a successful run.
    pub async fn clear_task_retry(&self, task_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE scheduled_tasks SET retry_count = 0, retry_after = NULL, last_error = NULL WHERE id = ?1",
            params!(task_id),
        ).await?;
        Ok(())
    }

    /// Record a permanent (non-retryable) failure on the schedule row.
    ///
    /// Resets retry state like [`Self::clear_task_retry`] but preserves the
    /// diagnostic: the final error lands in `last_error` so the failure stays
    /// visible to the `borg tasks` listing and `tasks_with_last_error()`.
    /// Nulling the error here would make a task whose last run failed for
    /// good indistinguishable from a healthy one.
    pub async fn record_task_failure(&self, task_id: &str, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE scheduled_tasks SET retry_count = 0, retry_after = NULL, last_error = ?2 WHERE id = ?1",
            params!(task_id, error),
        ).await?;
        Ok(())
    }

    /// Record that a claimed run was refused before it started, because the
    /// task is misconfigured.
    ///
    /// Deliberately *not* `record_task_failure`: that resets `retry_count` and
    /// `retry_after`. A misconfiguration is orthogonal to a retry already in
    /// flight, and clearing it here would cancel a legitimate retry of the
    /// previous run. Only the diagnostic is written.
    ///
    /// Returns whether the run row was actually marked. `false` means the row
    /// was gone — retention pruned it mid-flight — which matters because that
    /// row *is* the alert-once marker: without it the next tick sees no
    /// `misconfigured` predecessor and alerts again. The caller decides what to
    /// do about that; reporting success here would hide it.
    pub async fn record_task_misconfigured(
        &self,
        task_id: &str,
        run_id: i64,
        reason: &str,
    ) -> Result<bool> {
        let marked = self
            .conn
            .execute(
                "UPDATE task_runs SET status = ?1, duration_ms = 0, error = ?2 WHERE id = ?3",
                params!(crate::tasks::RUN_STATUS_MISCONFIGURED, reason, run_id),
            )
            .await?;
        self.conn
            .execute(
                "UPDATE scheduled_tasks SET last_error = ?2 WHERE id = ?1",
                params!(task_id, reason),
            )
            .await?;
        Ok(marked > 0)
    }

    /// Stamp `scheduled_tasks.last_error` for `task_id` when it is currently
    /// empty, so a failure that happened outside the run body still reaches
    /// `borg tasks` and `tasks_with_last_error()`. NULL-guarded like
    /// `recover_stale_runs`: a more specific diagnosis already on the row
    /// wins over this generic one.
    pub async fn note_task_error_if_empty(&self, task_id: &str, error: &str) -> Result<()> {
        self.conn
            .execute(
                "UPDATE scheduled_tasks SET last_error = ?2 \
                 WHERE id = ?1 AND (last_error IS NULL OR last_error = '')",
                params!(task_id, error),
            )
            .await?;
        Ok(())
    }

    /// The status of the newest finished run before `before_run_id`, ignoring
    /// runs still in flight.
    ///
    /// This is what makes "alert once" work without a schema change: the
    /// previous terminal status *is* the marker. It self-clears, because the
    /// next healthy run writes `success`.
    ///
    /// One honest limitation: retention pruning can drop the history that
    /// carried the marker, which lets a single alert repeat. That is bounded
    /// and preferable to a column that three separate success paths would each
    /// have to remember to clear.
    pub async fn previous_terminal_run_status(
        &self,
        task_id: &str,
        before_run_id: i64,
    ) -> Result<Option<String>> {
        let mut rows = self
            .conn
            .query(
                // Ordered by `id`, matching the `id < ?2` cursor. `started_at`
                // would read the index in its own order and save a sort, but a
                // retry's `started_at` is computed at the top of the tick, so a
                // lower-id row can carry a later timestamp and outrank the true
                // predecessor. The alert-once marker hangs off this one row, so
                // the cursor and the order have to agree.
                "SELECT status FROM task_runs \
                 WHERE task_id = ?1 AND id < ?2 AND status != ?3 \
                 ORDER BY id DESC LIMIT 1",
                params!(task_id, before_run_id, crate::tasks::RUN_STATUS_RUNNING),
            )
            .await?;
        match rows.next().await? {
            Some(row) => Ok(Some(row.get::<String>(0)?)),
            None => Ok(None),
        }
    }

    /// How many runs have failed in a row, counting back from the newest
    /// finished run. Stops at the first non-failure.
    ///
    /// Used to escalate a task that fails every single tick, which no retry
    /// budget catches: `record_task_failure` resets `retry_count`, so a
    /// permanently broken recurring task keeps failing at full cadence.
    ///
    /// The scan is capped: callers only compare against a small threshold, and
    /// an unbounded `ORDER BY id DESC` would sort the entire run history of a
    /// long-lived task on every failure. A streak longer than the window
    /// saturates at [`CONSECUTIVE_FAILURE_WINDOW`], which is still far past any
    /// threshold worth alerting on.
    pub async fn consecutive_failed_runs(&self, task_id: &str) -> Result<i64> {
        let mut rows = self
            .conn
            .query(
                // `id`, not `started_at`, for the same reason as
                // `previous_terminal_run_status`: a retry's timestamp is taken
                // at the top of the tick, so time order and insertion order can
                // disagree and a streak walked by time would stop early.
                "SELECT status FROM task_runs \
                 WHERE task_id = ?1 AND status != ?2 \
                 ORDER BY id DESC LIMIT ?3",
                params!(
                    task_id,
                    crate::tasks::RUN_STATUS_RUNNING,
                    CONSECUTIVE_FAILURE_WINDOW
                ),
            )
            .await?;
        let mut streak = 0;
        while let Some(row) = rows.next().await? {
            if row.get::<String>(0)? != crate::tasks::RUN_STATUS_FAILED {
                break;
            }
            streak += 1;
        }
        Ok(streak)
    }

    /// Record that a run's body succeeded but its result never reached the
    /// user (channel send failed, or an `origin` target stayed unresolved).
    ///
    /// Deliberately *not* `record_task_failure`: that resets `retry_count` and
    /// `retry_after`, which would cancel a scheduled retry when the delivery
    /// of a `[FAILED]` notice is what failed. This only annotates.
    ///
    /// The `CASE` on status is load-bearing. On the failure-delivery paths the
    /// run already carries a real diagnostic; a delivery problem must be
    /// appended to it, never mask it.
    pub async fn record_delivery_failure(
        &self,
        task_id: &str,
        run_id: i64,
        note: &str,
    ) -> Result<()> {
        self.conn
            .execute(
                "UPDATE task_runs \
                 SET status = CASE WHEN status = 'success' THEN 'delivery_failed' ELSE status END, \
                     error = CASE WHEN error IS NULL OR error = '' THEN ?2 ELSE error || ' | ' || ?2 END \
                 WHERE id = ?1",
                params!(run_id, note),
            )
            .await?;
        // Same append-never-mask rule as the run row above, and for the same
        // reason: on the `[FAILED]`-notice delivery path `record_task_failure`
        // has already written the real diagnosis here ("refused by execution
        // policy"), and this is the field `format_task` and `borg tasks
        // status` surface. Overwriting it would replace the cause with the
        // symptom.
        self.conn
            .execute(
                "UPDATE scheduled_tasks \
                 SET last_error = CASE \
                     WHEN last_error IS NULL OR last_error = '' THEN ?2 \
                     ELSE last_error || ' | ' || ?2 END \
                 WHERE id = ?1",
                params!(task_id, note),
            )
            .await?;
        Ok(())
    }

    /// Every active task with the time it is set to fire next, as the
    /// dispatcher reads its row: a pending retry instead of the next run
    /// while one is set, and `now` for an armed run-now. A task with neither
    /// is left out. The heartbeat is a task row too, so it is here while it
    /// is on and gone while it is paused.
    pub async fn active_task_fire_times(&self, now: i64) -> Result<Vec<(String, i64)>> {
        let mut rows = self
            .conn
            .query(
                "SELECT id, fires FROM (SELECT id, CASE WHEN run_now_requested = 1 THEN ?1 \
                 ELSE COALESCE(retry_after, next_run) END AS fires \
                 FROM scheduled_tasks WHERE status = 'active') WHERE fires IS NOT NULL",
                params!(now),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push((row.get::<String>(0)?, row.get::<i64>(1)?));
        }
        Ok(out)
    }

    /// Atomically claim every task whose retry is due: inserts a 'running'
    /// task_run row in a single IMMEDIATE transaction and returns the claimed
    /// tasks with their run IDs.
    ///
    /// A task whose previous run is still live is not claimed. The claim also
    /// moves `retry_after` to the moment the new run stops counting as live
    /// (see [`Self::live_run_floor`]). The runner settles the run row and the
    /// task row in two writes; with the old time left in place, a tick
    /// between those writes saw a settled run and a due retry, and started
    /// the retry a second time. The retry stays armed across a daemon crash:
    /// the run it left behind stops counting as live at that same moment, and
    /// the retry fires again. A run that settles first clears or moves the
    /// time itself.
    ///
    /// A one-shot is `completed` from the moment its scheduled fire is
    /// claimed, so its retry is taken in that status too. Any other status
    /// (`paused`, or a recurring task the user completed) gets no retry.
    pub async fn claim_due_retries(&self, now: i64) -> Result<Vec<ClaimedTask>> {
        self.conn.execute_batch("BEGIN IMMEDIATE").await?;
        let result = self.claim_due_retries_inner(now).await;
        if result.is_err() {
            if let Err(re) = self.conn.execute_batch("ROLLBACK").await {
                tracing::warn!("tasks: rollback after claim_due_retries failure failed: {re}");
            }
        }
        result
    }

    async fn claim_due_retries_inner(&self, now: i64) -> Result<Vec<ClaimedTask>> {
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM scheduled_tasks \
             WHERE retry_after IS NOT NULL AND retry_after <= ?1 \
             AND (status = ?2 OR (status = ?3 AND schedule_type = ?4)) \
             ORDER BY retry_after ASC"
        );
        let mut rows = self
            .conn
            .query(
                &sql,
                params!(
                    now,
                    crate::tasks::TASK_STATUS_ACTIVE,
                    crate::tasks::TASK_STATUS_COMPLETED,
                    crate::tasks::SCHEDULE_TYPE_ONCE
                ),
            )
            .await?;
        let mut tasks = Vec::new();
        while let Some(row) = rows.next().await? {
            tasks.push(map_task_row(&row)?);
        }
        drop(rows);

        let mut claimed = Vec::with_capacity(tasks.len());
        for task in tasks {
            if self.has_live_run_in_tx(&task, now).await? {
                tracing::debug!(
                    task = %task.id,
                    "retry is due but a run of the task is still live; it fires once that run settles"
                );
                continue;
            }
            self.conn
                .execute(
                    "INSERT INTO task_runs (task_id, started_at, duration_ms, status)
                 VALUES (?1, ?2, 0, ?3)",
                    params!(task.id.clone(), now, crate::tasks::RUN_STATUS_RUNNING),
                )
                .await?;
            let run_id = self.conn.last_insert_rowid();
            self.conn
                .execute(
                    "UPDATE scheduled_tasks SET retry_after = ?1 WHERE id = ?2",
                    params!(Self::live_run_end(&task, now), task.id.clone()),
                )
                .await?;
            claimed.push(ClaimedTask { task, run_id });
        }

        self.conn.execute_batch("COMMIT").await?;
        Ok(claimed)
    }

    /// Atomically claim all due tasks: advances next_run and inserts a 'running' task_run
    /// row in a single IMMEDIATE transaction. Returns claimed tasks with their run IDs.
    ///
    /// A task with `run_now_requested` set is claimed too. When it is not
    /// otherwise due, its `next_run` is left alone — the manual run is extra,
    /// not a reschedule — and the flag is cleared so it fires exactly once.
    /// That holds for a one-shot as well: running a reminder by hand to test
    /// it keeps the real fire.
    ///
    /// A task whose previous run is still live is not claimed: nothing is
    /// advanced and a pending run-now stays armed, so the fire happens once
    /// that run settles instead of colliding with it (a prompt task's second
    /// turn on the same conversation would only come back cancelled and be
    /// recorded as a failure). See [`Self::live_run_floor`] for what counts
    /// as live.
    pub async fn claim_due_tasks(&self, now: i64) -> Result<Vec<ClaimedTask>> {
        self.conn.execute_batch("BEGIN IMMEDIATE").await?;
        let result = self.claim_due_tasks_inner(now).await;
        if result.is_err() {
            if let Err(re) = self.conn.execute_batch("ROLLBACK").await {
                tracing::warn!("tasks: rollback after claim_due_tasks failure failed: {re}");
            }
        }
        result
    }

    async fn claim_due_tasks_inner(&self, now: i64) -> Result<Vec<ClaimedTask>> {
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM scheduled_tasks \
             WHERE status = 'active' AND retry_after IS NULL \
             AND ((next_run IS NOT NULL AND next_run <= ?1) OR run_now_requested = 1) \
             ORDER BY next_run ASC"
        );
        let mut rows = self.conn.query(&sql, params!(now)).await?;
        let mut tasks = Vec::new();
        while let Some(row) = rows.next().await? {
            tasks.push(map_task_row(&row)?);
        }
        drop(rows);

        let mut claimed = Vec::with_capacity(tasks.len());
        for task in tasks {
            if self.has_live_run_in_tx(&task, now).await? {
                // `debug`: this repeats on every scheduler tick for as long
                // as the run lasts.
                tracing::debug!(
                    task = %task.id,
                    "task is due but its previous run is still live; it fires once that run settles"
                );
                continue;
            }
            // A manual run is extra, not a reschedule: advancing here is
            // what moved a daily 09:00 task to 14:00 for good, and what made
            // a test run of a reminder cancel the reminder itself.
            let scheduled_fire = task.next_run.is_some_and(|n| n <= now);
            if scheduled_fire {
                self.advance_next_run_in_tx(&task).await?;
            }
            if task.run_now_requested {
                self.conn
                    .execute(
                        "UPDATE scheduled_tasks SET run_now_requested = 0 WHERE id = ?1",
                        params!(task.id.clone()),
                    )
                    .await?;
            }

            // Atomically consume any one-shot bypass flag so a concurrent
            // second poke (or any code reading the row mid-tick) can't lose
            // its override. The flag is already captured on `task`.
            if task.bypass_quiet_hours_once {
                self.conn
                    .execute(
                        "UPDATE scheduled_tasks SET bypass_quiet_hours_once = 0 WHERE id = ?1",
                        params!(task.id.clone()),
                    )
                    .await?;
            }

            self.conn
                .execute(
                    "INSERT INTO task_runs (task_id, started_at, duration_ms, status)
                 VALUES (?1, ?2, 0, ?3)",
                    params!(task.id.clone(), now, crate::tasks::RUN_STATUS_RUNNING),
                )
                .await?;
            let run_id = self.conn.last_insert_rowid();
            claimed.push(ClaimedTask { task, run_id });
        }

        self.conn.execute_batch("COMMIT").await?;
        Ok(claimed)
    }

    /// Earliest `started_at` a `running` row may carry and still count as a
    /// run in flight: the task's own timeout plus a grace period. A daemon
    /// killed mid-run leaves its row behind until the stale-run sweep heals
    /// it; an unbounded check would let that corpse block the task forever.
    fn live_run_floor(task: &ScheduledTaskRow, now: i64) -> i64 {
        let timeout_secs = (task.timeout_ms / 1000).max(0);
        now - timeout_secs - LIVE_RUN_GRACE_SECS
    }

    /// First moment a run of `task` started at `started_at` no longer counts
    /// as live: the other side of [`Self::live_run_floor`].
    fn live_run_end(task: &ScheduledTaskRow, started_at: i64) -> i64 {
        let timeout_secs = (task.timeout_ms / 1000).max(0);
        started_at + timeout_secs + LIVE_RUN_GRACE_SECS + 1
    }

    /// Whether `task` has a run still in flight, per [`Self::live_run_floor`].
    async fn has_live_run_in_tx(&self, task: &ScheduledTaskRow, now: i64) -> Result<bool> {
        let mut rows = self
            .conn
            .query(
                "SELECT 1 FROM task_runs WHERE task_id = ?1 AND status = ?2 AND started_at >= ?3 LIMIT 1",
                params!(
                    task.id.clone(),
                    crate::tasks::RUN_STATUS_RUNNING,
                    Self::live_run_floor(task, now)
                ),
            )
            .await?;
        Ok(rows.next().await?.is_some())
    }

    /// Advance a task's next_run inside an already-open transaction. Inlined
    /// from `crate::tasks::advance_next_run_raw` so the claim path stays
    /// self-contained on the async connection.
    async fn advance_next_run_in_tx(&self, task: &ScheduledTaskRow) -> Result<()> {
        match task.schedule_type.as_str() {
            crate::tasks::SCHEDULE_TYPE_ONCE => {
                self.conn
                    .execute(
                        "UPDATE scheduled_tasks SET status = ?1, next_run = NULL WHERE id = ?2",
                        params!(crate::tasks::TASK_STATUS_COMPLETED, task.id.clone()),
                    )
                    .await?;
            }
            crate::tasks::SCHEDULE_TYPE_CRON | crate::tasks::SCHEDULE_TYPE_INTERVAL => {
                let next = crate::tasks::calculate_next_run(
                    &task.schedule_type,
                    &task.schedule_expr,
                    &task.timezone,
                )
                .unwrap_or(None);
                self.conn
                    .execute(
                        "UPDATE scheduled_tasks SET next_run = ?1 WHERE id = ?2",
                        params!(next, task.id.clone()),
                    )
                    .await?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Insert a 'running' task_run row (used for retry path). Returns the run ID.
    pub async fn start_task_run(&self, task_id: &str, started_at: i64) -> Result<i64> {
        self.conn
            .execute(
                "INSERT INTO task_runs (task_id, started_at, duration_ms, status)
             VALUES (?1, ?2, 0, ?3)",
                params!(task_id, started_at, crate::tasks::RUN_STATUS_RUNNING),
            )
            .await?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Update a task_run row from 'running' to its final status.
    /// Returns Ok(true) if the row was updated, Ok(false) if no matching run was found.
    pub async fn complete_task_run(
        &self,
        run_id: i64,
        duration_ms: i64,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Result<bool> {
        let status = if error.is_some() {
            crate::tasks::RUN_STATUS_FAILED
        } else {
            crate::tasks::RUN_STATUS_SUCCESS
        };
        let updated = self
            .conn
            .execute(
                "UPDATE task_runs SET status = ?1, duration_ms = ?2, result = ?3, error = ?4
             WHERE id = ?5",
                params!(status, duration_ms, result, error, run_id),
            )
            .await?;
        Ok(updated > 0)
    }

    /// Find scheduled tasks whose `next_run` has drifted more than
    /// `grace_secs` into the past without firing — a silent stall.
    ///
    /// Excludes tasks pending retry (those are handled by the retry loop)
    /// and one-shot tasks (they are allowed to sit until run). Returns the
    /// full task row so callers can reschedule using the existing helpers.
    pub async fn find_stalled_tasks(
        &self,
        now: i64,
        grace_secs: i64,
    ) -> Result<Vec<ScheduledTaskRow>> {
        let cutoff = now - grace_secs;
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM scheduled_tasks \
             WHERE status = 'active' \
               AND retry_after IS NULL \
               AND schedule_type != 'once' \
               AND next_run IS NOT NULL \
               AND next_run < ?1 \
             ORDER BY next_run ASC"
        );
        let mut rows = self.conn.query(&sql, params!(cutoff)).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(map_task_row(&row)?);
        }
        Ok(out)
    }

    /// Scheduled tasks that currently carry a non-null `last_error`. These
    /// are the tasks the heartbeat / system-prompt should surface as
    /// "something failed last time it ran" — distinct from `find_stalled_tasks`
    /// which targets schedule drift, not execution failure.
    pub async fn tasks_with_last_error(&self) -> Result<Vec<ScheduledTaskRow>> {
        let sql = format!(
            "SELECT {TASK_COLUMNS} FROM scheduled_tasks \
             WHERE last_error IS NOT NULL AND last_error != '' \
             ORDER BY name ASC"
        );
        let mut rows = self.conn.query(&sql, ()).await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(map_task_row(&row)?);
        }
        Ok(out)
    }

    /// Count `task_runs` rows with `status = 'failed'` newer than `since_ts`.
    /// Used to ground heartbeat / system-prompt claims about recent failures
    /// in real DB state instead of LLM freelancing.
    pub async fn count_failed_runs_since(&self, since_ts: i64) -> Result<i64> {
        let mut rows = self
            .conn
            .query(
                "SELECT COUNT(*) FROM task_runs WHERE status = ?1 AND started_at >= ?2",
                params!(crate::tasks::RUN_STATUS_FAILED, since_ts),
            )
            .await?;
        match rows.next().await? {
            Some(row) => Ok(row.get::<i64>(0)?),
            None => Ok(0),
        }
    }

    /// Failed `task_runs` in `[since_ts, ∞)` grouped by their parent task,
    /// joined with `scheduled_tasks` so callers see human-readable names.
    /// Used by the heartbeat task_health augmenter to ground its claim that
    /// "N runs failed" in the actual task IDs the agent can investigate.
    /// Ordering: most failures first, ties broken by most recent failure.
    pub async fn failed_runs_grouped_since(
        &self,
        since_ts: i64,
        limit: usize,
    ) -> Result<Vec<FailedRunGroup>> {
        let mut rows = self
            .conn
            .query(
                "SELECT s.id, s.name, COUNT(r.id) AS failures, \
                    MAX(r.started_at) AS latest_at, \
                    (SELECT r2.error FROM task_runs r2 \
                     WHERE r2.task_id = s.id \
                       AND r2.status = ?1 \
                       AND r2.started_at >= ?2 \
                     ORDER BY r2.started_at DESC LIMIT 1) AS latest_error \
             FROM task_runs r \
             JOIN scheduled_tasks s ON s.id = r.task_id \
             WHERE r.status = ?1 AND r.started_at >= ?2 \
             GROUP BY s.id, s.name \
             ORDER BY failures DESC, latest_at DESC \
             LIMIT ?3",
                params!(crate::tasks::RUN_STATUS_FAILED, since_ts, limit as i64),
            )
            .await?;
        let mut out = Vec::new();
        while let Some(row) = rows.next().await? {
            out.push(FailedRunGroup {
                task_id: row.get::<String>(0)?,
                task_name: row.get::<String>(1)?,
                failures: row.get::<i64>(2)?,
                latest_at: row.get::<i64>(3)?,
                latest_error: row.get::<Option<String>>(4)?,
            });
        }
        Ok(out)
    }

    /// Count `task_runs` rows with `status = 'completed'` (success) newer than `since_ts`.
    pub async fn count_successful_runs_since(&self, since_ts: i64) -> Result<i64> {
        let mut rows = self
            .conn
            .query(
                "SELECT COUNT(*) FROM task_runs WHERE status = ?1 AND started_at >= ?2",
                params!(crate::tasks::RUN_STATUS_SUCCESS, since_ts),
            )
            .await?;
        match rows.next().await? {
            Some(row) => Ok(row.get::<i64>(0)?),
            None => Ok(0),
        }
    }

    /// Insert a `task_runs` row with `status = 'missed'` so the stall is
    /// visible in run history. `started_at` is the detection time, not the
    /// would-have-fired time (the latter is available on `scheduled_tasks.next_run`
    /// before it gets reset).
    pub async fn record_missed_run(
        &self,
        task_id: &str,
        started_at: i64,
        note: &str,
    ) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO task_runs (task_id, started_at, duration_ms, error, status)
             VALUES (?1, ?2, 0, ?3, ?4)",
                params!(task_id, started_at, note, crate::tasks::RUN_STATUS_MISSED),
            )
            .await?;
        // Also stamp the task row. `task_runs` is history nobody reads unless
        // they ask for it, while `last_error` is the field the system prompt,
        // the heartbeat health nudge, and `borg doctor` all surface — so
        // without this a job that quietly stopped running is invisible until
        // the user notices its effects are missing. Only when `last_error` is
        // currently empty, so a specific failure diagnosis (e.g. a 401 from
        // `record_task_failure`) is not clobbered by the generic missed-run
        // note on every stall-scan pass.
        self.conn
            .execute(
                "UPDATE scheduled_tasks SET last_error = ?1
             WHERE id = ?2 AND (last_error IS NULL OR last_error = '')",
                params!(format!("missed run: {note}"), task_id),
            )
            .await?;
        Ok(())
    }

    /// Count `task_runs` rows with `status = 'missed'` newer than `since_ts`.
    pub async fn count_missed_runs_since(&self, since_ts: i64) -> Result<i64> {
        let mut rows = self
            .conn
            .query(
                "SELECT COUNT(*) FROM task_runs WHERE status = ?1 AND started_at >= ?2",
                params!(crate::tasks::RUN_STATUS_MISSED, since_ts),
            )
            .await?;
        match rows.next().await? {
            Some(row) => Ok(row.get::<i64>(0)?),
            None => Ok(0),
        }
    }

    /// Mark 'running' task_runs as 'failed' when their `started_at` is
    /// older than the task's own `timeout_ms` (or `default_grace_secs`
    /// when the task has no explicit timeout). Used by the daemon loop
    /// to recover wedged executions without waiting for a restart.
    /// Returns the number of rows updated.
    ///
    /// `live_run_ids` is the liveness escape hatch: candidates in that set
    /// are still executing in this process (see
    /// [`crate::tasks::LiveRunGuard`]), so they are deferred with a warning
    /// instead of being falsified into `failed` — a slow LLM call is not a
    /// wedge, and its future will finalize the row itself. Genuinely dead
    /// runs (in the DB, absent from the live set) behave exactly as before.
    pub async fn recover_wedged_runs(
        &self,
        now: i64,
        default_grace_secs: i64,
        live_run_ids: &std::collections::HashSet<i64>,
    ) -> Result<u64> {
        let mut rows = self
            .conn
            .query(
                "SELECT tr.id FROM task_runs tr \
                 LEFT JOIN scheduled_tasks st ON st.id = tr.task_id \
                 WHERE tr.status = ?1 \
                   AND tr.started_at < ?2 - COALESCE(st.timeout_ms / 1000, ?3)",
                params!(crate::tasks::RUN_STATUS_RUNNING, now, default_grace_secs),
            )
            .await?;
        let mut wedged: Vec<i64> = Vec::new();
        while let Some(row) = rows.next().await? {
            wedged.push(row.get::<i64>(0)?);
        }
        if wedged.is_empty() {
            return Ok(0);
        }

        let error_msg = format!(
            "self-healing: task_run wedged in 'running' past timeout (grace {default_grace_secs}s)"
        );
        let mut updated = 0u64;
        for run_id in wedged {
            if live_run_ids.contains(&run_id) {
                tracing::warn!(
                    run_id,
                    "wedged-run sweep: run is past its timeout but still \
                     executing in-process — deferring recovery"
                );
                continue;
            }
            // Re-check status in the UPDATE: the run may have finished
            // between the candidate SELECT and now, and a completed row
            // must not be clobbered back to failed.
            let flipped = self
                .conn
                .execute(
                    "UPDATE task_runs SET status = ?1, error = ?2 \
                     WHERE id = ?3 AND status = ?4",
                    params!(
                        crate::tasks::RUN_STATUS_FAILED,
                        error_msg.as_str(),
                        run_id,
                        crate::tasks::RUN_STATUS_RUNNING,
                    ),
                )
                .await?;
            updated += flipped;
            // Propagate to the parent schedule row (NULL-guarded, matching
            // recover_stale_runs) so the wedge is visible to `borg tasks` and
            // tasks_with_last_error(). This is the only trace a one-shot
            // leaves: claim_due_tasks already flipped it to 'completed', so
            // without last_error a run that died mid-execution reads as a
            // clean success.
            if flipped > 0 {
                self.conn
                    .execute(
                        "UPDATE scheduled_tasks SET last_error = ?1 \
                         WHERE (last_error IS NULL OR last_error = '') \
                           AND id = (SELECT task_id FROM task_runs WHERE id = ?2)",
                        params!(error_msg.as_str(), run_id),
                    )
                    .await?;
            }
        }
        Ok(updated)
    }

    /// Mark 'running' task_runs as 'failed' (from a crashed daemon). Returns count.
    ///
    /// Runs in `live_run_ids` are left untouched: they belong to executions
    /// still polling in *this* process (a supervisor respawn of the dispatcher
    /// does not stop the runs the previous incarnation spawned), and their
    /// own future will write the final status.
    ///
    /// Also propagates `error_msg` to the parent `scheduled_tasks.last_error`
    /// for affected tasks — but only when `last_error` is currently NULL, so
    /// a more specific transient error from `set_task_retry`
    /// (e.g. "openrouter 429") is not clobbered by the generic crash message.
    /// Without this, daemon-crash victims show as failed in `task_runs` but
    /// invisible to anything reading `scheduled_tasks.last_error` (e.g. the
    /// `borg tasks` listing, `tasks_with_last_error()`).
    pub async fn recover_stale_runs(
        &self,
        error_msg: &str,
        live_run_ids: &std::collections::HashSet<i64>,
    ) -> Result<u64> {
        self.conn.execute_batch("BEGIN IMMEDIATE").await?;
        let result: anyhow::Result<u64> = async {
            let mut rows = self
                .conn
                .query(
                    "SELECT id, task_id FROM task_runs WHERE status = ?1",
                    params!(crate::tasks::RUN_STATUS_RUNNING),
                )
                .await?;
            let mut stale: Vec<(i64, String)> = Vec::new();
            while let Some(row) = rows.next().await? {
                let id = row.get::<i64>(0)?;
                if live_run_ids.contains(&id) {
                    tracing::info!(
                        run_id = id,
                        "stale-run recovery: run is still executing in-process — leaving it"
                    );
                    continue;
                }
                stale.push((id, row.get::<String>(1)?));
            }
            let mut updated = 0u64;
            let now = chrono::Utc::now().timestamp();
            for (run_id, task_id) in &stale {
                self.conn
                    .execute(
                        "UPDATE scheduled_tasks SET last_error = ?1
             WHERE last_error IS NULL AND id = ?2",
                        params!(error_msg, task_id.as_str()),
                    )
                    .await?;
                // A retry claim holds `retry_after` in the future for as long
                // as its run can be live (see `claim_due_retries`). This run
                // is known dead, so the retry is due now, not at the end of
                // that hold.
                self.conn
                    .execute(
                        "UPDATE scheduled_tasks SET retry_after = ?1
             WHERE id = ?2 AND retry_after IS NOT NULL AND retry_after > ?1",
                        params!(now, task_id.as_str()),
                    )
                    .await?;
                updated += self
                    .conn
                    .execute(
                        "UPDATE task_runs SET status = ?1, error = ?2
             WHERE id = ?3 AND status = ?4",
                        params!(
                            crate::tasks::RUN_STATUS_FAILED,
                            error_msg,
                            *run_id,
                            crate::tasks::RUN_STATUS_RUNNING
                        ),
                    )
                    .await?;
            }
            Ok(updated)
        }
        .await;
        self.finish_immediate_tx(result, "tasks recover_stale_runs")
            .await
    }

    // ── Daemon Lock ──

    /// Attempt to acquire the daemon lock. Returns Ok(true) if acquired.
    /// A lock is considered stale after 300s without heartbeat refresh.
    /// Uses IMMEDIATE transaction to prevent TOCTOU races.
    ///
    /// Reads the host boot time so a row left by a daemon from before a
    /// reboot is taken over at once even when its PID number is in use
    /// again — see [`Self::acquire_daemon_lock_with_boot`].
    pub async fn acquire_daemon_lock(&self, pid: u32, now: i64) -> Result<bool> {
        self.acquire_daemon_lock_with_boot(pid, now, crate::util::boot_time::system_boot_time())
            .await
    }

    /// [`Self::acquire_daemon_lock`] with the boot instant supplied by the
    /// caller. A row whose heartbeat predates `boot_time` is dead regardless
    /// of PID liveness; `None` keeps the plain PID-liveness rule.
    pub async fn acquire_daemon_lock_with_boot(
        &self,
        pid: u32,
        now: i64,
        boot_time: Option<i64>,
    ) -> Result<bool> {
        self.conn.execute_batch("BEGIN IMMEDIATE").await?;
        let result = self.acquire_daemon_lock_inner(pid, now, boot_time).await;
        match &result {
            Ok(_) => {
                self.conn.execute_batch("COMMIT").await?;
            }
            Err(_) => {
                if let Err(re) = self.conn.execute_batch("ROLLBACK").await {
                    tracing::warn!(
                        "tasks: rollback after acquire_daemon_lock failure failed: {re}"
                    );
                }
            }
        }
        result
    }

    async fn acquire_daemon_lock_inner(
        &self,
        pid: u32,
        now: i64,
        boot_time: Option<i64>,
    ) -> Result<bool> {
        let existing: Option<(i64, i64)> = {
            let mut rows = self
                .conn
                .query("SELECT pid, heartbeat_at FROM daemon_lock WHERE id = 1", ())
                .await?;
            match rows.next().await? {
                Some(row) => Some((row.get::<i64>(0)?, row.get::<i64>(1)?)),
                None => None,
            }
        };

        match existing {
            None => {
                self.conn.execute(
                    "INSERT INTO daemon_lock (id, pid, started_at, heartbeat_at) VALUES (1, ?1, ?2, ?2)",
                    params!(pid as i64, now),
                ).await?;
                Ok(true)
            }
            Some((existing_pid, heartbeat_at)) => {
                if existing_pid == pid as i64 {
                    // Same PID (daemon restart) — take over
                    self.conn
                        .execute(
                            "UPDATE daemon_lock SET started_at = ?1, heartbeat_at = ?1 WHERE id = 1",
                            params!(now),
                        )
                        .await?;
                    Ok(true)
                } else if !lock_owner_alive(existing_pid as u32, heartbeat_at, boot_time) {
                    // Prior daemon died (SIGKILL / crash / reboot) — PID gone
                    // from this host, or the row predates this boot. Couples
                    // the kernel-managed PID flock to the DB lock: a
                    // SIGKILLed borgd would otherwise block restart for up to
                    // 300s waiting on heartbeat staleness, and a reused PID
                    // after a reboot would block it for good.
                    tracing::info!(
                        stale_pid = existing_pid,
                        new_pid = pid,
                        heartbeat_at,
                        boot_time,
                        "daemon_lock: previous borgd is gone, taking over immediately",
                    );
                    self.conn.execute(
                        "UPDATE daemon_lock SET pid = ?1, started_at = ?2, heartbeat_at = ?2 WHERE id = 1",
                        params!(pid as i64, now),
                    ).await?;
                    Ok(true)
                } else if now - heartbeat_at > crate::constants::DAEMON_LOCK_STALE_SECS {
                    // Stale lock fallback (PID recycled to unrelated live
                    // process, or DB shared across hosts) — take over
                    self.conn.execute(
                        "UPDATE daemon_lock SET pid = ?1, started_at = ?2, heartbeat_at = ?2 WHERE id = 1",
                        params!(pid as i64, now),
                    ).await?;
                    Ok(true)
                } else {
                    // Another live daemon holds the lock
                    Ok(false)
                }
            }
        }
    }

    /// Refresh the daemon lock heartbeat timestamp.
    ///
    /// The two failure modes are deliberately distinct: `Ok(false)` means the
    /// lock is no longer ours (stolen or released — another daemon may be
    /// dispatching, so the caller must stop at once), while `Err` is a
    /// transient store failure (busy timeout, I/O) that says nothing about
    /// who holds the lock and can be retried until the row would go stale.
    pub async fn refresh_daemon_lock(&self, pid: u32, now: i64) -> Result<bool> {
        let rows = self
            .conn
            .execute(
                "UPDATE daemon_lock SET heartbeat_at = ?1 WHERE id = 1 AND pid = ?2",
                params!(now, pid as i64),
            )
            .await?;
        Ok(rows > 0)
    }

    /// Returns true if a daemon holds a non-stale lock (heartbeat within 300s).
    pub async fn is_daemon_lock_held(&self) -> bool {
        let now = chrono::Utc::now().timestamp();
        let mut rows = match self
            .conn
            .query("SELECT heartbeat_at FROM daemon_lock WHERE id = 1", ())
            .await
        {
            Ok(r) => r,
            Err(_) => return false,
        };
        match rows.next().await {
            Ok(Some(row)) => row
                .get::<i64>(0)
                .map(|heartbeat_at| now - heartbeat_at <= crate::constants::DAEMON_LOCK_STALE_SECS)
                .unwrap_or(false),
            _ => false,
        }
    }

    /// Release the daemon lock on shutdown.
    pub async fn release_daemon_lock(&self, pid: u32) -> Result<()> {
        self.conn
            .execute(
                "DELETE FROM daemon_lock WHERE id = 1 AND pid = ?1",
                params!(pid as i64),
            )
            .await?;
        Ok(())
    }

    /// Read-only snapshot of the singleton daemon-lock row as `(pid,
    /// heartbeat_at)`, or `None` when no daemon has ever taken the lock.
    /// Used by `borg doctor` to detect an orphaned lock without taking it.
    pub async fn daemon_lock_snapshot(&self) -> Result<Option<(u32, i64)>> {
        let mut rows = self
            .conn
            .query("SELECT pid, heartbeat_at FROM daemon_lock WHERE id = 1", ())
            .await?;
        match rows.next().await? {
            Some(row) => Ok(Some((row.get::<i64>(0)? as u32, row.get::<i64>(1)?))),
            None => Ok(None),
        }
    }

    /// Orphan age of the daemon lock: `Some(heartbeat_age_secs)` when the
    /// lock is held by a PID that is **not alive on this host** AND its
    /// heartbeat is older than `grace_secs`; `None` when the lock is healthy
    /// (live PID, fresh heartbeat) or absent. This is the read-only detection
    /// half of the orphan-lock repair — a running daemon is never reported.
    pub async fn daemon_lock_orphan_age(&self, now: i64, grace_secs: i64) -> Result<Option<i64>> {
        self.daemon_lock_orphan_age_with_boot(
            now,
            grace_secs,
            crate::util::boot_time::system_boot_time(),
        )
        .await
    }

    /// [`Self::daemon_lock_orphan_age`] with the boot instant supplied by the
    /// caller: a row whose heartbeat predates `boot_time` counts as dead even
    /// when its PID number is alive again.
    pub async fn daemon_lock_orphan_age_with_boot(
        &self,
        now: i64,
        grace_secs: i64,
        boot_time: Option<i64>,
    ) -> Result<Option<i64>> {
        let Some((pid, heartbeat_at)) = self.daemon_lock_snapshot().await? else {
            return Ok(None);
        };
        let age = now - heartbeat_at;
        if lock_owner_alive(pid, heartbeat_at, boot_time) || age <= grace_secs {
            return Ok(None);
        }
        Ok(Some(age))
    }

    /// Clear an orphaned daemon-lock row — but **only** when it is genuinely
    /// orphaned by the same rule as [`daemon_lock_orphan_age`] (dead PID +
    /// stale heartbeat). Returns `true` when a row was removed. A live daemon
    /// (running PID or fresh heartbeat) is never cleared, so this is safe to
    /// run while a daemon is up. Backs the `locks.clear_orphan` remediation.
    pub async fn clear_stale_daemon_lock(&self, now: i64, grace_secs: i64) -> Result<bool> {
        self.clear_stale_daemon_lock_with_boot(
            now,
            grace_secs,
            crate::util::boot_time::system_boot_time(),
        )
        .await
    }

    /// [`Self::clear_stale_daemon_lock`] with the boot instant supplied by
    /// the caller — same dead-row rule as
    /// [`Self::daemon_lock_orphan_age_with_boot`].
    pub async fn clear_stale_daemon_lock_with_boot(
        &self,
        now: i64,
        grace_secs: i64,
        boot_time: Option<i64>,
    ) -> Result<bool> {
        let Some((pid, heartbeat_at)) = self.daemon_lock_snapshot().await? else {
            return Ok(false);
        };
        if lock_owner_alive(pid, heartbeat_at, boot_time) || now - heartbeat_at <= grace_secs {
            return Ok(false);
        }
        let removed = self
            .conn
            .execute(
                "DELETE FROM daemon_lock WHERE id = 1 AND pid = ?1",
                params!(pid as i64),
            )
            .await?;
        Ok(removed > 0)
    }

    /// Delete a task and all its run history. Returns true if found.
    pub async fn delete_task(&self, id: &str) -> Result<bool> {
        self.conn
            .execute("DELETE FROM task_runs WHERE task_id = ?1", params!(id))
            .await?;
        self.delete_meta(&crate::tasks::outage_reported_key(id))
            .await?;
        let deleted = self
            .conn
            .execute("DELETE FROM scheduled_tasks WHERE id = ?1", params!(id))
            .await?;
        Ok(deleted > 0)
    }

    /// Update a task's name, prompt, schedule, or timezone. Returns true if found.
    pub async fn update_task(&self, id: &str, update: &UpdateTask<'_>) -> Result<bool> {
        let existing = match self.get_task_by_id(id).await? {
            Some(row) => row,
            None => return Ok(false),
        };

        let name = update.name.unwrap_or(&existing.name);
        let prompt = update.prompt.unwrap_or(&existing.prompt);
        let schedule_type = update.schedule_type.unwrap_or(&existing.schedule_type);
        let schedule_expr = update.schedule_expr.unwrap_or(&existing.schedule_expr);
        let timezone = update.timezone.unwrap_or(&existing.timezone);

        // Only a schedule that actually changed moves the next fire. A
        // client that re-sends the stored values with a new name must not
        // push a due run a whole interval out. A timezone-only change does
        // move it: without the recompute the task fires once more at the old
        // zone's hour.
        let schedule_changed = schedule_type != existing.schedule_type
            || schedule_expr != existing.schedule_expr
            || timezone != existing.timezone;
        let next_run = if schedule_changed {
            crate::tasks::calculate_next_run(schedule_type, schedule_expr, timezone)?
        } else {
            existing.next_run
        };

        self.conn.execute(
            "UPDATE scheduled_tasks SET name = ?1, prompt = ?2, schedule_type = ?3, schedule_expr = ?4, timezone = ?5, next_run = ?6 WHERE id = ?7",
            params!(name, prompt, schedule_type, schedule_expr, timezone, next_run, id),
        ).await?;
        Ok(true)
    }

    /// Set (or clear, with `None`) a task's model pin. Returns false when no
    /// such task exists.
    ///
    /// Deliberately its own setter rather than a field on [`UpdateTask`]: the
    /// pin is user-owned and is never written from the agent-facing `schedule`
    /// tool path, which is what `update_task` serves.
    pub async fn set_task_model_pin(
        &self,
        id: &str,
        model: Option<&str>,
        provider: Option<&str>,
    ) -> Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE scheduled_tasks SET model = ?1, model_provider = ?2 WHERE id = ?3",
                params!(model, provider, id),
            )
            .await?;
        Ok(changed > 0)
    }

    /// Get the most recent run for a task, if any.
    pub async fn last_task_run(&self, task_id: &str) -> Result<Option<TaskRunRow>> {
        let runs = self.task_run_history(task_id, 1).await?;
        Ok(runs.into_iter().next())
    }

    /// Set the one-shot `bypass_quiet_hours_once` flag on a task. Used by
    /// `Admin.Poke` / `TriggerHeartbeat(bypass=true)` to make the heartbeat
    /// row's next dispatch ignore quiet hours and the per-task min-interval
    /// floor. The flag is cleared atomically inside `claim_due_tasks` so a
    /// concurrent second poke cannot silently lose its override.
    pub async fn set_task_bypass_quiet_hours_once(&self, id: &str, bypass: bool) -> Result<()> {
        self.conn
            .execute(
                "UPDATE scheduled_tasks SET bypass_quiet_hours_once = ?1 WHERE id = ?2",
                params!(bypass as i64, id),
            )
            .await?;
        Ok(())
    }

    /// Set a task's monitor-mode flag. Returns false when no such task
    /// exists. Kept off [`UpdateTask`] so the flag round-trips as a bool
    /// (not a stringly field) and the create path can set it without
    /// widening `NewTask` for every caller.
    pub async fn set_task_monitor_mode(&self, id: &str, monitor_mode: bool) -> Result<bool> {
        let changed = self
            .conn
            .execute(
                "UPDATE scheduled_tasks SET monitor_mode = ?1 WHERE id = ?2",
                params!(monitor_mode as i64, id),
            )
            .await?;
        Ok(changed > 0)
    }

    /// Persist the baseline hash of the last successful `pre_run_command`
    /// output that reached the LLM for a monitor-mode task. Pass `None` to
    /// clear the baseline (forcing the next run to execute and re-baseline).
    pub async fn update_task_pre_run_hash(&self, id: &str, hash: Option<&str>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE scheduled_tasks SET last_pre_run_hash = ?1 WHERE id = ?2",
                params!(hash, id),
            )
            .await?;
        Ok(())
    }

    /// Persist the hash of the most recently delivered response for a task.
    /// Used by the heartbeat dispatch path as belt-and-suspenders dedup
    /// behind the primary `[SILENT]` suppression. Pass `None` to clear.
    pub async fn update_task_response_hash(&self, id: &str, hash: Option<&str>) -> Result<()> {
        self.conn
            .execute(
                "UPDATE scheduled_tasks SET last_response_hash = ?1 WHERE id = ?2",
                params!(hash, id),
            )
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn test_db() -> Database {
        Database::test_db().await
    }

    /// Spawn a child, wait for it to exit, and return its PID. The kernel
    /// reaps on `wait()`, so the returned PID is reliably dead at the moment
    /// of return. Used to exercise the dead-PID takeover path without flaky
    /// "guess a free PID" heuristics.
    ///
    /// Theoretical PID-recycle race: on a saturated CI host the kernel could
    /// hand this PID to a brand-new process between `wait()` and the probe.
    /// Window is microseconds and we've not observed it; if it ever flakes,
    /// switch to a sentinel value or a held-but-unreaped child.
    fn reaped_child_pid() -> u32 {
        let mut child = std::process::Command::new("true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let pid = child.id();
        let _ = child.wait().expect("wait on /usr/bin/true");
        pid
    }

    fn cron_task<'a>(id: &'a str, timezone: &'a str, next_run: Option<i64>) -> NewTask<'a> {
        NewTask {
            id,
            name: "daily",
            prompt: "do the thing",
            schedule_type: "cron",
            schedule_expr: "0 0 9 * * * *",
            timezone,
            next_run,
            max_retries: None,
            timeout_ms: None,
            delivery_channel: None,
            delivery_target: None,
            allowed_tools: None,
            task_type: "prompt",
            pre_run_command: None,
            pre_run_cwd: None,
            pre_run_timeout_ms: None,
            min_interval_secs: None,
            continuity: false,
        }
    }

    /// 09:00 in Tokyo is not 09:00 UTC. A timezone-only update must move
    /// `next_run`, or the next fire still uses the old zone.
    #[tokio::test]
    async fn timezone_only_update_recomputes_next_run() {
        let db = test_db().await;
        let utc_next = crate::tasks::calculate_next_run("cron", "0 0 9 * * * *", "UTC")
            .unwrap()
            .expect("cron has a next run");
        db.create_task(&cron_task("tz-task", "UTC", Some(utc_next)))
            .await
            .expect("create task");

        let update = UpdateTask {
            name: None,
            prompt: None,
            schedule_type: None,
            schedule_expr: None,
            timezone: Some("Asia/Tokyo"),
        };
        assert!(db.update_task("tz-task", &update).await.unwrap());

        let tokyo_next = crate::tasks::calculate_next_run("cron", "0 0 9 * * * *", "Asia/Tokyo")
            .unwrap()
            .expect("cron has a next run");
        let row = db.get_task_by_id("tz-task").await.unwrap().unwrap();
        assert_eq!(row.timezone, "Asia/Tokyo");
        assert_eq!(row.next_run, Some(tokyo_next));
        assert_ne!(
            row.next_run,
            Some(utc_next),
            "09:00 Tokyo and 09:00 UTC are different instants"
        );
    }

    /// An update that does not change the schedule or the zone keeps the
    /// stored `next_run` (for example a `run_now` reservation).
    #[tokio::test]
    async fn update_without_a_timezone_change_keeps_next_run() {
        let db = test_db().await;
        db.create_task(&cron_task("same-tz", "Asia/Tokyo", Some(1234)))
            .await
            .expect("create task");

        let update = UpdateTask {
            name: Some("renamed"),
            prompt: None,
            schedule_type: None,
            schedule_expr: None,
            timezone: Some("Asia/Tokyo"),
        };
        assert!(db.update_task("same-tz", &update).await.unwrap());

        let row = db.get_task_by_id("same-tz").await.unwrap().unwrap();
        assert_eq!(row.name, "renamed");
        assert_eq!(row.next_run, Some(1234));
    }

    /// A client that re-sends the stored schedule with a new name (the web
    /// edit form) must not push a due run a whole interval out.
    #[tokio::test]
    async fn resending_the_stored_schedule_keeps_next_run() {
        let db = test_db().await;
        db.create_task(&cron_task("resend", "Asia/Tokyo", Some(1234)))
            .await
            .expect("create task");
        let stored = db.get_task_by_id("resend").await.unwrap().unwrap();

        let update = UpdateTask {
            name: Some("renamed"),
            prompt: None,
            schedule_type: Some(&stored.schedule_type),
            schedule_expr: Some(&stored.schedule_expr),
            timezone: None,
        };
        assert!(db.update_task("resend", &update).await.unwrap());

        let row = db.get_task_by_id("resend").await.unwrap().unwrap();
        assert_eq!(row.name, "renamed");
        assert_eq!(row.next_run, Some(1234));
    }

    /// The pin has to survive a write/read round trip through the schema —
    /// a column added to `SCHEMA_SQL` but missed in `TASK_COLUMNS` or
    /// `map_task_row` reads back as `None` on every run, silently sending the
    /// whole fleet back to the global model.
    #[tokio::test]
    async fn model_pin_round_trips_and_clears() {
        let db = test_db().await;
        db.create_task(&NewTask {
            id: "pin-task",
            name: "nightly",
            prompt: "do the thing",
            schedule_type: "cron",
            schedule_expr: "0 3 * * *",
            timezone: "local",
            next_run: None,
            max_retries: None,
            timeout_ms: None,
            delivery_channel: None,
            delivery_target: None,
            allowed_tools: None,
            task_type: "prompt",
            pre_run_command: None,
            pre_run_cwd: None,
            pre_run_timeout_ms: None,
            min_interval_secs: None,
            continuity: false,
        })
        .await
        .expect("create task");

        // A fresh task carries no pin, so it follows the fleet/global model.
        let fresh = db.get_task_by_id("pin-task").await.unwrap().unwrap();
        assert_eq!(fresh.model, None);
        assert_eq!(fresh.model_provider, None);

        assert!(db
            .set_task_model_pin("pin-task", Some("z-ai/glm-4.7"), Some("openrouter"))
            .await
            .unwrap());
        let pinned = db.get_task_by_id("pin-task").await.unwrap().unwrap();
        assert_eq!(pinned.model.as_deref(), Some("z-ai/glm-4.7"));
        assert_eq!(pinned.model_provider.as_deref(), Some("openrouter"));

        // Clearing must null both halves — a stranded provider with no model
        // would point the fleet default at the wrong endpoint.
        assert!(db.set_task_model_pin("pin-task", None, None).await.unwrap());
        let cleared = db.get_task_by_id("pin-task").await.unwrap().unwrap();
        assert_eq!(cleared.model, None);
        assert_eq!(cleared.model_provider, None);

        assert!(
            !db.set_task_model_pin("no-such-task", Some("x"), None)
                .await
                .unwrap(),
            "pinning a nonexistent task must report that it did nothing"
        );
    }

    /// Monitor mode has to survive a write/read round trip through the
    /// schema — a `monitor_mode`/`last_pre_run_hash` column missed in
    /// `TASK_COLUMNS` or `map_task_row` reads back as off/None every run,
    /// silently turning every monitor job into a normal (always-firing) one.
    #[tokio::test]
    async fn monitor_mode_and_pre_run_hash_round_trip() {
        let db = test_db().await;
        db.create_task(&NewTask {
            id: "monitor-task",
            name: "watch",
            prompt: "report the change",
            schedule_type: "interval",
            schedule_expr: "5m",
            timezone: "local",
            next_run: None,
            max_retries: None,
            timeout_ms: None,
            delivery_channel: None,
            delivery_target: None,
            allowed_tools: None,
            task_type: "prompt",
            pre_run_command: Some("curl -s https://example.com/status"),
            pre_run_cwd: None,
            pre_run_timeout_ms: None,
            min_interval_secs: None,
            continuity: false,
        })
        .await
        .expect("create task");

        // Fresh task: monitoring off, no baseline.
        let fresh = db.get_task_by_id("monitor-task").await.unwrap().unwrap();
        assert!(!fresh.monitor_mode);
        assert_eq!(fresh.last_pre_run_hash, None);

        assert!(db
            .set_task_monitor_mode("monitor-task", true)
            .await
            .unwrap());
        db.update_task_pre_run_hash("monitor-task", Some("abc123"))
            .await
            .unwrap();
        let armed = db.get_task_by_id("monitor-task").await.unwrap().unwrap();
        assert!(armed.monitor_mode);
        assert_eq!(armed.last_pre_run_hash.as_deref(), Some("abc123"));

        // Clearing the baseline forces the next run to re-baseline.
        db.update_task_pre_run_hash("monitor-task", None)
            .await
            .unwrap();
        let cleared = db.get_task_by_id("monitor-task").await.unwrap().unwrap();
        assert!(
            cleared.monitor_mode,
            "clearing the baseline must not disarm"
        );
        assert_eq!(cleared.last_pre_run_hash, None);

        assert!(
            !db.set_task_monitor_mode("no-such-task", true)
                .await
                .unwrap(),
            "arming a nonexistent task must report that it did nothing"
        );
    }

    #[test]
    fn pid_alive_true_for_self() {
        // Real failure mode: a broken probe that returns false for live PIDs
        // would let any new daemon steal the lock from a running one.
        assert!(pid_alive(std::process::id()));
    }

    #[test]
    fn pid_alive_false_for_reaped_child() {
        // Real failure mode: a probe that can't detect death keeps SIGKILL
        // recovery stuck on the 300s heartbeat fallback (the bug this fix
        // exists for).
        assert!(!pid_alive(reaped_child_pid()));
    }

    #[test]
    fn pid_alive_false_for_zero() {
        // PID 0 isn't a process — must never be treated as alive (would
        // otherwise let a zero-PID stale row block restart forever).
        assert!(!pid_alive(0));
    }

    #[tokio::test]
    async fn dead_pid_takeover_skips_heartbeat_wait() {
        // Couples the PID flock and DB daemon_lock: when the prior borgd is
        // SIGKILLed, its PID is gone and the new borgd must take over
        // immediately rather than waiting up to 300s for heartbeat staleness.
        let db = test_db().await;
        let dead_pid = reaped_child_pid();
        let now = 1_000;

        assert!(
            db.acquire_daemon_lock(dead_pid, now).await.unwrap(),
            "initial acquire as the soon-to-be-dead PID must succeed",
        );

        // Only 10s later — well inside the 300s heartbeat staleness window
        // — but the recorded PID is already dead. Liveness probe must
        // short-circuit the heartbeat fallback.
        let new_pid = std::process::id();
        assert_ne!(new_pid, dead_pid);
        assert!(
            db.acquire_daemon_lock(new_pid, now + 10).await.unwrap(),
            "new daemon must take over immediately when prior PID is dead, \
             not wait the 300s heartbeat window",
        );
    }

    #[tokio::test]
    async fn live_foreign_pid_within_heartbeat_blocks_acquire() {
        // Symmetric guard: a *live* foreign PID inside the heartbeat window
        // must still block. Without this, the liveness branch could be
        // mistakenly applied to live processes and starve the real daemon.
        // Wall-clock `now`: a 1970 heartbeat predates this boot and is dead
        // by the reboot rule, which is not what this test is about.
        let db = test_db().await;
        let live_pid = std::process::id();
        let now = chrono::Utc::now().timestamp();

        assert!(db.acquire_daemon_lock(live_pid, now).await.unwrap());

        // A different PID that we know is alive (this test process itself,
        // re-used as the "incumbent"): the new caller pretends to be a
        // sibling pid that the kernel will also report as alive. We pick
        // PID 1 (init/launchd) which is guaranteed-alive on any Unix host.
        let incumbent = 1u32;
        // Overwrite the row to record an alive foreign PID.
        db.conn
            .execute(
                "UPDATE daemon_lock SET pid = ?1 WHERE id = 1",
                params!(incumbent as i64),
            )
            .await
            .unwrap();

        // 10s later, still fresh heartbeat, incumbent is alive → must reject.
        assert!(
            !db.acquire_daemon_lock(live_pid + 1, now + 10)
                .await
                .unwrap(),
            "live incumbent PID inside heartbeat window must block takeover",
        );
    }

    #[tokio::test]
    async fn heartbeat_stale_takeover_still_works() {
        // Defense-in-depth fallback: even if the PID number happens to be
        // recycled to a live unrelated process, the 300s heartbeat staleness
        // path must still allow takeover.
        let db = test_db().await;
        let incumbent = 1u32; // launchd / init — reliably alive.
        let now = 1_000;

        assert!(db.acquire_daemon_lock(incumbent, now).await.unwrap());

        // 400s later: heartbeat is stale even though PID 1 is alive.
        assert!(
            db.acquire_daemon_lock(std::process::id(), now + 400)
                .await
                .unwrap(),
            "stale heartbeat must permit takeover even when recorded PID is alive",
        );
    }

    #[tokio::test]
    async fn orphan_age_and_clear_remove_dead_stale_lock() {
        // The crash-recovery case `borg doctor --repair` exists for: a daemon
        // SIGKILLed mid-session leaves a lock row whose PID is dead. Both the
        // detection (`daemon_lock_orphan_age`) and the repair
        // (`clear_stale_daemon_lock`) must fire once the heartbeat is stale.
        let db = test_db().await;
        let dead_pid = reaped_child_pid();
        let lock_time = 1_000;
        assert!(db.acquire_daemon_lock(dead_pid, lock_time).await.unwrap());

        // 400s later: dead PID + heartbeat past the 300s grace → orphaned.
        let now = lock_time + 400;
        let grace = 300;
        assert_eq!(
            db.daemon_lock_orphan_age(now, grace).await.unwrap(),
            Some(400),
            "dead PID past grace must report its idle age",
        );
        assert!(
            db.clear_stale_daemon_lock(now, grace).await.unwrap(),
            "stale orphan lock must be removed",
        );
        assert_eq!(
            db.daemon_lock_snapshot().await.unwrap(),
            None,
            "row must be gone after clear",
        );
        assert!(
            !db.clear_stale_daemon_lock(now, grace).await.unwrap(),
            "second clear is a no-op (nothing to remove)",
        );
    }

    #[tokio::test]
    async fn orphan_age_spares_dead_pid_within_grace() {
        // A daemon that died seconds ago is still inside the heartbeat grace
        // window — clearing it would race a restart that's about to take over.
        // Detection must stay silent and repair must not remove the row.
        // Timestamps are wall-clock so the host's boot time does not predate
        // them; the rule under test is the grace window alone.
        let db = test_db().await;
        let dead_pid = reaped_child_pid();
        let lock_time = chrono::Utc::now().timestamp();
        assert!(db.acquire_daemon_lock(dead_pid, lock_time).await.unwrap());

        let now = lock_time + 10; // 10s < 300s grace
        let grace = 300;
        assert_eq!(db.daemon_lock_orphan_age(now, grace).await.unwrap(), None);
        assert!(!db.clear_stale_daemon_lock(now, grace).await.unwrap());
        assert!(
            db.daemon_lock_snapshot().await.unwrap().is_some(),
            "fresh-heartbeat lock must be preserved",
        );
    }

    #[tokio::test]
    async fn orphan_age_spares_live_pid_even_when_stale() {
        // A live daemon whose heartbeat thread merely stalled (e.g. a long GC
        // pause) must never be treated as orphaned — its PID is alive. PID 1
        // (launchd/init) is reliably alive on any Unix host.
        // Wall-clock timestamps: a 1970 heartbeat would predate this boot
        // and be (correctly) treated as dead, which is a different test.
        let db = test_db().await;
        let live_pid = 1u32;
        let lock_time = chrono::Utc::now().timestamp();
        assert!(db.acquire_daemon_lock(live_pid, lock_time).await.unwrap());

        let now = lock_time + 10_000; // heartbeat very stale
        let grace = 300;
        assert_eq!(
            db.daemon_lock_orphan_age(now, grace).await.unwrap(),
            None,
            "live PID must never be reported orphaned regardless of staleness",
        );
        assert!(!db.clear_stale_daemon_lock(now, grace).await.unwrap());
    }

    // ── reboot + reused PID ──
    //
    // After a reboot the kernel reissues PIDs from the start, so the lock
    // row's PID can name a live, unrelated (often root-owned, hence EPERM →
    // "alive") process. The heartbeat predating the boot is the proof that
    // the writer is gone. PID 1 stands in for the reused number: reliably
    // alive on any Unix host.

    #[tokio::test]
    async fn acquire_takes_over_a_live_pid_whose_heartbeat_predates_boot() {
        let db = test_db().await;
        let reused_pid = 1u32;
        let last_heartbeat = 10_000;
        assert!(db
            .acquire_daemon_lock_with_boot(reused_pid, last_heartbeat, None)
            .await
            .unwrap());

        // Rebooted two minutes after the last heartbeat (past the one-interval
        // NTP slack); a new daemon starts 30s later — far inside the 300s
        // staleness window that used to be the only way out, where the
        // scheduler would have reported "another daemon".
        let boot = last_heartbeat + 120;
        let now = boot + 30;
        assert!(
            db.acquire_daemon_lock_with_boot(std::process::id(), now, Some(boot))
                .await
                .unwrap(),
            "a pre-boot heartbeat proves the owner is gone even when its PID is alive",
        );
        assert_eq!(
            db.daemon_lock_snapshot().await.unwrap(),
            Some((std::process::id(), now)),
            "the new daemon must own the row",
        );
    }

    #[tokio::test]
    async fn acquire_respects_a_live_pid_whose_heartbeat_is_after_boot() {
        let db = test_db().await;
        let boot = 10_000;
        let heartbeat = boot + 100;
        assert!(db
            .acquire_daemon_lock_with_boot(1, heartbeat, Some(boot))
            .await
            .unwrap());

        assert!(
            !db.acquire_daemon_lock_with_boot(std::process::id(), heartbeat + 30, Some(boot))
                .await
                .unwrap(),
            "a daemon that heartbeated since this boot and is alive keeps its lock",
        );
    }

    #[tokio::test]
    async fn unknown_boot_time_keeps_the_pid_liveness_rule() {
        let db = test_db().await;
        let heartbeat = 10_000;
        assert!(db
            .acquire_daemon_lock_with_boot(1, heartbeat, None)
            .await
            .unwrap());

        assert!(
            !db.acquire_daemon_lock_with_boot(std::process::id(), heartbeat + 30, None)
                .await
                .unwrap(),
            "with no boot time to compare, a live PID with a fresh heartbeat holds",
        );
        assert!(
            db.acquire_daemon_lock_with_boot(std::process::id(), heartbeat + 400, None)
                .await
                .unwrap(),
            "the 300s staleness fallback is unchanged",
        );
    }

    #[tokio::test]
    async fn orphan_detection_and_repair_treat_a_pre_boot_row_as_dead() {
        let db = test_db().await;
        let heartbeat = 10_000;
        assert!(db
            .acquire_daemon_lock_with_boot(1, heartbeat, None)
            .await
            .unwrap());
        let boot = heartbeat + 120;
        let now = heartbeat + 400;
        let grace = 300;

        assert_eq!(
            db.daemon_lock_orphan_age_with_boot(now, grace, Some(boot))
                .await
                .unwrap(),
            Some(400),
            "a live reused PID must not hide a pre-boot orphan from doctor",
        );
        assert_eq!(
            db.daemon_lock_orphan_age_with_boot(now, grace, None)
                .await
                .unwrap(),
            None,
            "without a boot time the live PID still shields the row",
        );
        assert!(
            !db.clear_stale_daemon_lock_with_boot(now, grace, None)
                .await
                .unwrap(),
            "repair without a boot time must not remove a live-PID row",
        );
        assert!(
            db.clear_stale_daemon_lock_with_boot(now, grace, Some(boot))
                .await
                .unwrap(),
            "repair with a boot time removes the pre-boot row",
        );
        assert_eq!(db.daemon_lock_snapshot().await.unwrap(), None);
    }

    #[tokio::test]
    async fn pre_boot_row_inside_grace_is_still_not_an_orphan() {
        // Boot time only replaces the PID probe; the grace window still
        // protects a row that is merely young.
        let db = test_db().await;
        let heartbeat = 10_000;
        assert!(db
            .acquire_daemon_lock_with_boot(1, heartbeat, None)
            .await
            .unwrap());
        let boot = heartbeat + 120;
        assert_eq!(
            db.daemon_lock_orphan_age_with_boot(heartbeat + 130, 300, Some(boot))
                .await
                .unwrap(),
            None,
        );
        assert!(!db
            .clear_stale_daemon_lock_with_boot(heartbeat + 130, 300, Some(boot))
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn boot_time_inside_one_refresh_interval_of_the_heartbeat_is_not_a_reboot() {
        // Boot time is wall-clock minus uptime. An NTP step forward after
        // boot (no RTC) moves it later than the heartbeat a live daemon wrote
        // moments ago; without slack, doctor/maintenance would delete the
        // live lock and a restart would steal it. Within one refresh interval
        // the row must still read as owned.
        let db = test_db().await;
        let heartbeat = 10_000;
        assert!(db
            .acquire_daemon_lock_with_boot(1, heartbeat, None)
            .await
            .unwrap());
        let slack = crate::constants::DAEMON_LOOP_INTERVAL.as_secs() as i64;
        let boot = heartbeat + slack; // exactly at the edge: still owned
        let now = heartbeat + 1_000; // heartbeat stale by the 300s rule alone
        let grace = 300;

        assert!(
            !db.acquire_daemon_lock_with_boot(std::process::id(), heartbeat + 30, Some(boot))
                .await
                .unwrap(),
            "a live PID with a fresh heartbeat holds through an NTP step",
        );
        assert_eq!(
            db.daemon_lock_orphan_age_with_boot(now, grace, Some(boot))
                .await
                .unwrap(),
            None,
            "a live PID inside the slack is not an orphan",
        );
        assert!(
            !db.clear_stale_daemon_lock_with_boot(now, grace, Some(boot))
                .await
                .unwrap(),
            "repair must not remove a live daemon's lock on an NTP step",
        );

        // One second past the slack the row is a pre-boot orphan.
        assert_eq!(
            db.daemon_lock_orphan_age_with_boot(now, grace, Some(boot + 1))
                .await
                .unwrap(),
            Some(1_000),
        );
    }

    #[tokio::test]
    async fn orphan_age_none_when_no_lock() {
        let db = test_db().await;
        assert_eq!(db.daemon_lock_orphan_age(1_000, 300).await.unwrap(), None);
        assert!(!db.clear_stale_daemon_lock(1_000, 300).await.unwrap());
    }

    // ── refresh_daemon_lock: lost vs transient ──

    #[tokio::test]
    async fn refresh_reports_a_held_lock_as_refreshed_and_a_lost_one_as_lost() {
        let db = test_db().await;
        assert!(db.acquire_daemon_lock(100, 1_000).await.unwrap());
        assert!(
            db.refresh_daemon_lock(100, 1_060).await.unwrap(),
            "a held lock refreshes"
        );
        assert_eq!(
            db.daemon_lock_snapshot().await.unwrap(),
            Some((100, 1_060)),
            "the heartbeat must advance"
        );

        // Theft: another pid now owns the row.
        db.conn
            .execute("UPDATE daemon_lock SET pid = 999 WHERE id = 1", ())
            .await
            .unwrap();
        assert!(
            !db.refresh_daemon_lock(100, 1_120).await.unwrap(),
            "a stolen lock is reported as lost, not as a store error"
        );
        assert_eq!(
            db.daemon_lock_snapshot().await.unwrap(),
            Some((999, 1_060)),
            "a lost lock must not be written to"
        );

        // Release: no row at all.
        db.release_daemon_lock(999).await.unwrap();
        assert!(!db.refresh_daemon_lock(100, 1_180).await.unwrap());
    }

    // ── recover_stale_runs: live runs survive ──

    #[tokio::test]
    async fn recover_stale_runs_leaves_live_in_process_runs_alone() {
        let db = test_db().await;
        db.create_task(&cron_task("t-live", "UTC", Some(0)))
            .await
            .unwrap();
        db.create_task(&cron_task("t-dead", "UTC", Some(0)))
            .await
            .unwrap();
        let live = db.start_task_run("t-live", 100).await.unwrap();
        let dead = db.start_task_run("t-dead", 100).await.unwrap();

        let mut live_ids = std::collections::HashSet::new();
        live_ids.insert(live);
        let recovered = db
            .recover_stale_runs("Daemon crashed during execution", &live_ids)
            .await
            .unwrap();
        assert_eq!(recovered, 1, "only the dead run is recovered");

        let live_row = db.task_run_history("t-live", 1).await.unwrap().remove(0);
        assert_eq!(live_row.id, live);
        assert_eq!(live_row.status, crate::tasks::RUN_STATUS_RUNNING);
        assert_eq!(live_row.error, None, "a live run gets no crash error");
        let live_task = db.get_task_by_id("t-live").await.unwrap().unwrap();
        assert_eq!(
            live_task.last_error, None,
            "the live run's task must not be marked as crashed"
        );

        let dead_row = db.task_run_history("t-dead", 1).await.unwrap().remove(0);
        assert_eq!(dead_row.id, dead);
        assert_eq!(dead_row.status, crate::tasks::RUN_STATUS_FAILED);
        assert_eq!(
            dead_row.error.as_deref(),
            Some("Daemon crashed during execution")
        );
        let dead_task = db.get_task_by_id("t-dead").await.unwrap().unwrap();
        assert_eq!(
            dead_task.last_error.as_deref(),
            Some("Daemon crashed during execution")
        );
    }
}

/// Live tests for delivery-failure bookkeeping. The `db::tests` tree is a
/// disabled lane (pre-async helper signatures), so these live here.
#[cfg(test)]
mod delivery_failure_tests {
    use super::*;
    use crate::db::NewTask;

    async fn seed(db: &Database, id: &str) {
        db.create_task(&NewTask {
            id,
            name: id,
            prompt: "summarize",
            schedule_type: "cron",
            schedule_expr: "0 0 9 * * * *",
            timezone: "local",
            next_run: Some(100),
            max_retries: Some(3),
            timeout_ms: None,
            delivery_channel: None,
            delivery_target: None,
            allowed_tools: None,
            task_type: "prompt",
            pre_run_command: None,
            pre_run_cwd: None,
            pre_run_timeout_ms: None,
            min_interval_secs: None,
            continuity: false,
        })
        .await
        .expect("create task");
    }

    /// Read one run's `(status, error)` directly — there is no typed accessor for
    /// a single run, and the assertion is about exactly these two columns.
    async fn run_state(db: &Database, run_id: i64) -> (String, Option<String>) {
        let mut rows = db
            .conn
            .query(
                "SELECT status, error FROM task_runs WHERE id = ?1",
                params!(run_id),
            )
            .await
            .expect("query run");
        let row = rows.next().await.expect("row").expect("run exists");
        (
            row.get::<String>(0).unwrap(),
            row.get::<Option<String>>(1).unwrap(),
        )
    }

    #[tokio::test]
    async fn record_delivery_failure_downgrades_successful_run_and_sets_last_error() {
        // The bug: the agent produced a result, the channel send failed, and the
        // run row still said `success` while the user received nothing.
        let db = Database::test_db().await;
        seed(&db, "d1").await;
        let run_id = db.start_task_run("d1", 1_000).await.expect("start run");
        db.complete_task_run(run_id, 50, Some("the summary"), None)
            .await
            .expect("complete");
        assert_eq!(run_state(&db, run_id).await.0, "success");

        db.record_delivery_failure("d1", run_id, "delivery to slack failed: 503")
            .await
            .expect("record");

        let (status, error) = run_state(&db, run_id).await;
        assert_eq!(status, "delivery_failed");
        assert!(
            error.as_deref().unwrap_or("").contains("slack"),
            "run error should carry the delivery diagnosis: {error:?}"
        );
        assert!(
            db.tasks_with_last_error()
                .await
                .expect("query")
                .iter()
                .any(|t| t.id == "d1"),
            "the task must surface in the last-error sweep"
        );
    }

    #[tokio::test]
    async fn record_delivery_failure_preserves_underlying_run_error() {
        // On the `[FAILED]`-delivery path the run already carries a real
        // diagnostic. A delivery problem must append to it, never mask it.
        let db = Database::test_db().await;
        seed(&db, "d2").await;
        let run_id = db.start_task_run("d2", 1_000).await.expect("start run");
        db.complete_task_run(run_id, 50, Some("out"), Some("exit code 2"))
            .await
            .expect("complete");

        db.record_delivery_failure("d2", run_id, "delivery to slack failed: 503")
            .await
            .expect("record");

        let (status, error) = run_state(&db, run_id).await;
        assert_eq!(status, "failed", "the real failure must not be overwritten");
        let error = error.unwrap_or_default();
        assert!(error.contains("exit code 2"), "got: {error}");
        assert!(error.contains("slack"), "got: {error}");
    }

    #[tokio::test]
    async fn record_delivery_failure_preserves_the_tasks_existing_last_error() {
        // The `[FAILED]`-notice path: `record_task_failure` has already
        // written the real diagnosis to `scheduled_tasks.last_error`, and the
        // delivery of that notice then fails. Overwriting would replace the
        // cause ("refused by execution policy") with the symptom ("delivery
        // failed"), in the exact field `borg tasks status` surfaces.
        let db = Database::test_db().await;
        seed(&db, "d4").await;
        let run_id = db.start_task_run("d4", 1_000).await.expect("start run");
        db.record_task_failure("d4", "Scheduled command refused by execution policy")
            .await
            .expect("record real failure");

        db.record_delivery_failure("d4", run_id, "delivery to slack failed: 503")
            .await
            .expect("record");

        let last = db
            .get_task_by_id("d4")
            .await
            .expect("query")
            .expect("task exists")
            .last_error
            .unwrap_or_default();
        assert!(
            last.contains("refused by execution policy"),
            "the real cause must survive: {last}"
        );
        assert!(
            last.contains("slack"),
            "the delivery failure is appended: {last}"
        );
    }

    #[tokio::test]
    async fn record_delivery_failure_does_not_clear_a_pending_retry() {
        // This is the test that fails if someone "simplifies" this to reuse
        // `record_task_failure`, which resets retry_count and retry_after — and
        // would therefore cancel a scheduled retry when delivering the failure
        // notice is what failed.
        let db = Database::test_db().await;
        seed(&db, "d3").await;
        let run_id = db.start_task_run("d3", 1_000).await.expect("start run");
        db.set_task_retry("d3", 1, "boom", 9_999)
            .await
            .expect("set retry");

        db.record_delivery_failure("d3", run_id, "delivery to slack failed: 503")
            .await
            .expect("record");

        let task = db
            .get_task_by_id("d3")
            .await
            .expect("query")
            .expect("task exists");
        assert_eq!(task.retry_count, 1, "retry attempt count must survive");
        assert_eq!(
            task.retry_after,
            Some(9_999),
            "the scheduled retry must not be cancelled"
        );
    }

    /// Finish a run with the given status, and return its id.
    async fn finished_run(db: &Database, task_id: &str, status: &str) -> i64 {
        let run_id = db.start_task_run(task_id, 1_000).await.expect("start run");
        db.conn
            .execute(
                "UPDATE task_runs SET status = ?1 WHERE id = ?2",
                params!(status, run_id),
            )
            .await
            .expect("set status");
        run_id
    }

    #[tokio::test]
    async fn misconfigured_run_preserves_a_retry_already_in_flight() {
        // A misconfiguration is orthogonal to a retry of the *previous* run.
        // Clearing retry state here — as `record_task_failure` would — silently
        // cancels a retry that was going to succeed.
        let db = Database::test_db().await;
        seed(&db, "m1").await;
        db.set_task_retry("m1", 2, "connection refused", 9_999)
            .await
            .expect("set retry");
        let run_id = db.start_task_run("m1", 1_000).await.expect("start run");

        db.record_task_misconfigured("m1", run_id, "no delivery target")
            .await
            .expect("record");

        let (status, error) = run_state(&db, run_id).await;
        assert_eq!(status, crate::tasks::RUN_STATUS_MISCONFIGURED);
        assert_eq!(error.as_deref(), Some("no delivery target"));
        let task = db
            .get_task_by_id("m1")
            .await
            .expect("query")
            .expect("task exists");
        assert_eq!(task.retry_count, 2, "retry attempt count must survive");
        assert_eq!(task.retry_after, Some(9_999), "the retry must not be lost");
        assert_eq!(task.last_error.as_deref(), Some("no delivery target"));
    }

    #[tokio::test]
    async fn a_misconfigured_run_is_not_counted_as_a_failure() {
        // Counting it would put one entry per tick into the failure
        // dashboards, forever, for a problem retrying can never fix.
        let db = Database::test_db().await;
        seed(&db, "m2").await;
        let run_id = db.start_task_run("m2", 1_000).await.expect("start run");
        db.record_task_misconfigured("m2", run_id, "no delivery target")
            .await
            .expect("record");

        assert_eq!(
            db.count_failed_runs_since(0).await.expect("count"),
            0,
            "misconfigured runs must stay out of the failure count"
        );
        assert_eq!(
            db.consecutive_failed_runs("m2").await.expect("streak"),
            0,
            "and out of the failure streak"
        );
    }

    #[tokio::test]
    async fn the_previous_terminal_status_skips_runs_still_in_flight() {
        // This is the alert-once marker. A concurrent run sitting at `running`
        // must not read as "nothing came before", or the alert repeats.
        let db = Database::test_db().await;
        seed(&db, "m3").await;
        let first = finished_run(&db, "m3", crate::tasks::RUN_STATUS_MISCONFIGURED).await;
        let in_flight = db.start_task_run("m3", 2_000).await.expect("start run");
        let current = db.start_task_run("m3", 3_000).await.expect("start run");
        assert!(in_flight < current, "ids must be ordered by start");

        assert_eq!(
            db.previous_terminal_run_status("m3", current)
                .await
                .expect("query")
                .as_deref(),
            Some(crate::tasks::RUN_STATUS_MISCONFIGURED),
            "the newest *finished* run is the marker"
        );
        assert_eq!(
            db.previous_terminal_run_status("m3", first)
                .await
                .expect("query"),
            None,
            "the very first run has no predecessor"
        );
    }

    #[tokio::test]
    async fn the_failure_streak_stops_at_the_last_success() {
        // `record_task_failure` resets `retry_count` on every failure, so this
        // streak is the only thing that can tell a bad week from a task that
        // is broken for good.
        let db = Database::test_db().await;
        seed(&db, "m4").await;
        assert_eq!(db.consecutive_failed_runs("m4").await.expect("streak"), 0);

        for _ in 0..3 {
            finished_run(&db, "m4", crate::tasks::RUN_STATUS_FAILED).await;
        }
        assert_eq!(db.consecutive_failed_runs("m4").await.expect("streak"), 3);

        finished_run(&db, "m4", crate::tasks::RUN_STATUS_SUCCESS).await;
        assert_eq!(
            db.consecutive_failed_runs("m4").await.expect("streak"),
            0,
            "one success resets the streak"
        );

        finished_run(&db, "m4", crate::tasks::RUN_STATUS_FAILED).await;
        assert_eq!(
            db.consecutive_failed_runs("m4").await.expect("streak"),
            1,
            "counting resumes from the success, not from zero history"
        );
    }

    #[tokio::test]
    async fn the_failure_streak_is_per_task() {
        // A shared counter would escalate a healthy task because a noisy
        // neighbour is failing.
        let db = Database::test_db().await;
        seed(&db, "m5").await;
        seed(&db, "m6").await;
        for _ in 0..4 {
            finished_run(&db, "m5", crate::tasks::RUN_STATUS_FAILED).await;
        }
        assert_eq!(db.consecutive_failed_runs("m5").await.expect("streak"), 4);
        assert_eq!(db.consecutive_failed_runs("m6").await.expect("streak"), 0);
    }
}

#[cfg(test)]
mod create_options_tests {
    use super::*;
    use crate::db::NewTask;

    fn spec<'a>(id: &'a str, next_run: i64) -> NewTask<'a> {
        NewTask {
            id,
            name: id,
            prompt: "summarize",
            schedule_type: "interval",
            schedule_expr: "1h",
            timezone: "UTC",
            next_run: Some(next_run),
            max_retries: Some(3),
            timeout_ms: None,
            delivery_channel: Some("telegram"),
            delivery_target: Some("42"),
            allowed_tools: None,
            task_type: "prompt",
            pre_run_command: None,
            pre_run_cwd: None,
            pre_run_timeout_ms: None,
            min_interval_secs: None,
            continuity: false,
        }
    }

    /// A retry that is still running when the next tick comes is not started
    /// again, and it stays armed until its run settles.
    #[tokio::test]
    async fn a_due_retry_is_claimed_once_while_its_run_is_live() {
        let db = Database::test_db().await;
        let now = chrono::Utc::now().timestamp();
        db.create_task_with_options(&spec("flaky", now + 3600), &TaskCreateOptions::default())
            .await
            .expect("create");
        db.set_task_retry("flaky", 1, "HTTP 503", now - 5)
            .await
            .expect("arm retry");

        let first = db.claim_due_retries(now).await.expect("claim");
        assert_eq!(first.len(), 1, "the due retry is claimed");
        assert_eq!(first[0].task.retry_count, 1);
        // The next tick, 60 s on: the retry run has not finished.
        let second = db.claim_due_retries(now + 60).await.expect("claim");
        assert!(second.is_empty(), "the retry was started a second time");
        assert_eq!(
            db.task_run_history("flaky", 10)
                .await
                .expect("history")
                .len(),
            1
        );

        // The run fails again. The runner writes the run row first and the
        // task row second; a tick between the two writes must not see a
        // settled run beside a retry that is still due.
        db.complete_task_run(first[0].run_id, 10, None, Some("HTTP 503"))
            .await
            .expect("settle");
        assert!(
            db.claim_due_retries(now + 61)
                .await
                .expect("claim")
                .is_empty(),
            "the retry was started again between the runner's two writes"
        );
        // The next retry is claimed when it is due.
        db.set_task_retry("flaky", 2, "HTTP 503", now + 120)
            .await
            .expect("re-arm");
        assert!(db
            .claim_due_retries(now + 90)
            .await
            .expect("claim")
            .is_empty());
        let third = db.claim_due_retries(now + 121).await.expect("claim");
        assert_eq!(third.len(), 1);
        assert_eq!(third[0].task.retry_count, 2);
    }

    /// A run that a dead daemon left `running` stops blocking the retry once
    /// it is older than the task's timeout plus the grace period.
    #[tokio::test]
    async fn a_retry_fires_again_after_its_run_was_abandoned() {
        let db = Database::test_db().await;
        let now = chrono::Utc::now().timestamp();
        db.create_task_with_options(&spec("crashed", now + 3600), &TaskCreateOptions::default())
            .await
            .expect("create");
        db.set_task_retry("crashed", 1, "HTTP 503", now - 5)
            .await
            .expect("arm retry");
        assert_eq!(db.claim_due_retries(now).await.expect("claim").len(), 1);

        let task = db.get_task_by_id("crashed").await.unwrap().unwrap();
        let abandoned_at = Database::live_run_end(&task, now);
        assert!(
            db.claim_due_retries(abandoned_at - 1)
                .await
                .expect("claim")
                .is_empty(),
            "the run can still be live"
        );
        assert_eq!(
            db.claim_due_retries(abandoned_at)
                .await
                .expect("claim")
                .len(),
            1,
            "the retry stayed blocked by a run nothing is executing"
        );
    }

    /// The daemon died in the middle of a retry run and started again. The
    /// recovery knows that run is dead, so the retry is due at once, not at
    /// the end of the time the claim held it for.
    #[tokio::test]
    async fn a_retry_whose_run_the_recovery_settles_is_due_at_once() {
        let db = Database::test_db().await;
        let now = chrono::Utc::now().timestamp();
        db.create_task_with_options(&spec("restart", now + 3600), &TaskCreateOptions::default())
            .await
            .expect("create");
        db.set_task_retry("restart", 1, "HTTP 503", now - 5)
            .await
            .expect("arm retry");
        assert_eq!(db.claim_due_retries(now).await.expect("claim").len(), 1);

        let recovered = db
            .recover_stale_runs("Daemon crashed during execution", &Default::default())
            .await
            .expect("recover");
        assert_eq!(recovered, 1);

        let again = db
            .claim_due_retries(chrono::Utc::now().timestamp() + 1)
            .await
            .expect("claim");
        assert_eq!(again.len(), 1, "the retry waits for a run that is dead");
        assert_eq!(again[0].task.retry_count, 1);
    }

    /// A one-shot is `completed` from the moment its fire is claimed. Its
    /// retry must still run; a paused task's must not.
    #[tokio::test]
    async fn a_one_shot_retry_is_claimed_after_its_fire_completed_the_task() {
        let db = Database::test_db().await;
        let now = chrono::Utc::now().timestamp();
        let mut reminder = spec("reminder", now - 10);
        reminder.schedule_type = crate::tasks::SCHEDULE_TYPE_ONCE;
        reminder.schedule_expr = "";
        db.create_task_with_options(&reminder, &TaskCreateOptions::default())
            .await
            .expect("create");

        let fire = db.claim_due_tasks(now).await.expect("claim");
        assert_eq!(fire.len(), 1);
        let row = db.get_task_by_id("reminder").await.unwrap().unwrap();
        assert_eq!(row.status, crate::tasks::TASK_STATUS_COMPLETED);
        // The fire hits a transient error and arms a retry.
        db.complete_task_run(fire[0].run_id, 10, None, Some("HTTP 429"))
            .await
            .expect("settle");
        db.set_task_retry("reminder", 1, "HTTP 429", now + 30)
            .await
            .expect("arm retry");

        let retry = db.claim_due_retries(now + 31).await.expect("claim");
        assert_eq!(retry.len(), 1, "the one-shot's retry never fired");
        assert_eq!(retry[0].task.id, "reminder");

        // A recurring task the user paused, or completed, gets no retry.
        for (id, status) in [
            ("paused", crate::tasks::TASK_STATUS_PAUSED),
            ("done", crate::tasks::TASK_STATUS_COMPLETED),
        ] {
            db.create_task_with_options(&spec(id, now + 3600), &TaskCreateOptions::default())
                .await
                .expect("create");
            db.set_task_retry(id, 1, "HTTP 503", now - 5).await.unwrap();
            db.update_task_status(id, status).await.unwrap();
        }
        let claimed = db.claim_due_retries(now + 3600).await.expect("claim");
        assert!(
            claimed
                .iter()
                .all(|c| c.task.id != "paused" && c.task.id != "done"),
            "a retry ran for a task that is not active"
        );
    }

    /// A task created with `paused` is paused in the same write: an overdue
    /// `next_run` must not be claimed, and no `task_runs` row may appear.
    /// A create-then-pause would leave a tick in which it could fire.
    #[tokio::test]
    async fn a_task_created_paused_is_never_claimed_until_resumed() {
        let db = Database::test_db().await;
        let now = chrono::Utc::now().timestamp();
        db.create_task_with_options(
            &spec("born-paused", now - 3600),
            &TaskCreateOptions {
                paused: true,
                ..TaskCreateOptions::default()
            },
        )
        .await
        .expect("create paused");
        db.create_task_with_options(
            &spec("born-active", now - 3600),
            &TaskCreateOptions::default(),
        )
        .await
        .expect("create active");

        let claimed = db.claim_due_tasks(now).await.expect("claim");
        let ids: Vec<&str> = claimed.iter().map(|c| c.task.id.as_str()).collect();
        assert!(
            ids.contains(&"born-active"),
            "an overdue active task is claimed: {ids:?}"
        );
        assert!(
            !ids.contains(&"born-paused"),
            "a task born paused must not be claimed: {ids:?}"
        );
        let row = db
            .get_task_by_id("born-paused")
            .await
            .expect("query")
            .expect("row");
        assert_eq!(row.status, crate::tasks::TASK_STATUS_PAUSED);
        assert!(
            db.task_run_history("born-paused", 10)
                .await
                .expect("history")
                .is_empty(),
            "a paused create leaves no run behind"
        );

        // Resume through the shared path and it becomes claimable.
        db.update_task_status("born-paused", crate::tasks::TASK_STATUS_ACTIVE)
            .await
            .expect("resume");
        let claimed = db.claim_due_tasks(now).await.expect("claim after resume");
        assert!(claimed.iter().any(|c| c.task.id == "born-paused"));
    }

    /// The failure route given at create time lands in the same row.
    #[tokio::test]
    async fn failure_delivery_is_persisted_at_create_time() {
        let db = Database::test_db().await;
        db.create_task_with_options(
            &spec("with-route", 100),
            &TaskCreateOptions {
                paused: false,
                failure_delivery_channel: Some("slack"),
                failure_delivery_target: Some("C-ops"),
            },
        )
        .await
        .expect("create");
        let row = db
            .get_task_by_id("with-route")
            .await
            .expect("query")
            .expect("row");
        assert_eq!(row.status, crate::tasks::TASK_STATUS_ACTIVE);
        assert_eq!(row.failure_delivery_channel.as_deref(), Some("slack"));
        assert_eq!(row.failure_delivery_target.as_deref(), Some("C-ops"));
        assert_eq!(
            crate::tasks::task_failure_delivery(&row),
            crate::tasks::FailureDelivery::Route("slack".into(), "C-ops".into())
        );
    }
}
