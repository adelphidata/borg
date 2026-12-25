use anyhow::{bail, Context, Result};
use chrono::TimeZone;
use reqwest::header::HeaderMap;
use serde::de::DeserializeOwned;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;

const GITHUB_API: &str = "https://api.github.com/repos/adelphidata/borg";

/// Public URL for human-readable release notes, surfaced in the TUI-open
/// update prompt.
pub const RELEASE_NOTES_URL: &str = "https://github.com/adelphidata/borg/releases/latest";

/// How a future "Update now" action would install. Only `Tarball` is wired up
/// today — `Homebrew` is a stub for an upcoming `brew install borg` formula.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallSource {
    /// Current GitHub-release flow (`perform_update`): download tarball,
    /// verify checksum, swap in place.
    Tarball,
    /// Stub for a future Homebrew formula. Not yet wired up.
    Homebrew,
}

/// Detect how the running binary should self-update. Today everyone uses the
/// tarball flow; the Homebrew arm is reserved for a future formula.
pub fn detect_install_source() -> InstallSource {
    // TODO(brew): switch to InstallSource::Homebrew when the formula ships and
    // we can reliably detect a brew-installed binary (e.g. canonical path
    // under HOMEBREW_PREFIX, or a build-time feature flag).
    InstallSource::Tarball
}

/// Human-readable command rendered in the prompt's "Update now (runs `…`)"
/// row.
pub fn update_command_str(src: InstallSource) -> &'static str {
    match src {
        InstallSource::Tarball => "borg /update",
        InstallSource::Homebrew => "brew upgrade borg",
    }
}

/// Returns the current binary version from Cargo.toml.
pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// File name of the `borg` binary inside a release archive and on disk.
const BORG_FILE_NAME: &str = if cfg!(windows) { "borg.exe" } else { "borg" };
/// File name of the daemon binary that ships beside `borg` in every archive.
pub const BORGD_FILE_NAME: &str = if cfg!(windows) { "borgd.exe" } else { "borgd" };

/// Map std::env::consts to the asset naming convention used in GitHub Releases.
///
/// The release workflow packs Windows as a zip and everything else as a
/// gzipped tar; the names here must match its `asset` matrix.
pub fn platform_asset_name() -> Result<String> {
    let (os, ext) = match std::env::consts::OS {
        "macos" => ("darwin", "tar.gz"),
        "linux" => ("linux", "tar.gz"),
        "windows" => ("windows", "zip"),
        o => bail!("Unsupported OS: {o}"),
    };
    let arch = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "x86_64",
        a => bail!("Unsupported architecture: {a}"),
    };
    Ok(format!("borg-{os}-{arch}.{ext}"))
}

/// Metadata for a GitHub release.
#[derive(Debug, Deserialize)]
pub struct ReleaseInfo {
    /// Git tag (e.g. "v0.2.0").
    pub tag_name: String,
    /// Whether this is a pre-release.
    pub prerelease: bool,
    /// Downloadable assets attached to the release.
    pub assets: Vec<ReleaseAsset>,
}

/// A single downloadable file in a GitHub release.
#[derive(Debug, Deserialize)]
pub struct ReleaseAsset {
    /// Filename of the asset (e.g. "borg-darwin-arm64.tar.gz").
    pub name: String,
    /// Direct download URL. Anonymous, so it only works on a public repo.
    pub browser_download_url: String,
    /// The asset's API URL. With a token and `Accept: application/octet-stream`
    /// it serves the file from a private repo, where the direct URL is a 404.
    #[serde(default)]
    pub url: String,
}

/// A GitHub token from the environment, if the user set one.
///
/// Needed while the repo is private, and welcome on a public one: anonymous
/// API calls share one small rate limit per address. The same two names
/// electron-updater reads, so one export covers the desktop app too.
fn github_token() -> Option<String> {
    ["GITHUB_TOKEN", "GH_TOKEN"]
        .iter()
        .filter_map(|name| std::env::var(name).ok())
        .map(|value| value.trim().to_string())
        .find(|value| !value.is_empty())
}

/// A request with the token attached, when there is one.
fn github_request(client: &reqwest::Client, url: &str, accept: &str) -> reqwest::RequestBuilder {
    let request = client
        .get(url)
        .header("Accept", accept)
        .header("User-Agent", "borg-updater");
    match github_token() {
        Some(token) => request.bearer_auth(token),
        None => request,
    }
}

/// Outcome of an update check or operation.
pub enum UpdateStatus {
    /// The installed version is already the latest.
    AlreadyUpToDate,
    /// A new version was installed.
    Updated {
        /// Previous version string.
        from: String,
        /// Newly installed version string.
        to: String,
    },
}

/// What happened to the daemon binary while `borg` was being replaced.
///
/// `borg` and `borgd` ship in one archive and must not drift: a client on the
/// new version talking to a daemon on the old one is the bug every release
/// note would have to warn about. The daemon install is reported on its own
/// because a failure there must not undo the `borg` install that already
/// succeeded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DaemonUpdate {
    /// `borgd` was written to this path. The running daemon still has the old
    /// code until it is restarted.
    Installed(std::path::PathBuf),
    /// The archive carried no daemon binary; nothing to do.
    NotShipped,
    /// The daemon could not be replaced. `borg` itself is already updated.
    Failed(String),
}

