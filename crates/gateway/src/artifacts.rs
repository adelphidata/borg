//! Serves an artifact outside the apps, as one file that stands alone
//! (`cortex::artifacts::document`).
//!
//! - `/a/<token>` is a share link. The token is the whole credential, so the
//!   route asks nothing else of whoever opens it and is limited per client
//!   address. A token that opens nothing gets the same answer whatever the
//!   reason: never made, taken back, run out, or sharing switched off.
//!   A link with a password answers a form first. The form is ours, with no
//!   script and no word of what the link opens; the right password, sent
//!   back to the same address, gets the artifact. Nothing is kept in the
//!   browser, so the password is asked for each time.
//! - `/a/o/<id>` is the owner's own way to open an artifact in a browser
//!   with no link made. It answers this machine only, and a request that
//!   came through a proxy or a tunnel is not this machine. Not every proxy
//!   marks what it passes on, so the route also wants the address typed to
//!   be this machine's own, and it answers nobody while this Borg can be
//!   reached from outside.
//!
//! A hosted Borg serves neither: there, who may open what is the front's
//! question, and that work is not done.
//!
//! What is served is content a model wrote. A view is data, drawn by the
//! viewer, the one script the response's policy names. A page is shown in a
//! frame with no origin under the policy the apps hold it to.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use cortex::artifacts::document::{self, Document, Viewer};
use cortex::artifacts::{self, share, store, Kind};
use cortex::config::Config;
use cortex::db::Database;
use tokio::sync::Mutex;

use crate::resilience::rate_limit::SlidingWindowLimiter;
use crate::DbOpener;

/// How often one client address may open share links, a minute.
const OPENS_PER_MINUTE: u32 = 60;

/// The passwords one link lets be tried in [`TRIES_WINDOW`]. The right one
/// is not counted. This holds whoever has the link to 1,440 guesses a
/// day, whatever number of addresses they come from; the price is
/// that they can keep the link shut to the others who have it.
const TRIES_PER_WINDOW: usize = 10;
const TRIES_WINDOW: Duration = Duration::from_secs(10 * 60);
/// The most a password form may send. A password has at most
/// `share::MAX_PASSWORD_CHARS` characters; written for a form, each is at
/// most twelve bytes.
const MAX_FORM_BYTES: usize = 2048;

const WRONG_PASSWORD: &str = "That password is not right.";
const TOO_MANY_TRIES: &str = "Too many wrong passwords. Try again in 10 minutes.";

/// What the password form may do: show its own style and send itself back
/// here. It has no script to run and nothing to load.
const FORM_POLICY: &str =
    "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'";

/// The passwords tried on each link, by the id of the link.
#[derive(Default)]
struct Tries {
    by_link: HashMap<String, VecDeque<Instant>>,
}

impl Tries {
    /// Take one try on `link` at `now`, or `false` when it has none left.
    /// A try is taken before the password is looked at, so tries made at
    /// the same moment cannot pass the count together.
    fn begin(&mut self, link: &str, now: Instant) -> bool {
        // A link nobody tries any more is forgotten.
        self.by_link.retain(|_, tries| {
            while tries
                .front()
                .is_some_and(|at| now.duration_since(*at) >= TRIES_WINDOW)
            {
                tries.pop_front();
            }
            !tries.is_empty()
        });
        let tries = self.by_link.entry(link.to_owned()).or_default();
        if tries.len() >= TRIES_PER_WINDOW {
            return false;
        }
        tries.push_back(now);
        true
    }

    /// Give back the try a right password took.
    fn give_back(&mut self, link: &str) {
        if let Some(tries) = self.by_link.get_mut(link) {
            tries.pop_back();
            if tries.is_empty() {
                self.by_link.remove(link);
            }
        }
    }
}

/// What the frame of a page is given (`PAGE_SANDBOX` in `PageFrame.tsx`).
/// A frame gets no more than the document around it, so the served file
/// must hold all of it.
#[cfg(test)]
const FRAME_SANDBOX: &str = "allow-scripts allow-forms allow-modals allow-pointer-lock";

/// What the served file may do, as the `sandbox` rule of its response. The
/// rule leaves out `allow-same-origin`, so the file has no origin: it shares
/// this address with the web app, and it must reach nothing the app keeps
/// there.
///
/// Past what a page's frame has, the file itself may open a link in a new
/// tab, as a link in a view's text does in the apps. The frame of a page
/// has its own list and gains nothing from that.
const FILE_SANDBOX: &str =
    "allow-scripts allow-forms allow-modals allow-pointer-lock allow-popups allow-popups-to-escape-sandbox";

/// The viewer as the web build made it: its script and its style sheet.
/// `None` when this binary was built without the web build.
pub type ViewerSource = fn() -> Option<(String, String)>;

#[derive(Clone)]
struct Served {
    db_open: DbOpener,
    /// Where artifacts are kept. `None`: this Borg has no home to read.
    root: Option<PathBuf>,
    viewer: ViewerSource,
    limiter: Arc<Mutex<SlidingWindowLimiter>>,
    tries: Arc<std::sync::Mutex<Tries>>,
}

