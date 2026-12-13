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
        }))
    }

    /// Ask the platform for this Borg's start-up state: export its KEK
    /// passphrase to the process and restore its latest snapshot when the
    /// home holds no database yet. Fails closed: a hosted Borg that cannot
    /// reach its platform does not start with an empty home that its next
    /// snapshot would then overwrite.
    pub async fn bootstrap(&self) -> Result<()> {
        let boot: Bootstrap = self
            .call("v1/agents/self/bootstrap")
            .await
            .context("hosted bootstrap")?;
        if boot.kek_passphrase.trim().is_empty() {
            bail!("hosted bootstrap: the platform sent an empty KEK passphrase");
        }
        std::env::set_var(
            crate::auth::kek_factory::PASSPHRASE_ENV,
            &boot.kek_passphrase,
        );

        if cortex::paths::db_path(&self.home).exists() {
            tracing::info!("hosted: home already present, keeping it");
            return Ok(());
        }
        let Some(url) = boot.restore_url else {
            tracing::info!("hosted: no snapshot yet, starting a new home");
            return Ok(());
        };
        let bytes = transfer_client()
            .get(&url)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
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
        let bytes = tokio::fs::read(&file)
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
        tracing::info!(bytes = size, "hosted: snapshot uploaded");
        Ok(())
    }

    /// Snapshot the home whenever it has changed, until `stop`. A failed
    /// snapshot is retried at the next tick, so one store outage costs one
    /// interval of changes, not the session.
    pub async fn keep_snapshots(&self, stop: CancellationToken) {
        let mut taken_at = SystemTime::now();
        let mut ticker = tokio::time::interval(self.platform.snapshot_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        ticker.tick().await;
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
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

    async fn call<T: serde::de::DeserializeOwned>(&self, path: &str) -> Result<T> {
        let token = tokio::fs::read_to_string(&self.platform.token_file)
            .await
            .with_context(|| format!("read {}", self.platform.token_file.display()))?;
        let url = format!("{}/{path}", self.platform.url);
        let response = cortex::http::shared()
            .post(&url)
            .bearer_auth(token.trim())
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
