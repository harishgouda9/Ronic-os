//! Real messaging gateway connection manager.
//!
//! Each channel connects to its platform's live API:
//! - Telegram: Bot API long-polling (getMe → getUpdates loop)
//! - Discord: Gateway WebSocket (IDENTIFY → event stream)
//! - Slack: Socket Mode WebSocket (apps.connections.open → event stream)
//! - WhatsApp: a real linked-device QR. The phone scans it from WhatsApp →
//!   Linked devices → Link a device. A Cloud API token does not open a chat.
//!   Replies go back through that linked device.
//! Telegram, Discord, and Slack use their bot tokens. Connected is set only
//! after Telegram getMe, Discord READY or RESUMED, Slack hello, or a WhatsApp link.
//!
//! Credentials are validated against the live platform API before a connection
//! is marked "connected". The frontend polls `gateway_connection_status` for
//! real-time state.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[path = "whatsapp_link.rs"]
mod whatsapp_link;

// ─────────────────────────────────────────────────────────────
// Public types exposed to the frontend
// ─────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayConnectionInfo {
    pub channel_id: String,
    pub state: GatewayState,
    pub platform_user: Option<String>,   // e.g. "@ronicos_bot" for Telegram
    pub platform_user_id: Option<String>, // numeric ID
    pub error: Option<String>,
    pub connected_at_ms: Option<u64>,
    pub messages_received: u64,
    pub messages_sent: u64,
    /// QR code data (base64 PNG) for channels that pair via QR.
    pub qr_png_base64: Option<String>,
    /// Deep-link URI encoded in the QR.
    pub qr_uri: Option<String>,
    /// Allowlisted owner captured for this channel. Empty until one is set.
    #[serde(default)]
    pub owner_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum GatewayState {
    Disconnected,
    Validating,
    Connecting,
    AwaitingQrScan,
    Connected,
    Error,
}

impl std::fmt::Display for GatewayState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Disconnected => write!(f, "disconnected"),
            Self::Validating => write!(f, "validating"),
            Self::Connecting => write!(f, "connecting"),
            Self::AwaitingQrScan => write!(f, "awaiting_qr_scan"),
            Self::Connected => write!(f, "connected"),
            Self::Error => write!(f, "error"),
        }
    }
}

/// Incoming message from any connected channel, normalized for routing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IncomingGatewayMessage {
    pub channel_id: String,
    pub sender_id: String,
    pub sender_display: String,
    pub text: String,
    pub chat_id: String,
    pub timestamp_ms: u64,
    /// Platform-specific message ID for threading/replies.
    pub platform_message_id: Option<String>,
}

// ─────────────────────────────────────────────────────────────
// Global connection registry
// ─────────────────────────────────────────────────────────────

/// Holds all active gateway connections. Managed as Tauri state.
pub struct GatewayManager {
    pub connections: Mutex<HashMap<String, GatewayConnectionInfo>>,
    pub cancel_flags: Mutex<HashMap<String, Arc<AtomicBool>>>,
    /// Validated tokens stored server-side after connect — never sent to frontend.
    pub tokens: Mutex<HashMap<String, String>>,
    /// Per-channel atomic message counters to avoid per-message mutex contention.
    pub msg_counters: Mutex<HashMap<String, Arc<AtomicU64>>>,
    /// Incoming messages that the frontend hasn't consumed yet.
    pub inbox: Mutex<Vec<IncomingGatewayMessage>>,
    /// App handle for emitting events to the frontend.
    pub app_handle: Mutex<Option<tauri::AppHandle>>,
    /// Allowlisted owner id captured when a channel connects.
    owners: Mutex<HashMap<String, String>>,
    /// Bumps when a WhatsApp link session is replaced, so a stale QR is ignored.
    whatsapp_generation: AtomicU64,
    /// Live WhatsApp linked-device session. Dropping it stops the client.
    whatsapp_session: Mutex<Option<whatsapp_link::Session>>,
    /// One restore per process, so a saved token does not start two listeners.
    restore_started: AtomicBool,
}

impl GatewayManager {
    pub fn new() -> Self {
        Self {
            connections: Mutex::new(HashMap::new()),
            cancel_flags: Mutex::new(HashMap::new()),
            tokens: Mutex::new(HashMap::new()),
            msg_counters: Mutex::new(HashMap::new()),
            inbox: Mutex::new(Vec::new()),
            app_handle: Mutex::new(None),
            owners: Mutex::new(HashMap::new()),
            whatsapp_generation: AtomicU64::new(0),
            whatsapp_session: Mutex::new(None),
            restore_started: AtomicBool::new(false),
        }
    }

    pub fn remember_owner(&self, channel_id: &str, owner_id: &str) {
        let mut owners = self.owners.lock().unwrap_or_else(|error| error.into_inner());
        owners.insert(channel_id.to_string(), owner_id.trim().to_string());
    }

    /// Saves the first owner. A later, different id does not replace it.
    pub fn remember_owner_if_unset(&self, channel_id: &str, owner_id: &str) -> Result<String, String> {
        let owner = owner_id.trim();
        if owner.is_empty() {
            return Err("Owner id is empty.".into());
        }
        let existing = self.stored_owner(channel_id);
        if !existing.trim().is_empty() && existing.trim() != owner {
            return Ok(existing);
        }
        self.remember_owner(channel_id, owner);
        Ok(owner.to_string())
    }

    pub fn stored_owner(&self, channel_id: &str) -> String {
        let owners = self.owners.lock().unwrap_or_else(|error| error.into_inner());
        owners.get(channel_id).cloned().unwrap_or_default()
    }

    pub fn is_connected(&self, channel_id: &str) -> bool {
        let conns = self.lock_connections();
        conns.get(channel_id).map(|info| info.state == GatewayState::Connected).unwrap_or(false)
    }

