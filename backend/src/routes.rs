use axum::{
    body::Body,
    extract::{Path as AxumPath, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use rand::Rng;
use regex::Regex;
use serde::Deserialize;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use url::Url;

use crate::ai::moderate_with_nemotron;
use crate::auth::{
    get_server_firestore_token, require_roles, resolve_verified_role_and_name, verify_caller,
};
use crate::config::is_allowed_origin;
use crate::firestore::{
    firestore_delete, firestore_get, firestore_list, firestore_patch,
};
use crate::state::{iso_from_now_plus_secs, now_iso, now_ms, parse_iso_ms, AppState, StoredPremiumCode};

const DESKTOP_DRIVE_FILE_ID: &str = "122nysFUK_GBpxPBcwfV0kMSGhbNuRoSy";

fn random_alnum(len: usize, upper_only: bool) -> String {
    const UPPER: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    const LOWER: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
    let alphabet = if upper_only { UPPER } else { LOWER };
    let mut rng = rand::thread_rng();
    (0..len)
        .map(|_| alphabet[rng.gen_range(0..alphabet.len())] as char)
        .collect()
}

fn sha256_hex(input: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    hex::encode(hasher.finalize())
}

// ==================== HEALTH & DESKTOP LINK ====================

pub async fn handle_health() -> impl IntoResponse {
    Json(json!({
        "status": "ok",
        "version": "2.5.0",
        "service": "EPL Studio API v2",
        "timestamp": now_iso()
    }))
}

pub async fn handle_desktop_generate_link(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let drive_view_url = format!(
        "https://drive.google.com/file/d/{DESKTOP_DRIVE_FILE_ID}/view?usp=drive_link"
    );
    let fallback_url = format!(
        "https://drive.usercontent.google.com/download?id={DESKTOP_DRIVE_FILE_ID}&export=download&confirm=t"
    );
    let mut file_name = "EPL Studio Desktop Setup 1.0.0.exe".to_string();
    let mut file_size = "108M".to_string();
    let mut direct_url = fallback_url.clone();
    let mut resolved_live = false;

    let probe_url = format!(
        "https://drive.google.com/uc?export=download&id={DESKTOP_DRIVE_FILE_ID}"
    );

    if let Ok(resp) = state
        .http
        .get(&probe_url)
        .timeout(Duration::from_millis(9000))
        .header(
            "User-Agent",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/126.0.0.0 Safari/537.36",
        )
        .send()
        .await
    {
        let final_url = resp.url().to_string();
        let status_ok = resp.status().is_success();
        let ct = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_lowercase();

        if ct.contains("text/html") {
            if let Ok(html) = resp.text().await {
                static NAME_SIZE_RE: OnceLock<Regex> = OnceLock::new();
                static FORM_RE: OnceLock<Regex> = OnceLock::new();
                static INPUT_RE: OnceLock<Regex> = OnceLock::new();
                static ATTR_NAME_RE: OnceLock<Regex> = OnceLock::new();
                static ATTR_VAL_RE: OnceLock<Regex> = OnceLock::new();

                let ns_re = NAME_SIZE_RE.get_or_init(|| {
                    Regex::new(r#"(?i)class="uc-name-size"[^>]*>\s*<a[^>]*>([^<]+)</a>\s*(?:\(([^)]+)\))?"#).unwrap()
                });
                if let Some(caps) = ns_re.captures(&html) {
                    if let Some(m) = caps.get(1) {
                        file_name = m.as_str().trim().to_string();
                    }
                    if let Some(m) = caps.get(2) {
                        file_size = m.as_str().trim().to_string();
                    }
                }

                let form_re = FORM_RE.get_or_init(|| {
                    Regex::new(r#"(?is)<form[^>]*id="download-form"[^>]*action="([^"]+)"[^>]*>([\s\S]*?)</form>"#).unwrap()
                });
                if let Some(caps) = form_re.captures(&html) {
                    if let Some(action) = caps.get(1).map(|m| m.as_str()) {
                        if let Ok(mut target_url) = Url::parse(action) {
                            let body = caps.get(2).map(|m| m.as_str()).unwrap_or("");
                            let inp_re = INPUT_RE.get_or_init(|| {
                                Regex::new(r#"(?i)<input[^>]*type="hidden"[^>]*>"#).unwrap()
                            });
                            let n_re = ATTR_NAME_RE
                                .get_or_init(|| Regex::new(r#"(?i)name="([^"]+)""#).unwrap());
                            let v_re = ATTR_VAL_RE
                                .get_or_init(|| Regex::new(r#"(?i)value="([^"]*)""#).unwrap());

                            let mut pairs: HashMap<String, String> = target_url
                                .query_pairs()
                                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                                .collect();
                            for tag in inp_re.find_iter(body) {
                                let s = tag.as_str();
                                if let Some(nc) = n_re.captures(s) {
                                    let key = nc[1].to_string();
                                    let val = v_re
                                        .captures(s)
                                        .map(|vc| vc[1].to_string())
                                        .unwrap_or_default();
                                    pairs.insert(key, val);
                                }
                            }
                            {
                                let mut qp = target_url.query_pairs_mut();
                                qp.clear();
                                for (k, v) in pairs {
                                    qp.append_pair(&k, &v);
                                }
                            }
                            direct_url = target_url.to_string();
                            resolved_live = true;
                        }
                    }
                }
            }
        } else if status_ok {
            direct_url = final_url;
            resolved_live = true;
        }
    }

    Json(json!({
        "fileId": DESKTOP_DRIVE_FILE_ID,
        "fileName": file_name,
        "fileSize": file_size,
        "directUrl": direct_url,
        "fallbackUrl": fallback_url,
        "driveViewUrl": drive_view_url,
        "resolvedLive": resolved_live,
        "generatedAt": now_iso()
    }))
}

// ==================== PROJECT FILE UPLOAD & SERVING ====================

fn is_unsafe_inline_mime(mime: &str) -> bool {
    let lower = mime.split(';').next().unwrap_or(mime).trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "text/html"
            | "application/xhtml+xml"
            | "image/svg+xml"
            | "text/javascript"
            | "application/javascript"
            | "application/x-javascript"
            | "text/xml"
            | "application/xml"
    )
}

pub async fn handle_file_upload(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    if let Err(resp) = verify_caller(&state, &headers).await {
        return resp;
    }

    let Some(file_name) = body.get("fileName").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing fileName or base64Data" })),
        )
            .into_response();
    };
    let Some(base64_data) = body.get("base64Data").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing fileName or base64Data" })),
        )
            .into_response();
    };
    let requested_mime = body
        .get("mimeType")
        .and_then(|v| v.as_str())
        .unwrap_or("application/octet-stream");
    let mime_type = if is_unsafe_inline_mime(requested_mime) {
        "application/octet-stream"
    } else {
        requested_mime
    };

    let base_name = Path::new(file_name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let clean_chars: String = base_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '(' | ')' | ' ') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed_clean = clean_chars.trim_start_matches('.').to_string();
    let clean_name = if trimmed_clean.is_empty() || trimmed_clean.eq_ignore_ascii_case("meta.json") {
        format!("file_{}.bin", now_ms())
    } else {
        trimmed_clean
    };

    let raw_b64 = base64_data
        .split_once(',')
        .map(|(_, rhs)| rhs)
        .unwrap_or(base64_data)
        .trim();
    let cleaned_b64: String = raw_b64.chars().filter(|c| !c.is_whitespace()).collect();
    let Ok(buf) = B64.decode(cleaned_b64.as_bytes()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid base64 payload" })),
        )
            .into_response();
    };
    if buf.len() > 18 * 1024 * 1024 {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            Json(json!({ "error": "File exceeds 18MB server upload limit" })),
        )
            .into_response();
    }

    let id_bytes: [u8; 8] = rand::random();
    let id = hex::encode(id_bytes);
    let dir_path = state.config.uploads_root.join(&id);
    if let Err(e) = fs::create_dir_all(&dir_path) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Upload failed: {e}") })),
        )
            .into_response();
    }
    if let Err(e) = fs::write(dir_path.join(&clean_name), &buf) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": format!("Upload failed: {e}") })),
        )
            .into_response();
    }
    if body.get("mimeType").and_then(|v| v.as_str()).is_some() {
        let meta = json!({ "mimeType": mime_type, "originalName": file_name });
        let _ = fs::write(dir_path.join(".meta.json"), meta.to_string());
    }

    let encoded_name = utf8_percent_encode(&clean_name, NON_ALPHANUMERIC).to_string();
    let url = format!("/api/files/{id}/{encoded_name}");
    Json(json!({
        "name": clean_name,
        "url": url,
        "size": buf.len(),
        "mimeType": mime_type
    }))
    .into_response()
}