impl DaemonUpdate {
    /// One line for the user, after "Updated borg: a → b".
    pub fn describe(&self) -> String {
        match self {
            DaemonUpdate::Installed(path) => format!("Updated borgd at {}.", path.display()),
            DaemonUpdate::NotShipped => {
                "The release carried no borgd; the daemon is unchanged.".into()
            }
            DaemonUpdate::Failed(reason) => {
                format!(
                    "borgd was not updated: {reason}\nInstall it by hand from the release archive."
                )
            }
        }
    }
}

/// Result of a self-update operation.
pub struct UpdateResult {
    /// Version that was installed before the update.
    pub current_version: String,
    /// Latest version available on GitHub.
    pub latest_version: String,
    /// Whether the update was applied or skipped.
    pub status: UpdateStatus,
    /// What happened to `borgd`. `NotShipped` when nothing was installed.
    pub daemon: DaemonUpdate,
}

/// Fetch the latest release from GitHub. If `dev` is true, includes pre-releases.
pub async fn fetch_latest_release(dev: bool) -> Result<ReleaseInfo> {
    fetch_latest_release_with_base(GITHUB_API, dev).await
}

async fn fetch_latest_release_with_base(base_url: &str, dev: bool) -> Result<ReleaseInfo> {
    let client = crate::http::shared();

    if dev {
        fetch_release_list(client, base_url, ReleaseKind::Prerelease).await
    } else {
        let latest_url = format!("{base_url}/releases/latest");
        match get_github_json::<ReleaseInfo>(client, &latest_url, "latest release").await {
            Ok(release) => Ok(release),
            Err(primary) => {
                tracing::warn!(
                    "latest release endpoint failed, falling back to release list: {primary:#}"
                );
                fetch_release_list(client, base_url, ReleaseKind::Stable)
                    .await
                    .with_context(|| format!("Failed to resolve latest stable release after /releases/latest failed: {primary}"))
            }
        }
    }
}

/// Say what went wrong with an update check or install in plain words, with
/// the next action. The raw chain (GitHub JSON bodies, both endpoints' errors)
/// belongs in the log, not in front of the user.
pub fn describe_update_error(e: &anyhow::Error) -> String {
    let chain = format!("{e:#}");
    if chain.contains("HTTP 404") {
        "No published Borg release was found to update from. Try again later, or rebuild from source."
            .to_string()
    } else if chain.contains("rate limit exceeded") {
        "GitHub is limiting update checks right now. Try again in an hour.".to_string()
    } else if e.downcast_ref::<reqwest::Error>().is_some() {
        "Could not reach GitHub to check for updates. Check your network and try again.".to_string()
    } else {
        let (outer, root) = (e.to_string(), e.root_cause().to_string());
        if outer == root {
            root
        } else {
            format!("{outer}: {root}")
        }
    }
}

#[derive(Clone, Copy)]
enum ReleaseKind {
    Stable,
    Prerelease,
}

async fn fetch_release_list(
    client: &reqwest::Client,
    base_url: &str,
    kind: ReleaseKind,
) -> Result<ReleaseInfo> {
    let url = format!("{base_url}/releases?per_page=10");
    let releases: Vec<ReleaseInfo> = get_github_json(client, &url, "release list").await?;
    select_release(releases, kind)
}

fn select_release(releases: Vec<ReleaseInfo>, kind: ReleaseKind) -> Result<ReleaseInfo> {
    let mut saw_matching_channel = false;
    for release in releases {
        let matches_channel = match kind {
            ReleaseKind::Stable => !release.prerelease,
            ReleaseKind::Prerelease => true,
        };
        if !matches_channel {
            continue;
        }
        saw_matching_channel = true;
        if !release.assets.is_empty() {
            return Ok(release);
        }
    }

    match kind {
        ReleaseKind::Stable if saw_matching_channel => {
            bail!("No usable stable releases found")
        }
        ReleaseKind::Stable => bail!("No stable releases found"),
        ReleaseKind::Prerelease if saw_matching_channel => {
            bail!("No usable releases found")
        }
        ReleaseKind::Prerelease => bail!("No releases found"),
    }
}

