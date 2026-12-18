//! Files a Borg has published: taken out of its sandbox, kept in its home,
//! and served by its gateway at a link the owner can open or pass on.
//!
//! A publication is one file under `published/<id>/` in the Borg's home, so
//! it outlives the sandbox it was made in and travels with the home's
//! snapshots. The id is random and is the only thing that names it: nothing
//! lists publications, so a link is found by being given, not guessed.
//!
//! They are kept up to [`MAX_TOTAL_BYTES`] together. Past that the oldest
//! go, and their links with them.
//!
//! A link reaches the user through the model, and what the model reads may
//! pass a redactor on the way: one that takes ten digits in a row for a
//! phone number leaves `<PHONE_NUMBER>` in the middle of a hex id. So the
//! owner and the id are written in [`letters`], with no digit in either.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};

use crate::config::Config;

/// The path publications are served under: `/s/<owner>/<id>/<name>`, the
/// owner and the id in [`letters`].
pub const ROUTE_PREFIX: &str = "/s";
/// The owner segment of a link from a Borg nobody hosts.
pub const LOCAL_OWNER: &str = "local";
/// What every publication together may weigh. They are kept in the home,
/// and a hosted home is snapshotted whole.
pub const MAX_TOTAL_BYTES: u64 = 500 * 1024 * 1024;
/// What a publication's file is called on disk is its name and this. A
/// snapshot of the home leaves out files by name (`logs`, `cache`, `*.lock`),
/// and a published file must not be one of them whatever it is called.
const ON_DISK_SUFFIX: &str = ".pub";

/// Where this Borg keeps what it has published.
pub fn dir() -> Result<PathBuf> {
    Ok(Config::data_dir()?.join("published"))
}

/// The owner segment of this Borg's links: the hosted owner's id, so a link
/// names whose Borg holds the file, or [`LOCAL_OWNER`].
pub fn owner() -> String {
    crate::managed::hosted()
        .ok()
        .flatten()
        .map(|hosted| hosted.owner)
        .unwrap_or_else(|| LOCAL_OWNER.to_owned())
}

/// `bytes` in letters alone: each byte as two of `a` to `p`, high half
/// first. Nothing in it reads as a number, an address or a name.
pub fn letters(bytes: &[u8]) -> String {
    let letter = |half: u8| char::from(b'a' + half);
    bytes
        .iter()
        .flat_map(|byte| [letter(byte >> 4), letter(byte & 0xf)])
        .collect()
}