#[derive(Deserialize)]
pub struct FileServeQuery {
    pub download: Option<String>,
}

pub async fn handle_file_serve(
    State(state): State<Arc<AppState>>,
    AxumPath((id, name)): AxumPath<(String, String)>,
    Query(query): Query<FileServeQuery>,
) -> Response {
    let safe_id: String = id.chars().filter(|c| c.is_ascii_hexdigit()).collect();
    let safe_name = Path::new(&name)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_string();

    if safe_id.is_empty() || safe_name.is_empty() || safe_name.starts_with('.') {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "File not found" })),
        )
            .into_response();
    }

    let dir_path = state.config.uploads_root.join(&safe_id);
    let file_path = dir_path.join(&safe_name);
    if !file_path.exists() {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "File not found" })),
        )
            .into_response();
    }

    let mut mime = "application/octet-stream".to_string();
    let meta_path = dir_path.join(".meta.json");
    if let Ok(raw) = fs::read_to_string(&meta_path) {
        if let Ok(meta) = serde_json::from_str::<Value>(&raw) {
            if let Some(mt) = meta.get("mimeType").and_then(|v| v.as_str()) {
                if !mt.is_empty() {
                    mime = mt.to_string();
                }
            }
        }
    }

    if mime == "application/octet-stream" {
        if let Some(guessed) = mime_guess::from_path(&file_path).first_raw() {
            mime = guessed.to_string();
        }
    }

    let bytes = match tokio::fs::read(&file_path).await {
        Ok(b) => b,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": e.to_string() })),
            )
                .into_response();
        }
    };

    let unsafe_inline = is_unsafe_inline_mime(&mime) || safe_name.to_lowercase().ends_with(".html") || safe_name.to_lowercase().ends_with(".htm") || safe_name.to_lowercase().ends_with(".svg");
    let force_download = query.download.as_deref() == Some("1")
        || safe_name.to_lowercase().ends_with(".exe")
        || unsafe_inline;
    let served_mime = if unsafe_inline {
        "application/octet-stream".to_string()
    } else {
        mime
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, served_mime)
        .header(
            header::HeaderName::from_static("content-security-policy"),
            "default-src 'none'; sandbox",
        );
    if force_download {
        let disp_name = safe_name.replace('"', "");
        builder = builder.header(
            header::CONTENT_DISPOSITION,
            format!("attachment; filename=\"{disp_name}\""),
        );
    }
    builder
        .body(Body::from(bytes))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

// ==================== AUTH / GOOGLE SYNC ====================

pub async fn handle_google_sync(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let Some(profile) = body.get("profile").and_then(|v| v.as_object()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid profile data" })),
        )
            .into_response();
    };
    let uid = caller.uid.as_str();
    let verified_email = caller
        .email
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| profile.get("email").and_then(|v| v.as_str()))
        .unwrap_or("");
    if verified_email.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Verified email required" })),
        )
            .into_response();
    }

    let is_dev_email = caller.email_verified && verified_email == "fufazada@gmail.com";
    let pic = profile.get("picture").and_then(|v| v.as_str()).unwrap_or("");
    let name = profile.get("name").and_then(|v| v.as_str()).unwrap_or("User");

    let mut user_data = json!({
        "uid": uid,
        "name": name,
        "email": verified_email,
        "photoUrl": pic,
        "avatarUrl": pic,
        "region": "Global",
        "friends": [],
        "role": if is_dev_email { "developer" } else { "user" },
        "eplCoins": 0,
        "purchasedItems": [],
        "purchasedApps": [],
        "createdAt": now_iso(),
        "premiumExpiry": Value::Null,
        "isPremium": false
    });

    let base = state.config.firestore_rest_base();
    let tok_opt = if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    };
    if let Ok(Some(existing)) =
        firestore_get(&state.http, base.as_deref(), "users", uid, tok_opt).await
    {
        let mut merged = existing.clone();
        if let Some(new_obj) = user_data.as_object() {
            for (k, v) in new_obj {
                merged.insert(k.clone(), v.clone());
            }
        }
        if is_dev_email {
            merged.insert("role".into(), json!("developer"));
        } else if let Some(role) = existing.get("role") {
            merged.insert("role".into(), role.clone());
        }
        for key in ["isPremium", "premiumTier", "premiumExpiry", "purchasedApps", "friends", "createdAt"] {
            if let Some(val) = existing.get(key) {
                merged.insert(key.into(), val.clone());
            }
        }
        merged.insert(
            "eplCoins".into(),
            existing.get("eplCoins").cloned().unwrap_or_else(|| json!(0)),
        );
        merged.insert(
            "purchasedItems".into(),
            existing
                .get("purchasedItems")
                .cloned()
                .unwrap_or_else(|| json!([])),
        );
        user_data = Value::Object(merged);
    }

    Json(json!({ "success": true, "userData": user_data })).into_response()
}

// ==================== APPS PUBLISH & VOTE ====================