async fn get_github_json<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    resource: &str,
) -> Result<T> {
    let response = github_request(client, url, "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("Failed to fetch {resource}"))?;
    parse_github_json(response, resource).await
}

async fn parse_github_json<T: DeserializeOwned>(
    response: reqwest::Response,
    resource: &str,
) -> Result<T> {
    let status = response.status();
    if !status.is_success() {
        let headers = response.headers().clone();
        let body = response
            .text()
            .await
            .unwrap_or_else(|_| "<response body unavailable>".to_string());
        bail!("{}", format_github_api_error(status, &headers, &body));
    }
    response
        .json()
        .await
        .with_context(|| format!("Failed to parse {resource} JSON"))
}

fn format_github_api_error(status: reqwest::StatusCode, headers: &HeaderMap, body: &str) -> String {
    let snippet = summarize_error_body(body);
    let status_text = status.canonical_reason().unwrap_or("unknown status");
    let mut msg = format!(
        "GitHub API returned HTTP {} {}",
        status.as_u16(),
        status_text
    );

    if status == reqwest::StatusCode::FORBIDDEN || status == reqwest::StatusCode::TOO_MANY_REQUESTS
    {
        let remaining = headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("unknown");
        msg = format!("GitHub API rate limit exceeded ({msg}, remaining {remaining})");
        if let Some(reset) = headers
            .get("x-ratelimit-reset")
            .and_then(|v| v.to_str().ok())
            .and_then(parse_rate_limit_reset)
        {
            msg.push_str(&format!(", resets at {reset}"));
        }
    }

    if !snippet.is_empty() {
        msg.push_str(&format!(": {snippet}"));
    }
    msg
}

fn summarize_error_body(body: &str) -> String {
    const MAX_CHARS: usize = 200;
    let condensed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if condensed.chars().count() <= MAX_CHARS {
        return condensed;
    }
    let mut out: String = condensed
        .chars()
        .take(MAX_CHARS.saturating_sub(1))
        .collect();
    out.push('…');
    out
}

fn parse_rate_limit_reset(raw: &str) -> Option<String> {
    let unix = raw.parse::<i64>().ok()?;
    let dt = chrono::Utc.timestamp_opt(unix, 0).single()?;
    Some(dt.to_rfc3339())
}

/// Locate the platform asset URL on a release, rejecting any non-HTTPS scheme.
///
/// Extracted from `perform_update` so the security guard is unit-testable
/// without standing up a network mock.
pub fn select_asset_url<'a>(release: &'a ReleaseInfo, asset_name: &str) -> Result<&'a str> {
    let asset = select_asset(release, asset_name)?;
    Ok(download_url(asset, github_token().is_some()))
}

fn select_asset<'a>(release: &'a ReleaseInfo, asset_name: &str) -> Result<&'a ReleaseAsset> {
    let asset = release
        .assets
        .iter()
        .find(|a| a.name == asset_name)
        .with_context(|| format!("No release asset named {asset_name}"))?;
    for url in [&asset.browser_download_url, &asset.url] {
        if !url.is_empty() && !url.starts_with("https://") {
            bail!("Refusing non-HTTPS download URL for {asset_name}: {url}");
        }
    }
    Ok(asset)
}

/// Which of the asset's two URLs to fetch.
///
/// The direct link is anonymous and the only one a public repo needs. With a
/// token, the API link is used instead: on a private repo the direct link is a
/// 404 even when authenticated, and the API link works on both.
fn download_url(asset: &ReleaseAsset, authenticated: bool) -> &str {
    if authenticated && !asset.url.is_empty() {
        &asset.url
    } else {
        &asset.browser_download_url
    }
}

/// Fetch one release file. The API link only serves the file itself when
/// asked for an octet stream; without that header it answers with JSON.
async fn download_asset(client: &reqwest::Client, url: &str, what: &str) -> Result<bytes::Bytes> {
    github_request(client, url, "application/octet-stream")
        .send()
        .await
        .with_context(|| format!("Failed to download {what}"))?
        .error_for_status()
        .with_context(|| format!("Failed to download {what}"))?
        .bytes()
        .await
        .with_context(|| format!("Failed to read {what}"))
}

/// Compare two semver strings. Returns true if `latest` is newer than `current`.
pub fn is_newer(current: &str, latest: &str) -> bool {
    let parse = |v: &str| -> (Vec<u64>, Option<String>) {
        let v = v.strip_prefix('v').unwrap_or(v);
        let (version_part, pre) = match v.split_once('-') {
            Some((ver, pre)) => (ver, Some(pre.to_string())),
            None => (v, None),
        };
        let nums: Vec<u64> = version_part
            .split('.')
            .filter_map(|s| s.parse().ok())
            .collect();
        (nums, pre)
    };

    let (cur_nums, cur_pre) = parse(current);
    let (lat_nums, lat_pre) = parse(latest);

    // Compare numeric components
    let max_len = cur_nums.len().max(lat_nums.len());
    for i in 0..max_len {
        let c = cur_nums.get(i).copied().unwrap_or(0);
        let l = lat_nums.get(i).copied().unwrap_or(0);
        if l > c {
            return true;
        }
        if l < c {
            return false;
        }
    }

    // Same numeric version: release (no pre) is newer than pre-release
    match (&cur_pre, &lat_pre) {
        (Some(_), None) => true, // current is pre, latest is release → newer
        _ => false,              // same version, same pre status (or both release)
    }
}

/// Extract the expected SHA256 hash for `asset_name` from checksums content.
pub fn parse_checksum(checksums_content: &str, asset_name: &str) -> Option<String> {
    for line in checksums_content.lines() {
        let parts: Vec<&str> = line.split_whitespace().collect();
        if parts.len() >= 2 && parts[1] == asset_name {
            return Some(parts[0].to_string());
        }
    }
    None
}

/// Name of the lock file in the data dir that one update holds at a time.
const UPDATE_LOCK_FILE: &str = "update.lock";

/// Exclusive hold on the update, for as long as the value lives.
///
/// `borg update`, the startup prompt and `/update` in a second window can all
/// start an update. Two at once race on the same backup and staging names
/// beside the binary, and each can delete the file the other is about to
/// rename. The kernel releases the lock when the process ends, so a crashed
/// update leaves nothing to clear.
#[derive(Debug)]
struct UpdateLock {
    /// Never read: the open handle is the lock.
    _file: std::fs::File,
}

