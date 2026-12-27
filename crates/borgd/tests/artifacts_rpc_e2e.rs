//! `Artifacts` RPCs end to end against a real (temporary) data directory:
//! rows go through `Database::open` and content through the store on disk,
//! exactly as in the daemon.
//!
//! A process-wide mutex serialises the tests: `BORG_HOME` is per process.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::await_holding_lock)]

use std::sync::Mutex;

use borgd::grpc::artifacts::ArtifactsSvc;
use cortex::artifacts::{self, share, store, Kind};
use cortex::db::{ArtifactRow, Database};
use protocols::artifacts::artifacts_server::Artifacts;
use protocols::artifacts::{
    ArtifactContentRequest, ArtifactId, CreateShareRequest, Empty, ListArtifactsRequest, ShareId,
};
use tonic::{Code, Request};

static SERIAL: Mutex<()> = Mutex::new(());

struct Env {
    _tmp: tempfile::TempDir,
    db: Database,
    root: std::path::PathBuf,
}

async fn env() -> Env {
    let tmp = tempfile::tempdir().unwrap();
    // SAFETY: tests in this binary are serialised by SERIAL.
    unsafe { std::env::set_var("BORG_HOME", tmp.path()) };
    let db = Database::open().await.unwrap();
    let root = store::dir().unwrap();
    assert!(
        root.starts_with(tmp.path()),
        "the store must be in the scratch home"
    );
    Env {
        _tmp: tmp,
        db,
        root,
    }
}

impl Env {
    async fn view(&self, session: &str, title: &str, content: &str) -> ArtifactRow {
        artifacts::create(
            &self.db,
            &self.root,
            session,
            Kind::View,
            title,
            content.as_bytes(),
        )
        .await
        .unwrap()
    }
}

fn list(session_id: &str, limit: i32) -> Request<ListArtifactsRequest> {
    Request::new(ListArtifactsRequest {
        session_id: session_id.to_owned(),
        limit,
    })
}

fn id(id: &str) -> Request<ArtifactId> {
    Request::new(ArtifactId { id: id.to_owned() })
}

fn content_of(id: &str, version: i64) -> Request<ArtifactContentRequest> {
    Request::new(ArtifactContentRequest {
        id: id.to_owned(),
        version,
    })
}

/// The list is every conversation's views, or one conversation's, and a
/// limit a caller sends is honoured: the apps ask for one row to learn
/// whether there is any view at all.
#[tokio::test]
async fn the_list_is_all_views_or_one_conversations_and_honours_the_limit() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let sales = env.view("s1", "Sales", "{}").await;
    let costs = env.view("s2", "Costs", "{}").await;

    let all = ArtifactsSvc.list_artifacts(list("", 0)).await.unwrap();
    let mut ids: Vec<_> = all
        .into_inner()
        .artifacts
        .into_iter()
        .map(|a| a.id)
        .collect();
    ids.sort();
    let mut expected = vec![sales.id.clone(), costs.id.clone()];
    expected.sort();
    assert_eq!(ids, expected);

    let one = ArtifactsSvc.list_artifacts(list(" s2 ", 0)).await.unwrap();
    let one = one.into_inner().artifacts;
    assert_eq!(one.len(), 1);
    assert_eq!(
        (
            one[0].id.as_str(),
            one[0].title.as_str(),
            one[0].kind.as_str()
        ),
        (costs.id.as_str(), "Costs", "view")
    );
    assert_eq!(one[0].session_id, "s2");
    assert_eq!(one[0].version, 1);

    let first = ArtifactsSvc.list_artifacts(list("", 1)).await.unwrap();
    assert_eq!(first.into_inner().artifacts.len(), 1);
}