pub async fn handle_apps_publish(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let Some(app_obj) = body.as_object() else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid app data payload" })),
        )
            .into_response();
    };

    let (caller_role, verified_name, _) = resolve_verified_role_and_name(&state, &caller).await;
    let is_staff = matches!(caller_role.as_str(), "admin" | "developer" | "moderator");

    let title = app_obj
        .get("title")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let description = app_obj
        .get("description")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let code = app_obj
        .get("code")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let author_id = caller.uid.clone();
    let author_name = app_obj
        .get("authorName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&verified_name)
        .to_string();

    let title_len = title.chars().count();
    let desc_len = description.chars().count();
    if !(2..=100).contains(&title_len) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Title must be between 2 and 100 characters" })),
        )
            .into_response();
    }
    if !(3..=5000).contains(&desc_len) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Description must be between 3 and 5000 characters" })),
        )
            .into_response();
    }
    if code.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "App code cannot be empty" })),
        )
            .into_response();
    }

    let had_id = app_obj
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);
    let base = state.config.firestore_rest_base();
    let caller_tok_opt = if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    };

    if let Some(ref existing_id) = had_id {
        if let Ok(Some(existing)) =
            firestore_get(&state.http, base.as_deref(), "apps", existing_id, caller_tok_opt).await
        {
            let existing_owner = existing.get("authorId").and_then(|v| v.as_str()).unwrap_or("");
            if !existing_owner.is_empty() && existing_owner != caller.uid && !is_staff {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "You can only update your own apps" })),
                )
                    .into_response();
            }
        }
    }

    let mod_result = moderate_with_nemotron(
        &state,
        &title,
        &description,
        &code,
        Some(&author_name),
        false,
        false,
    )
    .await;

    let is_approved = mod_result.approved;
    let app_id = had_id
        .clone()
        .unwrap_or_else(|| format!("app_{}_{}", now_ms(), random_alnum(6, false)));

    let now_iso_str = now_iso();
    let model_used = mod_result
        .model_used
        .as_deref()
        .unwrap_or(&state.config.openrouter_model);

    let mut published = app_obj.clone();
    published.insert("id".into(), json!(app_id));
    published.insert("title".into(), json!(title));
    published.insert("description".into(), json!(description));
    published.insert("code".into(), json!(code));
    published.insert("authorId".into(), json!(author_id));
    published.insert("authorName".into(), json!(author_name));
    published.insert(
        "status".into(),
        json!(if is_approved { "verified" } else { "rejected" }),
    );
    published.insert(
        "moderationStatus".into(),
        json!(if is_approved { "approved" } else { "rejected" }),
    );
    published.insert("moderationReason".into(), json!(mod_result.reason));
    published.insert("moderationFlags".into(), json!(mod_result.flags));
    published.insert("moderatedAt".into(), json!(now_iso_str));
    published.insert("moderatedBy".into(), json!(model_used));
    published.insert("updatedAt".into(), json!(now_iso_str));

    if had_id.is_none() {
        published.insert("createdAt".into(), json!(now_iso_str));
        published.insert("downloads".into(), json!(0));
        published.insert("rating".into(), json!(5.0));
        published.insert("likes".into(), json!(0));
        published.insert("dislikes".into(), json!(0));
        published.insert("visits".into(), json!(0));
    } else {
        // Prevent clients from forging server counters on update
        for protected_key in ["createdAt", "downloads", "rating", "likes", "dislikes", "visits"] {
            published.remove(protected_key);
        }
    }

    let log_id = format!("mod_{app_id}_{}", now_ms());
    let snippet: String = code.chars().take(800).collect();
    let log_record = json!({
        "id": log_id,
        "appId": app_id,
        "appTitle": title,
        "authorId": author_id,
        "authorName": author_name,
        "approved": is_approved,
        "reason": mod_result.reason,
        "flags": mod_result.flags,
        "riskScore": mod_result.risk_score,
        "model": model_used,
        "createdAt": now_iso_str,
        "codeSnippet": snippet
    });

    let flags_note = if mod_result.flags.is_empty() {
        String::new()
    } else {
        format!(" (Флаги: {})", mod_result.flags.join(", "))
    };
    let req_id = format!("modreq_{app_id}");
    let req_record = json!({
        "id": req_id,
        "type": if is_approved { "ai_moderation_approved" } else { "ai_moderation_alert" },
        "targetId": app_id,
        "targetName": title,
        "requesterId": author_id,
        "requesterName": author_name,
        "reason": format!("[ИИ {}]: {}{flags_note}", if is_approved { "Одобрил" } else { "Отклонил" }, mod_result.reason),
        "status": if is_approved { "approved" } else { "pending" },
        "createdAt": now_iso_str,
        "updatedAt": now_iso_str,
        "appDetails": {
            "title": title,
            "category": app_obj.get("category").and_then(|v| v.as_str()).unwrap_or("Other"),
            "riskScore": mod_result.risk_score,
            "flags": mod_result.flags
        }
    });

    state.record_moderation_log(log_record.clone());
    let server_tok = get_server_firestore_token(&state).await;
    let write_tok = server_tok
        .as_deref()
        .or(caller_tok_opt);
    if let Some(tok) = write_tok {
        let log_map = log_record.as_object().cloned().unwrap_or_default();
        let req_map = req_record.as_object().cloned().unwrap_or_default();
        let (app_res, _, _) = tokio::join!(
            firestore_patch(&state.http, base.as_deref(), "apps", &app_id, &published, tok),
            firestore_patch(&state.http, base.as_deref(), "aiModerationLogs", &log_id, &log_map, tok),
            firestore_patch(&state.http, base.as_deref(), "adminRequests", &req_id, &req_map, tok),
        );
        if let Err(e) = app_res {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
    }

    Json(json!({
        "success": is_approved,
        "approved": is_approved,
        "appId": app_id,
        "reason": mod_result.reason,
        "flags": mod_result.flags,
        "riskScore": mod_result.risk_score,
        "modelUsed": model_used,
        "checkedByAI": mod_result.checked_by_ai != Some(false)
    }))
    .into_response()
}

pub async fn handle_apps_vote(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let user_id = caller.uid.as_str();
    let app_id = body.get("appId").and_then(|v| v.as_str()).unwrap_or("");
    let vote_type = body.get("type").and_then(|v| v.as_str()).unwrap_or("");

    if app_id.is_empty() || (vote_type != "like" && vote_type != "dislike") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid vote parameters" })),
        )
            .into_response();
    }

    let vote_id = format!("{user_id}_{app_id}");
    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        let (existing_vote_res, existing_app_res) = tokio::join!(
            firestore_get(&state.http, base.as_deref(), "votes", &vote_id, Some(tok)),
            firestore_get(&state.http, base.as_deref(), "apps", app_id, Some(tok)),
        );
        let existing_app = match existing_app_res {
            Ok(Some(app)) => app,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "App not found" })),
                )
                    .into_response();
            }
            Err(e) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
            }
        };
        let existing_vote = existing_vote_res.ok().flatten();

        if existing_vote
            .as_ref()
            .and_then(|v| v.get("type").and_then(|t| t.as_str()))
            == Some(vote_type)
        {
            return Json(json!({ "success": true, "message": "Already voted", "type": vote_type }))
                .into_response();
        }

        let cur_likes = existing_app
            .get("likes")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let cur_dislikes = existing_app
            .get("dislikes")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);

        let (next_likes, next_dislikes) = if existing_vote.is_some() {
            if vote_type == "like" {
                (cur_likes.saturating_add(1), (cur_dislikes - 1).max(0))
            } else {
                ((cur_likes - 1).max(0), cur_dislikes.saturating_add(1))
            }
        } else if vote_type == "like" {
            (cur_likes.saturating_add(1), cur_dislikes)
        } else {
            (cur_likes, cur_dislikes.saturating_add(1))
        };

        let mut app_patch = Map::new();
        app_patch.insert("likes".into(), json!(next_likes));
        app_patch.insert("dislikes".into(), json!(next_dislikes));

        let mut vote_patch = Map::new();
        vote_patch.insert("userId".into(), json!(user_id));
        vote_patch.insert("appId".into(), json!(app_id));
        vote_patch.insert("type".into(), json!(vote_type));
        vote_patch.insert("updatedAt".into(), json!(now_iso()));

        let (r_app, r_vote) = tokio::join!(
            firestore_patch(&state.http, base.as_deref(), "apps", app_id, &app_patch, tok),
            firestore_patch(&state.http, base.as_deref(), "votes", &vote_id, &vote_patch, tok),
        );
        if let Err(e) = r_app.and(r_vote) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
    }

    Json(json!({ "success": true, "appId": app_id, "type": vote_type })).into_response()
}

