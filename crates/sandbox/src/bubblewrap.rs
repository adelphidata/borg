use crate::constants::{SYSTEM_RO_BINDS, SYSTEM_TMPFS_MOUNTS};
use crate::policy::SandboxPolicy;
use std::path::Path;

/// Detected bubblewrap version for feature gating.
#[derive(Debug, Clone, PartialEq)]
pub struct BwrapVersion {
    /// Major version number.
    pub major: u32,
    /// Minor version number.
    pub minor: u32,
    /// Patch version number.
    pub patch: u32,
}

impl BwrapVersion {
    /// Returns true if this version supports `--die-with-parent` (added in 0.1.8).
    pub fn supports_die_with_parent(&self) -> bool {
        (self.major, self.minor, self.patch) >= (0, 1, 8)
    }

    /// Returns true if this version supports `--unshare-user` (added in 0.2.0).
    pub fn supports_unshare_user(&self) -> bool {
        (self.major, self.minor) >= (0, 2)
    }

    /// Returns true if this version supports `--cap-drop` (added in 0.3.0).
    pub fn supports_cap_drop(&self) -> bool {
        (self.major, self.minor) >= (0, 3)
    }

    /// Returns true if this version supports `--ro-bind-try` (added in 0.3.1).
    pub fn supports_bind_try(&self) -> bool {
        (self.major, self.minor, self.patch) >= (0, 3, 1)
    }

    /// Returns true if this version supports `--perms` (added in 0.5.0).
    pub fn supports_perms(&self) -> bool {
        (self.major, self.minor) >= (0, 5)
    }
}

/// Where WSL keeps its Windows-interop sockets. A process that can reach them
/// can launch Windows executables — outside every Linux namespace bwrap sets up.
const WSL_INTEROP_DIR: &str = "/run/WSL";

/// WSLg's view of the distro's own root filesystem. On WSLg it can be the very
/// same mount as `/`, so a bind of `/` exposes every file a second time under
/// this prefix — where no `deny_read` overlay names it.
pub const WSLG_DISTRO_DIR: &str = "/mnt/wslg/distro";

/// Host facts the argument builder depends on, gathered once per call so
/// tests can fake a WSL host on any machine.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HostProbe {
    /// `/run/WSL` exists as a directory.
    pub wsl_interop_dir: bool,
    /// `/mnt/wslg/distro` is the same inode as `/` (see [`is_wslg_duplicate_root`]).
    pub wslg_duplicate_root: bool,
}

impl HostProbe {
    /// Probe the running host. Both facts are Linux-only; elsewhere they are
    /// false, which emits nothing extra.
    pub fn detect() -> Self {
        if cfg!(target_os = "linux") {
            Self {
                wsl_interop_dir: Path::new(WSL_INTEROP_DIR).is_dir(),
                wslg_duplicate_root: is_wslg_duplicate_root(),
            }
        } else {
            Self::default()
        }
    }
}

/// True when `/mnt/wslg/distro` is the same directory as `/` — same device,
/// same inode — which is how WSLg exposes the distro root.
pub fn is_wslg_duplicate_root() -> bool {
    same_inode(Path::new(WSLG_DISTRO_DIR), Path::new("/"))
}

/// True when both paths exist and name the same (dev, ino). A path that cannot
/// be stat-ed is not a duplicate: absent is the normal, non-WSLg case.
#[cfg(unix)]
fn same_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

#[cfg(not(unix))]
fn same_inode(_a: &Path, _b: &Path) -> bool {
    false
}

/// The home directory or tool dir, if either is not valid UTF-8.
///
/// bwrap's arguments are built as strings. Such a path would be spelled
/// lossily: the masks for `~/.ssh`, `~/.borg` and the rest would name paths
/// that do not exist, and a mask for a missing path is skipped, leaving the
/// real one readable. The caller refuses to run instead.
pub fn non_utf8_path(home: Option<&Path>, tool_dir: &Path) -> Option<std::path::PathBuf> {
    home.into_iter()
        .chain([tool_dir])
        .find(|p| p.to_str().is_none())
        .map(Path::to_path_buf)
}

/// A unix socket directly inside one of the `deny_write` directories whose
/// name is not UTF-8.
///
/// `hide_sockets` shadows each socket in a write-denied directory by name, and
/// such a name cannot be passed to bubblewrap. Its fallback, a tmpfs over the
/// whole directory, would also hide the binds the sandbox needs under it (the
/// tool dir under `~/.borg`). The caller refuses to run instead. A directory
/// with read-denied children (the data dir) is skipped: it is bound as a view
/// of only what may be read, which never includes a socket.
#[cfg(unix)]
pub fn non_utf8_socket_in(
    deny_write: &[String],
    deny_read: &[String],
) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let has_denied_child = |dir: &str| {
        deny_read
            .iter()
            .any(|r| Path::new(r).parent() == Some(Path::new(dir)))
    };
    deny_write
        .iter()
        .filter(|dir| !has_denied_child(dir))
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(Iterator::flatten)
        .find(|entry| {
            entry.path().to_str().is_none() && entry.file_type().is_ok_and(|t| t.is_socket())
        })
        .map(|entry| entry.path())
}

/// No unix sockets to find off unix; see the unix version.
#[cfg(not(unix))]
pub fn non_utf8_socket_in(
    _deny_write: &[String],
    _deny_read: &[String],
) -> Option<std::path::PathBuf> {
    None
}

/// The first `fs_read`/`fs_write` entry at or under `/mnt/wslg/distro`, if any.
///
/// Such a grant can only be honored by binding the duplicate root itself, which
/// would re-expose every masked path through it. The caller refuses to run.
pub fn wslg_distro_grant(policy: &SandboxPolicy) -> Option<&str> {
    grant_under(policy, Path::new(WSLG_DISTRO_DIR))
}

/// The first `fs_read`/`fs_write` entry that resolves to `dir` or below it.
/// `..` segments and symlinks are resolved first, so `/mnt/wslg/x/../distro`
/// or a symlink into `dir` cannot slip past a plain prefix test.
fn grant_under<'a>(policy: &'a SandboxPolicy, dir: &Path) -> Option<&'a str> {
    let dir_canon = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    policy
        .fs_read
        .iter()
        .chain(&policy.fs_write)
        .find(|p| {
            let resolved = resolve_path(Path::new(p.as_str()));
            resolved.starts_with(dir) || resolved.starts_with(&dir_canon)
        })
        .map(String::as_str)
}

/// Collapse `.`/`..` lexically, then canonicalize the longest existing
/// ancestor and re-append the rest. A path that does not exist yet still
/// resolves through any symlinked parent.
fn resolve_path(path: &Path) -> std::path::PathBuf {
    use std::path::{Component, PathBuf};
    let mut lexical = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                lexical.pop();
            }
            other => lexical.push(other),
        }
    }
    let mut head = lexical.clone();
    let mut tail = Vec::new();
    loop {
        if let Ok(canon) = std::fs::canonicalize(&head) {
            return tail.iter().rev().fold(canon, |acc, part| acc.join(part));
        }
        match (
            head.file_name().map(std::ffi::OsStr::to_os_string),
            head.parent(),
        ) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                head = parent.to_path_buf();
            }
            _ => return lexical,
        }
    }
}

/// True when some `fs_read`/`fs_write` entry is `target` or one of its
/// ancestors — so `target` is visible inside the sandbox.
fn bind_covers(policy: &SandboxPolicy, target: &str) -> bool {
    policy
        .fs_read
        .iter()
        .chain(&policy.fs_write)
        .any(|p| Path::new(target).starts_with(p))
}

/// `path` with every symlink resolved.
///
/// An existing path is resolved as the kernel resolves it, so `link/../x` is
/// a sibling of the link's target, not of the link. Only a path that does not
/// exist yet falls back to [`resolve_path`], which folds `..` by name first.
///
/// Unix only. Elsewhere the argument list is never run, and resolving would
/// only rewrite each path into the platform's verbatim form, so the path is
/// returned as given.
#[cfg(unix)]
fn real_path(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| resolve_path(path))
}

#[cfg(not(unix))]
fn real_path(path: &Path) -> std::path::PathBuf {
    path.to_path_buf()
}

/// [`real_path`] as a string: the location a mask has to sit on to cover the
/// content itself, whichever name led to it.
///
/// A real location that is not UTF-8 cannot be handed to bwrap as an
/// argument here. The path is then left as spelled, so the entry still
/// masks that name: no entry is dropped.
fn physical(path: &str) -> String {
    real_path(Path::new(path))
        .to_str()
        .map_or_else(|| path.to_string(), str::to_string)
}

/// Where bwrap must mount the grant `path`.
///
/// bwrap refuses a mount whose destination is a symlink in the new root
/// ("Can't mount on symlink destination") and then runs nothing. So a grant
/// that is itself a symlink — a linked project folder, `/etc/ssl/certs` on
/// hosts that link it into `/etc/pki` — is mounted on its target when the link
/// is in the sandbox, which is when some bind in `roots` holds the directory
/// the link lives in. The link then leads to the mount.
///
/// A link no bind shows is left as spelled: bwrap makes a directory of that
/// name and mounts on it, which keeps the spelling the command was given
/// (its working directory, say) alive inside the sandbox. That name is then
/// an [`Alias`] of the content, and each deny below it is masked there too.
fn grant_mount_point(path: &str, roots: &[std::path::PathBuf]) -> String {
    let p = Path::new(path);
    let is_link = std::fs::symlink_metadata(p).is_ok_and(|meta| meta.file_type().is_symlink());
    let link_is_bound = || {
        p.parent().is_some_and(|parent| {
            let parent = real_path(parent);
            roots.iter().any(|root| parent.starts_with(root))
        })
    };
    if is_link && link_is_bound() {
        physical(path)
    } else {
        path.to_string()
    }
}

/// A grant mounted under a name that is not its real location: inside the
/// sandbox, `mount` is a directory that holds what the host keeps at `real`.
///
/// This is what a grant spelled through a symlink becomes when no bind shows
/// the link (`/home/u` on a host where `/home` links to `/var/home`). The
/// content is then in the sandbox under `mount`, and a mask on its real
/// location alone would sit on an empty path and hide nothing.
struct Alias {
    mount: std::path::PathBuf,
    real: std::path::PathBuf,
}

/// Record `mount` as an [`Alias`] when it is not the real location itself.
fn note_alias(aliases: &mut Vec<Alias>, mount: &str) {
    let real = real_path(Path::new(mount));
    if real != Path::new(mount) {
        aliases.push(Alias {
            mount: Path::new(mount).to_path_buf(),
            real,
        });
    }
}

/// Every place the denied paths must be masked: each one's real location,
/// and its name under every alias that shows it. An alias that lies inside a
/// denied directory is masked whole. Order is kept; a repeat is dropped.
fn deny_mount_points(denies: &[String], aliases: &[Alias]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut add = |path: String| {
        if !out.contains(&path) {
            out.push(path);
        }
    };
    for deny in denies {
        let real = physical(deny);
        add(real.clone());
        let real = Path::new(&real);
        for alias in aliases {
            let shown = match real.strip_prefix(&alias.real) {
                Ok(rest) if rest.as_os_str().is_empty() => alias.mount.clone(),
                Ok(rest) => alias.mount.join(rest),
                Err(_) if alias.real.starts_with(real) => alias.mount.clone(),
                Err(_) => continue,
            };
            add(shown.to_string_lossy().into_owned());
        }
    }
    out
}

/// Detect the installed bwrap version by running `<bwrap> --version`.
/// Returns `None` if the binary cannot run or the version cannot be parsed.
///
/// This probe runs *outside* the sandbox, so callers must hand it a path
/// from [`find_pre_sandbox_executable`], never a bare name looked up on PATH.
pub fn detect_bwrap_version(bwrap: &Path) -> Option<BwrapVersion> {
    let output = std::process::Command::new(bwrap)
        .arg("--version")
        .output()
        .ok()?;
    parse_bwrap_version(&String::from_utf8_lossy(&output.stdout))
}

/// Locate `name` on PATH for a launch that happens *before* the sandbox
/// exists (the sandbox helper itself, and its version probe).
///
/// Running the helper is the one spawn the policy cannot confine, so the
/// binary must not be something a sandboxed tool could have planted:
///
/// - relative PATH entries (`.`, `node_modules/.bin`) resolve against the
///   tool's working directory and are skipped;
/// - a candidate whose real path sits under any `fs_write` grant or under
///   `tool_dir` is rejected, since a tool can replace it;
/// - on Unix, a candidate that is group- or world-writable, or whose parent
///   directory is world-writable, is rejected — defense in depth against a
///   sloppy install; a non-executable file is passed over.
///
/// The first acceptable candidate in PATH order wins. Returns `None` when
/// nothing on PATH passes, which callers treat as "not installed".
pub fn find_pre_sandbox_executable(
    name: &str,
    policy: &SandboxPolicy,
    tool_dir: &Path,
) -> Option<std::path::PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let mut writable_roots: Vec<std::path::PathBuf> = policy
        .fs_write
        .iter()
        .map(|p| canonical_or_self(Path::new(p)))
        .collect();
    writable_roots.push(canonical_or_self(tool_dir));

    for dir in std::env::split_paths(&path_var) {
        if !dir.is_absolute() {
            tracing::debug!(dir = %dir.display(), "skipping relative PATH entry for {name}");
            continue;
        }
        let candidate = dir.join(name);
        let Ok(real) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        let Ok(meta) = std::fs::metadata(&real) else {
            continue;
        };
        if !meta.is_file() || !is_executable(&meta) {
            continue;
        }
        if let Some(root) = writable_roots.iter().find(|r| real.starts_with(r)) {
            tracing::warn!(
                candidate = %real.display(),
                root = %root.display(),
                "ignoring {name} under a sandbox-writable path"
            );
            continue;
        }
        if loosely_writable(&real, &meta) {
            tracing::warn!(
                candidate = %real.display(),
                "ignoring {name}: binary or its directory is group/world-writable"
            );
            continue;
        }
        return Some(real);
    }
    None
}

