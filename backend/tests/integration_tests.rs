use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
};
use base64::{
    engine::general_purpose::{STANDARD as B64, URL_SAFE_NO_PAD as B64URL},
    Engine as _,
};
use epl_studio_backend::{
    ai::{moderate_user_with_nemotron, moderate_with_nemotron, normalize_for_moderation},
    build_router,
    builder::{generate_standalone_app_html, validate_zip_archive, BuildAppMetadata, BuildPlatform},
    config::{is_allowed_origin, AppConfig},
    drpl::{prepare_code_with_precompiled_drpl, transpile_drpl},
    firestore::firestore_patch,
    routes::resolve_request_origin,
    state::{now_ms, AppState},
};
use jsonwebtoken::{encode, jwk::Jwk, Algorithm, EncodingKey, Header};
use rsa::{pkcs1::EncodeRsaPrivateKey, traits::PublicKeyParts, RsaPrivateKey};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;
use yrs::updates::decoder::Decode;
use yrs::{Doc, GetString, ReadTxn, StateVector, Text, Transact, Update};

fn test_state() -> (Arc<AppState>, PathBuf) {
    let base_tmp = std::env::temp_dir().join(format!("epl_test_{}", uuid::Uuid::new_v4()));
    let uploads_root = base_tmp.join("uploads");
    let builds_dir = base_tmp.join("builds");
    let data_dir = base_tmp.join("data");
    let dist_dir = PathBuf::from("dist");
    std::fs::create_dir_all(&uploads_root).unwrap();
    std::fs::create_dir_all(&builds_dir).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();

    let mut cfg = AppConfig::load();
    cfg.uploads_root = uploads_root;
    cfg.builds_dir = builds_dir;
    cfg.data_dir = data_dir;
    cfg.dist_dir = dist_dir;
    cfg.vite_dev_url = None;
    cfg.firebase = None;
    cfg.is_serverless = false;
    cfg.gemini_api_key.clear();
    cfg.openrouter_api_key.clear();

    (AppState::new(cfg), base_tmp)
}

#[derive(Serialize)]
struct TestJwtClaims<'a> {
    aud: &'a str,
    iss: String,
    sub: &'a str,
    user_id: &'a str,
    email: Option<&'a str>,
    email_verified: bool,
    iat: i64,
    exp: i64,
}

struct TestJwtIssuer {
    encoding_key: EncodingKey,
    project_id: &'static str,
}

impl TestJwtIssuer {
    async fn attach(state: &AppState) -> Self {
        let mut rng = rand::thread_rng();
        let priv_key = RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let der = priv_key.to_pkcs1_der().unwrap();
        let n_b64 = B64URL.encode(priv_key.n().to_bytes_be());
        let e_b64 = B64URL.encode(priv_key.e().to_bytes_be());
        let jwk: Jwk = serde_json::from_value(json!({
            "kty": "RSA",
            "use": "sig",
            "alg": "RS256",
            "kid": "test-kid-1",
            "n": n_b64,
            "e": e_b64
        }))
        .unwrap();

        let mut guard = state.google_jwks.lock().await;
        *guard = (now_ms() / 1000 + 86_400, vec![jwk]);
        drop(guard);

        Self {
            encoding_key: EncodingKey::from_rsa_der(der.as_bytes()),
            project_id: "gen-lang-client-0943849163",
        }
    }

    fn mint(&self, uid: &str, email: Option<&str>, email_verified: bool) -> String {
        let now_s = now_ms() / 1000;
        let claims = TestJwtClaims {
            aud: self.project_id,
            iss: format!("https://securetoken.google.com/{}", self.project_id),
            sub: uid,
            user_id: uid,
            email,
            email_verified,
            iat: now_s - 10,
            exp: now_s + 3600,
        };
        let mut header = Header::new(Algorithm::RS256);
        header.kid = Some("test-kid-1".to_string());
        encode(&header, &claims, &self.encoding_key).unwrap()
    }
}

