//! A hosted Borg's home on its platform.
//!
//! An organization that runs a Borg for someone keeps the Borg's home, not the
//! machine it runs on: the pod's disk is a cache that is gone when the pod is.
//! At start the Borg asks the platform for its KEK passphrase and the address
//! of its latest snapshot, and restores that snapshot into an empty home.
//! While it runs it snapshots the home once per `snapshot_interval`, and once
//! more after the daemon stops, uploading only a snapshot whose content
//! differs from the last one the store holds.
//!
//! The platform authenticates every call by the pod's projected workload
//! token and answers with presigned object-store URLs, so snapshot bytes go
//! straight to the store and the Borg holds no store credential.
//!
//! Each snapshot call also tells the platform whether the Borg is working
//! and when it next has scheduled work ([`SleepSignals`]), so the platform
//! can put an idle Borg to sleep and wake it in time.

use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use cortex::db::Database;
use cortex::managed::HostedPlatform;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

use crate::session::SessionRegistry;

/// How long the final snapshot after a stop may take before it is abandoned.
const FINAL_SNAPSHOT_BUDGET: Duration = Duration::from_secs(60);

/// What the platform tells a Borg at start.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Bootstrap {
    /// The passphrase of this Borg's file KEK. Derived by the platform, so it
    /// survives the pod and is never stored beside the snapshot.
    kek_passphrase: String,
    /// A presigned GET of the latest snapshot; `None` before the first one.
    restore_url: Option<String>,
    /// The token this Borg's sandbox answers to, when the platform gives it
    /// one. The sandbox itself holds only the token's digest.
    #[serde(default)]
    sandbox_token: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotTarget {
    upload_url: String,
}

/// What a snapshot call tells the platform about putting this Borg to
/// sleep. A platform that reads none of it loses nothing.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct SleepSignals {
    /// A turn is running in some session (a goal's continuations included),
    /// a sub-agent is queued or running, or a scheduled run is in flight.
    busy: bool,
    /// The earliest time scheduled work is due, as RFC 3339 UTC: a time
    /// already past is sent as now. `None` when nothing is scheduled.
    next_wake_at: Option<String>,
}

/// The body of a platform call: the pod's token, and with a snapshot the
/// sleep signals beside it.
#[derive(Serialize)]
struct CallBody<'a> {
    token: &'a str,
    #[serde(flatten)]
    signals: Option<&'a SleepSignals>,
}

/// Whether a due task of this id is work a sleeping Borg must be woken for:
/// one the person or the model scheduled, or the heartbeat while it is on.
/// The other seeded rows (maintenance, memory consolidation, audits) wait
/// for the next time the Borg is awake.
fn wakes_a_sleeping_borg(task_id: &str) -> bool {
    !cortex::task_ids::is_system_task_id(task_id)
        || cortex::heartbeat_task::is_heartbeat_task_id(task_id)
}

/// The earliest time any scheduled work is due, never before `now`: active
/// scheduled tasks that wake a sleeping Borg (the heartbeat among them while
/// it is on) and unpaused session heartbeats. The times are the ones the
/// scheduler itself stored; none is recomputed here.
async fn next_wake_at(db: &Database, now: i64) -> Result<Option<i64>> {
    let tasks = db
        .active_task_fire_times(now)
        .await
        .context("scheduled tasks")?;
    let heartbeat = db
        .earliest_session_heartbeat()
        .await
        .context("session heartbeats")?;
    Ok(tasks
        .into_iter()
        .filter(|(id, _)| wakes_a_sleeping_borg(id))
        .map(|(_, at)| at)
        .chain(heartbeat)
        .min()
        .map(|at| at.max(now)))
}

