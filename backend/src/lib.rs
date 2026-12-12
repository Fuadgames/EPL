pub mod ai;
pub mod auth;
pub mod builder;
pub mod collab;
pub mod config;
pub mod drpl;
pub mod drpl_catalog_data;
pub mod firestore;
pub mod middleware;
pub mod routes;
pub mod state;

use axum::{
    body::Body,
    extract::{DefaultBodyLimit, Request, State},
    http::{header, HeaderValue, Method, StatusCode},
    middleware as axum_mw,
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json, Router,
};
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;
use tower_http::{
    compression::CompressionLayer,
    cors::{AllowOrigin, CorsLayer},
    services::{ServeDir, ServeFile},
};

use crate::middleware::{
    body_limit_and_sanitize_middleware, rate_limit_middleware, security_headers_middleware,
    RateLimiter,
};
use crate::state::AppState;

fn with_rate_limit(
    method_router: axum::routing::MethodRouter<Arc<AppState>>,
    max_requests: usize,
    window_ms: i64,
) -> axum::routing::MethodRouter<Arc<AppState>> {
    let limiter = RateLimiter::new(max_requests, window_ms);
    method_router.route_layer(axum_mw::from_fn_with_state(limiter, rate_limit_middleware))
}

async fn api_not_found() -> impl IntoResponse {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "error": "API endpoint not found" })),
    )
}

