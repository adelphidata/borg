//! Skill loading: reads bundled (compiled-in) and user (`~/.borg/skills/`)
//! SKILL.md files into [`Skill`] values, applies per-skill config + requirement
//! gating, runs the security audit on user skills, and deduplicates by name.
//! `reload_user_skills` re-scans disk eagerly so operators get a parse/audit
//! signal immediately rather than on the next turn.
//!
//! Name collisions are deterministic: directories load in path order, a
//! higher tier (built-in > project > user) shadows a lower one with a warning
//! that names both paths, and two skills of one directory that declare the
//! same name are both refused rather than one being picked at random.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::Result;
use tracing::{debug, trace, warn};

use crate::config::{Config, SkillsConfig};
use crate::security::sanitize::{self, ThreatLevel};
use crate::security::skill as skill_security;

use super::types::{check_requirements, parse_skill_md, Skill, SkillSource};
use super::{bundled_skill_content, BUNDLED_SKILLS, DEFAULT_ENABLED_SKILLS, MANDATORY_SKILLS};

/// Determine if a skill is disabled given config entries and the default-enabled list.
pub(super) fn is_skill_disabled(name: &str, skills_config: &SkillsConfig) -> bool {
    if MANDATORY_SKILLS.contains(&name) {
        return false;
    }
    match skills_config.entries.get(name) {
        Some(entry) => !entry.enabled, // explicit config wins
        None => !DEFAULT_ENABLED_SKILLS.contains(&name), // default off unless listed
    }
}

pub(super) fn load_builtin_skill(
    content: &str,
    resolved_creds: &std::collections::HashMap<String, String>,
    skills_config: &SkillsConfig,
) -> Result<Skill> {
    let (manifest, body) = parse_skill_md(content)?;
    let disabled = is_skill_disabled(&manifest.name, skills_config);
    let available =
        !disabled && check_requirements(&manifest.requires, &manifest.os, resolved_creds);
    Ok(Skill {
        manifest,
        body,
        source: SkillSource::BuiltIn,
        available,
        disabled,
        references: Vec::new(),
        scripts: Vec::new(),
    })
}

/// Resolve `path` and return it only if it stays inside `root`.
///
/// `root` must already be canonical. A skill directory is allowed to *be* a
/// symlink — that is how an author keeps a skill in a checkout elsewhere — but
/// an individual file beneath it must not point back out. Without this check a
/// `scripts/deploy.sh` symlinked at `/etc/cron.d/…`, or at another skill's
/// scripts directory, loads under this skill's name and runs with whatever
/// trust the operator granted it.
///
/// Returns `None` for anything that cannot be resolved (a broken symlink, a
/// racing delete) — unreadable is treated as not-contained, never as allowed.
pub(super) fn contained_path(root: &std::path::Path, path: &std::path::Path) -> Option<PathBuf> {
    let resolved = std::fs::canonicalize(path).ok()?;
    resolved.starts_with(root).then_some(resolved)
}

/// Read a skill's text file: a regular file of bounded size.
///
/// A project skill comes with a repository the user only cloned. A `SKILL.md`
/// that is a link to `/dev/zero`, or a named pipe, would otherwise be read
/// until memory runs out, or forever, before any security scan sees it.
pub(super) fn read_skill_file(path: &std::path::Path) -> std::io::Result<String> {
    use std::io::{Error, ErrorKind};

    if !std::fs::metadata(path)?.is_file() {
        return Err(Error::new(ErrorKind::InvalidInput, "not a regular file"));
    }
    let cap = crate::constants::MAX_SKILL_FILE_BYTES;
    let bytes = crate::tool_handlers::filesystem::read_bounded(path, cap)?.ok_or_else(|| {
        Error::new(
            ErrorKind::InvalidData,
            format!("larger than the {cap}-byte limit"),
        )
    })?;
    String::from_utf8(bytes).map_err(|e| Error::new(ErrorKind::InvalidData, e))
}

/// A loaded skill plus where it came from, so a name collision can be
/// reported by path rather than by name alone.
pub(super) struct Candidate {
    pub(super) skill: Skill,
    /// The skill directory; `None` for a built-in.
    pub(super) origin: Option<PathBuf>,
}

/// A skill that was not loaded because another of the same name outranks it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ShadowedSkill {
    pub(super) name: String,
    /// Directory of the skill that lost; `None` for a built-in.
    pub(super) dropped: Option<PathBuf>,
    /// Directory of the skill that won; `None` for a built-in.
    pub(super) winner: Option<PathBuf>,
    pub(super) winning_tier: SkillSource,
}

