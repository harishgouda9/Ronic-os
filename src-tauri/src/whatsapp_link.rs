//! WhatsApp linked-device session.
//!
//! The QR payload is the string WhatsApp's own "Link a device" scanner
//! accepts (`reference,noise key,identity key,adv secret`). It is issued by
//! WhatsApp after the Noise handshake. A locally minted web link is not a
//! WhatsApp code, and the phone reports "no valid QR code is detected".

use super::{generate_qr_png, now_ms, GatewayConnectionInfo, GatewayManager, GatewayState, IncomingGatewayMessage};
use std::str::FromStr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use whatsapp_rust::bot::Bot;
use whatsapp_rust::prelude::MessageExt;
use whatsapp_rust::store::SqliteStore;
use whatsapp_rust::Jid;

pub(super) struct Session {
    handle: whatsapp_rust::bot::BotHandle,
}

const CHANNEL: &str = "whatsapp";

/// True when `code` is a WhatsApp companion payload, not a URL or a short token.
///
/// WhatsApp Web now issues five fields: reference, noise key, identity key,
/// adv secret, and a one-character client type. The older four-field form is
/// still accepted. A `wa.me` camera prefix and a FAQ suffix are stripped first.
pub(super) fn is_companion_code(code: &str) -> bool {
    let code = code.trim();
    if code.chars().any(char::is_whitespace) {
        return false;
    }
    let code = code
        .find("wa.me/settings/linked_devices#")
        .map(|at| &code[at + "wa.me/settings/linked_devices#".len()..])
        .unwrap_or(code);
    let mut parts: Vec<&str> = code.split(',').collect();
    if parts.last().is_some_and(|part| part.starts_with("https://faq.whatsapp.com/") || part.starts_with("http://faq.whatsapp.com/")) {
        parts.pop();
    }
    if parts.iter().any(|part| part.contains("://")) {
        return false;
    }
    if parts.len() != 4 && parts.len() != 5 {
        return false;
    }
    let reference = parts[0];
    if reference.len() < 4 || reference.len() > 400 || !reference.is_ascii() {
        return false;
    }
    for part in &parts[1..4] {
        let base64 = part.bytes().all(|byte| {
            matches!(byte, b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'+' | b'/' | b'=')
        });
        if !base64 || part.len() < 20 || part.len() > 400 {
            return false;
        }
    }
    parts.len() == 4 || (parts[4].len() == 1 && parts[4].chars().all(|ch| ch.is_ascii_alphanumeric()))
}

pub(super) fn session_file_exists() -> bool {
    std::fs::metadata(crate::util::product_home().join("gateway").join("whatsapp.db"))
        .map(|meta| meta.is_file() && meta.len() > 0)
        .unwrap_or(false)
}

pub(super) fn stop(mgr: &GatewayManager) {
    let _ = mgr.whatsapp_generation.fetch_add(1, Ordering::AcqRel);
    let previous = take_session(mgr);
    if let Some(session) = previous {
        session.handle.abort();
    }
}

fn take_session(mgr: &GatewayManager) -> Option<Session> {
    mgr.whatsapp_session
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .take()
}

fn session_dir() -> std::path::PathBuf {
    crate::util::product_home().join("gateway")
}

