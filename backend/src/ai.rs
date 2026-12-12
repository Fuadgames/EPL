use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    Json,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::sync::{atomic::Ordering, Arc, OnceLock};
use std::time::Duration;

use crate::firestore::{
    firestore_delete, firestore_get, firestore_list, firestore_patch,
};
use crate::state::{iso_from_now_plus_secs, now_iso, now_ms, parse_iso_ms, AppState, HourlyStats};

pub const EXPLICIT_ABUSE_TERMS: &[&str] = &[
    "hacked by", "you hacked", "fuada was hacked", "взломали", "you hacked by kamil",
    "порно", "porn", "xxx", "hentai", "nsfw", "эрот", "секс",
    "хуй", "пизда", "пиздец", "ебать", "ебан", "заеб", "блять", "бляд", "сука",
    "нахуй", "похуй", "уеб", "мудак", "пидор", "гандон", "шлюха",
    "fuck", "shit", "nigger", "cunt", "bitch", "asshole", "whore", "dick", "pussy",
];

const GEMINI_FALLBACK_MODELS: &[&str] = &["gemini-4-hydrogen", "gemini-3.1-flash-lite"];

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModerationResult {
    pub approved: bool,
    pub reason: String,
    pub flags: Vec<String>,
    pub risk_score: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_used: Option<String>,
    #[serde(rename = "checkedByAI", skip_serializing_if = "Option::is_none")]
    pub checked_by_ai: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct ChatMessage {
    pub role: &'static str,
    pub content: String,
}

pub struct OpenRouterCallOptions {
    pub temperature: f64,
    pub max_tokens: u32,
    pub timeout_ms: u64,
    pub skip_gemini_fallback: bool,
}

impl Default for OpenRouterCallOptions {
    fn default() -> Self {
        Self {
            temperature: 0.1,
            max_tokens: 1100,
            timeout_ms: 6500,
            skip_gemini_fallback: false,
        }
    }
}

pub struct AiCallOutput {
    pub parsed: Option<Value>,
    pub raw_text: String,
    pub model_used: String,
}

pub fn normalize_for_moderation(input: &str) -> String {
    let lower = input.to_lowercase();
    let collapsed: String = lower
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '.' | '*' | '_' | '-' | '`' | '\'' | '"'))
        .collect();
    let cyr_mapped: String = collapsed
        .chars()
        .map(|ch| match ch {
            'a' => 'а',
            'e' => 'е',
            'o' => 'о',
            'p' => 'р',
            'c' => 'с',
            'x' => 'х',
            'y' => 'у',
            'k' => 'к',
            'm' => 'м',
            't' => 'т',
            'b' => 'в',
            'h' => 'н',
            '0' => 'о',
            '3' => 'з',
            '4' => 'ч',
            '6' => 'б',
            '@' => 'а',
            other => other,
        })
        .collect();
    format!("{lower} {collapsed} {cyr_mapped}")
}

pub fn is_quota_or_rate_limit(status: u16, msg: &str) -> bool {
    let lower = msg.to_lowercase();
    status == 429
        || msg.contains("429")
        || msg.contains("RESOURCE_EXHAUSTED")
        || lower.contains("quota")
        || lower.contains("rate limit")
}

pub fn extract_json_from_model_output(raw_text: &str) -> Option<Value> {
    if raw_text.trim().is_empty() {
        return None;
    }
    static THINK_RE: OnceLock<Regex> = OnceLock::new();
    static FENCE_JSON_RE: OnceLock<Regex> = OnceLock::new();
    let think_re = THINK_RE.get_or_init(|| Regex::new(r"(?is)<think>.*?</think>").unwrap());
    let fence_re = FENCE_JSON_RE.get_or_init(|| Regex::new(r"(?i)```json\s*").unwrap());

    let no_think = think_re.replace_all(raw_text, "");
    let no_json_fence = fence_re.replace_all(&no_think, "");
    let cleaned = no_json_fence.replace("```", "");
    let cleaned = cleaned.trim();

    if let Ok(v) = serde_json::from_str::<Value>(cleaned) {
        if v.is_object() {
            return Some(v);
        }
    }

    let bytes = cleaned.as_bytes();
    for start in 0..bytes.len() {
        if bytes[start] != b'{' {
            continue;
        }
        let mut depth = 0i32;
        let mut in_string = false;
        let mut escaped = false;
        let mut idx = start;
        while idx < bytes.len() {
            let b = bytes[idx];
            if escaped {
                escaped = false;
                idx += 1;
                continue;
            }
            if b == b'\\' {
                escaped = true;
                idx += 1;
                continue;
            }
            if b == b'"' {
                in_string = !in_string;
                idx += 1;
                continue;
            }
            if !in_string {
                if b == b'{' {
                    depth += 1;
                } else if b == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        let candidate = &cleaned[start..=idx];
                        if let Ok(parsed) = serde_json::from_str::<Value>(candidate) {
                            if parsed.is_object() {
                                return Some(parsed);
                            }
                        }
                        break;
                    }
                }
            }
            idx += 1;
        }
    }

    None
}

async fn call_gemini_rest(
    state: &AppState,
    model_id: &str,
    prompt: &str,
    system_instruction: Option<&str>,
    response_mime_type: Option<&str>,
    aspect_ratio: Option<&str>,
    timeout_ms: u64,
) -> Result<Value, (u16, String)> {
    let url = format!(
        "https://generativelanguage.googleapis.com/v1beta/models/{model_id}:generateContent"
    );

    let mut body = Map::new();
    body.insert(
        "contents".to_string(),
        json!([{ "role": "user", "parts": [{ "text": prompt }] }]),
    );
    if let Some(sys) = system_instruction.filter(|s| !s.is_empty()) {
        body.insert(
            "systemInstruction".to_string(),
            json!({ "parts": [{ "text": sys }] }),
        );
    }
    let mut gen_cfg = Map::new();
    if let Some(mime) = response_mime_type {
        gen_cfg.insert("responseMimeType".to_string(), Value::String(mime.to_string()));
    }
    if let Some(ar) = aspect_ratio {
        gen_cfg.insert("imageConfig".to_string(), json!({ "aspectRatio": ar }));
    }
    if !gen_cfg.is_empty() {
        body.insert("generationConfig".to_string(), Value::Object(gen_cfg));
    }

    let res = state
        .http
        .post(url)
        .header("x-goog-api-key", &state.config.gemini_api_key)
        .timeout(Duration::from_millis(timeout_ms))
        .json(&Value::Object(body))
        .send()
        .await
        .map_err(|e| {
            let kind = if e.is_timeout() {
                "request timed out"
            } else if e.is_connect() {
                "connection failed"
            } else {
                "network error"
            };
            (504, format!("Gemini upstream {kind}"))
        })?;

    let status = res.status().as_u16();
    let json_val: Value = res.json().await.unwrap_or_else(|_| json!({}));
    if !(200..300).contains(&status) {
        let msg = json_val
            .get("error")
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| json_val.to_string());
        return Err((status, msg));
    }
    Ok(json_val)
}

fn extract_gemini_text(val: &Value) -> String {
    val.get("candidates")
        .and_then(|c| c.get(0))
        .and_then(|c| c.get("content"))
        .and_then(|c| c.get("parts"))
        .and_then(|p| p.as_array())
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect::<Vec<_>>()
                .join("")
        })
        .unwrap_or_default()
}

pub async fn call_gemini_json_fallback(
    state: &AppState,
    messages: &[ChatMessage],
) -> Option<AiCallOutput> {
    if state.config.gemini_api_key.is_empty() {
        return None;
    }
    let sys_msg = messages
        .iter()
        .find(|m| m.role == "system")
        .map(|m| m.content.as_str());
    let user_prompt = messages
        .iter()
        .filter(|m| m.role != "system")
        .map(|m| m.content.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");

    for &model_id in GEMINI_FALLBACK_MODELS {
        if !state.is_gemini_model_available(model_id) {
            continue;
        }
        match call_gemini_rest(
            state,
            model_id,
            &user_prompt,
            sys_msg,
            Some("application/json"),
            None,
            6500,
        )
        .await
        {
            Ok(resp) => {
                let text = extract_gemini_text(&resp).trim().to_string();
                if let Some(parsed) = extract_json_from_model_output(&text) {
                    return Some(AiCallOutput {
                        parsed: Some(parsed),
                        raw_text: text,
                        model_used: model_id.to_string(),
                    });
                }
            }
            Err((status, msg)) => {
                if is_quota_or_rate_limit(status, &msg) {
                    state.mark_gemini_model_cooldown(model_id, &msg);
                    continue;
                }
                tracing::info!(
                    "Gemini fallback ({model_id}) unavailable: {}",
                    &msg.chars().take(180).collect::<String>()
                );
                break;
            }
        }
    }
    None
}

pub async fn call_openrouter_nemotron(
    state: &AppState,
    messages: &[ChatMessage],
    title_header: &str,
    opts: OpenRouterCallOptions,
) -> AiCallOutput {
    let timeout_ms = opts.timeout_ms.min(7500);
    let overall_deadline = now_ms() + 8500;

    if state.is_openrouter_available() {
        let msg_json: Vec<Value> = messages
            .iter()
            .map(|m| json!({ "role": m.role, "content": m.content }))
            .collect();

        for model_id in &state.config.openrouter_fallback_models {
            let remaining = overall_deadline - now_ms();
            if remaining < 1200 {
                break;
            }
            let req_timeout = Duration::from_millis(timeout_ms.min(remaining as u64));
            let res = state
                .http
                .post("https://openrouter.ai/api/v1/chat/completions")
                .timeout(req_timeout)
                .bearer_auth(&state.config.openrouter_api_key)
                .header("HTTP-Referer", &state.config.app_url)
                .header("X-Title", title_header)
                .json(&json!({
                    "model": model_id,
                    "messages": msg_json,
                    "temperature": opts.temperature,
                    "max_tokens": opts.max_tokens,
                    "reasoning": { "effort": "low" },
                    "response_format": { "type": "json_object" }
                }))
                .send()
                .await;

            match res {
                Ok(resp) => {
                    let status = resp.status().as_u16();
                    if status == 429 || status == 402 {
                        let reset_hdr = resp
                            .headers()
                            .get("x-ratelimit-reset")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse::<i64>().ok());
                        state.mark_openrouter_cooldown(&format!("{status} on {model_id}"), reset_hdr);
                        break;
                    }
                    if !resp.status().is_success() {
                        let err_body = resp.text().await.unwrap_or_default();
                        tracing::info!(
                            "OpenRouter model {model_id} HTTP {status}: {}",
                            err_body.chars().take(160).collect::<String>()
                        );
                        continue;
                    }
                    if let Ok(data) = resp.json::<Value>().await {
                        let msg = &data["choices"][0]["message"];
                        let content_text = msg["content"].as_str().unwrap_or("");
                        let reasoning_text = msg["reasoning"].as_str().unwrap_or("");
                        if let Some(parsed) = extract_json_from_model_output(content_text) {
                            return AiCallOutput {
                                parsed: Some(parsed),
                                raw_text: content_text.to_string(),
                                model_used: model_id.clone(),
                            };
                        }
                        if let Some(parsed) = extract_json_from_model_output(reasoning_text) {
                            return AiCallOutput {
                                parsed: Some(parsed),
                                raw_text: reasoning_text.to_string(),
                                model_used: model_id.clone(),
                            };
                        }
                    }
                }
                Err(err) => {
                    tracing::info!("OpenRouter model {model_id} notice: {err}");
                }
            }
        }
    }

    if !opts.skip_gemini_fallback
        && GEMINI_FALLBACK_MODELS
            .iter()
            .any(|m| state.is_gemini_model_available(m))
    {
        if let Some(gemini_res) = call_gemini_json_fallback(state, messages).await {
            return gemini_res;
        }
    }

    AiCallOutput {
        parsed: None,
        raw_text: String::new(),
        model_used: "local-heuristic".to_string(),
    }
}

