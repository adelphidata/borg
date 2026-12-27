//! Share links: how someone with no account opens one artifact.
//!
//! A link is `<base>/a/<token>`. The token is the whole credential: 256
//! random bits, written as [`crate::published::letters`]. Only its hash is
//! stored, so the links that exist cannot be read back out of the database.
//! A link shows one version, or the newest when it was made to follow the
//! artifact; it can run out, and its owner can take it back.
//!
//! Making a link is the owner's act, in the apps. Nothing here is reachable
//! from the model's tools.

use std::path::Path;

use anyhow::Result;
use rand::RngExt;
use sha2::{Digest, Sha256};

use super::Kind;
use crate::config::Config;
use crate::db::{ArtifactRow, ArtifactShareRow, Database, NewArtifactShare};

/// The path share links are served under: `/a/<token>`.
pub const ROUTE_PREFIX: &str = "/a";
/// The path the owner's own machine opens an artifact under: `/a/o/<id>`.
pub const OWNER_ROUTE_PREFIX: &str = "/a/o";
/// The random bytes of a token.
const TOKEN_BYTES: usize = 32;
/// The links of one artifact that may stand at once.
pub const MAX_LIVE_LINKS: usize = 20;
/// The longest a link may be made to last.
pub const MAX_EXPIRY_DAYS: u32 = 365;
const DAY_SECS: i64 = 24 * 60 * 60;

/// A new token. It is shown once, in the link, and never stored.
fn new_token() -> String {
    let mut bytes = [0u8; TOKEN_BYTES];
    rand::rng().fill(&mut bytes);
    crate::published::letters(&bytes)
}

/// Whether `token` has the shape of one of ours. A link comes from outside,
/// so this is checked before anything is looked up.
pub fn is_token(token: &str) -> bool {
    token.len() == TOKEN_BYTES * 2 && token.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// What a token is stored and looked up as.
fn token_hash(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// What a link is made with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewShare {
    /// The version to show and keep showing. `None` follows the newest.
    pub version: Option<i64>,
    /// How long the link lasts. `None` lasts until it is taken back.
    pub expires_in_days: Option<u32>,
}

/// Why no link was made, in words for the person who asked.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refused {
    #[error("there is no such view")]
    NoArtifact,
    #[error("that version is no longer kept")]
    NoVersion,
    #[error("a link lasts at most {MAX_EXPIRY_DAYS} days")]
    TooLong,
    #[error("this view has {MAX_LIVE_LINKS} links already; take one back first")]
    TooMany,
}

/// A link that was just made. `token` is in no other place: lose it and the
/// link cannot be shown again, only taken back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Made {
    pub share: ArtifactShareRow,
    pub token: String,
}

/// Make a link to `artifact_id` at `now`.
pub async fn create(
    db: &Database,
    root: &Path,
    artifact_id: &str,
    new: &NewShare,
    now: i64,
) -> Result<Result<Made, Refused>> {
    if new
        .expires_in_days
        .is_some_and(|days| days > MAX_EXPIRY_DAYS)
    {
        return Ok(Err(Refused::TooLong));
    }
    // A link to a version that is gone would open nothing.
    if super::content(db, root, artifact_id, new.version)
        .await?
        .is_none()
    {
        let known =
            super::store::is_id(artifact_id) && db.get_artifact(artifact_id).await?.is_some();
        return Ok(Err(if known {
            Refused::NoVersion
        } else {
            Refused::NoArtifact
        }));
    }
    let standing = listed(db, artifact_id, now)
        .await?
        .iter()
        .filter(|link| link.opens)
        .count();
    if standing >= MAX_LIVE_LINKS {
        return Ok(Err(Refused::TooMany));
    }
    let token = new_token();
    let share = db
        .insert_artifact_share(
            &NewArtifactShare {
                id: &super::store::new_id(),
                artifact_id,
                token_hash: &token_hash(&token),
                version: new.version,
                password_hash: None,
                allow_requests: false,
                // A day count of zero is a link that never opens: one day
                // is the least a link lasts.
                expires_at: new
                    .expires_in_days
                    .map(|days| now + i64::from(days.max(1)) * DAY_SECS),
            },
            now,
        )
        .await?;
    Ok(Ok(Made { share, token }))
}

