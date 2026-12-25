use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Verifier strategy selected for the daemon's mTLS auth interceptor.
///
/// `Tofu` (default) trusts the first connection from a fingerprint that's
/// already been paired and locks future connections to the same key. `Tailscale`
/// additionally cross-checks the peer IP against `tailscale status` and refuses
/// principals whose IP doesn't appear as a peer node — opt-in via the
/// `security.verifier` setting.
///
/// External-CA verifiers (SCEP, EST, ACME, …) are intentionally not
/// supported; do not extend this enum for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VerifierKind {
    #[default]
    Tofu,
    Tailscale,
}

impl FromStr for VerifierKind {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "tofu" => Ok(VerifierKind::Tofu),
            "tailscale" => Ok(VerifierKind::Tailscale),
            other => anyhow::bail!("Unknown verifier '{other}'. Valid: tofu, tailscale"),
        }
    }
}

impl std::fmt::Display for VerifierKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            VerifierKind::Tofu => "tofu",
            VerifierKind::Tailscale => "tailscale",
        })
    }
}

/// Backend storing the KEK (root CA + server cert keys at rest).
///
/// `Auto` is the install-time default — borgd probes the OS keychain on
/// first start and falls back to `File` (passphrase-encrypted) when the
/// keychain is unavailable (e.g. headless Linux without dbus). The
/// resolved choice is persisted as `OsKeychain` or `File` so subsequent
/// starts are deterministic and the posture system gets a stable signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KekBackend {
    /// Probe `OsKeychain`, fall back to `File` on failure. Install default.
    #[default]
    Auto,
    /// OS keychain via the `keyring` crate (Apple, Windows, secret-service).
    /// Posture: contributes to `Default` / `Boosted`.
    OsKeychain,
    /// Passphrase-encrypted file at `~/.borg/secrets/kek.enc`. Posture:
    /// forces `Reduced`. Always-works fallback for headless servers.
    File,
}

impl FromStr for KekBackend {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "auto" => Ok(KekBackend::Auto),
            "os_keychain" | "os-keychain" | "keychain" => Ok(KekBackend::OsKeychain),
            "file" => Ok(KekBackend::File),
            other => anyhow::bail!("Unknown kek_backend '{other}'. Valid: auto, os_keychain, file"),
        }
    }
}

impl std::fmt::Display for KekBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            KekBackend::Auto => "auto",
            KekBackend::OsKeychain => "os_keychain",
            KekBackend::File => "file",
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolPolicyConfig {
    /// Tool profile: minimal, coding, messaging, full (default: full)
    pub profile: String,
    /// Explicit allow list (supports `group:xxx` references). Empty = all allowed.
    pub allow: Vec<String>,
    /// When set, `allow` also binds tools without a catalog group (MCP,
    /// plugin, and runtime tools), which otherwise pass the allow layer and
    /// are removed only by an explicit deny. A scheduled task's
    /// `allowed_tools` sets this so the list means exactly what it says.
    pub allow_is_exhaustive: bool,
    /// Explicit deny list (supports `group:xxx` references). Deny always wins.
    pub deny: Vec<String>,
    /// Tools denied to subagents.
    pub subagent_deny: Vec<String>,
}