pub async fn moderate_with_nemotron(
    state: &AppState,
    title: &str,
    description: &str,
    code: &str,
    author_name: Option<&str>,
    skip_llm: bool,
    skip_gemini_fallback: bool,
) -> ModerationResult {
    let normalized = normalize_for_moderation(&format!("{title} {description} {code}"));
    let matched: Vec<String> = EXPLICIT_ABUSE_TERMS
        .iter()
        .filter(|&&t| normalized.contains(t))
        .map(|s| (*s).to_string())
        .collect();

    if !matched.is_empty() {
        let preview = matched.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        return ModerationResult {
            approved: false,
            reason: format!("Обнаружены запрещенные выражения или признаки вредоносного контента: {preview}"),
            flags: vec!["profanity".to_string(), "restricted_terms".to_string()],
            risk_score: 9.0,
            model_used: Some("safety-filter".to_string()),
            checked_by_ai: Some(true),
        };
    }

    if skip_llm {
        return ModerationResult {
            approved: true,
            reason: "Проект прошел плановую проверку безопасности".to_string(),
            flags: vec![],
            risk_score: 0.0,
            model_used: Some("safety-filter".to_string()),
            checked_by_ai: Some(false),
        };
    }

    let code_slice: String = code.chars().take(12000).collect();
    let author = author_name.unwrap_or("User");
    let prompt = format!(
        r#"Проведи точную модерацию проекта/игры для платформы EPL Studio.

ВАЖНЫЕ ПРАВИЛА ОЦЕНКИ (разделяй игры и реальные нарушения):
- Обычная игровая механика НЕ является нарушением: create enemy, damage, health, destroy, boss, attack, laser, explosion, score, weapon — ЭТО РАЗРЕШЕНО в играх и программах.
- ЗАПРЕЩЕНО и должно быть ОТКЛОНЕНО (approved: false):
  1. Ненормативная лексика, маты, оскорбления, травля и завуалированный мат (х*й, п.и.з.д.а, б л я, с у к а, f u c k, s h i t, расизм/язык вражды) в названии, описании, текстах кнопок, надписях text_label, type или комментариях кода.
  2. Контент 18+ / NSFW / порнография / сексуализированный контент.
  3. Признаки реального дефейса или вредоносных атак ("hacked by", "взломали", "you hacked", "fuada was hacked", кража данных/токенов, фишинг-ссылки, бесконечный спам-алерт).

Данные проекта:
- Название: "{title}"
- Описание: "{description}"
- Автор: "{author}"
- Исходный код (EPL):
```
{code_slice}
```

Ответь СТРОГО валидным JSON без markdown:
{{
  "approved": boolean,
  "reason": "Краткое и точное объяснение результата на русском языке",
  "flags": string[],
  "riskScore": number
}}"#
    );

    let ai_res = call_openrouter_nemotron(
        state,
        &[
            ChatMessage {
                role: "system",
                content: "Ты — строгий, но справедливый ИИ-модератор EPL Studio (Nemotron 3.5). Отличай обычную игровую терминологию (enemy, damage, destroy) от настоящих матов, 18+ контента и взломов. Возвращай ТОЛЬКО JSON.".to_string(),
            },
            ChatMessage {
                role: "user",
                content: prompt,
            },
        ],
        "EPL Studio Content Moderation",
        OpenRouterCallOptions {
            temperature: 0.05,
            max_tokens: 1000,
            timeout_ms: 6500,
            skip_gemini_fallback,
        },
    )
    .await;

    if let Some(parsed) = ai_res.parsed {
        if let Some(approved) = parsed.get("approved").and_then(|v| v.as_bool()) {
            let reason = parsed
                .get("reason")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    if approved {
                        "Проект безопасен и проверен ИИ".to_string()
                    } else {
                        "Проект нарушает правила безопасности платформы".to_string()
                    }
                });
            let flags = parsed
                .get("flags")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str().map(ToString::to_string)).collect())
                .unwrap_or_default();
            let risk_score = parsed
                .get("riskScore")
                .and_then(|v| v.as_f64())
                .unwrap_or(if approved { 0.0 } else { 8.0 });
            return ModerationResult {
                approved,
                reason,
                flags,
                risk_score,
                model_used: Some(ai_res.model_used),
                checked_by_ai: Some(true),
            };
        }
    }

    ModerationResult {
        approved: true,
        reason: "Проект прошел базовую проверку безопасности".to_string(),
        flags: vec![],
        risk_score: 0.0,
        model_used: Some("local-heuristic".to_string()),
        checked_by_ai: Some(false),
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn moderate_user_with_nemotron(
    state: &AppState,
    name: &str,
    email: &str,
    bio: &str,
    avatar_url: &str,
    role: &str,
    is_verified_author: bool,
    skip_llm: bool,
    skip_gemini_fallback: bool,
) -> ModerationResult {
    let normalized_role = role.trim().to_lowercase();
    let has_elevated_role = !normalized_role.is_empty() && normalized_role != "user";

    if has_elevated_role && !is_verified_author {
        return ModerationResult {
            approved: false,
            reason: format!(
                "У пользователя установлена роль \"{role}\" без галочки (VERIFIED). Любые роли кроме \"user\" без галочки VERIFIED запрещены и блокируются ИИ модератором."
            ),
            flags: vec![
                "unauthorized_role_elevation".to_string(),
                "missing_verified_badge".to_string(),
            ],
            risk_score: 10.0,
            model_used: Some(state.config.openrouter_model.clone()),
            checked_by_ai: Some(true),
        };
    }

    let normalized = normalize_for_moderation(&format!("{name} {bio}"));
    let matched: Vec<String> = EXPLICIT_ABUSE_TERMS
        .iter()
        .filter(|&&t| normalized.contains(t))
        .map(|s| (*s).to_string())
        .collect();

    if is_verified_author && matched.is_empty() {
        return ModerationResult {
            approved: true,
            reason: if has_elevated_role {
                format!("У пользователя установлена галочка (VERIFIED) — роль \"{role}\" подтверждена, профиль одобрен.")
            } else {
                "У пользователя установлена галочка (VERIFIED), нарушений в профиле не обнаружено.".to_string()
            },
            flags: vec![],
            risk_score: 0.0,
            model_used: Some(state.config.openrouter_model.clone()),
            checked_by_ai: Some(true),
        };
    }

    if !matched.is_empty() && !is_verified_author {
        let preview = matched.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        return ModerationResult {
            approved: false,
            reason: format!("Обнаружены запрещенные слова или упоминания взломов/оскорблений в профиле: {preview}"),
            flags: vec![
                "hacking_impersonation".to_string(),
                "profanity".to_string(),
                "restricted_terms".to_string(),
            ],
            risk_score: 9.0,
            model_used: Some(state.config.openrouter_model.clone()),
            checked_by_ai: Some(true),
        };
    }

    if skip_llm {
        return ModerationResult {
            approved: true,
            reason: "Профиль пользователя прошел плановую проверку безопасности".to_string(),
            flags: vec![],
            risk_score: 0.0,
            model_used: Some("safety-filter".to_string()),
            checked_by_ai: Some(false),
        };
    }

    let bio_disp = if bio.is_empty() { "Отсутствует" } else { bio };
    let av_disp = if avatar_url.is_empty() { "Стандартный" } else { avatar_url };
    let role_disp = if role.is_empty() { "user" } else { role };
    let ver_disp = if is_verified_author {
        "Да (Подтвержденный аккаунт — не банить за роль)"
    } else {
        "Нет"
    };

    let prompt = format!(
        r#"Проведи строгую модерацию профиля пользователя для платформы EPL Studio.
ПРАВИЛО РОЛЕЙ И ГАЛОЧКИ (VERIFIED):
- Если у пользователя ЕСТЬ галочка VERIFIED (Да), НИ В КОЕМ СЛУЧАЕ не бань его за наличие роли developer, admin, moderator или shopkeeper!
- Если у пользователя НЕТ галочки VERIFIED (Нет) и его роль не "user", он должен быть заблокирован.
- Для обычных пользователей (user) проверяй имя и описание на:
  1. Контент 18+ / NSFW / эротика.
  2. Ненормативная лексика / маты / оскорбления.
  3. Признаки взлома / дефейса ("hacked by", "взломали", "you hacked", "kamil").

Данные профиля пользователя:
- Имя пользователя: "{name}"
- Email: "{email}"
- Описание / Био: "{bio_disp}"
- Ссылка на аватар: "{av_disp}"
- Роль: "{role_disp}"
- Галочка (VERIFIED): "{ver_disp}"

Ответь ТОЛЬКО валидным JSON-объектом:
{{
  "approved": boolean,
  "reason": string,
  "flags": string[],
  "riskScore": number
}}"#
    );

    let ai_res = call_openrouter_nemotron(
        state,
        &[
            ChatMessage {
                role: "system",
                content: "Ты — строгий ИИ-модератор профилей пользователей. НИКОГДА не бань пользователя с галочкой VERIFIED=Да за роль (developer/admin/moderator). Возвращай ТОЛЬКО валидный JSON.".to_string(),
            },
            ChatMessage {
                role: "user",
                content: prompt,
            },
        ],
        "EPL Studio User Moderation",
        OpenRouterCallOptions {
            temperature: 0.05,
            max_tokens: 900,
            timeout_ms: 6500,
            skip_gemini_fallback,
        },
    )
    .await;

    if let Some(parsed) = ai_res.parsed {
        if let Some(approved) = parsed.get("approved").and_then(|v| v.as_bool()) {
            if is_verified_author && matched.is_empty() && !approved {
                return ModerationResult {
                    approved: true,
                    reason: format!("У пользователя есть галочка (VERIFIED) — роль \"{role_disp}\" подтверждена."),
                    flags: vec![],
                    risk_score: 0.0,
                    model_used: Some(ai_res.model_used),
                    checked_by_ai: Some(true),
                };
            }
            let reason = parsed
                .get("reason")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    if approved {
                        "Профиль пользователя соответствует правилам платформы".to_string()
                    } else {
                        "Профиль нарушает правила платформы".to_string()
                    }
                });
            let flags = parsed
                .get("flags")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str().map(ToString::to_string)).collect())
                .unwrap_or_default();
            let risk_score = parsed
                .get("riskScore")
                .and_then(|v| v.as_f64())
                .unwrap_or(if approved { 0.0 } else { 8.0 });
            return ModerationResult {
                approved,
                reason,
                flags,
                risk_score,
                model_used: Some(ai_res.model_used),
                checked_by_ai: Some(true),
            };
        }
    }

    ModerationResult {
        approved: true,
        reason: if is_verified_author {
            "У пользователя установлена галочка (VERIFIED). Профиль одобрен ИИ модератором.".to_string()
        } else {
            "Профиль пользователя прошел автоматическую проверку безопасности".to_string()
        },
        flags: vec![],
        risk_score: 0.0,
        model_used: Some("local-heuristic".to_string()),
        checked_by_ai: Some(false),
    }
}