fn canonical_or_self(path: &Path) -> std::path::PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// True when `file` grants write to group or others, or its parent
/// directory grants write to others.
///
/// The directory test is deliberately narrower than the file test: Debian
/// policy ships `/usr/local/bin` as `2775 root:staff`, so a group-writable
/// parent is an ordinary place for a from-source `bwrap` to live, and
/// rejecting it would silently drop the sandbox on those hosts. World-writable
/// is never ordinary for a binary's directory.
#[cfg(unix)]
fn loosely_writable(file: &Path, meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    const GROUP_OR_OTHER_WRITE: u32 = 0o022;
    const OTHER_WRITE: u32 = 0o002;
    if meta.permissions().mode() & GROUP_OR_OTHER_WRITE != 0 {
        return true;
    }
    file.parent()
        .and_then(|dir| std::fs::metadata(dir).ok())
        .is_some_and(|m| m.permissions().mode() & OTHER_WRITE != 0)
}

#[cfg(not(unix))]
fn loosely_writable(_file: &Path, _meta: &std::fs::Metadata) -> bool {
    false
}

/// True when the current user may execute `meta`'s file. A non-executable
/// stray on PATH must be passed over, not selected and then fail at spawn.
#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    true
}

/// Parse a bwrap version string like "bubblewrap 0.4.1" or "0.6.2".
pub fn parse_bwrap_version(output: &str) -> Option<BwrapVersion> {
    let version_str = output.trim().rsplit(' ').next()?;
    let mut parts = version_str.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
    Some(BwrapVersion {
        major,
        minor,
        patch,
    })
}

/// Build bwrap (Bubblewrap) argument list for Linux sandboxing.
///
/// `bwrap` is the helper binary that will run the result; its version gates
/// the hardening flags. Resolve it with [`find_pre_sandbox_executable`].
pub fn build_bwrap_args(policy: &SandboxPolicy, tool_dir: &Path, bwrap: &Path) -> Vec<String> {
    build_bwrap_args_versioned(policy, tool_dir, detect_bwrap_version(bwrap).as_ref())
}

fn push_bind(args: &mut Vec<String>, flag: &str, path: &str) {
    args.extend([flag.to_string(), path.to_string(), path.to_string()]);
}

/// [`push_bind`] that drops the entry when the source path is absent.
///
/// bwrap exits non-zero on a missing bind source ("Can't find source path …")
/// and runs nothing, so an allow-list entry for a path that happens not to
/// exist would fail the *entire* sandboxed invocation rather than simply
/// granting nothing. Skipping is safe by construction: these are allow rules,
/// so omitting one only ever narrows access. Deny rules use [`hide_path`],
/// which has its own missing-path handling.
fn push_bind_if_exists(args: &mut Vec<String>, flag: &str, path: &str) {
    if Path::new(path).exists() {
        push_bind(args, flag, path);
    } else {
        tracing::debug!(
            path,
            flag,
            "sandbox: skipping bind for a path that does not exist"
        );
    }
}

/// [`push_bind`] for a write grant, materializing the directory when absent.
///
/// Silently skipping a write grant is worse than either alternative: the path
/// often still *exists* inside the namespace — under `--tmpfs /tmp`, or beneath a
/// broader bind — so the tool creates it, writes its output, exits 0, and
/// everything it produced dies with the namespace. We would report success for
/// work that never landed on the host. Creating the directory keeps the grant
/// real; if that fails we warn and drop the entry rather than let bwrap refuse
/// the entire invocation over one stale config line.
///
/// Returns whether the grant was bound.
fn push_write_bind(args: &mut Vec<String>, path: &str) -> bool {
    let p = Path::new(path);
    if !p.exists() {
        if let Err(e) = std::fs::create_dir_all(p) {
            tracing::warn!(
                path,
                error = %e,
                "sandbox: dropping write grant — path is absent and could not be created; \
                 writes there will not persist"
            );
            return false;
        }
    }
    push_bind(args, "--bind", path);
    true
}

/// The directories to pin so that no mask can be moved out from under its
/// name: every directory that lies strictly between a write grant and a mask
/// below it.
///
/// A mask sits on one path. Inside a write grant the command can rename any
/// directory that is not itself a mount point, so with the grant on `~` and a
/// mask on `~/.config/gh`, `mv ~/.config ~/c2` succeeds on the host. The
/// mask stays with the moved directory for that run, but the next run looks
/// for `~/.config/gh`, finds nothing to hide, and `~/c2/gh` is plain content
/// of the grant. A directory that is a mount point cannot be renamed
/// (`EBUSY`), and a mask already is one; binding each directory in between
/// onto itself makes the whole chain immovable. This is what the Seatbelt
/// backend's rename guards do on macOS.
///
/// `masks` are mount points as the masks use them (real locations and alias
/// names), so a pin is found under whichever name the grant has inside the
/// sandbox. A mask on a path that is absent is not emitted and pins nothing.
/// A directory at or below a `deny_write` mount point is read-only there
/// and needs no pin.
///
/// The result is ordered parents first. A bind covers what was mounted below
/// it, so a pin must come after the pins above it; for the same reason the
/// caller emits every pin after the write grants and before the first mask.
///
/// The cost: a pinned directory is its own mount, so the command cannot
/// rename or remove that directory, and a `rename(2)` of a file across its
/// edge fails with `EXDEV` (`mv` falls back to a copy).
fn rename_pins(write_binds: &[String], masks: &[&String], deny_write: &[String]) -> Vec<String> {
    let mut pins: Vec<&Path> = Vec::new();
    for mask in masks {
        let mask = Path::new(mask.as_str());
        if mounted_kind(mask).is_err_and(|e| path_is_absent(&e)) {
            continue;
        }
        for grant in write_binds {
            let grant = Path::new(grant);
            if mask == grant || !mask.starts_with(grant) {
                continue;
            }
            for dir in mask.ancestors().skip(1) {
                if dir == grant {
                    break;
                }
                let read_only = deny_write.iter().any(|d| dir.starts_with(d));
                // Only a real directory can be a bind destination: bwrap
                // refuses a link, and nothing else lies above a mask.
                let is_dir = std::fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir());
                if !read_only && is_dir && !pins.contains(&dir) {
                    pins.push(dir);
                }
            }
        }
    }
    pins.sort_by_key(|dir| (dir.components().count(), dir.to_path_buf()));
    pins.iter()
        .filter_map(|dir| dir.to_str().map(str::to_string))
        .collect()
}

/// Make `path` unreadable inside the sandbox by overlaying it: an empty tmpfs
/// for directories, a read-only bind of `/dev/null` for regular files. Skips
/// non-existent paths — bwrap errors on a mount target that doesn't exist.
///
/// Any other inspection failure (an unsearchable parent, a symlink loop) keeps
/// the deny: the path may well exist, so it is masked with a tmpfs. bwrap then
/// either hides it or refuses the whole spawn — both are closed outcomes,
/// whereas dropping the entry would silently expose what the policy denied.
fn hide_path(args: &mut Vec<String>, path: &str) {
    let p = Path::new(path);
    match mounted_kind(p) {
        Ok(meta) if meta.is_dir() => {
            args.extend(["--tmpfs".to_string(), path.to_string()]);
        }
        Ok(_) => {
            // Regular file: shadow it with /dev/null (unreadable content)
            // rather than a tmpfs, which cannot mount over a file.
            args.extend([
                "--ro-bind".to_string(),
                "/dev/null".to_string(),
                path.to_string(),
            ]);
        }
        Err(e) if path_is_absent(&e) => {
            // Path doesn't exist — nothing to hide, and mounting over a missing
            // target would make bwrap fail the whole spawn.
        }
        Err(e) => {
            tracing::warn!(
                path,
                error = %e,
                "sandbox: could not inspect a denied path; masking it with a tmpfs \
                 (bwrap refuses the spawn if the target turns out to be a file)"
            );
            args.extend(["--tmpfs".to_string(), path.to_string()]);
        }
    }
}

/// What sits at `path` inside the sandbox, for choosing the mask.
///
/// A mask path is a real location or an [`Alias`] of one. An alias can end
/// in a link — a grant spelled as a link that no bind shows — and there
/// bwrap has made a directory or file of that name with the target's content
/// on it. So a link is read through to its target. A link to nothing reports
/// the path as absent: there is no content to mask.
fn mounted_kind(path: &Path) -> std::io::Result<std::fs::Metadata> {
    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        std::fs::metadata(path)
    } else {
        Ok(meta)
    }
}

