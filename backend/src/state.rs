use crate::auth::VerifiedCaller;
use crate::builder::BuildJob;
use crate::collab::ActiveSession;
use crate::config::AppConfig;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use dashmap::DashMap;
use jsonwebtoken::jwk::Jwk;
use lru::LruCache;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

pub fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn iso_from_now_plus_secs(secs: i64) -> String {
    (Utc::now() + Duration::seconds(secs)).to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn parse_iso_ms(s: &str) -> i64 {
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.timestamp_millis())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredPremiumCode {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    pub used: bool,
    pub created_at: String,
    pub created_by: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_at: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HourlyStats {
    pub apps_checked: usize,
    pub apps_banned: usize,
    pub users_checked: usize,
    pub users_banned: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HourlyModerationSnapshot {
    pub active: bool,
    pub interval_hours: u32,
    pub is_currently_running: bool,
    pub last_run_time: Option<String>,
    pub next_run_time: String,
    pub last_stats: HourlyStats,
}

pub struct AppState {
    pub config: AppConfig,
    pub http: reqwest::Client,
    pub premium_codes: RwLock<HashMap<String, StoredPremiumCode>>,
    pub moderation_logs: RwLock<Vec<Value>>,
    pub disk_io_lock: Mutex<()>,
    pub redeemed_stripe_sessions: DashMap<String, String>,
    pub google_jwks: AsyncMutex<(i64, Vec<Jwk>)>,
    pub oauth_token_cache: DashMap<String, (VerifiedCaller, i64)>,
    pub service_account_token: AsyncMutex<Option<(String, i64)>>,
    pub openrouter_cooldown_until: AtomicI64,
    pub openrouter_cooldown_logged: AtomicBool,
    pub gemini_cooldowns: DashMap<String, i64>,
    pub gemini_cooldown_logged: DashMap<String, bool>,
    pub translate_model_cooldowns: DashMap<String, i64>,
    pub gtx_cooldown_until: AtomicI64,
    pub translation_cache: Mutex<LruCache<String, String>>,
    pub hourly_lock: AsyncMutex<()>,
    pub hourly_snapshot: RwLock<HourlyModerationSnapshot>,
    pub troll_queues: DashMap<String, Vec<Value>>,
    pub remote_sessions: DashMap<String, Value>,
    pub build_jobs: DashMap<String, BuildJob>,
    pub collab_sessions: DashMap<String, Arc<tokio::sync::RwLock<ActiveSession>>>,
}

impl AppState {
    pub fn new(config: AppConfig) -> Arc<Self> {
        let http = reqwest::Client::builder()
            .pool_max_idle_per_host(24)
            .tcp_keepalive(std::time::Duration::from_secs(30))
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .expect("failed to build reqwest client");

        let state = Arc::new(Self {
            config,
            http,
            premium_codes: RwLock::new(HashMap::new()),
            moderation_logs: RwLock::new(Vec::new()),
            disk_io_lock: Mutex::new(()),
            redeemed_stripe_sessions: DashMap::new(),
            google_jwks: AsyncMutex::new((0, Vec::new())),
            oauth_token_cache: DashMap::new(),
            service_account_token: AsyncMutex::new(None),
            openrouter_cooldown_until: AtomicI64::new(0),
            openrouter_cooldown_logged: AtomicBool::new(false),
            gemini_cooldowns: DashMap::new(),
            gemini_cooldown_logged: DashMap::new(),
            translate_model_cooldowns: DashMap::new(),
            gtx_cooldown_until: AtomicI64::new(0),
            translation_cache: Mutex::new(LruCache::new(NonZeroUsize::new(25000).unwrap())),
            hourly_lock: AsyncMutex::new(()),
            hourly_snapshot: RwLock::new(HourlyModerationSnapshot {
                active: true,
                interval_hours: 1,
                is_currently_running: false,
                last_run_time: None,
                next_run_time: iso_from_now_plus_secs(3600),
                last_stats: HourlyStats::default(),
            }),
            troll_queues: DashMap::new(),
            remote_sessions: DashMap::new(),
            build_jobs: DashMap::new(),
            collab_sessions: DashMap::new(),
        });

        state.load_premium_codes_from_disk();
        state.load_moderation_logs_from_disk();
        state
    }

    fn premium_codes_file(&self) -> PathBuf {
        self.config.data_dir.join("premium-codes.json")
    }

    fn moderation_logs_file(&self) -> PathBuf {
        self.config.data_dir.join("moderation-logs.json")
    }

    fn stripe_sessions_file(&self) -> PathBuf {
        self.config.data_dir.join("stripe-sessions.json")
    }

    pub fn load_premium_codes_from_disk(&self) {
        let path = self.premium_codes_file();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(parsed) = serde_json::from_str::<HashMap<String, StoredPremiumCode>>(&raw) {
                let mut guard = self.premium_codes.write();
                *guard = parsed;
            }
        }
        let s_path = self.stripe_sessions_file();
        if let Ok(raw) = fs::read_to_string(&s_path) {
            if let Ok(parsed) = serde_json::from_str::<HashMap<String, String>>(&raw) {
                for (k, v) in parsed {
                    self.redeemed_stripe_sessions.insert(k, v);
                }
            }
        }
    }

    pub fn save_premium_codes_to_disk(&self) {
        let _io_guard = self.disk_io_lock.lock();
        let path = self.premium_codes_file();
        let _ = fs::create_dir_all(&self.config.data_dir);
        let serialized = {
            let guard = self.premium_codes.read();
            serde_json::to_string_pretty(&*guard).ok()
        };
        if let Some(json) = serialized {
            let tmp = self
                .config
                .data_dir
                .join(format!("premium-codes.{}.tmp", Uuid::new_v4()));
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &path);
                let _ = fs::remove_file(&tmp);
            }
        }
        let sessions_map: HashMap<String, String> = self
            .redeemed_stripe_sessions
            .iter()
            .map(|e| (e.key().clone(), e.value().clone()))
            .collect();
        if let Ok(s_json) = serde_json::to_string_pretty(&sessions_map) {
            let tmp = self
                .config
                .data_dir
                .join(format!("stripe-sessions.{}.tmp", Uuid::new_v4()));
            if fs::write(&tmp, s_json).is_ok() {
                let _ = fs::rename(&tmp, self.stripe_sessions_file());
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    pub fn load_moderation_logs_from_disk(&self) {
        let path = self.moderation_logs_file();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(mut parsed) = serde_json::from_str::<Vec<Value>>(&raw) {
                parsed.truncate(120);
                let mut guard = self.moderation_logs.write();
                *guard = parsed;
            }
        }
    }

    pub fn record_moderation_log(&self, entry: Value) {
        let Some(entry_id) = entry.get("id").and_then(|v| v.as_str()).map(ToString::to_string) else {
            return;
        };
        let _io_guard = self.disk_io_lock.lock();
        let serialized = {
            let mut guard = self.moderation_logs.write();
            guard.retain(|item| item.get("id").and_then(|v| v.as_str()) != Some(entry_id.as_str()));
            guard.insert(0, entry);
            if guard.len() > 120 {
                guard.truncate(120);
            }
            serde_json::to_string_pretty(&*guard).ok()
        };
        if let Some(json) = serialized {
            let path = self.moderation_logs_file();
            let _ = fs::create_dir_all(&self.config.data_dir);
            let tmp = self
                .config
                .data_dir
                .join(format!("moderation-logs.{}.tmp", Uuid::new_v4()));
            if fs::write(&tmp, json).is_ok() {
                let _ = fs::rename(&tmp, &path);
                let _ = fs::remove_file(&tmp);
            }
        }
    }

    pub fn is_openrouter_available(&self) -> bool {
        if self.config.openrouter_api_key.is_empty() {
            return false;
        }
        let until = self.openrouter_cooldown_until.load(Ordering::Relaxed);
        if now_ms() >= until {
            self.openrouter_cooldown_logged.store(false, Ordering::Relaxed);
            true
        } else {
            false
        }
    }

    pub fn mark_openrouter_cooldown(&self, reason: &str, reset_header_ms: Option<i64>) {
        let now = now_ms();
        let fallback = now + 15 * 60 * 1000;
        let until = match reset_header_ms {
            Some(r) if r > now => r.min(now + 60 * 60 * 1000),
            _ => fallback,
        };
        self.openrouter_cooldown_until.store(until, Ordering::Relaxed);
        if !self.openrouter_cooldown_logged.swap(true, Ordering::Relaxed) {
            tracing::info!("OpenRouter quota limited ({reason}); pausing OpenRouter calls for 15m.");
        }
    }

    pub fn is_gemini_model_available(&self, model_id: &str) -> bool {
        if self.config.gemini_api_key.is_empty() {
            return false;
        }
        if let Some(until) = self.gemini_cooldowns.get(model_id).map(|v| *v) {
            if now_ms() < until {
                return false;
            }
            self.gemini_cooldowns.remove(model_id);
            self.gemini_cooldown_logged.remove(model_id);
        }
        true
    }

    pub fn mark_gemini_model_cooldown(&self, model_id: &str, err_msg: &str) {
        let delay_sec = regex::Regex::new(r#"(?i)retryDelay["']?\s*:\s*["']?(\d+)s"#)
            .ok()
            .and_then(|re| re.captures(err_msg))
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0);
        let cooldown_ms = if delay_sec > 0 {
            (delay_sec * 1000).clamp(60 * 1000, 60 * 60 * 1000)
        } else {
            15 * 60 * 1000
        };
        self.gemini_cooldowns
            .insert(model_id.to_string(), now_ms() + cooldown_ms);
        if self
            .gemini_cooldown_logged
            .insert(model_id.to_string(), true)
            .is_none()
        {
            tracing::info!(
                "Gemini model {model_id} quota reached; pausing calls for {}m.",
                cooldown_ms / 60_000
            );
        }
    }
}