async fn json_body(res: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(res.into_body(), 20 * 1024 * 1024)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

#[test]
fn test_drpl_transpiler_polyglot_and_sandbox() {
    let src = r##"
use3d(lighting="studio")
car3d(name="racer", x=0, y=1, color="#10b981")
def boost(val):
  if val > 0:
    move3d("racer", 0, 0, val)
  end
end
frame?
  boost(1.5)
end
"##;
    let res = transpile_drpl(src);
    assert!(
        !res.diagnostics.iter().any(|d| d.severity == "error"),
        "unexpected errors: {:?}",
        res.diagnostics
    );
    assert!(res.js_code.contains(r#"rt.spawn("use3d""#));
    assert!(res.js_code.contains(r#"rt.spawn("car3d""#));
    assert!(res.js_code.contains("rt.onUpdate"));

    let blocked = transpile_drpl("window.location = 'https://evil.example';");
    assert!(blocked.diagnostics.iter().any(|d| d.severity == "error"));

    let conflict = transpile_drpl("use3d()\nuse2d()\nbox3d(name=\"b\")");
    assert!(conflict
        .diagnostics
        .iter()
        .any(|d| d.severity == "warning" && d.message.contains("3D + 2D conflict")));
}

#[test]
fn test_precompiled_drpl_extraction() {
    let epl_code = r##"
started?
  create{type=world, background=#09090b}
  difrenopt {mode=2d, fps=60}
    use2d(bg="#060913")
    player2d(name="hero", x=50, y=100)
    frame?
      move2d("hero", 1, 0)
    end
  end
end
"##;
    let (processed, blocks) = prepare_code_with_precompiled_drpl(epl_code);
    assert_eq!(blocks.len(), 1);
    assert!(processed.contains("__drplIndex=0"));
    assert!(blocks[0].js_code.contains(r#"rt.spawn("player2d""#));
}

#[test]
fn test_yrs_v1_roundtrip() {
    // Real Y.encodeStateAsUpdate output from yjs@13.6.33
    let yjs_b64 = "AQHlhfm2DgAEAQRjb2RlInN0YXJ0ZWQ/CiAgY3JlYXRle3R5cGU9cGxheWVyfQplbmQA";
    let yjs_bytes = B64.decode(yjs_b64).unwrap();

    let d_from_js = Doc::new();
    let t_from_js = d_from_js.get_or_insert_text("code");
    {
        let update = Update::decode_v1(&yjs_bytes).unwrap();
        let mut txn = d_from_js.transact_mut();
        txn.apply_update(update).unwrap();
    }
    let decoded_str = {
        let txn = d_from_js.transact();
        t_from_js.get_string(&txn)
    };
    assert_eq!(decoded_str, "started?\n  create{type=player}\nend");

    let d1 = Doc::new();
    let t1 = d1.get_or_insert_text("code");
    {
        let mut txn = d1.transact_mut();
        t1.insert(&mut txn, 0, "started?\nend");
    }
    let bytes = d1
        .transact()
        .encode_state_as_update_v1(&StateVector::default());

    let d2 = Doc::new();
    let t2 = d2.get_or_insert_text("code");
    {
        let update = Update::decode_v1(&bytes).unwrap();
        let mut txn = d2.transact_mut();
        txn.apply_update(update).unwrap();
    }
    let content = {
        let txn = d2.transact();
        t2.get_string(&txn)
    };
    assert_eq!(content, "started?\nend");
}

#[tokio::test]
async fn test_moderation_rules() {
    let (state, tmp) = test_state();

    let norm = normalize_for_moderation("f.u.c.k");
    assert!(norm.contains("fuck"));

    let bad_app = moderate_with_nemotron(&state, "Test", "fuck this", "code", None, true, true).await;
    assert!(!bad_app.approved);

    let ok_game = moderate_with_nemotron(
        &state,
        "Space Shooter",
        "Destroy enemy ships",
        "create{type=enemy, health=100}",
        None,
        true,
        true,
    )
    .await;
    assert!(ok_game.approved);

    // Unverified elevated role MUST be rejected
    let unverified_admin = moderate_user_with_nemotron(
        &state,
        "Alice",
        "alice@example.com",
        "hi",
        "",
        "admin",
        false,
        true,
        true,
    )
    .await;
    assert!(!unverified_admin.approved);

    // Verified elevated role MUST be approved
    let verified_dev = moderate_user_with_nemotron(
        &state,
        "Dev",
        "dev@example.com",
        "hi",
        "",
        "developer",
        true,
        true,
        true,
    )
    .await;
    assert!(verified_dev.approved);

    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn test_http_endpoints_and_builds() {
    let (state, tmp) = test_state();
    let issuer = TestJwtIssuer::attach(&state).await;
    let dev_tok = issuer.mint("dev_bootstrap_1", Some("fufazada@gmail.com"), true);
    let user1_tok = issuer.mint("user_1", Some("user1@example.com"), true);
    let target_tok = issuer.mint("u_target", Some("target@example.com"), true);
    let app = build_router(state.clone());

    // 1. Health
    let res = app
        .clone()
        .oneshot(Request::get("/api/health").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let body = json_body(res).await;
    assert_eq!(body["status"], "ok");

    // 2. Unauthenticated upload must be rejected (401), authenticated upload succeeds (>2MB),
    //    and dangerous SVG/HTML files are served safely with attachment + sandbox CSP.
    let payload_bytes = vec![b'A'; 2_500_000];
    let upload_body = json!({
        "fileName": "big sprite.png",
        "mimeType": "image/png",
        "base64Data": format!("data:image/png;base64,{}", B64.encode(&payload_bytes))
    });
    let unauth_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/files/upload")
                .header("content-type", "application/json")
                .body(Body::from(upload_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth_res.status(), StatusCode::UNAUTHORIZED);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/files/upload")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {user1_tok}"))
                .body(Body::from(upload_body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let up_json = json_body(res).await;
    let file_url = up_json["url"].as_str().unwrap().to_string();
    assert_eq!(up_json["size"], 2_500_000);

    let res = app
        .clone()
        .oneshot(Request::get(&file_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers()["content-type"], "image/png");

    let svg_upload = json!({
        "fileName": "xss.svg",
        "mimeType": "image/svg+xml",
        "base64Data": format!("data:image/svg+xml;base64,{}", B64.encode(b"<svg><script>alert(1)</script></svg>"))
    });
    let svg_up_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/files/upload")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {user1_tok}"))
                .body(Body::from(svg_upload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(svg_up_res.status(), StatusCode::OK);
    let svg_url = json_body(svg_up_res).await["url"].as_str().unwrap().to_string();
    let svg_get = app
        .clone()
        .oneshot(Request::get(svg_url).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(svg_get.status(), StatusCode::OK);
    let disp = svg_get.headers()["content-disposition"].to_str().unwrap();
    assert!(disp.contains("attachment"));
    let csp = svg_get.headers()["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("default-src 'none'"));

    // 3. Premium code generation & redemption (RBAC + auth checks)
    let gen_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/premium/generate")
                .header("content-type", "application/json")
                .body(Body::from(json!({ "tier": "ultra", "generatePack": true }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gen_unauth.status(), StatusCode::UNAUTHORIZED);

    let gen_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/premium/generate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {user1_tok}"))
                .body(Body::from(json!({ "tier": "ultra", "generatePack": true }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gen_forbidden.status(), StatusCode::FORBIDDEN);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/premium/generate")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {dev_tok}"))
                .body(Body::from(json!({ "tier": "ultra", "generatePack": true }).to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let gen_json = json_body(res).await;
    assert_eq!(gen_json["codes"].as_array().unwrap().len(), 3);
    let ultra_code = gen_json["codes"][2]["code"].as_str().unwrap().to_string();

    let redeem_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/premium/redeem")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({ "code": ultra_code, "userId": "user_1" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(redeem_unauth.status(), StatusCode::UNAUTHORIZED);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/premium/redeem")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {user1_tok}"))
                .body(Body::from(
                    json!({ "code": ultra_code, "userId": "user_1" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let red_json = json_body(res).await;
    assert_eq!(red_json["tier"], "ultra");

    // Second redeem must fail
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/premium/redeem")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {target_tok}"))
                .body(Body::from(
                    json!({ "code": ultra_code, "userId": "u_target" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // 4. Extra premium relay (auth + staff check on send, owner check on poll)
    let troll_forbidden = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/extra/troll")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {user1_tok}"))
                .body(Body::from(
                    json!({
                        "targetUid": "u_target",
                        "event": { "eventId": "ev1", "kind": "troll_message", "title": "Hi" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(troll_forbidden.status(), StatusCode::FORBIDDEN);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/extra/troll")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {dev_tok}"))
                .body(Body::from(
                    json!({
                        "targetUid": "u_target",
                        "event": { "eventId": "ev1", "kind": "troll_message", "title": "Hi" }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let wrong_poll = app
        .clone()
        .oneshot(
            Request::get("/api/extra/poll/u_target")
                .header("authorization", format!("Bearer {user1_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(wrong_poll.status(), StatusCode::FORBIDDEN);

    let res = app
        .clone()
        .oneshot(
            Request::get("/api/extra/poll/u_target")
                .header("authorization", format!("Bearer {target_tok}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let poll_json = json_body(res).await;
    assert_eq!(poll_json["events"].as_array().unwrap().len(), 1);

    // 5. Collab session create & get (create requires auth)
    let collab_unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/collab/create")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "ownerId": "dev1",
                        "ownerName": "Dev",
                        "projectName": "Test Collab"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(collab_unauth.status(), StatusCode::UNAUTHORIZED);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/collab/create")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {dev_tok}"))
                .body(Body::from(
                    json!({
                        "ownerId": "dev_bootstrap_1",
                        "ownerName": "Dev",
                        "projectName": "Test Collab"
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let collab_json = json_body(res).await;
    let sid = collab_json["session"]["id"].as_str().unwrap().to_string();
    assert_eq!(sid.len(), 6);

    let res = app
        .clone()
        .oneshot(
            Request::get(format!("/api/collab/{sid}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let meta = json_body(res).await;
    assert_eq!(meta["projectName"], "Test Collab");

    // 6. Sanitizer blocks bad payload on non-exempt route, allows on /api/ai/moderate-app
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/collab/create")
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {dev_tok}"))
                .body(Body::from(
                    json!({ "ownerId": "dev_bootstrap_1", "projectName": "epl studio hacked" })
                        .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // 7. Unknown /api route returns JSON 404 (not index.html)
    let res = app
        .clone()
        .oneshot(Request::get("/api/no-such-route").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    let err_json = json_body(res).await;
    assert_eq!(err_json["error"], "API endpoint not found");

    // 7b. Client-side SPA route returns HTTP 200 (not 404) when dist/index.html is built
    if std::path::Path::new("dist/index.html").exists() {
        let spa_res = app
            .clone()
            .oneshot(Request::get("/premium").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(spa_res.status(), StatusCode::OK);
    }

    // 8. Build pipeline for epl, macos, linux, android, ios
    for (plat, expected_ext) in [
        ("epl", ".epl.html"),
        ("macos", ".zip"),
        ("linux", ".zip"),
        ("android", ".zip"),
        ("ios", ".mobileconfig"),
    ] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/build")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({
                            "projectId": "p1",
                            "platform": plat,
                            "version": "1.0.0",
                            "appData": {
                                "title": "My Rust Test App",
                                "code": "started?\n  create{type=world, background=#09090b}\n  create{type=text_label, text=\"Hello\", x=20, y=20}\nend",
                                "iconUrl": "/favicon.png"
                            }
                        })
                        .to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let b_json = json_body(res).await;
        let build_id = b_json["buildId"].as_str().unwrap().to_string();

        let mut completed = false;
        let mut dl_url = String::new();
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let st_res = app
                .clone()
                .oneshot(
                    Request::get(format!("/api/build/{build_id}/status"))
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            let st_json = json_body(st_res).await;
            if st_json["status"] == "completed" {
                completed = true;
                dl_url = st_json["downloadUrl"].as_str().unwrap().to_string();
                assert!(st_json["fileName"].as_str().unwrap().ends_with(expected_ext));
                break;
            }
            assert_ne!(
                st_json["status"], "failed",
                "build {plat} failed: {:?}",
                st_json["error"]
            );
        }
        assert!(completed, "build {plat} timed out");

        let dl_res = app
            .clone()
            .oneshot(Request::get(&dl_url).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(dl_res.status(), StatusCode::OK);
        let dl_bytes = axum::body::to_bytes(dl_res.into_body(), 20 * 1024 * 1024)
            .await
            .unwrap();
        assert!(dl_bytes.len() > 1000);

        if expected_ext == ".zip" {
            let job = state.build_jobs.get(&build_id).unwrap();
            let entries = validate_zip_archive(job.file_path.as_ref().unwrap()).unwrap();
            assert!(entries >= 5);
            assert_eq!(job.platform, match plat {
                "macos" => BuildPlatform::Macos,
                "linux" => BuildPlatform::Linux,
                _ => BuildPlatform::Android,
            });
        }
    }

    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn test_vercel_production_domain_and_serverless_mode() {
    let (state_box, tmp) = {
        let base_tmp = std::env::temp_dir().join(format!("epl_vercel_{}", uuid::Uuid::new_v4()));
        let uploads_root = base_tmp.join("uploads");
        let builds_dir = base_tmp.join("builds");
        let data_dir = base_tmp.join("data");
        std::fs::create_dir_all(&uploads_root).unwrap();
        std::fs::create_dir_all(&builds_dir).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        let mut cfg = AppConfig::load();
        assert_eq!(cfg.app_url, "https://epl-eta.vercel.app");
        cfg.uploads_root = uploads_root;
        cfg.builds_dir = builds_dir;
        cfg.data_dir = data_dir;
        // Point dist_dir at a non-existent folder to verify embedded icon fallback in serverless mode.
        cfg.dist_dir = base_tmp.join("missing_dist");
        cfg.vite_dev_url = None;
        cfg.is_serverless = true;
        cfg.gemini_api_key.clear();
        cfg.openrouter_api_key.clear();
        (AppState::new(cfg), base_tmp)
    };

    // Check origin resolution across Vercel proxy headers, explicit Origin, and default fallback.
    let mut proxy_headers = axum::http::HeaderMap::new();
    proxy_headers.insert("x-forwarded-proto", "https".parse().unwrap());
    proxy_headers.insert("x-forwarded-host", "epl-eta.vercel.app".parse().unwrap());
    assert_eq!(
        resolve_request_origin(&proxy_headers, &state_box.config.app_url),
        "https://epl-eta.vercel.app"
    );
    let empty_headers = axum::http::HeaderMap::new();
    assert_eq!(
        resolve_request_origin(&empty_headers, &state_box.config.app_url),
        "https://epl-eta.vercel.app"
    );

    let app = build_router(state_box.clone());

    // Check CORS header on request from production domain.
    let cors_res = app
        .clone()
        .oneshot(
            Request::get("/api/health")
                .header("origin", "https://epl-eta.vercel.app")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(cors_res.status(), StatusCode::OK);
    assert_eq!(
        cors_res.headers().get("access-control-allow-origin").unwrap(),
        "https://epl-eta.vercel.app"
    );

    // Check serverless synchronous iOS WebClip build + https://epl-eta.vercel.app/player?id= URL.
    let build_res = app
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/api/build")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({
                        "projectId": "proj_vercel_1",
                        "platform": "ios",
                        "version": "1.0.0",
                        "appData": {
                            "id": "proj_vercel_1",
                            "title": "Vercel Space App",
                            "code": "started?\n  create{type=world, background=#09090b}\nend",
                            "iconUrl": "/favicon.png"
                        }
                    })
                    .to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(build_res.status(), StatusCode::OK);
    let b_json = json_body(build_res).await;
    assert_eq!(b_json["status"], "completed");
    assert_eq!(b_json["progress"], 100);
    let b64_str = b_json["fileBase64"].as_str().expect("serverless build returns inline base64");
    let decoded_xml = String::from_utf8(B64.decode(b64_str).unwrap()).unwrap();
    assert!(decoded_xml.contains("https://epl-eta.vercel.app/player?id=proj_vercel_1"));

    let _ = std::fs::remove_dir_all(tmp);
}

#[tokio::test]
async fn test_security_and_transpiler_regressions() {
    // 1. CORS origin allowlist must reject suffix-spoofed domains
    assert!(is_allowed_origin("https://epl-eta.vercel.app", "https://epl-eta.vercel.app"));
    assert!(is_allowed_origin("https://epl-eta-git-main.vercel.app", "https://epl-eta.vercel.app"));
    assert!(is_allowed_origin("http://localhost:3000", "https://epl-eta.vercel.app"));
    assert!(!is_allowed_origin("https://epl-eta.vercel.app.evil.com", "https://epl-eta.vercel.app"));
    assert!(!is_allowed_origin("https://attacker.example", "https://epl-eta.vercel.app"));

    // 2. DRPL transpiler preserves .and / or: identifiers, object assignments, and blocks sandbox escapes
    let drpl_ok = transpile_drpl(
        "object stats = { or: 1, not: 2 }\nstats.and = true\nif stats.or == 1 and not false:\n  log(\"ok\")\nend",
    );
    assert!(
        !drpl_ok.diagnostics.iter().any(|d| d.severity == "error"),
        "unexpected DRPL diagnostics: {:?}",
        drpl_ok.diagnostics
    );
    assert!(drpl_ok.js_code.contains("stats.and"));
    assert!(drpl_ok.js_code.contains("or:"));
    assert!(drpl_ok.js_code.contains("&&"));

    let drpl_blocked = transpile_drpl("setTimeout(() => {}, 10)\nlet r = Reflect");
    assert!(drpl_blocked.diagnostics.iter().any(|d| d.severity == "error"));

    // 3. Standalone HTML builder escapes </script and rejects javascript: icon URLs
    let meta = BuildAppMetadata {
        title: "Bad </script><script>alert(1)</script> App".to_string(),
        code: "started?\n  log(\"hi </script>\")\nend".to_string(),
        icon_url: Some("javascript:alert(1)".to_string()),
        ..Default::default()
    };
    let html = generate_standalone_app_html(&meta, None);
    assert!(!html.contains("</script><script>alert(1)"));
    assert!(!html.contains("href=\"javascript:"));

    // 4. Empty firestore_patch is a safe no-op even without REST config
    let client = reqwest::Client::new();
    let empty_map = Map::new();
    assert!(firestore_patch(&client, None, "users", "u1", &empty_map, "tok").await.is_ok());
}