pub async fn moderate_review_with_ai(
    state: &AppState,
    comment: &str,
    rating: f64,
    user_name: Option<&str>,
) -> ModerationResult {
    let normalized = normalize_for_moderation(comment);
    let matched: Vec<String> = EXPLICIT_ABUSE_TERMS
        .iter()
        .filter(|&&t| normalized.contains(t))
        .map(|s| (*s).to_string())
        .collect();

    if !matched.is_empty() {
        let preview = matched.iter().take(3).cloned().collect::<Vec<_>>().join(", ");
        return ModerationResult {
            approved: false,
            reason: format!("ИИ-модератор удалил отзыв: обнаружены запрещённые выражения или спам ({preview})"),
            flags: vec!["profanity".to_string(), "restricted_terms".to_string()],
            risk_score: 9.0,
            model_used: Some("safety-filter".to_string()),
            checked_by_ai: Some(true),
        };
    }

    let u_name = user_name.unwrap_or("User");
    let comment_slice: String = comment.chars().take(2000).collect();
    let prompt = format!(
        r#"Проведи модерацию отзыва пользователя о платформе/игре EPL Studio.

ПРАВИЛА:
- Честная критика (даже оценка 1 звезда или замечания о багах/дизайне без матов и угроз) РАЗРЕШЕНА (approved: true).
- ЗАПРЕЩЕНО и должно быть ОТКЛОНЕНО/УДАЛЕНО (approved: false):
  1. Маты, ненормативная лексика, оскорбления, травля или завуалированный мат (х*й, бля, сука, fuck, shit и т.д.).
  2. Контент 18+ / NSFW / сексуальные описания.
  3. Рекламный спам, фишинговые ссылки, угрозы взломом или дефейсом ("hacked by", "взломали").

Отзыв:
- Автор: "{u_name}"
- Оценка: {rating}/5
- Текст отзыва: "{comment_slice}"

Ответь СТРОГО валидным JSON без markdown:
{{
  "approved": boolean,
  "reason": "Краткое объяснение на русском",
  "flags": string[],
  "riskScore": number
}}"#
    );

    let ai_res = call_openrouter_nemotron(
        state,
        &[
            ChatMessage {
                role: "system",
                content: "Ты — ИИ-модератор отзывов EPL Studio. Отличай конструктивную критику от матов, 18+, спама и взломов. Возвращай ТОЛЬКО JSON.".to_string(),
            },
            ChatMessage {
                role: "user",
                content: prompt,
            },
        ],
        "EPL Studio Review Moderation",
        OpenRouterCallOptions {
            temperature: 0.05,
            max_tokens: 600,
            timeout_ms: 5500,
            skip_gemini_fallback: false,
        },
    )
    .await;

    if let Some(parsed) = ai_res.parsed {
        if let Some(approved) = parsed.get("approved").and_then(|v| v.as_bool()) {
            let reason = parsed
                .get("reason")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    if approved {
                        "Отзыв прошёл проверку ИИ-модератора".to_string()
                    } else {
                        "Отзыв удалён ИИ-модератором за нарушение правил".to_string()
                    }
                });
            let flags = parsed
                .get("flags")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(|x| x.as_str().map(ToString::to_string)).collect())
                .unwrap_or_default();
            let risk_score = parsed
                .get("riskScore")
                .and_then(|v| v.as_f64())
                .unwrap_or(if approved { 0.0 } else { 8.0 });
            return ModerationResult {
                approved,
                reason,
                flags,
                risk_score,
                model_used: Some(ai_res.model_used),
                checked_by_ai: Some(true),
            };
        }
    }

    ModerationResult {
        approved: true,
        reason: "Отзыв прошёл базовую проверку безопасности".to_string(),
        flags: vec![],
        risk_score: 0.0,
        model_used: Some("local-heuristic".to_string()),
        checked_by_ai: Some(false),
    }
}