impl UpdateLock {
    /// Take the lock at `path`, or say that another update holds it.
    fn try_acquire(path: &std::path::Path) -> Result<Self> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .with_context(|| format!("Failed to open the update lock {}", path.display()))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) => {
                bail!("Another Borg update is in progress. Try again when it completes.")
            }
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("Failed to lock the update lock {}", path.display()))
            }
        }
    }

    /// The lock for this install: one per data dir.
    fn for_this_install() -> Result<Self> {
        let dir = crate::config::Config::data_dir()
            .context("Failed to find the data directory for the update lock")?;
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("Failed to create {}", dir.display()))?;
        Self::try_acquire(&dir.join(UPDATE_LOCK_FILE))
    }
}

/// Download, verify, and install the latest release.
pub async fn perform_update(dev: bool) -> Result<UpdateResult> {
    // Held to the end of the function: the download, the checks and both
    // installs are one update.
    let _lock = UpdateLock::for_this_install()?;
    let current = current_version().to_string();
    let release = fetch_latest_release(dev).await?;
    let latest = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name)
        .to_string();

    if !is_newer(&current, &latest) {
        return Ok(UpdateResult {
            current_version: current,
            latest_version: latest,
            status: UpdateStatus::AlreadyUpToDate,
            daemon: DaemonUpdate::NotShipped,
        });
    }

    let from_version = current.clone();

    let asset_name = platform_asset_name()?;
    let asset_url = select_asset_url(&release, &asset_name)?;

    // Looked up before the archive download, so a release that cannot be
    // verified costs no transfer. Every release carries `checksums.txt`: one
    // without it is incomplete or was altered, and its archive is not run.
    let checksums_url = required_checksums_url(&release, github_token().is_some())?;

    // Release archives are tens of megabytes, so this is the long profile —
    // the ordinary 30s cap would abort a healthy download on a slow link.
    let client = crate::http::downloads();
    let tmp_dir = tempfile::tempdir().context("Failed to create temp directory")?;

    // Download the archive
    let archive_path = tmp_dir.path().join(&asset_name);
    let bytes = download_asset(client, asset_url, "release").await?;
    std::fs::write(&archive_path, &bytes).context("Failed to write archive")?;

    // Verify the archive against the published checksum.
    let checksums_text = String::from_utf8(
        download_asset(client, &checksums_url, "checksums")
            .await?
            .to_vec(),
    )
    .context("checksums.txt is not UTF-8")?;
    let expected = parse_checksum(&checksums_text, &asset_name)
        .with_context(|| format!("Asset {asset_name} not found in checksums.txt"))?;
    verify_sha256(&archive_path, &expected)?;

    // Extract the archive. `tar xf` sniffs the format, so the same call opens
    // the gzipped tar on macOS/Linux and the zip on Windows (bsdtar ships
    // with Windows 10 and later).
    let extract_dir = tmp_dir.path().join("extract");
    std::fs::create_dir_all(&extract_dir)?;
    let archive_str = archive_path
        .to_str()
        .context("Archive path contains non-UTF8 characters")?;
    let status = std::process::Command::new("tar")
        .args(["xf", archive_str])
        .current_dir(&extract_dir)
        // Archive comes from a file argument, never stdin.
        .stdin(std::process::Stdio::null())
        .status()
        .context("Failed to run tar")?;
    if !status.success() {
        bail!("tar extraction failed with status {status}");
    }

    // Find the extracted binary
    let new_binary = extract_dir.join(BORG_FILE_NAME);
    if !new_binary.exists() {
        bail!("Extracted archive does not contain '{BORG_FILE_NAME}' binary");
    }

    // Replace the current binary
    let current_exe =
        std::env::current_exe().context("Failed to determine current executable path")?;
    let current_exe = current_exe
        .canonicalize()
        .unwrap_or_else(|_| current_exe.clone());
    install_binary(&new_binary, &current_exe)?;

    // Then the daemon, next to it. A failure here is reported, not raised:
    // `borg` is already on the new version and rolling that back would leave
    // the user worse off than a daemon one restart behind.
    let new_daemon = extract_dir.join(BORGD_FILE_NAME);
    let daemon = if new_daemon.exists() {
        let target = daemon_install_target(&current_exe);
        match install_binary(&new_daemon, &target) {
            Ok(()) => DaemonUpdate::Installed(target),
            Err(e) => {
                tracing::warn!("daemon update failed: {e:#}");
                DaemonUpdate::Failed(format!("{e:#}"))
            }
        }
    } else {
        tracing::warn!("Release archive carries no {BORGD_FILE_NAME}; daemon left as is");
        DaemonUpdate::NotShipped
    };

    Ok(UpdateResult {
        current_version: from_version.clone(),
        latest_version: latest.clone(),
        status: UpdateStatus::Updated {
            from: from_version,
            to: latest,
        },
        daemon,
    })
}

/// Where the new `borgd` goes, given where `borg` lives.
///
/// Mirrors the launcher's lookup: a daemon beside `borg` wins over one on
/// PATH, so an existing sibling is replaced in place. With no sibling, a
/// daemon found on PATH is the one a service unit points at, so it is
/// replaced there. A fresh install lands beside `borg`, where the launcher
/// looks first.
fn daemon_install_target(borg_exe: &std::path::Path) -> std::path::PathBuf {
    let sibling = borg_exe.with_file_name(BORGD_FILE_NAME);
    if sibling.exists() {
        return sibling;
    }
    match which::which(BORGD_FILE_NAME) {
        Ok(on_path) => on_path.canonicalize().unwrap_or(on_path),
        Err(_) => sibling,
    }
}