/// Whether `id` is one of ours: sixteen bytes in [`letters`] and nothing
/// else.
pub fn is_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// A file name that is safe as one URL segment and one directory entry:
/// the last component of `raw`, with anything outside `[A-Za-z0-9._-]`
/// replaced and no leading dot.
pub fn safe_name(raw: &str) -> String {
    let last = raw
        .rsplit(['/', '\\'])
        .find(|part| !part.is_empty())
        .unwrap_or_default();
    let cleaned: String = last
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let cleaned = cleaned.trim_start_matches('.');
    if cleaned.is_empty() {
        "file".to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Keep `bytes` as a new publication under `root`, named after `raw_name`.
/// Returns its id and the name it is served by. When the publications would
/// together pass [`MAX_TOTAL_BYTES`], the oldest are removed to make room.
pub fn store(root: &Path, raw_name: &str, bytes: &[u8]) -> Result<(String, String)> {
    let size = bytes.len() as u64;
    if size > MAX_TOTAL_BYTES {
        bail!(
            "published files may total {} MB; this one does not fit",
            MAX_TOTAL_BYTES / (1024 * 1024)
        );
    }
    make_room(root, size);
    let id = letters(uuid::Uuid::new_v4().as_bytes());
    let name = safe_name(raw_name);
    let dir = root.join(&id);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    std::fs::write(dir.join(on_disk(&name)), bytes).with_context(|| format!("write {name}"))?;
    Ok((id, name))
}

/// Take back a publication, as when no link to it could be given.
pub fn remove(root: &Path, id: &str) {
    if is_id(id) {
        let _ = std::fs::remove_dir_all(root.join(id));
    }
}

/// The file a link names, if this Borg published it. `id` and `name` come
/// from a URL, so both are checked before they touch the disk.
pub fn find(root: &Path, id: &str, name: &str) -> Option<PathBuf> {
    if !is_id(id) || name != safe_name(name) {
        return None;
    }
    let path = root.join(id).join(on_disk(name));
    path.is_file().then_some(path)
}

fn on_disk(name: &str) -> String {
    format!("{name}{ON_DISK_SUFFIX}")
}

/// The link to a publication. The base is `gateway.public_url` when the
/// Borg has one, and its own listener otherwise. The owner goes in as
/// [`letters`], which is how the route and whatever fronts a hosted Borg
/// read it back.
pub fn link(config: &Config, owner: &str, id: &str, name: &str) -> Result<String> {
    with_path(
        config,
        &[
            ROUTE_PREFIX.trim_start_matches('/'),
            &letters(owner.as_bytes()),
            id,
            name,
        ],
    )
}

/// The link to an app running in the sandbox on `port`:
/// `<base>/preview/<owner>/<port>/`, the base and the owner as in [`link`].
/// Whatever fronts a hosted Borg routes it to the sandbox's preview
/// listener.
pub fn preview_link(config: &Config, owner: &str, port: u16) -> Result<String> {
    with_path(
        config,
        &[
            PREVIEW_ROUTE_PREFIX.trim_start_matches('/'),
            &letters(owner.as_bytes()),
            &port.to_string(),
            // The trailing slash, so the app's relative links resolve under
            // the preview and not beside it.
            "",
        ],
    )
}

/// The path previews are served under: `/preview/<owner>/<port>/`.
pub const PREVIEW_ROUTE_PREFIX: &str = "/preview";

/// The base of this Borg's links with `segments` appended.
fn with_path(config: &Config, segments: &[&str]) -> Result<String> {
    let base = match config.gateway.public_url.as_deref().map(str::trim) {
        Some(url) if !url.is_empty() => url.to_owned(),
        _ => {
            let host = match config.gateway.host.as_str() {
                "0.0.0.0" | "::" | "" => "127.0.0.1".to_owned(),
                // A bare IPv6 address needs its brackets in a URL.
                host if host.contains(':') && !host.starts_with('[') => format!("[{host}]"),
                host => host.to_owned(),
            };
            format!("http://{host}:{}", config.gateway.port)
        }
    };
    let mut link = url::Url::parse(&base)
        .ok()
        .filter(|url| matches!(url.scheme(), "http" | "https") && url.has_host())
        .ok_or_else(|| anyhow!("gateway.public_url must be an http(s) URL to publish links"))?;
    link.set_query(None);
    link.set_fragment(None);
    link.path_segments_mut()
        .map_err(|()| anyhow!("gateway.public_url must be an http(s) URL to publish links"))?
        .pop_if_empty()
        .extend(segments);
    Ok(link.into())
}

/// Remove the oldest publications until `incoming` more bytes fit.
fn make_room(root: &Path, incoming: u64) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let mut publications: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let made = entry.metadata().ok()?.modified().ok()?;
            let path = entry.path();
            let size = std::fs::read_dir(&path)
                .ok()?
                .flatten()
                .filter_map(|file| file.metadata().ok())
                .map(|meta| meta.len())
                .sum();
            Some((made, size, path))
        })
        .collect();
    publications.sort();
    let mut held: u64 = publications.iter().map(|(_, size, _)| size).sum();
    for (_, size, path) in publications {
        if held + incoming <= MAX_TOTAL_BYTES {
            break;
        }
        tracing::info!(publication = %path.display(), "removing the oldest publication to make room");
        if std::fs::remove_dir_all(&path).is_ok() {
            held -= size;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_from_anywhere_becomes_one_safe_segment() {
        assert_eq!(safe_name("snake.html"), "snake.html");
        assert_eq!(
            safe_name("/workspace/out/Q3 report (final).pdf"),
            "Q3-report--final-.pdf"
        );
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name(".env"), "env");
        assert_eq!(safe_name("dir/"), "dir");
        assert_eq!(safe_name("///"), "file");
        assert_eq!(safe_name("a\\b\\c.txt"), "c.txt");
    }

    #[test]
    fn a_stored_file_is_found_only_by_its_own_id_and_name() {
        let root = tempfile::tempdir().unwrap();
        let (id, name) = store(root.path(), "/workspace/report.pdf", b"%PDF-").unwrap();
        assert!(is_id(&id), "{id}");
        assert_eq!(name, "report.pdf");
        assert_eq!(
            std::fs::read(find(root.path(), &id, &name).unwrap()).unwrap(),
            b"%PDF-"
        );

        assert!(find(root.path(), &id, "other.pdf").is_none());
        assert!(find(root.path(), &"a".repeat(32), &name).is_none());
        // Nothing from a URL walks out of the publication.
        assert!(find(root.path(), "..", &name).is_none());
        assert!(find(root.path(), &id, "../report.pdf").is_none());
        assert!(find(root.path(), &id, ".").is_none());
        assert!(find(root.path(), &id.to_uppercase(), &name).is_none());
    }

    #[test]
    fn the_same_name_published_twice_is_two_links() {
        let root = tempfile::tempdir().unwrap();
        let (first, _) = store(root.path(), "a.txt", b"1").unwrap();
        let (second, _) = store(root.path(), "a.txt", b"2").unwrap();
        assert_ne!(first, second);
        assert_eq!(
            std::fs::read(find(root.path(), &first, "a.txt").unwrap()).unwrap(),
            b"1"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_oldest_publication_goes_when_a_new_one_would_pass_the_total() {
        let root = tempfile::tempdir().unwrap();
        let (kept, _) = store(root.path(), "kept.txt", b"k").unwrap();
        let old = root.path().join("a".repeat(32));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::File::create(old.join("big.bin.pub"))
            .unwrap()
            .set_len(MAX_TOTAL_BYTES - 1)
            .unwrap();
        let long_ago = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1);
        std::fs::File::open(&old)
            .unwrap()
            .set_modified(long_ago)
            .unwrap();

        let (new, name) = store(root.path(), "one-more.txt", b"xy").unwrap();
        assert!(find(root.path(), &new, &name).is_some());
        assert!(!old.exists(), "the oldest publication made room");
        assert!(find(root.path(), &kept, "kept.txt").is_some());
    }

    #[test]
    fn a_published_file_is_never_one_a_snapshot_leaves_out() {
        let root = tempfile::tempdir().unwrap();
        for name in ["logs", "cache", "borg.db", "yarn.lock", "agent.sock"] {
            let (id, served) = store(root.path(), name, b"x").unwrap();
            assert_eq!(served, name);
            let kept = find(root.path(), &id, name).unwrap();
            let on_disk = kept.file_name().unwrap().to_str().unwrap();
            assert_eq!(on_disk, format!("{name}.pub"));
        }
    }

    #[test]
    fn a_publication_taken_back_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let (id, name) = store(root.path(), "a.txt", b"a").unwrap();
        remove(root.path(), &id);
        assert!(find(root.path(), &id, &name).is_none());
        // Only an id names what is removed.
        remove(root.path(), "..");
        assert!(root.path().exists());
    }

    #[test]
    fn letters_spell_any_bytes_without_a_digit() {
        assert_eq!(letters(b""), "");
        assert_eq!(letters(&[0x00, 0x0f, 0xf0, 0xff]), "aaappapp");
        assert_eq!(letters(b"local"), "gmgpgdgbgm");
        // A hex id that a redactor would cut a phone number out of.
        let spelled = letters(b"74235b1a9422312102dc");
        assert_eq!(spelled.len(), 40);
        assert!(spelled.bytes().all(|b| b.is_ascii_lowercase()), "{spelled}");
    }

    #[test]
    fn a_link_uses_the_public_address_when_there_is_one() {
        let mut config = Config::default();
        let id = "abcdefghijklmnopabcdefghijklmnop";
        assert_eq!(
            link(&config, LOCAL_OWNER, id, "a.html").unwrap(),
            format!("http://127.0.0.1:7842/s/gmgpgdgbgm/{id}/a.html")
        );
        config.gateway.host = "0.0.0.0".into();
        assert!(link(&config, LOCAL_OWNER, id, "a.html")
            .unwrap()
            .starts_with("http://127.0.0.1:"));
        config.gateway.host = "::1".into();
        assert!(link(&config, LOCAL_OWNER, id, "a.html")
            .unwrap()
            .starts_with("http://[::1]:7842/s/"));
        config.gateway.public_url = Some("https://agent.example.com/".into());
        assert_eq!(
            link(&config, "abc", id, "a.html").unwrap(),
            format!("https://agent.example.com/s/gbgcgd/{id}/a.html")
        );
        config.gateway.public_url = Some("https://example.com/borg/".into());
        assert_eq!(
            link(&config, "abc", id, "a.html").unwrap(),
            format!("https://example.com/borg/s/gbgcgd/{id}/a.html")
        );
        config.gateway.public_url = Some("agent.example.com".into());
        assert!(link(&config, "abc", id, "a.html").is_err());
    }

    #[test]
    fn a_preview_link_spells_the_owner_as_a_published_link_does() {
        let mut config = Config::default();
        config.gateway.public_url = Some("https://agent.example.com/".into());
        let id = "abcdefghijklmnopabcdefghijklmnop";
        let published = link(&config, "74235b1a", id, "a.html").unwrap();
        let preview = preview_link(&config, "74235b1a", 8000).unwrap();
        let owner = published
            .strip_prefix("https://agent.example.com/s/")
            .and_then(|rest| rest.split('/').next())
            .unwrap();
        assert_eq!(
            preview,
            format!("https://agent.example.com/preview/{owner}/8000/")
        );
        config.gateway.public_url = Some("https://example.com/borg".into());
        assert_eq!(
            preview_link(&config, "abc", 3000).unwrap(),
            "https://example.com/borg/preview/gbgcgd/3000/"
        );
        config.gateway.public_url = None;
        assert_eq!(
            preview_link(&config, LOCAL_OWNER, 3000).unwrap(),
            "http://127.0.0.1:7842/preview/gmgpgdgbgm/3000/"
        );
        config.gateway.public_url = Some("agent.example.com".into());
        assert!(preview_link(&config, "abc", 3000).is_err());
    }

    #[test]
    fn nothing_in_a_link_but_its_address_and_name_has_a_digit() {
        let root = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.gateway.public_url = Some("https://agent.example.com".into());
        // An owner that is a hex id with a phone number's worth of digits,
        // and one that is an address.
        for owner in ["74235b1a9422312102dc", "ana@example.com"] {
            let (id, name) = store(root.path(), "report.pdf", b"%PDF-").unwrap();
            let link = link(&config, owner, &id, &name).unwrap();
            let path = link
                .strip_prefix("https://agent.example.com/s/")
                .and_then(|rest| rest.strip_suffix("/report.pdf"))
                .unwrap_or_else(|| panic!("{link}"));
            assert!(
                path.bytes().all(|b| b.is_ascii_lowercase() || b == b'/'),
                "{link}"
            );
        }
    }
}