impl Served {
    fn tries(&self) -> std::sync::MutexGuard<'_, Tries> {
        // The count is plain data: one that a panic left locked is still
        // right to read.
        self.tries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The routes, over this Borg's own artifacts.
pub fn router(db_open: DbOpener) -> Router {
    let root = match store::dir() {
        Ok(root) => Some(root),
        Err(e) => {
            // Every link would answer "nothing here" with no word of why.
            tracing::warn!("share links are off: where artifacts are kept is not known: {e:#}");
            None
        }
    };
    router_at(db_open, root, crate::webui::viewer)
}

fn router_at(db_open: DbOpener, root: Option<PathBuf>, viewer: ViewerSource) -> Router {
    Router::new()
        .route("/a/o/{id}", get(owner))
        .route("/a/{token}", get(shared).post(unlock))
        .with_state(Served {
            db_open,
            root,
            viewer,
            limiter: Arc::new(Mutex::new(SlidingWindowLimiter::new(
                OPENS_PER_MINUTE,
                Duration::from_secs(60),
            ))),
            tries: Arc::default(),
        })
}

/// One version of an artifact as the file a browser is sent, or `None` when
/// this binary carries no viewer. `borgd` saves the same file as an export.
pub fn export(kind: Kind, title: &str, content: &str, hosts: &[String]) -> Option<Document> {
    file(crate::webui::viewer, kind, title, content, hosts)
}

fn file(
    viewer: ViewerSource,
    kind: Kind,
    title: &str,
    content: &str,
    hosts: &[String],
) -> Option<Document> {
    let (script, style) = viewer()?;
    Some(document::document(
        Viewer {
            script: &script,
            style: &style,
        },
        kind,
        title,
        content,
        hosts,
    ))
}

/// A short answer in place of an artifact. It carries no script and names
/// no reason an outsider could learn from.
fn plain(status: StatusCode, text: &'static str) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "private, no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        ],
        text,
    )
        .into_response()
}

fn nothing_here() -> Response {
    plain(
        StatusCode::NOT_FOUND,
        "This link opens nothing. It may have run out, or its owner took it back.",
    )
}

fn not_ready() -> Response {
    plain(
        StatusCode::SERVICE_UNAVAILABLE,
        "This cannot be shown right now. Try again in a moment.",
    )
}

/// The artifact as a response. The policy goes as a header too, with two
/// rules a file cannot give itself: it has no origin here, and no other
/// site may put it in a frame.
fn page(document: Document) -> Response {
    html(
        StatusCode::OK,
        document.html,
        &format!(
            "{}; sandbox {FILE_SANDBOX}; frame-ancestors 'none'",
            document.policy
        ),
    )
}

/// A page of ours or an artifact, under `policy`, kept out of frames,
/// caches and search engines.
fn html(status: StatusCode, body: String, policy: &str) -> Response {
    let mut out = (status, body).into_response();
    let headers = out.headers_mut();
    let mut set = |name: HeaderName, value: &str| match HeaderValue::from_str(value) {
        Ok(value) => {
            headers.insert(name, value);
        }
        Err(e) => tracing::warn!(header = %name, error = %e, "artifact response header dropped"),
    };
    set(header::CONTENT_TYPE, "text/html; charset=utf-8");
    set(header::CONTENT_SECURITY_POLICY, policy);
    set(header::X_FRAME_OPTIONS, "DENY");
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(header::REFERRER_POLICY, "no-referrer");
    set(header::CACHE_CONTROL, "private, no-store");
    set(HeaderName::from_static("x-robots-tag"), "noindex, nofollow");
    out
}

/// The settings as they stand now: sharing can be switched off, and the
/// sites a page may use changed, while the gateway runs.
async fn settings(db: &Database) -> anyhow::Result<Config> {
    let rows = db.list_settings().await?;
    Ok(Config::from_setting_rows(
        rows.into_iter().map(|(key, value, _)| (key, value)),
    ))
}

fn peer_of(request: &Request) -> Option<SocketAddr> {
    request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| *peer)
}

fn came_through_a_proxy(headers: &HeaderMap) -> bool {
    headers.contains_key("x-forwarded-for")
        || headers.contains_key("x-real-ip")
        || headers.contains_key(header::FORWARDED)
}