/// Each version keeps its own content and the title it was made under; a
/// version of 0 is the newest.
#[tokio::test]
async fn a_version_reads_back_with_its_own_content_and_title() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let first = env.view("s1", "Draft", r#"{"n":1}"#).await;
    artifacts::add_version(&env.db, &env.root, &first, "Sales", br#"{"n":2}"#)
        .await
        .unwrap()
        .expect("the view is there");

    let detail = ArtifactsSvc
        .get_artifact(id(&first.id))
        .await
        .unwrap()
        .into_inner();
    let summary = detail.summary.expect("a summary");
    assert_eq!((summary.title.as_str(), summary.version), ("Sales", 2));
    let versions: Vec<_> = detail
        .versions
        .iter()
        .map(|v| (v.version, v.title.as_str(), v.bytes))
        .collect();
    assert_eq!(versions, [(2, "Sales", 7), (1, "Draft", 7)]);

    for (asked, version, title, content) in [
        (0, 2, "Sales", r#"{"n":2}"#),
        (2, 2, "Sales", r#"{"n":2}"#),
        (1, 1, "Draft", r#"{"n":1}"#),
    ] {
        let got = ArtifactsSvc
            .get_artifact_content(content_of(&first.id, asked))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            (got.version, got.title.as_str(), got.content.as_str()),
            (version, title, content),
            "asked for version {asked}"
        );
        assert_eq!(got.kind, "view");
    }
}

/// An id that names nothing, an id that is not the shape of one, and a
/// version that was never made all answer "not found" and nothing else: a
/// caller learns nothing about the disk from an id it made up.
#[tokio::test]
async fn what_is_not_there_is_not_found_on_every_call() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let view = env.view("s1", "Sales", "{}").await;
    let unknown = store::new_id();

    for bad in [unknown.as_str(), "../../borg.db", "", "a/b"] {
        let got = ArtifactsSvc.get_artifact(id(bad)).await.unwrap_err();
        assert_eq!(got.code(), Code::NotFound, "get {bad:?}");
        let got = ArtifactsSvc
            .get_artifact_content(content_of(bad, 0))
            .await
            .unwrap_err();
        assert_eq!(got.code(), Code::NotFound, "content {bad:?}");
        let got = ArtifactsSvc.delete_artifact(id(bad)).await.unwrap_err();
        assert_eq!(got.code(), Code::NotFound, "delete {bad:?}");
    }

    let got = ArtifactsSvc
        .get_artifact_content(content_of(&view.id, 9))
        .await
        .unwrap_err();
    assert_eq!(got.code(), Code::NotFound);
    // None of the refusals touched the view that is there.
    assert!(ArtifactsSvc
        .get_artifact_content(content_of(&view.id, 1))
        .await
        .is_ok());
}

/// A delete removes the row, every version and the content on disk, and
/// leaves other views alone.
#[tokio::test]
async fn a_delete_removes_the_view_and_its_content_and_no_other() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let gone = env.view("s1", "Sales", "{}").await;
    let kept = env.view("s1", "Costs", r#"{"kept":true}"#).await;
    assert!(env.root.join(&gone.id).is_dir());

    ArtifactsSvc.delete_artifact(id(&gone.id)).await.unwrap();

    let again = ArtifactsSvc.get_artifact(id(&gone.id)).await.unwrap_err();
    assert_eq!(again.code(), Code::NotFound);
    assert!(
        !env.root.join(&gone.id).exists(),
        "the content must leave the disk with the row"
    );
    let twice = ArtifactsSvc
        .delete_artifact(id(&gone.id))
        .await
        .unwrap_err();
    assert_eq!(twice.code(), Code::NotFound);

    let left = ArtifactsSvc
        .list_artifacts(list("s1", 0))
        .await
        .unwrap()
        .into_inner()
        .artifacts;
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].id, kept.id);
    let content = ArtifactsSvc
        .get_artifact_content(content_of(&kept.id, 0))
        .await
        .unwrap()
        .into_inner();
    assert_eq!(content.content, r#"{"kept":true}"#);
}

/// A page comes back as the model wrote it, with the policy its frame must
/// carry. The policy is the settings of the moment: a host the owner allows
/// after a page was made counts for it. A view carries no policy.
#[tokio::test]
async fn a_page_comes_with_the_policy_of_the_moment_and_a_view_with_none() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let html = "<!doctype html><h1>Clock</h1><script>tick()</script>";
    let page = artifacts::create(
        &env.db,
        &env.root,
        "s1",
        Kind::Page,
        "Clock",
        html.as_bytes(),
    )
    .await
    .unwrap();
    let view = env.view("s1", "Sales", "{}").await;

    let read = |id: String| async move {
        ArtifactsSvc
            .get_artifact_content(content_of(&id, 0))
            .await
            .unwrap()
            .into_inner()
    };

    let closed = read(page.id.clone()).await;
    assert_eq!(
        (closed.kind.as_str(), closed.content.as_str()),
        ("page", html)
    );
    assert!(
        closed.policy.contains("default-src 'none'"),
        "{}",
        closed.policy
    );
    assert!(
        closed.policy.contains("connect-src 'none'"),
        "{}",
        closed.policy
    );
    assert!(!closed.policy.contains("https://"), "{}", closed.policy);

    env.db
        .set_setting("artifacts.page_allowed_hosts", "cdn.example.com")
        .await
        .unwrap();
    let open = read(page.id.clone()).await;
    assert!(
        open.policy
            .contains("script-src 'unsafe-inline' 'unsafe-eval' https://cdn.example.com;"),
        "{}",
        open.policy
    );

    assert_eq!(read(view.id.clone()).await.policy, "");
}