/// A link of an artifact, and whether it opens anything now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub share: ArtifactShareRow,
    /// Not taken back, not run out, and the version it shows is still kept.
    pub opens: bool,
}

/// Every link of `artifact_id`, the newest first.
pub async fn listed(db: &Database, artifact_id: &str, now: i64) -> Result<Vec<Listed>> {
    let shares = db.list_artifact_shares(artifact_id).await?;
    // Only the newest versions are kept: a link to one that was dropped
    // opens nothing, though nobody took it back.
    let kept: Vec<i64> = db
        .list_artifact_versions(artifact_id)
        .await?
        .iter()
        .map(|held| held.version)
        .collect();
    Ok(shares
        .into_iter()
        .map(|share| Listed {
            opens: share.is_live(now)
                && share.version.is_none_or(|version| kept.contains(&version)),
            share,
        })
        .collect())
}

/// What a link opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    pub share: ArtifactShareRow,
    pub artifact: ArtifactRow,
    pub kind: Kind,
    /// The version shown.
    pub version: i64,
    /// The title that version was saved under.
    pub title: String,
    pub content: Vec<u8>,
}

/// What `token` opens at `now`, or `None`. A token that never was, a link
/// taken back, one that ran out and one whose artifact or version is gone
/// are all the same nothing: whoever holds a dead link learns no more than
/// whoever guessed.
pub async fn open(db: &Database, root: &Path, token: &str, now: i64) -> Result<Option<Opened>> {
    if !is_token(token) {
        return Ok(None);
    }
    let Some(share) = db.artifact_share_by_token_hash(&token_hash(token)).await? else {
        return Ok(None);
    };
    if !share.is_live(now) {
        return Ok(None);
    }
    let Some(saved) = super::saved(db, root, &share.artifact_id, share.version).await? else {
        return Ok(None);
    };
    Ok(Some(Opened {
        share,
        artifact: saved.artifact,
        kind: saved.kind,
        version: saved.version,
        title: saved.title,
        content: saved.content,
    }))
}

/// Where this Borg's links start, and who can reach that.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reach {
    /// The base of a link, with no slash at its end.
    pub base: String,
    /// Whether someone on another machine can open a link under it.
    pub public: bool,
}

/// `gateway.public_url` when the person set one, else the running tunnel's
/// address, else the gateway's own listener, which only this machine (or its
/// network) reaches.
pub fn reach(config: &Config) -> Reach {
    let public = config
        .gateway
        .public_url
        .clone()
        .filter(|url| !url.trim().is_empty())
        .or_else(crate::subscriptions::manage::tunnel_url);
    match public {
        Some(base) => Reach {
            base: base.trim().trim_end_matches('/').to_owned(),
            public: true,
        },
        None => Reach {
            base: local_base(config),
            public: false,
        },
    }
}

/// Whether `host` is the gateway's word for every address of the machine.
/// The same spellings the gateway binds as a wildcard.
fn is_every_address(host: &str) -> bool {
    matches!(host, "" | "0.0.0.0" | "::" | "[::]" | "*")
}

/// The gateway as this machine reaches it.
fn local_base(config: &Config) -> String {
    let host = match config.gateway.host.trim() {
        host if is_every_address(host) => "127.0.0.1".to_owned(),
        // A bare IPv6 address needs its brackets in a URL.
        host if host.contains(':') && !host.starts_with('[') => format!("[{host}]"),
        host => host.to_owned(),
    };
    format!("http://{host}:{}", config.gateway.port)
}

/// The link that carries `token`.
pub fn link(reach: &Reach, token: &str) -> String {
    format!("{}{ROUTE_PREFIX}/{token}", reach.base)
}

/// The start of the address the owner's own machine opens an artifact at,
/// with no link made. `None` where the route would refuse it: the gateway
/// listens on one address that is not this machine's own, or the settings
/// give this Borg an address others can reach (see
/// [`owner_route_is_open`]).
pub fn owner_base(config: &Config) -> Option<String> {
    let host = config.gateway.host.trim();
    let local =
        is_every_address(host) || matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]");
    let public = config
        .gateway
        .public_url
        .as_deref()
        .is_some_and(|url| !url.trim().is_empty());
    (local && !public).then(|| format!("{}{OWNER_ROUTE_PREFIX}", local_base(config)))
}