// ==================== ADMIN ENDPOINTS ====================

pub async fn handle_admin_manual_review(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, verified_name) = match require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let app_id = body.get("appId").and_then(|v| v.as_str()).unwrap_or("");
    let action = body.get("action").and_then(|v| v.as_str()).unwrap_or("");
    if app_id.is_empty() || (action != "approve" && action != "reject") {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid review parameters" })),
        )
            .into_response();
    }

    let is_approve = action == "approve";
    let reviewer = body
        .get("reviewerName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&verified_name);
    let reason = body
        .get("reason")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(if is_approve {
            "Одобрено модератором вручную"
        } else {
            "Отклонено модератором вручную"
        });
    let now = now_iso();

    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        let mut app_patch = Map::new();
        app_patch.insert(
            "status".into(),
            json!(if is_approve { "verified" } else { "rejected" }),
        );
        app_patch.insert(
            "moderationStatus".into(),
            json!(if is_approve { "approved" } else { "rejected" }),
        );
        app_patch.insert("moderationReason".into(), json!(reason));
        app_patch.insert("moderatedBy".into(), json!(format!("Admin Manual ({reviewer})")));
        app_patch.insert("moderatedAt".into(), json!(now));

        let mut req_patch = Map::new();
        req_patch.insert(
            "status".into(),
            json!(if is_approve { "approved" } else { "rejected" }),
        );
        req_patch.insert("manualReviewer".into(), json!(reviewer));
        req_patch.insert("updatedAt".into(), json!(now));

        let req_id = format!("modreq_{app_id}");
        let (res_app, _) = tokio::join!(
            firestore_patch(&state.http, base.as_deref(), "apps", app_id, &app_patch, tok),
            firestore_patch(&state.http, base.as_deref(), "adminRequests", &req_id, &req_patch, tok),
        );
        if let Err(e) = res_app {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
    }

    Json(json!({ "success": true, "appId": app_id, "action": action })).into_response()
}

pub async fn handle_admin_moderation_logs(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (caller, _role, _) = match require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let mut merged: HashMap<String, Value> = HashMap::new();
    {
        let local = state.moderation_logs.read();
        for log in local.iter() {
            if let Some(id) = log.get("id").and_then(|v| v.as_str()) {
                merged.insert(id.to_string(), log.clone());
            }
        }
    }

    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        if let Ok(rest_logs) =
            firestore_list(&state.http, base.as_deref(), "aiModerationLogs", Some(tok), 100).await
        {
            for r_log in rest_logs {
                if let Some(id) = r_log.get("id").and_then(|v| v.as_str()).map(ToString::to_string) {
                    merged.insert(id, Value::Object(r_log));
                }
            }
        }
    }

    let mut logs: Vec<Value> = merged.into_values().collect();
    logs.sort_by(|a, b| {
        let ta = a.get("createdAt").and_then(|v| v.as_str()).map(parse_iso_ms).unwrap_or(0);
        let tb = b.get("createdAt").and_then(|v| v.as_str()).map(parse_iso_ms).unwrap_or(0);
        tb.cmp(&ta)
    });
    logs.truncate(120);

    Json(json!({ "logs": logs })).into_response()
}

pub async fn handle_admin_users(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (caller, _role, _) = match require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };

    let base = state.config.firestore_rest_base();
    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        if let Ok(users) = firestore_list(&state.http, base.as_deref(), "users", Some(tok), 200).await {
            if !users.is_empty() {
                return Json(json!({ "users": users })).into_response();
            }
        }
    }
    if let Ok(pub_users) =
        firestore_list(&state.http, base.as_deref(), "users_public", tok_opt, 200).await
    {
        return Json(json!({ "users": pub_users })).into_response();
    }
    Json(json!({ "users": [] })).into_response()
}

pub async fn handle_admin_delete_app(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, _) = match require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(app_id) = body.get("appId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing appId parameter" })),
        )
            .into_response();
    };
    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        if let Err(e) = firestore_delete(&state.http, base.as_deref(), "apps", app_id, tok).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
    }
    Json(json!({ "success": true, "appId": app_id })).into_response()
}

pub async fn handle_admin_delete_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, _) = match require_roles(&state, &headers, &["admin", "developer"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(user_id) = body.get("userId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing userId parameter" })),
        )
            .into_response();
    };
    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        let (r1, r2) = tokio::join!(
            firestore_delete(&state.http, base.as_deref(), "users", user_id, tok),
            firestore_delete(&state.http, base.as_deref(), "users_public", user_id, tok),
        );
        if let Err(e) = r1.and(r2) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
    }
    Json(json!({ "success": true, "userId": user_id })).into_response()
}

pub async fn handle_admin_ban(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, _) = match require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let Some(user_id) = body.get("userId").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing userId parameter" })),
        )
            .into_response();
    };
    let is_banned = body.get("isBanned").and_then(|v| v.as_bool()).unwrap_or(false);
    let reason = body
        .get("reason")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Violation of terms");

    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        let mut patch = Map::new();
        patch.insert("isBanned".into(), json!(is_banned));
        patch.insert(
            "banReason".into(),
            if is_banned { json!(reason) } else { Value::Null },
        );
        let (r1, r2) = tokio::join!(
            firestore_patch(&state.http, base.as_deref(), "users", user_id, &patch, tok),
            firestore_patch(&state.http, base.as_deref(), "users_public", user_id, &patch, tok),
        );
        if let Err(e) = r1.and(r2) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
    }
    Json(json!({ "success": true, "userId": user_id, "isBanned": is_banned })).into_response()
}