/// An on-disk skill that was found but not loaded, and why. Collected so a
/// reload can show the author the reason; a log line alone leaves a skill
/// that does not appear with no explanation on screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedSkill {
    /// The skill's directory.
    pub path: PathBuf,
    /// Why it was not loaded, in words the author can act on.
    pub reason: String,
}

fn origin_label(origin: Option<&PathBuf>) -> String {
    origin.map_or_else(|| "<built-in>".to_string(), |p| p.display().to_string())
}

/// Keep the first candidate per name. Candidates arrive in tier order
/// (built-in, then project, then user) and in path order within a tier, so
/// "first" is "highest tier, then lexicographically first directory". Every
/// loser is returned so the caller can say which path shadowed which.
pub(super) fn dedup_by_name(candidates: Vec<Candidate>) -> (Vec<Skill>, Vec<ShadowedSkill>) {
    let mut winners: Vec<Candidate> = Vec::with_capacity(candidates.len());
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut shadowed = Vec::new();
    for candidate in candidates {
        let name = candidate.skill.manifest.name.clone();
        match index.get(&name) {
            Some(&i) => shadowed.push(ShadowedSkill {
                name,
                dropped: candidate.origin,
                winner: winners[i].origin.clone(),
                winning_tier: winners[i].skill.source.clone(),
            }),
            None => {
                index.insert(name, winners.len());
                winners.push(candidate);
            }
        }
    }
    (winners.into_iter().map(|c| c.skill).collect(), shadowed)
}

/// Two directories in one tier directory that declare the same frontmatter
/// name have no sensible winner, so neither loads. Picking one would make
/// the catalog depend on directory names the author never meant as a rank.
fn refuse_same_dir_duplicates(loaded: &mut Vec<Candidate>, rejected: &mut Vec<RejectedSkill>) {
    let mut by_name: HashMap<&str, Vec<String>> = HashMap::new();
    for c in loaded.iter() {
        by_name
            .entry(c.skill.manifest.name.as_str())
            .or_default()
            .push(origin_label(c.origin.as_ref()));
    }
    let refused: std::collections::HashSet<String> = by_name
        .into_iter()
        .filter(|(_, paths)| paths.len() > 1)
        .map(|(name, paths)| {
            warn!(
                "Skill name '{name}' is declared by more than one directory ({}); none of them \
                 is loaded. Give each skill a unique name.",
                paths.join(", ")
            );
            name.to_string()
        })
        .collect();
    if refused.is_empty() {
        return;
    }
    loaded.retain(|c| {
        let name = &c.skill.manifest.name;
        if !refused.contains(name) {
            return true;
        }
        if let Some(path) = c.origin.clone() {
            rejected.push(RejectedSkill {
                path,
                reason: format!(
                    "another directory here also declares the name '{name}'; give each skill \
                     a unique name"
                ),
            });
        }
        false
    });
}