    /// Lock helper that recovers from mutex poisoning instead of panicking.
    fn lock_connections(&self) -> std::sync::MutexGuard<'_, HashMap<String, GatewayConnectionInfo>> {
        self.connections.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_tokens(&self) -> std::sync::MutexGuard<'_, HashMap<String, String>> {
        self.tokens.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_cancel_flags(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<AtomicBool>>> {
        self.cancel_flags.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_msg_counters(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<AtomicU64>>> {
        self.msg_counters.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_inbox(&self) -> std::sync::MutexGuard<'_, Vec<IncomingGatewayMessage>> {
        self.inbox.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_app_handle(&self) -> std::sync::MutexGuard<'_, Option<tauri::AppHandle>> {
        self.app_handle.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn set_state(&self, channel_id: &str, state: GatewayState, error: Option<String>) {
        let mut conns = self.lock_connections();
        let entry = conns.entry(channel_id.to_string()).or_insert_with(|| blank_connection(channel_id));
        entry.state = state;
        entry.error = error;
    }

    fn set_platform_user(&self, channel_id: &str, user: Option<String>, user_id: Option<String>) {
        let mut conns = self.lock_connections();
        if let Some(entry) = conns.get_mut(channel_id) {
            entry.platform_user = user;
            entry.platform_user_id = user_id;
        }
    }

    fn set_qr(&self, channel_id: &str, png_base64: Option<String>, uri: Option<String>) {
        let mut conns = self.lock_connections();
        let entry = conns.entry(channel_id.to_string()).or_insert_with(|| blank_connection(channel_id));
        entry.qr_png_base64 = png_base64;
        entry.qr_uri = uri;
    }

    fn mark_connected(&self, channel_id: &str) {
        let mut conns = self.lock_connections();
        let entry = conns.entry(channel_id.to_string()).or_insert_with(|| blank_connection(channel_id));
        entry.state = GatewayState::Connected;
        entry.connected_at_ms = Some(now_ms());
        entry.error = None;
    }

    fn export_public(&self, channel_id: &str) -> GatewayConnectionInfo {
        let info = self.lock_connections().get(channel_id).cloned();
        let mut info = info.unwrap_or_else(|| blank_connection(channel_id));
        info.owner_id = self.stored_owner(channel_id);
        info
    }

    /// A confirm page never connects a channel. WhatsApp links from the phone.
    pub fn complete_pairing(&self, channel_id: &str, _code: &str) -> Result<(), String> {
        Err(scan_pairing_refused(channel_id))
    }

    fn store_token(&self, channel_id: &str, token: &str) {
        let mut tokens = self.lock_tokens();
        tokens.insert(channel_id.to_string(), token.to_string());
    }

    fn get_token(&self, channel_id: &str) -> Option<String> {
        let tokens = self.lock_tokens();
        tokens.get(channel_id).cloned()
    }

    fn remove_token(&self, channel_id: &str) {
        let mut tokens = self.lock_tokens();
        tokens.remove(channel_id);
    }

    fn msg_counter(&self, channel_id: &str) -> Arc<AtomicU64> {
        let mut counters = self.lock_msg_counters();
        counters
            .entry(channel_id.to_string())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone()
    }

    fn sync_msg_counter(&self, channel_id: &str) {
        let counter = self.msg_counter(channel_id);
        let count = counter.load(Ordering::Relaxed);
        let mut conns = self.lock_connections();
        if let Some(entry) = conns.get_mut(channel_id) {
            entry.messages_received = count;
        }
    }

    fn push_inbox(&self, msg: IncomingGatewayMessage) {
        let mut inbox = self.lock_inbox();
        inbox.push(msg);
        // Cap at 500 unprocessed messages
        if inbox.len() > 500 {
            let excess = inbox.len() - 500;
            inbox.drain(..excess);
        }
    }

    fn cancel_flag(&self, channel_id: &str) -> Arc<AtomicBool> {
        let mut flags = self.lock_cancel_flags();
        flags
            .entry(channel_id.to_string())
            .or_insert_with(|| Arc::new(AtomicBool::new(false)))
            .clone()
    }

    fn signal_cancel(&self, channel_id: &str) {
        let flags = self.lock_cancel_flags();
        if let Some(flag) = flags.get(channel_id) {
            flag.store(true, Ordering::Relaxed);
        }
    }

    /// Stop the poller that holds the previous flag, then install a fresh one.
    /// Clearing the same AtomicBool let the old long-poll keep running.
    fn clear_cancel(&self, channel_id: &str) {
        let mut flags = self.lock_cancel_flags();
        if let Some(flag) = flags.get(channel_id) {
            flag.store(true, Ordering::Relaxed);
        }
        flags.insert(channel_id.to_string(), Arc::new(AtomicBool::new(false)));
    }

    fn owns_poll(&self, channel_id: &str, cancel: &Arc<AtomicBool>) -> bool {
        self.lock_cancel_flags()
            .get(channel_id)
            .is_some_and(|flag| Arc::ptr_eq(flag, cancel))
    }

    fn emit_status(&self, channel_id: &str) {
        let conns = self.lock_connections();
        if let Some(info) = conns.get(channel_id) {
            // Sync the atomic counter into the struct before emitting
            let mut info = info.clone();
            let counter = self.msg_counter(channel_id);
            info.messages_received = counter.load(Ordering::Relaxed);
            info.owner_id = self.stored_owner(channel_id);
            // Skip QR payload in emitted events — it's large and only needed for the QR panel
            info.qr_png_base64 = None;
            if let Some(handle) = self.lock_app_handle().as_ref() {
                use tauri::Emitter;
                let _ = handle.emit("gateway-connection-changed", info);
            }
        }
    }
}

fn blank_connection(channel_id: &str) -> GatewayConnectionInfo {
    GatewayConnectionInfo {
        channel_id: channel_id.to_string(),
        state: GatewayState::Disconnected,
        platform_user: None,
        platform_user_id: None,
        error: None,
        connected_at_ms: None,
        messages_received: 0,
        messages_sent: 0,
        qr_png_base64: None,
        qr_uri: None,
        owner_id: String::new(),
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn scan_pairing_refused(channel_id: &str) -> String {
    if channel_id == "whatsapp" {
        "WhatsApp links from the phone: WhatsApp, then Linked devices, then Link a device.".into()
    } else {
        "A confirm page does not connect a channel. Connect Telegram, Discord, or Slack with a bot token, or scan WhatsApp from Linked devices.".into()
    }
}

/// Sanitize a reqwest error to remove any URL that might contain a bot token.
/// reqwest::Error's Display impl includes the request URL for many error kinds,
/// which would leak the token embedded in Telegram URLs.
fn sanitize_reqwest_error(e: &reqwest::Error) -> String {
    if e.is_connect() {
        "connection failed".to_string()
    } else if e.is_timeout() {
        "request timed out".to_string()
    } else if e.is_decode() {
        "failed to decode response".to_string()
    } else if e.is_request() {
        "request error".to_string()
    } else if e.is_redirect() {
        "redirect error".to_string()
    } else if e.is_status() {
        format!("HTTP {}", e.status().map(|s| s.as_u16()).unwrap_or(0))
    } else {
        "unknown network error".to_string()
    }
}

/// Sanitize an HTTP error body to remove potential token leakage and limit size.
fn sanitize_error_body(body: &str, max_len: usize) -> String {
    // Remove anything that looks like a bot token
    let token_patterns = [
        // Telegram: digits:alphanumeric
        regex::Regex::new(r"\d{8,10}:[A-Za-z0-9_-]{35}").unwrap(),
        // Discord: starts with MT, 3 parts
        regex::Regex::new(r"MT[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{6}\.[A-Za-z0-9_-]{20,}").unwrap(),
        // Slack: xoxb-, xapp-
        regex::Regex::new(r"xox[baprs]-[A-Za-z0-9-]{10,}").unwrap(),
        regex::Regex::new(r"xapp-[A-Za-z0-9-]{10,}").unwrap(),
    ];
    let mut sanitized = body.to_string();
    for pattern in &token_patterns {
        sanitized = pattern.replace_all(&sanitized, "[REDACTED]").to_string();
    }
    if sanitized.len() > max_len {
        sanitized.truncate(max_len);
        sanitized.push_str("…");
    }
    sanitized
}

// ─────────────────────────────────────────────────────────────
// Saved credentials — vault, not the React session
// ─────────────────────────────────────────────────────────────

const GATEWAY_CRED_KEY: &str = "gateway.credentials.v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct GatewayCredentialRecord {
    #[serde(default)]
    token: String,
    #[serde(default)]
    owner_id: String,
    #[serde(default)]
    extras: Vec<GatewayCredentialExtra>,
    #[serde(default)]
    reconnect: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct GatewayCredentialExtra {
    #[serde(default)]
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    value: String,
}

fn valid_channel_id(channel_id: &str) -> bool {
    let channel_id = channel_id.trim();
    !channel_id.is_empty()
        && channel_id.len() <= 32
        && channel_id.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
}

fn clean_extra(extra: GatewayCredentialExtra) -> Option<GatewayCredentialExtra> {
    let label = extra.label.trim();
    let value = extra.value.trim();
    if label.is_empty() || value.is_empty() || label.len() > 80 || value.len() > 4_000 {
        return None;
    }
    let id = if extra.id.trim().is_empty() { format!("extra_{label}") } else { extra.id.trim().to_string() };
    Some(GatewayCredentialExtra { id, label: label.to_string(), value: value.to_string() })
}

fn parse_gateway_credentials(raw: &str) -> std::collections::BTreeMap<String, GatewayCredentialRecord> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn upsert_gateway_credential(
    mut file: std::collections::BTreeMap<String, GatewayCredentialRecord>,
    channel_id: &str,
    token: &str,
    owner_id: &str,
    extras: Vec<GatewayCredentialExtra>,
    reconnect: Option<bool>,
) -> Result<std::collections::BTreeMap<String, GatewayCredentialRecord>, String> {
    if !valid_channel_id(channel_id) {
        return Err("Unknown channel.".into());
    }
    let channel_id = channel_id.trim();
    let token = token.trim();
    let owner_id = owner_id.trim();
    if token.len() > 4_000 || owner_id.len() > 200 {
        return Err("That credential is too long to save.".into());
    }
    let extras: Vec<GatewayCredentialExtra> = extras.into_iter().filter_map(clean_extra).take(8).collect();
    let previous = file.get(channel_id).map(|row| row.reconnect).unwrap_or(false);
    let reconnect = reconnect.unwrap_or(previous);
    if token.is_empty() && owner_id.is_empty() && extras.is_empty() && !(channel_id == "whatsapp" && reconnect) {
        file.remove(channel_id);
        return Ok(file);
    }
    file.insert(
        channel_id.to_string(),
        GatewayCredentialRecord {
            token: token.to_string(),
            owner_id: owner_id.to_string(),
            extras,
            reconnect,
        },
    );
    Ok(file)
}

fn vault_is_locked(app: &crate::AppState) -> bool {
    let has_pass = {
        let conn = crate::commands::guard(app);
        crate::db::kv_get(&conn, "vault_verifier").ok().flatten().is_some()
    };
    if !has_pass {
        return false;
    }
    app.vault_key.lock().unwrap_or_else(|error| error.into_inner()).is_none()
}

fn load_gateway_file(app: &crate::AppState) -> Result<std::collections::BTreeMap<String, GatewayCredentialRecord>, String> {
    if vault_is_locked(app) {
        return Err("Unlock the vault before loading gateway credentials.".into());
    }
    let secrets = app.secrets.lock().unwrap_or_else(|error| error.into_inner());
    let raw = secrets.get(GATEWAY_CRED_KEY).cloned().unwrap_or_else(|| "{}".into());
    Ok(parse_gateway_credentials(&raw))
}

fn store_gateway_file(app: &crate::AppState, file: &std::collections::BTreeMap<String, GatewayCredentialRecord>) -> Result<(), String> {
    if vault_is_locked(app) {
        return Err("Unlock the vault before saving gateway credentials.".into());
    }
    let json = serde_json::to_string(file).map_err(|error| error.to_string())?;
    if json.len() > 48_000 {
        return Err("Gateway credentials are too large to save.".into());
    }
    let conn = crate::commands::guard(app);
    let key_guard = app.vault_key.lock().unwrap_or_else(|error| error.into_inner());
    let mut secrets = app.secrets.lock().unwrap_or_else(|error| error.into_inner());
    if json == "{}" {
        secrets.remove(GATEWAY_CRED_KEY);
    } else {
        secrets.insert(GATEWAY_CRED_KEY.to_string(), json);
    }
    crate::vault::persist(&app.home, &conn, key_guard.as_ref(), &secrets).map_err(|error| error.to_string())
}

// ─────────────────────────────────────────────────────────────
// Tauri commands — frontend calls these
// ─────────────────────────────────────────────────────────────

/// Connect a messaging channel with real credential validation.
/// Validates the token against the platform API, then starts a background
/// listener for incoming messages.
#[tauri::command]
pub async fn gateway_connect(
    channel_id: String,
    token: String,
    owner_id: String,
    state: tauri::State<'_, Arc<GatewayManager>>,
) -> Result<GatewayConnectionInfo, String> {
    let mgr = state.inner().clone();
    let owner_mgr = mgr.clone();
    let channel_key = channel_id.clone();
    let owner_key = owner_id.trim().to_string();
    mgr.clear_cancel(&channel_id);
    mgr.set_state(&channel_id, GatewayState::Validating, None);
    mgr.emit_status(&channel_id);

    let result = match channel_id.as_str() {
        "telegram" => connect_telegram(mgr, channel_id, token, owner_id).await,
        "discord" => connect_discord(mgr, channel_id, token, owner_id).await,
        "slack" => connect_slack(mgr, channel_id, token, owner_id).await,
        "whatsapp" => connect_whatsapp(mgr, channel_id, token, owner_id).await,
        other => {
            let info = GatewayConnectionInfo {
                channel_id: other.to_string(),
                state: GatewayState::Error,
                platform_user: None,
                platform_user_id: None,
                error: Some(format!("Channel '{other}' is not yet implemented. Currently supported: telegram, discord, slack, whatsapp.")),
                connected_at_ms: None,
                messages_received: 0,
                messages_sent: 0,
                qr_png_base64: None,
                qr_uri: None,
                owner_id: String::new(),
            };
            mgr.set_state(other, GatewayState::Error, info.error.clone());
            mgr.emit_status(other);
            Err(info.error.unwrap())
        }
    };
    match result {
        Ok(mut info) => {
            // An empty owner must not wipe a sender adopted after the last connect.
            if !owner_key.is_empty() {
                owner_mgr.remember_owner(&channel_key, &owner_key);
            }
            info.owner_id = owner_mgr.stored_owner(&channel_key);
            Ok(info)
        }
        Err(error) => Err(error),
    }
}

/// WhatsApp returns a linked-device QR. Any other channel connects with a bot token.
#[tauri::command]
pub async fn gateway_pairing_qr(
    channel_id: String,
    force: Option<bool>,
    state: tauri::State<'_, Arc<GatewayManager>>,
) -> Result<GatewayConnectionInfo, String> {
    let mgr = state.inner().clone();
    if channel_id == "whatsapp" {
        return whatsapp_link::begin(&mgr, force.unwrap_or(false)).await;
    }
    begin_scan_pairing(&mgr, &channel_id, force.unwrap_or(false))
}

/// Remember the first person who messaged a connected bot. Does not replace an owner.
#[tauri::command]
pub async fn gateway_remember_owner(
    channel_id: String,
    owner_id: String,
    state: tauri::State<'_, Arc<GatewayManager>>,
) -> Result<String, String> {
    state.remember_owner_if_unset(&channel_id, &owner_id)
}

/// Disconnect a channel, stopping its background listener and removing the stored token.
/// The saved credential stays. The next launch does not connect it again.
#[tauri::command]
pub async fn gateway_disconnect(
    channel_id: String,
    state: tauri::State<'_, Arc<GatewayManager>>,
    app: tauri::State<'_, crate::AppState>,
) -> Result<String, String> {
    let mgr = state.inner();
    if channel_id == "whatsapp" {
        whatsapp_link::stop(mgr);
    }
    mgr.signal_cancel(&channel_id);
    mgr.remove_token(&channel_id);
    mgr.set_state(&channel_id, GatewayState::Disconnected, None);
    mgr.set_platform_user(&channel_id, None, None);
    mgr.set_qr(&channel_id, None, None);
    mgr.emit_status(&channel_id);
    // The disconnect only counts once the saved reconnect flag is cleared on disk.
    // Otherwise a locked vault or a write failure would reconnect on the next launch.
    let mut file = load_gateway_file(app.inner())?;
    if let Some(record) = file.get_mut(channel_id.trim()) {
        record.reconnect = false;
        store_gateway_file(app.inner(), &file)?;
    }
    Ok(format!("Disconnected {channel_id}"))
}

/// Saves one channel's token, owner, and extra fields in the vault.
#[tauri::command]
pub async fn gateway_save_credentials(
    channel_id: String,
    token: String,
    owner_id: String,
    extras: Option<Vec<GatewayCredentialExtra>>,
    reconnect: Option<bool>,
    app: tauri::State<'_, crate::AppState>,
) -> Result<String, String> {
    let file = load_gateway_file(app.inner())?;
    let file = upsert_gateway_credential(file, &channel_id, &token, &owner_id, extras.unwrap_or_default(), reconnect)?;
    store_gateway_file(app.inner(), &file)?;
    Ok("Credentials saved on this computer.".into())
}

/// Returns saved gateway credentials so the form can be filled after a restart.
#[tauri::command]
pub async fn gateway_load_credentials(
    app: tauri::State<'_, crate::AppState>,
) -> Result<std::collections::BTreeMap<String, GatewayCredentialRecord>, String> {
    load_gateway_file(app.inner())
}

/// Connects channels that were connected last time, using the saved vault tokens.
#[tauri::command]
pub async fn gateway_restore_saved(
    app: tauri::State<'_, crate::AppState>,
    state: tauri::State<'_, Arc<GatewayManager>>,
) -> Result<Vec<String>, String> {
    let file = load_gateway_file(app.inner())?;
    let mgr = state.inner().clone();
    if mgr.restore_started.swap(true, Ordering::AcqRel) {
        return Ok(Vec::new());
    }
    let mut started = Vec::new();
    for (channel_id, record) in file {
        if !record.reconnect || mgr.is_connected(&channel_id) {
            continue;
        }
        if !record.owner_id.trim().is_empty() {
            let _ = mgr.remember_owner_if_unset(&channel_id, &record.owner_id);
        }
        let token = record.token.trim().to_string();
        match channel_id.as_str() {
            "telegram" | "discord" | "slack" if !token.is_empty() => {
                let listener = mgr.clone();
                let id = channel_id.clone();
                let secret = token;
                mgr.clear_cancel(&id);
                tokio::spawn(async move {
                    let result = if id == "telegram" {
                        connect_telegram(listener, id, secret, String::new()).await
                    } else if id == "discord" {
                        connect_discord(listener, id, secret, String::new()).await
                    } else {
                        connect_slack(listener, id, secret, String::new()).await
                    };
                    let _ = result;
                });
                started.push(channel_id);
            }
            "whatsapp" if !whatsapp_token_is_pairing(&token) => {
                let listener = mgr.clone();
                let secret = token.clone();
                tokio::spawn(async move {
                    let _ = connect_whatsapp(listener, "whatsapp".into(), secret, String::new()).await;
                });
                started.push(channel_id);
            }
            "whatsapp" if whatsapp_link::session_file_exists() => {
                let _ = whatsapp_link::begin(&mgr, false).await;
                started.push(channel_id);
            }
            _ => {}
        }
    }
    Ok(started)
}

/// Get the current connection status for one or all channels.
#[tauri::command]
pub async fn gateway_connection_status(
    channel_id: Option<String>,
    state: tauri::State<'_, Arc<GatewayManager>>,
) -> Result<Vec<GatewayConnectionInfo>, String> {
    let mgr = state.inner();
    let infos: Vec<GatewayConnectionInfo> = {
        let conns = mgr.lock_connections();
        match channel_id {
            Some(id) => conns.get(&id).cloned().into_iter().collect(),
            None => conns.values().cloned().collect(),
        }
    };
    Ok(infos
        .into_iter()
        .map(|mut info| {
            info.owner_id = mgr.stored_owner(&info.channel_id);
            info
        })
        .collect())
}

/// Drain pending incoming messages (frontend polls this).
#[tauri::command]
pub async fn gateway_poll_messages(
    channel_id: Option<String>,
    state: tauri::State<'_, Arc<GatewayManager>>,
) -> Result<Vec<IncomingGatewayMessage>, String> {
    let mgr = state.inner();
    let mut inbox = mgr.inbox.lock().unwrap();
    match channel_id {
        Some(id) => {
            let (matching, rest): (Vec<_>, Vec<_>) = inbox.drain(..).partition(|m| m.channel_id == id);
            *inbox = rest;
            Ok(matching)
        }
        None => Ok(inbox.drain(..).collect()),
    }
}

/// Send a message through a connected channel. Uses the token stored server-side
/// during `gateway_connect` — the frontend never sends tokens for send operations.
#[tauri::command]
pub async fn gateway_send_message(
    channel_id: String,
    chat_id: String,
    text: String,
    state: tauri::State<'_, Arc<GatewayManager>>,
) -> Result<String, String> {
    let mgr = state.inner();
    let is_connected = {
        let conns = mgr.lock_connections();
        conns.get(&channel_id).map(|i| i.state == GatewayState::Connected).unwrap_or(false)
    };
    if !is_connected {
        return Err(format!("Channel '{channel_id}' is not connected"));
    }
    if channel_id == "whatsapp" {
        return whatsapp_link::send_text(mgr, &chat_id, &text).await;
    }

    let token = mgr.get_token(&channel_id).ok_or("No token stored for this channel — reconnect first")?;

    match channel_id.as_str() {
        "telegram" => telegram_send_message(&token, &chat_id, &text).await,
        "discord" => discord_send_message(&token, &chat_id, &text).await,
        "slack" => slack_send_message(&token, &chat_id, &text).await,
        other => Err(format!("Send not implemented for '{other}'")),
    }
}

// ─────────────────────────────────────────────────────────────
// Telegram Bot API — real implementation
// ─────────────────────────────────────────────────────────────

async fn connect_telegram(
    mgr: Arc<GatewayManager>,
    channel_id: String,
    token: String,
    _owner_id: String,
) -> Result<GatewayConnectionInfo, String> {
    if token.trim().is_empty() {
        mgr.set_state(&channel_id, GatewayState::Error, Some("Bot token is required. Get one from @BotFather on Telegram.".into()));
        mgr.emit_status(&channel_id);
        return Err("Bot token is required".into());
    }

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    // Step 1: Validate the token via getMe
    mgr.set_state(&channel_id, GatewayState::Validating, None);
    mgr.emit_status(&channel_id);

    let me_resp = client
        .get(format!("https://api.telegram.org/bot{token}/getMe"))
        .send()
        .await
        .map_err(|e| {
            let msg = format!("Network error reaching Telegram API: {}", sanitize_reqwest_error(&e));
            mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
            mgr.emit_status(&channel_id);
            msg
        })?;

    let me_body: serde_json::Value = me_resp.json().await.map_err(|e| {
        let msg = format!("Invalid response from Telegram: {}", sanitize_reqwest_error(&e));
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        msg
    })?;

    if !me_body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let desc = me_body.get("description").and_then(|v| v.as_str()).unwrap_or("Unknown error");
        let msg = format!("Telegram API rejected the token: {desc}");
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        return Err(msg);
    }

    let bot_info = me_body.get("result").cloned().unwrap_or_default();
    let bot_username = bot_info.get("username").and_then(|v| v.as_str()).unwrap_or("unknown");
    let bot_id = bot_info.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
    let bot_first_name = bot_info.get("first_name").and_then(|v| v.as_str()).unwrap_or("");

    mgr.set_platform_user(
        &channel_id,
        Some(format!("@{bot_username} ({bot_first_name})")),
        Some(bot_id.to_string()),
    );
    mgr.set_state(&channel_id, GatewayState::Connecting, None);
    mgr.emit_status(&channel_id);

    // Step 2: Delete any existing webhook (we use long-polling)
    let _ = client
        .post(format!("https://api.telegram.org/bot{token}/deleteWebhook"))
        .send()
        .await;

    mgr.mark_connected(&channel_id);
    mgr.store_token(&channel_id, &token);
    mgr.emit_status(&channel_id);

    // Step 3: Start long-polling in a background task
    let cancel = mgr.cancel_flag(&channel_id);
    let mgr_clone = mgr.clone();
    let ch_id = channel_id.clone();
    let poll_token = token.clone();

    tokio::spawn(async move {
        telegram_poll_loop(mgr_clone, ch_id, poll_token, cancel).await;
    });

    let info = mgr.lock_connections().get(&channel_id).cloned().unwrap_or(GatewayConnectionInfo {
        channel_id,
        state: GatewayState::Connected,
        platform_user: Some(format!("@{bot_username}")),
        platform_user_id: Some(bot_id.to_string()),
        error: None,
        connected_at_ms: Some(now_ms()),
        messages_received: 0,
        messages_sent: 0,
        qr_png_base64: None,
        qr_uri: None,
        owner_id: String::new(),
    });
    Ok(info)
}

pub(crate) fn plain_person_name(name: &str) -> String {
    let cleaned: String = name.chars().filter(|ch| !matches!(ch, '@' | '(' | ')' | ' ')).collect();
    if cleaned.is_empty() { "Unknown".into() } else { cleaned }
}

fn telegram_identity(from: Option<&serde_json::Value>) -> (String, String) {
    let sender_id = from
        .and_then(|item| item.get("id"))
        .and_then(|value| value.as_i64())
        .map(|value| value.to_string())
        .unwrap_or_default();
    let sender_name = from
        .and_then(|item| item.get("first_name"))
        .and_then(|value| value.as_str())
        .unwrap_or("Unknown");
    let sender_username = from
        .and_then(|item| item.get("username"))
        .and_then(|value| value.as_str())
        .unwrap_or("");
    let name = plain_person_name(sender_name);
    let username_ok = sender_username.len() >= 4
        && sender_username.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_');
    let display = if username_ok {
        format!("{name} (@{sender_username})")
    } else {
        name
    };
    (sender_id, display)
}

/// Long-polling loop for Telegram getUpdates. Runs until cancelled.
async fn telegram_poll_loop(
    mgr: Arc<GatewayManager>,
    channel_id: String,
    token: String,
    cancel: Arc<AtomicBool>,
) {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(35)) // Telegram long-poll timeout is 30s
        .build()
        .unwrap_or_default();

    let mut offset: i64 = 0;
    let counter = mgr.msg_counter(&channel_id);

    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }

        let url = format!(
            "https://api.telegram.org/bot{token}/getUpdates?offset={offset}&timeout=30&limit=10"
        );

        let resp = match client.get(&url).send().await {
            Ok(r) => r,
            Err(_) => {
                // Network hiccup — retry after a short delay
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        if cancel.load(Ordering::Relaxed) {
            break;
        }

        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(_) => {
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        if cancel.load(Ordering::Relaxed) {
            break;
        }

        if !body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
            // A replaced poller must not mark the new connection as failed.
            if !mgr.owns_poll(&channel_id, &cancel) {
                break;
            }
            let desc = body.get("description").and_then(|v| v.as_str()).unwrap_or("API error");
            mgr.set_state(&channel_id, GatewayState::Error, Some(format!("Telegram: {desc}")));
            mgr.sync_msg_counter(&channel_id);
            mgr.emit_status(&channel_id);
            break;
        }

        let updates = body.get("result").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        let mut new_messages = 0u64;

        for update in updates {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let update_id = update.get("update_id").and_then(|v| v.as_i64()).unwrap_or(0);
            if update_id >= offset {
                offset = update_id + 1;
            }

            // Extract message. Captions ride on photos; empty updates stay acked.
            if let Some(message) = update.get("message").or_else(|| update.get("edited_message")) {
                let text = message.get("text").and_then(|v| v.as_str())
                    .or_else(|| message.get("caption").and_then(|v| v.as_str()))
                    .unwrap_or("");
                if text.is_empty() {
                    continue;
                }

                let (sender_id, display) = telegram_identity(message.get("from"));

                let chat_id = message
                    .get("chat")
                    .and_then(|c| c.get("id"))
                    .and_then(|v| v.as_i64())
                    .map(|v| v.to_string())
                    .unwrap_or_default();

                let msg_id = message.get("message_id").and_then(|v| v.as_i64()).map(|v| v.to_string());
                let date = message.get("date").and_then(|v| v.as_i64()).unwrap_or(0) as u64;

                let incoming = IncomingGatewayMessage {
                    channel_id: channel_id.clone(),
                    sender_id,
                    sender_display: display,
                    text: text.to_string(),
                    chat_id,
                    timestamp_ms: date * 1000,
                    platform_message_id: msg_id,
                };

                counter.fetch_add(1, Ordering::Relaxed);
                new_messages += 1;
                mgr.push_inbox(incoming);
            }

            // Handle callback queries (inline keyboard button taps)
            if let Some(callback) = update.get("callback_query") {
                let data = callback.get("data").and_then(|v| v.as_str()).unwrap_or("");
                let (sender_id, display) = telegram_identity(callback.get("from"));

                let incoming = IncomingGatewayMessage {
                    channel_id: channel_id.clone(),
                    sender_id,
                    sender_display: display,
                    text: format!("[button_tap:{data}]"),
                    chat_id: callback
                        .get("message")
                        .and_then(|m| m.get("chat"))
                        .and_then(|c| c.get("id"))
                        .and_then(|v| v.as_i64())
                        .map(|v| v.to_string())
                        .unwrap_or_default(),
                    timestamp_ms: now_ms(),
                    platform_message_id: callback.get("id").and_then(|v| v.as_str()).map(String::from),
                };

                counter.fetch_add(1, Ordering::Relaxed);
                new_messages += 1;
                mgr.push_inbox(incoming);
            }
        }

        // Batch emit once per poll cycle instead of per message
        if new_messages > 0 {
            mgr.sync_msg_counter(&channel_id);
            mgr.emit_status(&channel_id);
        }
    }
}

/// Send a message via Telegram Bot API.
async fn telegram_send_message(token: &str, chat_id: &str, text: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp = client
        .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
        .json(&serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "Markdown",
        }))
        .send()
        .await
        .map_err(|e| format!("Failed to send Telegram message: {}", sanitize_reqwest_error(&e)))?;

    let body: serde_json::Value = resp.json().await.map_err(|e| format!("Invalid response: {}", sanitize_reqwest_error(&e)))?;

    if body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        Ok(format!("Message sent to Telegram chat {chat_id}"))
    } else {
        let desc = body.get("description").and_then(|v| v.as_str()).unwrap_or("Unknown error");
        Err(format!("Telegram send failed: {}", sanitize_error_body(desc, 200)))
    }
}

/// Send plain text. Chief reports use this so handles and hashes are not parsed as Markdown.
async fn telegram_send_plain(token: &str, chat_id: &str, text: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let resp = client
        .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
        .json(&serde_json::json!({ "chat_id": chat_id, "text": text }))
        .send()
        .await
        .map_err(|e| format!("Failed to send Telegram message: {}", sanitize_reqwest_error(&e)))?;
    let body: serde_json::Value = resp.json().await.map_err(|e| format!("Invalid response: {}", sanitize_reqwest_error(&e)))?;
    if body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        Ok(format!("Message sent to Telegram chat {chat_id}"))
    } else {
        let desc = body.get("description").and_then(|v| v.as_str()).unwrap_or("Unknown error");
        Err(format!("Telegram send failed: {}", sanitize_error_body(desc, 200)))
    }
}

