use axum::http::{header, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use rust_embed::RustEmbed;
use std::sync::Arc;

/// The built `apps/web` SPA, embedded at compile time.
///
/// In debug builds rust-embed reads from disk, so `bun run dev` in `apps/web`
/// is picked up without recompiling borgd. Release builds bake the files in, so
/// one `borgd` binary is the daemon *and* its web UI.
///
/// `build.rs` creates the folder when it is missing, so a clean checkout
/// compiles before anyone has run the web build; an empty set falls back to
/// [`not_bundled`] rather than 404ing.
#[derive(RustEmbed)]
#[folder = "$CARGO_MANIFEST_DIR/../../apps/web/dist"]
struct WebAssets;

const INDEX: &str = "index.html";
/// The viewer build (`apps/web/vite.viewer.config.ts`): what draws an
/// artifact outside the apps.
const VIEWER_SCRIPT: &str = "viewer/viewer.js";
const VIEWER_STYLE: &str = "viewer/viewer.css";

/// The viewer's script and style sheet, or `None` when this binary was
/// built without the web build.
pub fn viewer() -> Option<(String, String)> {
    let text = |path: &str| {
        let file = WebAssets::get(path)?;
        String::from_utf8(file.data.into_owned()).ok()
    };
    Some((text(VIEWER_SCRIPT)?, text(VIEWER_STYLE)?))
}

/// Vite emits content-hashed build output here; everything else is a route.
const ASSET_DIR: &str = "assets/";

/// How the SPA signs in, which `index.html` carries as
/// `<meta name="borg-auth" content="…">` so it is known before the first call:
/// `token` (ask for a client token) or `proxy` (whatever serves this page
/// signed the person in already).
pub fn router(auth_mode: &'static str) -> Router {
    let index = IndexPage::build(auth_mode);
    Router::new()
        .route("/ui", get(|| async { Redirect::permanent("/ui/") }))
        .route("/ui/", {
            let index = index.clone();
            get(move || async move { index.response() })
        })
        .route(
            "/ui/{*path}",
            get(move |uri: Uri| async move {
                let path = uri.path().trim_start_matches("/ui/");
                if path == INDEX {
                    return index.response();
                }
                if WebAssets::get(path).is_some() {
                    return serve(path);
                }
                // A missing build artifact is a real 404. Answering it with
                // index.html would hand the browser HTML for a `<script>` and
                // surface as a MIME error instead of the actual problem.
                if path.starts_with(ASSET_DIR) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                // Anything else is a client-side route; let the SPA resolve it.
                index.response()
            }),
        )
}

/// `index.html` marked with the sign-in mode, built once with the router:
/// the page and its ETag, or `None` when no web build is embedded.
#[derive(Clone)]
struct IndexPage(Option<Arc<(String, String)>>);

impl IndexPage {
    fn build(auth_mode: &str) -> Self {
        Self(WebAssets::get(INDEX).map(|file| {
            let html = mark_auth_mode(&String::from_utf8_lossy(&file.data), auth_mode);
            let etag = format!("\"{:x}-{auth_mode}\"", content_hash(&file));
            Arc::new((html, etag))
        }))
    }

    fn response(&self) -> Response {
        let Some(page) = &self.0 else {
            return not_bundled();
        };
        let (html, etag) = page.as_ref();
        (
            [
                (header::CONTENT_TYPE, "text/html; charset=utf-8"),
                (header::CACHE_CONTROL, "no-cache"),
                (header::ETAG, etag.as_str()),
            ],
            html.clone(),
        )
            .into_response()
    }
}

/// Put `<meta name="borg-auth" content="{mode}">` first in `<head>`.
fn mark_auth_mode(html: &str, mode: &str) -> String {
    let meta = format!(r#"<meta name="borg-auth" content="{mode}">"#);
    match html.find("<head>") {
        Some(at) => {
            let end = at + "<head>".len();
            format!("{}{meta}{}", &html[..end], &html[end..])
        }
        None => format!("{meta}{html}"),
    }
}

fn content_hash(file: &rust_embed::EmbeddedFile) -> u64 {
    u64::from_be_bytes(
        file.metadata.sha256_hash()[..8]
            .try_into()
            .unwrap_or_default(),
    )
}

fn serve(path: &str) -> Response {
    let Some(file) = WebAssets::get(path) else {
        return not_bundled();
    };

    let mime = mime_guess::from_path(path).first_or_octet_stream();
    // Vite content-hashes everything under assets/, so those are immutable.
    // index.html must revalidate or an upgraded binary keeps serving the old app.
    let cache_control = if path.starts_with(ASSET_DIR) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    let etag = format!("\"{:x}\"", content_hash(&file));

    (
        [
            (header::CONTENT_TYPE, mime.as_ref()),
            (header::CACHE_CONTROL, cache_control),
            (header::ETAG, etag.as_str()),
        ],
        file.data,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt as _;

    async fn body_string(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), 64 * 1024)
            .await
            .expect("read response body");
        String::from_utf8_lossy(&bytes).to_string()
    }

    #[test]
    fn the_sign_in_mode_is_the_first_thing_in_head() {
        let html = "<!doctype html><html><head><title>B</title></head></html>";
        assert_eq!(
            mark_auth_mode(html, "proxy"),
            r#"<!doctype html><html><head><meta name="borg-auth" content="proxy"><title>B</title></head></html>"#
        );
    }

    /// A file missing from the embed must fall back to the "not bundled"
    /// help page: a real HTML answer naming the fix, not an empty 200 the
    /// browser renders as a blank screen.
    #[tokio::test]
    async fn serve_missing_file_answers_not_bundled_help_page() {
        let resp = serve("__not_in_any_build__.bin");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_TYPE)
                .expect("fallback page must declare a content type"),
            "text/html; charset=utf-8"
        );
        let body = body_string(resp).await;
        assert!(
            body.contains("just web-build"),
            "fallback must name the fix command: {body}"
        );
    }

    /// A missing content-hashed build artifact is a real 404 — answering
    /// with index.html surfaces as a browser MIME error instead of the
    /// actual problem.
    #[tokio::test]
    async fn missing_hashed_asset_is_404_not_spa_fallback() {
        let resp = router("token")
            .oneshot(
                Request::builder()
                    .uri("/ui/assets/__no_such_chunk__.js")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }
}

/// Shown when borgd was built without running the web build first.
fn not_bundled() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        "<!doctype html><meta charset=utf-8><title>Borg</title>\
         <h1>Borg</h1><p>The web UI is not bundled in this build. \
         Run <code>just web-build</code> and rebuild borgd.</p>",
    )
        .into_response()
}
