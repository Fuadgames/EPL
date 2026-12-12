use serde::Deserialize;
use std::env;
use std::fs;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FirebaseRuntimeConfig {
    pub project_id: Option<String>,
    pub firestore_database_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AppConfig {
    pub port: u16,
    pub gemini_api_key: String,
    pub openrouter_api_key: String,
    pub openrouter_model: String,
    pub openrouter_fallback_models: Vec<String>,
    pub translate_models: Vec<String>,
    pub stripe_secret_key: String,
    pub app_url: String,
    pub firebase: Option<FirebaseRuntimeConfig>,
    pub firebase_service_account_json: Option<String>,
    pub uploads_root: PathBuf,
    pub builds_dir: PathBuf,
    pub data_dir: PathBuf,
    pub dist_dir: PathBuf,
    pub vite_dev_url: Option<String>,
    pub is_serverless: bool,
}

fn dedup_preserve_order(items: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    for item in items {
        let trimmed = item.trim().to_string();
        if !trimmed.is_empty() && !out.contains(&trimmed) {
            out.push(trimmed);
        }
    }
    out
}

pub fn is_allowed_origin(raw: &str, configured_app_url: &str) -> bool {
    let clean = raw.trim().trim_end_matches('/');
    if clean.is_empty() {
        return false;
    }
    if clean == configured_app_url.trim_end_matches('/') || clean == "https://epl-eta.vercel.app" {
        return true;
    }
    let Ok(parsed) = url::Url::parse(clean) else {
        return false;
    };
    let scheme = parsed.scheme();
    let host = parsed.host_str().unwrap_or("");
    if scheme == "http" && (host == "localhost" || host == "127.0.0.1") {
        return true;
    }
    scheme == "https" && host.starts_with("epl-eta-") && host.ends_with(".vercel.app")
}

impl AppConfig {
    pub fn load() -> Self {
        let _ = dotenvy::dotenv();

        let port = env::var("PORT")
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(3000);

        let gemini_api_key = env::var("GEMINI_API_KEY").unwrap_or_default().trim().to_string();
        let openrouter_api_key = env::var("OPENROUTER_API_KEY").unwrap_or_default().trim().to_string();
        let openrouter_model = env::var("OPENROUTER_MODEL")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "nvidia/nemotron-3.5-super-vl:free".to_string());

        let openrouter_fallback_models = dedup_preserve_order(vec![
            openrouter_model.clone(),
            "nvidia/nemotron-3.5-lightning:free".to_string(),
            "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free".to_string(),
        ]);

        let translate_models = dedup_preserve_order(vec![
            "nvidia/nemotron-3-nano-omni-30b-a3b-reasoning:free".to_string(),
            "nvidia/nemotron-3.5-lightning:free".to_string(),
            "nvidia/nemotron-3.5-super-vl:free".to_string(),
            openrouter_model.clone(),
        ]);

        let is_serverless = env::var("VERCEL").is_ok()
            || env::var("VERCEL_ENV").is_ok()
            || env::var("AWS_LAMBDA_FUNCTION_NAME").is_ok();

        let stripe_secret_key = env::var("STRIPE_SECRET_KEY").unwrap_or_default().trim().to_string();
        let app_url = env::var("APP_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "https://epl-eta.vercel.app".to_string());

        let firebase = fs::read_to_string("firebase-applet-config.json")
            .ok()
            .and_then(|raw| serde_json::from_str::<FirebaseRuntimeConfig>(&raw).ok());

        let firebase_service_account_json = env::var("FIREBASE_SERVICE_ACCOUNT_JSON")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        #[cfg(unix)]
        let uploads_root = PathBuf::from("/tmp/epl_uploads");
        #[cfg(not(unix))]
        let uploads_root = env::temp_dir().join("epl_uploads");

        #[cfg(unix)]
        let builds_dir = PathBuf::from("/tmp/epl_builds");
        #[cfg(not(unix))]
        let builds_dir = env::temp_dir().join("epl_builds");

        let data_dir = if is_serverless {
            env::temp_dir().join("epl_data")
        } else {
            PathBuf::from(".data")
        };
        let dist_dir = PathBuf::from("dist");

        let _ = fs::create_dir_all(&uploads_root);
        let _ = fs::create_dir_all(&builds_dir);
        let _ = fs::create_dir_all(&data_dir);

        let vite_dev_url = env::var("VITE_DEV_URL")
            .ok()
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty());

        Self {
            port,
            gemini_api_key,
            openrouter_api_key,
            openrouter_model,
            openrouter_fallback_models,
            translate_models,
            stripe_secret_key,
            app_url,
            firebase,
            firebase_service_account_json,
            uploads_root,
            builds_dir,
            data_dir,
            dist_dir,
            vite_dev_url,
            is_serverless,
        }
    }

    pub fn firestore_rest_base(&self) -> Option<String> {
        let fb = self.firebase.as_ref()?;
        let project_id = fb.project_id.as_deref().filter(|s| !s.is_empty())?;
        let db_id = fb
            .firestore_database_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("(default)");
        Some(format!(
            "https://firestore.googleapis.com/v1/projects/{project_id}/databases/{db_id}/documents"
        ))
    }
}