pub async fn deliver_plain_text(mgr: &GatewayManager, channel_id: &str, chat_id: &str, text: &str) -> Result<String, String> {
    if !mgr.is_connected(channel_id) {
        return Err(format!("Channel '{channel_id}' is not connected"));
    }
    if channel_id == "whatsapp" {
        return whatsapp_link::send_text(mgr, chat_id, text).await;
    }
    let token = mgr.get_token(channel_id).ok_or("No token stored for this channel — reconnect first")?;
    match channel_id {
        "telegram" => telegram_send_plain(&token, chat_id, text).await,
        "discord" => discord_send_message(&token, chat_id, text).await,
        "slack" => slack_send_message(&token, chat_id, text).await,
        other => Err(format!("Send not implemented for '{other}'")),
    }
}

pub async fn deliver_telegram_buttons(mgr: &GatewayManager, chat_id: &str, text: &str, buttons: Vec<(String, String)>) -> Result<String, String> {
    if !mgr.is_connected("telegram") {
        return Err("Channel 'telegram' is not connected".into());
    }
    let token = mgr.get_token("telegram").ok_or("No token stored for this channel — reconnect first")?;
    telegram_send_inline_keyboard(&token, chat_id, text, buttons).await
}

/// Send an interactive push alert with inline keyboard buttons via Telegram.
#[tauri::command]
pub async fn gateway_send_push_alert(
    channel_id: String,
    chat_id: String,
    text: String,
    buttons: Vec<(String, String)>, // (label, callback_data)
    state: tauri::State<'_, Arc<GatewayManager>>,
) -> Result<String, String> {
    let mgr = state.inner();
    let is_connected = {
        let conns = mgr.lock_connections();
        conns.get(&channel_id).map(|i| i.state == GatewayState::Connected).unwrap_or(false)
    };
    if !is_connected {
        return Err(format!("Channel '{channel_id}' is not connected"));
    }

    let token = mgr.get_token(&channel_id).ok_or("No token stored for this channel — reconnect first")?;

    match channel_id.as_str() {
        "telegram" => telegram_send_inline_keyboard(&token, &chat_id, &text, buttons).await,
        other => Err(format!("Push alerts not implemented for '{other}'")),
    }
}

