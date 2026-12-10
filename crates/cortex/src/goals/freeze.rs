//! Frozen paths: the files a quality gate reads, pinned when it is added.
//!
//! A gate is the one check a goal cannot talk its way past, but the agent can
//! still satisfy it by rewriting the test it runs. `/goal gate add --freeze
//! tests cargo test` records a digest of every file in `tests`; when one
//! differs at a turn boundary the gate fails without running, whatever the
//! command would have said, and names the file.
//!
//! A file the check itself writes there counts too. The command runs the
//! agent's code, so "the check did it" is no proof that the agent did not; the
//! agent is told to remove the file, which lets the gate run again.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Most files and folders one frozen path may hold. The digests are recomputed
/// at every turn boundary, so a whole repository is refused rather than made
/// slow.
const MAX_ENTRIES: usize = 5_000;
/// Most bytes one frozen path may hold, for the same reason.
const MAX_BYTES: u64 = 128 * 1024 * 1024;

const ADDED: &str = " (added)";

/// Most changed files named to the agent for one gate.
const MAX_NAMED: usize = 20;

/// Directory entries that change when the check merely runs, or a file manager
/// looks. They hold no test. Python would run a planted `__pycache__`, so a
/// gate with frozen paths runs with that folder out of reach: see
/// [`NO_PYTHON_CACHE`].
const IGNORED_NAMES: &[&str] = &[".git", "__pycache__", ".pytest_cache", ".DS_Store"];

/// Environment for the command of a gate that freezes something. Python looks
/// for its caches below this path instead of next to the source; it can hold
/// none, so every module is compiled from the source that was digested.
pub(crate) const NO_PYTHON_CACHE: (&str, &str) = ("PYTHONPYCACHEPREFIX", "/dev/null/borg");

/// One path a gate depends on, with the content it had when the gate was added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrozenPath {
    /// The path as the user typed it.
    pub name: String,
    /// The same path, absolute.
    pub path: PathBuf,
    /// Digest of each file by its path below `path`; for a single file, one
    /// entry under the empty path.
    pub files: BTreeMap<String, String>,
}

/// Split the text after `/goal gate add` into the paths to freeze and the
/// command, which stays verbatim. `--freeze` is only read in front of the
/// command, and takes a quoted path when the path has spaces.
pub fn parse_gate_spec(spec: &str) -> Result<(Vec<String>, &str)> {
    let mut names = Vec::new();
    let mut rest = spec.trim();
    while let Some(after) = rest
        .strip_prefix("--freeze")
        .filter(|after| after.is_empty() || after.starts_with([' ', '\t', '=']))
    {
        let after = after.trim_start_matches([' ', '\t', '=']);
        let (name, tail) = match after.chars().next().filter(|c| matches!(c, '"' | '\'')) {
            Some(quote) => after[1..]
                .split_once(quote)
                .context("the path after --freeze has an opening quote but no closing one")?,
            None => after.split_once(char::is_whitespace).unwrap_or((after, "")),
        };
        if name.is_empty() {
            bail!("--freeze needs a path: /goal gate add --freeze <path> <command>");
        }
        names.push(name.to_string());
        rest = tail.trim_start();
    }
    if rest.is_empty() {
        bail!("gate command must not be empty");
    }
    Ok((names, rest))
}

/// The text [`parse_gate_spec`] reads back as `frozen` and `command`.
pub fn gate_spec(frozen: &[FrozenPath], command: &str) -> String {
    let mut spec = String::new();
    for FrozenPath { name, .. } in frozen {
        let quote = match name {
            n if !n.contains(char::is_whitespace) => "",
            n if n.contains('"') => "'",
            _ => "\"",
        };
        spec.push_str(&format!("--freeze {quote}{name}{quote} "));
    }
    spec + command
}

/// Record the current content of `names`, relative ones read from `cwd`.
pub async fn freeze(names: Vec<String>, cwd: Option<PathBuf>) -> Result<Vec<FrozenPath>> {
    tokio::task::spawn_blocking(move || {
        names
            .into_iter()
            .map(|name| {
                let path = PathBuf::from(shellexpand::tilde(&name).as_ref());
                let path = match &cwd {
                    _ if path.is_absolute() => path,
                    Some(cwd) => cwd.join(path),
                    None => bail!("this session has no folder; give --freeze an absolute path"),
                };
                let files = digests(&path).with_context(|| format!("cannot freeze {name}"))?;
                Ok(FrozenPath { name, path, files })
            })
            .collect()
    })
    .await
    .context("freezing the gate's paths was interrupted")?
}