/// `unix` seconds as RFC 3339 UTC, to the second.
fn rfc3339(unix: i64) -> Option<String> {
    chrono::DateTime::from_timestamp(unix, 0)
        .map(|at| at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

/// Talks to the platform for one hosted Borg.
#[derive(Clone)]
pub struct PlatformHome {
    platform: HostedPlatform,
    home: PathBuf,
    /// The content fingerprint of the last snapshot the store accepted
    /// (`cortex::backup::content_fingerprint`), shared by every clone.
    uploaded: Arc<Mutex<Option<String>>>,
    /// The daemon's live sessions, read for whether a turn is running.
    registry: Option<SessionRegistry>,
}

impl PlatformHome {
    /// The platform home of this process, when its managed config names one.
    pub fn from_managed(home: &Path) -> Result<Option<Self>> {
        let platform = cortex::managed::hosted()?.and_then(|h| h.platform);
        Ok(platform.map(|platform| Self {
            platform,
            home: home.to_path_buf(),
            uploaded: Arc::default(),
            registry: None,
        }))
    }

    /// Read `registry` for whether a turn is running when telling the
    /// platform whether this Borg may sleep.
    pub fn watching(mut self, registry: SessionRegistry) -> Self {
        self.registry = Some(registry);
        self
    }

    /// What to tell the platform with a snapshot. A schedule that cannot be
    /// read is reported as work due now, so a Borg is never put to sleep on
    /// a guess that nothing is coming.
    async fn sleep_signals(&self) -> SleepSignals {
        let busy = self
            .registry
            .as_ref()
            .is_some_and(SessionRegistry::any_turn_running)
            || cortex::multi_agent::running_sub_agents() > 0
            || !cortex::tasks::live_run_ids().is_empty();
        let now = chrono::Utc::now().timestamp();
        let db_path = cortex::paths::db_path(&self.home);
        let read = async {
            let db = Database::open_readonly_at(&db_path).await?;
            next_wake_at(&db, now).await
        };
        let next = read.await.unwrap_or_else(|e| {
            tracing::warn!(
                error = %format!("{e:#}"),
                "hosted: could not read the schedule; telling the platform work is due now"
            );
            Some(now)
        });
        SleepSignals {
            busy,
            next_wake_at: next.and_then(rfc3339),
        }
    }

    /// Ask the platform for this Borg's start-up state: export its KEK
    /// passphrase to the process and restore its latest snapshot when the
    /// home holds no database yet. Fails closed: a hosted Borg that cannot
    /// reach its platform does not start with an empty home that its next
    /// snapshot would then overwrite.
    pub async fn bootstrap(&self) -> Result<()> {
        let boot = self.boot().await?;
        std::env::set_var(
            crate::auth::kek_factory::PASSPHRASE_ENV,
            &boot.kek_passphrase,
        );
        if let Some(token) = boot.sandbox_token.as_deref() {
            let url = std::env::var(cortex::remote_sandbox::URL_ENV).with_context(|| {
                format!(
                    "the platform sent a sandbox token but {} is not set",
                    cortex::remote_sandbox::URL_ENV
                )
            })?;
            let sandbox = cortex::remote_sandbox::RemoteSandbox::new(&url, token)
                .context("hosted sandbox")?;
            cortex::remote_sandbox::install(Some(sandbox));
        }
        self.restore(boot.restore_url.as_deref()).await
    }

    async fn boot(&self) -> Result<Bootstrap> {
        let boot: Bootstrap = self
            .call("v1/agents/self/bootstrap", None)
            .await
            .context("hosted bootstrap")?;
        if boot.kek_passphrase.trim().is_empty() {
            bail!("hosted bootstrap: the platform sent an empty KEK passphrase");
        }
        Ok(boot)
    }

    /// Restore the snapshot at `url` into the home, unless the home already
    /// holds a database or there is no snapshot to restore.
    async fn restore(&self, url: Option<&str>) -> Result<()> {
        if cortex::paths::db_path(&self.home).exists() {
            tracing::info!("hosted: home already present, keeping it");
            return Ok(());
        }
        let Some(url) = url else {
            tracing::info!("hosted: no snapshot yet, starting a new home");
            return Ok(());
        };
        let response = cortex::http::downloads()
            .get(url)
            .send()
            .await
            .context("hosted restore: download the snapshot")?;
        // The platform signs a restore address without asking the store
        // first, so "nothing there yet" is the store's own 404. Any other
        // failure, a 403 included, is not proof of an empty home.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            tracing::info!("hosted: the store holds no snapshot yet, starting a new home");
            return Ok(());
        }
        let mut response = response
            .error_for_status()
            .context("hosted restore: download the snapshot")?;
        let scratch = scratch_dir(&self.home)?;
        let file = scratch.path().join("snapshot.tar.zst");
        let mut out = tokio::fs::File::create(&file)
            .await
            .context("hosted restore: create the snapshot file")?;
        let mut size = 0u64;
        while let Some(chunk) = response
            .chunk()
            .await
            .context("hosted restore: read the snapshot")?
        {
            out.write_all(&chunk)
                .await
                .context("hosted restore: write the snapshot")?;
            size += chunk.len() as u64;
        }
        out.flush()
            .await
            .context("hosted restore: write the snapshot")?;
        // No database means the snapshot is the home. Whatever else the
        // cache holds (skills or blobs left by a start that never opened the
        // database) is set aside as `<home>.bak.<time>` rather than refusing
        // the restore, which would refuse every start after it.
        cortex::backup::restore_backup(&file, &self.home, true)
            .await
            .context("hosted restore")?;
        tracing::info!(bytes = size, "hosted: home restored from its snapshot");
        Ok(())
    }

    /// Run `daemon` with the home snapshotted every `snapshot_interval` while
    /// it runs and once more after it stops, within `FINAL_SNAPSHOT_BUDGET`.
    /// Returns the daemon's own outcome.
    pub async fn around(&self, daemon: impl Future<Output = Result<()>>) -> Result<()> {
        let stop = CancellationToken::new();
        let (outcome, ()) = tokio::join!(
            async {
                let outcome = daemon.await;
                stop.cancel();
                outcome
            },
            self.keep_snapshots(&stop),
        );
        match tokio::time::timeout(FINAL_SNAPSHOT_BUDGET, self.snapshot()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::error!(error = %format!("{e:#}"), "hosted: final snapshot failed")
            }
            Err(_) => tracing::error!("hosted: final snapshot timed out"),
        }
        outcome
    }

    /// Snapshot the home every `snapshot_interval` until `stop`. A failed
    /// snapshot is retried at the next tick, so one store outage costs one
    /// interval of changes, not the session.
    async fn keep_snapshots(&self, stop: &CancellationToken) {
        let mut ticker = tokio::time::interval(self.platform.snapshot_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                _ = ticker.tick() => {}
            }
            if let Err(e) = self.snapshot().await {
                tracing::warn!(error = %format!("{e:#}"), "hosted: snapshot failed");
            }
        }
    }

    /// Snapshot the home now, and upload it unless the store already holds
    /// the same content. A home with no database (a daemon that never
    /// started) has nothing to snapshot.
    pub async fn snapshot(&self) -> Result<()> {
        if !cortex::paths::db_path(&self.home).exists() {
            return Ok(());
        }
        let schema = cortex::backup::live_schema_version()
            .await
            .context("hosted snapshot: schema version")?;
        let scratch = scratch_dir(&self.home)?;
        let file = cortex::backup::create_backup(&self.home, scratch.path(), schema)
            .await
            .context("hosted snapshot: create")?;
        self.upload_if_new(&file).await
    }

    /// Send a snapshot archive to the store, unless it holds what the last
    /// one sent held.
    async fn upload_if_new(&self, file: &Path) -> Result<()> {
        // The home's files change without anything happening (the daemon
        // stamps its lock every minute), so the test that counts is what the
        // snapshot holds: the same content as the last upload is not sent.
        let fingerprint = cortex::backup::content_fingerprint(file)
            .await
            .context("hosted snapshot: fingerprint")?;
        if self.last_uploaded().as_deref() == Some(fingerprint.as_str()) {
            tracing::debug!("hosted: snapshot holds nothing new, not uploaded");
            return Ok(());
        }
        let signals = self.sleep_signals().await;
        let target: SnapshotTarget = self
            .call("v1/agents/self/snapshot", Some(&signals))
            .await
            .context("hosted snapshot: upload address")?;
        let archive = tokio::fs::File::open(file)
            .await
            .context("hosted snapshot: open")?;
        let size = archive
            .metadata()
            .await
            .context("hosted snapshot: size")?
            .len();
        // A presigned PUT needs its length up front; a streamed body has none.
        cortex::http::downloads()
            .put(&target.upload_url)
            .header(reqwest::header::CONTENT_LENGTH, size)
            .body(reqwest::Body::wrap_stream(
                tokio_util::io::ReaderStream::new(archive),
            ))
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .context("hosted snapshot: upload")?;
        *self.uploaded.lock().unwrap_or_else(PoisonError::into_inner) = Some(fingerprint);
        tracing::info!(bytes = size, "hosted: snapshot uploaded");
        Ok(())
    }

    fn last_uploaded(&self) -> Option<String> {
        self.uploaded
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn call<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        signals: Option<&SleepSignals>,
    ) -> Result<T> {
        let token = tokio::fs::read_to_string(&self.platform.token_file)
            .await
            .with_context(|| format!("read {}", self.platform.token_file.display()))?;
        let url = format!("{}/{path}", self.platform.url);
        // The platform attests the pod from this token itself, so it travels
        // as evidence in the body, never as a credential header a proxy or
        // log could take for a session token.
        // The `credentialed` client stops at a redirect to another origin,
        // where a 307/308 would repeat this body.
        let response = cortex::http::credentialed()
            .post(&url)
            .json(&CallBody {
                token: token.trim(),
                signals,
            })
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "POST {url}: {status} {}",
                cortex::util::truncate::truncate_with_ellipsis(&body, 300, "…")
            );
        }
        response
            .json()
            .await
            .with_context(|| format!("POST {url}: response"))
    }
}