/// Send an interactive push alert with inline keyboard buttons via Telegram.
async fn telegram_send_inline_keyboard(
    token: &str,
    chat_id: &str,
    text: &str,
    buttons: Vec<(String, String)>, // (label, callback_data)
) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let keyboard: Vec<Vec<serde_json::Value>> = buttons
        .iter()
        .map(|(label, data)| {
            vec![serde_json::json!({
                "text": label,
                "callback_data": data,
            })]
        })
        .collect();

    let resp = client
        .post(format!("https://api.telegram.org/bot{token}/sendMessage"))
        .json(&serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "parse_mode": "Markdown",
            "reply_markup": {
                "inline_keyboard": keyboard,
            },
        }))
        .send()
        .await
        .map_err(|e| format!("Failed to send Telegram inline keyboard: {}", sanitize_reqwest_error(&e)))?;

    let body: serde_json::Value = resp.json().await.map_err(|e| format!("Invalid response: {}", sanitize_reqwest_error(&e)))?;

    if body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        Ok(format!("Interactive alert sent to Telegram chat {chat_id}"))
    } else {
        let desc = body.get("description").and_then(|v| v.as_str()).unwrap_or("Unknown error");
        Err(format!("Telegram inline keyboard send failed: {}", sanitize_error_body(desc, 200)))
    }
}

