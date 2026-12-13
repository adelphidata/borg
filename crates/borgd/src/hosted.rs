//! A hosted Borg's home on its platform.
//!
//! An organization that runs a Borg for someone keeps the Borg's home, not the
//! machine it runs on: the pod's disk is a cache that is gone when the pod is.
//! At start the Borg asks the platform for its KEK passphrase and the address
//! of its latest snapshot, and restores that snapshot into an empty home.
//! While it runs it uploads a new snapshot whenever the home has changed, at
//! most once per `snapshot_interval`, and once more after the daemon stops.
//!
//! The platform authenticates every call by the pod's projected workload
//! token and answers with presigned object-store URLs, so snapshot bytes go
//! straight to the store and the Borg holds no store credential.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use anyhow::{bail, Context, Result};
use cortex::managed::HostedPlatform;
use serde::Deserialize;
use tokio_util::sync::CancellationToken;

/// What the platform tells a Borg at start.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Bootstrap {
    /// The passphrase of this Borg's file KEK. Derived by the platform, so it
    /// survives the pod and is never stored beside the snapshot.
    kek_passphrase: String,
    /// A presigned GET of the latest snapshot; `None` before the first one.
    restore_url: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SnapshotTarget {
    upload_url: String,
}

/// Talks to the platform for one hosted Borg.
#[derive(Clone)]
pub struct PlatformHome {
    platform: HostedPlatform,
    home: PathBuf,
    /// The content fingerprint of the last snapshot the store accepted
    /// (`cortex::backup::content_fingerprint`), shared by every clone.
    uploaded: Arc<Mutex<Option<String>>>,
}

impl PlatformHome {
    /// The platform home of this process, when its managed config names one.
    pub fn from_managed(home: &Path) -> Result<Option<Self>> {
        let managed = cortex::managed::current()?;
        let platform = managed
            .as_deref()
            .and_then(|m| m.hosted())
            .and_then(|h| h.platform.clone());
        Ok(platform.map(|platform| Self {
            platform,
            home: home.to_path_buf(),
            uploaded: Arc::default(),
        }))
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
        self.restore(boot.restore_url.as_deref()).await
    }

    async fn boot(&self) -> Result<Bootstrap> {
        let boot: Bootstrap = self
            .call("v1/agents/self/bootstrap")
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
        let response = transfer_client()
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
        let bytes = response
            .error_for_status()
            .context("hosted restore: download the snapshot")?
            .bytes()
            .await
            .context("hosted restore: read the snapshot")?;
        let scratch = scratch_dir(&self.home)?;
        let file = scratch.path().join("snapshot.tar.zst");
        tokio::fs::write(&file, &bytes)
            .await
            .context("hosted restore: write the snapshot")?;
        cortex::backup::restore_backup(&file, &self.home, false)
            .await
            .context("hosted restore")?;
        tracing::info!(
            bytes = bytes.len(),
            "hosted: home restored from its snapshot"
        );
        Ok(())
    }

    /// Upload a snapshot of the home now.
    pub async fn snapshot(&self) -> Result<()> {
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
        let bytes = tokio::fs::read(file)
            .await
            .context("hosted snapshot: read")?;
        let size = bytes.len();
        let target: SnapshotTarget = self
            .call("v1/agents/self/snapshot")
            .await
            .context("hosted snapshot: upload address")?;
        transfer_client()
            .put(&target.upload_url)
            .body(bytes)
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

    /// Snapshot the home whenever it has changed since `taken_at`, until
    /// `stop`; returns when the last snapshot it took started (or `taken_at`
    /// when it took none). A failed snapshot is retried at the next tick, so
    /// one store outage costs one interval of changes, not the session.
    pub async fn keep_snapshots(
        &self,
        mut taken_at: SystemTime,
        stop: CancellationToken,
    ) -> SystemTime {
        let mut ticker = tokio::time::interval(self.platform.snapshot_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                () = stop.cancelled() => return taken_at,
                _ = ticker.tick() => {}
            }
            if !changed_since(&self.home, taken_at) {
                continue;
            }
            let started = SystemTime::now();
            match self.snapshot().await {
                Ok(()) => taken_at = started,
                Err(e) => tracing::warn!(error = %format!("{e:#}"), "hosted: snapshot failed"),
            }
        }
    }

