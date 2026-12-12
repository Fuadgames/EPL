use axum::{
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use jsonwebtoken::{
    decode, decode_header, encode,
    jwk::{Jwk, JwkSet},
    Algorithm, EncodingKey, Header, Validation,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;

use crate::firestore::{firestore_get, get_bearer_token};
use crate::state::{now_ms, AppState};

pub const GOOGLE_OAUTH_CLIENT_ID: &str =
    "1032956490388-t7bmuodcijk59u6d8pktu944dbsajdps.apps.googleusercontent.com";
const FIREBASE_JWKS_URL: &str =
    "https://www.googleapis.com/service_accounts/v1/jwk/securetoken@system.gserviceaccount.com";

#[derive(Debug, Clone)]
pub struct VerifiedCaller {
    pub uid: String,
    pub email: Option<String>,
    pub email_verified: bool,
    pub token: String,
    pub is_firebase_jwt: bool,
}

#[derive(Debug, Deserialize)]
struct FirebaseJwtClaims {
    sub: String,
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct GoogleTokenInfo {
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    email_verified: Option<Value>,
    #[serde(default)]
    aud: Option<String>,
    #[serde(default)]
    azp: Option<String>,
    #[serde(default)]
    exp: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ServiceAccountKey {
    client_email: String,
    private_key: String,
    #[serde(default = "default_token_uri")]
    token_uri: String,
}

fn default_token_uri() -> String {
    "https://oauth2.googleapis.com/token".to_string()
}

#[derive(Debug, Serialize)]
struct ServiceAssertionClaims<'a> {
    iss: &'a str,
    scope: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
}

async fn get_firebase_jwks(state: &AppState, force_refresh: bool) -> Result<Vec<Jwk>, String> {
    let mut cache = state.google_jwks.lock().await;
    let now_s = now_ms() / 1000;
    if !force_refresh && !cache.1.is_empty() && now_s < cache.0 {
        return Ok(cache.1.clone());
    }

    let res = state
        .http
        .get(FIREBASE_JWKS_URL)
        .timeout(std::time::Duration::from_millis(6000))
        .send()
        .await
        .map_err(|e| format!("Failed to fetch Firebase JWKs: {e}"))?;
    if !res.status().is_success() {
        return Err(format!("Firebase JWK endpoint returned {}", res.status()));
    }
    let jwk_set: JwkSet = res
        .json()
        .await
        .map_err(|e| format!("Invalid Firebase JWK response: {e}"))?;

    cache.0 = now_s + 3600;
    cache.1 = jwk_set.keys.clone();
    Ok(jwk_set.keys)
}

async fn verify_firebase_jwt(state: &AppState, token: &str) -> Result<VerifiedCaller, (StatusCode, Value)> {
    let project_id = state
        .config
        .firebase
        .as_ref()
        .and_then(|f| f.project_id.as_deref())
        .filter(|s| !s.is_empty())
        .unwrap_or("gen-lang-client-0943849163");

    let header = decode_header(token).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Invalid authorization token header" }),
        )
    })?;
    let Some(kid) = header.kid.as_deref() else {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Missing token key ID (kid)" }),
        ));
    };

    let mut jwks = get_firebase_jwks(state, false).await.map_err(|e| {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": format!("Auth key verification unavailable: {e}") }),
        )
    })?;

    let mut matched = jwks.iter().find(|k| k.common.key_id.as_deref() == Some(kid)).cloned();
    if matched.is_none() {
        if let Ok(refreshed) = get_firebase_jwks(state, true).await {
            jwks = refreshed;
            matched = jwks.iter().find(|k| k.common.key_id.as_deref() == Some(kid)).cloned();
        }
    }
    let Some(jwk) = matched else {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Unrecognized token signing key" }),
        ));
    };

    let decoding_key = jsonwebtoken::DecodingKey::from_jwk(&jwk).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Invalid verification key format" }),
        )
    })?;

    let expected_iss = format!("https://securetoken.google.com/{project_id}");
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_audience(&[project_id]);
    validation.set_issuer(&[expected_iss.as_str()]);
    validation.validate_exp = true;

    let decoded = decode::<FirebaseJwtClaims>(token, &decoding_key, &validation).map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Invalid or expired Firebase authentication token" }),
        )
    })?;

    let uid = if !decoded.claims.sub.trim().is_empty() {
        decoded.claims.sub
    } else {
        decoded.claims.user_id.unwrap_or_default()
    };
    if uid.trim().is_empty() {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Token missing authenticated user subject" }),
        ));
    }

    Ok(VerifiedCaller {
        uid,
        email: decoded.claims.email,
        email_verified: decoded.claims.email_verified.unwrap_or(false),
        token: token.to_string(),
        is_firebase_jwt: true,
    })
}