// ─────────────────────────────────────────────────────────────
// Discord Bot Gateway — real implementation
// ─────────────────────────────────────────────────────────────

async fn connect_discord(
    mgr: Arc<GatewayManager>,
    channel_id: String,
    token: String,
    _owner_id: String,
) -> Result<GatewayConnectionInfo, String> {
    if token.trim().is_empty() {
        mgr.set_state(&channel_id, GatewayState::Error, Some("Bot token is required. Create a bot at discord.com/developers.".into()));
        mgr.emit_status(&channel_id);
        return Err("Bot token is required".into());
    }

    mgr.set_state(&channel_id, GatewayState::Validating, None);
    mgr.emit_status(&channel_id);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    // Validate token via /users/@me
    let me_resp = client
        .get("https://discord.com/api/v10/users/@me")
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await
        .map_err(|e| {
            let msg = format!("Network error reaching Discord API: {}", sanitize_reqwest_error(&e));
            mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
            mgr.emit_status(&channel_id);
            msg
        })?;

    if !me_resp.status().is_success() {
        let status = me_resp.status();
        let body = me_resp.text().await.unwrap_or_default();
        let msg = format!("Discord API rejected the token (HTTP {status}): {}", sanitize_error_body(&body, 200));
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        return Err(msg);
    }

    let me_body: serde_json::Value = me_resp.json().await.map_err(|e| {
        let msg = format!("Invalid response from Discord: {}", sanitize_reqwest_error(&e));
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        msg
    })?;

    let bot_username = me_body.get("username").and_then(|v| v.as_str()).unwrap_or("unknown");
    let bot_discriminator = me_body.get("discriminator").and_then(|v| v.as_str()).unwrap_or("0000");
    let bot_id = me_body.get("id").and_then(|v| v.as_str()).unwrap_or("");

    mgr.set_platform_user(
        &channel_id,
        Some(format!("{bot_username}#{bot_discriminator}")),
        Some(bot_id.to_string()),
    );
    mgr.set_state(&channel_id, GatewayState::Connecting, None);
    mgr.emit_status(&channel_id);

    // Get the gateway URL
    let gw_resp = client
        .get("https://discord.com/api/v10/gateway/bot")
        .header("Authorization", format!("Bot {token}"))
        .send()
        .await
        .map_err(|e| {
            let msg = format!("Failed to get Discord gateway URL: {}", sanitize_reqwest_error(&e));
            mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
            mgr.emit_status(&channel_id);
            msg
        })?;

    let gw_body: serde_json::Value = gw_resp.json().await.map_err(|e| {
        let msg = format!("Invalid gateway response: {}", sanitize_reqwest_error(&e));
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        msg
    })?;
    let gateway_url = gw_body.get("url").and_then(|v| v.as_str()).unwrap_or("wss://gateway.discord.gg");

    // The token is valid. Connected waits for the gateway READY event.
    mgr.store_token(&channel_id, &token);
    mgr.emit_status(&channel_id);

    // Start WebSocket listener in background
    let cancel = mgr.cancel_flag(&channel_id);
    let mgr_clone = mgr.clone();
    let ch_id = channel_id.clone();
    let ws_token = token.clone();
    let ws_url = format!("{gateway_url}/?v=10&encoding=json");

    tokio::spawn(async move {
        discord_gateway_loop(mgr_clone, ch_id, ws_token, ws_url, cancel).await;
    });

    Ok(mgr.export_public(&channel_id))
}

