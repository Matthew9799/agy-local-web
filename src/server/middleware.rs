//! HTTP security response headers middleware (CSP, XFO, nosniff, Referrer-Policy).

use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::auth::{extract_cookie, get_rp_info, SESSION_COOKIE_NAME};

fn is_mutating_method(m: &Method) -> bool {
    matches!(
        *m,
        Method::POST | Method::PUT | Method::PATCH | Method::DELETE
    )
}

fn origin_matches_server(headers: &HeaderMap, origin: &str) -> bool {
    let origin_norm = origin.trim().trim_end_matches('/').to_ascii_lowercase();
    if let Ok(pinned) = std::env::var("AGY_WEB_ORIGIN") {
        let p = pinned.trim().trim_end_matches('/').to_ascii_lowercase();
        if !p.is_empty() {
            return origin_norm == p;
        }
    }
    let (_, expected) = get_rp_info(headers);
    let host_hdr = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost")
        .trim()
        .to_ascii_lowercase();
    origin_norm == expected.to_ascii_lowercase()
        || origin_norm == format!("http://{host_hdr}")
        || origin_norm == format!("https://{host_hdr}")
}

pub(super) async fn security_headers_mw(req: Request<Body>, next: Next) -> Response {
    if is_mutating_method(req.method()) {
        let headers = req.headers();
        let has_cookie_auth = extract_cookie(headers, SESSION_COOKIE_NAME).is_some();
        let sfs = headers
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.trim().to_ascii_lowercase());
        if matches!(sfs.as_deref(), Some("cross-site")) {
            return (
                StatusCode::FORBIDDEN,
                "Cross-site mutating request blocked by CSRF policy",
            )
                .into_response();
        }
        if let Some(origin) = headers
            .get(header::ORIGIN)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !origin_matches_server(headers, origin) {
                return (
                    StatusCode::FORBIDDEN,
                    "Cross-origin mutating request blocked by CSRF policy",
                )
                    .into_response();
            }
        } else if has_cookie_auth && matches!(sfs.as_deref(), Some("same-site")) {
            return (
                StatusCode::FORBIDDEN,
                "Same-site cross-origin mutating request missing Origin",
            )
                .into_response();
        }
    }

    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert(
        "x-content-type-options",
        HeaderValue::from_static("nosniff"),
    );
    h.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    h.insert(
        "referrer-policy",
        HeaderValue::from_static("strict-origin-when-cross-origin"),
    );
    // v5.3.7 security fix (restores the CSP the deleted Python backend emitted):
    //   - script/style: self only, plus 'unsafe-inline' for styles because
    //     index.html uses inline `style=` attributes (no inline <script>
    //     exists anywhere in the frontend).
    //   - img: self + data: (the TOTP QR is a data: SVG) + blob:
    //   - frame: 'self' for the upload PDF preview iframe.
    //   - connect: self + ws: for the terminal WebSocket. (The bare ws:/wss:
    //     schemes deliberately stay: CSP3 'self' is NOT reliably matched
    //     against same-host ws:// URLs across browsers, and the terminal
    //     connects to `location.host`. script-src 'self' already blocks the
    //     only realistic path to opening such a socket. See THREAT_MODEL
    //     residual-risk register.)
    //   - worker: 'self' for the /sw.js service worker.
    if !h.contains_key(header::CONTENT_SECURITY_POLICY) {
        h.insert(
            "content-security-policy",
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
                 img-src 'self' data: blob:; frame-src 'self'; connect-src 'self' ws: wss:; \
                 worker-src 'self'; base-uri 'self'; form-action 'self'; object-src 'none'",
            ),
        );
    }
    resp
}
