use axum::{extract::Request, middleware::Next, response::Response};
use epl_studio_backend::{
    build_router,
    config::AppConfig,
    state::AppState,
};
use http::Uri;
use percent_encoding::{AsciiSet, CONTROLS};
use std::str::FromStr;
use std::sync::{Arc, OnceLock};
use tower::ServiceBuilder;
use vercel_runtime::{axum::VercelLayer, Error};

/// Encode non-URI-safe path characters (like spaces/UTF-8) per RFC 3986 path segment rules
/// without double-encoding valid segments.
const PATH_SEGMENT_ENCODE: &AsciiSet = &CONTROLS
    .add(b' ')
    .add(b'"')
    .add(b'#')
    .add(b'<')
    .add(b'>')
    .add(b'?')
    .add(b'`')
    .add(b'{')
    .add(b'}')
    .add(b'%');

fn encode_uri_path(raw: &str) -> String {
    raw.split('/')
        .map(|seg| {
            let decoded = percent_encoding::percent_decode_str(seg).decode_utf8_lossy();
            percent_encoding::utf8_percent_encode(&decoded, PATH_SEGMENT_ENCODE).to_string()
        })
        .collect::<Vec<_>>()
        .join("/")
}

static APP_STATE: OnceLock<Arc<AppState>> = OnceLock::new();

fn get_app_state() -> Arc<AppState> {
    APP_STATE
        .get_or_init(|| {
            // Ensure Vercel serverless mode is active even if evaluated locally via `vc dev`.
            if std::env::var("VERCEL").is_err() {
                unsafe {
                    std::env::set_var("VERCEL", "1");
                }
            }
            let config = AppConfig::load();
            AppState::new(config)
        })
        .clone()
}

/// Normalizes Vercel catch-all rewritten request URIs so Axum always sees the real
/// `/api/...` or `/ws/...` route path while keeping percent-encoding valid for `http::Uri`.
async fn normalize_vercel_uri(mut req: Request, next: Next) -> Response {
    let orig_uri = req.uri().clone();
    let orig_path = orig_uri.path();

    let mut extracted_route: Option<String> = None;
    let mut kept_pairs: Vec<String> = Vec::new();

    if let Some(q) = orig_uri.query() {
        for part in q.split('&').filter(|p| !p.is_empty()) {
            if let Some(val) = part.strip_prefix("__route=") {
                let decoded = percent_encoding::percent_decode_str(val)
                    .decode_utf8_lossy()
                    .to_string();
                if decoded.starts_with('/') {
                    extracted_route = Some(encode_uri_path(&decoded));
                }
            } else {
                kept_pairs.push(part.to_string());
            }
        }
    }

    let mut target_path = orig_path.to_string();
    if orig_path == "/api/index" || orig_path == "/index" {
        if let Some(route) = extracted_route {
            target_path = route;
        } else if let Some(header_path) = req
            .headers()
            .get("x-vercel-original-url")
            .or_else(|| req.headers().get("x-forwarded-uri"))
            .or_else(|| req.headers().get("x-matched-path"))
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split('?').next().unwrap_or(s))
            .filter(|p| (p.starts_with("/api/") && *p != "/api/index") || p.starts_with("/ws/"))
        {
            target_path = encode_uri_path(header_path);
        }
    }

    let rebuilt = if kept_pairs.is_empty() {
        target_path
    } else {
        format!("{target_path}?{}", kept_pairs.join("&"))
    };

    if rebuilt != orig_uri.to_string() {
        if let Ok(new_uri) = Uri::from_str(&rebuilt) {
            *req.uri_mut() = new_uri;
        }
    }

    next.run(req).await
}

#[tokio::main]
async fn main() -> Result<(), Error> {
    let state = get_app_state();
    let router = build_router(state).layer(axum::middleware::from_fn(normalize_vercel_uri));

    let app = ServiceBuilder::new()
        .layer(VercelLayer::new())
        .service(router);

    vercel_runtime::run(app).await
}