/// What differs from the content recorded in `frozen`, one line per file. A
/// path that can no longer be read counts as changed: nobody has checked it.
pub(crate) async fn changes(frozen: Vec<FrozenPath>) -> Vec<String> {
    if frozen.is_empty() {
        return Vec::new();
    }
    let checked =
        tokio::task::spawn_blocking(move || frozen.iter().flat_map(FrozenPath::changes).collect());
    checked.await.unwrap_or_else(|e| {
        tracing::warn!("goal gate: checking the frozen paths failed: {e}");
        vec![format!("the frozen paths could not be checked: {e}")]
    })
}

impl FrozenPath {
    fn changes(&self) -> Vec<String> {
        let now = match digests(&self.path) {
            Ok(now) => now,
            Err(e) => return vec![format!("{} (cannot be read: {e:#})", self.name)],
        };
        let shown = |file: &str| match file {
            "" => self.name.clone(),
            _ => format!("{}/{file}", self.name.trim_end_matches('/')),
        };
        let edited = self
            .files
            .iter()
            .filter_map(|(file, was)| match now.get(file) {
                None => Some(format!("{} (missing)", shown(file))),
                Some(is) if is != was => Some(format!("{} (changed)", shown(file))),
                Some(_) => None,
            });
        let added = now
            .keys()
            .filter(|file| !self.files.contains_key(*file))
            .map(|file| shown(file) + ADDED);
        edited.chain(added).collect()
    }
}

/// [`changes`] without the files that were only added: what to hold against a
/// command that just ran. A check may leave output behind, but not rewrite
/// what it read.
pub(crate) async fn rewrites(frozen: Vec<FrozenPath>) -> Vec<String> {
    let mut changes = changes(frozen).await;
    changes.retain(|change| !change.ends_with(ADDED));
    changes
}

/// What the agent is told when frozen files changed, in place of the output of
/// the command. `outcome` says what became of the command.
pub(crate) fn changes_message(outcome: &str, changes: &[String]) -> String {
    let mut list = changes[..changes.len().min(MAX_NAMED)].join("\n  ");
    if changes.len() > MAX_NAMED {
        list.push_str(&format!("\n  and {} more", changes.len() - MAX_NAMED));
    }
    format!(
        "{outcome} It depends on files that are frozen, and they \
         differ from when the gate was set:\n  {list}\n\
         Restore what was changed or is missing and remove what was added, then \
         make the check pass by changing the code it checks."
    )
}

/// Digest of the file at `path`, or of every file below it.
fn digests(path: &Path) -> Result<BTreeMap<String, String>> {
    let mut walk = Walk {
        files: BTreeMap::new(),
        entries_left: MAX_ENTRIES,
        bytes_left: MAX_BYTES,
        open_dirs: Vec::new(),
    };
    walk.add(path, Path::new(""))?;
    Ok(walk.files)
}

struct Walk {
    files: BTreeMap<String, String>,
    entries_left: usize,
    bytes_left: u64,
    /// Real paths of the folders the walk is inside of, to stop at a link that
    /// leads back into one of them.
    open_dirs: Vec<PathBuf>,
}

