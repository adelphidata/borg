//! Serves what a Borg has published (`cortex::published`) at
//! `/s/<owner>/<id>/<name>`, the owner as a link spells it.
//!
//! A published file is something the model wrote, so it is served as
//! untrusted content on the Borg's own address:
//!
//! - Every response carries `Content-Security-Policy: sandbox`, which gives
//!   a page an origin of its own. Its scripts run, but they are not this
//!   address's scripts: they cannot read the web UI or call the Borg as
//!   whoever opened the link.
//! - Only web pages, pictures and plain text open in the browser; anything
//!   else is sent as a download.
//! - The type is the one the file's name gives, never sniffed.
//!
//! A hosted Borg serves them to whoever its front names. A Borg on its
//! owner's machine serves them to that machine only, whatever address it
//! listens on: nothing else here says who is asking. A tunnel or a reverse
//! proxy on that machine connects from it for somebody who is not on it, and
//! names them in a header; a request with such a header is not this machine.

use std::net::SocketAddr;
use std::path::PathBuf;

use axum::extract::{ConnectInfo, Path, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use cortex::managed::HostedSurface;
use cortex::published;

/// The header whatever fronts a hosted Borg sets on a request from a
/// signed-in person who is not its owner. Such a person may open what the
/// Borg has published and nothing else.
pub const VISITOR_HEADER: &str = "x-agent-visitor";

/// A page gets its own origin and may run its scripts; nothing here lets it
/// act as the address it was served from.
const CONTENT_SECURITY_POLICY: &str =
    "sandbox allow-scripts allow-forms allow-modals allow-popups allow-pointer-lock allow-downloads";

#[derive(Clone)]
struct Published {
    root: Option<PathBuf>,
    /// The owner as a link spells it (`published::letters`).
    owner: String,
    hosted: Option<HostedSurface>,
}

/// The publication route, for a hosted Borg or one on its owner's machine.
pub fn router(hosted: Option<HostedSurface>) -> Router {
    router_at(published::dir().ok(), hosted)
}

fn router_at(root: Option<PathBuf>, hosted: Option<HostedSurface>) -> Router {
    let owner = hosted
        .as_ref()
        .map(|hosted| hosted.owner.clone())
        .unwrap_or_else(|| published::LOCAL_OWNER.to_owned());
    Router::new()
        .route("/s/{owner}/{id}/{name}", get(serve))
        .with_state(Published {
            root,
            owner: published::letters(owner.as_bytes()),
            hosted,
        })
}

impl Published {
    /// A hosted Borg is reached only through what fronts it, which names
    /// the signed-in person one of two ways. A request that names nobody did
    /// not come that way. A Borg nobody hosts has no one to name, and
    /// answers its own machine: not what a proxy on it passes on.
    fn admits(&self, headers: &HeaderMap, peer: Option<&SocketAddr>) -> bool {
        let Some(hosted) = &self.hosted else {
            return peer.is_some_and(crate::server::is_local_request)
                && !crate::artifacts::came_through_a_proxy(headers);
        };
        let named = |name: &str| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
        };
        hosted.is_owner(named(&hosted.owner_header))
            || named(VISITOR_HEADER).is_some_and(|visitor| !visitor.is_empty())
    }
}

/// What a published page gets in place of the browser storage its sandbox
/// takes away. A sandboxed page has no origin, so reading `localStorage`,
/// `sessionStorage` or `document.cookie` throws, and a page that keeps a high
/// score or a theme there stops at that line. This gives it storage that
/// lasts until the tab closes. It runs only where the real one throws.
const STORAGE_STAND_IN: &str = concat!(
    "<script>(function(){function m(){var d=Object.create(null);return{",
    "getItem:function(k){k=String(k);return k in d?d[k]:null},",
    "setItem:function(k,v){d[String(k)]=String(v)},",
    "removeItem:function(k){delete d[String(k)]},",
    "clear:function(){d=Object.create(null)},",
    "key:function(i){var k=Object.keys(d);return i<k.length?k[i]:null},",
    "get length(){return Object.keys(d).length}}}",
    "['localStorage','sessionStorage'].forEach(function(n){try{window[n].length}",
    "catch(e){try{Object.defineProperty(window,n,{value:m(),configurable:true})}catch(_){}}});",
    "try{document.cookie}catch(e){try{var c='';Object.defineProperty(document,'cookie',",
    "{get:function(){return c},set:function(v){c=String(v).split(';')[0]},configurable:true})}",
    "catch(_){}}})();</script>"
);