pub async fn handle_admin_give_coins(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, _) = match require_roles(&state, &headers, &["admin", "developer"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let uid = body.get("uid").and_then(|v| v.as_str()).unwrap_or("");
    let amount = body.get("amount").and_then(|v| v.as_i64());
    let admin_uid = caller.uid.as_str();

    let Some(amt) = amount else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid parameters" })),
        )
            .into_response();
    };
    if uid.is_empty() || amt.abs() > 1_000_000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid parameters" })),
        )
            .into_response();
    }

    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        let existing = match firestore_get(&state.http, base.as_deref(), "users", uid, Some(tok)).await {
            Ok(Some(u)) => u,
            Ok(None) => {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "User not found" })),
                )
                    .into_response();
            }
            Err(e) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
            }
        };
        let cur_coins = existing
            .get("eplCoins")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let new_coins = cur_coins.saturating_add(amt).max(0);

        let mut u_patch = Map::new();
        u_patch.insert("eplCoins".into(), json!(new_coins));
        if let Err(e) = firestore_patch(&state.http, base.as_deref(), "users", uid, &u_patch, tok).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
        let mut audit = Map::new();
        audit.insert("type".into(), json!("coins"));
        audit.insert("target".into(), json!(uid));
        audit.insert("amount".into(), json!(amt));
        audit.insert("newCoins".into(), json!(new_coins));
        audit.insert("by".into(), json!(admin_uid));
        audit.insert("at".into(), json!(now_iso()));
        let audit_id = format!("coins_{uid}_{}", now_ms());

        let _ = tokio::join!(
            firestore_patch(&state.http, base.as_deref(), "users_public", uid, &u_patch, tok),
            firestore_patch(&state.http, base.as_deref(), "audit", &audit_id, &audit, tok),
        );
        return Json(json!({ "success": true, "uid": uid, "eplCoins": new_coins })).into_response();
    }

    Json(json!({ "success": true, "uid": uid })).into_response()
}

pub async fn handle_admin_set_role(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, _) = match require_roles(&state, &headers, &["admin", "developer"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let uid = body.get("uid").and_then(|v| v.as_str()).unwrap_or("");
    let role = body.get("role").and_then(|v| v.as_str()).unwrap_or("");
    let admin_uid = caller.uid.as_str();

    let valid_roles: HashSet<&str> = ["user", "moderator", "admin", "developer", "shopkeeper"]
        .into_iter()
        .collect();
    if uid.is_empty() || !valid_roles.contains(role) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid parameters" })),
        )
            .into_response();
    }

    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        let mut p = Map::new();
        p.insert("role".into(), json!(role));
        if let Err(e) = firestore_patch(&state.http, base.as_deref(), "users", uid, &p, tok).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
        let mut audit = Map::new();
        audit.insert("type".into(), json!("role_change"));
        audit.insert("target".into(), json!(uid));
        audit.insert("role".into(), json!(role));
        audit.insert("by".into(), json!(admin_uid));
        audit.insert("at".into(), json!(now_iso()));
        let audit_id = format!("role_{uid}_{}", now_ms());
        let _ = tokio::join!(
            firestore_patch(&state.http, base.as_deref(), "users_public", uid, &p, tok),
            firestore_patch(&state.http, base.as_deref(), "audit", &audit_id, &audit, tok),
        );
    }

    Json(json!({ "success": true, "uid": uid, "role": role })).into_response()
}

pub async fn handle_admin_verify_role(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, verified_staff_name) = match require_roles(&state, &headers, &["admin", "developer"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let uid = body.get("uid").and_then(|v| v.as_str()).unwrap_or("");
    if uid.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing uid" })),
        )
            .into_response();
    }
    let admin_uid = caller.uid.as_str();
    let verified_by = body
        .get("adminName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(&verified_staff_name);
    let role_verification = "Role is allowed by dev";
    let verified_at = now_iso();

    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        let mut user_patch = Map::new();
        user_patch.insert("roleVerification".into(), json!(role_verification));
        user_patch.insert("roleVerifiedBy".into(), json!(verified_by));
        user_patch.insert("roleVerifiedByUid".into(), json!(admin_uid));
        user_patch.insert("roleVerifiedAt".into(), json!(verified_at));
        user_patch.insert("isBanned".into(), json!(false));
        user_patch.insert("banReason".into(), Value::Null);
        user_patch.insert("moderationStatus".into(), json!("approved"));

        if let Err(e) = firestore_patch(&state.http, base.as_deref(), "users", uid, &user_patch, tok).await {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }

        let mut pub_patch = Map::new();
        pub_patch.insert("roleVerification".into(), json!(role_verification));
        pub_patch.insert("roleVerifiedBy".into(), json!(verified_by));
        pub_patch.insert("roleVerifiedAt".into(), json!(verified_at));
        pub_patch.insert("isBanned".into(), json!(false));
        pub_patch.insert("banReason".into(), Value::Null);

        let mut audit = Map::new();
        audit.insert("type".into(), json!("role_verified_by_dev"));
        audit.insert("target".into(), json!(uid));
        audit.insert("inscription".into(), json!(role_verification));
        audit.insert("by".into(), json!(admin_uid));
        audit.insert("at".into(), json!(verified_at));
        let audit_id = format!("role_verify_{uid}_{}", now_ms());

        let _ = tokio::join!(
            firestore_patch(&state.http, base.as_deref(), "users_public", uid, &pub_patch, tok),
            firestore_patch(&state.http, base.as_deref(), "audit", &audit_id, &audit, tok),
        );
    }

    Json(json!({
        "success": true,
        "uid": uid,
        "roleVerification": role_verification,
        "roleVerifiedBy": verified_by,
        "roleVerifiedAt": verified_at
    }))
    .into_response()
}

// ==================== PREMIUM CODES ====================

fn normalize_tier(t: Option<&str>) -> &'static str {
    match t {
        Some("plus") => "plus",
        Some("ultra") => "ultra",
        _ => "premium",
    }
}

fn infer_tier_from_code(c: &str) -> &'static str {
    if c.starts_with("PLUS-") {
        "plus"
    } else if c.starts_with("ULTR-") {
        "ultra"
    } else {
        "premium"
    }
}

pub async fn handle_premium_generate(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, _) = match require_roles(&state, &headers, &["admin", "developer"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let admin_uid = caller.uid.as_str();
    let tier_arg = body.get("tier").and_then(|v| v.as_str());
    let generate_pack = body
        .get("generatePack")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let tiers_to_create: Vec<&str> = if generate_pack {
        vec!["plus", "premium", "ultra"]
    } else {
        vec![normalize_tier(tier_arg)]
    };

    let now = now_iso();
    let mut created_entries = Vec::new();
    let base = state.config.firestore_rest_base();
    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });

    for target_tier in tiers_to_create {
        let prefix = match target_tier {
            "plus" => "PLUS",
            "ultra" => "ULTR",
            _ => "PREM",
        };
        let code = format!("{prefix}-{}-{}", random_alnum(4, true), random_alnum(4, true));
        let hash = sha256_hex(&code);

        {
            let mut store = state.premium_codes.write();
            store.insert(
                hash.clone(),
                StoredPremiumCode {
                    tier: Some(target_tier.to_string()),
                    used: false,
                    created_at: now.clone(),
                    created_by: admin_uid.to_string(),
                    used_by: None,
                    used_at: None,
                },
            );
        }

        let entry = json!({
            "id": hash,
            "code": code,
            "tier": target_tier,
            "used": false,
            "createdAt": now,
            "createdBy": admin_uid
        });
        created_entries.push(entry.clone());

        if let Some(tok) = tok_opt {
            let entry_map = entry.as_object().cloned().unwrap_or_default();
            let mut audit = Map::new();
            audit.insert("type".into(), json!("premium_code_generated"));
            audit.insert("tier".into(), json!(target_tier));
            audit.insert("codeHash".into(), json!(hash));
            audit.insert("by".into(), json!(admin_uid));
            audit.insert("at".into(), json!(now));
            let audit_id = format!("pcode_{target_tier}_{}", now_ms());

            let _ = tokio::join!(
                firestore_patch(&state.http, base.as_deref(), "premiumCodes", &hash, &entry_map, tok),
                firestore_patch(&state.http, base.as_deref(), "audit", &audit_id, &audit, tok),
            );
        }
    }

    state.save_premium_codes_to_disk();
    let first = &created_entries[0];
    Json(json!({
        "success": true,
        "id": first["id"],
        "code": first["code"],
        "tier": first["tier"],
        "createdAt": first["createdAt"],
        "codes": created_entries
    }))
    .into_response()
}