async fn verify_google_oauth_access_token(
    state: &AppState,
    token: &str,
) -> Result<VerifiedCaller, (StatusCode, Value)> {
    let now_s = now_ms() / 1000;
    if let Some(entry) = state.oauth_token_cache.get(token) {
        if now_s < entry.1 {
            return Ok(entry.0.clone());
        }
    }

    let url = format!(
        "https://www.googleapis.com/oauth2/v3/tokeninfo?access_token={}",
        percent_encoding::utf8_percent_encode(token, percent_encoding::NON_ALPHANUMERIC)
    );
    let res = state
        .http
        .get(url)
        .timeout(std::time::Duration::from_millis(6000))
        .send()
        .await
        .map_err(|_| {
            (
                StatusCode::UNAUTHORIZED,
                json!({ "error": "Failed to validate OAuth token" }),
            )
        })?;
    if !res.status().is_success() {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Invalid or expired OAuth access token" }),
        ));
    }

    let info: GoogleTokenInfo = res.json().await.map_err(|_| {
        (
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Invalid OAuth tokeninfo payload" }),
        )
    })?;

    let valid_client = info.aud.as_deref() == Some(GOOGLE_OAUTH_CLIENT_ID)
        || info.azp.as_deref() == Some(GOOGLE_OAUTH_CLIENT_ID);
    if !valid_client {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "OAuth token was not issued for EPL Studio" }),
        ));
    }

    let uid = info.sub.unwrap_or_default();
    if uid.trim().is_empty() {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "OAuth token missing user subject" }),
        ));
    }
    let email_verified = match info.email_verified {
        Some(Value::Bool(b)) => b,
        Some(Value::String(ref s)) => s.eq_ignore_ascii_case("true"),
        _ => false,
    };
    let exp_s = info
        .exp
        .as_ref()
        .and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
        .unwrap_or(now_s + 300);

    let caller = VerifiedCaller {
        uid,
        email: info.email,
        email_verified,
        token: token.to_string(),
        is_firebase_jwt: false,
    };

    if state.oauth_token_cache.len() > 1000 {
        state.oauth_token_cache.retain(|_, (_, exp)| now_s < *exp);
    }
    state
        .oauth_token_cache
        .insert(token.to_string(), (caller.clone(), exp_s.min(now_s + 300)));

    Ok(caller)
}

pub async fn verify_token_string(
    state: &AppState,
    token: &str,
) -> Result<VerifiedCaller, (StatusCode, Value)> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Err((
            StatusCode::UNAUTHORIZED,
            json!({ "error": "Authentication required" }),
        ));
    }
    if trimmed.split('.').count() == 3 {
        verify_firebase_jwt(state, trimmed).await
    } else {
        verify_google_oauth_access_token(state, trimmed).await
    }
}

pub async fn verify_caller(
    state: &AppState,
    headers: &HeaderMap,
) -> Result<VerifiedCaller, Response> {
    let Some(token) = get_bearer_token(headers) else {
        return Err((
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "Authentication required" })),
        )
            .into_response());
    };

    verify_token_string(state, &token)
        .await
        .map_err(|(st, body)| (st, Json(body)).into_response())
}

pub async fn resolve_verified_role_and_name(
    state: &AppState,
    caller: &VerifiedCaller,
) -> (String, String, bool) {
    if caller.email_verified && caller.email.as_deref() == Some("fufazada@gmail.com") {
        return ("developer".to_string(), "Developer".to_string(), true);
    }

    let base = state.config.firestore_rest_base();
    let tok = if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    };

    if let Ok(Some(doc)) = firestore_get(&state.http, base.as_deref(), "users", &caller.uid, tok).await
    {
        let role = doc
            .get("role")
            .and_then(|v| v.as_str())
            .unwrap_or("user")
            .to_string();
        let name = doc
            .get("name")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("User")
            .to_string();
        let is_premium = doc.get("isPremium").and_then(|v| v.as_bool()).unwrap_or(false)
            || matches!(
                doc.get("premiumTier").and_then(|v| v.as_str()),
                Some("plus" | "premium" | "ultra")
            );
        return (role, name, is_premium);
    }

    ("user".to_string(), "User".to_string(), false)
}

pub async fn require_roles(
    state: &AppState,
    headers: &HeaderMap,
    allowed_roles: &[&str],
) -> Result<(VerifiedCaller, String, String), Response> {
    let caller = verify_caller(state, headers).await?;
    let (role, name, _) = resolve_verified_role_and_name(state, &caller).await;
    let allowed: HashSet<&str> = allowed_roles.iter().copied().collect();
    if !allowed.contains(role.as_str()) {
        return Err((
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Insufficient permissions for this action" })),
        )
            .into_response());
    }
    Ok((caller, role, name))
}

pub async fn get_server_firestore_token(state: &AppState) -> Option<String> {
    let sa_json = state.config.firebase_service_account_json.as_deref()?;
    let now_s = now_ms() / 1000;

    {
        let cache = state.service_account_token.lock().await;
        if let Some((ref tok, exp)) = *cache {
            if now_s + 60 < exp {
                return Some(tok.clone());
            }
        }
    }

    let sa: ServiceAccountKey = serde_json::from_str(sa_json).ok()?;
    let claims = ServiceAssertionClaims {
        iss: &sa.client_email,
        scope: "https://www.googleapis.com/auth/datastore",
        aud: &sa.token_uri,
        iat: now_s,
        exp: now_s + 3600,
    };
    let key = EncodingKey::from_rsa_pem(sa.private_key.as_bytes()).ok()?;
    let jwt = encode(&Header::new(Algorithm::RS256), &claims, &key).ok()?;

    let res = state
        .http
        .post(&sa.token_uri)
        .form(&[
            ("grant_type", "urn:ietf:params:oauth:grant-type:jwt-bearer"),
            ("assertion", jwt.as_str()),
        ])
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let val: Value = res.json().await.ok()?;
    let access_tok = val.get("access_token")?.as_str()?.to_string();
    let expires_in = val.get("expires_in").and_then(|v| v.as_i64()).unwrap_or(3600);

    let mut cache = state.service_account_token.lock().await;
    *cache = Some((access_tok.clone(), now_s + expires_in));
    Some(access_tok)
}