async fn delete_session_files() -> Result<(), String> {
    let dir = session_dir();
    for name in ["whatsapp.db", "whatsapp.db-wal", "whatsapp.db-shm"] {
        let path = dir.join(name);
        for _ in 0..15 {
            if !path.exists() {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if path.exists() {
            return Err("WhatsApp is still closing the old link. Press New code again.".into());
        }
    }
    Ok(())
}

/// `force` logs the phone out and deletes the saved session so WhatsApp issues a new code.
async fn release_session(mgr: &GatewayManager, force: bool) -> Result<(), String> {
    let previous = take_session(mgr);
    if let Some(session) = previous {
        if force {
            let client = session.handle.client();
            let _ = tokio::time::timeout(Duration::from_secs(6), client.logout()).await;
        }
        session.handle.abort();
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    if force {
        delete_session_files().await?;
    }
    Ok(())
}

async fn wait_for_code(mgr: &GatewayManager, generation: u64) -> Result<GatewayConnectionInfo, String> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(25);
    loop {
        if !current(mgr, generation) {
            return Ok(mgr.export_public(CHANNEL));
        }
        let info = mgr.export_public(CHANNEL);
        if info.qr_png_base64.is_some() {
            return Ok(info);
        }
        if matches!(info.state, GatewayState::Error) {
            return Err(info.error.unwrap_or_else(|| "WhatsApp did not issue a link code.".into()));
        }
        if matches!(info.state, GatewayState::Connected) {
            let mut info = info;
            info.qr_png_base64 = None;
            info.qr_uri = None;
            return Ok(info);
        }
        if matches!(info.state, GatewayState::Disconnected) {
            return Err(info.error.unwrap_or_else(|| "WhatsApp unlinked this computer. Press New code.".into()));
        }
        if tokio::time::Instant::now() >= deadline {
            let msg = "WhatsApp did not issue a link code. Press New code.".to_string();
            if current(mgr, generation) {
                mgr.set_state(CHANNEL, GatewayState::Error, Some(msg.clone()));
                mgr.emit_status(CHANNEL);
            }
            return Err(msg);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

pub(super) async fn begin(mgr: &Arc<GatewayManager>, force: bool) -> Result<GatewayConnectionInfo, String> {
    if !force {
        let state = mgr.export_public(CHANNEL).state;
        if matches!(state, GatewayState::Connected) {
            let mut info = mgr.export_public(CHANNEL);
            info.qr_png_base64 = None;
            info.qr_uri = None;
            return Ok(info);
        }
        if matches!(state, GatewayState::Connecting | GatewayState::AwaitingQrScan) {
            let generation = mgr.whatsapp_generation.load(Ordering::Acquire);
            return wait_for_code(mgr, generation).await;
        }
    }

    let generation = mgr.whatsapp_generation.fetch_add(1, Ordering::AcqRel) + 1;
    mgr.set_state(CHANNEL, GatewayState::Connecting, None);
    mgr.set_qr(CHANNEL, None, None);
    mgr.emit_status(CHANNEL);
    if let Err(error) = release_session(mgr, force).await {
        if current(mgr, generation) {
            mgr.set_state(CHANNEL, GatewayState::Error, Some(error.clone()));
            mgr.emit_status(CHANNEL);
        }
        return Err(error);
    }
    if !current(mgr, generation) {
        return Ok(mgr.export_public(CHANNEL));
    }

    let mgr_task = Arc::clone(mgr);
    tokio::spawn(async move {
        if let Err(error) = run_session(mgr_task.clone(), generation).await {
            if current(&mgr_task, generation) && !mgr_task.is_connected(CHANNEL) {
                mgr_task.set_state(CHANNEL, GatewayState::Error, Some(error));
                mgr_task.emit_status(CHANNEL);
            }
        }
    });

    wait_for_code(mgr, generation).await
}

async fn run_session(mgr: Arc<GatewayManager>, generation: u64) -> Result<(), String> {
    let db_path = session_db_path()?;
    let store = SqliteStore::new(&db_path)
        .await
        .map_err(|error| format!("WhatsApp session store failed: {error}"))?;

    let qr_mgr = Arc::clone(&mgr);
    let connected_mgr = Arc::clone(&mgr);
    let logout_mgr = Arc::clone(&mgr);
    let message_mgr = Arc::clone(&mgr);

    let bot = Bot::builder()
        .with_backend(store)
        .skip_history_sync()
        .on_qr_code(move |code, timeout| {
            let mgr = Arc::clone(&qr_mgr);
            async move {
                publish_qr(&mgr, generation, &code, timeout);
            }
        })
        .on_connected(move |client| {
            let mgr = Arc::clone(&connected_mgr);
            async move {
                mark_linked(&mgr, generation, &client);
            }
        })
        .on_logged_out(move |_event| {
            let mgr = Arc::clone(&logout_mgr);
            async move {
                if !current(&mgr, generation) {
                    return;
                }
                mgr.set_platform_user(CHANNEL, None, None);
                mgr.set_qr(CHANNEL, None, None);
                mgr.set_state(
                    CHANNEL,
                    GatewayState::Disconnected,
                    Some("WhatsApp unlinked this computer. Scan a new code from Linked devices.".into()),
                );
                mgr.emit_status(CHANNEL);
            }
        })
        .on_event({
            let mgr = Arc::clone(&mgr);
            move |event, _client| {
                let mgr = Arc::clone(&mgr);
                async move {
                    let expired = matches!(
                        event.as_ref(),
                        whatsapp_rust::types::events::Event::PairingQrCodesExhausted(_)
                    );
                    if !expired || !current(&mgr, generation) || mgr.is_connected(CHANNEL) {
                        return;
                    }
                    mgr.set_qr(CHANNEL, None, None);
                    mgr.set_state(
                        CHANNEL,
                        GatewayState::Error,
                        Some("This code expired. Press New code.".into()),
                    );
                    mgr.emit_status(CHANNEL);
                }
            }
        })
        .on_message(move |ctx| {
            let mgr = Arc::clone(&message_mgr);
            let text = ctx.message.text_content().map(str::to_string);
            let from_me = ctx.info.source.is_from_me;
            let sender = ctx.info.source.sender.to_string();
            let chat = ctx.info.source.chat.to_string();
            let own_phone = ctx.client.pn().map(|jid| jid.to_string()).unwrap_or_default();
            let own_lid = ctx.client.lid().map(|jid| jid.to_string()).unwrap_or_default();
            let push_name = ctx.info.push_name.clone();
            let message_id = ctx.info.id.clone();
            let sent_at = ctx.info.timestamp.timestamp();
            async move {
                accept_message(
                    &mgr,
                    generation,
                    text,
                    from_me,
                    sender,
                    chat,
                    own_phone,
                    own_lid,
                    push_name,
                    message_id,
                    sent_at,
                );
            }
        })
        .build()
        .await
        .map_err(|error| format!("WhatsApp link failed: {error}"))?;

    if !current(&mgr, generation) {
        return Ok(());
    }
    let handle = bot.spawn();
    if !current(&mgr, generation) {
        handle.abort();
        return Ok(());
    }
    let mut slot = mgr.whatsapp_session.lock().unwrap_or_else(|error| error.into_inner());
    if !current(&mgr, generation) {
        handle.abort();
        return Ok(());
    }
    *slot = Some(Session { handle });
    Ok(())
}

fn publish_qr(mgr: &GatewayManager, generation: u64, code: &str, _timeout: Duration) {
    if !current(mgr, generation) || mgr.is_connected(CHANNEL) {
        return;
    }
    let code = code.trim();
    // This callback only receives the payload WhatsApp asked us to draw.
    // A format check that rejects it leaves the panel blank.
    if code.is_empty() || code.contains("://") {
        mgr.set_state(
            CHANNEL,
            GatewayState::Error,
            Some("WhatsApp did not issue a linked-device code. Press New code.".into()),
        );
        mgr.emit_status(CHANNEL);
        return;
    }
    match generate_qr_png(code) {
        Ok(png) => {
            mgr.set_state(CHANNEL, GatewayState::AwaitingQrScan, None);
            mgr.set_qr(CHANNEL, Some(png), None);
            mgr.emit_status(CHANNEL);
        }
        Err(error) => {
            mgr.set_state(CHANNEL, GatewayState::Error, Some(error));
            mgr.emit_status(CHANNEL);
        }
    }
}

fn mark_linked(mgr: &GatewayManager, generation: u64, client: &whatsapp_rust::client::Client) {
    if !current(mgr, generation) {
        return;
    }
    let phone = client.pn().map(|jid| jid_user(&jid.to_string())).unwrap_or_default();
    let name = client.push_name();
    let name = name.trim();
    let label = match (name.is_empty(), phone.is_empty()) {
        (false, false) => format!("{name} ({phone})"),
        (false, true) => name.to_string(),
        (true, false) => format!("WhatsApp ({phone})"),
        (true, true) => "WhatsApp".to_string(),
    };
    let user_id = if phone.is_empty() { None } else { Some(phone) };
    mgr.set_platform_user(CHANNEL, Some(label), user_id);
    mgr.mark_connected(CHANNEL);
    mgr.set_qr(CHANNEL, None, None);
    mgr.emit_status(CHANNEL);
}

/// The chat with yourself. A message typed there is a task. A message sent to someone else is not.
pub(super) fn is_note_to_self(chat: &str, own_phone: &str, own_lid: &str) -> bool {
    if chat.contains("status@broadcast") || chat.contains("@g.us") || chat.contains("@broadcast") {
        return false;
    }
    let user = jid_user(chat);
    if user.is_empty() {
        return false;
    }
    let phone = jid_user(own_phone);
    let lid = jid_user(own_lid);
    (!phone.is_empty() && user == phone) || (!lid.is_empty() && user == lid)
}

/// Live tasks only. An offline history dump is not a new request.
pub(super) fn whatsapp_message_is_a_task(
    from_me: bool,
    chat: &str,
    own_phone: &str,
    own_lid: &str,
    sent_at: i64,
    now_secs: i64,
) -> bool {
    if chat.contains("status@broadcast") {
        return false;
    }
    if sent_at <= 0 {
        return false;
    }
    let age = now_secs.saturating_sub(sent_at);
    if age > 180 || sent_at > now_secs.saturating_add(120) {
        return false;
    }
    !from_me || is_note_to_self(chat, own_phone, own_lid)
}

fn accept_message(
    mgr: &GatewayManager,
    generation: u64,
    text: Option<String>,
    from_me: bool,
    sender: String,
    chat: String,
    own_phone: String,
    own_lid: String,
    push_name: String,
    message_id: String,
    sent_at: i64,
) {
    if !current(mgr, generation) || !mgr.is_connected(CHANNEL) {
        return;
    }
    let now_secs = (now_ms() / 1000) as i64;
    if !whatsapp_message_is_a_task(from_me, &chat, &own_phone, &own_lid, sent_at, now_secs) {
        return;
    }
    let Some(text) = text.filter(|value| !value.trim().is_empty()) else {
        return;
    };
    let phone = jid_user(&own_phone);
    let sender_id = if is_note_to_self(&chat, &own_phone, &own_lid) && !phone.is_empty() {
        phone
    } else {
        jid_user(&sender)
    };
    if sender_id.is_empty() {
        return;
    }
    let push_name = push_name.trim();
    let sender_display = if push_name.is_empty() {
        sender_id.clone()
    } else {
        format!("{} ({sender_id})", crate::gateway_connections::plain_person_name(push_name))
    };
    mgr.msg_counter(CHANNEL).fetch_add(1, Ordering::Relaxed);
    mgr.push_inbox(IncomingGatewayMessage {
        channel_id: CHANNEL.to_string(),
        sender_id,
        sender_display,
        text,
        chat_id: chat,
        timestamp_ms: if sent_at > 0 { (sent_at as u64).saturating_mul(1000) } else { now_ms() },
        platform_message_id: Some(message_id),
    });
    mgr.sync_msg_counter(CHANNEL);
    mgr.emit_status(CHANNEL);
}

fn current(mgr: &GatewayManager, generation: u64) -> bool {
    mgr.whatsapp_generation.load(Ordering::Acquire) == generation
}

fn jid_user(jid: &str) -> String {
    let user = jid.split('@').next().unwrap_or(jid);
    user.split(':').next().unwrap_or(user).trim().to_string()
}

/// A full WhatsApp chat id, or a phone number saved as the owner.
pub(super) fn chat_jid(chat_id: &str) -> Result<Jid, String> {
    let raw = chat_id.trim();
    if raw.is_empty() {
        return Err("WhatsApp needs a chat id.".into());
    }
    if raw.contains('@') {
        return Jid::from_str(raw).map_err(|error| format!("WhatsApp chat id is not a phone or chat: {error}"));
    }
    let digits: String = raw.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.len() < 8 || digits.len() > 15 {
        return Err("WhatsApp needs the phone number or the chat id from the incoming message.".into());
    }
    Ok(Jid::pn(digits))
}

/// Send plain text through the linked device. The caller already checked Connected.
pub(super) async fn send_text(mgr: &GatewayManager, chat_id: &str, text: &str) -> Result<String, String> {
    let body = text.trim();
    if body.is_empty() {
        return Err("Write the message first.".into());
    }
    let jid = chat_jid(chat_id)?;
    let client = {
        let slot = mgr.whatsapp_session.lock().unwrap_or_else(|error| error.into_inner());
        slot.as_ref()
            .map(|session| session.handle.client())
            .ok_or_else(|| "WhatsApp is not linked. Scan a code from Linked devices.".to_string())?
    };
    client
        .send_text(jid, body)
        .await
        .map_err(|error| format!("WhatsApp send failed: {error}"))?;
    Ok(format!("Message sent to WhatsApp {chat_id}"))
}

fn session_db_path() -> Result<String, String> {
    let dir = session_dir();
    std::fs::create_dir_all(&dir).map_err(|error| format!("WhatsApp session folder failed: {error}"))?;
    Ok(dir.join("whatsapp.db").to_string_lossy().replace('\\', "/"))
}