pub async fn handle_premium_redeem(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let user_id = caller.uid.as_str();
    let code_raw = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
    if code_raw.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Code is required" })),
        )
            .into_response();
    }

    let clean_code = code_raw.trim().to_uppercase();
    let hash = sha256_hex(&clean_code);
    let base = state.config.firestore_rest_base();
    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });

    let now = now_iso();
    // Atomically check & reserve the local code record under write lock to avoid TOCTOU double-redeem
    enum LocalLookup {
        Reserved(String, StoredPremiumCode),
        AlreadyUsed,
        Missing,
    }

    let local_res = {
        let mut store = state.premium_codes.write();
        if let Some(rec) = store.get_mut(&hash) {
            if rec.used {
                LocalLookup::AlreadyUsed
            } else {
                let tier = rec
                    .tier
                    .as_deref()
                    .unwrap_or_else(|| infer_tier_from_code(&clean_code))
                    .to_string();
                let prev = rec.clone();
                rec.used = true;
                rec.used_by = Some(user_id.to_string());
                rec.used_at = Some(now.clone());
                rec.tier = Some(tier.clone());
                LocalLookup::Reserved(tier, prev)
            }
        } else {
            LocalLookup::Missing
        }
    };

    let (resolved_tier, matched_doc_id, prev_local_rec): (String, String, Option<StoredPremiumCode>) = match local_res {
        LocalLookup::AlreadyUsed => {
            return (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": "Этот промокод уже был активирован" })),
            )
                .into_response();
        }
        LocalLookup::Reserved(tier, prev) => (tier, hash.clone(), Some(prev)),
        LocalLookup::Missing => {
            let mut found_doc: Option<Map<String, Value>> = None;
            if let Some(tok) = tok_opt {
                found_doc = match firestore_get(&state.http, base.as_deref(), "premiumCodes", &hash, Some(tok)).await {
                    Ok(Some(d)) => Some(d),
                    _ => firestore_get(&state.http, base.as_deref(), "premiumCodes", &clean_code, Some(tok))
                        .await
                        .ok()
                        .flatten(),
                };
            }
            let Some(d) = found_doc else {
                return (
                    StatusCode::NOT_FOUND,
                    Json(json!({ "error": "Неверный промокод (Invalid code)" })),
                )
                    .into_response();
            };
            if d.get("used").and_then(|v| v.as_bool()).unwrap_or(false) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Этот промокод уже был активирован" })),
                )
                    .into_response();
            }
            let doc_id = d
                .get("id")
                .and_then(|v| v.as_str())
                .unwrap_or(&hash)
                .to_string();
            let tier = d
                .get("tier")
                .and_then(|v| v.as_str())
                .unwrap_or_else(|| infer_tier_from_code(&clean_code))
                .to_string();
            // Insert under write lock checking again for concurrent remote redeem
            let mut store = state.premium_codes.write();
            if store.get(&hash).is_some_and(|r| r.used) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "Этот промокод уже был активирован" })),
                )
                    .into_response();
            }
            store.insert(
                hash.clone(),
                StoredPremiumCode {
                    tier: Some(tier.clone()),
                    used: true,
                    created_at: d
                        .get("createdAt")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string)
                        .unwrap_or_else(now_iso),
                    created_by: d
                        .get("createdBy")
                        .and_then(|v| v.as_str())
                        .unwrap_or("system")
                        .to_string(),
                    used_by: Some(user_id.to_string()),
                    used_at: Some(now.clone()),
                },
            );
            (tier, doc_id, None)
        }
    };

    let one_year_expiry = iso_from_now_plus_secs(365 * 24 * 3600);

    if let (Some(_), Some(tok)) = (base.as_deref(), tok_opt) {
        let mut u_patch = Map::new();
        u_patch.insert("isPremium".into(), json!(true));
        u_patch.insert("premiumTier".into(), json!(resolved_tier));
        u_patch.insert("premiumExpiry".into(), json!(one_year_expiry));

        let mut pub_patch = Map::new();
        pub_patch.insert("premiumTier".into(), json!(resolved_tier));

        let mut code_patch = Map::new();
        code_patch.insert("used".into(), json!(true));
        code_patch.insert("usedBy".into(), json!(user_id));
        code_patch.insert("usedAt".into(), json!(now));
        code_patch.insert("tier".into(), json!(resolved_tier));

        let mut audit = Map::new();
        audit.insert("type".into(), json!("premium_redeemed"));
        audit.insert("tier".into(), json!(resolved_tier));
        audit.insert("userId".into(), json!(user_id));
        audit.insert("codeHash".into(), json!(hash));
        audit.insert("at".into(), json!(now));
        let audit_id = format!("redeem_{user_id}_{}", now_ms());

        let (u_res, _, _, _) = tokio::join!(
            firestore_patch(&state.http, base.as_deref(), "users", user_id, &u_patch, tok),
            firestore_patch(&state.http, base.as_deref(), "users_public", user_id, &pub_patch, tok),
            firestore_patch(&state.http, base.as_deref(), "premiumCodes", &matched_doc_id, &code_patch, tok),
            firestore_patch(&state.http, base.as_deref(), "audit", &audit_id, &audit, tok),
        );
        if let Err(e) = u_res {
            let mut store = state.premium_codes.write();
            if let Some(prev) = prev_local_rec {
                store.insert(hash, prev);
            } else {
                store.remove(&hash);
            }
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e }))).into_response();
        }
    }

    state.save_premium_codes_to_disk();
    Json(json!({
        "success": true,
        "isPremium": true,
        "tier": resolved_tier,
        "premiumExpiry": one_year_expiry
    }))
    .into_response()
}

// ==================== EXTRA PREMIUM RELAY ====================