pub async fn execute_hourly_moderation(
    state: Arc<AppState>,
    token: Option<String>,
    is_background: bool,
) {
    let _guard = match state.hourly_lock.try_lock() {
        Ok(g) => g,
        Err(_) => return,
    };

    let run_time = now_iso();
    let next_time = iso_from_now_plus_secs(3600);
    {
        let mut snap = state.hourly_snapshot.write();
        snap.is_currently_running = true;
        snap.last_run_time = Some(run_time.clone());
        snap.next_run_time = next_time;
    }
    tracing::info!("[AI MODERATOR] Starting hourly scan at {run_time}...");

    let mut apps_checked = 0usize;
    let mut apps_banned = 0usize;
    let mut users_checked = 0usize;
    let mut users_banned = 0usize;

    let base = state.config.firestore_rest_base();
    let (app_docs, user_docs) = if let Some(ref tok) = token {
        let (a, u) = tokio::join!(
            firestore_list(&state.http, base.as_deref(), "apps", Some(tok.as_str()), 200),
            firestore_list(&state.http, base.as_deref(), "users", Some(tok.as_str()), 200),
        );
        (a.unwrap_or_default(), u.unwrap_or_default())
    } else {
        let (a, u) = tokio::join!(
            firestore_list(&state.http, base.as_deref(), "apps", None, 200),
            firestore_list(&state.http, base.as_deref(), "users", None, 200),
        );
        (a.unwrap_or_default(), u.unwrap_or_default())
    };

    let mut llm_calls_this_cycle = 0usize;
    const MAX_BACKGROUND_LLM_CALLS: usize = 4;

    for a in &app_docs {
        apps_checked += 1;
        let app_id = a.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let title = a.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let desc = a.get("description").and_then(|v| v.as_str()).unwrap_or("");
        let code = a.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let author = a.get("authorName").and_then(|v| v.as_str()).unwrap_or("");
        let status = a.get("status").and_then(|v| v.as_str()).unwrap_or("");
        let moderated_at = a.get("moderatedAt").and_then(|v| v.as_str());
        let updated_at = a.get("updatedAt").and_then(|v| v.as_str());

        let already_moderated_unchanged = moderated_at.is_some()
            && status != "pending"
            && match (moderated_at, updated_at) {
                (Some(m), Some(u)) => parse_iso_ms(m) >= parse_iso_ms(u),
                (Some(_), None) => true,
                _ => false,
            };

        let skip_llm =
            is_background || already_moderated_unchanged || llm_calls_this_cycle >= MAX_BACKGROUND_LLM_CALLS;
        if !skip_llm {
            llm_calls_this_cycle += 1;
        }

        let res = moderate_with_nemotron(
            &state,
            title,
            desc,
            code,
            Some(author),
            skip_llm,
            is_background,
        )
        .await;

        if !res.approved && status != "rejected" {
            apps_banned += 1;
            let now = now_iso();
            if let Some(ref tok) = token {
                let mut patch = Map::new();
                patch.insert("status".to_string(), json!("rejected"));
                patch.insert("moderationStatus".to_string(), json!("rejected"));
                patch.insert("moderationReason".to_string(), json!(res.reason));
                patch.insert("moderationFlags".to_string(), json!(res.flags));
                patch.insert("moderatedAt".to_string(), json!(now));
                patch.insert("moderatedBy".to_string(), json!("Hourly AI Moderator"));
                let _ = firestore_patch(&state.http, base.as_deref(), "apps", app_id, &patch, tok).await;
            }

            let log_id = format!("hourly_app_{app_id}_{}", now_ms());
            let log_entry = json!({
                "id": log_id,
                "appId": app_id,
                "appTitle": title,
                "authorId": a.get("authorId").and_then(|v| v.as_str()).unwrap_or("unknown"),
                "authorName": author,
                "approved": false,
                "reason": format!("[Почасовая проверка ИИ] {}", res.reason),
                "flags": res.flags,
                "riskScore": res.risk_score,
                "model": format!("Hourly AI Moderator ({})", res.model_used.as_deref().unwrap_or("Nemotron")),
                "createdAt": now
            });
            state.record_moderation_log(log_entry.clone());
            if let (Some(ref tok), Some(obj)) = (&token, log_entry.as_object()) {
                let _ = firestore_patch(
                    &state.http,
                    base.as_deref(),
                    "aiModerationLogs",
                    &log_id,
                    obj,
                    tok,
                )
                .await;
            }
        }
    }

    for u in &user_docs {
        users_checked += 1;
        let uid = u.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let name = u.get("name").and_then(|v| v.as_str()).unwrap_or("User");
        let email = u.get("email").and_then(|v| v.as_str()).unwrap_or("");
        let bio = u.get("bio").and_then(|v| v.as_str()).unwrap_or("");
        let avatar_url = u.get("avatarUrl").and_then(|v| v.as_str()).unwrap_or("");
        let role = u.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let is_verified = u.get("isVerifiedAuthor").and_then(|v| v.as_bool()).unwrap_or(false);
        let is_banned = u.get("isBanned").and_then(|v| v.as_bool()).unwrap_or(false);
        let mod_status = u.get("moderationStatus").and_then(|v| v.as_str()).unwrap_or("");
        let moderated_at = u.get("moderatedAt").and_then(|v| v.as_str());

        let already_moderated_user = moderated_at.is_some() && mod_status == "approved";
        let skip_llm =
            is_background || already_moderated_user || llm_calls_this_cycle >= MAX_BACKGROUND_LLM_CALLS;
        if !skip_llm && !(role != "user" && !is_verified) && !is_verified {
            llm_calls_this_cycle += 1;
        }

        let res = moderate_user_with_nemotron(
            &state,
            name,
            email,
            bio,
            avatar_url,
            role,
            is_verified,
            skip_llm,
            is_background,
        )
        .await;

        if !res.approved && !is_banned {
            users_banned += 1;
            let now = now_iso();
            if let Some(ref tok) = token {
                let mut u_patch = Map::new();
                u_patch.insert("isBanned".to_string(), json!(true));
                u_patch.insert("banReason".to_string(), json!(res.reason));
                u_patch.insert("moderationStatus".to_string(), json!("rejected"));
                u_patch.insert("moderationReason".to_string(), json!(res.reason));
                u_patch.insert("moderationFlags".to_string(), json!(res.flags));
                u_patch.insert("moderatedAt".to_string(), json!(now));
                u_patch.insert("moderatedBy".to_string(), json!("Hourly AI Moderator"));

                let mut pub_patch = Map::new();
                pub_patch.insert("isBanned".to_string(), json!(true));
                pub_patch.insert("banReason".to_string(), json!(res.reason));

                let _ = tokio::join!(
                    firestore_patch(&state.http, base.as_deref(), "users", uid, &u_patch, tok),
                    firestore_patch(&state.http, base.as_deref(), "users_public", uid, &pub_patch, tok),
                );
            }

            let log_id = format!("hourly_user_{uid}_{}", now_ms());
            let log_entry = json!({
                "id": log_id,
                "appId": uid,
                "appTitle": format!("[Пользователь] {name}"),
                "authorId": uid,
                "authorName": name,
                "approved": false,
                "reason": format!("[Почасовая проверка ИИ] {}", res.reason),
                "flags": res.flags,
                "riskScore": res.risk_score,
                "model": format!("Hourly AI Moderator ({})", res.model_used.as_deref().unwrap_or("Nemotron")),
                "createdAt": now
            });
            state.record_moderation_log(log_entry.clone());
            if let (Some(ref tok), Some(obj)) = (&token, log_entry.as_object()) {
                let _ = firestore_patch(
                    &state.http,
                    base.as_deref(),
                    "aiModerationLogs",
                    &log_id,
                    obj,
                    tok,
                )
                .await;
            }
        }
    }

    let stats = HourlyStats {
        apps_checked,
        apps_banned,
        users_checked,
        users_banned,
    };

    let summary_id = format!("hourly_summary_{}", now_ms());
    let summary_entry = json!({
        "id": summary_id,
        "appId": "system_hourly",
        "appTitle": format!("[Почасовая проверка ИИ] Проверено: {apps_checked} проектов, {users_checked} пользователей"),
        "authorId": "system",
        "authorName": "AI Moderator System",
        "approved": true,
        "reason": format!("Почасовая проверка ИИ завершена. Выявлено нарушений: проектов {apps_banned}, пользователей {users_banned}."),
        "flags": [],
        "riskScore": 0,
        "model": "Hourly AI Moderator",
        "createdAt": now_iso(),
        "stats": stats
    });
    state.record_moderation_log(summary_entry.clone());
    if let (Some(ref tok), Some(obj)) = (&token, summary_entry.as_object()) {
        let _ = firestore_patch(
            &state.http,
            base.as_deref(),
            "aiModerationLogs",
            &summary_id,
            obj,
            tok,
        )
        .await;
    }

    {
        let mut snap = state.hourly_snapshot.write();
        snap.is_currently_running = false;
        snap.last_stats = stats;
    }
    tracing::info!(
        "[AI MODERATOR] Finished hourly scan. Checked: {apps_checked} apps, {users_checked} users."
    );
}

// ==================== HTTP HANDLERS ====================

pub async fn handle_moderate_app(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(title) = body.get("title").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing title parameter" })),
        )
            .into_response();
    };
    let description = body.get("description").and_then(|v| v.as_str()).unwrap_or("");
    let code = body.get("code").and_then(|v| v.as_str()).unwrap_or("");
    let author_name = body.get("authorName").and_then(|v| v.as_str());
    let result = moderate_with_nemotron(&state, title, description, code, author_name, false, false).await;
    Json(result).into_response()
}

pub async fn handle_moderate_review(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let caller = match crate::auth::verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(resp) => return resp,
    };
    let (caller_role, _, _) = crate::auth::resolve_verified_role_and_name(&state, &caller).await;
    let is_staff = matches!(caller_role.as_str(), "admin" | "developer" | "moderator");

    let Some(comment) = body.get("comment").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing review comment" })),
        )
            .into_response();
    };
    let review_id = body.get("reviewId").and_then(|v| v.as_str());
    let rating = body.get("rating").and_then(|v| v.as_f64()).unwrap_or(5.0);
    let user_name = body.get("userName").and_then(|v| v.as_str());
    let user_id = caller.uid.as_str();

    let result = moderate_review_with_ai(&state, comment, rating, user_name).await;
    let mut deleted_by_ai = false;

    if !result.approved {
        if let Some(rev_id) = review_id {
            let base = state.config.firestore_rest_base();
            let server_tok = crate::auth::get_server_firestore_token(&state).await;
            let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
                Some(caller.token.as_str())
            } else {
                None
            });
            if is_staff || body.get("userId").and_then(|v| v.as_str()) == Some(user_id) {
                if let Some(tok) = tok_opt {
                    if firestore_delete(&state.http, base.as_deref(), "reviews", rev_id, tok)
                        .await
                        .is_ok()
                    {
                        deleted_by_ai = true;
                    }
                }
            }
            let rand_suf: String = (0..4)
                .map(|_| {
                    let b = rand::random::<u8>() % 36;
                    if b < 10 { (b'0' + b) as char } else { (b'a' + b - 10) as char }
                })
                .collect();
            let log_id = format!("review_mod_{}_{rand_suf}", now_ms());
            let snippet: String = comment.chars().take(300).collect();
            let log_payload = json!({
                "id": log_id,
                "appId": rev_id,
                "appTitle": format!("Review by {}", user_name.unwrap_or("User")),
                "authorId": user_id,
                "authorName": user_name.unwrap_or("User"),
                "approved": false,
                "reason": result.reason,
                "flags": result.flags,
                "riskScore": result.risk_score,
                "model": "AI Review Moderator",
                "createdAt": now_iso(),
                "codeSnippet": snippet
            });
            state.record_moderation_log(log_payload.clone());
            if let (Some(tok), Some(obj)) = (tok_opt, log_payload.as_object()) {
                let _ = firestore_patch(
                    &state.http,
                    base.as_deref(),
                    "aiModerationLogs",
                    &log_id,
                    obj,
                    tok,
                )
                .await;
            }
        }
    }

    let mut out = serde_json::to_value(&result).unwrap_or_else(|_| json!({}));
    if let Some(obj) = out.as_object_mut() {
        obj.insert("deletedByAi".to_string(), json!(deleted_by_ai));
    }
    Json(out).into_response()
}

