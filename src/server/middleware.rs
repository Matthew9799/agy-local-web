//! HTTP security response headers middleware (CSP, XFO, nosniff, Referrer-Policy).

use axum::body::Body;
use axum::http::{HeaderValue, Request};
use axum::middleware::Next;
use axum::response::Response;

pub(super) async fn security_headers_mw(req: Request<Body>, next: Next) -> Response {
    let mut resp = next.run(req).await;
    let h = resp.headers_mut();
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    h.insert("referrer-policy", HeaderValue::from_static("strict-origin-when-cross-origin"));
    // v5.3.7 security fix (restores the CSP the deleted Python backend emitted):
    //   - script/style: self only, plus 'unsafe-inline' for styles because
    //     index.html uses inline `style=` attributes (no inline <script>
    //     exists anywhere in the frontend).
    //   - img: self + data: (the TOTP QR is a data: SVG) + blob:
    //   - frame: 'self' for the upload PDF preview iframe.
    //   - connect: self + ws: for the terminal WebSocket.
    //   - worker: 'self' for the /sw.js service worker.
    h.insert(
        "content-security-policy",
        HeaderValue::from_static(
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; \
             img-src 'self' data: blob:; frame-src 'self'; connect-src 'self' ws: wss:; \
             worker-src 'self'; base-uri 'self'; form-action 'self'; object-src 'none'",
        ),
    );
    resp
}