pub async fn handle_extra_troll(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let (role, _, has_premium) = resolve_verified_role_and_name(&state, &caller).await;
    if !has_premium && !matches!(role.as_str(), "admin" | "developer" | "moderator") {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Active Premium tier required for Extra Premium features" })),
        )
            .into_response();
    }

    let target_uid = body.get("targetUid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(event_obj) = body.get("event").and_then(|v| v.as_object()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid targetUid or event payload" })),
        )
            .into_response();
    };
    let Some(event_id) = event_obj.get("eventId").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid targetUid or event payload" })),
        )
            .into_response();
    };
    if target_uid.is_empty() || event_id.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid targetUid or event payload" })),
        )
            .into_response();
    }

    let mut norm = event_obj.clone();
    norm.insert("targetUid".into(), json!(target_uid));
    norm.insert("senderUid".into(), json!(caller.uid));
    if !norm.contains_key("createdAt") {
        norm.insert("createdAt".into(), json!(now_iso()));
    }
    norm.insert("serverTs".into(), json!(now_ms()));
    let norm_val = Value::Object(norm.clone());

    let cutoff = now_ms() - 2 * 60 * 60 * 1000;
    {
        let mut entry = state
            .troll_queues
            .entry(target_uid.to_string())
            .or_insert_with(Vec::new);
        entry.retain(|e| {
            let ts = e.get("serverTs").and_then(|v| v.as_i64()).unwrap_or_else(now_ms);
            let eid = e.get("eventId").and_then(|v| v.as_str()).unwrap_or("");
            ts >= cutoff && eid != event_id
        });
        entry.push(norm_val);
        if entry.len() > 30 {
            let excess = entry.len() - 30;
            entry.drain(0..excess);
        }
    }

    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.or_else(|| {
        if caller.is_firebase_jwt {
            Some(caller.token.clone())
        } else {
            None
        }
    });
    if let Some(tok) = tok_opt {
        let base = state.config.firestore_rest_base();
        if state.config.is_serverless {
            let _ = firestore_patch(&state.http, base.as_deref(), "trollInbox", target_uid, &norm, &tok).await;
        } else {
            let st = state.clone();
            let uid_owned = target_uid.to_string();
            tokio::spawn(async move {
                let _ = firestore_patch(&st.http, base.as_deref(), "trollInbox", &uid_owned, &norm, &tok)
                    .await;
            });
        }
    }

    Json(json!({ "success": true, "eventId": event_id })).into_response()
}

pub async fn handle_extra_control(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let target_uid = body.get("targetUid").and_then(|v| v.as_str()).unwrap_or("");
    let Some(session_obj) = body.get("session").and_then(|v| v.as_object()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid targetUid or session payload" })),
        )
            .into_response();
    };
    if target_uid.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid targetUid or session payload" })),
        )
            .into_response();
    }

    let status_str = session_obj.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let is_target_ending = target_uid == caller.uid && (status_str == "declined" || status_str == "ended");
    if !is_target_ending {
        let (role, _, has_premium) = resolve_verified_role_and_name(&state, &caller).await;
        if !has_premium && !matches!(role.as_str(), "admin" | "developer" | "moderator") {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Active Premium tier required to control sessions" })),
            )
                .into_response();
        }
    }

    let prev_cmds: Vec<Value> = state
        .remote_sessions
        .get(target_uid)
        .and_then(|s| s.get("recentCommands").and_then(|c| c.as_array()).cloned())
        .unwrap_or_default();

    let mut next_cmds = if status_str == "active" {
        prev_cmds
    } else {
        Vec::new()
    };

    if let Some(cmd) = session_obj.get("command").and_then(|c| c.as_object()) {
        if let Some(cid) = cmd.get("commandId").and_then(|v| v.as_str()) {
            if !next_cmds
                .iter()
                .any(|c| c.get("commandId").and_then(|v| v.as_str()) == Some(cid))
            {
                next_cmds.push(Value::Object(cmd.clone()));
                if next_cmds.len() > 25 {
                    let excess = next_cmds.len() - 25;
                    next_cmds.drain(0..excess);
                }
            }
        }
    }

    let updated_at = session_obj
        .get("updatedAt")
        .and_then(|v| v.as_str())
        .map(ToString::to_string)
        .unwrap_or_else(now_iso);

    let mut next_session = session_obj.clone();
    next_session.insert("targetUid".into(), json!(target_uid));
    if !is_target_ending {
        next_session.insert("controllerUid".into(), json!(caller.uid));
    }
    next_session.insert("updatedAt".into(), json!(updated_at));
    next_session.insert("recentCommands".into(), Value::Array(next_cmds));
    state
        .remote_sessions
        .insert(target_uid.to_string(), Value::Object(next_session));

    let server_tok = get_server_firestore_token(&state).await;
    let tok_opt = server_tok.or_else(|| {
        if caller.is_firebase_jwt {
            Some(caller.token.clone())
        } else {
            None
        }
    });
    if let Some(tok) = tok_opt {
        let mut fs_payload = session_obj.clone();
        fs_payload.insert("targetUid".into(), json!(target_uid));
        if !is_target_ending {
            fs_payload.insert("controllerUid".into(), json!(caller.uid));
        }
        fs_payload.insert("updatedAt".into(), json!(updated_at));
        let base = state.config.firestore_rest_base();
        if state.config.is_serverless {
            let _ = firestore_patch(
                &state.http,
                base.as_deref(),
                "remoteControlSessions",
                target_uid,
                &fs_payload,
                &tok,
            )
            .await;
        } else {
            let st = state.clone();
            let uid_owned = target_uid.to_string();
            tokio::spawn(async move {
                let _ = firestore_patch(
                    &st.http,
                    base.as_deref(),
                    "remoteControlSessions",
                    &uid_owned,
                    &fs_payload,
                    &tok,
                )
                .await;
            });
        }
    }

    Json(json!({ "success": true, "status": status_str })).into_response()
}

pub async fn handle_extra_poll(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(uid): AxumPath<String>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if uid.is_empty() || caller.uid != uid {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Cannot poll another user's session" })),
        )
            .into_response();
    }
    let cutoff = now_ms() - 2 * 60 * 60 * 1000;
    let events: Vec<Value> = state
        .troll_queues
        .get(&uid)
        .map(|list| {
            list.iter()
                .filter(|e| e.get("serverTs").and_then(|v| v.as_i64()).unwrap_or_else(now_ms) >= cutoff)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let remote_session = state
        .remote_sessions
        .get(&uid)
        .map(|s| s.clone())
        .unwrap_or(Value::Null);
    Json(json!({ "events": events, "remoteSession": remote_session })).into_response()
}

pub async fn handle_extra_control_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    AxumPath(target_uid): AxumPath<String>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    if target_uid.is_empty() {
        return Json(json!({ "remoteSession": Value::Null })).into_response();
    }
    if caller.uid != target_uid {
        let (role, _, has_premium) = resolve_verified_role_and_name(&state, &caller).await;
        if !has_premium && !matches!(role.as_str(), "admin" | "developer" | "moderator") {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({ "error": "Forbidden" })),
            )
                .into_response();
        }
    }
    let remote_session = state
        .remote_sessions
        .get(&target_uid)
        .map(|s| s.clone())
        .unwrap_or(Value::Null);
    Json(json!({ "remoteSession": remote_session })).into_response()
}

// ==================== STRIPE CHECKOUT ====================

