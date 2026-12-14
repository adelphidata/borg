//! Serves what a Borg has published (`cortex::published`) at
//! `/s/<owner>/<id>/<name>`.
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

use std::path::PathBuf;

use axum::extract::{Path, State};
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
            owner,
            hosted,
        })
}

impl Published {
    /// A hosted Borg is reached only through what fronts it, which names
    /// the signed-in person one of two ways. A request that names nobody did
    /// not come that way.
    fn admits(&self, headers: &HeaderMap) -> bool {
        let Some(hosted) = &self.hosted else {
            return true;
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

async fn serve(
    State(state): State<Published>,
    Path((owner, id, name)): Path<(String, String, String)>,
    headers: HeaderMap,
) -> Response {
    if !state.admits(&headers) {
        return (StatusCode::FORBIDDEN, "sign in to open this link").into_response();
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

    async fn get_with(app: Router, uri: &str, header: Option<(&str, &str)>) -> Response {
        let mut request = Request::builder().uri(uri);
        if let Some((name, value)) = header {
            request = request.header(name, value);
        }
        app.oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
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

        let html = get_with(app.clone(), &format!("/s/local/{page}/snake.html"), None).await;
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

        let pdf = get_with(app.clone(), &format!("/s/local/{report}/report.pdf"), None).await;
        assert_eq!(header_of(&pdf, header::CONTENT_TYPE), "application/pdf");
        assert_eq!(
            header_of(&pdf, header::CONTENT_DISPOSITION),
            "attachment; filename=\"report.pdf\""
        );
        assert!(header_of(&pdf, header::CONTENT_SECURITY_POLICY).starts_with("sandbox "));

        // A drawing that can carry script is a download, not a page.
        let svg = get_with(app, &format!("/s/local/{drawing}/logo.svg"), None).await;
        assert!(header_of(&svg, header::CONTENT_DISPOSITION).starts_with("attachment"));
    }

    #[tokio::test]
    async fn a_link_that_names_nothing_published_is_not_found() {
        let root = tempfile::tempdir().unwrap();
        let (id, _) = published::store(root.path(), "a.txt", b"a").unwrap();
        let app = router_at(Some(root.path().to_path_buf()), None);
        for uri in [
            format!("/s/local/{id}/b.txt"),
            format!("/s/local/{}/a.txt", "f".repeat(32)),
            format!("/s/someone-else/{id}/a.txt"),
            format!("/s/local/{id}/..%2Fa.txt"),
            format!("/s/local/..%2F{id}/a.txt"),
        ] {
            let response = get_with(app.clone(), &uri, None).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
        }
        let nowhere = router_at(None, None);
        let response = get_with(nowhere, &format!("/s/local/{id}/a.txt"), None).await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn a_hosted_borg_serves_its_owner_and_named_visitors_and_nobody_unnamed() {
        let root = tempfile::tempdir().unwrap();
        let (id, _) = published::store(root.path(), "a.txt", b"a").unwrap();
        let app = router_at(Some(root.path().to_path_buf()), Some(hosted()));
        let uri = format!("/s/ana/{id}/a.txt");

        let owner = get_with(app.clone(), &uri, Some(("x-agent-owner", "ana"))).await;
        assert_eq!(owner.status(), StatusCode::OK);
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
            &format!("/s/local/{id}/a.txt"),
            Some(("x-agent-owner", "ana")),
        )
        .await;
        assert_eq!(wrong_owner.status(), StatusCode::NOT_FOUND);
    }
}