/// Whether the owner's own address may answer at all.
///
/// It answers the machine Borg runs on and nobody else, and it tells the
/// two apart by where a request comes from. A tunnel or a proxy in front of
/// Borg makes a request from outside come from this machine too, and not
/// every one of them marks what it forwards. So while this Borg can be
/// reached from outside, the address answers nobody: a share link is the
/// way in, and it can be taken back.
pub fn owner_route_is_open(config: &Config) -> bool {
    !reach(config).public
}

/// The address of artifact `id` under [`owner_base`].
pub fn owner_link(base: &str, id: &str) -> String {
    format!("{base}/{id}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifacts;

    const NOW: i64 = 1_800_000_000;

    struct Bench {
        db: Database,
        root: tempfile::TempDir,
        artifact: ArtifactRow,
    }

    impl Bench {
        async fn new() -> Self {
            let db = Database::test_db().await;
            let root = tempfile::tempdir().unwrap();
            let artifact = artifacts::create(&db, root.path(), "s1", Kind::View, "Sales", b"one")
                .await
                .unwrap();
            Self { db, root, artifact }
        }

        async fn share(&self, new: NewShare) -> Made {
            create(&self.db, self.root.path(), &self.artifact.id, &new, NOW)
                .await
                .unwrap()
                .unwrap()
        }

        async fn open(&self, token: &str, now: i64) -> Option<Opened> {
            open(&self.db, self.root.path(), token, now).await.unwrap()
        }

        async fn next_version(&self, content: &[u8]) {
            self.next_version_titled("Sales", content).await;
        }

        async fn next_version_titled(&self, title: &str, content: &[u8]) {
            let row = self
                .db
                .get_artifact(&self.artifact.id)
                .await
                .unwrap()
                .unwrap();
            artifacts::add_version(&self.db, self.root.path(), &row, title, content)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn a_link_opens_the_version_it_was_made_for_and_only_its_token_does() {
        let bench = Bench::new().await;
        let made = bench
            .share(NewShare {
                version: Some(1),
                expires_in_days: None,
            })
            .await;
        assert!(is_token(&made.token), "{}", made.token);
        bench
            .next_version_titled("Sales: the draft nobody saw", b"two")
            .await;

        let opened = bench.open(&made.token, NOW + 5).await.expect("the link");
        assert_eq!(
            (opened.version, opened.content.as_slice()),
            (1, &b"one"[..])
        );
        assert_eq!(opened.kind, Kind::View);
        // The title is the one that version had. A later title is later
        // work, and whoever holds this link was not given it.
        assert_eq!(opened.title, "Sales");
        let following = bench.share(NewShare::default()).await;
        let newest = bench.open(&following.token, NOW + 5).await.unwrap();
        assert_eq!(newest.title, "Sales: the draft nobody saw");

        // The token is not in the database: what is stored does not open.
        let stored = token_hash(&made.token);
        assert_ne!(stored, made.token);
        assert!(bench.open(&stored, NOW).await.is_none());
        // Another token of the right shape, a short one and an odd one open
        // nothing.
        let mut other = made.token.clone().into_bytes();
        other[0] = if other[0] == b'a' { b'b' } else { b'a' };
        for wrong in [
            String::from_utf8(other).unwrap(),
            "abc".to_owned(),
            format!("{}'", &made.token[1..]),
        ] {
            assert!(bench.open(&wrong, NOW).await.is_none(), "{wrong}");
        }
    }

    #[tokio::test]
    async fn a_link_that_follows_the_artifact_shows_the_newest_version() {
        let bench = Bench::new().await;
        let made = bench.share(NewShare::default()).await;
        assert_eq!(bench.open(&made.token, NOW).await.unwrap().version, 1);
        bench.next_version(b"two").await;
        let opened = bench.open(&made.token, NOW).await.unwrap();
        assert_eq!(
            (opened.version, opened.content.as_slice()),
            (2, &b"two"[..])
        );
    }

    #[tokio::test]
    async fn a_link_runs_out_and_can_be_taken_back() {
        let bench = Bench::new().await;
        let week = bench
            .share(NewShare {
                version: None,
                expires_in_days: Some(7),
            })
            .await;
        assert_eq!(week.share.expires_at, Some(NOW + 7 * DAY_SECS));
        assert!(bench
            .open(&week.token, NOW + 7 * DAY_SECS - 1)
            .await
            .is_some());
        assert!(bench.open(&week.token, NOW + 7 * DAY_SECS).await.is_none());

        let open_ended = bench.share(NewShare::default()).await;
        assert!(bench
            .open(&open_ended.token, NOW + 400 * DAY_SECS)
            .await
            .is_some());
        assert!(bench
            .db
            .revoke_artifact_share(&open_ended.share.id, NOW + 10)
            .await
            .unwrap());
        assert!(bench.open(&open_ended.token, NOW + 11).await.is_none());
        // Taken back once: the second time there is nothing to take back,
        // and the time of the first stays.
        assert!(!bench
            .db
            .revoke_artifact_share(&open_ended.share.id, NOW + 99)
            .await
            .unwrap());
        let rows = bench
            .db
            .list_artifact_shares(&bench.artifact.id)
            .await
            .unwrap();
        let row = rows.iter().find(|r| r.id == open_ended.share.id).unwrap();
        assert_eq!(row.revoked_at, Some(NOW + 10));
    }

    #[tokio::test]
    async fn a_link_dies_with_its_artifact_and_with_its_version() {
        let bench = Bench::new().await;
        let pinned = bench
            .share(NewShare {
                version: Some(1),
                expires_in_days: None,
            })
            .await;
        let opens = |listed: Vec<Listed>| -> Vec<(Option<i64>, bool)> {
            listed
                .iter()
                .map(|link| (link.share.version, link.opens))
                .collect()
        };
        let id = bench.artifact.id.clone();
        assert_eq!(
            opens(listed(&bench.db, &id, NOW).await.unwrap()),
            [(Some(1), true)]
        );
        // Past the versions kept, the first one goes, and its link with it.
        for _ in 0..artifacts::MAX_VERSIONS {
            bench.next_version(b"more").await;
        }
        assert!(bench.open(&pinned.token, NOW).await.is_none());
        // Nobody took it back, and it is still not a link that opens: the
        // owner is not shown it as one, and it takes no place among the
        // links a view may have.
        assert_eq!(
            opens(listed(&bench.db, &id, NOW).await.unwrap()),
            [(Some(1), false)]
        );
        for _ in 0..MAX_LIVE_LINKS {
            bench.share(NewShare::default()).await;
        }
        for link in bench.db.list_artifact_shares(&id).await.unwrap() {
            if link.version.is_none() {
                bench.db.revoke_artifact_share(&link.id, NOW).await.unwrap();
            }
        }

        let following = bench.share(NewShare::default()).await;
        assert!(bench.open(&following.token, NOW).await.is_some());
        artifacts::delete(&bench.db, bench.root.path(), &bench.artifact.id)
            .await
            .unwrap();
        assert!(bench.open(&following.token, NOW).await.is_none());
        assert!(bench
            .db
            .list_artifact_shares(&bench.artifact.id)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn a_link_to_nothing_or_for_too_long_is_not_made() {
        let bench = Bench::new().await;
        let ask = |id: String, new: NewShare| {
            let (db, root) = (&bench.db, bench.root.path());
            async move { create(db, root, &id, &new, NOW).await.unwrap() }
        };
        let id = bench.artifact.id.clone();
        assert_eq!(
            ask("nothing".to_owned(), NewShare::default()).await,
            Err(Refused::NoArtifact)
        );
        assert_eq!(
            ask(artifacts::store::new_id(), NewShare::default()).await,
            Err(Refused::NoArtifact)
        );
        assert_eq!(
            ask(
                id.clone(),
                NewShare {
                    version: Some(9),
                    expires_in_days: None
                }
            )
            .await,
            Err(Refused::NoVersion)
        );
        assert_eq!(
            ask(
                id.clone(),
                NewShare {
                    version: None,
                    expires_in_days: Some(MAX_EXPIRY_DAYS + 1)
                }
            )
            .await,
            Err(Refused::TooLong)
        );
        // Zero days is one day, not a link that is dead when it is made.
        let shortest = ask(
            id.clone(),
            NewShare {
                version: None,
                expires_in_days: Some(0),
            },
        )
        .await
        .unwrap();
        assert_eq!(shortest.share.expires_at, Some(NOW + DAY_SECS));
    }

    #[tokio::test]
    async fn an_artifact_has_so_many_live_links_and_a_dead_one_makes_room() {
        let bench = Bench::new().await;
        let mut made = Vec::new();
        for _ in 0..MAX_LIVE_LINKS {
            made.push(bench.share(NewShare::default()).await);
        }
        let full = create(
            &bench.db,
            bench.root.path(),
            &bench.artifact.id,
            &NewShare::default(),
            NOW,
        )
        .await
        .unwrap();
        assert_eq!(full, Err(Refused::TooMany));
        bench
            .db
            .revoke_artifact_share(&made[0].share.id, NOW)
            .await
            .unwrap();
        bench.share(NewShare::default()).await;
        // Every token is its own.
        let tokens: std::collections::BTreeSet<&str> =
            made.iter().map(|m| m.token.as_str()).collect();
        assert_eq!(tokens.len(), MAX_LIVE_LINKS);
    }

    #[tokio::test]
    async fn an_opening_is_counted_when_the_caller_says_so() {
        let bench = Bench::new().await;
        let made = bench.share(NewShare::default()).await;
        bench
            .db
            .note_artifact_share_opened(&made.share.id, NOW + 3)
            .await
            .unwrap();
        bench
            .db
            .note_artifact_share_opened(&made.share.id, NOW + 8)
            .await
            .unwrap();
        let rows = bench
            .db
            .list_artifact_shares(&bench.artifact.id)
            .await
            .unwrap();
        assert_eq!(
            (rows[0].open_count, rows[0].last_opened_at),
            (2, Some(NOW + 8))
        );
    }

    #[test]
    fn a_link_starts_at_the_address_the_person_set_then_the_tunnel_then_this_machine() {
        let mut config = Config::default();
        config.gateway.host = "0.0.0.0".to_owned();
        config.gateway.port = 7842;
        let local = reach(&config);
        // No tunnel runs in a unit test unless another test set one.
        if crate::subscriptions::manage::tunnel_url().is_none() {
            assert_eq!(
                local,
                Reach {
                    base: "http://127.0.0.1:7842".to_owned(),
                    public: false
                }
            );
        }
        config.gateway.public_url = Some(" https://borg.example.com/ ".to_owned());
        let public = reach(&config);
        assert_eq!(
            public,
            Reach {
                base: "https://borg.example.com".to_owned(),
                public: true
            }
        );
        let token = "a".repeat(64);
        assert_eq!(
            link(&public, &token),
            format!("https://borg.example.com/a/{token}")
        );
        // While others can reach this Borg, a request from this machine may
        // be one a tunnel passed on: the owner's own address is shut, and
        // none is shown.
        assert!(!owner_route_is_open(&config));
        assert_eq!(owner_base(&config), None);
        config.gateway.public_url = Some("  ".to_owned());
        let base = owner_base(&config).unwrap();
        assert_eq!(owner_link(&base, "abcd"), "http://127.0.0.1:7842/a/o/abcd");
        if crate::subscriptions::manage::tunnel_url().is_none() {
            assert!(owner_route_is_open(&config));
        }
    }

    #[test]
    fn the_owner_has_an_address_only_where_the_gateway_answers_this_machine() {
        let at = |host: &str| {
            let mut config = Config::default();
            config.gateway.host = host.to_owned();
            config.gateway.port = 7842;
            owner_base(&config)
        };
        for (host, base) in [
            ("127.0.0.1", "http://127.0.0.1:7842/a/o"),
            ("0.0.0.0", "http://127.0.0.1:7842/a/o"),
            ("localhost", "http://localhost:7842/a/o"),
            ("::1", "http://[::1]:7842/a/o"),
            ("::", "http://127.0.0.1:7842/a/o"),
            // Every spelling the gateway takes for "all addresses".
            ("[::]", "http://127.0.0.1:7842/a/o"),
            ("*", "http://127.0.0.1:7842/a/o"),
        ] {
            assert_eq!(at(host).as_deref(), Some(base), "{host}");
        }
        // A gateway on one other address refuses its own machine's
        // loopback, so no address is given for it.
        for host in ["192.168.1.20", "borg.example.com"] {
            assert_eq!(at(host), None, "{host}");
        }
    }
}