/// Discord Gateway WebSocket event loop.
async fn discord_gateway_loop(
    mgr: Arc<GatewayManager>,
    channel_id: String,
    token: String,
    gateway_url: String,
    cancel: Arc<AtomicBool>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let counter = mgr.msg_counter(&channel_id);
    let mut reconnect_url = gateway_url.clone();
    let mut session_id: Option<String> = None;
    let mut sequence: Option<i64> = None;
    let mut should_resume = false;
    let mut failures = 0u32;

    // Outer reconnect loop. Opcode 7 asks for a new socket. It is not a logout.
    loop {
        if cancel.load(Ordering::Relaxed) || !mgr.owns_poll(&channel_id, &cancel) {
            break;
        }

        let ws_stream = match tokio_tungstenite::connect_async(&reconnect_url).await {
            Ok((stream, _)) => stream,
            Err(e) => {
                failures += 1;
                let msg = format!("Discord WebSocket connect failed: {e}");
                if failures >= 5 {
                    if mgr.owns_poll(&channel_id, &cancel) && !cancel.load(Ordering::Relaxed) {
                        mgr.set_state(&channel_id, GatewayState::Error, Some(msg));
                        mgr.emit_status(&channel_id);
                    }
                    return;
                }
                if mgr.owns_poll(&channel_id, &cancel) {
                    mgr.set_state(&channel_id, GatewayState::Connecting, Some(msg));
                    mgr.emit_status(&channel_id);
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        let (mut write, mut read) = ws_stream.split();
        let mut heartbeat_interval_ms: u64 = 41250;
        let mut new_messages = 0u64;
        let mut progress = false;

        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = write.send(Message::Close(None)).await;
                break;
            }

            let msg = match tokio::time::timeout(Duration::from_millis(heartbeat_interval_ms + 5000), read.next()).await {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(_))) => break,
                Ok(None) => break,
                Err(_) => {
                    // Timeout — send heartbeat
                    let hb = serde_json::json!({"op": 1, "d": sequence});
                    if write.send(Message::Text(hb.to_string())).await.is_err() {
                        break;
                    }
                    continue;
                }
            };

            let text = match msg {
                Message::Text(t) => t,
                Message::Close(_) => break,
                _ => continue,
            };

            let payload: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };

            let op = payload.get("op").and_then(|v| v.as_i64()).unwrap_or(-1);

            if let Some(s) = payload.get("s").and_then(|v| v.as_i64()) {
                sequence = Some(s);
            }

            match op {
                // Hello — send IDENTIFY (or Resume), then first heartbeat immediately
                10 => {
                    if let Some(d) = payload.get("d") {
                        heartbeat_interval_ms = d.get("heartbeat_interval").and_then(|v| v.as_u64()).unwrap_or(41250);
                    }

                    if should_resume {
                        if let Some(sid) = &session_id {
                            let resume = serde_json::json!({
                                "op": 6,
                                "d": {
                                    "token": token,
                                    "session_id": sid,
                                    "seq": sequence,
                                },
                            });
                            if write.send(Message::Text(resume.to_string())).await.is_err() {
                                break;
                            }
                        }
                    } else {
                        let identify = serde_json::json!({
                            "op": 2,
                            "d": {
                                "token": token,
                                "intents": 1 | 512 | 4096 | 32768, // GUILDS | GUILD_MESSAGES | DIRECT_MESSAGES | MESSAGE_CONTENT
                                "properties": {
                                    "os": "windows",
                                    "browser": "ronic-os",
                                    "device": "ronic-os",
                                },
                            },
                        });
                        if write.send(Message::Text(identify.to_string())).await.is_err() {
                            break;
                        }
                    }

                    // Send the first heartbeat immediately after IDENTIFY/Resume
                    let hb = serde_json::json!({"op": 1, "d": sequence});
                    if write.send(Message::Text(hb.to_string())).await.is_err() {
                        break;
                    }
                }
                11 => {} // Heartbeat ACK
                0 => {
                    let event_type = payload.get("t").and_then(|v| v.as_str()).unwrap_or("");
                    match event_type {
                        "READY" | "RESUMED" => {
                            if event_type == "READY" {
                                session_id = payload
                                    .get("d")
                                    .and_then(|d| d.get("session_id"))
                                    .and_then(|v| v.as_str())
                                    .map(String::from);
                                if let Some(url) = payload
                                    .get("d")
                                    .and_then(|d| d.get("resume_gateway_url"))
                                    .and_then(|v| v.as_str())
                                    .filter(|url| !url.is_empty())
                                {
                                    reconnect_url = format!("{url}/?v=10&encoding=json");
                                }
                            }
                            progress = true;
                            failures = 0;
                            if mgr.owns_poll(&channel_id, &cancel) {
                                mgr.mark_connected(&channel_id);
                                mgr.emit_status(&channel_id);
                            }
                        }
                        "MESSAGE_CREATE" => {
                            if let Some(d) = payload.get("d") {
                                let content = d.get("content").and_then(|v| v.as_str()).unwrap_or("");
                                if content.is_empty() {
                                    continue;
                                }
                                let author = d.get("author");
                                let is_bot = author
                                    .and_then(|a| a.get("bot"))
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false);
                                if is_bot {
                                    continue;
                                }

                                let sender_id = author
                                    .and_then(|a| a.get("id"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("")
                                    .to_string();
                                let sender_name = author
                                    .and_then(|a| a.get("username"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Unknown");
                                let ch_id = d.get("channel_id").and_then(|v| v.as_str()).unwrap_or("");
                                let msg_id = d.get("id").and_then(|v| v.as_str()).unwrap_or("");

                                let incoming = IncomingGatewayMessage {
                                    channel_id: channel_id.clone(),
                                    sender_id,
                                    sender_display: sender_name.to_string(),
                                    text: content.to_string(),
                                    chat_id: ch_id.to_string(),
                                    timestamp_ms: now_ms(),
                                    platform_message_id: Some(msg_id.to_string()),
                                };

                                counter.fetch_add(1, Ordering::Relaxed);
                                new_messages += 1;
                                mgr.push_inbox(incoming);
                            }
                        }
                        _ => {}
                    }
                }
                // Reconnect requested by Discord. Stay on this channel and open a new socket.
                7 => {
                    should_resume = session_id.is_some();
                    progress = should_resume;
                    break;
                }
                // Invalid session
                9 => {
                    let can_resume = payload.get("d").and_then(|v| v.as_bool()).unwrap_or(false);
                    if can_resume && session_id.is_some() {
                        should_resume = true;
                        progress = true;
                        break;
                    }
                    session_id = None;
                    sequence = None;
                    should_resume = false;
                    break;
                }
                _ => {}
            }
        }

        // Batch emit once per connection cycle
        if new_messages > 0 {
            mgr.sync_msg_counter(&channel_id);
            mgr.emit_status(&channel_id);
        }

        if cancel.load(Ordering::Relaxed) || !mgr.owns_poll(&channel_id, &cancel) {
            break;
        }
        if !progress {
            failures += 1;
        }
        if failures >= 5 {
            if mgr.owns_poll(&channel_id, &cancel) && !cancel.load(Ordering::Relaxed) {
                mgr.set_state(
                    &channel_id,
                    GatewayState::Error,
                    Some("Discord gateway did not become ready. Check the bot token and the message content intent.".into()),
                );
                mgr.emit_status(&channel_id);
            }
            return;
        }
        if mgr.owns_poll(&channel_id, &cancel) {
            mgr.set_state(&channel_id, GatewayState::Connecting, None);
            mgr.emit_status(&channel_id);
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Send a message via Discord REST API.
async fn discord_send_message(token: &str, channel_id: &str, text: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp = client
        .post(format!("https://discord.com/api/v10/channels/{channel_id}/messages"))
        .header("Authorization", format!("Bot {token}"))
        .json(&serde_json::json!({ "content": text }))
        .send()
        .await
        .map_err(|e| format!("Failed to send Discord message: {}", sanitize_reqwest_error(&e)))?;

    if resp.status().is_success() {
        Ok(format!("Message sent to Discord channel {channel_id}"))
    } else {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        Err(format!("Discord send failed (HTTP {status}): {}", sanitize_error_body(&body, 200)))
    }
}

// ─────────────────────────────────────────────────────────────
// Slack Socket Mode — real implementation
// ─────────────────────────────────────────────────────────────

async fn connect_slack(
    mgr: Arc<GatewayManager>,
    channel_id: String,
    token: String,
    _owner_id: String,
) -> Result<GatewayConnectionInfo, String> {
    // Slack needs two tokens: bot token (xoxb-) and app-level token (xapp-)
    let (bot_token, app_token) = if token.contains('/') {
        let mut parts = token.splitn(2, '/');
        (parts.next().unwrap_or("").to_string(), parts.next().unwrap_or("").to_string())
    } else {
        (token.clone(), String::new())
    };

    if bot_token.trim().is_empty() {
        mgr.set_state(&channel_id, GatewayState::Error, Some(
            "Bot token (xoxb-...) is required. For Socket Mode also provide the app-level token (xapp-...) as 'xoxb-token/xapp-token'.".into()
        ));
        mgr.emit_status(&channel_id);
        return Err("Bot token is required".into());
    }

    mgr.set_state(&channel_id, GatewayState::Validating, None);
    mgr.emit_status(&channel_id);

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    // Validate via auth.test
    let auth_resp = client
        .post("https://slack.com/api/auth.test")
        .header("Authorization", format!("Bearer {bot_token}"))
        .send()
        .await
        .map_err(|e| {
            let msg = format!("Network error reaching Slack API: {}", sanitize_reqwest_error(&e));
            mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
            mgr.emit_status(&channel_id);
            msg
        })?;

    let auth_body: serde_json::Value = auth_resp.json().await.map_err(|e| {
        let msg = format!("Invalid response from Slack: {}", sanitize_reqwest_error(&e));
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        msg
    })?;

    if !auth_body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = auth_body.get("error").and_then(|v| v.as_str()).unwrap_or("Unknown error");
        let msg = format!("Slack API rejected the token: {}", sanitize_error_body(err, 200));
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        return Err(msg);
    }

    let bot_user = auth_body.get("user").and_then(|v| v.as_str()).unwrap_or("unknown");
    let bot_user_id = auth_body.get("user_id").and_then(|v| v.as_str()).unwrap_or("");
    let team = auth_body.get("team").and_then(|v| v.as_str()).unwrap_or("");

    mgr.set_platform_user(
        &channel_id,
        Some(format!("{bot_user} ({team})")),
        Some(bot_user_id.to_string()),
    );

    if app_token.trim().is_empty() {
        let msg = "A bot token alone does not open a live Slack listener. Add the app token as xoxb-.../xapp-...".to_string();
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        return Err(msg);
    }

    mgr.set_state(&channel_id, GatewayState::Connecting, None);
    mgr.store_token(&channel_id, &bot_token);
    mgr.emit_status(&channel_id);

    let ws_url = match slack_socket_url(&app_token).await {
        Ok(url) => url,
        Err(msg) => {
            mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
            mgr.emit_status(&channel_id);
            return Err(msg);
        }
    };

    let cancel = mgr.cancel_flag(&channel_id);
    let mgr_clone = mgr.clone();
    let ch_id = channel_id.clone();
    let app = app_token.clone();
    tokio::spawn(async move {
        slack_socket_mode_loop(mgr_clone, ch_id, app, ws_url, cancel).await;
    });

    Ok(mgr.export_public(&channel_id))
}

/// Socket Mode URLs are one-shot. A reconnect calls this again.
async fn slack_socket_url(app_token: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;
    let resp = client
        .post("https://slack.com/api/apps.connections.open")
        .header("Authorization", format!("Bearer {app_token}"))
        .send()
        .await
        .map_err(|e| format!("Failed to open Slack Socket Mode: {}", sanitize_reqwest_error(&e)))?;
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("Invalid Socket Mode response: {}", sanitize_reqwest_error(&e)))?;
    if !body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        let err = body.get("error").and_then(|v| v.as_str()).unwrap_or("unknown_error");
        return Err(format!("Slack Socket Mode failed: {}", sanitize_error_body(err, 200)));
    }
    match body.get("url").and_then(|v| v.as_str()).map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => Ok(url.to_string()),
        None => Err("Slack Socket Mode returned no URL.".into()),
    }
}