/// Whether the address the request was typed for is this machine's own
/// name. A page on another site can make a browser on this machine ask
/// here under a name of its own choosing; it cannot make that name
/// `localhost`.
fn asked_for_this_machine(headers: &HeaderMap) -> bool {
    let Some(host) = headers.get(header::HOST).and_then(|h| h.to_str().ok()) else {
        return false;
    };
    let name = match host.rsplit_once(':') {
        // `[::1]:7842` and `name:7842`; a bare `[::1]` ends in its bracket.
        Some((name, port)) if !port.ends_with(']') => name,
        _ => host,
    };
    let name = name.trim_start_matches('[').trim_end_matches(']');
    name.eq_ignore_ascii_case("localhost")
        || name
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// The form a link with a password answers first. It says nothing of what
/// the link opens: whoever has the link and not the password learns only
/// that there is one.
fn password_form(status: StatusCode, said: Option<&'static str>) -> Response {
    let said = said
        .map(|said| format!("<p role=\"alert\">{said}</p>\n"))
        .unwrap_or_default();
    let body = format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta name="robots" content="noindex, nofollow">
<meta name="referrer" content="no-referrer">
<title>Password</title>
<style>
:root {{ color-scheme: light dark; --ink: #1a1a1a; --soft: #5f5f5f; --line: #c9c9c9; --paper: #fff; --warn: #a4262c; }}
@media (prefers-color-scheme: dark) {{
  :root {{ --ink: #ededed; --soft: #a8a8a8; --line: #4a4a4a; --paper: #161616; --warn: #ff9b9b; }}
}}
* {{ box-sizing: border-box; }}
body {{ margin: 0; min-height: 100vh; display: grid; place-items: center; padding: 24px;
  background: var(--paper); color: var(--ink); font: 15px/1.5 system-ui, sans-serif; }}
form {{ width: 100%; max-width: 320px; display: grid; gap: 12px; }}
h1 {{ margin: 0; font-size: 18px; font-weight: 600; }}
p {{ margin: 0; color: var(--warn); }}
label {{ color: var(--soft); font-size: 13px; }}
input, button {{ font: inherit; min-height: 40px; border-radius: 8px; padding: 0 12px; }}
input {{ width: 100%; border: 1px solid var(--line); background: transparent; color: inherit; }}
button {{ border: 0; background: var(--ink); color: var(--paper); font-weight: 600; cursor: pointer; }}
input:focus-visible, button:focus-visible {{ outline: 2px solid var(--ink); outline-offset: 2px; }}
</style>
</head>
<body>
<main>
<form method="post">
<h1>This link needs a password</h1>
{said}<label for="password">Password</label>
<input id="password" name="password" type="password" required autofocus autocomplete="off">
<button type="submit">Open</button>
</form>
</main>
</body>
</html>
"#
    );
    html(status, body, FORM_POLICY)
}

/// A live link, and what was read to find it.
struct Held {
    db: Database,
    config: Config,
    opened: share::Opened,
    now: i64,
}

/// What `token` opens for a request from `peer`, or the answer to give in
/// its place.
async fn held(
    state: &Served,
    token: &str,
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
) -> Result<Held, Response> {
    // Every request is counted against the address it came from, before
    // anything is read for it. A request from this machine that names no
    // proxy is the owner's own and is free, unless (below) others can
    // reach this Borg.
    let direct = peer.is_some_and(|peer| crate::server::is_local_request(&peer))
        && !came_through_a_proxy(headers);
    let counted_as = match peer {
        Some(peer) => crate::server::extract_client_ip(headers, &ConnectInfo(peer)),
        // No address to hold an opening against: all such share one count.
        None => "unknown".to_owned(),
    };
    let too_many = || {
        plain(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Try again in a minute.",
        )
    };
    if !direct && !state.limiter.lock().await.check(&counted_as) {
        return Err(too_many());
    }
    let Some(root) = state.root.as_deref() else {
        return Err(nothing_here());
    };
    let db = match (state.db_open)().await {
        Ok(db) => db,
        Err(e) => {
            tracing::warn!("share link: open db: {e:#}");
            return Err(not_ready());
        }
    };
    let config = match settings(&db).await {
        Ok(config) => config,
        Err(e) => {
            tracing::warn!("share link: read settings: {e:#}");
            return Err(not_ready());
        }
    };
    // Behind a tunnel a request from outside comes from this machine too,
    // and not every tunnel names the far address. While others can reach
    // this Borg, this machine's own address is counted like any other.
    if direct && share::reach(&config).public && !state.limiter.lock().await.check(&counted_as) {
        return Err(too_many());
    }
    if !share::is_token(token) || !config.artifacts.sharing_enabled {
        return Err(nothing_here());
    }
    let now = chrono::Utc::now().timestamp();
    match share::open(&db, root, token, now).await {
        Ok(Some(opened)) => Ok(Held {
            db,
            config,
            opened,
            now,
        }),
        Ok(None) => Err(nothing_here()),
        Err(e) => {
            tracing::warn!("share link: read: {e:#}");
            Err(not_ready())
        }
    }
}

/// The artifact behind a link, as the response, and one more opening on
/// the link's count.
async fn shown(state: &Served, held: Held) -> Response {
    let Held {
        db,
        config,
        opened,
        now,
    } = held;
    let Ok(content) = String::from_utf8(opened.content) else {
        tracing::warn!(artifact = %opened.artifact.id, "share link: content is not text");
        return nothing_here();
    };
    let Some(made) = file(
        state.viewer,
        opened.kind,
        &opened.title,
        &content,
        &config.artifacts.page_allowed_hosts,
    ) else {
        tracing::warn!("share link: this build carries no viewer; run the web build");
        return not_ready();
    };
    // The count is for the owner to read. A link still opens when it cannot
    // be written.
    if let Err(e) = db.note_artifact_share_opened(&opened.share.id, now).await {
        tracing::warn!(share = %opened.share.id, "share link: count opening: {e:#}");
    }
    page(made)
}

async fn shared(
    State(state): State<Served>,
    Path(token): Path<String>,
    request: Request,
) -> Response {
    let held = match held(&state, &token, peer_of(&request), request.headers()).await {
        Ok(held) => held,
        Err(answer) => return answer,
    };
    if held.opened.share.password_hash.is_some() {
        return password_form(StatusCode::OK, None);
    }
    shown(&state, held).await
}

/// The password form, sent back.
async fn unlock(
    State(state): State<Served>,
    Path(token): Path<String>,
    request: Request,
) -> Response {
    let peer = peer_of(&request);
    let (parts, body) = request.into_parts();
    let held = match held(&state, &token, peer, &parts.headers).await {
        Ok(held) => held,
        Err(answer) => return answer,
    };
    let Some(stored) = held.opened.share.password_hash.clone() else {
        // Nothing to unlock: the link alone opens it.
        return shown(&state, held).await;
    };
    // A form too long to hold a password holds a wrong one.
    let given = match axum::body::to_bytes(body, MAX_FORM_BYTES).await {
        Ok(sent) => url::form_urlencoded::parse(&sent)
            .find(|(name, _)| name == "password")
            .map(|(_, value)| value.into_owned())
            .unwrap_or_default(),
        Err(e) => {
            tracing::warn!(share = %held.opened.share.id, "share link: read password form: {e}");
            String::new()
        }
    };
    let link = held.opened.share.id.clone();
    if !state.tries().begin(&link, Instant::now()) {
        return password_form(StatusCode::TOO_MANY_REQUESTS, Some(TOO_MANY_TRIES));
    }
    // Slow by design: not on a thread that serves other requests.
    match tokio::task::spawn_blocking(move || share::password_matches(&stored, &given)).await {
        Ok(true) => {
            state.tries().give_back(&link);
            shown(&state, held).await
        }
        Ok(false) => password_form(StatusCode::FORBIDDEN, Some(WRONG_PASSWORD)),
        Err(e) => {
            tracing::warn!("share link: check password: {e}");
            not_ready()
        }
    }
}

#[derive(serde::Deserialize)]
struct Which {
    /// The version to open. Left out: the newest.
    v: Option<i64>,
}

async fn owner(
    State(state): State<Served>,
    Path(id): Path<String>,
    Query(which): Query<Which>,
    request: Request,
) -> Response {
    let refused = || {
        plain(
            StatusCode::FORBIDDEN,
            "This address opens only on the computer Borg runs on. Ask its owner for a share link.",
        )
    };
    let local = peer_of(&request).is_some_and(|peer| crate::server::is_local_request(&peer))
        && !came_through_a_proxy(request.headers())
        && asked_for_this_machine(request.headers());
    if !local {
        return refused();
    }
    let Some(root) = state.root.as_deref() else {
        return nothing_here();
    };
    let db = match (state.db_open)().await {
        Ok(db) => db,
        Err(e) => {
            tracing::warn!("owner view: open db: {e:#}");
            return not_ready();
        }
    };
    let config = match settings(&db).await {
        Ok(config) => config,
        Err(e) => {
            tracing::warn!("owner view: read settings: {e:#}");
            return not_ready();
        }
    };
    if !share::owner_route_is_open(&config) {
        return plain(
            StatusCode::FORBIDDEN,
            "This address is off while this Borg can be reached from outside. Open the view in the Borg app, or make a share link.",
        );
    }
    let found = match artifacts::saved(&db, root, &id, which.v).await {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!("owner view: read: {e:#}");
            return not_ready();
        }
    };
    let Some(saved) = found else {
        return plain(StatusCode::NOT_FOUND, "There is no such view.");
    };
    let Ok(content) = String::from_utf8(saved.content) else {
        return plain(StatusCode::NOT_FOUND, "There is no such view.");
    };
    match file(
        state.viewer,
        saved.kind,
        &saved.title,
        &content,
        &config.artifacts.page_allowed_hosts,
    ) {
        Some(made) => page(made),
        None => plain(
            StatusCode::SERVICE_UNAVAILABLE,
            "This build of Borg has no web app in it. Run `just web-build` and build borgd again.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use cortex::artifacts::share::NewShare;
    use tower::ServiceExt;

    fn viewer() -> Option<(String, String)> {
        Some(("window.viewer=1;".to_owned(), "body{margin:0}".to_owned()))
    }

    fn no_viewer() -> Option<(String, String)> {
        None
    }

    struct Bench {
        app: Router,
        db: Database,
        root: tempfile::TempDir,
        _home: tempfile::TempDir,
    }

    impl Bench {
        async fn new() -> Self {
            Self::with(viewer).await
        }

        async fn with(viewer: ViewerSource) -> Self {
            let home = tempfile::tempdir().unwrap();
            let path = home.path().join("test.db");
            let opener: DbOpener = Arc::new(move || {
                let path = path.clone();
                Box::pin(async move { Database::open_at(&path).await })
            });
            let db = (opener)().await.unwrap();
            let root = tempfile::tempdir().unwrap();
            let app = router_at(opener, Some(root.path().to_path_buf()), viewer);
            Self {
                app,
                db,
                root,
                _home: home,
            }
        }

        async fn artifact(&self, kind: Kind, content: &str) -> String {
            artifacts::create(
                &self.db,
                self.root.path(),
                "s1",
                kind,
                "Sales",
                content.as_bytes(),
            )
            .await
            .unwrap()
            .id
        }

        async fn link(&self, id: &str, new: NewShare) -> share::Made {
            let now = chrono::Utc::now().timestamp();
            share::create(&self.db, self.root.path(), id, &new, now)
                .await
                .unwrap()
                .unwrap()
        }

        /// A request from `peer`, with `headers`, as the listener marks it.
        async fn get(&self, uri: &str, peer: [u8; 4], headers: &[(&str, &str)]) -> Response {
            self.get_from(uri, SocketAddr::from((peer, 40000)), headers)
                .await
        }

        /// The same from any socket address. The request is for this
        /// machine's own name unless `headers` name another host.
        async fn get_from(
            &self,
            uri: &str,
            peer: SocketAddr,
            headers: &[(&str, &str)],
        ) -> Response {
            let mut request = axum::http::Request::builder().uri(uri);
            if !headers.iter().any(|(name, _)| *name == "host") {
                request = request.header("host", "127.0.0.1:7842");
            }
            for (name, value) in headers {
                request = request.header(*name, *value);
            }
            let request = request
                .extension(ConnectInfo(peer))
                .body(Body::empty())
                .unwrap();
            self.app.clone().oneshot(request).await.unwrap()
        }
    }

    impl Bench {
        /// The password form sent back from `peer`, as a browser sends it.
        async fn post(&self, uri: &str, peer: [u8; 4], form: &str) -> Response {
            let request = axum::http::Request::builder()
                .method("POST")
                .uri(uri)
                .header("host", "127.0.0.1:7842")
                .header("content-type", "application/x-www-form-urlencoded")
                .extension(ConnectInfo(SocketAddr::from((peer, 40000))))
                .body(Body::from(form.to_owned()))
                .unwrap();
            self.app.clone().oneshot(request).await.unwrap()
        }

        async fn link_with_password(&self, id: &str, password: &str) -> share::Made {
            self.link(
                id,
                NewShare {
                    password: Some(password.to_owned()),
                    ..NewShare::default()
                },
            )
            .await
        }

        async fn openings(&self, id: &str) -> i64 {
            self.db.list_artifact_shares(id).await.unwrap()[0].open_count
        }
    }

    const FAR: [u8; 4] = [203, 0, 113, 7];
    const HERE: [u8; 4] = [127, 0, 0, 1];

    async fn text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), 4 * 1024 * 1024)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    fn header_of(response: &Response, name: &str) -> String {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    }

    const VIEW: &str =
        r#"{"datasets":{},"widgets":[{"id":"w1","type":"text","markdown":"hello"}]}"#;

    #[tokio::test]
    async fn a_share_link_opens_for_anyone_who_holds_it_under_a_policy_that_names_one_script() {
        let bench = Bench::new().await;
        let id = bench.artifact(Kind::View, VIEW).await;
        let made = bench.link(&id, NewShare::default()).await;

        let response = bench.get(&format!("/a/{}", made.token), FAR, &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            header_of(&response, "content-type"),
            "text/html; charset=utf-8"
        );
        let policy = header_of(&response, "content-security-policy");
        assert!(
            policy.starts_with("default-src 'none'; script-src 'sha256-"),
            "{policy}"
        );
        assert!(!policy.contains("unsafe-inline' 'unsafe-eval"), "{policy}");
        assert!(policy.ends_with("frame-ancestors 'none'"), "{policy}");
        // The file shares its address with the web app and gets no origin
        // there: its script runs, and nothing the app keeps is in reach.
        let sandbox = policy
            .split(';')
            .map(str::trim)
            .find_map(|rule| rule.strip_prefix("sandbox "))
            .unwrap_or_else(|| panic!("no sandbox rule in {policy}"));
        let allowed: Vec<&str> = sandbox.split(' ').collect();
        assert!(allowed.contains(&"allow-scripts"), "{sandbox}");
        for never in [
            "allow-same-origin",
            "allow-top-navigation",
            "allow-downloads",
        ] {
            assert!(!allowed.contains(&never), "{sandbox}");
        }
        assert_eq!(header_of(&response, "x-content-type-options"), "nosniff");
        assert_eq!(header_of(&response, "referrer-policy"), "no-referrer");
        assert_eq!(header_of(&response, "cache-control"), "private, no-store");
        assert!(header_of(&response, "x-robots-tag").contains("noindex"));
        let body = text(response).await;
        assert!(body.contains("window.viewer=1;"), "{body}");
        assert!(body.contains(r#"\"markdown\":\"hello\""#), "{body}");

        // The owner sees that it was opened.
        let rows = bench.db.list_artifact_shares(&id).await.unwrap();
        assert_eq!(rows[0].open_count, 1);
        assert!(rows[0].last_opened_at.is_some());
    }

    /// A frame is given no more than the document around it. If the two
    /// lists part, a page behind a link loses what it has in the apps. Past
    /// the frame's list the file may open a link in a new tab, and no more.
    #[test]
    fn the_served_file_may_do_what_the_frame_of_a_page_may_and_open_a_link() {
        let frame = include_str!("../../../packages/ui/src/view/PageFrame.tsx");
        assert!(
            frame.contains(&format!("export const PAGE_SANDBOX = \"{FRAME_SANDBOX}\";")),
            "PAGE_SANDBOX in PageFrame.tsx is not {FRAME_SANDBOX}"
        );
        assert_eq!(
            FILE_SANDBOX.strip_prefix(FRAME_SANDBOX),
            Some(" allow-popups allow-popups-to-escape-sandbox")
        );
    }

    #[tokio::test]
    async fn a_page_behind_a_link_gets_the_policy_the_apps_hold_it_to() {
        let bench = Bench::new().await;
        let id = bench
            .artifact(Kind::Page, "<h1>Hi</h1><script>go()</script>")
            .await;
        let made = bench.link(&id, NewShare::default()).await;
        let response = bench.get(&format!("/a/{}", made.token), FAR, &[]).await;
        let policy = header_of(&response, "content-security-policy");
        assert_eq!(
            policy,
            format!(
                "{}; sandbox {FILE_SANDBOX}; frame-ancestors 'none'",
                cortex::artifacts::page::holder_policy(&[])
            )
        );
        // No network for the page, and no address for its frame to go to.
        assert!(policy.contains("connect-src 'none'"), "{policy}");
        assert!(!policy.contains("frame-src"), "{policy}");
        assert!(policy.starts_with("default-src 'none'"), "{policy}");
        // The page's markup is data in the file, not part of it.
        let body = text(response).await;
        assert!(!body.contains("<h1>Hi</h1>"), "{body}");
    }

    #[tokio::test]
    async fn a_link_that_opens_nothing_says_the_same_whatever_the_reason() {
        let bench = Bench::new().await;
        let id = bench.artifact(Kind::View, VIEW).await;
        let taken_back = bench.link(&id, NewShare::default()).await;
        bench
            .db
            .revoke_artifact_share(&taken_back.share.id, 1)
            .await
            .unwrap();
        let never_made = "a".repeat(64);
        let mut answers = Vec::new();
        for token in [
            taken_back.token.as_str(),
            never_made.as_str(),
            "short",
            "%3Cscript%3E",
        ] {
            let response = bench.get(&format!("/a/{token}"), FAR, &[]).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{token}");
            assert_eq!(
                header_of(&response, "content-type"),
                "text/plain; charset=utf-8"
            );
            answers.push(text(response).await);
        }
        answers.dedup();
        assert_eq!(answers.len(), 1, "{answers:?}");

        // Sharing switched off: a link that stood opens nothing, and opens
        // again when it is switched back on.
        let live = bench.link(&id, NewShare::default()).await;
        let uri = format!("/a/{}", live.token);
        bench
            .db
            .set_setting("artifacts.sharing_enabled", "false")
            .await
            .unwrap();
        let off = bench.get(&uri, FAR, &[]).await;
        assert_eq!(off.status(), StatusCode::NOT_FOUND);
        assert_eq!(text(off).await, answers[0]);
        bench
            .db
            .set_setting("artifacts.sharing_enabled", "true")
            .await
            .unwrap();
        assert_eq!(bench.get(&uri, FAR, &[]).await.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn one_address_opens_so_many_links_a_minute_and_a_tunnel_does_not_hide_it() {
        let bench = Bench::new().await;
        let uri = format!("/a/{}", "b".repeat(64));
        for _ in 0..OPENS_PER_MINUTE {
            let response = bench.get(&uri, FAR, &[]).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
        assert_eq!(
            bench.get(&uri, FAR, &[]).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        // Another address has its own count.
        assert_eq!(
            bench.get(&uri, [198, 51, 100, 9], &[]).await.status(),
            StatusCode::NOT_FOUND
        );
        // Through a tunnel every request comes from this machine. The far
        // address the tunnel names is the one that is counted.
        let through = [("x-forwarded-for", "198.51.100.77")];
        for _ in 0..OPENS_PER_MINUTE {
            bench.get(&uri, HERE, &through).await;
        }
        assert_eq!(
            bench.get(&uri, HERE, &through).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        // A listener on every address names this machine's IPv4 address in
        // its IPv6 form. That is still the tunnel, and the far address it
        // names is still the one counted: two visitors do not share a count.
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:40000".parse().unwrap();
        for _ in 0..OPENS_PER_MINUTE {
            bench
                .get_from(&uri, mapped, &[("x-forwarded-for", "198.51.100.80")])
                .await;
        }
        assert_eq!(
            bench
                .get_from(&uri, mapped, &[("x-forwarded-for", "198.51.100.80")])
                .await
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            bench
                .get_from(&uri, mapped, &[("x-forwarded-for", "198.51.100.81")])
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        // This machine itself is not held back, in either form.
        for _ in 0..OPENS_PER_MINUTE + 5 {
            assert_eq!(
                bench.get(&uri, HERE, &[]).await.status(),
                StatusCode::NOT_FOUND
            );
            assert_eq!(
                bench.get_from(&uri, mapped, &[]).await.status(),
                StatusCode::NOT_FOUND
            );
        }

        // Once others can reach this Borg, a request from this machine may
        // be one a tunnel passed on with no word of where it came from. It
        // is counted like any other.
        bench
            .db
            .set_setting("gateway.public_url", "https://borg.example.com")
            .await
            .unwrap();
        for _ in 0..OPENS_PER_MINUTE {
            assert_eq!(
                bench.get(&uri, HERE, &[]).await.status(),
                StatusCode::NOT_FOUND
            );
        }
        assert_eq!(
            bench.get(&uri, HERE, &[]).await.status(),
            StatusCode::TOO_MANY_REQUESTS
        );
    }

    #[tokio::test]
    async fn the_owners_address_answers_this_machine_only() {
        let bench = Bench::new().await;
        let id = bench.artifact(Kind::View, VIEW).await;
        let uri = format!("/a/o/{id}");

        let here = bench.get(&uri, HERE, &[]).await;
        assert_eq!(here.status(), StatusCode::OK);
        assert!(text(here).await.contains("window.viewer=1;"));

        // Another machine, and this machine's tunnel or proxy speaking for
        // one, are refused: nothing but the id stands in front of this.
        for (peer, headers) in [
            (FAR, vec![]),
            (HERE, vec![("x-forwarded-for", "203.0.113.7")]),
            (HERE, vec![("x-real-ip", "127.0.0.1")]),
            (HERE, vec![("x-forwarded-for", "127.0.0.1")]),
            (HERE, vec![("forwarded", "for=203.0.113.7")]),
            // A page on another site can point a name of its own at this
            // machine and have the browser ask here under that name.
            (HERE, vec![("host", "rebound.example.com:7842")]),
            (HERE, vec![("host", "192.168.1.20:7842")]),
            (HERE, vec![("host", "")]),
        ] {
            let response = bench.get(&uri, peer, &headers).await;
            assert_eq!(
                response.status(),
                StatusCode::FORBIDDEN,
                "{peer:?} {headers:?}"
            );
            assert!(!text(response).await.contains("viewer"));
        }
        // A request with no address at all is not this machine.
        let bare = axum::http::Request::builder()
            .uri(&uri)
            .body(Body::empty())
            .unwrap();
        let response = bench.app.clone().oneshot(bare).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // Every name this machine has for itself is this machine.
        for host in [
            "localhost:7842",
            "LOCALHOST",
            "127.0.0.1",
            "[::1]:7842",
            "[::1]",
        ] {
            assert_eq!(
                bench.get(&uri, HERE, &[("host", host)]).await.status(),
                StatusCode::OK,
                "{host}"
            );
        }
        let mapped: SocketAddr = "[::ffff:127.0.0.1]:40000".parse().unwrap();
        assert_eq!(
            bench.get_from(&uri, mapped, &[]).await.status(),
            StatusCode::OK
        );

        // It needs no link and no sharing: it is the owner's own.
        bench
            .db
            .set_setting("artifacts.sharing_enabled", "false")
            .await
            .unwrap();
        assert_eq!(bench.get(&uri, HERE, &[]).await.status(), StatusCode::OK);
        assert!(bench.db.list_artifact_shares(&id).await.unwrap().is_empty());

        // While others can reach this Borg, a request from this machine may
        // be one a tunnel passed on unmarked: the address answers nobody.
        bench
            .db
            .set_setting("gateway.public_url", "https://borg.example.com")
            .await
            .unwrap();
        let shut = bench.get(&uri, HERE, &[]).await;
        assert_eq!(shut.status(), StatusCode::FORBIDDEN);
        let said = text(shut).await;
        // The owner at their own machine is told what to do instead.
        assert!(said.contains("make a share link"), "{said}");
        assert!(!said.contains("viewer"));
    }

    #[tokio::test]
    async fn the_owners_address_opens_the_version_it_names() {
        let bench = Bench::new().await;
        let id = bench.artifact(Kind::Page, "first").await;
        let row = bench.db.get_artifact(&id).await.unwrap().unwrap();
        artifacts::add_version(&bench.db, bench.root.path(), &row, "Layoffs", b"second")
            .await
            .unwrap();
        let newest = text(bench.get(&format!("/a/o/{id}"), HERE, &[]).await).await;
        assert!(
            newest.contains("second") && !newest.contains("first"),
            "{newest}"
        );
        assert!(newest.contains("<title>Layoffs</title>"), "{newest}");
        // An old version is shown under the title it had, not the newest.
        let first = text(bench.get(&format!("/a/o/{id}?v=1"), HERE, &[]).await).await;
        assert!(first.contains("first"), "{first}");
        assert!(
            first.contains("<title>Sales</title>") && !first.contains("Layoffs"),
            "{first}"
        );

        // A link made for the first version shows that title too.
        let pinned = bench
            .link(
                &id,
                NewShare {
                    version: Some(1),
                    expires_in_days: None,
                    ..NewShare::default()
                },
            )
            .await;
        let behind = text(bench.get(&format!("/a/{}", pinned.token), FAR, &[]).await).await;
        assert!(
            behind.contains("<title>Sales</title>") && !behind.contains("Layoffs"),
            "{behind}"
        );
        for gone in [format!("/a/o/{id}?v=9"), "/a/o/nothing".to_owned()] {
            assert_eq!(
                bench.get(&gone, HERE, &[]).await.status(),
                StatusCode::NOT_FOUND,
                "{gone}"
            );
        }
    }

    #[tokio::test]
    async fn a_build_with_no_viewer_says_so_and_serves_no_half_page() {
        let bench = Bench::with(no_viewer).await;
        let id = bench.artifact(Kind::View, VIEW).await;
        let made = bench.link(&id, NewShare::default()).await;
        let shared = bench.get(&format!("/a/{}", made.token), FAR, &[]).await;
        assert_eq!(shared.status(), StatusCode::SERVICE_UNAVAILABLE);
        // An opening that showed nothing is not counted.
        assert_eq!(
            bench.db.list_artifact_shares(&id).await.unwrap()[0].open_count,
            0
        );
        let own = bench.get(&format!("/a/o/{id}"), HERE, &[]).await;
        assert_eq!(own.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert!(text(own).await.contains("web-build"));
    }

    #[tokio::test]
    async fn a_link_with_a_password_shows_a_form_that_tells_nothing_of_what_it_opens() {
        let bench = Bench::new().await;
        let id = bench.artifact(Kind::View, VIEW).await;
        let made = bench.link_with_password(&id, "open sesame").await;
        let uri = format!("/a/{}", made.token);

        let response = bench.get(&uri, FAR, &[]).await;
        assert_eq!(response.status(), StatusCode::OK);
        // The form runs no script, loads nothing and sends itself only here.
        assert_eq!(
            header_of(&response, "content-security-policy"),
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; base-uri 'none'; frame-ancestors 'none'"
        );
        assert_eq!(header_of(&response, "x-frame-options"), "DENY");
        assert_eq!(header_of(&response, "cache-control"), "private, no-store");
        assert_eq!(header_of(&response, "referrer-policy"), "no-referrer");
        assert_eq!(header_of(&response, "x-robots-tag"), "noindex, nofollow");
        let form = text(response).await;
        assert!(
            form.contains(r#"<form method="post">"#) && form.contains(r#"name="password""#),
            "{form}"
        );
        // Not the title, not the content, not the viewer.
        for kept_back in ["Sales", "hello", "<script", "window.viewer"] {
            assert!(!form.contains(kept_back), "{kept_back}: {form}");
        }
        // To look at the form is not to open the link.
        assert_eq!(bench.openings(&id).await, 0);

        // A request for the headers alone gets the form's, not the view's.
        let request = axum::http::Request::builder()
            .method("HEAD")
            .uri(&uri)
            .header("host", "127.0.0.1:7842")
            .extension(ConnectInfo(SocketAddr::from((FAR, 40000))))
            .body(Body::empty())
            .unwrap();
        let head = bench.app.clone().oneshot(request).await.unwrap();
        assert_eq!(head.status(), StatusCode::OK);
        assert!(
            header_of(&head, "content-security-policy")
                .starts_with("default-src 'none'; style-src"),
            "{head:?}"
        );
        assert_eq!(bench.openings(&id).await, 0);
    }

    #[tokio::test]
    async fn only_the_right_password_opens_the_link_and_only_that_is_counted() {
        let bench = Bench::new().await;
        let id = bench.artifact(Kind::View, VIEW).await;
        let made = bench.link_with_password(&id, "open sesame & more").await;
        let uri = format!("/a/{}", made.token);

        for wrong in [
            "password=open+sesame",
            "password=",
            "",
            "other=open+sesame+%26+more",
            // Too long to be a password at all.
            &format!("password={}", "a".repeat(MAX_FORM_BYTES)),
        ] {
            let response = bench.post(&uri, FAR, wrong).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{wrong}");
            let form = text(response).await;
            assert!(
                form.contains(WRONG_PASSWORD) && form.contains(r#"<form method="post">"#),
                "{form}"
            );
            assert!(!form.contains("hello") && !form.contains("Sales"), "{form}");
        }
        assert_eq!(bench.openings(&id).await, 0);

        // As a browser writes it: a space as `+`, `&` as `%26`.
        let response = bench.post(&uri, FAR, "password=open+sesame+%26+more").await;
        assert_eq!(response.status(), StatusCode::OK);
        let policy = header_of(&response, "content-security-policy");
        assert!(
            policy.contains("script-src 'sha256-") && policy.contains("; sandbox "),
            "{policy}"
        );
        let shown = text(response).await;
        assert!(
            shown.contains("<title>Sales</title>") && shown.contains("hello"),
            "{shown}"
        );
        assert_eq!(bench.openings(&id).await, 1);

        // Nothing was kept: the next look asks again.
        let again = text(bench.get(&uri, FAR, &[]).await).await;
        assert!(
            again.contains(r#"name="password""#) && !again.contains("hello"),
            "{again}"
        );
    }

    #[tokio::test]
    async fn a_link_lets_so_many_wrong_passwords_be_tried_and_then_not_even_the_right_one() {
        let bench = Bench::new().await;
        let id = bench.artifact(Kind::View, VIEW).await;
        let made = bench.link_with_password(&id, "right").await;
        let other = bench.link_with_password(&id, "right").await;
        let uri = format!("/a/{}", made.token);

        // The right password takes no try, however often it is given.
        for _ in 0..2 {
            assert_eq!(
                bench.post(&uri, FAR, "password=right").await.status(),
                StatusCode::OK
            );
        }
        // The tries are the link's, whatever address they come from.
        for nth in 0..TRIES_PER_WINDOW {
            let peer = [198, 51, 100, nth as u8];
            assert_eq!(
                bench.post(&uri, peer, "password=wrong").await.status(),
                StatusCode::FORBIDDEN,
                "try {nth}"
            );
        }
        let shut = bench.post(&uri, FAR, "password=right").await;
        assert_eq!(shut.status(), StatusCode::TOO_MANY_REQUESTS);
        let form = text(shut).await;
        assert!(
            form.contains(TOO_MANY_TRIES) && !form.contains("hello"),
            "{form}"
        );
        // Another link of the same view is not shut with it.
        assert_eq!(
            bench
                .post(&format!("/a/{}", other.token), FAR, "password=right")
                .await
                .status(),
            StatusCode::OK
        );
    }

    #[test]
    fn tries_come_back_when_their_time_has_passed_or_the_password_was_right() {
        let mut tries = Tries::default();
        let start = Instant::now();
        for _ in 0..TRIES_PER_WINDOW {
            assert!(tries.begin("a", start));
        }
        assert!(!tries.begin("a", start + TRIES_WINDOW - Duration::from_secs(1)));
        // Another link has its own.
        assert!(tries.begin("b", start));
        // A right password gives its try back.
        tries.give_back("a");
        assert!(tries.begin("a", start));
        assert!(!tries.begin("a", start));
        // When the time has passed they are all back, and a link nobody
        // tries is not kept.
        let later = start + TRIES_WINDOW;
        assert!(tries.begin("a", later));
        assert_eq!(tries.by_link.len(), 1);
        tries.give_back("a");
        assert!(tries.by_link.is_empty());
        tries.give_back("never tried");
    }

    #[tokio::test]
    async fn a_form_sent_to_a_link_with_no_password_or_to_no_link_gets_what_a_look_gets() {
        let bench = Bench::new().await;
        let id = bench.artifact(Kind::View, VIEW).await;
        let open = bench.link(&id, NewShare::default()).await;
        let response = bench
            .post(&format!("/a/{}", open.token), FAR, "password=any")
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert!(text(response).await.contains("hello"));

        let locked = bench.link_with_password(&id, "right").await;
        let shares = bench.db.list_artifact_shares(&id).await.unwrap();
        let row = shares
            .iter()
            .find(|share| share.password_hash.is_some())
            .unwrap();
        bench
            .db
            .revoke_artifact_share(&row.id, chrono::Utc::now().timestamp())
            .await
            .unwrap();
        let never = "a".repeat(64);
        for dead in [locked.token.as_str(), never.as_str(), "short"] {
            let response = bench
                .post(&format!("/a/{dead}"), FAR, "password=right")
                .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{dead}");
            assert_eq!(
                text(response).await,
                "This link opens nothing. It may have run out, or its owner took it back."
            );
        }
        // The owner's own address takes no form.
        assert_eq!(
            bench.post(&format!("/a/o/{id}"), HERE, "").await.status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
    }
}