/// Load every skill directory under `dir`, tagging each with `source`.
///
/// Shared by the user tier (`~/.borg/skills/`) and the project tier
/// (`<workspace>/.borg/skills/`, `<workspace>/.agents/skills/`): both are
/// on-disk, author-controlled skills that must clear the same security scan.
///
/// Entries load in path order — `read_dir` order is whatever the filesystem
/// feels like, and the catalog must be the same on every machine.
fn load_skills_from_dir(
    dir: &std::path::Path,
    source: SkillSource,
    resolved_creds: &std::collections::HashMap<String, String>,
    skills_config: &SkillsConfig,
    out: &mut Vec<Candidate>,
    rejected: &mut Vec<RejectedSkill>,
) {
    if !dir.exists() {
        return;
    }
    let mut paths: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(entries) => entries.flatten().map(|e| e.path()).collect(),
        Err(e) => {
            warn!("Cannot read skills directory {}: {e}", dir.display());
            return;
        }
    };
    paths.sort();
    let mut loaded: Vec<Candidate> = Vec::new();
    let mut reject = |path: &std::path::Path, reason: String| {
        rejected.push(RejectedSkill {
            path: path.to_path_buf(),
            reason,
        });
    };
    for skill_dir in paths {
        let skill_file = skill_dir.join("SKILL.md");
        if skill_file.exists() {
            match read_skill_file(&skill_file) {
                Ok(content) => {
                    let dir_name = skill_dir
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string();
                    // Auto-installed copies of bundled skills (written by
                    // `install_default_skills`) are byte-identical to the
                    // embedded version. The bundled in-memory skill is
                    // already loaded above; loading the disk copy as a
                    // "user skill" would trigger noisy collision/env-var
                    // warnings for nothing. Skip silently.
                    if BUNDLED_SKILLS.iter().any(|(_, c)| content.as_str() == *c) {
                        // Auto-installed copy of a bundled skill;
                        // bundled in-memory version is already loaded.
                        continue;
                    }
                    match parse_skill_md(&content) {
                        Ok((manifest, mut body)) => {
                            let name = manifest.name.clone();

                            // Older auto-installed bundled copies remain on disk after
                            // built-in SKILL.md updates. Treat matching built-in
                            // directory/name pairs as bundled identity rather than
                            // noisy conflicting user skills.
                            if dir_name == name && bundled_skill_content(&name).is_some() {
                                trace!("Skipping bundled skill copy on disk for '{}'", name);
                                continue;
                            }

                            // Everything downstream keys off the
                            // frontmatter name — including the
                            // built-in-shadow check just above, which
                            // compares the two. A directory that
                            // disagrees loads fine but behaves as the
                            // name it declares, so an author editing
                            // `foo/` and seeing `bar` in the catalog
                            // has no way to connect the two. Warn, do
                            // not reject: existing skills must keep
                            // loading.
                            if dir_name != name {
                                warn!(
                                    "Skill directory '{dir_name}' declares name '{name}' \
                                         in its frontmatter; '{name}' is what the catalog, \
                                         invocation, and built-in shadowing all use. Rename \
                                         the directory to match."
                                );
                            }

                            // The directory itself may be a symlink into a
                            // checkout elsewhere; resolve it so supporting
                            // files can be tested against where they really
                            // load from, not where they were discovered.
                            let Ok(source_dir) = std::fs::canonicalize(&skill_dir) else {
                                warn!(
                                    "Skipping skill '{name}': cannot resolve {}",
                                    skill_dir.display()
                                );
                                reject(&skill_dir, "its directory cannot be resolved".into());
                                continue;
                            };

                            // References are loaded before validation so the
                            // security scan sees them too — an injection payload
                            // hides just as well in a reference file as in the body.
                            let mut references = Vec::new();
                            let mut references_bytes = 0;
                            let refs_dir = skill_dir.join("references");
                            if refs_dir.is_dir() {
                                if let Ok(ref_entries) = std::fs::read_dir(&refs_dir) {
                                    // Path order, so every machine drops the
                                    // same files when they do not all fit.
                                    let mut ref_paths: Vec<PathBuf> =
                                        ref_entries.flatten().map(|e| e.path()).collect();
                                    ref_paths.sort();
                                    for ref_path in ref_paths {
                                        if !ref_path.extension().is_some_and(|e| e == "md") {
                                            continue;
                                        }
                                        let Some(ref_path) = contained_path(&source_dir, &ref_path)
                                        else {
                                            warn!(
                                                "Skill '{name}': ignoring reference \
                                                     '{}' — it resolves outside the skill \
                                                     directory",
                                                ref_path.display()
                                            );
                                            continue;
                                        };
                                        match read_skill_file(&ref_path) {
                                            Ok(ref_content) => {
                                                references_bytes += ref_content.len();
                                                if references_bytes
                                                    > crate::constants::MAX_SKILL_REFERENCES_BYTES
                                                {
                                                    warn!(
                                                        "Skill '{name}': its references are \
                                                         over the total size limit; the rest \
                                                         are not loaded"
                                                    );
                                                    break;
                                                }
                                                let ref_name = ref_path
                                                    .file_name()
                                                    .unwrap_or_default()
                                                    .to_string_lossy()
                                                    .to_string();
                                                references.push((ref_name, ref_content));
                                            }
                                            Err(e) => warn!(
                                                "Skill '{name}': ignoring reference '{}': {e}",
                                                ref_path.display()
                                            ),
                                        }
                                    }
                                }
                            }

                            let skill_config = skills_config.entries.get(&name);
                            let outcome = skill_security::validate_user_skill(
                                &name,
                                &manifest,
                                &body,
                                &references,
                                &skill_file,
                                skill_config,
                            );
                            for f in &outcome.findings {
                                warn!("{}", f.message);
                            }
                            if !outcome.allowed {
                                debug!(
                                    "Skipping {source:?} skill '{name}' due to security findings"
                                );
                                let findings: Vec<&str> = outcome
                                    .findings
                                    .iter()
                                    .map(|f| f.message.as_str())
                                    .collect();
                                reject(
                                    &skill_dir,
                                    format!(
                                        "blocked by the security scan: {}",
                                        findings.join("; ")
                                    ),
                                );
                                continue;
                            }
                            if matches!(outcome.threat_level, ThreatLevel::Flagged { .. }) {
                                body = sanitize::wrap_with_injection_warning(&name, &body);
                            }

                            let mut scripts = Vec::new();
                            let scripts_dir = skill_dir.join("scripts");
                            if scripts_dir.is_dir() {
                                if let Ok(script_entries) = std::fs::read_dir(&scripts_dir) {
                                    for script_entry in script_entries.flatten() {
                                        // Defence in depth, not a boundary:
                                        // the agent runs skill scripts by path
                                        // through `run_shell`, which this does
                                        // not gate. It keeps a symlinked-out
                                        // script from being *advertised* as
                                        // part of the skill.
                                        match contained_path(&source_dir, &script_entry.path()) {
                                            Some(script) => scripts.push(script),
                                            None => warn!(
                                                "Skill '{name}': ignoring script '{}' \
                                                     — it resolves outside the skill \
                                                     directory",
                                                script_entry.path().display()
                                            ),
                                        }
                                    }
                                }
                            }

                            let disabled = is_skill_disabled(&manifest.name, skills_config);
                            let available = !disabled
                                && check_requirements(
                                    &manifest.requires,
                                    &manifest.os,
                                    resolved_creds,
                                );

                            loaded.push(Candidate {
                                skill: Skill {
                                    manifest,
                                    body,
                                    source: source.clone(),
                                    available,
                                    disabled,
                                    references,
                                    scripts,
                                },
                                origin: Some(skill_dir.clone()),
                            });
                            debug!("Loaded {source:?} skill: {name}");
                        }
                        // A skill its author wrote and that does not load is
                        // a fault to show, not a debug detail.
                        Err(e) => {
                            warn!("Skill {} is not loaded: {e:#}", skill_file.display());
                            reject(&skill_dir, format!("SKILL.md does not parse: {e:#}"));
                        }
                    }
                }
                Err(e) => {
                    warn!("Skipping skill {}: {e}", skill_file.display());
                    reject(&skill_dir, format!("SKILL.md cannot be read: {e:#}"));
                }
            }
        }
    }
    refuse_same_dir_duplicates(&mut loaded, rejected);
    out.extend(loaded);
}

