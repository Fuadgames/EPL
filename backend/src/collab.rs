use axum::{
    body::Bytes,
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        Path as AxumPath, Query, State,
    },
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};
use uuid::Uuid;
use yrs::updates::decoder::Decode;
use yrs::{Doc, GetString, ReadTxn, StateVector, Text, Transact, Update};

use crate::state::{now_ms, AppState};

const COLORS: &[&str] = &[
    "#3B82F6", // Blue
    "#10B981", // Emerald
    "#8B5CF6", // Purple
    "#F59E0B", // Amber
    "#EC4899", // Pink
    "#06B6D4", // Cyan
    "#E11D48", // Rose
    "#84CC16", // Lime
    "#6366F1", // Indigo
    "#14B8A6", // Teal
    "#D946EF", // Fuchsia
    "#F97316", // Orange
];

const SESSION_CODE_CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFile {
    pub id: String,
    pub name: String,
    pub path: String,
    #[serde(default)]
    pub content: String,
    #[serde(rename = "type")]
    pub file_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SelectionRange {
    pub start_line: usize,
    pub start_ch: usize,
    pub end_line: usize,
    pub end_ch: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CursorPosition {
    pub line: usize,
    pub ch: usize,
    #[serde(default)]
    pub selection: Option<SelectionRange>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParticipantPresence {
    pub uid: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub color: String,
    pub role: String,
    pub current_file_id: String,
    pub cursor: Option<CursorPosition>,
    pub is_typing: bool,
    pub last_active: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabChatMessage {
    pub id: String,
    pub uid: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    pub text: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CollabSessionData {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub project_name: String,
    pub owner_id: String,
    pub owner_name: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub files: Vec<ProjectFile>,
    pub roles: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow_offline_access: Option<bool>,
}

pub struct ConnectedClient {
    pub conn_id: Uuid,
    pub tx: mpsc::UnboundedSender<Message>,
    pub session_id: String,
    pub uid: String,
    pub name: String,
    pub avatar_url: Option<String>,
    pub color: String,
    pub role: String,
    pub current_file_id: String,
    pub cursor: Option<CursorPosition>,
    pub is_typing: bool,
    pub last_active: i64,
}

impl ConnectedClient {
    fn presence(&self) -> ParticipantPresence {
        ParticipantPresence {
            uid: self.uid.clone(),
            name: self.name.clone(),
            avatar_url: self.avatar_url.clone(),
            color: self.color.clone(),
            role: self.role.clone(),
            current_file_id: self.current_file_id.clone(),
            cursor: self.cursor.clone(),
            is_typing: self.is_typing,
            last_active: self.last_active,
        }
    }
}

pub struct ActiveSession {
    pub data: CollabSessionData,
    pub y_docs: HashMap<String, Doc>,
    pub clients: HashMap<Uuid, ConnectedClient>,
    pub chat_messages: Vec<CollabChatMessage>,
}

fn send_json(tx: &mpsc::UnboundedSender<Message>, val: &Value) {
    let _ = tx.send(Message::Text(val.to_string().into()));
}

fn broadcast_to_session(session: &ActiveSession, val: &Value, exclude_conn: Option<Uuid>) {
    let payload = val.to_string();
    for (cid, client) in &session.clients {
        if Some(*cid) != exclude_conn {
            let _ = client.tx.send(Message::Text(payload.clone().into()));
        }
    }
}

fn create_ydoc_with_content(content: &str) -> Doc {
    let doc = Doc::new();
    let text = doc.get_or_insert_text("code");
    if !content.is_empty() {
        let mut txn = doc.transact_mut();
        text.insert(&mut txn, 0, content);
    }
    doc
}

fn encode_ydoc_v1_base64(doc: &Doc) -> String {
    let txn = doc.transact();
    let update = txn.encode_state_as_update_v1(&StateVector::default());
    B64.encode(&update)
}

fn generate_session_id(state: &AppState) -> String {
    let mut rng = rand::thread_rng();
    loop {
        let code: String = (0..6)
            .map(|_| SESSION_CODE_CHARS[rng.gen_range(0..SESSION_CODE_CHARS.len())] as char)
            .collect();
        if !state.collab_sessions.contains_key(&code) {
            return code;
        }
    }
}

pub fn create_collab_session(
    state: &AppState,
    owner_id: String,
    owner_name: String,
    project_name: String,
    initial_files: Vec<ProjectFile>,
    project_id: Option<String>,
) -> CollabSessionData {
    let id = generate_session_id(state);
    let now = now_ms();

    let files = if initial_files.is_empty() {
        vec![ProjectFile {
            id: "main-file".to_string(),
            name: "main.epl".to_string(),
            path: "main.epl".to_string(),
            content: "// Welcome to Together Create!\nstarted?\n  create{type=world, background=skyblue}\n  create{type=player, x=100, y=100, color=red}\n  create{type=text_label, text=\"Together Create Multiplayer\", x=10, y=10, color=white}\nend".to_string(),
            file_type: "file".to_string(),
            parent_id: None,
            updated_at: Some(now),
        }]
    } else {
        initial_files
    };

    let mut roles = HashMap::new();
    roles.insert(owner_id.clone(), "owner".to_string());

    let session_data = CollabSessionData {
        id: id.clone(),
        project_id,
        project_name: if project_name.is_empty() {
            "Together Create Project".to_string()
        } else {
            project_name
        },
        owner_id,
        owner_name,
        created_at: now,
        updated_at: now,
        files: files.clone(),
        roles,
        allow_offline_access: Some(true),
    };

    let mut y_docs = HashMap::new();
    for f in &files {
        if f.file_type == "file" {
            y_docs.insert(f.id.clone(), create_ydoc_with_content(&f.content));
        }
    }

    let active = ActiveSession {
        data: session_data.clone(),
        y_docs,
        clients: HashMap::new(),
        chat_messages: Vec::new(),
    };

    state
        .collab_sessions
        .insert(id, Arc::new(RwLock::new(active)));

    session_data
}

// ==================== HTTP HANDLERS ====================

pub async fn handle_collab_create(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    let caller = match crate::auth::verify_caller(&state, &headers).await {
        Ok(c) => c,
        Err(err) => return err.into_response(),
    };

    let owner_id = caller.uid;

    let owner_name = body
        .get("ownerName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("User")
        .to_string();

    let project_name = body
        .get("projectName")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("Together Create Project")
        .to_string();

    let project_id = body
        .get("projectId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string);

    let mut files: Vec<ProjectFile> = body
        .get("files")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    if files.len() > 250 {
        files.truncate(250);
    }

    let session = create_collab_session(
        &state,
        owner_id,
        owner_name,
        project_name,
        files,
        project_id,
    );

    Json(json!({ "session": session })).into_response()
}

pub async fn handle_collab_get(
    State(state): State<Arc<AppState>>,
    AxumPath(session_id): AxumPath<String>,
) -> impl IntoResponse {
    let key = session_id.trim().to_uppercase();
    let Some(session_arc) = state.collab_sessions.get(&key).map(|e| e.clone()) else {
        return (
            StatusCode::NOT_FOUND,
            Json(json!({ "error": "Session not found" })),
        )
            .into_response();
    };

    let guard = session_arc.read().await;
    Json(json!({
        "id": guard.data.id,
        "projectName": guard.data.project_name,
        "ownerId": guard.data.owner_id,
        "ownerName": guard.data.owner_name,
        "createdAt": guard.data.created_at,
        "participantCount": guard.clients.len(),
        "fileCount": guard.data.files.len()
    }))
    .into_response()
}

// ==================== WEBSOCKET HANDLER ====================

pub async fn handle_collab_ws(
    State(state): State<Arc<AppState>>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let raw_token = query
        .get("token")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer ").or_else(|| v.strip_prefix("bearer ")))
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });

    let pre_verified_uid = match raw_token {
        Some(ref tok) => match crate::auth::verify_token_string(&state, tok).await {
            Ok(caller) => Some(caller.uid),
            Err((st, body)) => return (st, Json(body)).into_response(),
        },
        None => None,
    };

    ws.on_upgrade(move |socket| run_collab_socket(state, socket, pre_verified_uid))
}

async fn remove_client_from_session(
    state: &AppState,
    session_id: &str,
    conn_id: Uuid,
) {
    if let Some(session_arc) = state.collab_sessions.get(session_id).map(|e| e.clone()) {
        let mut guard = session_arc.write().await;
        if let Some(removed) = guard.clients.remove(&conn_id) {
            guard.data.updated_at = now_ms();
            broadcast_to_session(
                &guard,
                &json!({
                    "type": "participant:left",
                    "uid": removed.uid
                }),
                None,
            );
            tracing::info!("[Collab] User {} left session {}", removed.name, session_id);
        }
    }
}

async fn run_collab_socket(
    state: Arc<AppState>,
    socket: WebSocket,
    pre_verified_uid: Option<String>,
) {
    let (mut ws_sender, mut ws_receiver) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let conn_id = Uuid::new_v4();

    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if ws_sender.send(msg).await.is_err() {
                break;
            }
        }
        let _ = ws_sender.close().await;
    });

    let mut current_session_id: Option<String> = None;

    while let Some(incoming) = ws_receiver.next().await {
        let msg = match incoming {
            Ok(m) => m,
            Err(e) => {
                tracing::debug!("[Collab] Socket read error: {e}");
                break;
            }
        };

        let text = match msg {
            Message::Text(t) => t,
            Message::Binary(b) => match String::from_utf8(b.to_vec()) {
                Ok(s) => s.into(),
                Err(_) => continue,
            },
            Message::Ping(p) => {
                let _ = tx.send(Message::Pong(p));
                continue;
            }
            Message::Pong(_) => {
                if let Some(ref sid) = current_session_id {
                    if let Some(session_arc) = state.collab_sessions.get(sid).map(|e| e.clone()) {
                        let mut guard = session_arc.write().await;
                        if let Some(c) = guard.clients.get_mut(&conn_id) {
                            c.last_active = now_ms();
                        }
                    }
                }
                continue;
            }
            Message::Close(_) => break,
        };

        let Ok(parsed) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let msg_type = parsed.get("type").and_then(|v| v.as_str()).unwrap_or("");

        if msg_type == "ping" {
            send_json(&tx, &json!({ "type": "pong" }));
            if let Some(ref sid) = current_session_id {
                if let Some(session_arc) = state.collab_sessions.get(sid).map(|e| e.clone()) {
                    let mut guard = session_arc.write().await;
                    if let Some(c) = guard.clients.get_mut(&conn_id) {
                        c.last_active = now_ms();
                    }
                }
            }
            continue;
        }

        if msg_type == "join" {
            let sid = parsed
                .get("sessionId")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_uppercase();

            let Some(session_arc) = state.collab_sessions.get(&sid).map(|e| e.clone()) else {
                send_json(
                    &tx,
                    &json!({
                        "type": "session:error",
                        "error": format!("Session \"{sid}\" not found. Please verify code or create a new session."),
                        "code": "NOT_FOUND"
                    }),
                );
                continue;
            };

            let verified_uid = if let Some(ref puid) = pre_verified_uid {
                puid.clone()
            } else if let Some(tok) = parsed
                .get("token")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                match crate::auth::verify_token_string(&state, tok).await {
                    Ok(c) => c.uid,
                    Err(_) => {
                        send_json(
                            &tx,
                            &json!({ "type": "session:error", "error": "Authentication failed", "code": "UNAUTHORIZED" }),
                        );
                        continue;
                    }
                }
            } else {
                send_json(
                    &tx,
                    &json!({ "type": "session:error", "error": "Authentication token required to join session", "code": "UNAUTHORIZED" }),
                );
                continue;
            };

            let user_obj = parsed.get("user").and_then(|v| v.as_object());
            let uid = verified_uid;
            let name = user_obj
                .and_then(|u| u.get("name"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("Developer")
                .to_string();
            let avatar_url = user_obj
                .and_then(|u| u.get("avatarUrl"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);

            if let Some(prev_sid) = current_session_id.take() {
                if prev_sid != sid {
                    remove_client_from_session(&state, &prev_sid, conn_id).await;
                }
            }

            let mut guard = session_arc.write().await;
            let is_owner = guard.data.owner_id == uid;
            let role = if is_owner {
                "owner".to_string()
            } else {
                guard
                    .data
                    .roles
                    .get(&uid)
                    .cloned()
                    .unwrap_or_else(|| "editor".to_string())
            };
            guard.data.roles.insert(uid.clone(), role.clone());

            let duplicate_cids: Vec<Uuid> = guard
                .clients
                .iter()
                .filter(|(_, c)| c.uid == uid)
                .map(|(cid, _)| *cid)
                .collect();
            for dup_cid in duplicate_cids {
                if let Some(old_client) = guard.clients.remove(&dup_cid) {
                    let _ = old_client.tx.send(Message::Close(None));
                }
            }

            let color = COLORS[guard.clients.len() % COLORS.len()].to_string();
            let initial_file_id = guard
                .data
                .files
                .iter()
                .find(|f| f.file_type == "file")
                .or_else(|| guard.data.files.first())
                .map(|f| f.id.clone())
                .unwrap_or_default();

            let client = ConnectedClient {
                conn_id,
                tx: tx.clone(),
                session_id: sid.clone(),
                uid: uid.clone(),
                name: name.clone(),
                avatar_url,
                color: color.clone(),
                role: role.clone(),
                current_file_id: initial_file_id,
                cursor: None,
                is_typing: false,
                last_active: now_ms(),
            };
            let new_presence = client.presence();
            guard.clients.insert(conn_id, client);
            current_session_id = Some(sid.clone());

            let participants: Vec<ParticipantPresence> =
                guard.clients.values().map(ConnectedClient::presence).collect();

            send_json(
                &tx,
                &json!({
                    "type": "session:init",
                    "session": guard.data,
                    "yourRole": role,
                    "yourColor": color,
                    "participants": participants
                }),
            );

            for (file_id, doc) in &guard.y_docs {
                let b64_update = encode_ydoc_v1_base64(doc);
                send_json(
                    &tx,
                    &json!({
                        "type": "yjs:update",
                        "fileId": file_id,
                        "update": b64_update
                    }),
                );
            }

            broadcast_to_session(
                &guard,
                &json!({
                    "type": "participant:joined",
                    "participant": new_presence
                }),
                Some(conn_id),
            );

            tracing::info!("[Collab] User {} ({}) joined session {}", name, role, sid);
            continue;
        }

        let Some(ref sid) = current_session_id else {
            send_json(
                &tx,
                &json!({
                    "type": "session:error",
                    "error": "Not joined to any session"
                }),
            );
            continue;
        };

        let Some(session_arc) = state.collab_sessions.get(sid).map(|e| e.clone()) else {
            send_json(
                &tx,
                &json!({
                    "type": "session:error",
                    "error": "Session ended or not found"
                }),
            );
            current_session_id = None;
            continue;
        };

        if msg_type == "leave" {
            drop(session_arc);
            if let Some(old_sid) = current_session_id.take() {
                remove_client_from_session(&state, &old_sid, conn_id).await;
            }
            continue;
        }

        let mut close_session_now = false;
        {
            let mut guard = session_arc.write().await;
            let (client_uid, client_name, client_avatar, client_role) = match guard.clients.get_mut(&conn_id) {
                Some(c) => {
                    c.last_active = now_ms();
                    (
                        c.uid.clone(),
                        c.name.clone(),
                        c.avatar_url.clone(),
                        c.role.clone(),
                    )
                }
                None => continue,
            };

            match msg_type {
                "file:switch" => {
                    let file_id = parsed
                        .get("fileId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if let Some(c) = guard.clients.get_mut(&conn_id) {
                        c.current_file_id = file_id.clone();
                        c.cursor = None;
                        c.is_typing = false;
                    }
                    broadcast_to_session(
                        &guard,
                        &json!({
                            "type": "cursor:update",
                            "uid": client_uid,
                            "fileId": file_id,
                            "cursor": Value::Null,
                            "isTyping": false
                        }),
                        None,
                    );
                }
                "cursor" => {
                    let file_id = parsed
                        .get("fileId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let line = parsed.get("line").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let ch = parsed.get("ch").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
                    let is_typing = parsed
                        .get("isTyping")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let selection: Option<SelectionRange> = parsed
                        .get("selection")
                        .and_then(|v| serde_json::from_value(v.clone()).ok());
                    let cursor = CursorPosition {
                        line,
                        ch,
                        selection,
                    };
                    if let Some(c) = guard.clients.get_mut(&conn_id) {
                        c.current_file_id = file_id.clone();
                        c.cursor = Some(cursor.clone());
                        c.is_typing = is_typing;
                    }
                    broadcast_to_session(
                        &guard,
                        &json!({
                            "type": "cursor:update",
                            "uid": client_uid,
                            "fileId": file_id,
                            "cursor": cursor,
                            "isTyping": is_typing
                        }),
                        Some(conn_id),
                    );
                }
                "yjs:update" => {
                    if client_role == "viewer" {
                        send_json(
                            &tx,
                            &json!({
                                "type": "session:error",
                                "error": "Viewers do not have edit permission"
                            }),
                        );
                        continue;
                    }
                    let file_id = parsed
                        .get("fileId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let update_b64 = parsed
                        .get("update")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if file_id.is_empty() || update_b64.is_empty() || update_b64.len() > 2_000_000 {
                        continue;
                    }
                    if !guard
                        .data
                        .files
                        .iter()
                        .any(|f| f.id == file_id && f.file_type == "file")
                    {
                        continue;
                    }

                    if let Ok(bytes) = B64.decode(update_b64.as_bytes()) {
                        if let Ok(update) = Update::decode_v1(&bytes) {
                            let doc = guard
                                .y_docs
                                .entry(file_id.clone())
                                .or_insert_with(Doc::new);
                            let _ = doc.get_or_insert_text("code");
                            {
                                let mut txn = doc.transact_mut();
                                let _ = txn.apply_update(update);
                            }
                            let updated_text = {
                                let txn = doc.transact();
                                let text = doc.get_or_insert_text("code");
                                text.get_string(&txn)
                            };
                            let now = now_ms();
                            if let Some(file) = guard.data.files.iter_mut().find(|f| f.id == file_id)
                            {
                                file.content = updated_text;
                                file.updated_at = Some(now);
                            }
                            guard.data.updated_at = now;

                            broadcast_to_session(
                                &guard,
                                &json!({
                                    "type": "yjs:update",
                                    "fileId": file_id,
                                    "update": update_b64
                                }),
                                Some(conn_id),
                            );
                        }
                    }
                }
                "yjs:sync-step-1" => {
                    let file_id = parsed
                        .get("fileId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let sv_b64 = parsed
                        .get("stateVector")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if let (Some(doc), Ok(sv_bytes)) =
                        (guard.y_docs.get(&file_id), B64.decode(sv_b64.as_bytes()))
                    {
                        if let Ok(sv) = StateVector::decode_v1(&sv_bytes) {
                            let txn = doc.transact();
                            let diff = txn.encode_state_as_update_v1(&sv);
                            send_json(
                                &tx,
                                &json!({
                                    "type": "yjs:sync-step-2",
                                    "fileId": file_id,
                                    "update": B64.encode(&diff)
                                }),
                            );
                        }
                    }
                }
                "file:create" => {
                    if client_role == "viewer" {
                        send_json(
                            &tx,
                            &json!({ "type": "session:error", "error": "Viewers cannot create files" }),
                        );
                        continue;
                    }
                    if let Some(new_file) = parsed
                        .get("file")
                        .and_then(|v| serde_json::from_value::<ProjectFile>(v.clone()).ok())
                    {
                        guard.data.files.retain(|f| f.id != new_file.id);
                        if new_file.file_type == "file" {
                            guard.y_docs.insert(
                                new_file.id.clone(),
                                create_ydoc_with_content(&new_file.content),
                            );
                        }
                        guard.data.files.push(new_file.clone());
                        guard.data.updated_at = now_ms();

                        broadcast_to_session(
                            &guard,
                            &json!({
                                "type": "file:created",
                                "file": new_file
                            }),
                            None,
                        );
                    }
                }
                "file:delete" => {
                    if client_role == "viewer" {
                        send_json(
                            &tx,
                            &json!({ "type": "session:error", "error": "Viewers cannot delete files" }),
                        );
                        continue;
                    }
                    let file_id = parsed
                        .get("fileId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if !file_id.is_empty() {
                        let mut to_remove: HashSet<String> = [file_id.clone()].into_iter().collect();
                        loop {
                            let before = to_remove.len();
                            for f in &guard.data.files {
                                if let Some(pid) = &f.parent_id {
                                    if to_remove.contains(pid) {
                                        to_remove.insert(f.id.clone());
                                    }
                                }
                            }
                            if to_remove.len() == before {
                                break;
                            }
                        }
                        guard.data.files.retain(|f| !to_remove.contains(&f.id));
                        for rid in &to_remove {
                            guard.y_docs.remove(rid);
                        }
                        guard.data.updated_at = now_ms();

                        broadcast_to_session(
                            &guard,
                            &json!({
                                "type": "file:deleted",
                                "fileId": file_id,
                                "removedIds": to_remove
                            }),
                            None,
                        );
                    }
                }
                "file:rename" => {
                    if client_role == "viewer" {
                        send_json(
                            &tx,
                            &json!({ "type": "session:error", "error": "Viewers cannot rename files" }),
                        );
                        continue;
                    }
                    let file_id = parsed
                        .get("fileId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let new_name = parsed
                        .get("newName")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    if new_name.is_empty()
                        || new_name == "."
                        || new_name == ".."
                        || new_name.contains(['/', '\\', '\0'])
                    {
                        continue;
                    }
                    let mut renamed = false;
                    let now = now_ms();
                    let mut folder_rename_paths: Option<(String, String)> = None;
                    if let Some(file) = guard.data.files.iter_mut().find(|f| f.id == file_id) {
                        let old_path = file.path.clone();
                        let new_path = match old_path.rsplit_once('/') {
                            Some((dir, _)) if !dir.is_empty() => format!("{dir}/{new_name}"),
                            _ => new_name.clone(),
                        };
                        if file.file_type == "folder" && old_path != new_path {
                            folder_rename_paths = Some((format!("{old_path}/"), format!("{new_path}/")));
                        }
                        file.name = new_name.clone();
                        file.path = new_path;
                        file.updated_at = Some(now);
                        renamed = true;
                    }
                    if let Some((old_prefix, new_prefix)) = folder_rename_paths {
                        for f in &mut guard.data.files {
                            if let Some(rest) = f.path.strip_prefix(&old_prefix) {
                                f.path = format!("{new_prefix}{rest}");
                            }
                        }
                    }
                    if renamed {
                        guard.data.updated_at = now;
                        broadcast_to_session(
                            &guard,
                            &json!({
                                "type": "file:renamed",
                                "fileId": file_id,
                                "newName": new_name
                            }),
                            None,
                        );
                    }
                }
                "file:move" => {
                    if client_role == "viewer" {
                        send_json(
                            &tx,
                            &json!({ "type": "session:error", "error": "Viewers cannot move files" }),
                        );
                        continue;
                    }
                    let file_id = parsed
                        .get("fileId")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let new_parent_id = parsed
                        .get("newParentId")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string);
                    let mut moved = false;
                    let now = now_ms();
                    if let Some(file) = guard.data.files.iter_mut().find(|f| f.id == file_id) {
                        file.parent_id = new_parent_id.clone();
                        file.updated_at = Some(now);
                        moved = true;
                    }
                    if moved {
                        guard.data.updated_at = now;
                        broadcast_to_session(
                            &guard,
                            &json!({
                                "type": "file:moved",
                                "fileId": file_id,
                                "newParentId": new_parent_id
                            }),
                            None,
                        );
                    }
                }
                "role:update" => {
                    if client_role != "owner" {
                        send_json(
                            &tx,
                            &json!({ "type": "session:error", "error": "Only the session owner can change roles" }),
                        );
                        continue;
                    }
                    let target_uid = parsed
                        .get("targetUid")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let new_role = parsed
                        .get("newRole")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if target_uid.is_empty()
                        || !matches!(new_role.as_str(), "owner" | "editor" | "viewer")
                    {
                        continue;
                    }
                    guard.data.roles.insert(target_uid.clone(), new_role.clone());
                    for c in guard.clients.values_mut() {
                        if c.uid == target_uid {
                            c.role = new_role.clone();
                        }
                    }
                    broadcast_to_session(
                        &guard,
                        &json!({
                            "type": "role:updated",
                            "uid": target_uid,
                            "newRole": new_role
                        }),
                        None,
                    );
                }
                "chat:message" => {
                    let chat_text = parsed
                        .get("text")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    if chat_text.is_empty() {
                        continue;
                    }
                    let now = now_ms();
                    let suffix: String = {
                        const CH: &[u8] = b"abcdefghijklmnopqrstuvwxyz0123456789";
                        let mut rng = rand::thread_rng();
                        (0..5)
                            .map(|_| CH[rng.gen_range(0..CH.len())] as char)
                            .collect()
                    };
                    let chat_msg = CollabChatMessage {
                        id: format!("msg_{now}_{suffix}"),
                        uid: client_uid,
                        name: client_name,
                        avatar_url: client_avatar,
                        text: chat_text,
                        timestamp: now,
                    };
                    guard.chat_messages.push(chat_msg.clone());
                    if guard.chat_messages.len() > 100 {
                        let excess = guard.chat_messages.len() - 100;
                        guard.chat_messages.drain(0..excess);
                    }
                    broadcast_to_session(
                        &guard,
                        &json!({
                            "type": "chat:broadcast",
                            "message": chat_msg
                        }),
                        None,
                    );
                }
                "session:save" => {
                    let now = now_ms();
                    guard.data.updated_at = now;
                    broadcast_to_session(
                        &guard,
                        &json!({
                            "type": "session:saved",
                            "timestamp": now
                        }),
                        None,
                    );
                }
                "session:close" => {
                    if client_role != "owner" {
                        send_json(
                            &tx,
                            &json!({ "type": "session:error", "error": "Only owner can close session" }),
                        );
                        continue;
                    }
                    broadcast_to_session(
                        &guard,
                        &json!({
                            "type": "session:closed",
                            "reason": "Session ended by owner"
                        }),
                        None,
                    );
                    for c in guard.clients.values() {
                        let _ = c.tx.send(Message::Close(None));
                    }
                    guard.clients.clear();
                    close_session_now = true;
                }
                _ => {}
            }
        }

        if close_session_now {
            if let Some(sid) = current_session_id.take() {
                state.collab_sessions.remove(&sid);
            }
            break;
        }
    }

    if let Some(sid) = current_session_id {
        remove_client_from_session(&state, &sid, conn_id).await;
    }

    drop(tx);
    let _ = writer_task.await;
}

pub fn spawn_collab_heartbeat(state: Arc<AppState>) {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        loop {
            interval.tick().await;
            let now = now_ms();
            let session_ids: Vec<String> =
                state.collab_sessions.iter().map(|e| e.key().clone()).collect();
            for sid in session_ids {
                let mut should_remove = false;
                if let Some(session_arc) = state.collab_sessions.get(&sid).map(|e| e.clone()) {
                    let mut guard = session_arc.write().await;
                    let dead_cids: Vec<Uuid> = guard
                        .clients
                        .iter()
                        .filter(|(_, c)| c.tx.is_closed())
                        .map(|(cid, _)| *cid)
                        .collect();
                    for cid in dead_cids {
                        if let Some(removed) = guard.clients.remove(&cid) {
                            guard.data.updated_at = now;
                            broadcast_to_session(
                                &guard,
                                &json!({ "type": "participant:left", "uid": removed.uid }),
                                None,
                            );
                        }
                    }
                    for c in guard.clients.values() {
                        if now - c.last_active > 90_000 {
                            let _ = c.tx.send(Message::Ping(Bytes::new()));
                        }
                    }
                    if guard.clients.is_empty() && now - guard.data.updated_at > 1_800_000 {
                        should_remove = true;
                    }
                }
                if should_remove {
                    state.collab_sessions.remove(&sid);
                }
            }
        }
    });
}