async fn vite_dev_proxy_handler(
    State(state): State<Arc<AppState>>,
    req: Request,
) -> Response {
    let Some(ref base) = state.config.vite_dev_url else {
        return (StatusCode::NOT_FOUND, "Frontend dist not found").into_response();
    };

    let path_and_query = req
        .uri()
        .path_and_query()
        .map(|pq| pq.as_str())
        .unwrap_or("/");
    let target_url = format!("{base}{path_and_query}");
    let method = req.method().clone();
    let req_headers = req.headers().clone();

    let body_bytes = match axum::body::to_bytes(req.into_body(), 10 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return (StatusCode::BAD_REQUEST, "Body too large").into_response(),
    };

    let mut proxy_req = state.http.request(method, &target_url);
    for (name, val) in &req_headers {
        if name != header::HOST && name != header::CONTENT_LENGTH {
            proxy_req = proxy_req.header(name, val);
        }
    }
    if !body_bytes.is_empty() {
        proxy_req = proxy_req.body(body_bytes);
    }

    match proxy_req.send().await {
        Ok(resp) => {
            let status = resp.status();
            let resp_headers = resp.headers().clone();
            let bytes = resp.bytes().await.unwrap_or_default();
            let mut builder = Response::builder().status(status);
            for (name, val) in &resp_headers {
                if name != header::TRANSFER_ENCODING && name != header::CONTENT_LENGTH {
                    builder = builder.header(name, val);
                }
            }
            builder
                .body(Body::from(bytes))
                .unwrap_or_else(|_| StatusCode::BAD_GATEWAY.into_response())
        }
        Err(e) => (
            StatusCode::BAD_GATEWAY,
            format!("Vite dev server unreachable at {base}: {e}"),
        )
            .into_response(),
    }
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let global_api_limiter = RateLimiter::new(300, 60_000);

    let api_router = Router::new()
        .route("/health", get(routes::handle_health))
        .route(
            "/desktop-app/generate-link",
            with_rate_limit(get(routes::handle_desktop_generate_link), 30, 60_000),
        )
        .route(
            "/files/upload",
            with_rate_limit(post(routes::handle_file_upload), 40, 60_000),
        )
        .route("/files/{id}/{name}", get(routes::handle_file_serve))
        .route(
            "/ai/moderate-app",
            with_rate_limit(post(ai::handle_moderate_app), 20, 60_000),
        )
        .route(
            "/ai/moderate-review",
            with_rate_limit(post(ai::handle_moderate_review), 30, 60_000),
        )
        .route(
            "/ai/moderate-all-reviews",
            with_rate_limit(post(ai::handle_moderate_all_reviews), 10, 60_000),
        )
        .route(
            "/ai/moderate-user",
            with_rate_limit(post(ai::handle_moderate_user), 30, 60_000),
        )
        .route(
            "/auth/google-sync",
            with_rate_limit(post(routes::handle_google_sync), 30, 60_000),
        )
        .route(
            "/apps/publish",
            with_rate_limit(post(routes::handle_apps_publish), 15, 60_000),
        )
        .route(
            "/admin/manual-review",
            with_rate_limit(post(routes::handle_admin_manual_review), 60, 60_000),
        )
        .route(
            "/admin/moderation-logs",
            with_rate_limit(get(routes::handle_admin_moderation_logs), 60, 60_000),
        )
        .route(
            "/admin/users",
            with_rate_limit(get(routes::handle_admin_users), 60, 60_000),
        )
        .route(
            "/ai/admin-help",
            with_rate_limit(post(ai::handle_admin_help), 30, 60_000),
        )
        .route(
            "/apps/vote",
            with_rate_limit(post(routes::handle_apps_vote), 30, 60_000),
        )
        .route(
            "/admin/delete-app",
            with_rate_limit(post(routes::handle_admin_delete_app), 60, 60_000),
        )
        .route(
            "/admin/delete-user",
            with_rate_limit(post(routes::handle_admin_delete_user), 30, 60_000),
        )
        .route(
            "/admin/ban",
            with_rate_limit(post(routes::handle_admin_ban), 30, 60_000),
        )
        .route(
            "/admin/give-coins",
            with_rate_limit(post(routes::handle_admin_give_coins), 60, 60_000),
        )
        .route(
            "/admin/set-role",
            with_rate_limit(post(routes::handle_admin_set_role), 60, 60_000),
        )
        .route(
            "/admin/verify-role",
            with_rate_limit(post(routes::handle_admin_verify_role), 60, 60_000),
        )
        .route(
            "/ai/hourly-moderation-status",
            get(ai::handle_hourly_status),
        )
        .route(
            "/ai/run-hourly-moderation",
            with_rate_limit(post(ai::handle_run_hourly), 10, 60_000),
        )
        .route(
            "/premium/generate",
            with_rate_limit(post(routes::handle_premium_generate), 30, 60_000),
        )
        .route(
            "/premium/redeem",
            with_rate_limit(post(routes::handle_premium_redeem), 20, 60_000),
        )
        .route(
            "/extra/troll",
            with_rate_limit(post(routes::handle_extra_troll), 120, 60_000),
        )
        .route(
            "/extra/control",
            with_rate_limit(post(routes::handle_extra_control), 180, 60_000),
        )
        .route("/extra/poll/{uid}", get(routes::handle_extra_poll))
        .route(
            "/extra/control-status/{targetUid}",
            get(routes::handle_extra_control_status),
        )
        .route(
            "/create-checkout-session",
            with_rate_limit(post(routes::handle_create_checkout_session), 20, 60_000),
        )
        .route("/verify-session", get(routes::handle_verify_session))
        .route(
            "/ai/generate",
            with_rate_limit(post(ai::handle_ai_generate), 30, 60_000),
        )
        .route(
            "/ai/generate-image",
            with_rate_limit(post(ai::handle_ai_generate_image), 15, 60_000),
        )
        .route(
            "/translate",
            with_rate_limit(post(ai::handle_translate), 180, 60_000),
        )
        .route(
            "/build",
            with_rate_limit(post(builder::handle_build_create), 15, 60_000),
        )
        .route("/build/{buildId}/status", get(builder::handle_build_status))
        .route(
            "/build/{buildId}/download",
            get(builder::handle_build_download),
        )
        .route("/collab/create", post(collab::handle_collab_create))
        .route("/collab/{sessionId}", get(collab::handle_collab_get))
        .fallback(api_not_found)
        .layer(axum_mw::from_fn_with_state(
            global_api_limiter,
            rate_limit_middleware,
        ));

    let base_router = Router::new()
        .nest("/api", api_router)
        .route("/ws/collab", get(collab::handle_collab_ws));

    let full_router = if state.config.vite_dev_url.is_some() {
        base_router.fallback(any(vite_dev_proxy_handler))
    } else if state.config.is_serverless {
        // Static assets and SPA routes are served by Vercel Edge CDN (`dist/`).
        base_router.fallback(api_not_found)
    } else {
        let index_path = state.config.dist_dir.join("index.html");
        let serve_dir =
            ServeDir::new(&state.config.dist_dir).fallback(ServeFile::new(index_path));
        base_router.fallback_service(serve_dir)
    };

    let configured_origin = state.config.app_url.clone();
    let cors_layer = CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin: &HeaderValue, _| {
            origin
                .to_str()
                .ok()
                .is_some_and(|o| crate::config::is_allowed_origin(o, &configured_origin))
        }))
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::PATCH,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            header::CONTENT_TYPE,
            header::AUTHORIZATION,
            header::HeaderName::from_static("x-admin-secret"),
            header::HeaderName::from_static("x-client-id"),
        ]);

    full_router
        .with_state(state)
        .layer(DefaultBodyLimit::max(26 * 1024 * 1024))
        .layer(axum_mw::from_fn(body_limit_and_sanitize_middleware))
        .layer(cors_layer)
        .layer(axum_mw::from_fn(security_headers_middleware))
        .layer(CompressionLayer::new())
}

pub fn spawn_background_tasks(state: Arc<AppState>) {
    // 1) WebSocket collab heartbeat every 30s
    collab::spawn_collab_heartbeat(state.clone());

    // 2) Expired build artifacts cleanup every 30m
    let st_builds = state.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30 * 60));
        interval.tick().await; // skip immediate tick at t=0
        loop {
            interval.tick().await;
            builder::cleanup_expired_builds(&st_builds);
        }
    });

    // 3) Hourly AI moderation: initial lightweight pass after 90s, then every 1h
    let st_mod_init = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(90)).await;
        let tok = crate::auth::get_server_firestore_token(&st_mod_init).await;
        ai::execute_hourly_moderation(st_mod_init, tok, true).await;
    });

    let st_mod_loop = state;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60 * 60));
        interval.tick().await; // skip immediate tick at t=0
        loop {
            interval.tick().await;
            let tok = crate::auth::get_server_firestore_token(&st_mod_loop).await;
            ai::execute_hourly_moderation(st_mod_loop.clone(), tok, true).await;
        }
    });
}