/// Skill directories belonging to `workspace`, highest precedence first.
///
/// `.borg/skills/` is Borg's own; `.agents/skills/` is the cross-tool
/// convention, so a repo that already ships skills for another harness is
/// picked up without duplicating them.
///
/// The root is passed in rather than read from the process working
/// directory: `borgd` is long-lived and its cwd is not any session's
/// workspace, so reading the process cwd would load a different repo's
/// skills — or none — depending on where the daemon happened to start. A
/// session's workspace is fixed for the life of the conversation, which also
/// keeps the skill set (and the cached system-prompt prefix) byte-stable
/// across turns.
pub fn project_skills_dirs(workspace: &std::path::Path) -> Vec<PathBuf> {
    [".borg/skills", ".agents/skills"]
        .iter()
        .map(|rel| workspace.join(rel))
        .filter(|p| p.is_dir())
        .collect()
}

/// Returns the path to the user skills directory (`~/.borg/skills/`).
pub fn skills_dir() -> Result<PathBuf> {
    Config::skills_dir()
}

/// Install bundled skills to the filesystem at `data_dir/skills/<name>/SKILL.md`.
/// Skips any skill that already exists (preserving user customizations).
pub fn install_default_skills(data_dir: &std::path::Path) -> Result<usize> {
    let skills_dir = crate::paths::subdir(data_dir, crate::paths::BorgSubdir::Skills);
    let mut installed = 0;

    for &(name, content) in BUNDLED_SKILLS {
        let skill_dir = skills_dir.join(name);
        let skill_file = skill_dir.join("SKILL.md");

        if skill_file.exists() {
            continue;
        }

        std::fs::create_dir_all(&skill_dir)?;
        std::fs::write(&skill_file, content)?;
        installed += 1;
        debug!("Installed default skill: {name}");
    }

    Ok(installed)
}

/// Load all skills, built-in and user-authored.
///
/// Built-ins win on a name collision: an on-disk `SKILL.md` under a bundled
/// skill's name is skipped and the embedded copy is used. (The doc here used
/// to claim the opposite, which is how the `skills diff` output came to imply
/// that edits to a bundled skill were live.) A bundled skill's supporting
/// files — notably `scripts/` — still run from disk. Every other collision
/// is resolved by tier (project over user) and logged with both paths.
pub fn load_all_skills(
    resolved_creds: &std::collections::HashMap<String, String>,
    skills_config: &SkillsConfig,
    workspace: Option<&std::path::Path>,
) -> Result<Vec<Skill>> {
    load_all_skills_reporting(resolved_creds, skills_config, workspace).map(|(skills, _)| skills)
}

