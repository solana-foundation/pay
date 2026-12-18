//! pay.sh's icon at the connector's own origin.
//!
//! MCP hosts show a connector by the icon of the server it points at: the
//! icons its server info declares (see `pay_mcp`'s `PAY_ICONS`) or, failing
//! that, the favicon at `mcp.pay.sh`. Without these a host draws a letter.
//! The files are connect.pay.sh's icon, compiled in so they need no disk.

use axum::Router;
use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;

const SVG: &[u8] = include_bytes!("../assets/icon.svg");
const PNG_512: &[u8] = include_bytes!("../assets/icon-512.png");
const PNG_180: &[u8] = include_bytes!("../assets/apple-touch-icon.png");
const ICO: &[u8] = include_bytes!("../assets/favicon.ico");

/// Icons change with the brand, not per deploy: a day keeps hosts fresh.
const CACHE: &str = "public, max-age=86400";

/// The icon routes, stateless.
pub fn routes<S: Clone + Send + Sync + 'static>() -> Router<S> {
    Router::new()
        .route("/favicon.ico", get(|| async { icon(ICO, "image/x-icon") }))
        .route("/favicon.svg", get(|| async { icon(SVG, "image/svg+xml") }))
        .route("/icon.svg", get(|| async { icon(SVG, "image/svg+xml") }))
        .route(
            "/icon-512.png",
            get(|| async { icon(PNG_512, "image/png") }),
        )
        .route(
            "/apple-touch-icon.png",
            get(|| async { icon(PNG_180, "image/png") }),
        )
}

fn icon(bytes: &'static [u8], content_type: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
            (header::CACHE_CONTROL, HeaderValue::from_static(CACHE)),
            // An SVG opened directly must not run anything.
            (
                header::CONTENT_SECURITY_POLICY,
                HeaderValue::from_static("default-src 'none'; style-src 'unsafe-inline'"),
            ),
            (
                header::X_CONTENT_TYPE_OPTIONS,
                HeaderValue::from_static("nosniff"),
            ),
        ],
        bytes,
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    #[tokio::test]
    async fn every_icon_is_served_with_its_type() {
        for (path, content_type, magic) in [
            ("/favicon.ico", "image/x-icon", &[0u8, 0, 1, 0][..]),
            ("/apple-touch-icon.png", "image/png", b"\x89PNG"),
            ("/icon-512.png", "image/png", b"\x89PNG"),
            ("/icon.svg", "image/svg+xml", b"<svg"),
            ("/favicon.svg", "image/svg+xml", b"<svg"),
        ] {
            let response = routes::<()>()
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{path}");
            assert_eq!(
                response.headers()[header::CONTENT_TYPE],
                content_type,
                "{path}"
            );
            assert!(
                response.headers()[header::CACHE_CONTROL]
                    .to_str()
                    .unwrap()
                    .contains("max-age")
            );
            let body = axum::body::to_bytes(response.into_body(), 1 << 20)
                .await
                .unwrap();
            assert!(body.starts_with(magic), "{path}");
        }
    }
}