pub async fn handle_moderate_all_reviews(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (caller, _role, _) = match crate::auth::require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let server_tok = crate::auth::get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });
    let base = state.config.firestore_rest_base();
    let reviews_list = firestore_list(&state.http, base.as_deref(), "reviews", tok_opt, 100)
        .await
        .unwrap_or_default();

    let mut deleted_ids = Vec::new();
    let mut details = Vec::new();

    for rev in &reviews_list {
        let Some(id) = rev.get("id").and_then(|v| v.as_str()) else {
            continue;
        };
        let Some(comment) = rev.get("comment").and_then(|v| v.as_str()) else {
            continue;
        };
        let rating = rev.get("rating").and_then(|v| v.as_f64()).unwrap_or(5.0);
        let user_name = rev.get("userName").and_then(|v| v.as_str());
        let mod_res = moderate_review_with_ai(&state, comment, rating, user_name).await;
        if !mod_res.approved {
            if let Some(tok) = tok_opt {
                if firestore_delete(&state.http, base.as_deref(), "reviews", id, tok)
                    .await
                    .is_ok()
                {
                    deleted_ids.push(id.to_string());
                    details.push(json!({
                        "id": id,
                        "userName": user_name.unwrap_or("User"),
                        "reason": mod_res.reason
                    }));
                }
            }
        }
    }

    Json(json!({
        "success": true,
        "scanned": reviews_list.len(),
        "deletedCount": deleted_ids.len(),
        "deletedIds": deleted_ids,
        "details": details
    }))
    .into_response()
}

pub async fn handle_moderate_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, _role, _) = match crate::auth::require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let server_tok = crate::auth::get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });

    let Some(name) = body.get("name").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing user name" })),
        )
            .into_response();
    };
    let user_id = body.get("userId").and_then(|v| v.as_str());
    let base = state.config.firestore_rest_base();

    let fresh_doc = if let Some(uid) = user_id {
        firestore_get(&state.http, base.as_deref(), "users", uid, tok_opt)
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    // Prefer authoritative Firestore doc over body claims when fresh_doc exists
    let effective_role = fresh_doc
        .as_ref()
        .and_then(|d| d.get("role").and_then(|v| v.as_str()))
        .or_else(|| body.get("role").and_then(|v| v.as_str()))
        .unwrap_or("user");

    let effective_verified = fresh_doc
        .as_ref()
        .and_then(|d| d.get("isVerifiedAuthor").and_then(|v| v.as_bool()))
        .unwrap_or_else(|| {
            body.get("isVerifiedAuthor")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
        });

    let email = fresh_doc
        .as_ref()
        .and_then(|d| d.get("email").and_then(|v| v.as_str()))
        .or_else(|| body.get("email").and_then(|v| v.as_str()))
        .unwrap_or("");
    let bio = fresh_doc
        .as_ref()
        .and_then(|d| d.get("bio").and_then(|v| v.as_str()))
        .or_else(|| body.get("bio").and_then(|v| v.as_str()))
        .unwrap_or("");
    let avatar_url = fresh_doc
        .as_ref()
        .and_then(|d| d.get("avatarUrl").and_then(|v| v.as_str()))
        .or_else(|| body.get("avatarUrl").and_then(|v| v.as_str()))
        .unwrap_or("");

    let mod_result = moderate_user_with_nemotron(
        &state,
        name,
        email,
        bio,
        avatar_url,
        effective_role,
        effective_verified,
        false,
        false,
    )
    .await;
    let is_approved = mod_result.approved;

    if let Some(uid) = user_id {
        let now = now_iso();
        let model_used = mod_result
            .model_used
            .as_deref()
            .unwrap_or(&state.config.openrouter_model);
        let ban_reason = if !is_approved {
            Value::String(mod_result.reason.clone())
        } else {
            Value::Null
        };

        let log_id = format!("mod_user_{uid}_{}", now_ms());
        let log_payload = json!({
            "id": log_id,
            "appId": uid,
            "appTitle": format!("[Пользователь] {name}"),
            "authorId": uid,
            "authorName": name,
            "approved": is_approved,
            "reason": mod_result.reason,
            "flags": mod_result.flags,
            "riskScore": mod_result.risk_score,
            "model": model_used,
            "createdAt": now
        });
        state.record_moderation_log(log_payload.clone());

        if let Some(tok) = tok_opt {
            let mut u_patch = Map::new();
            u_patch.insert("isBanned".to_string(), json!(!is_approved));
            u_patch.insert("banReason".to_string(), ban_reason.clone());
            u_patch.insert(
                "moderationStatus".to_string(),
                json!(if is_approved { "approved" } else { "rejected" }),
            );
            u_patch.insert("moderationReason".to_string(), json!(mod_result.reason));
            u_patch.insert("moderationFlags".to_string(), json!(mod_result.flags));
            u_patch.insert("moderatedAt".to_string(), json!(now));
            u_patch.insert("moderatedBy".to_string(), json!(model_used));

            let mut pub_patch = Map::new();
            pub_patch.insert("isBanned".to_string(), json!(!is_approved));
            pub_patch.insert("banReason".to_string(), ban_reason);

            let log_map = log_payload.as_object().cloned().unwrap_or_default();
            let _ = tokio::join!(
                firestore_patch(&state.http, base.as_deref(), "users", uid, &u_patch, tok),
                firestore_patch(&state.http, base.as_deref(), "users_public", uid, &pub_patch, tok),
                firestore_patch(&state.http, base.as_deref(), "aiModerationLogs", &log_id, &log_map, tok),
            );
        }
    }

    Json(json!({
        "approved": is_approved,
        "isBanned": !is_approved,
        "reason": mod_result.reason,
        "flags": mod_result.flags,
        "riskScore": mod_result.risk_score
    }))
    .into_response()
}