#[tokio::test]
async fn the_decision_catalog_lists_the_providers_and_says_what_the_settings_lack() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let catalog = || async {
        ArtifactsSvc
            .get_decision_catalog(Request::new(protocols::artifacts::Empty {}))
            .await
            .unwrap()
            .into_inner()
    };

    // Nothing asked for: nothing is wrong, and nothing is ready.
    let off = catalog().await;
    let ids: Vec<&str> = off.providers.iter().map(|p| p.id.as_str()).collect();
    assert_eq!(ids, ["typesafe", "custom"]);
    assert_eq!((off.ready, off.problem.as_str()), (false, ""));
    let custom = &off.providers[1];
    // The custom provider's key is filed apart from the chat provider's.
    assert_eq!(custom.key_id, "decision-custom");
    assert!(custom.needs_base_url && custom.default_model.is_empty());
    assert!(!off.providers[0].needs_base_url);
    assert_eq!(off.providers[0].default_model, "jev-1.16.0");

    env.db
        .set_setting("decision.provider", "custom")
        .await
        .unwrap();
    let no_address = catalog().await;
    assert!(!no_address.ready);
    assert_eq!(
        no_address.problem,
        "the custom decision model needs an address"
    );

    env.db
        .set_setting("decision.base_url", "http://127.0.0.1:9")
        .await
        .unwrap();
    let ready = catalog().await;
    assert_eq!((ready.ready, ready.problem.as_str()), (true, ""));

    // A key saved under the provider's own name is seen.
    assert!(!ready.providers[1].has_key || std::env::var("DECISION_API_KEY").is_ok());
    env.db
        .set_setting(
            "credentials.decision-custom",
            r#"{"type":"literal","value":"dk-test"}"#,
        )
        .await
        .unwrap();
    assert!(catalog().await.providers[1].has_key);
}

fn share_of(artifact_id: &str, version: i64, expires_in_days: i32) -> Request<CreateShareRequest> {
    Request::new(CreateShareRequest {
        artifact_id: artifact_id.to_owned(),
        version,
        expires_in_days,
        password: String::new(),
        allow_requests: false,
    })
}

/// A link is made to take requests only on request, and the reach says
/// whether one can be: the owner's switch and a decision model, both.
#[tokio::test]
async fn a_link_takes_requests_when_asked_and_the_reach_says_when_it_can() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let sales = env.view("s1", "Sales", "{}").await;
    let reach = || async {
        let reach = ArtifactsSvc
            .get_share_reach(Request::new(Empty {}))
            .await
            .unwrap()
            .into_inner();
        (reach.requests_possible, reach.requests_offered)
    };
    assert_eq!(reach().await, (false, false));
    env.db
        .set_setting("artifacts.viewer_requests_enabled", "true")
        .await
        .unwrap();
    // Switched on, with nothing to answer: not offered.
    assert_eq!(reach().await, (false, false));
    env.db
        .set_setting("decision.provider", "custom")
        .await
        .unwrap();
    env.db
        .set_setting("decision.base_url", "http://127.0.0.1:9")
        .await
        .unwrap();
    assert_eq!(reach().await, (true, true));
    env.db
        .set_setting("artifacts.viewer_requests_enabled", "false")
        .await
        .unwrap();
    assert_eq!(reach().await, (true, false));

    let mut asks = share_of(&sales.id, 0, 7);
    asks.get_mut().allow_requests = true;
    let made = ArtifactsSvc.create_share(asks).await.unwrap().into_inner();
    assert!(made.share.unwrap().allow_requests);
    let plain = ArtifactsSvc
        .create_share(share_of(&sales.id, 0, 7))
        .await
        .unwrap()
        .into_inner();
    assert!(!plain.share.unwrap().allow_requests);
    let listed = ArtifactsSvc
        .list_shares(id(&sales.id))
        .await
        .unwrap()
        .into_inner()
        .shares;
    assert_eq!(
        listed
            .iter()
            .map(|link| link.allow_requests)
            .collect::<Vec<_>>(),
        [false, true]
    );
}