impl Default for ToolPolicyConfig {
    fn default() -> Self {
        Self {
            profile: "full".to_string(),
            allow: Vec::new(),
            allow_is_exhaustive: false,
            deny: Vec::new(),
            subagent_deny: vec!["schedule".to_string(), "browser".to_string()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SandboxConfig {
    pub enabled: bool,
    pub mode: String,
}

impl Default for SandboxConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: "strict".into(),
        }
    }
}

/// Per-site URL policy applied pre-flight to every `web_fetch` and
/// `browser.navigate` URL. Composes scheme gating, SSRF defense
/// (cloud-metadata + private-IP blocking), allowlist/denylist, transforms
/// (strip query params, rewrite host, force https, strip fragment), and
/// per-host throttling. Detailed semantics in [`crate::url_policy`].
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct UrlPolicyConfig {
    /// Master toggle. When false, classification is bypassed entirely —
    /// ops escape hatch only; cloud-metadata IPs are no longer protected.
    pub enabled: bool,
    /// When true, private/loopback/link-local/CGNAT IPs may be fetched.
    /// Cloud-metadata endpoints (169.254.169.254, metadata.google.internal,
    /// etc.) remain blocked regardless — they are never legitimate targets.
    pub allow_private_urls: bool,
    /// When non-empty, only hosts matching one of these patterns pass.
    /// Patterns support exact match, subdomain suffix, and `*.foo.com`
    /// wildcards (see [`crate::url_policy::rules`]).
    pub allowlist: Vec<String>,
    /// Hosts matching any pattern here are blocked. Same matcher syntax
    /// as `allowlist`. Denylist is checked after allowlist.
    pub denylist: Vec<String>,
    /// Per-host minimum interval between requests.
    pub throttle_rules: Vec<ThrottleRule>,
    /// Pre-flight URL rewrites applied in declared order.
    pub transform_rules: Vec<TransformRule>,
}

impl Default for UrlPolicyConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_private_urls: false,
            allowlist: Vec::new(),
            denylist: Vec::new(),
            throttle_rules: Vec::new(),
            transform_rules: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThrottleRule {
    /// Domain pattern (e.g. `api.example.com`, `*.example.com`).
    pub pattern: String,
    /// Minimum milliseconds between consecutive requests to a matching host.
    pub min_interval_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransformRule {
    pub pattern: String,
    pub action: TransformAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum TransformAction {
    /// Remove named query parameters (exact names, case-sensitive).
    StripQueryParams { names: Vec<String> },
    /// Replace the URL's host with `to`. Path/query preserved.
    RewriteHost { to: String },
    /// Upgrade `http://` to `https://`.
    ForceHttps,
    /// Remove the URL fragment (`#section`).
    StripFragment,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SecurityConfig {
    pub secret_detection: bool,
    /// Path component names that, when present anywhere in a canonicalized
    /// file path, cause file-read/list operations to be denied.
    pub blocked_paths: Vec<String>,
    /// Explicit allow list that overrides `blocked_paths`. Each entry is a
    /// tilde-expandable prefix; any file whose canonical path starts with one
    /// of these is allowed regardless of blocklist matches.
    #[serde(default)]
    pub allowed_paths: Vec<String>,
    pub host_audit: bool,
    /// Emit advisory `tracing::warn!` posture findings once at daemon startup
    /// (running as root, weak SSH config, world-writable data dir). Warn-only —
    /// never blocks boot. Default on (security-first); the heavier `borg doctor`
    /// host audit remains the on-demand deep check.
    #[serde(default = "default_startup_audit")]
    pub startup_audit: bool,
    /// Strip detected secrets from agent-generated output before it reaches
    /// channels, the TUI transcript, or logs. Pairs with input-side detection
    /// (`secret_detection`); this is the output-side counterpart. Default true
    /// (security-first). Operators can disable per-deploy via
    /// `security.output_redaction`.
    #[serde(default = "default_output_redaction")]
    pub output_redaction: bool,
    #[serde(default)]
    pub action_limits: crate::rate_guard::ActionLimits,
    #[serde(default = "default_gateway_action_limits")]
    pub gateway_action_limits: crate::rate_guard::ActionLimits,
    /// mTLS peer-cert verifier strategy. `Tofu` is the default; `Tailscale`
    /// is opt-in and binds pairs to a Tailscale node identity by
    /// cross-checking the peer IP.
    #[serde(default)]
    pub verifier: VerifierKind,
    /// KEK storage backend. `Auto` probes the OS keychain at first start
    /// and persists the resolved choice (`OsKeychain` or `File`).
    #[serde(default)]
    pub kek_backend: KekBackend,
    /// Per-stream byte cap on single-shot / PTY `run_shell` output retained for
    /// the model. A runaway command (`yes`, `cat` of a huge file, a chatty
    /// build) is otherwise collected into an unbounded buffer that can exhaust
    /// daemon memory and blow the model's context window. When output exceeds
    /// the cap the head and tail are kept and the middle is replaced by a
    /// `... N bytes omitted ...` marker; live streaming deltas are unaffected.
    /// `0` falls back to the 1 MiB default (never unbounded), matching
    /// `mcp.max_response_bytes`.
    ///
    /// The bound is *per stream*: a non-PTY command flooding both stdout and
    /// stderr can retain up to `2 ×` this value in the combined result. Set the
    /// cap with that headroom in mind. Persistent sessions (`action=start` /
    /// `poll`) drain through a separate offset-based buffer and are not governed
    /// by this knob.
    #[serde(default = "default_max_shell_output_bytes")]
    pub max_shell_output_bytes: usize,
    /// Pre-flight gate for outbound URLs (`web_fetch`, `browser.navigate`).
    #[serde(default)]
    pub url_policy: UrlPolicyConfig,
    /// Additionally confine scheduled `type=command` tasks (and their
    /// `pre_run_command`) in the platform sandbox — macOS Seatbelt, Linux
    /// bubblewrap — scoped to `$HOME` with `blocked_paths` denied.
    ///
    /// Default off, deliberately. `run_shell` itself only sandbox-wraps inside
    /// workspace-rooted sessions, so leaving this off is *parity* with the
    /// interactive path, not a weaker posture; turning it on retroactively
    /// confines automations that have been writing outside `$HOME` for months.
    ///
    /// The `ExecutionPolicy` and control-plane denials are NOT gated by this
    /// key. Those are the security boundary and always apply — an off-switch
    /// there would be an approval prompt by another name.
    #[serde(default)]
    pub scheduled_command_sandbox: bool,
    /// Whether this Borg may start processes on its host at all:
    /// `run_shell`, the `!` shell mode, scheduled `command` tasks, every
    /// `pre_run_command`, goal gates, agent-written scripts, `hooks.json`
    /// hooks and stdio MCP servers. On by default. A hosted Borg turns it
    /// off, so every action it takes goes through its organization's gateway.
    #[serde(default = "crate::config::media::default_true")]
    pub host_commands: bool,
    /// Global emergency stop (`borg pause` / `borg resume`). While true, the
    /// daemon starts no NEW work: scheduled-task dispatch is deferred,
    /// gateway/interactive turns get a "paused" notice, and heartbeat prompt
    /// injection is skipped. In-flight turns and internal maintenance keep
    /// running. Gates read this key straight from the settings DB (not this
    /// cached struct) so a pause takes effect on a live daemon immediately;
    /// see `crate::emergency_pause`.
    #[serde(default)]
    pub emergency_paused: bool,
    /// Allow the agent's own write tools (`apply_patch` in all its lanes) to
    /// modify agent-instruction files (AGENTS.md, CLAUDE.md, .cursorrules, …).
    /// Off by default: these files are injected into future system prompts, so
    /// a prompt-injected edit to one persists into every later turn. Reads are
    /// always allowed; the user can edit the files themselves.
    #[serde(default)]
    pub allow_instruction_writes: bool,
    /// Stop and ask the person before a tool call that writes, deletes or
    /// updates: a shell command that is not read-only, a file change, a click
    /// in the browser. Reading never asks. On by default. Off restores the
    /// earlier behaviour, where every allowed action runs at once and the
    /// sandbox and deny list are the only gate. See `crate::approval`.
    #[serde(default = "default_ask_before_changes")]
    pub ask_before_changes: bool,
    /// Base64-encoded Ed25519 public keys trusted to sign WASM plugin
    /// manifests. `borg plugin install` rejects any package whose publisher
    /// key is not in this list. Empty by default — operators must opt in.
    #[serde(default)]
    pub trusted_publisher_keys: Vec<String>,
    /// Publisher keys scheduled for retirement. While `sunset_at` is in the
    /// future, install still succeeds with a printed warning + audit row
    /// (`deprecated_key=true`); once `sunset_at` is reached, install is
    /// rejected. Keys here must also appear in `trusted_publisher_keys`
    /// (deprecation is a state on a trusted key, not a third trust tier).
    #[serde(default)]
    pub deprecated_publisher_keys: Vec<DeprecatedPublisherKey>,
}

/// One scheduled-retirement entry for a trusted publisher key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeprecatedPublisherKey {
    /// Base64-encoded Ed25519 verifying key (must also be in
    /// `trusted_publisher_keys`).
    pub key: String,
    /// Unix seconds after which install must reject this key.
    pub sunset_at: i64,
    /// Optional operator-facing reason printed in the warning at install.
    #[serde(default)]
    pub reason: Option<String>,
}

fn default_gateway_action_limits() -> crate::rate_guard::ActionLimits {
    crate::rate_guard::ActionLimits::gateway_defaults()
}

fn default_output_redaction() -> bool {
    true
}

fn default_ask_before_changes() -> bool {
    true
}

fn default_startup_audit() -> bool {
    true
}

/// Default per-stream `run_shell` output cap: 1 MiB, matching
/// `mcp.max_response_bytes` and the WASM sandbox `max_output_bytes`.
pub(crate) fn default_max_shell_output_bytes() -> usize {
    1024 * 1024
}

/// Credential *files* blocked by default, matched per path component with
/// dotted-family coverage (`.env` also covers `.env.local`). Directories come
/// from the sandbox crate's `CREDENTIAL_HOME_PATHS`, the list the host audit
/// also consumes (the sandbox backends deny its `SENSITIVE_HOME_PATHS` subset).
const DEFAULT_BLOCKED_FILES: &[&str] = &[
    ".env",
    // direnv file: not a dotted `.env.` family member, so it needs its own
    // entry to be covered.
    ".envrc",
    "credentials",
    "private_key",
    // SSH private keys copied outside ~/.ssh are otherwise readable.
    // Component-family matching also covers the `.pub` counterparts, which is
    // harmless (fail-secure).
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
];

/// The default `security.blocked_paths`: sensitive home directories followed
/// by credential file names.
pub fn default_blocked_paths() -> Vec<String> {
    sandbox::constants::CREDENTIAL_HOME_PATHS
        .iter()
        .chain(DEFAULT_BLOCKED_FILES)
        .map(|s| (*s).to_string())
        .collect()
}

impl SecurityConfig {
    /// Put the agent CLI login files back into `blocked_paths` when a stored
    /// list lacks them.
    ///
    /// A stored `security.blocked_paths` replaces the default list whole, so
    /// a list saved before these entries existed would leave another agent's
    /// login token readable and nobody chose that. They are therefore part of
    /// every effective list; `allowed_paths` is the way to lift one.
    pub fn keep_agent_login_files_blocked(&mut self) {
        for file in sandbox::constants::AGENT_CLI_LOGIN_FILES {
            if !self.blocked_paths.iter().any(|entry| entry == file) {
                self.blocked_paths.push((*file).to_string());
            }
        }
    }
}

/// Why a process was not started while `security.host_commands` is off.
pub const HOST_COMMANDS_OFF: &str =
    "running commands is turned off on this Borg (security.host_commands)";

impl Default for SecurityConfig {
    fn default() -> Self {
        Self {
            secret_detection: true,
            blocked_paths: default_blocked_paths(),
            allowed_paths: Vec::new(),
            host_audit: true,
            startup_audit: true,
            output_redaction: true,
            action_limits: crate::rate_guard::ActionLimits::default(),
            gateway_action_limits: crate::rate_guard::ActionLimits::gateway_defaults(),
            verifier: VerifierKind::Tofu,
            kek_backend: KekBackend::Auto,
            max_shell_output_bytes: default_max_shell_output_bytes(),
            url_policy: UrlPolicyConfig::default(),
            scheduled_command_sandbox: false,
            host_commands: true,
            emergency_paused: false,
            allow_instruction_writes: false,
            ask_before_changes: true,
            trusted_publisher_keys: Vec::new(),
            deprecated_publisher_keys: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifier_kind_round_trip_through_str() {
        // Real failure mode: a typo in `FromStr` (e.g. accepting "Tailscale"
        // case-sensitively) silently leaves the daemon on TOFU when the user
        // explicitly picked Tailscale. Round-trip every variant against the
        // canonical lowercase form and a mixed-case form.
        for (kind, canonical, mixed) in [
            (VerifierKind::Tofu, "tofu", "ToFu"),
            (VerifierKind::Tailscale, "tailscale", "TailScale"),
        ] {
            assert_eq!(kind.to_string(), canonical);
            assert_eq!(VerifierKind::from_str(canonical).unwrap(), kind);
            assert_eq!(VerifierKind::from_str(mixed).unwrap(), kind);
        }
        assert!(VerifierKind::from_str("nope").is_err());
    }

    #[test]
    fn asking_before_changes_is_on_unless_someone_turns_it_off() {
        // An install that predates the setting has no value stored for it,
        // and must come up asking rather than acting on its own.
        assert!(SecurityConfig::default().ask_before_changes);
        let stored_before_the_setting: SecurityConfig = serde_json::from_str("{}").unwrap();
        assert!(stored_before_the_setting.ask_before_changes);

        let mut config = crate::config::Config::default();
        config
            .apply_setting("security.ask_before_changes", "false")
            .unwrap();
        assert!(!config.security.ask_before_changes);
        assert!(config
            .apply_setting("security.ask_before_changes", "sometimes")
            .is_err());
    }

    #[test]
    fn verifier_kind_serde_round_trip() {
        // Persisted JSON must round-trip — tests pair this with the
        // settings_table apply path so a saved value comes back identical.
        for kind in [VerifierKind::Tofu, VerifierKind::Tailscale] {
            let s = serde_json::to_string(&kind).unwrap();
            let back: VerifierKind = serde_json::from_str(&s).unwrap();
            assert_eq!(back, kind);
        }
    }

    #[test]
    fn kek_backend_round_trip_through_str() {
        for (kind, canonical, mixed, alt) in [
            (KekBackend::Auto, "auto", "Auto", None),
            (
                KekBackend::OsKeychain,
                "os_keychain",
                "OS_KEYCHAIN",
                Some("os-keychain"),
            ),
            (KekBackend::File, "file", "File", None),
        ] {
            assert_eq!(kind.to_string(), canonical);
            assert_eq!(KekBackend::from_str(canonical).unwrap(), kind);
            assert_eq!(KekBackend::from_str(mixed).unwrap(), kind);
            if let Some(alt) = alt {
                // os_keychain accepts os-keychain and `keychain` as aliases —
                // necessary because shell/users will reach for either form.
                assert_eq!(KekBackend::from_str(alt).unwrap(), kind);
            }
        }
        assert_eq!(
            KekBackend::from_str("keychain").unwrap(),
            KekBackend::OsKeychain
        );
        assert!(KekBackend::from_str("nope").is_err());
    }

    #[test]
    fn kek_backend_default_is_auto() {
        // Install-time default. Must stay `Auto` so that fresh deploys probe
        // the keychain rather than locking themselves into `File` and
        // permanently posting `Reduced`.
        assert_eq!(KekBackend::default(), KekBackend::Auto);
    }

    #[test]
    fn security_config_defaults() {
        let cfg = SecurityConfig::default();
        assert!(cfg.secret_detection);
        assert!(cfg.host_audit);
        // Security-first default invariant. If a future change silently flips
        // this to false, fresh deploys would stop stripping secrets from
        // outgoing channel messages / TUI / logs without operator action.
        assert!(
            cfg.output_redaction,
            "output_redaction must default to true (security-first)"
        );
        // Security-first: instruction-file writes must stay opt-in, or a
        // prompt-injected AGENTS.md edit persists into every future turn.
        assert!(
            !cfg.allow_instruction_writes,
            "allow_instruction_writes must default to false"
        );
        assert_eq!(cfg.verifier, VerifierKind::Tofu);
        assert_eq!(cfg.kek_backend, KekBackend::Auto);
        assert_eq!(cfg.blocked_paths.len(), 18);
        // Every credential home directory is a manifest-level block, so the
        // tool layer and the host audit cannot drift apart.
        for dir in sandbox::constants::CREDENTIAL_HOME_PATHS {
            assert!(
                cfg.blocked_paths.contains(&(*dir).to_string()),
                "sandbox-denied dir {dir} missing from blocked_paths"
            );
        }
        assert!(cfg.blocked_paths.contains(&".ssh".to_string()));
        assert!(cfg.blocked_paths.contains(&".aws".to_string()));
        assert!(cfg.blocked_paths.contains(&".gnupg".to_string()));
        assert!(cfg.blocked_paths.contains(&".config/gh".to_string()));
        assert!(cfg.blocked_paths.contains(&".config/gcloud".to_string()));
        assert!(cfg.blocked_paths.contains(&".kube".to_string()));
        assert!(cfg.blocked_paths.contains(&".docker".to_string()));
        assert!(cfg.blocked_paths.contains(&".azure".to_string()));
        assert!(cfg.blocked_paths.contains(&".codex/auth.json".to_string()));
        assert!(cfg
            .blocked_paths
            .contains(&".claude/.credentials.json".to_string()));
        assert!(cfg.blocked_paths.contains(&".env".to_string()));
        assert!(cfg.blocked_paths.contains(&".envrc".to_string()));
        assert!(cfg.blocked_paths.contains(&"credentials".to_string()));
        assert!(cfg.blocked_paths.contains(&"private_key".to_string()));
        assert!(cfg.blocked_paths.contains(&"id_rsa".to_string()));
        assert!(cfg.blocked_paths.contains(&"id_ed25519".to_string()));
        assert!(cfg.allowed_paths.is_empty());
    }

    #[test]
    fn security_config_from_toml() {
        let toml_str = r#"
            secret_detection = false
            blocked_paths = [".ssh", ".env"]
            host_audit = false
        "#;
        let cfg: SecurityConfig = toml::from_str(toml_str).expect("parse");
        assert!(!cfg.secret_detection);
        assert!(!cfg.host_audit);
        assert_eq!(cfg.blocked_paths, vec![".ssh", ".env"]);
    }

    /// A list stored before the agent CLI login files became defaults must
    /// not leave them readable, and must not lose its own entries or order.
    #[test]
    fn a_stored_blocked_list_still_blocks_agent_cli_login_files() {
        let stored = r#"[".ssh", "my-secrets"]"#;
        let cfg = crate::config::Config::from_setting_rows([(
            "security.blocked_paths".to_string(),
            stored.to_string(),
        )]);
        assert_eq!(
            cfg.security.blocked_paths,
            [
                ".ssh",
                "my-secrets",
                ".codex/auth.json",
                ".claude/.credentials.json"
            ]
        );

        // A list that already names them is left as stored.
        let mut cfg = SecurityConfig::default();
        let before = cfg.blocked_paths.clone();
        cfg.keep_agent_login_files_blocked();
        assert_eq!(cfg.blocked_paths, before);
    }

    #[test]
    fn security_config_empty_blocked_paths() {
        let toml_str = r#"
            blocked_paths = []
        "#;
        let cfg: SecurityConfig = toml::from_str(toml_str).expect("parse");
        assert!(cfg.blocked_paths.is_empty());
        // other defaults still apply
        assert!(cfg.secret_detection);
    }

    #[test]
    fn security_config_output_redaction_toml_round_trip() {
        let toml_str = r#"output_redaction = false"#;
        let cfg: SecurityConfig = toml::from_str(toml_str).expect("parse");
        assert!(!cfg.output_redaction);
        // Unset field should still respect security-first default.
        let cfg_default: SecurityConfig = toml::from_str("").expect("parse");
        assert!(cfg_default.output_redaction);
    }

    #[test]
    fn security_config_allowed_paths() {
        let toml_str = r#"
            allowed_paths = ["~/work/.env", "/opt/secrets"]
        "#;
        let cfg: SecurityConfig = toml::from_str(toml_str).expect("parse");
        assert_eq!(cfg.allowed_paths.len(), 2);
    }

    #[test]
    fn tool_policy_config_defaults() {
        let cfg = ToolPolicyConfig::default();
        assert_eq!(cfg.profile, "full");
        assert!(cfg.allow.is_empty());
        assert!(cfg.deny.is_empty());
        assert_eq!(cfg.subagent_deny, vec!["schedule", "browser"]);
    }

    #[test]
    fn tool_policy_config_from_toml() {
        let toml_str = r#"
            profile = "minimal"
            allow = ["run_shell"]
            deny = ["browser"]
            subagent_deny = []
        "#;
        let cfg: ToolPolicyConfig = toml::from_str(toml_str).expect("parse");
        assert_eq!(cfg.profile, "minimal");
        assert_eq!(cfg.allow, vec!["run_shell"]);
        assert_eq!(cfg.deny, vec!["browser"]);
        assert!(cfg.subagent_deny.is_empty());
    }

    #[test]
    fn sandbox_config_defaults() {
        let cfg = SandboxConfig::default();
        assert!(cfg.enabled);
        assert_eq!(cfg.mode, "strict");
    }

    #[test]
    fn sandbox_config_from_toml() {
        let toml_str = r#"
            enabled = false
            mode = "permissive"
        "#;
        let cfg: SandboxConfig = toml::from_str(toml_str).expect("parse");
        assert!(!cfg.enabled);
        assert_eq!(cfg.mode, "permissive");
    }
}