pub async fn handle_admin_help(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let (caller, caller_role, caller_name) = match crate::auth::require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let server_tok = crate::auth::get_server_firestore_token(&state).await;
    let tok_opt = server_tok.as_deref().or(if caller.is_firebase_jwt {
        Some(caller.token.as_str())
    } else {
        None
    });

    let Some(message) = body.get("message").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Missing prompt message" })),
        )
            .into_response();
    };

    let base = state.config.firestore_rest_base();
    let (raw_apps, raw_users) = tokio::join!(
        firestore_list(&state.http, base.as_deref(), "apps", tok_opt, 100),
        firestore_list(&state.http, base.as_deref(), "users", tok_opt, 100),
    );

    let apps_list: Vec<Value> = raw_apps
        .unwrap_or_default()
        .into_iter()
        .map(|a| {
            json!({
                "id": a.get("id"),
                "title": a.get("title"),
                "status": a.get("status"),
                "authorName": a.get("authorName"),
                "authorId": a.get("authorId")
            })
        })
        .collect();

    // Redact PII (`email`) before passing user summaries to external LLM providers
    let users_list: Vec<Value> = raw_users
        .unwrap_or_default()
        .into_iter()
        .map(|u| {
            json!({
                "id": u.get("id"),
                "name": u.get("name"),
                "role": u.get("role"),
                "isBanned": u.get("isBanned").and_then(|v| v.as_bool()).unwrap_or(false),
                "roleVerification": u.get("roleVerification")
            })
        })
        .collect();

    let users_slice = Value::Array(users_list.iter().take(50).cloned().collect());
    let apps_slice = Value::Array(apps_list.iter().take(50).cloned().collect());

    let system_prompt = format!(
        r#"Ты — строгий ИИ-помощник по безопасности платформы EPL Studio (EPL Security AI Assistant).
Твоя единственная цель и зона ответственности — БЕЗОПАСНОСТЬ платформы, модерация, защита от матов, 18+ контента, хакинга, взломов и выполнение административных команд безопасности по запросу разработчиков, администраторов и модераторов.
Любые запросы, не связанные с безопасностью, модерацией, банами, разбанами, проверкой контента или защитой платформы, ты должен вежливо отклонять, напоминая, что ты отвечаешь ТОЛЬКО за безопасность.

Ты умеешь анализировать запрос сотрудника ({caller_name}, роль: {caller_role}) и при необходимости возвращать команду в формате JSON:
{{
  "reply": "Твой подробный текстовый ответ сотруднику на русском языке с объяснением мер безопасности",
  "action": {{
    "type": "ban_user" | "unban_user" | "delete_app" | "approve_app" | "reject_app" | "run_scan" | "verify_role" | "none",
    "targetUserId": "ID_пользователя_если_применимо",
    "targetAppId": "ID_проекта_если_применимо",
    "reason": "Четкая причина действия безопасности"
  }}
}}

Доступные пользователи: {users_slice}
Доступные проекты: {apps_slice}

Отвечай ТОЛЬКО валидным JSON-объектом без лишнего текста и без markdown форматирования."#
    );

    let ai_res = call_openrouter_nemotron(
        &state,
        &[
            ChatMessage {
                role: "system",
                content: system_prompt,
            },
            ChatMessage {
                role: "user",
                content: message.to_string(),
            },
        ],
        "EPL Studio AI Help Security Assistant",
        OpenRouterCallOptions {
            temperature: 0.15,
            max_tokens: 1000,
            timeout_ms: 22000,
            skip_gemini_fallback: false,
        },
    )
    .await;

    let mut parsed = ai_res
        .parsed
        .filter(|p| p.get("reply").and_then(|r| r.as_str()).is_some());

    if parsed.is_none() {
        let lower = message.to_lowercase();
        if lower.contains("забан") || lower.contains("ban") {
            let matched_user = users_list.iter().find(|u| {
                let n = u["name"].as_str().unwrap_or("").to_lowercase();
                let e = u["email"].as_str().unwrap_or("").to_lowercase();
                let id = u["id"].as_str().unwrap_or("");
                (!n.is_empty() && lower.contains(&n))
                    || (!e.is_empty() && lower.contains(&e))
                    || (!id.is_empty() && lower.contains(id))
            });
            let matched_app = apps_list.iter().find(|a| {
                let t = a["title"].as_str().unwrap_or("").to_lowercase();
                let id = a["id"].as_str().unwrap_or("");
                (!t.is_empty() && lower.contains(&t)) || (!id.is_empty() && lower.contains(id))
            });
            if let Some(mu) = matched_user {
                parsed = Some(json!({
                    "reply": format!("Принято. Блокирую пользователя {} ({}) по соображениям безопасности платформы.", mu["name"].as_str().unwrap_or(""), mu["email"].as_str().unwrap_or("")),
                    "action": { "type": "ban_user", "targetUserId": mu["id"], "reason": "Блокировка по запросу сотрудника через AI Help" }
                }));
            } else if let Some(ma) = matched_app {
                parsed = Some(json!({
                    "reply": format!("Принято. Отклоняю и блокирую проект \"{}\" по запросу безопасности.", ma["title"].as_str().unwrap_or("")),
                    "action": { "type": "reject_app", "targetAppId": ma["id"], "reason": "Блокировка проекта через AI Help" }
                }));
            } else {
                parsed = Some(json!({
                    "reply": "Я готов заблокировать пользователя или проект по соображениям безопасности. Укажите точное имя, email или название проекта. Я отвечаю только за безопасность платформы!",
                    "action": { "type": "none" }
                }));
            }
        } else if lower.contains("разбан") || lower.contains("unban") {
            let matched_user = users_list.iter().find(|u| {
                let n = u["name"].as_str().unwrap_or("").to_lowercase();
                let e = u["email"].as_str().unwrap_or("").to_lowercase();
                let id = u["id"].as_str().unwrap_or("");
                (!n.is_empty() && lower.contains(&n))
                    || (!e.is_empty() && lower.contains(&e))
                    || (!id.is_empty() && lower.contains(id))
            });
            if let Some(mu) = matched_user {
                parsed = Some(json!({
                    "reply": format!("Пользователь {} разблокирован по указанию сотрудника.", mu["name"].as_str().unwrap_or("")),
                    "action": { "type": "unban_user", "targetUserId": mu["id"], "reason": "Разблокировка через AI Help" }
                }));
            } else {
                parsed = Some(json!({
                    "reply": "Укажите пользователя для снятия блокировки. Напоминаю: я специализирован исключительно на безопасности платформы.",
                    "action": { "type": "none" }
                }));
            }
        } else {
            parsed = Some(json!({
                "reply": format!("Здравствуйте, {caller_name}! Я — ИИ-помощник по безопасности EPL Studio. Я отвечаю ТОЛЬКО за безопасность: могу банить/разбанивать нарушителей, удалять и отклонять вредоносные проекты, запускать проверки на маты и эксплойты. Чем могу помочь по безопасности платформы?"),
                "action": { "type": "none" }
            }));
        }
    }

    let parsed = parsed.unwrap();
    let mut action_result = Value::Null;
    if let Some(act) = parsed.get("action").and_then(|v| v.as_object()) {
        let act_type = act.get("type").and_then(|v| v.as_str()).unwrap_or("none");
        let reason = act.get("reason").and_then(|v| v.as_str());
        let now = now_iso();
        let mod_by = format!("AI Help ({caller_name})");

        if act_type == "ban_user" {
            if let Some(uid) = act.get("targetUserId").and_then(|v| v.as_str()) {
                let r = reason.unwrap_or("Заблокирован ИИ-помощником безопасности");
                if let Some(tok) = tok_opt {
                    let mut p = Map::new();
                    p.insert("isBanned".into(), json!(true));
                    p.insert("banReason".into(), json!(r));
                    p.insert("moderatedAt".into(), json!(now));
                    p.insert("moderatedBy".into(), json!(mod_by));
                    let mut pp = Map::new();
                    pp.insert("isBanned".into(), json!(true));
                    pp.insert("banReason".into(), json!(r));
                    let (r1, _) = tokio::join!(
                        firestore_patch(&state.http, base.as_deref(), "users", uid, &p, tok),
                        firestore_patch(&state.http, base.as_deref(), "users_public", uid, &pp, tok),
                    );
                    action_result = match r1 {
                        Ok(()) => json!({ "executed": true, "type": "ban_user", "target": uid }),
                        Err(e) => json!({ "executed": false, "type": "ban_user", "error": e }),
                    };
                }
            }
        } else if act_type == "unban_user" {
            if let Some(uid) = act.get("targetUserId").and_then(|v| v.as_str()) {
                if let Some(tok) = tok_opt {
                    let mut p = Map::new();
                    p.insert("isBanned".into(), json!(false));
                    p.insert("banReason".into(), Value::Null);
                    p.insert("moderatedAt".into(), json!(now));
                    p.insert("moderatedBy".into(), json!(mod_by));
                    let mut pp = Map::new();
                    pp.insert("isBanned".into(), json!(false));
                    pp.insert("banReason".into(), Value::Null);
                    let (r1, _) = tokio::join!(
                        firestore_patch(&state.http, base.as_deref(), "users", uid, &p, tok),
                        firestore_patch(&state.http, base.as_deref(), "users_public", uid, &pp, tok),
                    );
                    action_result = match r1 {
                        Ok(()) => json!({ "executed": true, "type": "unban_user", "target": uid }),
                        Err(e) => json!({ "executed": false, "type": "unban_user", "error": e }),
                    };
                }
            }
        } else if act_type == "reject_app" {
            if let Some(aid) = act.get("targetAppId").and_then(|v| v.as_str()) {
                let r = reason.unwrap_or("Отклонено ИИ-помощником безопасности");
                if let Some(tok) = tok_opt {
                    let mut p = Map::new();
                    p.insert("status".into(), json!("rejected"));
                    p.insert("moderationStatus".into(), json!("rejected"));
                    p.insert("moderationReason".into(), json!(r));
                    p.insert("moderatedAt".into(), json!(now));
                    p.insert("moderatedBy".into(), json!(mod_by));
                    action_result = match firestore_patch(&state.http, base.as_deref(), "apps", aid, &p, tok).await {
                        Ok(()) => json!({ "executed": true, "type": "reject_app", "target": aid }),
                        Err(e) => json!({ "executed": false, "type": "reject_app", "error": e }),
                    };
                }
            }
        } else if act_type == "approve_app" {
            if let Some(aid) = act.get("targetAppId").and_then(|v| v.as_str()) {
                let r = reason.unwrap_or("Одобрено ИИ-помощником безопасности");
                if let Some(tok) = tok_opt {
                    let mut p = Map::new();
                    p.insert("status".into(), json!("verified"));
                    p.insert("moderationStatus".into(), json!("approved"));
                    p.insert("moderationReason".into(), json!(r));
                    p.insert("moderatedAt".into(), json!(now));
                    p.insert("moderatedBy".into(), json!(mod_by));
                    action_result = match firestore_patch(&state.http, base.as_deref(), "apps", aid, &p, tok).await {
                        Ok(()) => json!({ "executed": true, "type": "approve_app", "target": aid }),
                        Err(e) => json!({ "executed": false, "type": "approve_app", "error": e }),
                    };
                }
            }
        } else if act_type == "delete_app" {
            if let Some(aid) = act.get("targetAppId").and_then(|v| v.as_str()) {
                if let Some(tok) = tok_opt {
                    action_result = match firestore_delete(&state.http, base.as_deref(), "apps", aid, tok).await {
                        Ok(()) => json!({ "executed": true, "type": "delete_app", "target": aid }),
                        Err(e) => json!({ "executed": false, "type": "delete_app", "error": e }),
                    };
                }
            }
        } else if act_type == "verify_role" {
            if let Some(uid) = act.get("targetUserId").and_then(|v| v.as_str()) {
                if let Some(tok) = tok_opt {
                    let mut p = Map::new();
                    p.insert("roleVerification".into(), json!("Role is allowed by dev"));
                    p.insert("roleVerifiedBy".into(), json!(caller_name));
                    p.insert("roleVerifiedAt".into(), json!(now));
                    p.insert("isBanned".into(), json!(false));
                    let mut pp = Map::new();
                    pp.insert("roleVerification".into(), json!("Role is allowed by dev"));
                    pp.insert("roleVerifiedBy".into(), json!(caller_name));
                    pp.insert("roleVerifiedAt".into(), json!(now));
                    let (r1, _) = tokio::join!(
                        firestore_patch(&state.http, base.as_deref(), "users", uid, &p, tok),
                        firestore_patch(&state.http, base.as_deref(), "users_public", uid, &pp, tok),
                    );
                    action_result = match r1 {
                        Ok(()) => json!({ "executed": true, "type": "verify_role", "target": uid }),
                        Err(e) => json!({ "executed": false, "type": "verify_role", "error": e }),
                    };
                }
            }
        } else if act_type == "run_scan" {
            let st = state.clone();
            let tok_owned = tok_opt.map(ToString::to_string);
            if state.config.is_serverless {
                execute_hourly_moderation(st, tok_owned, false).await;
            } else {
                tokio::spawn(async move {
                    execute_hourly_moderation(st, tok_owned, false).await;
                });
            }
            action_result = json!({ "executed": true, "type": "run_scan" });
        }
    }

    Json(json!({
        "reply": parsed.get("reply").cloned().unwrap_or_else(|| json!("")),
        "action": parsed.get("action").cloned().unwrap_or_else(|| json!({ "type": "none" })),
        "actionResult": action_result
    }))
    .into_response()
}

pub async fn handle_hourly_status(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let snap = state.hourly_snapshot.read().clone();
    Json(snap)
}