/// The URL of the release's `checksums.txt`, or an error that stops the
/// update: an archive with no published checksum is never installed.
fn required_checksums_url(release: &ReleaseInfo, authenticated: bool) -> Result<String> {
    select_asset(release, "checksums.txt")
        .map(|asset| download_url(asset, authenticated).to_string())
        .context(
            "This release has no checksums.txt, so its archive cannot be verified. \
             Nothing was installed",
        )
}

/// Fail unless the file at `path` has the SHA-256 `expected` (hex).
fn verify_sha256(path: &std::path::Path, expected: &str) -> Result<()> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = crate::util::hex::hex_encode(&hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected) {
        bail!("Checksum verification failed:\n  expected: {expected}\n  got:      {actual}");
    }
    Ok(())
}

/// Swap `target` for `new_binary` without ever leaving a partial file at
/// `target`.
///
/// The new binary is first copied in full to a staging name beside the
/// target, made executable and flushed to disk. Only then does it take the
/// target's name, with a rename: a crash or a full disk during the copy
/// leaves the installed binary as it was.
///
/// On Windows the running executable cannot be replaced by a rename, only
/// renamed aside, so there the old file moves to a backup name first and
/// comes back if the swap fails.
fn install_binary(new_binary: &std::path::Path, target: &std::path::Path) -> Result<()> {
    let staged = target.with_extension("new");
    if let Err(e) = stage_binary(new_binary, &staged) {
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("Failed to install {}", target.display()));
    }

    let backup = target.with_extension("old");
    // A previous update on Windows cannot delete the file it is running from,
    // so the backup it left behind is cleared now, before the rename needs
    // the name.
    let _ = std::fs::remove_file(&backup);

    #[cfg(windows)]
    if target.exists() {
        if let Err(e) = std::fs::rename(target, &backup) {
            let _ = std::fs::remove_file(&staged);
            return Err(e).with_context(|| {
                format!("Failed to rename current binary to {}", backup.display())
            });
        }
    }

    if let Err(e) = std::fs::rename(&staged, target) {
        // Best-effort rollback: if restore also fails the operator's binary is
        // already at `backup` — surface the original error so they can recover.
        #[cfg(windows)]
        let _ = std::fs::rename(&backup, target);
        let _ = std::fs::remove_file(&staged);
        return Err(e).with_context(|| format!("Failed to install {}", target.display()));
    }

    // Clean up backup. Fails on Windows while the old binary is still the
    // running one; the next install clears it.
    let _ = std::fs::remove_file(&backup);
    Ok(())
}