/// A link made with a password keeps a hash of it, says that it has one,
/// and gives the password back nowhere.
#[tokio::test]
async fn a_link_made_with_a_password_says_so_and_keeps_only_a_hash() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let sales = env.view("s1", "Sales", "{}").await;
    let with = |password: &str| {
        let mut request = share_of(&sales.id, 0, 7);
        request.get_mut().password = password.to_owned();
        request
    };

    let made = ArtifactsSvc
        .create_share(with("open sesame"))
        .await
        .unwrap()
        .into_inner();
    assert!(made.share.as_ref().unwrap().has_password);
    assert!(!format!("{made:?}").contains("sesame"), "{made:?}");
    let plain = ArtifactsSvc
        .create_share(share_of(&sales.id, 0, 7))
        .await
        .unwrap()
        .into_inner();
    assert!(!plain.share.unwrap().has_password);

    let listed = ArtifactsSvc
        .list_shares(id(&sales.id))
        .await
        .unwrap()
        .into_inner()
        .shares;
    // The newest first: the plain link, then the one with a password.
    assert_eq!(
        listed
            .iter()
            .map(|link| link.has_password)
            .collect::<Vec<_>>(),
        [false, true]
    );
    assert!(!format!("{listed:?}").contains("sesame"));
    let rows = env.db.list_artifact_shares(&sales.id).await.unwrap();
    let stored = rows
        .iter()
        .find_map(|row| row.password_hash.clone())
        .expect("a hash is kept");
    assert!(!stored.contains("sesame"), "{stored}");
    assert!(share::password_matches(&stored, "open sesame"));
    assert!(!share::password_matches(&stored, "open"));

    // A password longer than a link takes is refused, not cut.
    let too_long = ArtifactsSvc
        .create_share(with(&"a".repeat(share::MAX_PASSWORD_CHARS + 1)))
        .await
        .unwrap_err();
    assert_eq!(too_long.code(), Code::InvalidArgument);
    assert!(too_long.message().contains("128"), "{}", too_long.message());
}

/// A link is made on request, its address is given once, and it opens what
/// it was made for until it is taken back.
#[tokio::test]
async fn a_link_is_made_listed_opened_and_taken_back() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let sales = env.view("s1", "Sales", "{}").await;

    let reach = ArtifactsSvc
        .get_share_reach(Request::new(Empty {}))
        .await
        .unwrap()
        .into_inner();
    assert!(reach.enabled);
    assert_eq!(reach.default_expiry_days, 7);
    assert_eq!(reach.max_expiry_days, 365);

    let made = ArtifactsSvc
        .create_share(share_of(&sales.id, 1, 7))
        .await
        .unwrap()
        .into_inner();
    let link = made.share.clone().unwrap();
    assert!(link.live);
    assert_eq!(link.version, 1);
    assert_eq!(link.expires_at - link.created_at, 7 * 24 * 60 * 60);
    // The address starts where the reach says and ends in the token.
    let token = made
        .url
        .strip_prefix(&format!("{}/a/", reach.base_url))
        .expect("the link starts at the reach");
    assert!(share::is_token(token), "{token}");

    // The token opens the view; it is in the answer and not in the list.
    let now = chrono::Utc::now().timestamp();
    let opened = share::open(&env.db, &env.root, token, now)
        .await
        .unwrap()
        .expect("the link opens");
    assert_eq!(opened.artifact.id, sales.id);
    let listed = ArtifactsSvc
        .list_shares(id(&sales.id))
        .await
        .unwrap()
        .into_inner()
        .shares;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, link.id);
    assert!(!format!("{listed:?}").contains(token));

    ArtifactsSvc
        .revoke_share(Request::new(ShareId {
            id: link.id.clone(),
        }))
        .await
        .unwrap();
    assert!(share::open(&env.db, &env.root, token, now)
        .await
        .unwrap()
        .is_none());
    let listed = ArtifactsSvc
        .list_shares(id(&sales.id))
        .await
        .unwrap()
        .into_inner()
        .shares;
    assert!(!listed[0].live && listed[0].revoked_at > 0);
    // Taking it back again is no error: it opens nothing either way.
    ArtifactsSvc
        .revoke_share(Request::new(ShareId { id: link.id }))
        .await
        .unwrap();

    // A link with no end and one that follows the artifact say so with 0.
    let open_ended = ArtifactsSvc
        .create_share(share_of(&sales.id, 0, 0))
        .await
        .unwrap()
        .into_inner()
        .share
        .unwrap();
    assert_eq!((open_ended.version, open_ended.expires_at), (0, 0));
}