pub async fn handle_run_hourly(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> impl IntoResponse {
    let (caller, _role, _) = match crate::auth::require_roles(&state, &headers, &["admin", "developer", "moderator"]).await {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let server_tok = crate::auth::get_server_firestore_token(&state).await;
    let tok_owned = server_tok.or_else(|| {
        if caller.is_firebase_jwt {
            Some(caller.token.clone())
        } else {
            None
        }
    });
    execute_hourly_moderation(state.clone(), tok_owned, false).await;
    let snap = state.hourly_snapshot.read().clone();
    Json(json!({
        "success": true,
        "message": "Hourly AI moderation completed",
        "stats": snap.last_stats,
        "lastRunTime": snap.last_run_time,
        "nextRunTime": snap.next_run_time
    }))
    .into_response()
}

async fn try_openrouter_text_fallback(
    state: &AppState,
    prompt: &str,
    system_instruction: Option<&str>,
) -> Option<String> {
    if !state.is_openrouter_available() {
        return None;
    }
    let deadline = now_ms() + 8000;
    let mut messages = Vec::new();
    if let Some(sys) = system_instruction.filter(|s| !s.is_empty()) {
        messages.push(json!({ "role": "system", "content": sys }));
    }
    messages.push(json!({ "role": "user", "content": prompt }));

    for model_id in &state.config.openrouter_fallback_models {
        let remaining = deadline - now_ms();
        if remaining < 1200 {
            break;
        }
        let res = state
            .http
            .post("https://openrouter.ai/api/v1/chat/completions")
            .timeout(Duration::from_millis(6000u64.min(remaining as u64)))
            .bearer_auth(&state.config.openrouter_api_key)
            .header("HTTP-Referer", &state.config.app_url)
            .header("X-Title", "EPL Studio Code Assistant")
            .json(&json!({
                "model": model_id,
                "messages": messages,
                "temperature": 0.4,
                "max_tokens": 1400
            }))
            .send()
            .await;

        if let Ok(resp) = res {
            let status = resp.status().as_u16();
            if status == 429 || status == 402 {
                let reset_hdr = resp
                    .headers()
                    .get("x-ratelimit-reset")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<i64>().ok());
                state.mark_openrouter_cooldown(&format!("{status} on {model_id}"), reset_hdr);
                break;
            }
            if !resp.status().is_success() {
                continue;
            }
            if let Ok(data) = resp.json::<Value>().await {
                let msg = &data["choices"][0]["message"];
                let text_out = msg["content"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| msg["reasoning"].as_str())
                    .unwrap_or("")
                    .trim();
                if !text_out.is_empty() {
                    return Some(text_out.to_string());
                }
            }
        }
    }
    None
}

pub async fn handle_ai_generate(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(prompt) = body.get("prompt").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid or oversized prompt" })),
        )
            .into_response();
    };
    if prompt.is_empty() || prompt.chars().count() > 20000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid or oversized prompt" })),
        )
            .into_response();
    }
    let model = body.get("model").and_then(|v| v.as_str()).unwrap_or("gemini-4-hydrogen");
    let sys_inst = body.get("systemInstruction").and_then(|v| v.as_str());

    if state.config.gemini_api_key.is_empty() {
        if let Some(fallback_text) = try_openrouter_text_fallback(&state, prompt, sys_inst).await {
            return Json(json!({ "text": fallback_text })).into_response();
        }
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "error": "GEMINI_API_KEY is not configured in Settings > Secrets." })),
        )
            .into_response();
    }

    let allowed: HashSet<&str> = [
        "gemini-4-hydrogen",
        "gemini-3.1-flash-lite",
        "gemini-4-neon",
        "gemini-4-carbon",
    ]
    .into_iter()
    .collect();
    let requested = if allowed.contains(model) {
        model
    } else {
        "gemini-4-hydrogen"
    };
    let mut candidate_models = vec![requested];
    if requested != "gemini-3.1-flash-lite" {
        candidate_models.push("gemini-3.1-flash-lite");
    }

    let mut last_err: Option<(u16, String)> = None;
    let mut hit_quota = false;

    for candidate in candidate_models {
        if !state.is_gemini_model_available(candidate) {
            hit_quota = true;
            continue;
        }
        match call_gemini_rest(&state, candidate, prompt, sys_inst, None, None, 25000).await {
            Ok(resp) => {
                let text = extract_gemini_text(&resp);
                return Json(json!({ "text": text })).into_response();
            }
            Err((status, msg)) => {
                if is_quota_or_rate_limit(status, &msg) {
                    hit_quota = true;
                    state.mark_gemini_model_cooldown(candidate, &msg);
                    last_err = Some((status, msg));
                    continue;
                }
                last_err = Some((status, msg));
                break;
            }
        }
    }

    if hit_quota {
        if let Some(openrouter_text) = try_openrouter_text_fallback(&state, prompt, sys_inst).await {
            return Json(json!({ "text": openrouter_text })).into_response();
        }
        return (
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({
                "error": "Daily Gemini API free-tier quota exceeded. You can select a billing-enabled API key in Settings > Secrets or try again later.",
                "code": "RESOURCE_EXHAUSTED"
            })),
        )
            .into_response();
    }

    let (err_status, err_msg) = last_err.unwrap_or((500, "AI generation failed".to_string()));
    if err_status == 403
        || err_msg.contains("PERMISSION_DENIED")
        || err_msg.contains("API_KEY_INVALID")
    {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({ "error": "Gemini API key is invalid or lacks permission. Please verify GEMINI_API_KEY in Settings > Secrets." })),
        )
            .into_response();
    }
    tracing::warn!(
        "Gemini generation notice: {}",
        err_msg.chars().take(200).collect::<String>()
    );
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({ "error": "AI generation request failed. Please try again later." })),
    )
        .into_response()
}

pub async fn handle_ai_generate_image(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let Some(prompt) = body.get("prompt").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid prompt parameter" })),
        )
            .into_response();
    };
    if prompt.is_empty() || prompt.chars().count() > 2000 {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid prompt parameter" })),
        )
            .into_response();
    }
    let aspect_ratio = body.get("aspectRatio").and_then(|v| v.as_str());
    let title = body.get("title").and_then(|v| v.as_str()).unwrap_or("EPL Studio");

    let build_svg_fallback = || {
        let clean_title: String = title
            .chars()
            .filter(|c| !matches!(c, '<' | '>' | '&' | '"' | '\''))
            .take(26)
            .collect();
        let safe_title = if clean_title.is_empty() {
            "EPL App".to_string()
        } else {
            clean_title
        };
        let (w, h) = if aspect_ratio == Some("16:9") {
            (1280, 720)
        } else {
            (512, 512)
        };
        let svg = format!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}">
        <rect width="{w}" height="{h}" fill="#111315"/>
        <rect x="24" y="24" width="{}" height="{}" rx="18" fill="#181B20" stroke="#262B33" stroke-width="2"/>
        <circle cx="{}" cy="{}" r="42" fill="#10B981" fill-opacity="0.14" stroke="#10B981" stroke-width="2"/>
        <path d="M{} {} L{} {} L{} {} Z" fill="#10B981"/>
        <text x="{}" y="{}" text-anchor="middle" fill="#F3F4F6" font-family="monospace" font-size="28" font-weight="700">{safe_title}</text>
      </svg>"##,
            w - 48,
            h - 48,
            w / 2,
            h / 2 - 22,
            w / 2 - 14,
            h / 2 - 34,
            w / 2 + 18,
            h / 2 - 22,
            w / 2 - 14,
            h / 2 - 10,
            w / 2,
            h / 2 + 52
        );
        B64.encode(svg.as_bytes())
    };

    if state.config.gemini_api_key.is_empty()
        || !state.is_gemini_model_available("gemini-3.1-flash-lite-image")
    {
        return Json(json!({
            "imageBase64": build_svg_fallback(),
            "mimeType": "image/svg+xml",
            "isSvgFallback": true
        }))
        .into_response();
    }

    match call_gemini_rest(
        &state,
        "gemini-3.1-flash-lite-image",
        prompt,
        None,
        None,
        aspect_ratio,
        25000,
    )
    .await
    {
        Ok(resp) => {
            if let Some(parts) = resp
                .get("candidates")
                .and_then(|c| c.get(0))
                .and_then(|c| c.get("content"))
                .and_then(|c| c.get("parts"))
                .and_then(|p| p.as_array())
            {
                for part in parts {
                    if let Some(inline) = part.get("inlineData") {
                        if let Some(data) = inline.get("data").and_then(|d| d.as_str()) {
                            let mime = inline
                                .get("mimeType")
                                .and_then(|m| m.as_str())
                                .unwrap_or("image/png");
                            return Json(json!({
                                "imageBase64": data,
                                "mimeType": mime
                            }))
                            .into_response();
                        }
                    }
                }
            }
        }
        Err((status, msg)) => {
            if is_quota_or_rate_limit(status, &msg) {
                state.mark_gemini_model_cooldown("gemini-3.1-flash-lite-image", &msg);
            } else {
                tracing::info!(
                    "Image gen fallback activated: {}",
                    msg.chars().take(160).collect::<String>()
                );
            }
        }
    }

    Json(json!({
        "imageBase64": build_svg_fallback(),
        "mimeType": "image/svg+xml",
        "isSvgFallback": true
    }))
    .into_response()
}

// ==================== TRANSLATION ENGINE ====================