/// True when a metadata error means the path (or a component of it) does not
/// exist, as opposed to existing but being uninspectable.
fn path_is_absent(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// Shadow every unix socket at `path`, or directly inside it, with `/dev/null`.
///
/// A read-only bind does not stop `connect(2)`: Linux checks the read-only
/// mount flag only for regular files, directories and symlinks, never sockets.
/// So `--ro-bind ~/.borg` still lets a sandboxed child connect to
/// `~/.borg/borgd.sock` and drive the daemon as the user. Binding `/dev/null`
/// over the socket inode leaves nothing to connect to. A tmpfs over the whole
/// directory would also work but would hide the tool dir under
/// `~/.borg/tools`, which the sandbox needs.
///
/// Only the top level is scanned: borgd's sockets live there, and a recursive
/// walk of `~/.borg` on every spawn would cost more than it protects.
#[cfg(unix)]
fn hide_sockets(args: &mut Vec<String>, path: &str) {
    use std::os::unix::fs::FileTypeExt;
    let p = Path::new(path);
    let meta = match mounted_kind(p) {
        Ok(meta) => meta,
        Err(e) if path_is_absent(&e) => return,
        Err(e) => {
            // Fail closed, as for an unlistable directory below: a socket we
            // cannot see may still be live.
            tracing::warn!(
                path,
                error = %e,
                "sandbox: could not inspect a write-denied path; masking it with a tmpfs \
                 (bwrap refuses the spawn if the target turns out to be a file)"
            );
            args.extend(["--tmpfs".to_string(), path.to_string()]);
            return;
        }
    };
    if meta.file_type().is_socket() {
        hide_path(args, path);
        return;
    }
    if !meta.is_dir() {
        return;
    }
    let entries = match std::fs::read_dir(p) {
        Ok(entries) => entries,
        Err(e) => {
            // Fail closed: sockets we cannot enumerate may still be live, so
            // hide the whole directory instead.
            tracing::warn!(
                path,
                error = %e,
                "sandbox: could not list a write-denied dir; masking it with a tmpfs"
            );
            args.extend(["--tmpfs".to_string(), path.to_string()]);
            return;
        }
    };
    let mut sockets = Vec::new();
    for entry in entries.flatten() {
        if entry.file_type().is_ok_and(|t| t.is_socket()) {
            let socket = entry.path();
            let Some(socket) = socket.to_str() else {
                // bwrap's arguments are strings here: a name that is not
                // UTF-8 would be spelled lossily, name nothing, and leave the
                // socket reachable. Hide the whole directory instead.
                tracing::warn!(
                    path,
                    "sandbox: a socket in a write-denied dir has a non-UTF-8 name; \
                     masking the dir with a tmpfs"
                );
                args.extend(["--tmpfs".to_string(), path.to_string()]);
                return;
            };
            sockets.push(socket.to_string());
        }
    }
    for socket in sockets {
        hide_path(args, &socket);
    }
}

#[cfg(not(unix))]
fn hide_sockets(_args: &mut Vec<String>, _path: &str) {}

/// Bind the write-denied directory `dir` as a view that holds only what may
/// be read: an empty tmpfs, each child that no `deny_read` entry names bound
/// back read-only, and the whole made read-only. Returns `false`, having
/// emitted nothing, when a plain read-only bind is the right tool: `dir` has
/// no read-denied child, is not a directory that can be listed, or bwrap is
/// too old for `--ro-bind-try`.
///
/// Masking a denied child in place fails for a file that comes and goes.
/// SQLite removes `borg.db-wal` when the last connection closes; if that
/// happens between the check here and bwrap's mount, bwrap cannot make a
/// mount point in the read-only parent and refuses the whole command. And a
/// mask sits on one file: the next WAL is a new one, with none. A view built
/// from what is allowed has neither fault. A denied name is absent whenever
/// it appears, and a child that vanishes is skipped by `--ro-bind-try`.
///
/// Sockets are left out, which is what [`hide_sockets`] is for. A symlink is
/// made again as a link, never bound: bwrap binds what a source points at,
/// so a link into a denied child would put that child's content back.
#[cfg(unix)]
fn bind_view_without_denied(
    args: &mut Vec<String>,
    dir: &str,
    deny_read: &[String],
    version: Option<&BwrapVersion>,
) -> bool {
    let denied = |child: &str| deny_read.iter().any(|d| Path::new(d) == Path::new(child));
    let has_denied_child = deny_read
        .iter()
        .any(|d| Path::new(d).parent() == Some(Path::new(dir)));
    if !has_denied_child || !version.is_none_or(BwrapVersion::supports_bind_try) {
        return false;
    }
    if !mounted_kind(Path::new(dir)).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut names: Vec<(String, std::fs::FileType)> = entries
        .flatten()
        .filter_map(|entry| {
            Some((
                entry.file_name().into_string().ok()?,
                entry.file_type().ok()?,
            ))
        })
        .collect();
    names.sort_by(|a, b| a.0.cmp(&b.0));

    args.extend(["--tmpfs".to_string(), dir.to_string()]);
    for (name, kind) in names {
        let child = format!("{}/{name}", dir.trim_end_matches('/'));
        if denied(&child) {
            continue;
        }
        if kind.is_dir() || kind.is_file() {
            push_bind(args, "--ro-bind-try", &child);
        } else if kind.is_symlink() {
            if let Some(target) = std::fs::read_link(&child)
                .ok()
                .and_then(|target| target.to_str().map(str::to_string))
            {
                args.extend(["--symlink".to_string(), target, child]);
            }
        }
    }
    args.extend(["--remount-ro".to_string(), dir.to_string()]);
    true
}

#[cfg(not(unix))]
fn bind_view_without_denied(
    _args: &mut Vec<String>,
    _dir: &str,
    _deny_read: &[String],
    _version: Option<&BwrapVersion>,
) -> bool {
    false
}

/// Build bwrap args with an explicit version for testability.
pub fn build_bwrap_args_versioned(
    policy: &SandboxPolicy,
    tool_dir: &Path,
    version: Option<&BwrapVersion>,
) -> Vec<String> {
    build_bwrap_args_probed(policy, tool_dir, version, HostProbe::detect())
}

/// [`build_bwrap_args_versioned`] with the host facts supplied by the caller.
pub fn build_bwrap_args_probed(
    policy: &SandboxPolicy,
    tool_dir: &Path,
    version: Option<&BwrapVersion>,
    host: HostProbe,
) -> Vec<String> {
    let mut args = Vec::new();

    // Deny entries by their real location, for the write-grant test below.
    // The full set of masks, with the aliases, is made after the grants.
    let denied_write: Vec<String> = policy.deny_write.iter().map(|p| physical(p)).collect();

    // Every directory tree a bind puts in the sandbox, by real location.
    let tool_dir = tool_dir.to_string_lossy();
    let roots: Vec<std::path::PathBuf> = SYSTEM_RO_BINDS
        .iter()
        .copied()
        .chain([tool_dir.as_ref()])
        .chain(policy.fs_read.iter().map(String::as_str))
        .chain(policy.fs_write.iter().map(String::as_str))
        .chain(denied_write.iter().map(String::as_str))
        .map(|p| real_path(Path::new(p)))
        .collect();
    let mut aliases: Vec<Alias> = Vec::new();

    for path in SYSTEM_RO_BINDS {
        let mount = grant_mount_point(path, &roots);
        note_alias(&mut aliases, &mount);
        push_bind_if_exists(&mut args, "--ro-bind", &mount);
    }

    for mount in SYSTEM_TMPFS_MOUNTS {
        args.extend(["--tmpfs".to_string(), (*mount).to_string()]);
    }
    args.extend(["--proc".to_string(), "/proc".to_string()]);
    args.extend(["--dev".to_string(), "/dev".to_string()]);
    // `--dev` overlays a minimal device tree, which also hides `/dev/shm`.
    // Give the sandbox its own tmpfs there so POSIX shared memory keeps
    // working — Python's `multiprocessing` and anything using `/dev/shm` for
    // scratch space break without it. A *private* tmpfs, never a bind of the
    // host's `/dev/shm`: that directory is world-writable and host-visible, so
    // binding it would hand every sandboxed tool a writable channel outside
    // every `fs_write`/`deny_write` rule, plus read access to other processes'
    // shared-memory segments.
    args.extend(["--tmpfs".to_string(), "/dev/shm".to_string()]);

    // After the system tmpfs mounts: a later mount covers an earlier one, so a
    // tool dir under `/tmp` bound before `--tmpfs /tmp` would be hidden.
    let mount = grant_mount_point(&tool_dir, &roots);
    note_alias(&mut aliases, &mount);
    push_bind_if_exists(&mut args, "--ro-bind", &mount);

    for path in &policy.fs_read {
        let mount = grant_mount_point(path, &roots);
        note_alias(&mut aliases, &mount);
        push_bind_if_exists(&mut args, "--ro-bind", &mount);
    }

    let mut write_binds: Vec<String> = Vec::new();
    for path in &policy.fs_write {
        // Component-wise, not string, prefix: a deny of `/home/u/.borg` must
        // not swallow a sibling grant like `/home/u/.borg-tools`. By the
        // name as spelled and by real location: a link into the denied
        // directory is caught, and so is a link inside it that leads out.
        let real = real_path(Path::new(path));
        let denied = policy
            .deny_write
            .iter()
            .any(|d| Path::new(path).starts_with(d))
            || denied_write.iter().any(|d| real.starts_with(d));
        if !denied {
            let mount = grant_mount_point(path, &roots);
            note_alias(&mut aliases, &mount);
            if push_write_bind(&mut args, &mount) {
                write_binds.push(mount);
            }
        }
    }

    // A write-denied directory is shown read-only, so it is in the sandbox
    // as a grant is: under its spelled name too, when no bind shows the link
    // that name goes through.
    for path in &policy.deny_write {
        note_alias(&mut aliases, &grant_mount_point(path, &roots));
    }

    // Each deny at its real location and under every alias of it, so a mask
    // holds whichever name a grant gave the content inside the sandbox.
    let deny_read = deny_mount_points(&policy.deny_read, &aliases);
    let deny_write = deny_mount_points(&policy.deny_write, &aliases);
    // The well-known sensitive home directories, masked below whether or
    // not the policy names them.
    let sensitive: Vec<String> = dirs::home_dir().map_or_else(Vec::new, |home| {
        let paths: Vec<String> = crate::constants::SENSITIVE_HOME_PATHS
            .iter()
            .map(|sensitive| format!("{}/{sensitive}", home.to_string_lossy()))
            .collect();
        deny_mount_points(&paths, &aliases)
    });

    // Pin the directories between each write grant and each mask below it.
    // After every grant bind, which would cover a pin; before every mask,
    // which a pin would cover.
    let masks: Vec<&String> = deny_read
        .iter()
        .chain(&deny_write)
        .chain(&sensitive)
        .collect();
    for pin in rename_pins(&write_binds, &masks, &deny_write) {
        push_bind(&mut args, "--bind", &pin);
    }

    // A write-denied directory with read-denied children (the data dir) is
    // bound as a view without them; any other is bound read-only as it is.
    let mut views: Vec<&str> = Vec::new();
    for path in &deny_write {
        if bind_view_without_denied(&mut args, path, &deny_read, version) {
            views.push(path);
        } else {
            push_bind_if_exists(&mut args, "--ro-bind", path);
        }
    }
    let in_a_view = |path: &str| {
        views
            .iter()
            .any(|view| Path::new(path).parent() == Some(Path::new(view)))
    };

    // After every bind that could expose them, so these overlays win. A view
    // holds no socket to hide.
    for path in &deny_write {
        if !views.contains(&path.as_str()) {
            hide_sockets(&mut args, path);
        }
    }

    // Deny reads. Emitted AFTER the fs_read `--ro-bind`s so these overlays win
    // when a deny_read path sits under a broadly-bound read root (e.g. the
    // `trusted` profile binds `/`). Directories are hidden with an empty tmpfs;
    // regular files are shadowed by a read-only bind of /dev/null. A child a
    // view left out is not there to hide.
    for path in &deny_read {
        if !in_a_view(path) {
            hide_path(&mut args, path);
        }
    }

    // Defense-in-depth backstop: hide the well-known sensitive home directories
    // even if they were not explicitly in deny_read, matching the Seatbelt
    // backend's SENSITIVE_HOME_PATHS behavior.
    for path in &sensitive {
        hide_path(&mut args, path);
    }

    // WSL interop: the sockets under `/run/WSL` let a process start Windows
    // executables, which run outside this sandbox entirely. Mask them whenever
    // a bind makes them visible.
    if host.wsl_interop_dir && bind_covers(policy, WSL_INTEROP_DIR) {
        args.extend(["--tmpfs".to_string(), WSL_INTEROP_DIR.to_string()]);
    }

    // WSLg duplicate root: when `/mnt/wslg/distro` is `/` again, a bind of `/`
    // shows every masked path a second time under it. Replace it with an
    // empty, read-only, mode-000 tmpfs. Last among the filesystem args so no
    // later bind can land inside it.
    if host.wslg_duplicate_root && bind_covers(policy, WSLG_DISTRO_DIR) {
        if version.is_none_or(BwrapVersion::supports_perms) {
            args.extend(["--perms".to_string(), "000".to_string()]);
        }
        args.extend([
            "--tmpfs".to_string(),
            WSLG_DISTRO_DIR.to_string(),
            "--remount-ro".to_string(),
            WSLG_DISTRO_DIR.to_string(),
        ]);
    }

    // Seal what bwrap made itself. With no bind of `/`, the root is a tmpfs
    // of bwrap's own, and so is the `--dev` tree: both writable. A command
    // could then write to a path no grant names, exit 0, and lose the output
    // with the namespace. Read-only, the write fails where it is made.
    //
    // `--remount-ro` changes that one mount and nothing mounted below it, so
    // the write grants, `/tmp`, `/dev/shm` and the device nodes stay writable.
    // After every other filesystem arg: bwrap can no longer make a mount
    // point in a sealed directory.
    let binds = |target: &str| {
        policy
            .fs_read
            .iter()
            .chain(&policy.fs_write)
            .any(|p| real_path(Path::new(p)) == Path::new(target))
    };
    if !binds("/") {
        if !binds("/dev") {
            args.extend(["--remount-ro".to_string(), "/dev".to_string()]);
        }
        args.extend(["--remount-ro".to_string(), "/".to_string()]);
    }

    if !policy.network {
        args.push("--unshare-net".to_string());
    }

    args.push("--unshare-pid".to_string());

    // A private IPC namespace. Without it the sandboxed child shares the host's
    // System V IPC and POSIX message queues, which are a filesystem-independent
    // channel: two sandboxed tools — or a sandboxed tool and an unsandboxed
    // process on the host — can pass data through a shared memory segment that
    // no bind mount, `deny_read`, or `--unshare-net` rule covers. Nothing borg
    // runs in a sandbox needs host IPC.
    //
    // Unlike `--die-with-parent` and `--cap-drop` this needs no version gate:
    // `--unshare-ipc` has been present since bwrap's first release, which is
    // older than the `BwrapVersion` floor the other two check against.
    args.push("--unshare-ipc".to_string());

    // Deliberately NOT `--as-pid-1`. That flag reads like "make bwrap PID 1",
    // but bwrap's own help spells it "Do not install a reaper process": with
    // `--unshare-pid` bwrap ALREADY becomes PID 1 and reaps orphaned
    // descendants, and `--as-pid-1` gives that up by running the sandboxed
    // command as PID 1 instead. That would both strand zombies for the
    // sandbox's lifetime and make the command immune to a plain SIGTERM, since
    // PID 1 has no default signal dispositions — so the timeout path could no
    // longer stop it.

    let supports_die = version.is_none_or(BwrapVersion::supports_die_with_parent);
    if supports_die {
        args.push("--die-with-parent".to_string());
    }

    // Surrender every Linux capability before the command runs. A sandboxed
    // process needs none of them, and dropping the bounding set closes the
    // gap where a setuid or file-capability binary reachable through a bind
    // regains privilege inside the namespace — CAP_SYS_ADMIN there would let
    // it remount the very `--ro-bind`s and tmpfs overlays that enforce
    // `deny_read`/`deny_write`. Emitted last so it stays adjacent to the
    // command bwrap execs.
    let supports_cap_drop = version.is_none_or(BwrapVersion::supports_cap_drop);
    if supports_cap_drop {
        args.extend(["--cap-drop".to_string(), "ALL".to_string()]);
    }

    args
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_TOOL_DIR: &str = "/tmp/tool";

    fn default_policy() -> SandboxPolicy {
        SandboxPolicy::default()
    }

    /// A helper path that does not exist: the version probe yields `None`,
    /// which is the "unknown version" branch these tests have always run.
    const NO_BWRAP: &str = "/nonexistent/bwrap";

    /// Name of the fake helper in the lookup test. Not `bwrap`: the test
    /// *prepends* its directories to the real PATH (other tests spawn
    /// `sleep` and `sh` concurrently, so PATH can never be replaced), and a
    /// host with a real `bwrap` further down would otherwise satisfy the
    /// "nothing acceptable" case.
    #[cfg(unix)]
    const FAKE_HELPER: &str = "borg-test-sandbox-helper";

    #[cfg(unix)]
    fn write_fake_helper(dir: &Path, mode: u32) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let fake = dir.join(FAKE_HELPER);
        std::fs::write(&fake, "#!/bin/sh\necho 'bubblewrap 0.7.3'\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(mode)).unwrap();
        fake
    }

    /// Run `f` with `dirs` prepended to PATH, restoring PATH afterwards.
    #[cfg(unix)]
    fn with_path_prefix<T>(dirs: &[std::path::PathBuf], f: impl FnOnce() -> T) -> T {
        let _env = crate::test_support::env_lock();
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let mut entries: Vec<std::path::PathBuf> = dirs.to_vec();
        entries.extend(std::env::split_paths(&old_path));
        let prefixed = std::env::join_paths(entries).unwrap();
        // SAFETY: prepend-only PATH change, restored below; every other lookup
        // in the test binary still resolves through the untouched tail.
        unsafe {
            std::env::set_var("PATH", &prefixed);
        }
        let out = f();
        // SAFETY: restore before any assertion so a failure cannot leak it.
        unsafe {
            std::env::set_var("PATH", &old_path);
        }
        out
    }

    /// Spec: detection actually runs the resolved `bwrap` binary and parses
    /// its `--version` output — it must not be hardwired to `None` (which
    /// would silently disable every version-gated hardening flag).
    #[cfg(unix)]
    #[test]
    fn detect_bwrap_version_reads_the_resolved_binary() {
        let dir = tempfile::tempdir().unwrap();
        let fake = write_fake_helper(dir.path(), 0o755);
        assert_eq!(
            detect_bwrap_version(&fake),
            Some(BwrapVersion {
                major: 0,
                minor: 7,
                patch: 3
            })
        );
        assert_eq!(detect_bwrap_version(Path::new(NO_BWRAP)), None);
    }

    /// Spec: the pre-sandbox helper lookup must never pick a binary a
    /// sandboxed tool could have planted. Relative PATH entries, candidates
    /// under an `fs_write` grant or the tool dir, and loosely-permissioned
    /// files are all passed over in favour of the first clean candidate —
    /// even when the clean one sits *later* in PATH.
    #[cfg(unix)]
    #[test]
    fn pre_sandbox_lookup_rejects_plantable_candidates() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let mk = |name: &str| {
            let d = root.path().join(name);
            std::fs::create_dir_all(&d).unwrap();
            d
        };
        let writable_grant = mk("grant/bin");
        let tool_dir = mk("tool");
        let loose_dir = mk("loose");
        let world_writable_dir = mk("world");
        let staff_dir = mk("staff");
        let noexec_dir = mk("noexec");
        let clean_dir = mk("clean");
        let relative = "relative-bin";
        std::fs::create_dir_all(root.path().join(relative)).unwrap();

        let planted_in_grant = write_fake_helper(&writable_grant, 0o755);
        let planted_in_tool = write_fake_helper(&tool_dir, 0o755);
        let _loose = write_fake_helper(&loose_dir, 0o777);
        let _in_world_writable = write_fake_helper(&world_writable_dir, 0o755);
        std::fs::set_permissions(&world_writable_dir, std::fs::Permissions::from_mode(0o777))
            .unwrap();
        let _not_executable = write_fake_helper(&noexec_dir, 0o644);
        // Debian's `/usr/local/bin` shape: group-writable directory, clean file.
        let in_staff = write_fake_helper(&staff_dir, 0o755);
        std::fs::set_permissions(&staff_dir, std::fs::Permissions::from_mode(0o2775)).unwrap();
        let clean = write_fake_helper(&clean_dir, 0o755);
        std::fs::set_permissions(&clean_dir, std::fs::Permissions::from_mode(0o755)).unwrap();

        let policy = SandboxPolicy {
            fs_write: vec![root.path().join("grant").to_string_lossy().into_owned()],
            ..SandboxPolicy::default()
        };

        let bad_dirs = [
            Path::new(relative).to_path_buf(),
            writable_grant.clone(),
            tool_dir.clone(),
            loose_dir.clone(),
            world_writable_dir.clone(),
            noexec_dir.clone(),
        ];
        let mut all_dirs = bad_dirs.to_vec();
        all_dirs.push(clean_dir.clone());
        let found = with_path_prefix(&all_dirs, || {
            find_pre_sandbox_executable(FAKE_HELPER, &policy, &tool_dir)
        });
        let none = with_path_prefix(&bad_dirs, || {
            find_pre_sandbox_executable(FAKE_HELPER, &policy, &tool_dir)
        });
        let mut with_staff = bad_dirs.to_vec();
        with_staff.push(staff_dir.clone());
        let staff_found = with_path_prefix(&with_staff, || {
            find_pre_sandbox_executable(FAKE_HELPER, &policy, &tool_dir)
        });
        assert_eq!(
            staff_found,
            Some(std::fs::canonicalize(&in_staff).unwrap()),
            "a group-writable (root:staff) directory must stay acceptable"
        );

        let found = found.expect("the clean candidate must be accepted");
        assert_eq!(found, std::fs::canonicalize(&clean).unwrap());
        assert_ne!(found, std::fs::canonicalize(&planted_in_grant).unwrap());
        assert_ne!(found, std::fs::canonicalize(&planted_in_tool).unwrap());
        assert_eq!(
            none, None,
            "no acceptable candidate must read as not installed"
        );
    }

    #[test]
    fn includes_tool_dir_ro_bind() {
        // The tool dir must exist on disk: bwrap rejects a bind whose source is
        // missing, so `build_bwrap_args` only emits binds for real paths.
        let tmp = tempfile::tempdir().unwrap();
        let tool_dir = tmp.path().join("tools/my-tool");
        std::fs::create_dir_all(&tool_dir).unwrap();
        let tool_dir_str = tool_dir.to_string_lossy().into_owned();
        let args = build_bwrap_args(&default_policy(), &tool_dir, Path::new(NO_BWRAP));
        assert!(args
            .windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == tool_dir_str && w[2] == tool_dir_str));
    }

    #[test]
    fn network_isolated_by_default() {
        let args = build_bwrap_args(
            &default_policy(),
            Path::new(TEST_TOOL_DIR),
            Path::new(NO_BWRAP),
        );
        assert!(args.contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn deny_read_dir_is_tmpfs_and_file_is_dev_null() {
        // M1: bwrap must actually enforce deny_read — a directory is hidden
        // with an empty tmpfs, a regular file is shadowed by /dev/null.
        let tmp = tempfile::tempdir().unwrap();
        // Deny entries are mounted by real location; the temp dir is under a
        // symlink on some hosts.
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let dir = root.join("secretdir");
        std::fs::create_dir(&dir).unwrap();
        let file = root.join("secret.db");
        std::fs::write(&file, b"secret").unwrap();

        let policy = SandboxPolicy {
            fs_read: vec![root.to_string_lossy().into_owned()],
            deny_read: vec![
                dir.to_string_lossy().into_owned(),
                file.to_string_lossy().into_owned(),
            ],
            ..SandboxPolicy::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));

        let dir_s = dir.to_string_lossy().into_owned();
        assert!(
            args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == dir_s),
            "deny_read directory must be tmpfs-hidden: {args:?}"
        );
        let file_s = file.to_string_lossy().into_owned();
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == file_s),
            "deny_read file must be shadowed by /dev/null: {args:?}"
        );
        // The overlay must come AFTER the broad read bind so it wins.
        let read_bind_idx = args.iter().position(|a| a == &root.to_string_lossy());
        let tmpfs_idx = args.iter().position(|a| a == &dir_s);
        assert!(
            read_bind_idx < tmpfs_idx,
            "hide must be emitted after fs_read bind"
        );
    }

    #[cfg(unix)]
    #[test]
    fn uninspectable_deny_read_path_is_masked_rather_than_dropped() {
        use std::os::unix::fs::PermissionsExt;
        // A deny_read entry under a directory we cannot search cannot be
        // stat'ed. That is not "absent": dropping the overlay would expose the
        // file to the sandbox. The deny must survive as a tmpfs mask.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        let secret = dir.join("secret.db");
        std::fs::write(&secret, b"secret").unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::symlink_metadata(&secret).is_ok() {
            // Running as root: permissions do not stop the lookup.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let secret_s = secret.to_string_lossy().into_owned();
        let mut args = Vec::new();
        hide_path(&mut args, &secret_s);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(args, vec!["--tmpfs".to_string(), secret_s]);
    }

    #[test]
    fn absent_deny_read_path_is_still_skipped() {
        // bwrap refuses a mount over a missing target, so a deny for a path
        // that does not exist must stay a no-op — both for a missing
        // component (ENOENT) and for a path routed through a regular file
        // (ENOTDIR), which is equally absent.
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope").join("secret.db");
        let mut args = Vec::new();
        hide_path(&mut args, &missing.to_string_lossy());
        assert!(args.is_empty(), "{args:?}");

        let file = tmp.path().join("file.txt");
        std::fs::write(&file, b"x").unwrap();
        let through_file = file.join("child");
        let mut args = Vec::new();
        hide_path(&mut args, &through_file.to_string_lossy());
        assert!(args.is_empty(), "ENOTDIR must be a skip: {args:?}");
    }

    #[cfg(unix)]
    #[test]
    fn uninspectable_write_denied_path_is_masked_rather_than_dropped() {
        use std::os::unix::fs::PermissionsExt;
        // Same fail-closed rule for the socket overlay: a write-denied path we
        // cannot stat may hold a live socket, so it is masked whole.
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        let inner = dir.join("sockets");
        std::fs::create_dir(&inner).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::symlink_metadata(&inner).is_ok() {
            // Running as root: permissions do not stop the lookup.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let inner_s = inner.to_string_lossy().into_owned();
        let mut args = Vec::new();
        hide_sockets(&mut args, &inner_s);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(args, vec!["--tmpfs".to_string(), inner_s]);
    }

    #[test]
    fn network_allowed_when_policy_permits() {
        let policy = SandboxPolicy {
            network: true,
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        assert!(!args.contains(&"--unshare-net".to_string()));
    }

    #[test]
    fn additional_fs_read_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let input = tmp.path().join("input");
        std::fs::create_dir_all(&input).unwrap();
        let input_str = input.to_string_lossy().into_owned();
        let policy = SandboxPolicy {
            fs_read: vec![input_str.clone()],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, tmp.path(), Path::new(NO_BWRAP));
        assert!(args
            .windows(3)
            .any(|w| w[0] == "--ro-bind" && w[1] == input_str));
    }

    #[test]
    fn additional_fs_write_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("output");
        std::fs::create_dir_all(&output).unwrap();
        let output_str = output.to_string_lossy().into_owned();
        let policy = SandboxPolicy {
            fs_write: vec![output_str.clone()],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, tmp.path(), Path::new(NO_BWRAP));
        assert!(args
            .windows(3)
            .any(|w| w[0] == "--bind" && w[1] == output_str));
    }

    /// bwrap exits non-zero on a missing bind source and runs nothing, so a
    /// read entry for an absent path must be dropped rather than emitted —
    /// otherwise one stale config line makes every sandboxed command fail.
    /// Real trigger: `/etc/ssl/certs` is absent on some minimal container images.
    #[test]
    fn missing_read_path_is_skipped_without_dropping_present_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let present_read = tmp.path().join("present-read");
        std::fs::create_dir_all(&present_read).unwrap();
        let present_read_str = present_read.to_string_lossy().into_owned();
        let missing_read = tmp
            .path()
            .join("missing-read")
            .to_string_lossy()
            .into_owned();

        let policy = SandboxPolicy {
            fs_read: vec![missing_read.clone(), present_read_str.clone()],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, tmp.path(), Path::new(NO_BWRAP));

        assert!(
            !args.contains(&missing_read),
            "missing fs_read path must not be bound: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == present_read_str),
            "a missing sibling must not suppress a real fs_read bind: {args:?}"
        );
    }

    /// A write grant must never be silently dropped. `/tmp` is an internal tmpfs
    /// inside the namespace, so a skipped `--bind` leaves the tool writing into
    /// scratch that evaporates with the sandbox while still exiting 0 — success
    /// reported for output that never reached the host. Materialize instead.
    #[test]
    fn missing_write_path_is_created_and_bound_rather_than_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let missing_write = tmp.path().join("nested").join("output");
        let missing_write_str = missing_write.to_string_lossy().into_owned();
        assert!(!missing_write.exists());

        let policy = SandboxPolicy {
            fs_write: vec![missing_write_str.clone()],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, tmp.path(), Path::new(NO_BWRAP));

        assert!(
            missing_write.is_dir(),
            "the write grant's target must exist on the host after arg building"
        );
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--bind" && w[1] == missing_write_str),
            "an absent write grant must still be bound: {args:?}"
        );
    }

    /// A tool dir under `/tmp` must stay visible: its bind has to come after
    /// the private `--tmpfs /tmp`, or that mount covers it.
    #[test]
    fn tool_dir_bind_comes_after_the_tmp_tmpfs() {
        let tmp = tempfile::tempdir().unwrap();
        let tool_dir_str = tmp.path().to_string_lossy().into_owned();
        let args = build_bwrap_args(&default_policy(), tmp.path(), Path::new(NO_BWRAP));

        let tmpfs_tmp = args
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == "/tmp")
            .expect("tmpfs /tmp");
        let tool_bind = args
            .windows(3)
            .position(|w| w[0] == "--ro-bind" && w[1] == tool_dir_str)
            .expect("tool dir bind");
        assert!(tool_bind > tmpfs_tmp, "{args:?}");
    }

    /// A missing tool dir must not fail the spawn either. Tool dirs are created
    /// lazily, so the first invocation can race ahead of the directory.
    #[test]
    fn missing_tool_dir_is_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        let absent = tmp.path().join("not-created-yet");
        let absent_str = absent.to_string_lossy().into_owned();
        let args = build_bwrap_args(&default_policy(), &absent, Path::new(NO_BWRAP));
        assert!(
            !args.contains(&absent_str),
            "missing tool dir must not be bound: {args:?}"
        );
    }

    /// Spec: System V IPC and POSIX message queues are a side channel that no
    /// bind mount, `deny_read` rule, or `--unshare-net` covers — a sandboxed
    /// tool could hand data to a host process through a shared memory segment.
    /// The namespace is unconditional: unlike `--die-with-parent` and
    /// `--cap-drop`, `--unshare-ipc` predates every bwrap version we support,
    /// so gating it on a detected version would only create a hole on old hosts.
    #[test]
    fn always_isolates_ipc_regardless_of_bwrap_version() {
        for version in [
            None,
            Some(BwrapVersion {
                major: 0,
                minor: 1,
                patch: 0,
            }),
            Some(BwrapVersion {
                major: 0,
                minor: 3,
                patch: 0,
            }),
        ] {
            let args = build_bwrap_args_versioned(
                &default_policy(),
                Path::new(TEST_TOOL_DIR),
                version.as_ref(),
            );
            assert!(
                args.contains(&"--unshare-ipc".to_string()),
                "IPC isolation missing for {version:?}: {args:?}"
            );
        }
    }

    #[test]
    fn always_includes_pid_isolation() {
        let args = build_bwrap_args(
            &default_policy(),
            Path::new(TEST_TOOL_DIR),
            Path::new(NO_BWRAP),
        );
        assert!(args.contains(&"--unshare-pid".to_string()));
        assert!(args.contains(&"--die-with-parent".to_string()));
    }

    #[test]
    fn deny_write_skips_writable_bind() {
        // Both paths exist, so the absence of a writable bind is attributable to
        // deny_write rather than to the missing-path skip.
        let tmp = tempfile::tempdir().unwrap();
        // Deny entries are mounted by real location; the temp dir is under a
        // symlink on some hosts.
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let protected = root.join("borg");
        std::fs::create_dir_all(&protected).unwrap();
        let protected_str = protected.to_string_lossy().into_owned();
        let policy = SandboxPolicy {
            fs_write: vec![protected_str.clone()],
            deny_write: vec![protected_str.clone()],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, &root, Path::new(NO_BWRAP));
        assert!(
            !args
                .windows(3)
                .any(|w| w[0] == "--bind" && w[1] == protected_str),
            "denied path must not get a writable bind: {args:?}"
        );
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == protected_str),
            "denied path must still be bound read-only: {args:?}"
        );
    }

    /// The data dir's shape: write-denied, with read-denied children. The
    /// sandbox gets a view built from what may be read, so a denied name is
    /// absent whether it exists now, later (a WAL SQLite makes again), or not
    /// at all — and no mount is put on a file that may be gone a moment later.
    #[cfg(unix)]
    #[test]
    fn a_write_denied_dir_with_read_denied_children_is_bound_without_them() {
        let tmp = tempfile::tempdir().unwrap();
        // Deny entries are mounted by real location; the temp dir is under a
        // symlink on some hosts.
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let dir = root.join("borg");
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        std::fs::write(dir.join("notes.txt"), b"plain").unwrap();
        std::fs::write(dir.join("borg.db"), b"secret").unwrap();
        std::fs::write(dir.join("secrets/kek.enc"), b"secret").unwrap();
        std::os::unix::fs::symlink("secrets/kek.enc", dir.join("link")).unwrap();
        let _socket = std::os::unix::net::UnixListener::bind(dir.join("d.sock")).unwrap();
        let s = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let dir_s = dir.to_string_lossy().into_owned();
        let policy = SandboxPolicy {
            deny_write: vec![dir_s.clone()],
            // The WAL is denied and not on disk, as between two connections.
            deny_read: vec![s("borg.db"), s("borg.db-wal"), s("secrets")],
            ..Default::default()
        };

        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));

        let at = |want: &[&str]| {
            args.windows(want.len())
                .position(|w| w.iter().map(String::as_str).eq(want.iter().copied()))
        };
        let tmpfs = at(&["--tmpfs", &dir_s]).expect("an empty view first");
        let sealed = at(&["--remount-ro", &dir_s]).expect("the view is made read-only");
        for kept in ["notes.txt", "skills"] {
            let bound = at(&["--ro-bind-try", &s(kept), &s(kept)])
                .unwrap_or_else(|| panic!("{kept} must be bound back: {args:?}"));
            assert!(tmpfs < bound && bound < sealed, "{kept} out of order");
        }
        // A link is made again as a link: bound, it would carry the content
        // of the denied file it points at.
        let link = at(&["--symlink", "secrets/kek.enc", &s("link")]).expect("the link");
        assert!(tmpfs < link && link < sealed);
        for absent in ["borg.db", "borg.db-wal", "secrets", "d.sock"] {
            assert!(
                !args.contains(&s(absent)),
                "{absent} must not be named at all: {args:?}"
            );
        }
        assert_eq!(
            at(&["--ro-bind", &dir_s, &dir_s]),
            None,
            "the whole directory must not be bound"
        );
    }

    /// The view, run by a real bwrap. What may be read is readable and
    /// nothing is writable; a denied child is absent; and a file that goes
    /// away between the argument list and the mount — a WAL at the last
    /// close, a pid file — does not refuse the command, which is what a mask
    /// on the file itself did.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_bwrap_runs_with_the_view_while_files_come_and_go() {
        let Ok(bwrap) = which::which("bwrap") else {
            eprintln!("bwrap is not installed; nothing to run");
            return;
        };
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("borg");
        std::fs::create_dir_all(dir.join("skills")).unwrap();
        std::fs::create_dir_all(dir.join("secrets")).unwrap();
        std::fs::write(dir.join("notes.txt"), "plain").unwrap();
        std::fs::write(dir.join("borg.db"), "secret").unwrap();
        std::fs::write(dir.join("borg.db-wal"), "secret").unwrap();
        std::fs::write(dir.join("borgd.pid"), "1").unwrap();
        let s = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let dir_s = dir.to_string_lossy().into_owned();
        let policy = SandboxPolicy {
            deny_write: vec![dir_s.clone()],
            deny_read: vec![s("borg.db"), s("borg.db-wal"), s("secrets")],
            ..Default::default()
        };
        let mut args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), &bwrap);
        // Gone after the argument list was made, as when a connection closes.
        std::fs::remove_file(dir.join("borg.db-wal")).unwrap();
        std::fs::remove_file(dir.join("borgd.pid")).unwrap();

        let script = format!(
            "cd '{dir_s}' && test \"$(cat notes.txt)\" = plain && test -d skills \
             && ! test -e borg.db && ! test -e borg.db-wal && ! test -e secrets \
             && ! test -e borgd.pid && ! touch new 2>/dev/null && echo view-ok"
        );
        args.extend(["/bin/sh".to_string(), "-c".to_string(), script]);
        let out = std::process::Command::new(&bwrap)
            .args(&args)
            .output()
            .expect("run bwrap");

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("view-ok"),
            "status {:?}\nstdout: {stdout}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Flags that mount something, or make a path, in the new root.
    const MOUNTING_FLAGS: &[&str] = &[
        "--bind",
        "--ro-bind",
        "--ro-bind-try",
        "--tmpfs",
        "--dev",
        "--proc",
        "--symlink",
    ];

    #[cfg(unix)]
    fn has_remount(args: &[String], path: &str) -> bool {
        args.windows(2)
            .any(|w| w[0] == "--remount-ro" && w[1] == path)
    }

    /// Spec: with no bind of `/`, the root and the `--dev` tree are tmpfs
    /// mounts bwrap made, and writable. Both are made read-only, after every
    /// arg that still needs a mount point made in them.
    #[test]
    fn a_root_that_no_bind_covers_is_sealed_after_every_filesystem_arg() {
        let args = build_bwrap_args(
            &default_policy(),
            Path::new(TEST_TOOL_DIR),
            Path::new(NO_BWRAP),
        );
        let seal = ["--remount-ro", "/dev", "--remount-ro", "/"];
        let start = args
            .windows(seal.len())
            .position(|w| w == seal)
            .unwrap_or_else(|| panic!("no seal: {args:?}"));
        assert!(
            !args[start + seal.len()..]
                .iter()
                .any(|a| MOUNTING_FLAGS.contains(&a.as_str())),
            "nothing may be mounted after the seal: {args:?}"
        );
    }

    /// Spec: a bind of `/` is the host's root, read-only or writable as the
    /// policy says — the seal would undo a write grant. A grant on `/dev`
    /// keeps `/dev` out of the seal for the same reason.
    #[cfg(unix)]
    #[test]
    fn a_bound_root_or_dev_is_left_as_the_policy_bound_it() {
        let build = |read: &[&str], write: &[&str]| {
            let policy = SandboxPolicy {
                fs_read: read.iter().map(|p| p.to_string()).collect(),
                fs_write: write.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            };
            build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP))
        };
        for args in [build(&["/"], &[]), build(&[], &["/"])] {
            assert!(
                !has_remount(&args, "/") && !has_remount(&args, "/dev"),
                "{args:?}"
            );
        }
        let args = build(&[], &["/dev"]);
        assert!(
            has_remount(&args, "/") && !has_remount(&args, "/dev"),
            "{args:?}"
        );
    }

    /// A temp tree for the link tests, by its real path: `home/` and `data/`.
    #[cfg(unix)]
    fn link_tree() -> (tempfile::TempDir, std::path::PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        std::fs::create_dir_all(root.join("home")).unwrap();
        std::fs::create_dir_all(root.join("data")).unwrap();
        (tmp, root)
    }

    #[cfg(unix)]
    fn path_string(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    /// Position of `flag a b` in the argument list.
    #[cfg(unix)]
    fn position_of(args: &[String], flag: &str, a: &str, b: &str) -> Option<usize> {
        args.windows(3)
            .position(|w| w[0] == flag && w[1] == a && w[2] == b)
    }

    /// Spec: every directory between a write grant and a mask below it is
    /// bound onto itself, so it cannot be renamed to carry the masked path
    /// away. A pin comes after the grant (which would cover it), before the
    /// mask (which it would cover), and after the pin above it.
    #[cfg(unix)]
    #[test]
    fn the_directories_between_a_write_grant_and_a_mask_are_pinned_in_order() {
        let (_tmp, root) = link_tree();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".config/gh")).unwrap();
        std::fs::create_dir_all(home.join("a/b")).unwrap();
        std::fs::write(home.join("a/b/.env"), "secret").unwrap();
        std::fs::create_dir_all(home.join("plain/sub")).unwrap();
        let home_s = path_string(&home);

        let policy = SandboxPolicy {
            fs_write: vec![home_s.clone()],
            deny_read: vec![
                format!("{home_s}/.config/gh"),
                format!("{home_s}/a/b/.env"),
                // Absent: no mask is emitted, so nothing is pinned for it.
                format!("{home_s}/gone/deep/secret"),
            ],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));

        let grant = position_of(&args, "--bind", &home_s, &home_s).expect("the grant");
        let pin = |rel: &str| {
            let dir = format!("{home_s}/{rel}");
            position_of(&args, "--bind", &dir, &dir)
                .unwrap_or_else(|| panic!("{dir} must be pinned: {args:?}"))
        };
        let (config, a, ab) = (pin(".config"), pin("a"), pin("a/b"));
        let gh = format!("{home_s}/.config/gh");
        let gh_mask = args
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == gh)
            .expect("the directory mask");
        let env = format!("{home_s}/a/b/.env");
        let env_mask = position_of(&args, "--ro-bind", "/dev/null", &env).expect("the file mask");

        assert!(
            grant < config && grant < a,
            "pins follow the grant: {args:?}"
        );
        assert!(a < ab, "a pin follows the pin above it: {args:?}");
        assert!(
            config < gh_mask && ab < env_mask,
            "masks follow the pins: {args:?}"
        );

        // Nothing else is pinned: not a directory with no mask below it, not
        // the masked directory itself, not the way to a mask that is absent.
        for unpinned in ["plain", "plain/sub", ".config/gh", "gone"] {
            let dir = format!("{home_s}/{unpinned}");
            assert!(
                position_of(&args, "--bind", &dir, &dir).is_none(),
                "{dir} must not be pinned: {args:?}"
            );
        }
    }

    /// Spec: a directory inside a write-denied directory is read-only there
    /// and is not pinned; the directories above the write-denied one are.
    /// Without a write grant above a mask there is nothing to pin.
    #[cfg(unix)]
    #[test]
    fn pins_stop_at_a_write_denied_directory_and_need_a_write_grant() {
        let (_tmp, root) = link_tree();
        let home = root.join("home");
        std::fs::create_dir_all(home.join("x/borg/db")).unwrap();
        std::fs::write(home.join("x/borg/db/key"), "secret").unwrap();
        let home_s = path_string(&home);
        let pinned = |args: &[String], rel: &str| {
            let dir = format!("{home_s}/{rel}");
            position_of(args, "--bind", &dir, &dir).is_some()
        };

        let policy = SandboxPolicy {
            fs_write: vec![home_s.clone()],
            deny_write: vec![format!("{home_s}/x/borg")],
            deny_read: vec![format!("{home_s}/x/borg/db/key")],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        assert!(
            pinned(&args, "x"),
            "the way to the write-denied dir: {args:?}"
        );
        assert!(
            !pinned(&args, "x/borg") && !pinned(&args, "x/borg/db"),
            "{args:?}"
        );

        let read_only = SandboxPolicy {
            fs_read: vec![home_s.clone()],
            deny_read: vec![format!("{home_s}/x/borg/db/key")],
            ..Default::default()
        };
        let args = build_bwrap_args(&read_only, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        assert!(!args.contains(&"--bind".to_string()), "{args:?}");
    }

    /// The same, run by a real bwrap, as two launches. The first tries to
    /// move the directory that holds a masked path; the second reads the
    /// place it would have been moved to. Before the pins the move worked,
    /// the second launch found nothing to mask under the old name, and the
    /// secret was plain content of the grant.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_bwrap_keeps_a_masked_path_from_being_moved_out_of_its_mask() {
        let Ok(bwrap) = which::which("bwrap") else {
            eprintln!("bwrap is not installed; nothing to run");
            return;
        };
        let (_tmp, root) = link_tree();
        let home = root.join("home");
        std::fs::create_dir_all(home.join(".config/gh")).unwrap();
        std::fs::write(home.join(".config/gh/hosts.yml"), "token").unwrap();
        std::fs::create_dir_all(home.join(".config/other")).unwrap();
        std::fs::create_dir_all(home.join("a/b")).unwrap();
        std::fs::write(home.join("a/b/.env"), "secret").unwrap();
        let home_s = path_string(&home);

        let policy = SandboxPolicy {
            fs_read: vec![home_s.clone()],
            fs_write: vec![home_s.clone()],
            deny_read: vec![format!("{home_s}/.config/gh"), format!("{home_s}/a/b/.env")],
            ..Default::default()
        };
        let run = |script: String| {
            let mut args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), &bwrap);
            args.extend(["/bin/sh".to_string(), "-c".to_string(), script]);
            let out = std::process::Command::new(&bwrap)
                .args(&args)
                .output()
                .expect("run bwrap");
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            assert!(
                out.status.success(),
                "status {:?}\nargs: {args:?}\nstdout: {stdout}\nstderr: {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            stdout
        };

        // Launch 1: neither directory on the way to a mask can be moved, and
        // the grant still takes ordinary writes, inside a pin and beside it.
        let first = run(format!(
            "cd '{home_s}' \
             && ! mv .config c2 2>/dev/null && ! mv a a2 2>/dev/null \
             && ! mv a/b a/b2 2>/dev/null \
             && echo x > .config/other/new && echo x > a/new && echo x > top \
             && mkdir free && mv free moved && echo moves-refused"
        ));
        assert!(first.contains("moves-refused"), "{first}");
        assert!(
            home.join(".config/gh/hosts.yml").exists(),
            "still in place on the host"
        );
        assert!(home.join("a/b/.env").exists(), "still in place on the host");
        assert!(
            home.join(".config/other/new").exists(),
            "a write inside a pin lands"
        );
        assert!(
            home.join("moved").is_dir(),
            "an unpinned directory still moves"
        );

        // Launch 2: the masks hold under the only names the content has.
        let second = run(format!(
            "cd '{home_s}' && ! test -e c2 && ! test -e a2 \
             && ! test -e .config/gh/hosts.yml && test -z \"$(cat a/b/.env 2>/dev/null)\" \
             && echo still-masked"
        ));
        assert!(second.contains("still-masked"), "{second}");
    }

    /// Spec: bwrap refuses a mount on a symlink it can see. A grant that is a
    /// link inside a bound directory is mounted on the link's target; a link
    /// that no bind shows keeps its spelling, which bwrap makes a directory.
    #[cfg(unix)]
    #[test]
    fn a_grant_that_is_a_link_is_mounted_on_its_target_only_when_the_link_is_bound() {
        let (_tmp, root) = link_tree();
        let target = root.join("data/proj");
        std::fs::create_dir_all(&target).unwrap();
        let link = root.join("home/proj");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let (link_s, target_s) = (path_string(&link), path_string(&target));
        let bound_at = |args: &[String], path: &str| {
            args.windows(3)
                .any(|w| w[0] == "--bind" && w[1] == path && w[2] == path)
        };

        let seen = SandboxPolicy {
            fs_read: vec![path_string(&root.join("home"))],
            fs_write: vec![link_s.clone()],
            ..Default::default()
        };
        let args = build_bwrap_args(&seen, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        assert!(bound_at(&args, &target_s), "{args:?}");
        assert!(!args.contains(&link_s), "no mount on the link: {args:?}");

        let unseen = SandboxPolicy {
            fs_write: vec![link_s.clone()],
            ..Default::default()
        };
        let args = build_bwrap_args(&unseen, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        assert!(bound_at(&args, &link_s), "{args:?}");
    }

    /// Spec: a deny is mounted on the real location, whichever spelling the
    /// policy used — through a linked parent, or a link itself. A mask on the
    /// spelling alone leaves the content open through a bind of the target.
    #[cfg(unix)]
    #[test]
    fn a_deny_spelled_through_a_link_is_masked_at_its_real_location() {
        let (_tmp, root) = link_tree();
        let store = root.join("data/store");
        std::fs::create_dir_all(store.join("secrets")).unwrap();
        std::fs::write(store.join("key"), "k").unwrap();
        let other = root.join("data/other");
        std::fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(&store, root.join("home/.store")).unwrap();
        std::os::unix::fs::symlink(&other, root.join("home/.other")).unwrap();

        let policy = SandboxPolicy {
            fs_read: vec![path_string(&root.join("data"))],
            deny_read: vec![
                path_string(&root.join("home/.store/secrets")),
                path_string(&root.join("home/.store/key")),
                path_string(&root.join("home/.other")),
            ],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));

        let tmpfs = |path: &Path| {
            let path = path_string(path);
            args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == path)
        };
        assert!(tmpfs(&store.join("secrets")), "{args:?}");
        assert!(tmpfs(&other), "a linked directory is a directory: {args:?}");
        let key = path_string(&store.join("key"));
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == key),
            "{args:?}"
        );
        let home = path_string(&root.join("home"));
        assert!(
            !args.iter().any(|a| a.starts_with(&home)),
            "no mount on a spelling through a link: {args:?}"
        );
    }

    /// Spec: a grant spelled through a link that no bind shows is mounted
    /// under that spelling, so the content is in the sandbox by that name. A
    /// deny below it is masked at the real location and under the spelling:
    /// a mask on the real location alone sits on an empty path.
    #[cfg(unix)]
    #[test]
    fn a_deny_below_a_grant_spelled_through_a_link_is_masked_under_both_names() {
        let (_tmp, root) = link_tree();
        // `via` links to `data`: `via/u` is `data/u` by another name.
        std::os::unix::fs::symlink(root.join("data"), root.join("via")).unwrap();
        let real = root.join("data/u");
        std::fs::create_dir_all(real.join(".ssh")).unwrap();
        std::fs::create_dir_all(real.join("keep")).unwrap();
        std::fs::write(real.join(".env"), "k").unwrap();
        let spelled = root.join("via/u");

        let policy = SandboxPolicy {
            fs_read: vec![path_string(&spelled)],
            fs_write: vec![path_string(&spelled)],
            deny_read: vec![
                path_string(&spelled.join(".ssh")),
                path_string(&spelled.join(".env")),
            ],
            deny_write: vec![path_string(&spelled.join("keep"))],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));

        for base in [&real, &spelled] {
            let ssh = path_string(&base.join(".ssh"));
            assert!(
                args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == ssh),
                "{ssh} must be masked: {args:?}"
            );
            let env = path_string(&base.join(".env"));
            assert!(
                args.windows(3)
                    .any(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == env),
                "{env} must be masked: {args:?}"
            );
            let keep = path_string(&base.join("keep"));
            assert!(
                args.windows(3)
                    .any(|w| w[0] == "--ro-bind" && w[1] == keep && w[2] == keep),
                "{keep} must be read-only: {args:?}"
            );
        }
    }

    /// Spec: an alias that lies inside a denied directory is masked whole,
    /// as the deny on the directory covered it before.
    #[cfg(unix)]
    #[test]
    fn a_grant_spelled_through_a_link_inside_a_denied_dir_is_masked_whole() {
        let (_tmp, root) = link_tree();
        std::os::unix::fs::symlink(root.join("data"), root.join("via")).unwrap();
        std::fs::create_dir_all(root.join("data/secret/sub")).unwrap();
        let spelled = path_string(&root.join("via/secret/sub"));

        let policy = SandboxPolicy {
            fs_read: vec![spelled.clone()],
            deny_read: vec![path_string(&root.join("data/secret"))],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        let bound = args
            .windows(3)
            .position(|w| w[0] == "--ro-bind" && w[1] == spelled)
            .expect("the grant is bound");
        let masked = args
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == spelled)
            .expect("the alias is masked");
        assert!(bound < masked, "the mask comes after the bind: {args:?}");
    }

    /// The same, run by a real bwrap: with the grant on a spelling no bind
    /// shows, the denied directory is empty, the denied file unreadable and
    /// the write-denied directory read-only under that spelling, while the
    /// rest of the grant still reads and writes through to the host.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_bwrap_masks_a_deny_below_a_grant_spelled_through_a_link() {
        let Ok(bwrap) = which::which("bwrap") else {
            eprintln!("bwrap is not installed; nothing to run");
            return;
        };
        let (_tmp, root) = link_tree();
        std::os::unix::fs::symlink(root.join("data"), root.join("via")).unwrap();
        let real = root.join("data/u");
        std::fs::create_dir_all(real.join(".ssh")).unwrap();
        std::fs::create_dir_all(real.join("keep")).unwrap();
        std::fs::write(real.join(".ssh/id"), "secret").unwrap();
        std::fs::write(real.join(".env"), "secret").unwrap();
        std::fs::write(real.join("notes"), "plain").unwrap();
        let u = path_string(&root.join("via/u"));
        // A granted name that is itself a link no bind shows, and denied.
        std::fs::create_dir_all(root.join("data/vault")).unwrap();
        std::fs::write(root.join("data/vault/key"), "secret").unwrap();
        std::os::unix::fs::symlink(root.join("data/vault"), root.join("home/vault")).unwrap();
        let vault = path_string(&root.join("home/vault"));

        let policy = SandboxPolicy {
            fs_read: vec![u.clone(), vault.clone()],
            fs_write: vec![u.clone()],
            deny_read: vec![format!("{u}/.ssh"), format!("{u}/.env"), vault.clone()],
            deny_write: vec![format!("{u}/keep")],
            ..Default::default()
        };
        let mut args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), &bwrap);
        let script = format!(
            "cd '{u}' && test \"$(cat notes)\" = plain \
             && ! test -e .ssh/id && test -z \"$(cat .env 2>/dev/null)\" \
             && ! test -e '{vault}/key' \
             && ! touch keep/new 2>/dev/null && echo made > out && echo masked-ok"
        );
        args.extend(["/bin/sh".to_string(), "-c".to_string(), script]);
        let out = std::process::Command::new(&bwrap)
            .args(&args)
            .output()
            .expect("run bwrap");

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("masked-ok"),
            "status {:?}\nargs: {args:?}\nstdout: {stdout}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(real.join("out")).unwrap().trim(),
            "made"
        );
    }

    /// Spec: a write grant spelled below a write-denied directory is not
    /// bound, even when it is a link that leads out of that directory. The
    /// read-only view puts the link back, so a bind of its target would make
    /// the denied name writable.
    #[cfg(unix)]
    #[test]
    fn a_write_grant_spelled_inside_a_write_denied_dir_is_not_bound_through_a_link_out() {
        let (_tmp, root) = link_tree();
        let denied = root.join("home/borg");
        std::fs::create_dir_all(&denied).unwrap();
        let outside = root.join("data/skills");
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, denied.join("skills")).unwrap();

        let policy = SandboxPolicy {
            fs_write: vec![path_string(&denied.join("skills"))],
            deny_write: vec![path_string(&denied)],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        assert!(!args.contains(&"--bind".to_string()), "{args:?}");
    }

    /// Spec: a grant that is a link no bind shows is a directory of that
    /// name inside the sandbox. A deny on that name, or on a directory the
    /// target lies in, masks it: the link on the host is read through.
    #[cfg(unix)]
    #[test]
    fn a_deny_on_a_grant_that_is_an_unshown_link_masks_that_name() {
        let (_tmp, root) = link_tree();
        let target = root.join("data/proj");
        std::fs::create_dir_all(&target).unwrap();
        let link = root.join("home/proj");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let link_s = path_string(&link);

        for deny in [link_s.clone(), path_string(&root.join("data"))] {
            let policy = SandboxPolicy {
                fs_read: vec![link_s.clone()],
                deny_read: vec![deny.clone()],
                ..Default::default()
            };
            let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
            let bound = args
                .windows(3)
                .position(|w| w[0] == "--ro-bind" && w[1] == link_s)
                .unwrap_or_else(|| panic!("deny {deny}: the grant is bound: {args:?}"));
            let masked = args
                .windows(2)
                .position(|w| w[0] == "--tmpfs" && w[1] == link_s)
                .unwrap_or_else(|| panic!("deny {deny}: the name is masked: {args:?}"));
            assert!(bound < masked, "deny {deny}: {args:?}");
        }
    }

    /// Spec: `link/../x` names a sibling of the link's target. The mask goes
    /// where the kernel resolves the path, not where the names fold to.
    #[cfg(unix)]
    #[test]
    fn a_deny_with_dotdot_after_a_link_is_masked_where_the_kernel_resolves_it() {
        let (_tmp, root) = link_tree();
        std::fs::create_dir_all(root.join("data/sub")).unwrap();
        std::fs::create_dir_all(root.join("data/secret")).unwrap();
        std::os::unix::fs::symlink(root.join("data/sub"), root.join("home/link")).unwrap();

        let policy = SandboxPolicy {
            fs_read: vec![path_string(&root.join("data"))],
            deny_read: vec![path_string(&root.join("home/link/../secret"))],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        let secret = path_string(&root.join("data/secret"));
        assert!(
            args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == secret),
            "{args:?}"
        );
    }

    /// Spec: a write-denied directory spelled as a link no bind shows is
    /// still in the sandbox under that name, read-only, as well as at its
    /// real location. A tool that reads it by the spelled name finds it.
    #[cfg(unix)]
    #[test]
    fn a_write_denied_dir_spelled_as_an_unshown_link_is_shown_under_both_names() {
        let (_tmp, root) = link_tree();
        let store = root.join("data/store");
        std::fs::create_dir_all(&store).unwrap();
        let link = root.join("home/.store");
        std::os::unix::fs::symlink(&store, &link).unwrap();

        let policy = SandboxPolicy {
            deny_write: vec![path_string(&link)],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        for name in [path_string(&store), path_string(&link)] {
            assert!(
                args.windows(3)
                    .any(|w| w[0] == "--ro-bind" && w[1] == name && w[2] == name),
                "{name} must be bound read-only: {args:?}"
            );
        }
    }

    /// Spec: the write-deny test is on real locations, so a write grant that
    /// is a link into a write-denied directory is not bound writable.
    #[cfg(unix)]
    #[test]
    fn a_write_grant_that_links_into_a_write_denied_dir_is_not_bound() {
        let (_tmp, root) = link_tree();
        let denied = root.join("data/borg");
        std::fs::create_dir_all(denied.join("tools")).unwrap();
        let alias = root.join("home/alias");
        std::os::unix::fs::symlink(denied.join("tools"), &alias).unwrap();

        let policy = SandboxPolicy {
            fs_write: vec![path_string(&alias)],
            deny_write: vec![path_string(&denied)],
            ..Default::default()
        };
        let args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), Path::new(NO_BWRAP));
        assert!(!args.contains(&"--bind".to_string()), "{args:?}");
        let denied_s = path_string(&denied);
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == denied_s && w[2] == denied_s),
            "{args:?}"
        );
    }

    /// Spec: a denied path that is a link to nothing has no content to hide.
    /// A mount on it would make bwrap refuse every command.
    #[cfg(unix)]
    #[test]
    fn a_denied_dangling_link_emits_no_mount() {
        let (_tmp, root) = link_tree();
        let link = root.join("home/gone");
        std::os::unix::fs::symlink(root.join("data/nothing"), &link).unwrap();
        let mut args = Vec::new();
        hide_path(&mut args, &physical(&path_string(&link)));
        assert!(args.is_empty(), "{args:?}");
    }

    /// The seal and the link handling, run by a real bwrap: a write grant
    /// spelled as a link inside a bound directory works and lands on the
    /// host; a deny spelled through a link hides the file at its real
    /// location too; and nothing outside a grant can be written.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_real_bwrap_seals_the_root_and_mounts_through_links() {
        let Ok(bwrap) = which::which("bwrap") else {
            eprintln!("bwrap is not installed; nothing to run");
            return;
        };
        let (_tmp, root) = link_tree();
        let proj = root.join("data/proj");
        let store = root.join("data/store");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("pub"), "plain").unwrap();
        std::fs::write(store.join("key"), "secret").unwrap();
        std::os::unix::fs::symlink(&proj, root.join("home/proj")).unwrap();
        std::os::unix::fs::symlink(&store, root.join("home/.store")).unwrap();
        let home = path_string(&root.join("home"));
        let store_s = path_string(&store);

        let policy = SandboxPolicy {
            fs_read: vec![home.clone(), store_s.clone()],
            fs_write: vec![format!("{home}/proj")],
            deny_read: vec![format!("{home}/.store/key")],
            ..Default::default()
        };
        let mut args = build_bwrap_args(&policy, Path::new(TEST_TOOL_DIR), &bwrap);
        let script = format!(
            "cd '{home}/proj' && echo made > out \
             && test \"$(cat '{home}/.store/pub')\" = plain \
             && test -z \"$(cat '{home}/.store/key' 2>/dev/null)\" \
             && test -z \"$(cat '{store_s}/key' 2>/dev/null)\" \
             && ! mkdir /stray 2>/dev/null && ! touch '{home}/stray' 2>/dev/null \
             && ! touch /dev/stray 2>/dev/null \
             && echo x > /dev/null && echo x > /tmp/scratch && echo x > /dev/shm/scratch \
             && echo sealed-ok"
        );
        args.extend(["/bin/sh".to_string(), "-c".to_string(), script]);
        let out = std::process::Command::new(&bwrap)
            .args(&args)
            .output()
            .expect("run bwrap");

        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("sealed-ok"),
            "status {:?}\nargs: {args:?}\nstdout: {stdout}\nstderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(proj.join("out")).unwrap().trim(),
            "made",
            "the write through the link must land on the host"
        );
    }

    /// Without `--ro-bind-try` (bwrap before 0.3.1) a view cannot skip a
    /// child that vanishes, and a directory with nothing read-denied in it
    /// needs none: both keep the plain read-only bind and the masks.
    #[test]
    fn a_plain_read_only_bind_stays_where_a_view_is_not_possible_or_not_needed() {
        let tmp = tempfile::tempdir().unwrap();
        // Deny entries are mounted by real location; the temp dir is under a
        // symlink on some hosts.
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let dir = root.join("borg");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("borg.db"), b"secret").unwrap();
        let dir_s = dir.to_string_lossy().into_owned();
        let db = dir.join("borg.db").to_string_lossy().into_owned();
        let plain_bind = |args: &[String]| {
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == dir_s && w[2] == dir_s)
        };

        let with_denied_child = SandboxPolicy {
            deny_write: vec![dir_s.clone()],
            deny_read: vec![db.clone()],
            ..Default::default()
        };
        let old = BwrapVersion {
            major: 0,
            minor: 3,
            patch: 0,
        };
        let args =
            build_bwrap_args_versioned(&with_denied_child, Path::new(TEST_TOOL_DIR), Some(&old));
        assert!(plain_bind(&args), "{args:?}");
        assert!(
            args.windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == db),
            "the denied file must still be masked: {args:?}"
        );
        assert!(!args.contains(&"--ro-bind-try".to_string()));

        let nothing_denied = SandboxPolicy {
            deny_write: vec![dir_s.clone()],
            ..Default::default()
        };
        let args = build_bwrap_args(
            &nothing_denied,
            Path::new(TEST_TOOL_DIR),
            Path::new(NO_BWRAP),
        );
        assert!(plain_bind(&args), "{args:?}");
        assert!(!args.contains(&"--ro-bind-try".to_string()));
    }

    #[test]
    fn includes_tmpfs_proc_dev() {
        let args = build_bwrap_args_versioned(&default_policy(), Path::new(TEST_TOOL_DIR), None);
        assert!(args.windows(2).any(|w| w[0] == "--tmpfs" && w[1] == "/tmp"));
        assert!(args.windows(2).any(|w| w[0] == "--proc" && w[1] == "/proc"));
        assert!(args.windows(2).any(|w| w[0] == "--dev" && w[1] == "/dev"));
    }

    #[test]
    fn parse_version_table() {
        // (input, expected) — None means parse must fail.
        let cases: &[(&str, Option<BwrapVersion>)] = &[
            (
                "bubblewrap 0.4.1",
                Some(BwrapVersion {
                    major: 0,
                    minor: 4,
                    patch: 1,
                }),
            ),
            (
                "0.6.2",
                Some(BwrapVersion {
                    major: 0,
                    minor: 6,
                    patch: 2,
                }),
            ),
            (
                "bubblewrap 0.2",
                Some(BwrapVersion {
                    major: 0,
                    minor: 2,
                    patch: 0,
                }),
            ),
            ("not a version", None),
            ("", None),
        ];
        for (input, expected) in cases {
            assert_eq!(
                parse_bwrap_version(input),
                *expected,
                "parse_bwrap_version({input:?})"
            );
        }
    }

    #[test]
    fn version_feature_cutoffs_table() {
        // Spec: feature predicates fire at the exact cutoff version.
        // --die-with-parent landed in 0.1.8; --unshare-user landed in 0.2.0;
        // --cap-drop landed in 0.3.0. A regression that shifts a cutoff
        // (e.g. wrong inequality) flips exactly one row here. Table-driven so
        // a new gate is one row, not a new test function.
        let cases: &[(u32, u32, u32, bool, bool, bool)] = &[
            // major, minor, patch, die_with_parent, unshare_user, cap_drop
            (0, 1, 5, false, false, false),
            (0, 1, 7, false, false, false),
            (0, 1, 8, true, false, false), // die-with-parent cutoff
            (0, 1, 9, true, false, false),
            (0, 2, 0, true, true, false), // unshare-user cutoff
            (0, 2, 9, true, true, false),
            (0, 3, 0, true, true, true), // cap-drop cutoff
            (0, 3, 9, true, true, true),
            (0, 4, 0, true, true, true),
            (0, 6, 2, true, true, true),
        ];
        for (major, minor, patch, want_die, want_unshare, want_cap_drop) in cases.iter().copied() {
            let v = BwrapVersion {
                major,
                minor,
                patch,
            };
            assert_eq!(
                v.supports_die_with_parent(),
                want_die,
                "die_with_parent: {major}.{minor}.{patch}"
            );
            assert_eq!(
                v.supports_unshare_user(),
                want_unshare,
                "unshare_user: {major}.{minor}.{patch}"
            );
            assert_eq!(
                v.supports_cap_drop(),
                want_cap_drop,
                "cap_drop: {major}.{minor}.{patch}"
            );
        }
    }

    /// Spec: the sandboxed command must run with no Linux capabilities. Without
    /// `--cap-drop ALL` a setuid or file-capability binary reachable through a
    /// bind can regain privilege inside the namespace, and CAP_SYS_ADMIN there
    /// is enough to remount the `--ro-bind`s and tmpfs overlays that carry
    /// `deny_read`/`deny_write`. The flag must also be the last option, so bwrap
    /// still parses it as an option rather than part of the command.
    #[test]
    fn build_args_drops_all_capabilities_before_the_command() {
        for version in [
            Some(BwrapVersion {
                major: 0,
                minor: 3,
                patch: 0,
            }),
            Some(BwrapVersion {
                major: 0,
                minor: 6,
                patch: 2,
            }),
            // Undetectable version: assume a modern bwrap rather than
            // silently running with capabilities intact.
            None,
        ] {
            let args = build_bwrap_args_versioned(
                &default_policy(),
                Path::new(TEST_TOOL_DIR),
                version.as_ref(),
            );
            let idx = args
                .iter()
                .position(|a| a == "--cap-drop")
                .unwrap_or_else(|| panic!("--cap-drop missing for {version:?}: {args:?}"));
            assert_eq!(
                args.get(idx + 1).map(String::as_str),
                Some("ALL"),
                "--cap-drop must take ALL for {version:?}"
            );
            assert_eq!(
                idx + 2,
                args.len(),
                "--cap-drop ALL must be the final option for {version:?}: {args:?}"
            );
        }
    }

    /// Spec: bwrap builds before 0.3.0 reject `--cap-drop`, so emitting it there
    /// would fail every tool call instead of hardening it. Those hosts keep the
    /// pre-existing behavior.
    #[test]
    fn build_args_omits_cap_drop_on_bwrap_without_support() {
        let version = BwrapVersion {
            major: 0,
            minor: 2,
            patch: 9,
        };
        let args =
            build_bwrap_args_versioned(&default_policy(), Path::new(TEST_TOOL_DIR), Some(&version));
        assert!(
            !args.iter().any(|a| a == "--cap-drop"),
            "0.2.9 predates --cap-drop: {args:?}"
        );
    }

    /// Spec: `--unshare-pid` must be emitted WITHOUT `--as-pid-1`. The flag's
    /// name reads backwards: bwrap documents it as "do not install a reaper
    /// process", so passing it hands PID 1 to the sandboxed command and gives
    /// up the reaper `--unshare-pid` otherwise installs. Orphaned descendants
    /// would then linger as zombies, and the command — running as PID 1 with no
    /// default signal dispositions — would ignore the SIGTERM the timeout path
    /// sends.
    #[test]
    fn build_args_unshares_pid_without_giving_up_the_reaper() {
        for version in [
            Some(BwrapVersion {
                major: 0,
                minor: 3,
                patch: 9,
            }),
            Some(BwrapVersion {
                major: 0,
                minor: 6,
                patch: 2,
            }),
            None,
        ] {
            let args = build_bwrap_args_versioned(
                &default_policy(),
                Path::new(TEST_TOOL_DIR),
                version.as_ref(),
            );
            assert!(args.contains(&"--unshare-pid".to_string()));
            assert!(
                !args.contains(&"--as-pid-1".to_string()),
                "--as-pid-1 removes the reaper rather than installing one: {args:?}"
            );
        }
    }

    /// Spec: `--dev` shadows the host device tree, so `/dev/shm` must be
    /// restored or POSIX shared memory (Python `multiprocessing`, and anything
    /// using it as scratch) stops working inside the sandbox — and it must be
    /// restored as a PRIVATE tmpfs. Binding the host's `/dev/shm` would give
    /// every sandboxed tool a world-writable, host-visible directory that no
    /// `fs_write`/`deny_write` rule covers.
    #[test]
    fn build_args_restores_dev_shm_as_a_private_tmpfs() {
        let args = build_bwrap_args(
            &default_policy(),
            Path::new(TEST_TOOL_DIR),
            Path::new(NO_BWRAP),
        );
        let dev = args
            .iter()
            .position(|a| a == "--dev")
            .expect("a minimal /dev is always mounted");
        let shm = args
            .iter()
            .enumerate()
            .position(|(i, a)| a == "--tmpfs" && args.get(i + 1).is_some_and(|p| p == "/dev/shm"))
            .unwrap_or_else(|| panic!("/dev/shm must be restored: {args:?}"));
        assert!(
            shm > dev,
            "the shm tmpfs must come after the --dev overlay or it is shadowed: {args:?}"
        );
        assert!(
            !args
                .windows(2)
                .any(|w| w[1] == "/dev/shm" && w[0] != "--tmpfs"),
            "/dev/shm must never be bound from the host: {args:?}"
        );
    }

    #[test]
    fn build_args_gates_die_with_parent_by_version() {
        // Spec: --die-with-parent only emitted when the detected bwrap
        // supports it. Unknown version (None) is treated as modern.
        // Other flags (--unshare-pid) must be present regardless so we
        // don't accidentally drop the rest of the namespace isolation
        // when the version gate trips.
        let old_version = BwrapVersion {
            major: 0,
            minor: 1,
            patch: 5,
        };
        let new_version = BwrapVersion {
            major: 0,
            minor: 4,
            patch: 1,
        };
        let cases: &[(Option<&BwrapVersion>, bool)] = &[
            (Some(&old_version), false),
            (Some(&new_version), true),
            (None, true), // unknown → assume modern
        ];
        for (ver, want_die_flag) in cases.iter().copied() {
            let args = build_bwrap_args_versioned(&default_policy(), Path::new(TEST_TOOL_DIR), ver);
            assert_eq!(
                args.contains(&"--die-with-parent".to_string()),
                want_die_flag,
                "die-with-parent presence for {ver:?}"
            );
            assert!(
                args.contains(&"--unshare-pid".to_string()),
                "--unshare-pid must always be present (ver={ver:?})"
            );
        }
    }

    /// Regression: the deny check compared strings, so a deny of
    /// `/home/u/.borg` also swallowed the unrelated sibling write grant
    /// `/home/u/.borg-tools` — the tool ran, wrote into a throwaway view, and
    /// its output never reached the host.
    #[test]
    fn a_write_grant_beside_a_denied_dir_is_still_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let denied = tmp.path().join(".borg");
        let sibling = tmp.path().join(".borg-tools");
        let nested = denied.join("tools");
        for dir in [&denied, &sibling, &nested] {
            std::fs::create_dir_all(dir).unwrap();
        }
        let s = |p: &Path| p.to_string_lossy().into_owned();
        let policy = SandboxPolicy {
            fs_write: vec![s(&sibling), s(&nested)],
            deny_write: vec![s(&denied)],
            ..Default::default()
        };
        let args = build_bwrap_args_versioned(&policy, Path::new(TEST_TOOL_DIR), None);
        let writable = |p: &str| args.windows(3).any(|w| w[0] == "--bind" && w[1] == p);
        assert!(
            writable(&s(&sibling)),
            "a sibling of a denied dir must stay writable: {args:?}"
        );
        assert!(
            !writable(&s(&nested)),
            "a path inside a denied dir must not become writable: {args:?}"
        );
    }

    /// Spec: a read-only bind does not stop `connect(2)` on a unix socket, so
    /// every socket directly inside a write-denied dir (borgd's control socket
    /// in `~/.borg`) is shadowed by `/dev/null` — after the dir's own bind, so
    /// the overlay wins. Regular files there stay readable, and a socket
    /// outside every denied dir is left alone.
    #[cfg(unix)]
    #[test]
    fn unlistable_write_denied_dir_is_masked_whole() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locked");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o000)).unwrap();
        if std::fs::read_dir(&dir).is_ok() {
            // Running as root: permissions do not stop the listing.
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            return;
        }
        let path = dir.to_string_lossy().into_owned();
        let mut args = Vec::new();
        hide_sockets(&mut args, &path);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(args, vec!["--tmpfs".to_string(), path]);
    }

    #[cfg(unix)]
    #[test]
    fn sockets_in_a_write_denied_dir_are_shadowed() {
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().unwrap();
        // Deny entries are mounted by real location; the temp dir is under a
        // symlink on some hosts.
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let denied = root.join("b");
        let open = root.join("o");
        std::fs::create_dir_all(&denied).unwrap();
        std::fs::create_dir_all(&open).unwrap();
        let daemon_sock = denied.join("d.sock");
        let open_sock = open.join("d.sock");
        let _l1 = UnixListener::bind(&daemon_sock).unwrap();
        let _l2 = UnixListener::bind(&open_sock).unwrap();
        let config = denied.join("config.toml");
        std::fs::write(&config, b"x").unwrap();

        let s = |p: &Path| p.to_string_lossy().into_owned();
        let policy = SandboxPolicy {
            fs_read: vec![s(&root)],
            deny_write: vec![s(&denied)],
            ..Default::default()
        };
        let args = build_bwrap_args_versioned(&policy, Path::new(TEST_TOOL_DIR), None);
        let shadow_at = |p: &Path| {
            args.windows(3)
                .position(|w| w[0] == "--ro-bind" && w[1] == "/dev/null" && w[2] == s(p))
        };
        let dir_bind_at = args
            .windows(3)
            .position(|w| w[0] == "--ro-bind" && w[1] == s(&denied))
            .expect("the denied dir is bound read-only");

        let at = shadow_at(&daemon_sock)
            .unwrap_or_else(|| panic!("the socket in the denied dir must be shadowed: {args:?}"));
        assert!(
            at > dir_bind_at,
            "the shadow must follow the dir bind: {args:?}"
        );
        assert_eq!(shadow_at(&config), None, "regular files must stay readable");
        assert_eq!(
            shadow_at(&open_sock),
            None,
            "sockets outside must stay reachable"
        );
    }

    /// A socket bwrap cannot be told the name of is found before the spawn
    /// (which then refuses to run), and if the args are built anyway it is
    /// hidden with the whole directory around it, never skipped. Linux only:
    /// APFS refuses a name that is not UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_socket_with_a_non_utf8_name_is_never_skipped() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let denied = root.join("b");
        std::fs::create_dir_all(&denied).unwrap();
        let _named = UnixListener::bind(denied.join("ok.sock")).unwrap();
        let _odd = UnixListener::bind(denied.join(OsStr::from_bytes(b"d\xff.sock"))).unwrap();

        let denied_s = denied.to_str().unwrap().to_string();
        let dirs = std::slice::from_ref(&denied_s);
        let found = non_utf8_socket_in(dirs, &[]).expect("found");
        assert_eq!(found.file_name().unwrap().as_bytes(), b"d\xff.sock");
        // A dir bound as a view (it has a read-denied child) shows no socket.
        assert_eq!(
            non_utf8_socket_in(dirs, &[format!("{denied_s}/secret")]),
            None
        );
        let plain = root.join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let _ok = UnixListener::bind(plain.join("ok.sock")).unwrap();
        assert_eq!(
            non_utf8_socket_in(&[plain.to_str().unwrap().to_string()], &[]),
            None
        );

        let mut args = Vec::new();
        hide_sockets(&mut args, &denied_s);
        assert_eq!(args, vec!["--tmpfs".to_string(), denied_s]);
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_home_or_tool_dir_is_reported() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let odd = Path::new(OsStr::from_bytes(b"/home/\xffuser"));
        let home = Path::new("/home/user");
        let tools = Path::new("/opt/tools");
        let cases: [(Option<&Path>, &Path, Option<&Path>); 4] = [
            (Some(home), tools, None),
            (None, tools, None),
            (Some(odd), tools, Some(odd)),
            (Some(home), odd, Some(odd)),
        ];
        for (home, tool_dir, want) in cases {
            assert_eq!(
                non_utf8_path(home, tool_dir).as_deref(),
                want,
                "home={home:?} tool_dir={tool_dir:?}"
            );
        }
    }

    fn wsl_host() -> HostProbe {
        HostProbe {
            wsl_interop_dir: true,
            wslg_duplicate_root: true,
        }
    }

    /// Spec: `/run/WSL` is masked with a tmpfs exactly when the host has it and
    /// some read or write bind makes it visible. Masking when nothing binds it
    /// would make bwrap create a mount point in an unrelated tree.
    #[test]
    fn wsl_interop_is_masked_only_when_a_bind_reaches_it() {
        let cases: &[(bool, &[&str], &[&str], bool)] = &[
            // interop dir present, fs_read, fs_write, expect mask
            (true, &["/"], &[], true),
            (true, &["/run"], &[], true),
            (true, &[], &["/run/WSL"], true),
            (true, &["/home"], &[], false),
            (true, &["/run/WSLx"], &[], false),
            (false, &["/"], &[], false),
        ];
        for (present, read, write, want) in cases.iter().copied() {
            let policy = SandboxPolicy {
                fs_read: read.iter().map(|p| p.to_string()).collect(),
                fs_write: write.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            };
            let host = HostProbe {
                wsl_interop_dir: present,
                wslg_duplicate_root: false,
            };
            let args = build_bwrap_args_probed(&policy, Path::new(TEST_TOOL_DIR), None, host);
            let masked = args
                .windows(2)
                .any(|w| w[0] == "--tmpfs" && w[1] == WSL_INTEROP_DIR);
            assert_eq!(
                masked, want,
                "present={present} read={read:?} write={write:?}"
            );
        }
    }

    /// Spec: on a WSLg duplicate root, a bind of `/` gets an empty, read-only,
    /// mode-000 tmpfs over `/mnt/wslg/distro`, as the final filesystem args so
    /// no later bind lands inside it. `--perms` only on a bwrap that has it.
    #[test]
    fn wslg_duplicate_root_is_masked_as_the_last_filesystem_args() {
        let policy = SandboxPolicy {
            fs_read: vec!["/".to_string()],
            ..Default::default()
        };
        let old = BwrapVersion {
            major: 0,
            minor: 4,
            patch: 1,
        };
        let cases: &[(Option<&BwrapVersion>, bool)] = &[(None, true), (Some(&old), false)];
        for (version, want_perms) in cases.iter().copied() {
            let args =
                build_bwrap_args_probed(&policy, Path::new(TEST_TOOL_DIR), version, wsl_host());
            let mut expected: Vec<&str> = Vec::new();
            if want_perms {
                expected.extend(["--perms", "000"]);
            }
            expected.extend([
                "--tmpfs",
                WSLG_DISTRO_DIR,
                "--remount-ro",
                WSLG_DISTRO_DIR,
                "--unshare-net",
            ]);
            let start = args
                .windows(expected.len())
                .position(|w| w == expected.as_slice())
                .unwrap_or_else(|| panic!("no WSLg mask for {version:?}: {args:?}"));
            assert!(
                args[..start].iter().any(|a| a == WSL_INTEROP_DIR),
                "the interop mask comes first: {args:?}"
            );
            assert!(
                !args[start + expected.len()..]
                    .iter()
                    .any(|a| ["--bind", "--ro-bind", "--tmpfs"].contains(&a.as_str())),
                "no filesystem arg may follow the WSLg mask: {args:?}"
            );
        }
    }

    /// Spec: no mask when the duplicate root is absent or no bind covers it.
    #[test]
    fn wslg_mask_needs_both_the_duplicate_root_and_a_covering_bind() {
        let root = SandboxPolicy {
            fs_read: vec!["/".to_string()],
            ..Default::default()
        };
        let home = SandboxPolicy {
            fs_read: vec!["/home".to_string()],
            ..Default::default()
        };
        let plain = HostProbe::default();
        for (policy, host) in [(&root, plain), (&home, wsl_host())] {
            let args = build_bwrap_args_probed(policy, Path::new(TEST_TOOL_DIR), None, host);
            assert!(
                !args.iter().any(|a| a == WSLG_DISTRO_DIR),
                "unexpected WSLg mask for {host:?}: {args:?}"
            );
        }
    }

    /// Spec: any grant at or under `/mnt/wslg/distro` is reported, read or
    /// write, so the caller can refuse it; a lookalike sibling is not.
    /// Unix-only: WSLg is a Linux mount, and Windows resolves `/` to a drive.
    #[cfg(unix)]
    #[test]
    fn grants_under_the_wslg_distro_are_found() {
        let cases: &[(&[&str], &[&str], Option<&str>)] = &[
            (
                &["/mnt/wslg/distro/home/u"],
                &[],
                Some("/mnt/wslg/distro/home/u"),
            ),
            (&[], &["/mnt/wslg/distro"], Some("/mnt/wslg/distro")),
            (&["/mnt/wslg/distro-other"], &[], None),
            (&["/", "/mnt/wslg"], &["/home/u"], None),
        ];
        for &(read, write, want) in cases {
            let policy = SandboxPolicy {
                fs_read: read.iter().map(|p| p.to_string()).collect(),
                fs_write: write.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            };
            assert_eq!(
                wslg_distro_grant(&policy),
                want,
                "read={read:?} write={write:?}"
            );
        }
    }

    /// Spec: a grant that only reaches the protected dir through `..` or a
    /// symlink is still caught; an unrelated grant is not.
    #[cfg(unix)]
    #[test]
    fn grants_reaching_the_dir_through_dotdot_or_symlinks_are_found() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let distro = root.join("distro");
        let other = root.join("other");
        std::fs::create_dir_all(distro.join("home")).unwrap();
        std::fs::create_dir(&other).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&distro, &link).unwrap();
        let s = |p: std::path::PathBuf| p.to_string_lossy().into_owned();
        let cases = [
            (s(root.join("other/../distro/home")), true),
            (s(link.join("home")), true),
            (s(link.join("not-yet-created/file")), true),
            (s(other.join("x")), false),
            (s(root.join("distro-other")), false),
        ];
        for (grant, want) in cases {
            let policy = SandboxPolicy {
                fs_write: vec![grant.clone()],
                ..Default::default()
            };
            assert_eq!(
                grant_under(&policy, &distro).is_some(),
                want,
                "grant={grant}"
            );
        }
    }

    /// Spec: the duplicate-root probe compares (dev, ino). A directory matches
    /// itself through any spelling (a symlink here), not a different directory,
    /// and a missing path never matches.
    #[cfg(unix)]
    #[test]
    fn same_inode_compares_device_and_inode() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        std::fs::create_dir(&a).unwrap();
        std::fs::create_dir(&b).unwrap();
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&a, &alias).unwrap();
        assert!(same_inode(&a, &alias));
        assert!(!same_inode(&a, &b));
        assert!(!same_inode(&a, &tmp.path().join("missing")));
    }

    #[test]
    fn perms_cutoff_is_0_5_0() {
        for (minor, want) in [(4, false), (5, true), (9, true)] {
            let v = BwrapVersion {
                major: 0,
                minor,
                patch: 0,
            };
            assert_eq!(v.supports_perms(), want, "0.{minor}.0");
        }
    }
}