/// Copy `new_binary` to `staged` in full: content, executable bit, and a
/// flush to disk, so the rename that follows never publishes a file the
/// kernel still holds only in memory.
fn stage_binary(new_binary: &std::path::Path, staged: &std::path::Path) -> Result<()> {
    // A staging file left by an update that died is not a binary to trust.
    let _ = std::fs::remove_file(staged);
    std::fs::copy(new_binary, staged)
        .with_context(|| format!("Failed to write {}", staged.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let perms = std::fs::Permissions::from_mode(0o755);
        std::fs::set_permissions(staged, perms).context("Failed to set executable permissions")?;
    }
    // Opened for writing: Windows refuses to flush a read-only handle.
    std::fs::File::options()
        .write(true)
        .open(staged)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("Failed to flush {}", staged.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::header::{HeaderMap, HeaderValue};

    #[test]
    fn update_command_str_distinguishes_install_sources() {
        // Guard the brew stub: when the Homebrew formula lands and someone
        // wires up `detect_install_source`, the prompt's command string must
        // change with it. Testing the mapping prevents the stub from going
        // out of sync silently.
        assert_eq!(update_command_str(InstallSource::Tarball), "borg /update");
        assert_eq!(
            update_command_str(InstallSource::Homebrew),
            "brew upgrade borg"
        );
    }

    #[test]
    fn detect_install_source_is_tarball_until_brew_lands() {
        // Lock in the current default. Flip this assertion in the same PR
        // that ships the brew formula so the change is auditable.
        assert_eq!(detect_install_source(), InstallSource::Tarball);
    }

    #[test]
    fn test_platform_asset_name() {
        let name = platform_asset_name().unwrap();
        assert!(name.starts_with("borg-"));
        if cfg!(windows) {
            assert!(name.ends_with(".zip"));
        } else {
            assert!(name.ends_with(".tar.gz"));
        }

        #[cfg(target_os = "macos")]
        assert!(name.contains("darwin"));

        #[cfg(target_os = "linux")]
        assert!(name.contains("linux"));

        #[cfg(target_os = "windows")]
        assert!(name.contains("windows"));

        #[cfg(target_arch = "aarch64")]
        assert!(name.contains("arm64"));

        #[cfg(target_arch = "x86_64")]
        assert!(name.contains("x86_64"));
    }

    #[test]
    fn test_is_newer() {
        // Newer
        assert!(is_newer("0.1.0", "0.2.0"));
        assert!(is_newer("0.1.0", "0.1.1"));
        assert!(is_newer("0.1.0", "1.0.0"));
        assert!(is_newer("0.1.9", "0.2.0"));

        // Same
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("1.0.0", "1.0.0"));

        // Older
        assert!(!is_newer("0.3.0", "0.2.0"));
        assert!(!is_newer("1.0.0", "0.9.0"));

        // Pre-release handling
        assert!(is_newer("0.2.0-dev.1", "0.2.0")); // release is newer than its pre-release
        assert!(is_newer("0.1.0", "0.2.0-dev.1")); // dev of higher version is newer
        assert!(!is_newer("0.2.0", "0.2.0-dev.1")); // pre-release is not newer than release

        // v prefix
        assert!(is_newer("v0.1.0", "v0.2.0"));
        assert!(!is_newer("v0.2.0", "v0.2.0"));
    }

    #[test]
    fn test_parse_checksums() {
        let content = "\
abc123def456  borg-darwin-arm64.tar.gz
789xyz000111  borg-linux-x86_64.tar.gz
fedcba987654  checksums.txt
";
        assert_eq!(
            parse_checksum(content, "borg-darwin-arm64.tar.gz"),
            Some("abc123def456".to_string())
        );
        assert_eq!(
            parse_checksum(content, "borg-linux-x86_64.tar.gz"),
            Some("789xyz000111".to_string())
        );
        assert_eq!(parse_checksum(content, "borg-windows-x86_64.tar.gz"), None);
    }

    #[test]
    fn test_platform_mapping_coverage() {
        // Verify the current platform produces a valid asset name
        let name = platform_asset_name().unwrap();
        let valid_names = [
            "borg-darwin-arm64.tar.gz",
            "borg-darwin-x86_64.tar.gz",
            "borg-linux-arm64.tar.gz",
            "borg-linux-x86_64.tar.gz",
            "borg-windows-x86_64.zip",
        ];
        assert!(
            valid_names.contains(&name.as_str()),
            "Unexpected asset name: {name}"
        );
    }

    #[test]
    fn test_parse_release_json() {
        let json = r#"{
            "tag_name": "v0.2.0",
            "prerelease": false,
            "assets": [
                {
                    "name": "borg-darwin-arm64.tar.gz",
                    "browser_download_url": "https://example.com/borg-darwin-arm64.tar.gz"
                },
                {
                    "name": "checksums.txt",
                    "browser_download_url": "https://example.com/checksums.txt"
                }
            ]
        }"#;
        let release: ReleaseInfo = serde_json::from_str(json).unwrap();
        assert_eq!(release.tag_name, "v0.2.0");
        assert!(!release.prerelease);
        assert_eq!(release.assets.len(), 2);
        assert_eq!(release.assets[0].name, "borg-darwin-arm64.tar.gz");
    }

    fn release_with(asset_name: &str, url: &str) -> ReleaseInfo {
        ReleaseInfo {
            tag_name: "v0.2.0".into(),
            prerelease: false,
            assets: vec![ReleaseAsset {
                name: asset_name.into(),
                browser_download_url: url.into(),
                url: String::new(),
            }],
        }
    }

    #[test]
    fn test_select_asset_url_accepts_https() {
        let r = release_with(
            "borg-darwin-arm64.tar.gz",
            "https://example.com/borg-darwin-arm64.tar.gz",
        );
        let url = select_asset_url(&r, "borg-darwin-arm64.tar.gz").unwrap();
        assert!(url.starts_with("https://"));
    }

    #[test]
    fn test_select_asset_url_rejects_http() {
        let r = release_with(
            "borg-darwin-arm64.tar.gz",
            "http://example.com/borg-darwin-arm64.tar.gz",
        );
        let err = select_asset_url(&r, "borg-darwin-arm64.tar.gz").unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("non-HTTPS"),
            "must surface the security reason, got: {msg}"
        );
    }

    #[test]
    fn test_select_asset_url_rejects_file_scheme() {
        // Defense-in-depth: a malicious release manifest must not be able to
        // point us at a local path.
        let r = release_with("borg-darwin-arm64.tar.gz", "file:///etc/passwd");
        assert!(select_asset_url(&r, "borg-darwin-arm64.tar.gz").is_err());
    }

    #[test]
    fn test_select_asset_url_missing_asset() {
        let r = release_with(
            "borg-darwin-arm64.tar.gz",
            "https://example.com/borg-darwin-arm64.tar.gz",
        );
        let err = select_asset_url(&r, "borg-windows-x86_64.tar.gz").unwrap_err();
        assert!(format!("{err:#}").contains("No release asset"));
    }

    #[test]
    fn test_parse_prerelease_list() {
        let json = r#"[
            {
                "tag_name": "v0.3.0-dev.1",
                "prerelease": true,
                "assets": []
            },
            {
                "tag_name": "v0.2.0",
                "prerelease": false,
                "assets": []
            }
        ]"#;
        let releases: Vec<ReleaseInfo> = serde_json::from_str(json).unwrap();

        // dev=true picks the first (latest by date)
        let dev_pick = releases.first().unwrap();
        assert_eq!(dev_pick.tag_name, "v0.3.0-dev.1");
        assert!(dev_pick.prerelease);

        // dev=false would use /releases/latest which only returns non-prerelease
        // (tested via the API, not list parsing)
        let stable_pick = releases.iter().find(|r| !r.prerelease).unwrap();
        assert_eq!(stable_pick.tag_name, "v0.2.0");
    }

    fn release(tag: &str, prerelease: bool, assets: usize) -> ReleaseInfo {
        ReleaseInfo {
            tag_name: tag.into(),
            prerelease,
            assets: (0..assets)
                .map(|i| ReleaseAsset {
                    name: format!("asset-{i}.tar.gz"),
                    browser_download_url: format!("https://example.com/asset-{i}.tar.gz"),
                    url: String::new(),
                })
                .collect(),
        }
    }

    #[test]
    fn select_release_stable_skips_prerelease_and_empty_assets() {
        let release = select_release(
            vec![
                release("v0.4.0-dev.1", true, 1),
                release("v0.3.0", false, 0),
                release("v0.2.0", false, 1),
            ],
            ReleaseKind::Stable,
        )
        .unwrap();
        assert_eq!(release.tag_name, "v0.2.0");
        assert!(!release.prerelease);
    }

    #[test]
    fn select_release_prerelease_ignores_entries_without_assets() {
        let release = select_release(
            vec![
                release("v0.5.0-dev.1", true, 0),
                release("v0.5.0-dev.2", true, 1),
            ],
            ReleaseKind::Prerelease,
        )
        .unwrap();
        assert_eq!(release.tag_name, "v0.5.0-dev.2");
    }

    #[test]
    fn github_http_errors_include_status_and_body() {
        let msg = format_github_api_error(
            reqwest::StatusCode::NOT_FOUND,
            &HeaderMap::new(),
            r#"{"message":"Repository renamed during migration"}"#,
        );
        assert!(msg.contains("HTTP 404"), "{msg}");
        assert!(msg.contains("Repository renamed"), "{msg}");
    }

    /// Spec: the user sees the next action, never GitHub's JSON body. A
    /// private or release-less repo answers 404 on both endpoints.
    #[test]
    fn update_errors_are_described_without_raw_api_bodies() {
        let body = r#"{"message":"Not Found","documentation_url":"https://docs.github.com"}"#;
        let not_found = anyhow::anyhow!(
            "{}",
            format_github_api_error(reqwest::StatusCode::NOT_FOUND, &HeaderMap::new(), body)
        )
        .context("Failed to resolve latest stable release");
        let mut limited_headers = HeaderMap::new();
        limited_headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        let limited = anyhow::anyhow!(
            "{}",
            format_github_api_error(reqwest::StatusCode::FORBIDDEN, &limited_headers, body)
        );
        let other =
            anyhow::anyhow!("No stable releases found").context("Failed to resolve release");

        let cases = [
            (not_found, "No published Borg release"),
            (limited, "limiting update checks"),
            (other, "No stable releases found"),
        ];
        for (err, want) in cases {
            let msg = describe_update_error(&err);
            assert!(msg.contains(want), "{msg}");
            assert!(!msg.contains("documentation_url"), "raw body leaked: {msg}");
        }
    }

    #[test]
    fn github_rate_limit_errors_are_specific() {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        headers.insert("x-ratelimit-reset", HeaderValue::from_static("1777777777"));
        let msg = format_github_api_error(
            reqwest::StatusCode::TOO_MANY_REQUESTS,
            &headers,
            r#"{"message":"API rate limit exceeded"}"#,
        );
        assert!(msg.contains("rate limit exceeded"), "{msg}");
        assert!(msg.contains("remaining 0"), "{msg}");
        assert!(msg.contains("resets at"), "{msg}");
    }

    #[test]
    fn install_binary_replaces_target_and_drops_backup() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("borg");
        let fresh = dir.path().join("fresh");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&fresh, b"new").unwrap();

        install_binary(&fresh, &target).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!dir.path().join("borg.old").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&target).unwrap().permissions().mode();
            assert_eq!(mode & 0o111, 0o111, "installed binary must be executable");
        }
    }

    #[test]
    fn install_binary_creates_missing_target() {
        // A first-time daemon install beside borg: nothing to rename aside.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("borgd");
        let fresh = dir.path().join("fresh");
        std::fs::write(&fresh, b"daemon").unwrap();

        install_binary(&fresh, &target).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"daemon");
    }

    #[test]
    fn install_binary_clears_stale_backup_first() {
        // Windows cannot delete the binary it is running from, so a backup
        // from the previous update is still there when the next one starts.
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("borg");
        let fresh = dir.path().join("fresh");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(dir.path().join("borg.old"), b"older").unwrap();
        std::fs::write(&fresh, b"new").unwrap();

        install_binary(&fresh, &target).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!dir.path().join("borg.old").exists());
    }

    #[test]
    fn install_binary_restores_target_when_copy_fails() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("borg");
        std::fs::write(&target, b"old").unwrap();
        let missing = dir.path().join("does-not-exist");

        let err = install_binary(&missing, &target).unwrap_err();

        assert!(format!("{err:#}").contains("Failed to install"));
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(!dir.path().join("borg.old").exists());
        assert!(!dir.path().join("borg.new").exists());
    }

    /// The copy goes to a staging name, never onto the target: a copy that
    /// fails part-way must leave the installed binary whole. A directory in
    /// place of the source makes the copy fail after staging has started.
    #[test]
    fn install_binary_never_writes_a_partial_file_at_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("borg");
        std::fs::write(&target, b"old").unwrap();
        // Left by an update that died: must not be taken for the new binary.
        std::fs::write(dir.path().join("borg.new"), b"half a binary").unwrap();
        let not_a_file = dir.path().join("fresh");
        std::fs::create_dir(&not_a_file).unwrap();

        install_binary(&not_a_file, &target).unwrap_err();

        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(!dir.path().join("borg.new").exists());
    }

    #[test]
    fn install_binary_leaves_no_staging_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("borg");
        let fresh = dir.path().join("fresh");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(dir.path().join("borg.new"), b"half a binary").unwrap();
        std::fs::write(&fresh, b"new").unwrap();

        install_binary(&fresh, &target).unwrap();

        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!dir.path().join("borg.new").exists());
    }

    /// A running binary keeps its old content: the swap is a rename, so the
    /// open file is untouched. A copy onto the target would rewrite it.
    #[cfg(unix)]
    #[test]
    fn install_binary_swaps_by_rename_and_keeps_the_open_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("borg");
        let fresh = dir.path().join("fresh");
        std::fs::write(&target, b"old").unwrap();
        std::fs::write(&fresh, b"new").unwrap();
        let mut running = std::fs::File::open(&target).unwrap();

        install_binary(&fresh, &target).unwrap();

        let mut seen = String::new();
        running.read_to_string(&mut seen).unwrap();
        assert_eq!(seen, "old", "the open file was rewritten in place");
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
    }

    /// A release with no `checksums.txt` is incomplete or was altered. The
    /// update must stop there, not install an archive nothing vouches for.
    #[test]
    fn a_release_without_checksums_is_not_installed() {
        let unverifiable = release_with(
            "borg-darwin-arm64.tar.gz",
            "https://example.com/borg-darwin-arm64.tar.gz",
        );
        let err = required_checksums_url(&unverifiable, false).unwrap_err();
        assert!(
            format!("{err:#}").contains("Nothing was installed"),
            "{err:#}"
        );

        let verifiable = release_with("checksums.txt", "https://example.com/checksums.txt");
        assert_eq!(
            required_checksums_url(&verifiable, false).unwrap(),
            "https://example.com/checksums.txt"
        );
    }

    #[test]
    fn a_second_update_is_refused_while_the_first_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(UPDATE_LOCK_FILE);

        let first = UpdateLock::try_acquire(&path).unwrap();
        let err = UpdateLock::try_acquire(&path).unwrap_err();
        assert!(
            format!("{err:#}").contains("Another Borg update is in progress"),
            "{err:#}"
        );

        drop(first);
        UpdateLock::try_acquire(&path).expect("the lock is free after the first update ends");
    }

    #[test]
    fn verify_sha256_accepts_the_right_hash_and_names_a_wrong_one() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("archive");
        std::fs::write(&file, b"abc").unwrap();
        let abc = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";

        verify_sha256(&file, abc).unwrap();
        verify_sha256(&file, &abc.to_uppercase()).unwrap();
        let err = verify_sha256(&file, &abc.replace('b', "c")).unwrap_err();
        assert!(format!("{err:#}").contains("Checksum verification failed"));
    }

    #[test]
    fn daemon_install_target_prefers_existing_sibling() {
        let dir = tempfile::tempdir().unwrap();
        let borg = dir.path().join(BORG_FILE_NAME);
        let sibling = dir.path().join(BORGD_FILE_NAME);
        std::fs::write(&borg, b"").unwrap();
        std::fs::write(&sibling, b"").unwrap();

        assert_eq!(daemon_install_target(&borg), sibling);
    }

    #[test]
    fn daemon_install_target_falls_back_to_sibling_when_none_on_path() {
        // The launcher looks beside `borg` before PATH, so a fresh daemon
        // beside it is the one that gets run.
        let dir = tempfile::tempdir().unwrap();
        let borg = dir.path().join(BORG_FILE_NAME);
        std::fs::write(&borg, b"").unwrap();
        if which::which(BORGD_FILE_NAME).is_ok() {
            // A developer machine with borgd on PATH takes the other branch.
            return;
        }

        assert_eq!(
            daemon_install_target(&borg),
            dir.path().join(BORGD_FILE_NAME)
        );
    }

    #[test]
    fn download_url_prefers_api_link_only_when_authenticated() {
        let asset = ReleaseAsset {
            name: "borg-darwin-arm64.tar.gz".into(),
            browser_download_url: "https://github.com/x/y/releases/download/v1/a.tar.gz".into(),
            url: "https://api.github.com/repos/x/y/releases/assets/1".into(),
        };
        assert_eq!(download_url(&asset, false), asset.browser_download_url);
        assert_eq!(download_url(&asset, true), asset.url);

        // An older feed shape with no API link falls back to the direct one.
        let direct_only = ReleaseAsset {
            url: String::new(),
            ..asset
        };
        assert_eq!(
            download_url(&direct_only, true),
            direct_only.browser_download_url
        );
    }

    #[test]
    fn select_asset_rejects_non_https_api_link() {
        let mut r = release_with(
            "borg-darwin-arm64.tar.gz",
            "https://example.com/borg-darwin-arm64.tar.gz",
        );
        r.assets[0].url = "http://api.example.com/assets/1".into();
        assert!(select_asset(&r, "borg-darwin-arm64.tar.gz").is_err());
    }

    #[test]
    fn release_asset_parses_without_api_url() {
        let asset: ReleaseAsset =
            serde_json::from_str(r#"{"name":"a","browser_download_url":"https://example.com/a"}"#)
                .unwrap();
        assert_eq!(asset.url, "");
    }
}
