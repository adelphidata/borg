//! Security-critical constants shared across sandbox profiles and the runner.
//!
//! Centralized so a security audit can scan a single file. Each list is
//! intentionally minimal — additions widen the trust surface and should come
//! with a rationale in the commit message.
//!
//! Note: [`CREDENTIAL_HOME_PATHS`] feeds `cortex::config::security::blocked_paths`
//! and the host audit; [`SENSITIVE_HOME_PATHS`] is the smaller sandbox deny
//! list. A test keeps the sandbox list a subset of the tool list.

/// Parent environment variables forwarded into sandboxed subprocesses.
/// Everything not in this list is stripped. Order is not significant.
///
/// The list is split across `cfg(unix)` and `cfg(windows)` because the
/// minimal set a child *actually needs to function* differs sharply:
/// a Windows process with no `USERPROFILE` / `SYSTEMROOT` / `WINDIR`
/// won't find user state or load core DLLs, while a Unix process with
/// those vars but no `PATH` / `HOME` is equally broken. Forwarding the
/// union on every OS would needlessly widen the trust surface — a Unix
/// child has no business reading `SYSTEMROOT`, etc.
#[cfg(unix)]
pub const SAFE_ENV_VARS: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TZ", "TMPDIR",
    "TEMP", "TMP", "TERM",
];

/// Same allowlist as the Unix variant but with Windows-specific entries
/// (USERPROFILE, SYSTEMROOT, etc). See module docs for the rationale on
/// why these can't be a single shared list.
#[cfg(windows)]
pub const SAFE_ENV_VARS: &[&str] = &[
    // SECURITY: PATH on Windows is part of the DLL search path. A
    // sandboxed child that loads a DLL by name (most do) inherits
    // whatever planting surface the parent's PATH has. The sandbox
    // limits filesystem reach but does NOT clean the DLL search path —
    // any Tier-2 elevation should also normalize PATH to a known-good
    // value (System32 + the runtime's bin dir) before spawning the child.
    "PATH",
    // Process essentials — DLL loader bootstrap + working dir + temp.
    "SYSTEMROOT",
    "WINDIR",
    "SYSTEMDRIVE",
    "COMSPEC",
    "TEMP",
    "TMP",
    "TZ",
    // User identity / profile roots (USERPROFILE is HOME's equivalent;
    // many Windows tools refuse to start without it).
    "USERPROFILE",
    "USERNAME",
    "USERDOMAIN",
    "HOMEDRIVE",
    "HOMEPATH",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    // Program locations — needed by anything that resolves install paths
    // via env rather than HKLM (which most tools do).
    "PROGRAMFILES",
    "PROGRAMFILES(X86)",
    // Architecture — build/test tools key off these for cross-compilation
    // and parallelism. Not identity-sensitive.
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_ARCHITEW6432",
    "NUMBER_OF_PROCESSORS",
    "OS",
    // Locale — same role as LANG/LC_* on Unix.
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    // NOTE: COMPUTERNAME intentionally NOT forwarded — leaks machine
    // identity to sandboxed scripts and isn't needed for normal tool
    // operation. The sandbox is meant to prevent fingerprinting.
];

/// Fallback list used when neither `cfg(unix)` nor `cfg(windows)` is set
/// (exotic targets — wasi, redox, etc.). Conservative — only PATH/TEMP.
#[cfg(not(any(unix, windows)))]
pub const SAFE_ENV_VARS: &[&str] = &["PATH", "TEMP", "TMP"];

/// Standard system paths whose binaries a sandboxed script may invoke
/// (`cat`, `grep`, `curl`, etc.). Widens Seatbelt's `process-exec` rule
/// beyond just the runtime binary.
pub const STANDARD_EXEC_PATHS: &[&str] =
    &["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"];