/// How far into a page its `<head>` is looked for.
const HEAD_SEARCH_BYTES: usize = 64 * 1024;

/// `html` with [`STORAGE_STAND_IN`] placed before any script of its own:
/// after `<head>`, else after `<html>`, else after the doctype, else first.
/// It is never put before a doctype, which would change how the page renders.
fn with_storage_stand_in(html: Vec<u8>) -> Vec<u8> {
    let start = &html[..html.len().min(HEAD_SEARCH_BYTES)];
    let lower = start.to_ascii_lowercase();
    let after_tag = |open: &[u8]| {
        let at = lower.windows(open.len()).position(|w| w == open)?;
        // `<head>` and `<head lang>`, not `<header>`.
        let next = *lower.get(at + open.len())?;
        (next == b'>' || next.is_ascii_whitespace()).then_some(())?;
        lower[at..]
            .iter()
            .position(|b| *b == b'>')
            .map(|end| at + end + 1)
    };
    let at = after_tag(b"<head")
        .or_else(|| after_tag(b"<html"))
        .or_else(|| after_tag(b"<!doctype"))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(html.len() + STORAGE_STAND_IN.len());
    out.extend_from_slice(&html[..at]);
    out.extend_from_slice(STORAGE_STAND_IN.as_bytes());
    out.extend_from_slice(&html[at..]);
    out
}