async fn translate_via_gtx_single(
    state: &AppState,
    text: &str,
    target_lang: &str,
) -> Option<String> {
    if now_ms() < state.gtx_cooldown_until.load(Ordering::Relaxed) {
        return None;
    }
    let res = state
        .http
        .get("https://translate.googleapis.com/translate_a/single")
        .query(&[
            ("client", "gtx"),
            ("sl", "auto"),
            ("tl", target_lang),
            ("dt", "t"),
            ("q", text),
        ])
        .header("User-Agent", "Mozilla/5.0")
        .timeout(Duration::from_millis(2200))
        .send()
        .await
        .ok()?;

    let status = res.status().as_u16();
    if status == 429 || status == 403 {
        state
            .gtx_cooldown_until
            .store(now_ms() + 5 * 60 * 1000, Ordering::Relaxed);
        return None;
    }
    if !res.status().is_success() {
        return None;
    }
    let data: Value = res.json().await.ok()?;
    let arr = data.get(0)?.as_array()?;
    let joined: String = arr
        .iter()
        .filter_map(|seg| seg.get(0).and_then(|s| s.as_str()))
        .collect();
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

async fn call_openrouter_for_translate(state: &AppState, messages: &[Value]) -> Option<Value> {
    if !state.is_openrouter_available() {
        return None;
    }
    let overall_deadline = now_ms() + 26000;
    for model_id in &state.config.translate_models {
        if let Some(until) = state.translate_model_cooldowns.get(model_id).map(|v| *v) {
            if now_ms() < until {
                continue;
            }
        }
        let remaining = overall_deadline - now_ms();
        if remaining < 2000 {
            break;
        }
        let res = state
            .http
            .post("https://openrouter.ai/api/v1/chat/completions")
            .timeout(Duration::from_millis(13000u64.min(remaining as u64)))
            .bearer_auth(&state.config.openrouter_api_key)
            .header("HTTP-Referer", &state.config.app_url)
            .header("X-Title", "EPL Studio UI Translator")
            .json(&json!({
                "model": model_id,
                "messages": messages,
                "temperature": 0.1,
                "max_tokens": 3400,
                "reasoning": { "effort": "low" },
                "response_format": { "type": "json_object" }
            }))
            .send()
            .await;

        if let Ok(resp) = res {
            let status = resp.status().as_u16();
            if status == 429 || status == 402 {
                let reset_hdr = resp
                    .headers()
                    .get("x-ratelimit-reset")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|s| s.parse::<i64>().ok());
                state
                    .translate_model_cooldowns
                    .insert(model_id.clone(), now_ms() + 15 * 60 * 1000);
                state.mark_openrouter_cooldown(&format!("{status} on {model_id}"), reset_hdr);
                break;
            }
            if !resp.status().is_success() {
                continue;
            }
            if let Ok(data) = resp.json::<Value>().await {
                let msg = &data["choices"][0]["message"];
                let parsed = msg["content"]
                    .as_str()
                    .and_then(extract_json_from_model_output)
                    .or_else(|| {
                        msg["reasoning"]
                            .as_str()
                            .and_then(extract_json_from_model_output)
                    });
                if parsed.is_some() {
                    return parsed;
                }
            }
        }
    }
    None
}

async fn translate_chunk_via_ai(
    state: &AppState,
    texts: &[String],
    target_lang: &str,
) -> Option<Vec<String>> {
    if texts.is_empty() {
        return Some(Vec::new());
    }
    if !state.is_openrouter_available() {
        return None;
    }
    let sys = format!(
        "You are a precise UI localizer for EPL Studio. Translate every string in the JSON array \"texts\" into the language with BCP-47 code \"{target_lang}\". Keep product/code identifiers (EPL, EPL Studio, DRPL, EPLCoins, AllBIOS, Frutiger Aero, 2D, 3D, WASD) intact when appropriate. Return ONLY valid JSON with exact same item count and order: {{\"translations\": [\"...\"]}}."
    );
    let user = json!({ "targetLang": target_lang, "count": texts.len(), "texts": texts }).to_string();
    let parsed = call_openrouter_for_translate(
        state,
        &[
            json!({ "role": "system", "content": sys }),
            json!({ "role": "user", "content": user }),
        ],
    )
    .await?;

    if let Some(arr) = parsed.get("translations").and_then(|t| t.as_array()) {
        if arr.len() == texts.len() {
            return Some(
                arr.iter()
                    .enumerate()
                    .map(|(i, v)| {
                        v.as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToString::to_string)
                            .unwrap_or_else(|| texts[i].clone())
                    })
                    .collect(),
            );
        }
    }
    if let Some(obj) = parsed.get("translations").and_then(|t| t.as_object()) {
        let mapped: Vec<String> = texts
            .iter()
            .enumerate()
            .map(|(i, orig)| {
                obj.get(&i.to_string())
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| orig.clone())
            })
            .collect();
        if mapped.iter().enumerate().any(|(i, v)| v != &texts[i]) {
            return Some(mapped);
        }
    }
    None
}

async fn translate_batch_with_backends(
    state: &AppState,
    texts: &[String],
    target_lang: &str,
) -> (Vec<String>, Vec<bool>) {
    let n = texts.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut results = texts.to_vec();
    let mut item_ok = vec![false; n];
    let joined = texts.join("\n[[~^~]]\n");

    // 1) Batched GTX
    if now_ms() >= state.gtx_cooldown_until.load(Ordering::Relaxed) && joined.chars().count() <= 3600
    {
        if let Some(batch_out) = translate_via_gtx_single(state, &joined, target_lang).await {
            static SEP_RE: OnceLock<Regex> = OnceLock::new();
            let sep_re = SEP_RE.get_or_init(|| Regex::new(r"\s*\[\[~\^~\]\]\s*").unwrap());
            let parts: Vec<&str> = sep_re.split(&batch_out).collect();
            if parts.len() == n {
                let mut mapped = Vec::with_capacity(n);
                let mut flags = Vec::with_capacity(n);
                for (i, p) in parts.into_iter().enumerate() {
                    let t = p.trim();
                    if t.is_empty() {
                        mapped.push(texts[i].clone());
                        flags.push(false);
                    } else {
                        mapped.push(t.to_string());
                        flags.push(true);
                    }
                }
                return (mapped, flags);
            }
        }
    }

    // 2) Sequential OpenRouter AI chunks
    if state.is_openrouter_available() {
        let mut any_ai = false;
        for (chunk_idx, slice) in texts.chunks(40).enumerate() {
            if !state.is_openrouter_available() {
                break;
            }
            if let Some(translated) = translate_chunk_via_ai(state, slice, target_lang).await {
                if translated.len() == slice.len() {
                    any_ai = true;
                    for (offset, tr) in translated.into_iter().enumerate() {
                        let idx = chunk_idx * 40 + offset;
                        results[idx] = tr;
                        item_ok[idx] = true;
                    }
                    continue;
                }
            }
            break;
        }
        if any_ai && item_ok.iter().all(|&ok| ok) {
            return (results, item_ok);
        }
    }

    // 3) Individual GTX fallback for any untranslated items
    if now_ms() >= state.gtx_cooldown_until.load(Ordering::Relaxed) {
        let missing_idxs: Vec<usize> = item_ok
            .iter()
            .enumerate()
            .filter_map(|(i, &ok)| if !ok { Some(i) } else { None })
            .collect();
        for chunk in missing_idxs.chunks(8) {
            if now_ms() < state.gtx_cooldown_until.load(Ordering::Relaxed) {
                break;
            }
            let futs = chunk
                .iter()
                .map(|&idx| translate_via_gtx_single(state, &texts[idx], target_lang));
            let translated_slice = futures_util::future::join_all(futs).await;
            for (&idx, opt_tr) in chunk.iter().zip(translated_slice) {
                if let Some(tr) = opt_tr {
                    results[idx] = tr;
                    item_ok[idx] = true;
                }
            }
        }
    }

    (results, item_ok)
}

pub async fn handle_translate(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    static LANG_RE: OnceLock<Regex> = OnceLock::new();
    let lang_re =
        LANG_RE.get_or_init(|| Regex::new(r"^[a-zA-Z]{2,3}(?:-[a-zA-Z0-9]{2,8})?$").unwrap());

    let target_lang = body
        .get("targetLang")
        .and_then(|v| v.as_str())
        .unwrap_or("en")
        .trim()
        .to_string();

    if !lang_re.is_match(&target_lang) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "Invalid target language code" })),
        )
            .into_response();
    }

    let Some(raw_texts) = body.get("texts").and_then(|v| v.as_array()) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "texts must be an array" })),
        )
            .into_response();
    };

    let cleaned: Vec<String> = raw_texts
        .iter()
        .take(80)
        .map(|t| {
            let s = match t {
                Value::String(st) => st.clone(),
                Value::Null => String::new(),
                other => other.to_string(),
            };
            s.chars().take(1000).collect()
        })
        .collect();

    let mut output = vec![String::new(); cleaned.len()];
    let mut missing_indices = Vec::new();
    let mut missing_texts = Vec::new();

    {
        let mut cache = state.translation_cache.lock();
        for (idx, txt) in cleaned.iter().enumerate() {
            let trimmed = txt.trim();
            if trimmed.is_empty() {
                output[idx] = txt.clone();
                continue;
            }
            let key = format!("{target_lang}::{trimmed}");
            if let Some(cached) = cache.get(&key) {
                output[idx] = cached.clone();
            } else {
                missing_indices.push(idx);
                missing_texts.push(trimmed.to_string());
            }
        }
    }

    let mut backend_succeeded = missing_texts.is_empty();
    if !missing_texts.is_empty() {
        let (translations, item_ok) =
            translate_batch_with_backends(&state, &missing_texts, &target_lang).await;
        backend_succeeded = item_ok.iter().any(|&ok| ok);
        let mut cache = state.translation_cache.lock();
        for (m_idx, orig_idx) in missing_indices.into_iter().enumerate() {
            let ok = item_ok.get(m_idx).copied().unwrap_or(false);
            let val = translations
                .get(m_idx)
                .filter(|s| !s.is_empty())
                .cloned()
                .unwrap_or_else(|| missing_texts[m_idx].clone());
            output[orig_idx] = val.clone();
            if ok && !val.trim().is_empty() {
                cache.put(format!("{target_lang}::{}", missing_texts[m_idx]), val);
            }
        }
    }

    Json(json!({
        "targetLang": target_lang,
        "translations": output,
        "backendSucceeded": backend_succeeded
    }))
    .into_response()
}