pub fn resolve_request_origin(headers: &HeaderMap, configured_app_url: &str) -> String {
    if let Some(origin) = headers
        .get("origin")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().trim_end_matches('/'))
        .filter(|s| is_allowed_origin(s, configured_app_url))
    {
        return origin.to_string();
    }

    if let Some(host) = headers
        .get("x-forwarded-host")
        .or_else(|| headers.get("host"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or(s).trim())
        .filter(|s| !s.is_empty())
    {
        let proto = headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.split(',').next().unwrap_or(s).trim())
            .filter(|s| *s == "http" || *s == "https")
            .unwrap_or_else(|| {
                if host.starts_with("localhost") || host.starts_with("127.0.0.1") {
                    "http"
                } else {
                    "https"
                }
            });
        let candidate = format!("{proto}://{host}");
        if is_allowed_origin(&candidate, configured_app_url) {
            return candidate;
        }
    }

    configured_app_url.trim_end_matches('/').to_string()
}

pub async fn handle_create_checkout_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(_body): Json<Value>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    if state.config.stripe_secret_key.is_empty() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "STRIPE_SECRET_KEY is not configured" })),
        )
            .into_response();
    }

    let user_id = caller.uid.as_str();
    let encoded_uid = utf8_percent_encode(user_id, NON_ALPHANUMERIC).to_string();
    let origin = resolve_request_origin(&headers, &state.config.app_url);

    let success_url =
        format!("{origin}/success?session_id={{CHECKOUT_SESSION_ID}}&user_id={encoded_uid}");
    let cancel_url = format!("{origin}/premium");

    let params = [
        ("payment_method_types[0]", "card"),
        ("line_items[0][price_data][currency]", "usd"),
        ("line_items[0][price_data][product_data][name]", "Premium License"),
        (
            "line_items[0][price_data][product_data][description]",
            "One-time premium code for EPL",
        ),
        ("line_items[0][price_data][unit_amount]", "599"),
        ("line_items[0][quantity]", "1"),
        ("mode", "payment"),
        ("client_reference_id", user_id),
        ("success_url", &success_url),
        ("cancel_url", &cancel_url),
    ];

    match state
        .http
        .post("https://api.stripe.com/v1/checkout/sessions")
        .bearer_auth(&state.config.stripe_secret_key)
        .form(&params)
        .send()
        .await
    {
        Ok(resp) => {
            let ok = resp.status().is_success();
            let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if ok {
                Json(json!({ "id": val["id"], "url": val["url"] })).into_response()
            } else {
                let err_msg = val["error"]["message"]
                    .as_str()
                    .unwrap_or("Stripe checkout session creation failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": err_msg })),
                )
                    .into_response()
            }
        }
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to connect to Stripe checkout API" })),
        )
            .into_response(),
    }
}

#[derive(Deserialize)]
pub struct VerifySessionQuery {
    pub session_id: Option<String>,
}

pub async fn handle_verify_session(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(query): Query<VerifySessionQuery>,
) -> impl IntoResponse {
    let caller = match verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let Some(session_id) = query.session_id.filter(|s| !s.is_empty()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing session_id" })),
        )
            .into_response();
    };
    if state.config.stripe_secret_key.is_empty() {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "STRIPE_SECRET_KEY is not configured" })),
        )
            .into_response();
    }

    if let Some(existing_code) = state.redeemed_stripe_sessions.get(&session_id) {
        return Json(json!({
            "success": true,
            "premiumCode": existing_code.value(),
            "tier": "premium",
            "alreadyIssued": true
        }))
        .into_response();
    }

    let base = state.config.firestore_rest_base();
    let server_tok = get_server_firestore_token(&state).await;
    if let Some(ref stok) = server_tok {
        if let Ok(Some(issued)) =
            firestore_get(&state.http, base.as_deref(), "stripeSessions", &session_id, Some(stok)).await
        {
            if issued.get("userId").and_then(|v| v.as_str()) != Some(caller.uid.as_str()) {
                return (
                    StatusCode::FORBIDDEN,
                    Json(json!({ "error": "Checkout session belongs to another user" })),
                )
                    .into_response();
            }
            if let Some(c) = issued.get("code").and_then(|v| v.as_str()) {
                return Json(json!({
                    "success": true,
                    "premiumCode": c,
                    "tier": "premium",
                    "alreadyIssued": true
                }))
                .into_response();
            }
        }
    }

    let encoded_id = utf8_percent_encode(&session_id, NON_ALPHANUMERIC).to_string();
    let url = format!("https://api.stripe.com/v1/checkout/sessions/{encoded_id}");
    match state
        .http
        .get(url)
        .bearer_auth(&state.config.stripe_secret_key)
        .send()
        .await
    {
        Ok(resp) => {
            let ok = resp.status().is_success();
            let val: Value = resp.json().await.unwrap_or_else(|_| json!({}));
            if !ok {
                let err_msg = val["error"]["message"]
                    .as_str()
                    .unwrap_or("Stripe verification failed");
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Json(json!({ "error": err_msg })),
                )
                    .into_response();
            }
            if let Some(ref_uid) = val["client_reference_id"].as_str().filter(|s| !s.is_empty()) {
                if ref_uid != caller.uid {
                    return (
                        StatusCode::FORBIDDEN,
                        Json(json!({ "error": "Checkout session does not belong to current account" })),
                    )
                        .into_response();
                }
            }
            if val["payment_status"].as_str() == Some("paid") {
                let code = format!(
                    "PREM-{}-{}",
                    random_alnum(4, true),
                    random_alnum(4, true)
                );
                let hash = sha256_hex(&code);
                let now = now_iso();
                {
                    let mut store = state.premium_codes.write();
                    store.insert(
                        hash.clone(),
                        StoredPremiumCode {
                            tier: Some("premium".to_string()),
                            used: false,
                            created_at: now.clone(),
                            created_by: format!("stripe:{}", caller.uid),
                            used_by: None,
                            used_at: None,
                        },
                    );
                }
                state
                    .redeemed_stripe_sessions
                    .insert(session_id.clone(), code.clone());
                state.save_premium_codes_to_disk();

                if let Some(ref stok) = server_tok {
                    let mut p_doc = Map::new();
                    p_doc.insert("id".into(), json!(hash));
                    p_doc.insert("code".into(), json!(code));
                    p_doc.insert("tier".into(), json!("premium"));
                    p_doc.insert("used".into(), json!(false));
                    p_doc.insert("createdAt".into(), json!(now));
                    p_doc.insert("createdBy".into(), json!(format!("stripe:{}", caller.uid)));

                    let mut s_doc = Map::new();
                    s_doc.insert("sessionId".into(), json!(session_id));
                    s_doc.insert("userId".into(), json!(caller.uid));
                    s_doc.insert("code".into(), json!(code));
                    s_doc.insert("createdAt".into(), json!(now));

                    let _ = tokio::join!(
                        firestore_patch(&state.http, base.as_deref(), "premiumCodes", &hash, &p_doc, stok),
                        firestore_patch(&state.http, base.as_deref(), "stripeSessions", &session_id, &s_doc, stok),
                    );
                }

                return Json(json!({ "success": true, "premiumCode": code, "tier": "premium" }))
                    .into_response();
            }
            (StatusCode::BAD_REQUEST, Json(json!({ "error": "Not paid" }))).into_response()
        }
        Err(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "error": "Failed to verify checkout session with Stripe" })),
        )
            .into_response(),
    }
}