/// Credential directories and files under `$HOME` that the tool layer hides by
/// default:
/// the manifest-level `security.blocked_paths` default and the host audit's
/// permission check both consume this list. It is a superset of
/// [`SENSITIVE_HOME_PATHS`].
///
/// Entries here are *not* denied by the sandbox backends: cloud and container
/// CLIs (`kubectl`, `docker`, `gcloud`, `az`) read these directories to work
/// at all, so denying them in the sandbox breaks every command that uses
/// them. The tool layer blocks direct reads instead.
pub const CREDENTIAL_HOME_PATHS: &[&str] = &[
    ".ssh",
    ".aws",
    ".gnupg",
    ".config/gh",
    // Cloud CLIs keep long-lived refresh tokens here
    // (`application_default_credentials.json`, `accessTokens.json`).
    ".config/gcloud",
    ".azure",
    // Cluster and registry credentials (`config`, `config.json`).
    ".kube",
    ".docker",
    // Login tokens of coding-agent CLIs ([`AGENT_CLI_LOGIN_FILES`]).
    ".codex/auth.json",
    ".claude/.credentials.json",
];

/// Login tokens of coding-agent CLIs, relative to `$HOME`. The exact files,
/// not their directories: a project's own `.claude/` folder holds
/// instructions and settings that must stay readable.
///
/// Two rules follow from the fact that these names are only credentials
/// under the home directory:
///
/// * the effective `security.blocked_paths` always holds them, also when a
///   stored list predates them (`security.allowed_paths` lifts one);
/// * the sandbox denies them under `$HOME` only. A deny under a workspace
///   root would also guard the project's `.claude/` directory against
///   rename and removal, which breaks ordinary work in a repository.
///
/// Must stay a subset of [`CREDENTIAL_HOME_PATHS`].
pub const AGENT_CLI_LOGIN_FILES: &[&str] = &[".codex/auth.json", ".claude/.credentials.json"];

/// Sensitive subpaths under `$HOME` that the Seatbelt and Bubblewrap profiles
/// deny reads to as a defense-in-depth backstop, even though `file-read*` is
/// broadly allowed. Must stay a subset of [`CREDENTIAL_HOME_PATHS`]; only
/// directories no sandboxed command legitimately needs belong here.
pub const SENSITIVE_HOME_PATHS: &[&str] = &[".ssh", ".aws", ".gnupg", ".config/gh"];

/// Host system directories Bubblewrap binds read-only into every sandboxed
/// child so the child can resolve `cat`/`bash`/`libc` etc. Each entry is
/// checked for existence before binding — missing dirs are silently skipped
/// to support minimal Linux containers without `/lib64` or `/sbin`.
///
/// SECURITY: every addition widens the read surface visible to a sandboxed
/// script. Justify in the commit message if extending.
pub const SYSTEM_RO_BINDS: &[&str] = &["/usr", "/lib", "/lib64", "/bin", "/sbin", "/etc"];