/// [`load_all_skills`], plus the on-disk skills that were found and not
/// loaded, each with its reason.
pub(super) fn load_all_skills_reporting(
    resolved_creds: &std::collections::HashMap<String, String>,
    skills_config: &SkillsConfig,
    workspace: Option<&std::path::Path>,
) -> Result<(Vec<Skill>, Vec<RejectedSkill>)> {
    let mut skills: Vec<Candidate> = Vec::new();
    let mut rejected: Vec<RejectedSkill> = Vec::new();

    {
        for &(_name, content) in BUNDLED_SKILLS {
            match load_builtin_skill(content, resolved_creds, skills_config) {
                Ok(skill) => {
                    skills.push(Candidate {
                        skill,
                        origin: None,
                    });
                }
                Err(e) => {
                    debug!("Failed to load built-in skill: {e}");
                }
            }
        }
    }

    // Project tier before the user tier: a repo that ships a skill is
    // describing how to work on *this* checkout, which is more specific than
    // a personal skill of the same name. Built-ins still win over both — a
    // repo must never be able to redefine `run_shell`-adjacent behavior by
    // name (`security::skill` hard-blocks that case as well).
    if let Some(workspace) = workspace.filter(|_| skills_config.project_discovery) {
        for dir in project_skills_dirs(workspace) {
            load_skills_from_dir(
                &dir,
                SkillSource::Project,
                resolved_creds,
                skills_config,
                &mut skills,
                &mut rejected,
            );
        }
    }

    let user_dir = skills_dir()?;
    load_skills_from_dir(
        &user_dir,
        SkillSource::User,
        resolved_creds,
        skills_config,
        &mut skills,
        &mut rejected,
    );

    let (skills, shadowed) = dedup_by_name(skills);
    for s in &shadowed {
        warn!(
            "Skill '{}' at {} is not loaded: the {:?} skill at {} has the same name and \
             outranks it. Rename one of them.",
            s.name,
            origin_label(s.dropped.as_ref()),
            s.winning_tier,
            origin_label(s.winner.as_ref()),
        );
    }
    Ok((skills, rejected))
}

/// Result of a [`reload_user_skills`] pass.
///
/// Per-session skills context is rebuilt from disk on every turn (the cache
/// in `SystemPromptCache` re-derives whenever the user request changes, and
/// is force-cleared by `on_config_reloaded`), so this function does **not**
/// mutate any process-global state. Its job is to (a) re-scan the on-disk
/// `~/.borg/skills/` directory eagerly so the operator gets a parse/audit
/// signal *now* instead of on the next turn, and (b) return counts the TUI
/// can render in a one-line summary.
///
/// Caller is responsible for kicking the config-watch broadcast (see
/// `notify_runtime_config_reload`) so live sessions invalidate their cached
/// skills prompt and re-render on the next turn.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SkillsReloadReport {
    /// Total skills loaded (built-in + user, post-dedup).
    pub total: usize,
    /// User skills loaded from `~/.borg/skills/`.
    pub user: usize,
    /// User skills that failed `check_requirements` (missing bin / env).
    pub user_unavailable: usize,
    /// Skills explicitly disabled via per-skill config.
    pub disabled: usize,
    /// User skills found on disk and not loaded, each with its reason.
    pub rejected: Vec<RejectedSkill>,
}

/// Re-scan user skills on disk and return a summary report.
///
/// See [`SkillsReloadReport`] for the contract — this function does not
/// touch any in-memory cache. The agent loop's per-turn skills load already
/// reads from disk; this exists so the operator can validate that a newly
/// dropped `~/.borg/skills/<name>/SKILL.md` parses, meets requirements,
/// and is reachable before the next turn fires.
pub fn reload_user_skills(
    resolved_creds: &std::collections::HashMap<String, String>,
    skills_config: &SkillsConfig,
) -> Result<SkillsReloadReport> {
    let (skills, rejected) = load_all_skills_reporting(resolved_creds, skills_config, None)?;
    let mut report = SkillsReloadReport {
        total: skills.len(),
        rejected,
        ..SkillsReloadReport::default()
    };
    for s in &skills {
        if matches!(s.source, SkillSource::User) {
            report.user += 1;
            if !s.available && !s.disabled {
                report.user_unavailable += 1;
            }
        }
        if s.disabled {
            report.disabled += 1;
        }
    }
    Ok(report)
}