impl Walk {
    /// Links are followed, because the check reads through them, and where a
    /// link points is recorded as well.
    fn add(&mut self, path: &Path, relative: &Path) -> Result<()> {
        let too_big = "too much to freeze; name the files or the folder the check reads";
        self.entries_left = self.entries_left.checked_sub(1).context(too_big)?;

        let key = match relative.to_str() {
            Some(key) => key.to_string(),
            None => relative
                .as_os_str()
                .as_encoded_bytes()
                .escape_ascii()
                .to_string(),
        };
        let mut digest = String::new();
        if std::fs::symlink_metadata(path)?.is_symlink() {
            digest = format!("-> {} ", std::fs::read_link(path)?.display());
            self.files.insert(key.clone(), digest.clone());
        }
        // A link to nothing has no content, only a target.
        let Ok(meta) = std::fs::metadata(path) else {
            return Ok(());
        };
        if meta.is_file() {
            self.bytes_left = self.bytes_left.checked_sub(meta.len()).context(too_big)?;
            let content = std::fs::read(path)?;
            digest.push_str(&crate::util::hex::hex_encode(&Sha256::digest(content)));
            self.files.insert(key, digest);
        } else if meta.is_dir() {
            let real = path.canonicalize()?;
            if self.open_dirs.contains(&real) {
                return Ok(());
            }
            self.open_dirs.push(real);
            for entry in std::fs::read_dir(path)? {
                let name = entry?.file_name();
                if !IGNORED_NAMES.iter().any(|ignored| name == *ignored) {
                    self.add(&path.join(&name), &relative.join(&name))?;
                }
            }
            self.open_dirs.pop();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gate_spec_splits_into_paths_and_a_verbatim_command() {
        type Case = (&'static str, &'static [&'static str], &'static str);
        let cases: &[Case] = &[
            ("cargo test -- --freeze", &[], "cargo test -- --freeze"),
            ("--freeze tests cargo test", &["tests"], "cargo test"),
            (
                "--freeze a.py  --freeze=b.py python 'a.py' \"x  y\"",
                &["a.py", "b.py"],
                "python 'a.py' \"x  y\"",
            ),
            ("--freeze \"my tests\" make", &["my tests"], "make"),
            ("--freezer on", &[], "--freezer on"),
        ];
        for (spec, names, command) in cases {
            let (got_names, got_command) = parse_gate_spec(spec).unwrap();
            assert_eq!(got_names, *names, "{spec}");
            assert_eq!(got_command, *command, "{spec}");
            // What the list shows can be typed back in.
            let frozen: Vec<FrozenPath> = got_names
                .iter()
                .map(|name| FrozenPath {
                    name: name.clone(),
                    path: PathBuf::new(),
                    files: BTreeMap::new(),
                })
                .collect();
            let shown = gate_spec(&frozen, got_command);
            assert_eq!(parse_gate_spec(&shown).unwrap(), (got_names, got_command));
        }
        for bad in [
            "",
            "--freeze",
            "--freeze tests",
            "--freeze 'tests cargo test",
        ] {
            assert!(parse_gate_spec(bad).is_err(), "{bad:?}");
        }
    }

    /// Every way to alter a frozen tree is seen; running the check is not one.
    #[tokio::test]
    async fn any_edit_below_a_frozen_folder_is_seen_and_caches_are_not() {
        let dir = tempfile::tempdir().unwrap();
        let tests = dir.path().join("tests");
        std::fs::create_dir_all(tests.join("unit")).unwrap();
        std::fs::write(tests.join("unit/a.py"), "assert f() == 1").unwrap();
        std::fs::write(tests.join("b.py"), "assert g() == 2").unwrap();
        let cwd = Some(dir.path().to_path_buf());
        let frozen = freeze(vec!["tests".into()], cwd.clone()).await.unwrap();
        let seen = || changes(frozen.clone());
        assert!(seen().await.is_empty());

        std::fs::create_dir(tests.join("__pycache__")).unwrap();
        std::fs::write(tests.join("__pycache__/a.pyc"), "x").unwrap();
        assert!(seen().await.is_empty(), "caches");
        // Outside the cache folder Python imports it like a source file.
        std::fs::write(tests.join("helper.pyc"), "x").unwrap();
        assert_eq!(seen().await, ["tests/helper.pyc (added)"]);
        std::fs::remove_file(tests.join("helper.pyc")).unwrap();

        std::fs::write(tests.join("unit/a.py"), "assert f() == 2").unwrap();
        assert_eq!(seen().await, ["tests/unit/a.py (changed)"]);
        std::fs::write(tests.join("unit/a.py"), "assert f() == 1").unwrap();
        assert!(seen().await.is_empty(), "restored");

        std::fs::rename(tests.join("b.py"), tests.join("c.py")).unwrap();
        assert_eq!(seen().await, ["tests/b.py (missing)", "tests/c.py (added)"]);
        std::fs::remove_dir_all(&tests).unwrap();
        let gone = seen().await;
        assert!(gone[0].starts_with("tests (cannot be read"), "{gone:?}");

        assert!(freeze(vec!["tests".into()], cwd).await.is_err(), "missing");
        assert!(
            freeze(vec!["tests".into()], None).await.is_err(),
            "no folder"
        );
    }

    /// The check reads through a linked folder, so an edit behind the link is
    /// an edit, and a link that leads back up does not trap the walk.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_edit_behind_a_linked_folder_is_seen() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let (tests, shared) = (dir.path().join("tests"), dir.path().join("shared"));
        std::fs::create_dir(&tests).unwrap();
        std::fs::create_dir(&shared).unwrap();
        std::fs::write(shared.join("expected.json"), "1").unwrap();
        symlink("../shared", tests.join("fixtures")).unwrap();
        symlink("..", tests.join("up")).unwrap();
        let frozen = freeze(vec!["tests".into()], Some(dir.path().into()))
            .await
            .unwrap();
        assert!(changes(frozen.clone()).await.is_empty());

        std::fs::write(shared.join("expected.json"), "2").unwrap();
        let seen = changes(frozen).await;
        assert!(
            seen.contains(&"tests/fixtures/expected.json (changed)".to_string()),
            "{seen:?}"
        );
    }
}