/// Tmpfs mounts overlaid by Bubblewrap inside the sandbox to give the child
/// a writable scratch area without touching the host filesystem.
pub const SYSTEM_TMPFS_MOUNTS: &[&str] = &["/tmp"];

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn safe_env_vars_contain_minimum_viable_set() {
        // PATH is the load-bearing one — a sandboxed child without PATH
        // can't resolve `python3`, `bash`, etc. and dies on spawn. Lock
        // the minimum so a "cleanup" PR can't accidentally drop it.
        let set: HashSet<&&str> = SAFE_ENV_VARS.iter().collect();
        assert!(set.contains(&"PATH"), "PATH must be forwarded");

        #[cfg(unix)]
        for required in ["HOME", "TERM"] {
            assert!(
                set.contains(&required),
                "{required} must be in Unix SAFE_ENV_VARS"
            );
        }
        #[cfg(windows)]
        for required in ["SYSTEMROOT", "USERPROFILE", "WINDIR"] {
            assert!(
                set.contains(&required),
                "{required} must be in Windows SAFE_ENV_VARS"
            );
        }
    }

    #[test]
    fn safe_env_vars_has_no_duplicates() {
        // Duplicates indicate a merge mistake and would hint at a wider
        // copy-paste error in the allowlist. Cheap invariant; encode it.
        let mut seen: HashSet<&&str> = HashSet::new();
        for v in SAFE_ENV_VARS {
            assert!(seen.insert(v), "duplicate env var in SAFE_ENV_VARS: {v}");
        }
    }

    #[test]
    fn safe_env_vars_omits_credential_carriers() {
        // SECURITY: the allowlist must NEVER include common secret carriers.
        // Forwarding any of these into a sandboxed child would defeat the
        // env-stripping defense. Regression check: a contributor adds e.g.
        // `OPENROUTER_API_KEY` "to fix this one script" and breaks the
        // whole trust model.
        const FORBIDDEN: &[&str] = &[
            "OPENROUTER_API_KEY",
            "OPENAI_API_KEY",
            "ANTHROPIC_API_KEY",
            "BORG_KEK_PASSPHRASE",
            "GITHUB_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "SLACK_BOT_TOKEN",
            "TELEGRAM_BOT_TOKEN",
        ];
        for f in FORBIDDEN {
            assert!(
                !SAFE_ENV_VARS.contains(f),
                "SAFE_ENV_VARS must NEVER forward {f}"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_safe_env_vars_omits_computername() {
        // The module doc explicitly calls out COMPUTERNAME as intentionally
        // dropped to prevent host-fingerprinting. Encode that intent.
        assert!(!SAFE_ENV_VARS.contains(&"COMPUTERNAME"));
    }

    #[test]
    fn standard_exec_paths_includes_homebrew_and_system_bins() {
        // Seatbelt widens `process-exec` to these paths — missing
        // `/usr/bin` would mean every `cat`/`grep`/`curl` invocation
        // from a sandboxed script fails. Lock the union.
        let set: HashSet<&&str> = STANDARD_EXEC_PATHS.iter().collect();
        for required in ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"] {
            assert!(
                set.contains(&required),
                "STANDARD_EXEC_PATHS missing {required}"
            );
        }
        // All entries must be absolute — a relative path would let a
        // sandboxed child execute binaries in a cwd it controls.
        for p in STANDARD_EXEC_PATHS {
            assert!(
                p.starts_with('/'),
                "STANDARD_EXEC_PATHS entry not absolute: {p}"
            );
        }
    }

    #[test]
    fn sensitive_home_paths_covers_known_credential_dirs() {
        // The manifest-level `blocked_paths` filter mirrors this list;
        // dropping `.ssh` or `.aws` here would silently disable the
        // defense-in-depth backstop without breaking any test that doesn't
        // exist. Encode the spec.
        let set: HashSet<&&str> = SENSITIVE_HOME_PATHS.iter().collect();
        for required in [".ssh", ".aws", ".gnupg", ".config/gh"] {
            assert!(
                set.contains(&required),
                "SENSITIVE_HOME_PATHS missing {required}"
            );
        }
    }

    #[test]
    fn sandbox_deny_list_is_subset_of_tool_blocklist() {
        // The sandbox may only deny what the tool layer already hides; a
        // directory denied by the sandbox but readable by `fs_read` would be
        // an inconsistent boundary.
        let tool: HashSet<&&str> = CREDENTIAL_HOME_PATHS.iter().collect();
        for p in SENSITIVE_HOME_PATHS {
            assert!(
                tool.contains(p),
                "{p} denied by sandbox but not blocked by tools"
            );
        }
    }

    #[test]
    fn cli_credential_dirs_are_tool_blocked_but_not_sandbox_denied() {
        // `kubectl`, `docker`, `gcloud` and `az` must keep working inside the
        // sandbox, so their config dirs are hidden from direct tool reads
        // only. Regression guard for a sandbox profile that broke them.
        let sandbox: HashSet<&&str> = SENSITIVE_HOME_PATHS.iter().collect();
        let tool: HashSet<&&str> = CREDENTIAL_HOME_PATHS.iter().collect();
        for p in [
            ".kube",
            ".docker",
            ".config/gcloud",
            ".azure",
            ".codex/auth.json",
            ".claude/.credentials.json",
        ] {
            assert!(tool.contains(&p), "{p} missing from CREDENTIAL_HOME_PATHS");
            assert!(
                !sandbox.contains(&p),
                "{p} must not be denied by the sandbox"
            );
        }
    }

    #[test]
    fn sensitive_home_paths_are_dotfiles_not_root_paths() {
        // Each entry MUST be a relative path under $HOME — a leading `/`
        // here would mis-construct the Seatbelt rule and produce a
        // never-matching pattern (silent security regression).
        for p in SENSITIVE_HOME_PATHS.iter().chain(CREDENTIAL_HOME_PATHS) {
            assert!(!p.starts_with('/'), "{p} must be relative to $HOME");
            assert!(!p.is_empty(), "empty home-path entry");
        }
    }
}