/// A scratch directory beside the home, on its filesystem, removed on drop.
fn scratch_dir(home: &Path) -> Result<tempfile::TempDir> {
    let parent = home.parent().unwrap_or(home);
    tempfile::Builder::new()
        .prefix(".borg-hosted-")
        .tempdir_in(parent)
        .with_context(|| format!("create a scratch dir in {}", parent.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_platform_answers_in_camel_case() {
        let boot: Bootstrap =
            serde_json::from_str(r#"{"kekPassphrase":"p","restoreUrl":null}"#).unwrap();
        assert_eq!(
            boot,
            Bootstrap {
                kek_passphrase: "p".into(),
                restore_url: None,
                sandbox_token: None,
            }
        );
    }

    #[test]
    fn a_platform_with_sandboxes_sends_the_sandbox_token_too() {
        let boot: Bootstrap =
            serde_json::from_str(r#"{"kekPassphrase":"p","restoreUrl":null,"sandboxToken":"t"}"#)
                .unwrap();
        assert_eq!(boot.sandbox_token.as_deref(), Some("t"));
    }

    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn home_on(server: &MockServer, home: &Path, token_file: &Path) -> PlatformHome {
        PlatformHome {
            platform: HostedPlatform {
                url: server.uri(),
                token_file: token_file.to_path_buf(),
                snapshot_interval: Duration::from_secs(60),
            },
            home: home.to_path_buf(),
            uploaded: Arc::default(),
            registry: None,
        }
    }

    /// An idle daemon still stamps its lock every minute; that alone must
    /// not cost a person's agent an upload. A real change is sent.
    #[tokio::test]
    async fn a_snapshot_that_holds_nothing_new_is_not_uploaded() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "t").unwrap();
        Mock::given(method("POST"))
            .and(path("/v1/agents/self/snapshot"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({ "uploadUrl": format!("{}/put", server.uri()) }),
                ),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/put"))
            .respond_with(ResponseTemplate::new(200))
            .expect(2)
            .mount(&server)
            .await;
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(&home_dir).unwrap();
        let db = cortex::db::Database::open_at(&cortex::paths::db_path(&home_dir))
            .await
            .unwrap();
        assert!(db.acquire_daemon_lock(9, 1_000).await.unwrap());
        let home = home_on(&server, &home_dir, &token);
        let archive = |n: &str| {
            let (home_dir, out) = (home_dir.clone(), dir.path().join(n));
            async move {
                cortex::backup::create_backup(&home_dir, &out, 1)
                    .await
                    .unwrap()
            }
        };

        home.upload_if_new(&archive("a").await).await.unwrap();
        assert!(db.refresh_daemon_lock(9, 1_060).await.unwrap());
        home.upload_if_new(&archive("b").await).await.unwrap();
        std::fs::write(home_dir.join("hooks.json"), b"{}").unwrap();
        home.upload_if_new(&archive("c").await).await.unwrap();
        // `expect(2)` is checked when the server drops: the first and the
        // third, never the heartbeat-only second.
    }

    #[tokio::test]
    async fn the_pod_token_is_evidence_in_the_body_and_an_empty_passphrase_is_refused() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "pod-token\n").unwrap();
        Mock::given(method("POST"))
            .and(path("/v1/agents/self/bootstrap"))
            .and(body_json(serde_json::json!({ "token": "pod-token" })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({ "kekPassphrase": "  ", "restoreUrl": null }),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        let home = home_on(&server, dir.path(), &token);
        let err = home.boot().await.unwrap_err();
        assert!(
            format!("{err:#}").contains("empty KEK passphrase"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn a_platform_refusal_stops_the_start() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "t").unwrap();
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403).set_body_string("not an agent"))
            .mount(&server)
            .await;
        let err = home_on(&server, dir.path(), &token)
            .boot()
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn only_the_stores_404_means_there_is_no_snapshot_yet() {
        let server = MockServer::start().await;
        Mock::given(path("/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(path("/denied"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let home_dir = dir.path().join("home");
        let home = home_on(&server, &home_dir, &dir.path().join("token"));

        home.restore(None).await.unwrap();
        home.restore(Some(&format!("{}/missing", server.uri())))
            .await
            .unwrap();
        assert!(!cortex::paths::db_path(&home_dir).exists());

        let err = home
            .restore(Some(&format!("{}/denied", server.uri())))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn a_home_that_already_has_its_database_is_not_restored_over() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let home = home_on(&server, dir.path(), &dir.path().join("token"));
        std::fs::write(cortex::paths::db_path(dir.path()), b"live").unwrap();
        // No mock is mounted: any request would answer 404 and pass silently,
        // so the proof is that the database is untouched and nothing was asked.
        home.restore(Some(&format!("{}/snapshot", server.uri())))
            .await
            .unwrap();
        assert_eq!(
            std::fs::read(cortex::paths::db_path(dir.path())).unwrap(),
            b"live"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A cache that lost its database but kept other state (skills here)
    /// must still take the snapshot, or every later start fails.
    #[tokio::test]
    async fn a_home_without_its_database_takes_the_snapshot_over_leftovers() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        drop(
            cortex::db::Database::open_at(&cortex::paths::db_path(&source))
                .await
                .unwrap(),
        );
        let archive = cortex::backup::create_backup(&source, &dir.path().join("out"), 1)
            .await
            .unwrap();
        Mock::given(method("GET"))
            .and(path("/snapshot"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(std::fs::read(&archive).unwrap()),
            )
            .mount(&server)
            .await;

        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(home_dir.join("skills/left")).unwrap();
        let home = home_on(&server, &home_dir, &dir.path().join("token"));
        home.restore(Some(&format!("{}/snapshot", server.uri())))
            .await
            .unwrap();
        assert!(cortex::paths::db_path(&home_dir).exists());
        assert!(!home_dir.join("skills/left").exists());
    }

    #[test]
    fn the_sleep_signals_are_a_flag_and_an_rfc3339_utc_time_or_null() {
        let due = SleepSignals {
            busy: true,
            next_wake_at: rfc3339(1_800_000_000),
        };
        assert_eq!(
            serde_json::to_value(&due).unwrap(),
            serde_json::json!({ "busy": true, "nextWakeAt": "2027-01-15T08:00:00Z" })
        );
        let idle = SleepSignals {
            busy: false,
            next_wake_at: None,
        };
        assert_eq!(
            serde_json::to_value(&idle).unwrap(),
            serde_json::json!({ "busy": false, "nextWakeAt": null })
        );
    }

    fn task<'a>(id: &'a str, next_run: Option<i64>) -> cortex::db::NewTask<'a> {
        cortex::db::NewTask {
            id,
            name: id,
            prompt: "check the news",
            schedule_type: "interval",
            schedule_expr: "1d",
            timezone: "UTC",
            next_run,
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
        }
    }

    #[tokio::test]
    async fn the_next_wake_is_the_earliest_scheduled_work_and_none_when_there_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open_at(&cortex::paths::db_path(dir.path()))
            .await
            .unwrap();
        let now = chrono::Utc::now().timestamp();
        let heartbeat = cortex::heartbeat_task::HEARTBEAT_TASK_ID;
        db.update_task_status(heartbeat, "paused").await.unwrap();
        // The seeded housekeeping rows (maintenance, consolidation) are
        // active, and still nothing wakes a sleeping Borg.
        assert_eq!(next_wake_at(&db, now).await.unwrap(), None);

        db.create_task_with_options(
            &task("paused", Some(now + 60)),
            &cortex::db::TaskCreateOptions {
                paused: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
        assert_eq!(next_wake_at(&db, now).await.unwrap(), None, "paused");

        db.create_task(&task("daily", Some(now + 3_600)))
            .await
            .unwrap();
        assert_eq!(next_wake_at(&db, now).await.unwrap(), Some(now + 3_600));

        // A task waiting on a retry fires at the retry, not its next run.
        db.create_task(&task("retrying", Some(now + 7_200)))
            .await
            .unwrap();
        db.set_task_retry("retrying", 1, "provider down", now + 1_800)
            .await
            .unwrap();
        assert_eq!(next_wake_at(&db, now).await.unwrap(), Some(now + 1_800));

        db.upsert_session("s", 0, 0, 0, "m", "chat").await.unwrap();
        db.set_session_heartbeat("s", "check ci", 900)
            .await
            .unwrap();
        db.reanchor_session_heartbeat("s", now).await.unwrap();
        assert_eq!(next_wake_at(&db, now).await.unwrap(), Some(now + 900));

        db.update_task_status(heartbeat, "active").await.unwrap();
        db.update_task_next_run(heartbeat, Some(now + 300))
            .await
            .unwrap();
        assert_eq!(next_wake_at(&db, now).await.unwrap(), Some(now + 300));

        // Work already overdue is due now, not in the past.
        db.update_task_next_run("daily", Some(now - 100))
            .await
            .unwrap();
        assert_eq!(next_wake_at(&db, now).await.unwrap(), Some(now));
    }

    /// The snapshot call carries the sleep signals beside the pod token.
    /// A scheduled run in flight is held for the call, so `busy` is true
    /// whatever else the process is doing.
    #[tokio::test]
    async fn a_snapshot_call_tells_the_platform_whether_the_borg_may_sleep() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("token");
        std::fs::write(&token, "pod-token").unwrap();
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(&home_dir).unwrap();
        let db = Database::open_at(&cortex::paths::db_path(&home_dir))
            .await
            .unwrap();
        db.update_task_status(cortex::heartbeat_task::HEARTBEAT_TASK_ID, "paused")
            .await
            .unwrap();
        let wake = chrono::Utc::now().timestamp() + 86_400;
        db.create_task(&task("tomorrow", Some(wake))).await.unwrap();

        Mock::given(method("POST"))
            .and(path("/v1/agents/self/snapshot"))
            .and(body_json(serde_json::json!({
                "token": "pod-token",
                "busy": true,
                "nextWakeAt": rfc3339(wake),
            })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({ "uploadUrl": format!("{}/put", server.uri()) }),
                ),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/put"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let archive = cortex::backup::create_backup(&home_dir, &dir.path().join("out"), 1)
            .await
            .unwrap();
        let _running = cortex::tasks::LiveRunGuard::register(-7_301);
        home_on(&server, &home_dir, &token)
            .upload_if_new(&archive)
            .await
            .unwrap();
    }

    /// A daemon that never opened its database (one that failed to start
    /// on a new home) has nothing to snapshot, and must not ask for an
    /// upload address or create a database by trying.
    #[tokio::test]
    async fn a_home_without_a_database_is_not_snapshotted() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let home_dir = dir.path().join("home");
        std::fs::create_dir_all(home_dir.join("skills")).unwrap();
        home_on(&server, &home_dir, &dir.path().join("token"))
            .snapshot()
            .await
            .unwrap();
        assert!(!cortex::paths::db_path(&home_dir).exists());
    }
}