    /// Whether the home has changed since `at`, so that a snapshot would
    /// carry something new.
    pub fn changed_since(&self, at: SystemTime) -> bool {
        changed_since(&self.home, at)
    }

    async fn call<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let token = tokio::fs::read_to_string(&self.platform.token_file)
            .await
            .with_context(|| format!("read {}", self.platform.token_file.display()))?;
        let url = format!("{}/{path}", self.platform.url);
        // The platform attests the pod from this token itself, so it travels
        // as evidence in the body, never as a credential header a proxy or
        // log could take for a session token.
        let response = cortex::http::shared()
            .post(&url)
            .json(&serde_json::json!({ "token": token.trim() }))
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            bail!(
                "POST {url}: {status} {}",
                body.chars().take(300).collect::<String>()
            );
        }
        response
            .json()
            .await
            .with_context(|| format!("POST {url}: response"))
    }
}

/// Snapshots and restores move the whole home, so they get the long-transfer
/// client rather than the shared one's request timeout.
fn transfer_client() -> &'static reqwest::Client {
    cortex::http::downloads()
}

/// A scratch directory beside the home, on its filesystem, removed on drop.
fn scratch_dir(home: &Path) -> Result<tempfile::TempDir> {
    let parent = home.parent().unwrap_or(home);
    tempfile::Builder::new()
        .prefix(".borg-hosted-")
        .tempdir_in(parent)
        .with_context(|| format!("create a scratch dir in {}", parent.display()))
}

/// True when any file in the home that a snapshot carries was modified at or
/// after `since`.
fn changed_since(home: &Path, since: SystemTime) -> bool {
    latest_change(home).is_some_and(|at| at >= since)
}

fn latest_change(dir: &Path) -> Option<SystemTime> {
    const SKIPPED: &[&str] = &["logs", "backups", "cache"];
    let mut latest: Option<SystemTime> = None;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.is_dir() {
                let skip = current == dir
                    && SKIPPED
                        .iter()
                        .any(|s| entry.file_name() == std::ffi::OsStr::new(s));
                if !skip {
                    pending.push(entry.path());
                }
                continue;
            }
            if let Ok(modified) = meta.modified() {
                latest = Some(latest.map_or(modified, |l| l.max(modified)));
            }
        }
    }
    latest
}

/// How long the final snapshot after a stop may take before it is abandoned.
pub const FINAL_SNAPSHOT_BUDGET: Duration = Duration::from_secs(60);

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
                restore_url: None
            }
        );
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

    #[test]
    fn a_change_is_seen_and_logs_are_not() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join("logs")).unwrap();
        std::fs::create_dir_all(home.path().join("skills/a")).unwrap();
        std::fs::write(home.path().join("skills/a/SKILL.md"), "x").unwrap();
        let after_write = SystemTime::now() + Duration::from_secs(1);
        assert!(!changed_since(home.path(), after_write));
        assert!(changed_since(home.path(), SystemTime::UNIX_EPOCH));

        // A log line alone is not a reason to snapshot.
        let marker = SystemTime::now() + Duration::from_secs(5);
        let log = std::fs::File::create(home.path().join("logs/daemon.log")).unwrap();
        log.set_modified(marker + Duration::from_secs(5)).unwrap();
        assert!(!changed_since(home.path(), marker));

        let skill = std::fs::File::options()
            .write(true)
            .open(home.path().join("skills/a/SKILL.md"))
            .unwrap();
        skill.set_modified(marker + Duration::from_secs(5)).unwrap();
        assert!(changed_since(home.path(), marker));
    }
}