/// True when this listener should stop. Five misses become a real error.
fn slack_give_up(
    mgr: &GatewayManager,
    channel_id: &str,
    cancel: &Arc<AtomicBool>,
    failures: &mut u32,
    msg: String,
) -> bool {
    *failures += 1;
    if *failures >= 5 {
        if mgr.owns_poll(channel_id, cancel) && !cancel.load(Ordering::Relaxed) {
            mgr.set_state(channel_id, GatewayState::Error, Some(msg));
            mgr.emit_status(channel_id);
        }
        return true;
    }
    if mgr.owns_poll(channel_id, cancel) {
        mgr.set_state(channel_id, GatewayState::Connecting, Some(msg));
        mgr.emit_status(channel_id);
    }
    false
}

/// Slack Socket Mode WebSocket event loop. A disconnect opens a new URL.
async fn slack_socket_mode_loop(
    mgr: Arc<GatewayManager>,
    channel_id: String,
    app_token: String,
    mut ws_url: String,
    cancel: Arc<AtomicBool>,
) {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let counter = mgr.msg_counter(&channel_id);
    let mut failures = 0u32;

    loop {
        if cancel.load(Ordering::Relaxed) || !mgr.owns_poll(&channel_id, &cancel) {
            break;
        }

        let ws_stream = match tokio_tungstenite::connect_async(&ws_url).await {
            Ok((stream, _)) => stream,
            Err(e) => {
                let msg = format!("Slack WebSocket connect failed: {e}");
                if slack_give_up(&mgr, &channel_id, &cancel, &mut failures, msg) {
                    return;
                }
                if let Ok(url) = slack_socket_url(&app_token).await {
                    ws_url = url;
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };

        let (mut write, mut read) = ws_stream.split();
        let mut new_messages = 0u64;
        let mut saw_hello = false;

        loop {
            if cancel.load(Ordering::Relaxed) {
                let _ = write.send(Message::Close(None)).await;
                break;
            }

            let msg = match tokio::time::timeout(Duration::from_secs(30), read.next()).await {
                Ok(Some(Ok(m))) => m,
                Ok(Some(Err(_))) => break,
                Ok(None) => break,
                Err(_) => continue,
            };

            let text = match msg {
                Message::Text(t) => t,
                Message::Close(_) => break,
                _ => continue,
            };

            let envelope: serde_json::Value = match serde_json::from_str(&text) {
                Ok(v) => v,
                Err(_) => continue,
            };

            if let Some(eid) = envelope.get("envelope_id").and_then(|v| v.as_str()) {
                let ack = serde_json::json!({"envelope_id": eid});
                if write.send(Message::Text(ack.to_string())).await.is_err() {
                    break;
                }
            }

            let envelope_type = envelope.get("type").and_then(|v| v.as_str()).unwrap_or("");
            match envelope_type {
                "hello" => {
                    saw_hello = true;
                    failures = 0;
                    if mgr.owns_poll(&channel_id, &cancel) {
                        mgr.mark_connected(&channel_id);
                        mgr.emit_status(&channel_id);
                    }
                }
                "events_api" => {
                    if let Some(event) = envelope.get("payload").and_then(|p| p.get("event")) {
                        let event_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
                        if event_type == "message" {
                            let subtype = event.get("subtype").and_then(|v| v.as_str());
                            if subtype.is_some() {
                                continue;
                            }
                            let text_content = event.get("text").and_then(|v| v.as_str()).unwrap_or("");
                            if text_content.is_empty() {
                                continue;
                            }
                            let sender_id = event.get("user").and_then(|v| v.as_str()).unwrap_or("");
                            let channel = event.get("channel").and_then(|v| v.as_str()).unwrap_or("");
                            let ts = event.get("ts").and_then(|v| v.as_str()).unwrap_or("");
                            let incoming = IncomingGatewayMessage {
                                channel_id: channel_id.clone(),
                                sender_id: sender_id.to_string(),
                                sender_display: sender_id.to_string(),
                                text: text_content.to_string(),
                                chat_id: channel.to_string(),
                                timestamp_ms: now_ms(),
                                platform_message_id: Some(ts.to_string()),
                            };
                            counter.fetch_add(1, Ordering::Relaxed);
                            new_messages += 1;
                            mgr.push_inbox(incoming);
                        }
                    }
                }
                "disconnect" => break,
                _ => {}
            }
        }

        if new_messages > 0 {
            mgr.sync_msg_counter(&channel_id);
            mgr.emit_status(&channel_id);
        }

        if cancel.load(Ordering::Relaxed) || !mgr.owns_poll(&channel_id, &cancel) {
            break;
        }
        if !saw_hello && slack_give_up(
            &mgr,
            &channel_id,
            &cancel,
            &mut failures,
            "Slack Socket Mode closed before hello.".into(),
        ) {
            return;
        }
        if saw_hello && mgr.owns_poll(&channel_id, &cancel) {
            mgr.set_state(&channel_id, GatewayState::Connecting, None);
            mgr.emit_status(&channel_id);
        }
        match slack_socket_url(&app_token).await {
            Ok(url) => ws_url = url,
            Err(reason) => {
                if slack_give_up(&mgr, &channel_id, &cancel, &mut failures, reason) {
                    return;
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Send a message via Slack Web API.
async fn slack_send_message(token: &str, channel: &str, text: &str) -> Result<String, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client error: {e}"))?;

    let resp = client
        .post("https://slack.com/api/chat.postMessage")
        .header("Authorization", format!("Bearer {token}"))
        .json(&serde_json::json!({
            "channel": channel,
            "text": text,
        }))
        .send()
        .await
        .map_err(|e| format!("Failed to send Slack message: {}", sanitize_reqwest_error(&e)))?;

    let body: serde_json::Value = resp.json().await.map_err(|e| format!("Invalid response: {}", sanitize_reqwest_error(&e)))?;

    if body.get("ok").and_then(|v| v.as_bool()).unwrap_or(false) {
        Ok(format!("Message sent to Slack channel {channel}"))
    } else {
        let err = body.get("error").and_then(|v| v.as_str()).unwrap_or("Unknown error");
        Err(format!("Slack send failed: {}", sanitize_error_body(err, 200)))
    }
}

// ─────────────────────────────────────────────────────────────
// WhatsApp — QR pairing bridge
// ─────────────────────────────────────────────────────────────

fn whatsapp_token_is_pairing(token: &str) -> bool {
    let trimmed = token.trim();
    trimmed.is_empty() || trimmed == "pair"
}

async fn connect_whatsapp(
    mgr: Arc<GatewayManager>,
    channel_id: String,
    token: String,
    _owner_id: String,
) -> Result<GatewayConnectionInfo, String> {
    // An empty token starts a linked-device QR. A Cloud API token is not a listener.
    if !whatsapp_token_is_pairing(&token) {
        whatsapp_link::stop(&mgr);
        let msg = "A Cloud API token does not open a WhatsApp chat here. Leave the token empty and scan the code from WhatsApp, Linked devices, Link a device.".to_string();
        mgr.set_state(&channel_id, GatewayState::Error, Some(msg.clone()));
        mgr.emit_status(&channel_id);
        return Err(msg);
    }

    whatsapp_link::begin(&mgr, true).await
}

fn begin_scan_pairing(_mgr: &Arc<GatewayManager>, channel_id: &str, _force: bool) -> Result<GatewayConnectionInfo, String> {
    Err(scan_pairing_refused(channel_id))
}

// ─────────────────────────────────────────────────────────────
// QR code generation
// ─────────────────────────────────────────────────────────────

fn generate_qr_png(data: &str) -> Result<String, String> {
    use qrcode::QrCode;

    let code = QrCode::new(data.as_bytes())
        .map_err(|e| format!("QR generation failed: {e}"))?;

    // Render to a simple bitmap, then encode as PNG
    let width = code.width();
    let scale = 8; // 8x scale for readability
    let quiet_zone = 4;
    let total = (width + quiet_zone * 2) * scale;

    let mut img = image::GrayImage::new(total as u32, total as u32);
    // Fill white background
    for pixel in img.pixels_mut() {
        *pixel = image::Luma([255u8]);
    }

    // Draw QR modules
    for y in 0..width {
        for x in 0..width {
            let color = code[(x, y)];
            if color == qrcode::Color::Dark {
                let px = ((x + quiet_zone) * scale) as u32;
                let py = ((y + quiet_zone) * scale) as u32;
                for dy in 0..scale as u32 {
                    for dx in 0..scale as u32 {
                        img.put_pixel(px + dx, py + dy, image::Luma([0u8]));
                    }
                }
            }
        }
    }

    let mut png_bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
    use image::ImageEncoder;
    encoder
        .write_image(&img, total as u32, total as u32, image::ExtendedColorType::L8)
        .map_err(|e| format!("PNG encoding failed: {e}"))?;

    Ok(base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png_bytes))
}

// ─────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whatsapp_pairing_token_is_not_a_cloud_credential() {
        assert!(whatsapp_token_is_pairing(""));
        assert!(whatsapp_token_is_pairing("pair"));
        assert!(whatsapp_token_is_pairing("  pair  "));
        assert!(!whatsapp_token_is_pairing("EAA-real-token"));
    }

    #[test]
    fn whatsapp_reply_address_is_a_phone_or_a_chat_id() {
        let phone = whatsapp_link::chat_jid(" +1 (555) 123-4567 ").unwrap();
        assert_eq!(phone.to_string(), "15551234567@s.whatsapp.net");
        let full = whatsapp_link::chat_jid("15551234567@s.whatsapp.net").unwrap();
        assert_eq!(full.to_string(), phone.to_string());
        let group = whatsapp_link::chat_jid("120363000000000000@g.us").unwrap();
        assert_eq!(group.to_string(), "120363000000000000@g.us");
        assert!(whatsapp_link::chat_jid("").is_err());
        assert!(whatsapp_link::chat_jid("hello").is_err());
    }

    #[test]
    fn whatsapp_task_is_a_new_message_to_yourself_or_from_someone_else() {
        let now = 1_700_000_000;
        assert!(whatsapp_link::whatsapp_message_is_a_task(
            true,
            "15551234567@s.whatsapp.net",
            "15551234567@s.whatsapp.net",
            "",
            now - 20,
            now,
        ));
        assert!(whatsapp_link::whatsapp_message_is_a_task(
            true,
            "999@lid",
            "15551234567@s.whatsapp.net",
            "999:11@lid",
            now,
            now,
        ));
        assert!(whatsapp_link::whatsapp_message_is_a_task(
            false,
            "19998887777@s.whatsapp.net",
            "15551234567@s.whatsapp.net",
            "",
            now - 10,
            now,
        ));
        assert!(!whatsapp_link::whatsapp_message_is_a_task(
            true,
            "19998887777@s.whatsapp.net",
            "15551234567@s.whatsapp.net",
            "999@lid",
            now,
            now,
        ));
        assert!(!whatsapp_link::whatsapp_message_is_a_task(
            true,
            "status@broadcast",
            "15551234567@s.whatsapp.net",
            "",
            now,
            now,
        ));
        assert!(!whatsapp_link::whatsapp_message_is_a_task(
            false,
            "19998887777@s.whatsapp.net",
            "15551234567@s.whatsapp.net",
            "",
            now - 600,
            now,
        ));
    }

    #[tokio::test]
    async fn whatsapp_send_without_a_link_fails() {
        let mgr = GatewayManager::new();
        let err = whatsapp_link::send_text(&mgr, "15551234567", "hello").await.unwrap_err();
        assert!(err.contains("not linked"), "{err}");
        let empty = whatsapp_link::send_text(&mgr, "15551234567", "  ").await.unwrap_err();
        assert!(empty.contains("message"), "{empty}");
    }

    #[test]
    fn gateway_state_display() {
        assert_eq!(GatewayState::Disconnected.to_string(), "disconnected");
        assert_eq!(GatewayState::Connected.to_string(), "connected");
        assert_eq!(GatewayState::AwaitingQrScan.to_string(), "awaiting_qr_scan");
        assert_eq!(GatewayState::Error.to_string(), "error");
    }

    #[test]
    fn qr_generation_produces_valid_png() {
        let png_b64 = generate_qr_png("https://example.com/pair/test123").unwrap();
        assert!(!png_b64.is_empty());
        // Verify it's valid base64
        let bytes = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, &png_b64).unwrap();
        // PNG magic bytes
        assert_eq!(&bytes[..4], &[0x89, 0x50, 0x4E, 0x47]);
    }

    #[test]
    fn manager_tracks_connections() {
        let mgr = GatewayManager::new();
        mgr.set_state("telegram", GatewayState::Validating, None);
        {
            let conns = mgr.connections.lock().unwrap();
            assert_eq!(conns.get("telegram").unwrap().state, GatewayState::Validating);
        }
        mgr.mark_connected("telegram");
        {
            let conns = mgr.connections.lock().unwrap();
            let info = conns.get("telegram").unwrap();
            assert_eq!(info.state, GatewayState::Connected);
            assert!(info.connected_at_ms.is_some());
        }
        mgr.set_state("telegram", GatewayState::Disconnected, None);
        {
            let conns = mgr.connections.lock().unwrap();
            assert_eq!(conns.get("telegram").unwrap().state, GatewayState::Disconnected);
        }
    }

    #[test]
    fn inbox_push_and_drain() {
        let mgr = GatewayManager::new();
        let msg = IncomingGatewayMessage {
            channel_id: "telegram".into(),
            sender_id: "123".into(),
            sender_display: "Test".into(),
            text: "hello".into(),
            chat_id: "456".into(),
            timestamp_ms: 1000,
            platform_message_id: None,
        };
        mgr.push_inbox(msg.clone());
        mgr.push_inbox(msg);
        {
            let inbox = mgr.inbox.lock().unwrap();
            assert_eq!(inbox.len(), 2);
        }
    }

    #[test]
    fn a_confirm_page_does_not_connect_a_channel() {
        let mgr = GatewayManager::new();
        let signal = mgr.complete_pairing("signal", &"ab".repeat(16)).unwrap_err();
        assert!(signal.contains("does not connect"));
        assert!(!mgr.is_connected("signal"));
        let telegram = mgr.complete_pairing("telegram", &"cd".repeat(16)).unwrap_err();
        assert!(telegram.contains("does not connect"));
        assert!(!mgr.is_connected("telegram"));
        let scan = begin_scan_pairing(&std::sync::Arc::new(GatewayManager::new()), "wechat", true).unwrap_err();
        assert!(scan.contains("does not connect"));
        assert_eq!(mgr.remember_owner_if_unset("telegram", "8512444167").unwrap(), "8512444167");
        assert_eq!(mgr.remember_owner_if_unset("telegram", "999").unwrap(), "8512444167");
    }

    #[test]
    fn whatsapp_qr_is_a_linked_device_code_not_a_web_link() {
        let four = "2@AbCdEf,AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=,BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB=,CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC=";
        let five = format!("{four},1");
        assert!(whatsapp_link::is_companion_code(four));
        assert!(whatsapp_link::is_companion_code(&five));
        assert!(whatsapp_link::is_companion_code(&format!("https://wa.me/settings/linked_devices#{five}")));
        assert!(whatsapp_link::is_companion_code(&format!("{five},https://faq.whatsapp.com/r/ld")));
        assert!(!whatsapp_link::is_companion_code("http://192.168.1.20:47321/pair?channel=whatsapp&code=abcd"));
        assert!(!whatsapp_link::is_companion_code("a,b,c,d"));
        let mgr = GatewayManager::new();
        let err = mgr.complete_pairing("whatsapp", &"ab".repeat(16)).unwrap_err();
        assert!(err.contains("Linked devices"));
        let refused = begin_scan_pairing(&std::sync::Arc::new(mgr), "whatsapp", true).unwrap_err();
        assert!(refused.contains("Linked devices"));
    }

    #[test]
    fn saved_credentials_round_trip_and_a_blank_form_clears_the_channel() {
        let file = upsert_gateway_credential(
            std::collections::BTreeMap::new(),
            "telegram",
            "123456789:AAH-token-token-token-token",
            "8512444167",
            vec![GatewayCredentialExtra { id: "e1".into(), label: "Allowlisted sender".into(), value: "999".into() }],
            Some(true),
        )
        .unwrap();
        let raw = serde_json::to_string(&file).unwrap();
        let parsed = parse_gateway_credentials(&raw);
        assert_eq!(parsed["telegram"].token, "123456789:AAH-token-token-token-token");
        assert_eq!(parsed["telegram"].owner_id, "8512444167");
        assert!(parsed["telegram"].reconnect);
        assert_eq!(parsed["telegram"].extras[0].value, "999");
        let cleared = upsert_gateway_credential(parsed, "telegram", "", "", vec![], None).unwrap();
        assert!(cleared.get("telegram").is_none());
        let kept = upsert_gateway_credential(std::collections::BTreeMap::new(), "whatsapp", "", "", vec![], Some(true)).unwrap();
        assert!(kept["whatsapp"].reconnect);
        assert!(kept["whatsapp"].token.is_empty());
    }

    #[test]
    fn cancel_flag_controls_loop() {
        let mgr = GatewayManager::new();
        let flag = mgr.cancel_flag("test");
        assert!(!flag.load(Ordering::Relaxed));
        mgr.signal_cancel("test");
        assert!(flag.load(Ordering::Relaxed));
        mgr.clear_cancel("test");
        assert!(flag.load(Ordering::Relaxed), "the previous poller stays stopped");
        let next = mgr.cancel_flag("test");
        assert!(!next.load(Ordering::Relaxed));
        assert!(!std::sync::Arc::ptr_eq(&flag, &next));
    }
}