async fn serve(
    State(state): State<Published>,
    Path((owner, id, name)): Path<(String, String, String)>,
    request: Request,
) -> Response {
    let peer = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(peer)| peer);
    if !state.admits(request.headers(), peer) {
        let why = if state.hosted.is_some() {
            "sign in to open this link"
        } else {
            "this link opens only on the machine its Borg runs on"
        };
        return (StatusCode::FORBIDDEN, why).into_response();
    }
    let file = (owner == state.owner)
        .then_some(state.root.as_deref())
        .flatten()
        .and_then(|root| published::find(root, &id, &name));
    let Some(file) = file else {
        return (StatusCode::NOT_FOUND, "nothing is published at this link").into_response();
    };
    let Ok(bytes) = tokio::fs::read(&file).await else {
        return (StatusCode::NOT_FOUND, "nothing is published at this link").into_response();
    };

    let mime = mime_guess::from_path(&name).first_or_octet_stream();
    let opens_in_browser = mime == mime_guess::mime::TEXT_HTML
        || mime == mime_guess::mime::TEXT_PLAIN
        || (mime.type_() == mime_guess::mime::IMAGE && mime.subtype() != mime_guess::mime::SVG);
    let disposition = if opens_in_browser {
        "inline"
    } else {
        "attachment"
    };

    let bytes = if mime == mime_guess::mime::TEXT_HTML {
        with_storage_stand_in(bytes)
    } else {
        bytes
    };
    let mut response = bytes.into_response();
    let out = response.headers_mut();
    let mut set = |name, value: &str| {
        if let Ok(value) = HeaderValue::from_str(value) {
            out.insert(name, value);
        }
    };
    set(header::CONTENT_TYPE, mime.as_ref());
    set(
        header::CONTENT_DISPOSITION,
        &format!("{disposition}; filename=\"{name}\""),
    );
    set(header::CONTENT_SECURITY_POLICY, CONTENT_SECURITY_POLICY);
    set(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(header::REFERRER_POLICY, "no-referrer");
    set(header::CACHE_CONTROL, "private, no-store");
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    fn hosted() -> HostedSurface {
        HostedSurface {
            owner: "ana".into(),
            owner_header: "x-agent-owner".into(),
            platform: None,
        }
    }

    /// A request from this machine, as the listener would mark it.
    async fn get_with(app: Router, uri: &str, header: Option<(&str, &str)>) -> Response {
        get_from(app, uri, header, Some([127, 0, 0, 1])).await
    }

    async fn get_from(
        app: Router,
        uri: &str,
        header: Option<(&str, &str)>,
        peer: Option<[u8; 4]>,
    ) -> Response {
        let mut request = Request::builder().uri(uri);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        if let Some(peer) = peer {
            request = request.extension(ConnectInfo(SocketAddr::from((peer, 40000))));
        }
        app.oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
    }

    /// The owner segment of a link to `owner`'s Borg.
    fn seg(owner: &str) -> String {
        published::letters(owner.as_bytes())
    }

    fn header_of(response: &Response, name: header::HeaderName) -> &str {
        response
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn a_page_opens_in_its_own_origin_and_a_report_downloads() {
        let root = tempfile::tempdir().unwrap();
        let (page, _) = published::store(root.path(), "snake.html", b"<script>1</script>").unwrap();
        let (report, _) = published::store(root.path(), "report.pdf", b"%PDF-").unwrap();
        let (drawing, _) = published::store(root.path(), "logo.svg", b"<svg/>").unwrap();
        let app = router_at(Some(root.path().to_path_buf()), None);

        let html = get_with(
            app.clone(),
            &format!("/s/{}/{page}/snake.html", seg("local")),
            None,
        )
        .await;
        assert_eq!(html.status(), StatusCode::OK);
        assert_eq!(header_of(&html, header::CONTENT_TYPE), "text/html");
        assert!(header_of(&html, header::CONTENT_DISPOSITION).starts_with("inline"));
        let csp = header_of(&html, header::CONTENT_SECURITY_POLICY);
        assert!(csp.starts_with("sandbox "), "{csp}");
        assert!(
            !csp.contains("allow-same-origin"),
            "a page must never get this address's origin"
        );
        assert!(!csp.contains("allow-top-navigation"), "{csp}");
        assert_eq!(header_of(&html, header::X_CONTENT_TYPE_OPTIONS), "nosniff");
        assert_eq!(header_of(&html, header::CACHE_CONTROL), "private, no-store");

        let pdf = get_with(
            app.clone(),
            &format!("/s/{}/{report}/report.pdf", seg("local")),
            None,
        )
        .await;
        assert_eq!(header_of(&pdf, header::CONTENT_TYPE), "application/pdf");
        assert_eq!(
            header_of(&pdf, header::CONTENT_DISPOSITION),
            "attachment; filename=\"report.pdf\""
        );
        assert!(header_of(&pdf, header::CONTENT_SECURITY_POLICY).starts_with("sandbox "));

        // A drawing that can carry script is a download, not a page.
        let svg = get_with(
            app,
            &format!("/s/{}/{drawing}/logo.svg", seg("local")),
            None,
        )
        .await;
        assert!(header_of(&svg, header::CONTENT_DISPOSITION).starts_with("attachment"));
    }

    #[tokio::test]
    async fn a_link_that_names_nothing_published_is_not_found() {
        let root = tempfile::tempdir().unwrap();
        let (id, _) = published::store(root.path(), "a.txt", b"a").unwrap();
        let app = router_at(Some(root.path().to_path_buf()), None);
        let local = seg("local");
        for uri in [
            format!("/s/{local}/{id}/b.txt"),
            format!("/s/{local}/{}/a.txt", "f".repeat(32)),
            format!("/s/{}/{id}/a.txt", seg("someone-else")),
            // The owner is spelled in letters, never named outright.
            format!("/s/local/{id}/a.txt"),
            format!("/s/{local}/{id}/..%2Fa.txt"),
            format!("/s/{local}/..%2F{id}/a.txt"),
        ] {
            let response = get_with(app.clone(), &uri, None).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
        let nowhere = router_at(None, None);
        let response = get_with(nowhere, &format!("/s/{local}/{id}/a.txt"), None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_borg_nobody_hosts_serves_its_own_machine_only() {
        let root = tempfile::tempdir().unwrap();
        let (id, _) = published::store(root.path(), "a.txt", b"a").unwrap();
        let app = router_at(Some(root.path().to_path_buf()), None);
        let uri = format!("/s/{}/{id}/a.txt", seg("local"));

        let here = get_from(app.clone(), &uri, None, Some([127, 0, 0, 1])).await;
        assert_eq!(here.status(), StatusCode::OK);
        let elsewhere = get_from(app.clone(), &uri, None, Some([192, 168, 1, 20])).await;
        assert_eq!(elsewhere.status(), StatusCode::FORBIDDEN);
        // A visitor is somebody a front names; without one the header is only a claim.
        let claimed = get_from(
            app.clone(),
            &uri,
            Some((VISITOR_HEADER, "ben")),
            Some([10, 0, 0, 7]),
        )
        .await;
        assert_eq!(claimed.status(), StatusCode::FORBIDDEN);
        let unknown = get_from(app, &uri, None, None).await;
        assert_eq!(unknown.status(), StatusCode::FORBIDDEN);
    }

    /// A tunnel or a reverse proxy on this machine connects from this
    /// machine for somebody who is not on it, and says so in a header.
    #[tokio::test]
    async fn a_borg_nobody_hosts_refuses_what_a_proxy_on_its_machine_passes_on() {
        let root = tempfile::tempdir().unwrap();
        let (id, _) = published::store(root.path(), "a.txt", b"a").unwrap();
        let app = router_at(Some(root.path().to_path_buf()), None);
        let uri = format!("/s/{}/{id}/a.txt", seg("local"));

        for (name, value) in [
            ("x-forwarded-for", "203.0.113.50"),
            ("x-forwarded-for", "127.0.0.1"),
            ("x-real-ip", "203.0.113.50"),
            ("forwarded", "for=203.0.113.50"),
        ] {
            let passed_on = get_with(app.clone(), &uri, Some((name, value))).await;
            assert_eq!(passed_on.status(), StatusCode::FORBIDDEN, "{name}: {value}");
        }
        // A header that names no proxy changes nothing.
        let direct = get_with(app, &uri, Some(("accept", "text/plain"))).await;
        assert_eq!(direct.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn a_hosted_borg_serves_its_owner_and_named_visitors_and_nobody_unnamed() {
        let root = tempfile::tempdir().unwrap();
        let (id, _) = published::store(root.path(), "a.txt", b"a").unwrap();
        let app = router_at(Some(root.path().to_path_buf()), Some(hosted()));
        let uri = format!("/s/{}/{id}/a.txt", seg("ana"));

        let owner = get_with(app.clone(), &uri, Some(("x-agent-owner", "ana"))).await;
        assert_eq!(owner.status(), StatusCode::OK);
        // Its front is another machine: who it names is what counts.
        let through_front = get_from(
            app.clone(),
            &uri,
            Some(("x-agent-owner", "ana")),
            Some([10, 0, 0, 7]),
        )
        .await;
        assert_eq!(through_front.status(), StatusCode::OK);
        let visitor = get_with(app.clone(), &uri, Some((VISITOR_HEADER, "ben"))).await;
        assert_eq!(visitor.status(), StatusCode::OK);

        let unnamed = get_with(app.clone(), &uri, None).await;
        assert_eq!(unnamed.status(), StatusCode::FORBIDDEN);
        let other_owner = get_with(app.clone(), &uri, Some(("x-agent-owner", "ben"))).await;
        assert_eq!(other_owner.status(), StatusCode::FORBIDDEN);
        let empty_visitor = get_with(app.clone(), &uri, Some((VISITOR_HEADER, " "))).await;
        assert_eq!(empty_visitor.status(), StatusCode::FORBIDDEN);
        // The link names whose Borg holds the file; another owner's path is not here.
        let wrong_owner = get_with(
            app,
            &format!("/s/{}/{id}/a.txt", seg("local")),
            Some(("x-agent-owner", "ana")),
        )
        .await;
        assert_eq!(wrong_owner.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn the_storage_stand_in_goes_before_a_pages_own_scripts_and_after_its_doctype() {
        let placed = |html: &str| {
            let out = String::from_utf8(with_storage_stand_in(html.as_bytes().to_vec())).unwrap();
            let at = out
                .find(STORAGE_STAND_IN)
                .expect("the stand-in is in the page");
            assert_eq!(
                out.replace(STORAGE_STAND_IN, ""),
                html,
                "the page itself is unchanged"
            );
            out[..at].to_string()
        };
        assert_eq!(
            placed("<!DOCTYPE html><html><HEAD lang=\"en\"><script>a()</script></head></html>"),
            "<!DOCTYPE html><html><HEAD lang=\"en\">"
        );
        assert_eq!(
            placed("<!doctype html><html><body><header>x</header>"),
            "<!doctype html><html>"
        );
        assert_eq!(
            placed("<!doctype html><script>a()</script>"),
            "<!doctype html>"
        );
        assert_eq!(placed("<script>a()</script>"), "");
        assert_eq!(placed(""), "");
    }
}