/// What cannot be shared is refused in words, each with its own code.
#[tokio::test]
async fn a_link_to_nothing_for_too_long_or_with_sharing_off_is_refused() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let sales = env.view("s1", "Sales", "{}").await;
    let code = |request: Request<CreateShareRequest>| async move {
        ArtifactsSvc.create_share(request).await.unwrap_err().code()
    };
    assert_eq!(code(share_of(&store::new_id(), 0, 7)).await, Code::NotFound);
    assert_eq!(code(share_of("not an id", 0, 7)).await, Code::NotFound);
    assert_eq!(code(share_of(&sales.id, 9, 7)).await, Code::NotFound);
    assert_eq!(
        code(share_of(&sales.id, 0, 366)).await,
        Code::InvalidArgument
    );
    assert_eq!(
        code(share_of(&sales.id, 0, -1)).await,
        Code::InvalidArgument
    );

    env.db
        .set_setting("artifacts.sharing_enabled", "false")
        .await
        .unwrap();
    let off = ArtifactsSvc
        .create_share(share_of(&sales.id, 0, 7))
        .await
        .unwrap_err();
    assert_eq!(off.code(), Code::FailedPrecondition);
    assert!(off.message().contains("Settings"), "{}", off.message());
    let reach = ArtifactsSvc
        .get_share_reach(Request::new(Empty {}))
        .await
        .unwrap()
        .into_inner();
    assert!(!reach.enabled);
    assert!(ArtifactsSvc
        .list_shares(id(&sales.id))
        .await
        .unwrap()
        .into_inner()
        .shares
        .is_empty());
}

/// A hosted Borg serves no links, so it offers none; where links start
/// follows the address the person set.
#[test]
fn the_reach_follows_the_settings_and_a_hosted_borg_makes_no_links() {
    use borgd::grpc::artifacts::share_reach;
    let mut config = cortex::config::Config::default();
    config.gateway.public_url = Some("https://borg.example.com/".to_owned());
    config.artifacts.share_default_expiry_days = 0;
    let own = share_reach(&config, false);
    assert!(own.enabled && own.public && own.links_offered);
    assert_eq!(own.base_url, "https://borg.example.com");
    assert_eq!(own.default_expiry_days, 0);
    // No setting gives a hosted Borg links: the apps are told so, and show
    // no switch that would do nothing.
    let hosted = share_reach(&config, true);
    assert!(!hosted.enabled && !hosted.links_offered);
    // A Borg of one's own with the switch off still offers them.
    config.artifacts.sharing_enabled = false;
    let off = share_reach(&config, false);
    assert!(!off.enabled && off.links_offered);
}

/// The checks read the version they are asked about, and the export is that
/// version as one file.
#[tokio::test]
async fn a_version_is_checked_and_written_as_a_file() {
    let _guard = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let env = env().await;
    let key = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH";
    let first = format!(r#"{{"datasets":{{}},"widgets":[],"note":"{key}"}}"#);
    let sales = env.view("s1", "Q1 Sales", &first).await;
    artifacts::add_version(&env.db, &env.root, &sales, "Q1 Sales, clean", b"{}")
        .await
        .unwrap();

    let kinds = |version: i64| {
        let request = content_of(&sales.id, version);
        async move {
            ArtifactsSvc
                .check_share(request)
                .await
                .unwrap()
                .into_inner()
                .findings
                .into_iter()
                .map(|f| f.kind)
                .collect::<Vec<_>>()
        }
    };
    assert_eq!(kinds(1).await, ["secret"]);
    assert!(kinds(0).await.is_empty());
    assert_eq!(
        ArtifactsSvc
            .check_share(content_of(&store::new_id(), 0))
            .await
            .unwrap_err()
            .code(),
        Code::NotFound
    );

    // A build made before the web build has no viewer and says so; one made
    // after it writes the file.
    let export = ArtifactsSvc.export_artifact(content_of(&sales.id, 1)).await;
    if gateway::webui::viewer().is_some() {
        let file = export.unwrap().into_inner();
        assert_eq!(file.file_name, "q1-sales.html");
        assert!(file.html.starts_with("<!doctype html>"));
        assert!(file.html.contains("<title>Q1 Sales</title>"));
        assert!(file.html.contains("Content-Security-Policy"));
    } else {
        assert_eq!(export.unwrap_err().code(), Code::FailedPrecondition);
    }
}
