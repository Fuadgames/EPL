use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{HeaderValue, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
    Json,
};
use dashmap::DashMap;
use serde_json::json;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::state::now_ms;

#[derive(Clone)]
pub struct RateLimiter {
    max_requests: usize,
    window_ms: i64,
    buckets: Arc<DashMap<String, (usize, i64)>>,
}

impl RateLimiter {
    pub fn new(max_requests: usize, window_ms: i64) -> Self {
        Self {
            max_requests,
            window_ms,
            buckets: Arc::new(DashMap::new()),
        }
    }

    pub fn check(&self, ip: &str) -> bool {
        let now = now_ms();
        if self.buckets.len() > 1000 {
            self.buckets.retain(|_, (_, reset_at)| now <= *reset_at);
            if self.buckets.len() > 10_000 {
                // Prevent unbounded memory allocation under spoofed flood attacks
                self.buckets.clear();
            }
        }
        let mut entry = self.buckets.entry(ip.to_string()).or_insert((0, now + self.window_ms));
        if now > entry.1 {
            *entry = (1, now + self.window_ms);
            return true;
        }
        if entry.0 >= self.max_requests {
            return false;
        }
        entry.0 += 1;
        true
    }
}

pub fn extract_client_ip(req: &Request) -> String {
    // Prefer Vercel/reverse-proxy edge IP headers (non-client-spoofable on Vercel)
    if let Some(vercel_ip) = req
        .headers()
        .get("x-vercel-forwarded-for")
        .or_else(|| req.headers().get("x-real-ip"))
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 64)
    {
        return vercel_ip.to_string();
    }
    if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        let peer = addr.ip();
        if !peer.is_loopback() {
            return peer.to_string();
        }
    }
    if let Some(xff) = req.headers().get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
        // When behind a local trusted proxy, take the rightmost proxy-appended IP
        if let Some(last) = xff
            .split(',')
            .next_back()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 64)
        {
            return last.to_string();
        }
    }
    if let Some(ConnectInfo(addr)) = req.extensions().get::<ConnectInfo<SocketAddr>>() {
        return addr.ip().to_string();
    }
    "unknown".to_string()
}

pub async fn security_headers_middleware(req: Request, next: Next) -> Response {
    let mut res = next.run(req).await;
    let headers = res.headers_mut();
    headers.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    headers.insert("x-frame-options", HeaderValue::from_static("SAMEORIGIN"));
    headers.insert("x-xss-protection", HeaderValue::from_static("1; mode=block"));
    res
}

pub async fn rate_limit_middleware(
    State(limiter): State<RateLimiter>,
    req: Request,
    next: Next,
) -> Response {
    let ip = extract_client_ip(&req);
    if !limiter.check(&ip) {
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": "Too many requests, please slow down." })),
        )
            .into_response();
    }
    next.run(req).await
}

fn is_sanitizer_exempt(path: &str) -> bool {
    path.starts_with("/api/apps/publish")
        || path.starts_with("/api/ai/moderate-app")
        || path.starts_with("/api/ai/moderate-user")
        || path.starts_with("/api/ai/moderate-review")
        || path.starts_with("/api/ai/moderate-all-reviews")
        || path.starts_with("/api/ai/admin-help")
        || path.starts_with("/api/admin/")
        || path.starts_with("/api/extra/")
        || path.starts_with("/api/translate")
}

const FORBIDDEN_BODY_PHRASES: &[&str] = &[
    "epl studio hacked",
    "тебя взломали",
    "you hacked by kamil",
    "you hacked",
    "fuada was hacked",
    "fuada",
    "взломали",
];

pub async fn body_limit_and_sanitize_middleware(req: Request, next: Next) -> Response {
    let path = req.uri().path().to_string();
    if !path.starts_with("/api") {
        return next.run(req).await;
    }

    let max_bytes: usize = if path == "/api/files/upload" || path == "/api/build" {
        25 * 1024 * 1024
    } else {
        2 * 1024 * 1024
    };

    let (parts, body) = req.into_parts();
    let bytes = match axum::body::to_bytes(body, max_bytes).await {
        Ok(b) => b,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                Json(json!({ "error": "Request body exceeds limit." })),
            )
                .into_response();
        }
    };

    if !bytes.is_empty() && !is_sanitizer_exempt(&path) {
        // Avoid false positives in raw base64 payloads by inspecting parsed JSON excluding base64Data for uploads
        let should_reject = if path == "/api/files/upload" {
            if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                if let Some(obj) = v.as_object_mut() {
                    obj.remove("base64Data");
                }
                let lower = v.to_string().to_lowercase();
                FORBIDDEN_BODY_PHRASES.iter().any(|p| lower.contains(p))
            } else {
                false
            }
        } else {
            let lower = String::from_utf8_lossy(&bytes).to_lowercase();
            FORBIDDEN_BODY_PHRASES.iter().any(|p| lower.contains(p))
        };

        if should_reject {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Forbidden content detected." })),
            )
                .into_response();
        }
    }

    let rebuilt = Request::from_parts(parts, Body::from(bytes));
    next.run(rebuilt).await
}
