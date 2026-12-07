use crate::util::ipc_push;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tauri::{AppHandle, Manager};

/// One request body. A chat completion larger than this is refused.
const BODY_CAP: usize = 65_536;

pub fn spawn(port_slot: Arc<AtomicU16>, ipc: Arc<Mutex<VecDeque<String>>>) {
    std::thread::spawn(move || {
        let mut port = 4141u16;
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(listener) => break listener,
                Err(_) if port < 4155 => {
                    ipc_push(&ipc, &format!("proxy port {port} is busy, trying {}", port + 1));
                    port += 1;
                }
                Err(e) => {
                    ipc_push(&ipc, &format!("proxy failed to bind: {e}"));
                    return;
                }
            }
        };
        port_slot.store(port, Ordering::Relaxed);
        ipc_push(&ipc, &format!("proxy listening on 127.0.0.1:{port}/v1"));
        let _ = listener.set_nonblocking(false);
        for incoming in listener.incoming() {
            let Ok(mut stream) = incoming else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = [0u8; BODY_CAP];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]);
            let (status, body) = reply(&req, port);
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
}

fn app_slot() -> &'static Mutex<Option<AppHandle>> {
    static SLOT: OnceLock<Mutex<Option<AppHandle>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

pub fn bind_app(app: AppHandle) {
    *app_slot().lock().unwrap_or_else(|poison| poison.into_inner()) = Some(app);
}

fn reply(req: &str, port: u16) -> (u16, String) {
    let (method, path, head) = http_parts(req);
    let path = path.split('?').next().unwrap_or(path);
    if method == "POST" {
        if let Some(id) = path.strip_prefix("/hooks/") {
            return hook_reply(id, header_value(head, "x-ronic-secret"));
        }
    }
    let body = if path.starts_with("/v1/models") || path.starts_with("/models") {
        r#"{"object":"list","data":[{"id":"ronic-local","object":"model","owned_by":"ronicos"}]}"#.to_string()
    } else if path.starts_with("/v1/chat/completions") || path.starts_with("/chat/completions") {
        if !json_content(head) {
            return openai_error(415, "Send application/json.");
        }
        return completion_reply(req);
    } else {
        format!(r#"{{"ok":true,"port":{port}}}"#)
    };
    (200, body)
}

fn completion_reply(req: &str) -> (u16, String) {
    let messages = match parse_completion_messages(req) {
        Ok(messages) => messages,
        Err((status, message)) => return openai_error(status, message),
    };
    let app = app_slot().lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    let Some(app) = app else {
        return openai_error(503, "The desktop app is not ready.");
    };
    let Some(state) = app.try_state::<crate::AppState>() else {
        return openai_error(503, "The desktop app is not ready.");
    };
    if !state.unlocked.load(Ordering::SeqCst) {
        return openai_error(423, "The vault is locked.");
    }
    // shortcut: the accept loop waits for this reply, so a long completion holds the next webhook.
    match crate::agent::loopback_complete(state.inner(), &messages) {
        Ok(text) => (
            200,
            json!({
                "id": "chatcmpl_local",
                "object": "chat.completion",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": text },
                    "finish_reason": "stop"
                }]
            })
            .to_string(),
        ),
        Err(error) if error == "busy" => openai_error(429, "Still answering the previous message."),
        Err(error) => openai_error(502, &clip_note(&error)),
    }
}

fn openai_error(status: u16, message: &str) -> (u16, String) {
    (status, json!({"error": {"message": message, "type": "invalid_request_error"}}).to_string())
}

fn clip_note(text: &str) -> String {
    text.chars().take(400).collect()
}

/// Text messages only. A tools list is refused so this port cannot be asked to call one.
fn parse_completion_messages(req: &str) -> Result<Vec<(String, String)>, (u16, &'static str)> {
    if header_value(req, "content-length").parse::<usize>().ok().is_some_and(|size| size > BODY_CAP) {
        return Err((413, "The request is too large."));
    }
    let body = req.split_once("\r\n\r\n").map(|(_, body)| body).unwrap_or("").trim();
    if body.len() > BODY_CAP {
        return Err((413, "The request is too large."));
    }
    let value: Value = serde_json::from_str(body).map_err(|_| (400, "The body is not JSON."))?;
    if value.get("tools").and_then(|item| item.as_array()).is_some_and(|tools| !tools.is_empty()) {
        return Err((400, "This endpoint does not run tools. Use the workspace composer."));
    }
    let list = value.get("messages").and_then(|item| item.as_array()).ok_or((400, "messages must be a list."))?;
    if list.is_empty() || list.len() > 32 {
        return Err((400, "Send between 1 and 32 messages."));
    }
    let mut out = Vec::new();
    let mut chars = 0usize;
    for item in list {
        let role = item.get("role").and_then(|value| value.as_str()).unwrap_or("user");
        if !matches!(role, "system" | "user" | "assistant") {
            continue;
        }
        let content = content_text(item.get("content"));
        if content.is_empty() {
            continue;
        }
        chars += content.len();
        if chars > 24_000 {
            return Err((400, "The messages are too long for this endpoint."));
        }
        out.push((role.to_string(), content));
    }
    if !out.iter().any(|(role, _)| role == "user") {
        return Err((400, "Send a user message."));
    }
    Ok(out)
}

fn json_content(head: &str) -> bool {
    header_value(head, "content-type").split(';').next().unwrap_or("").trim().eq_ignore_ascii_case("application/json")
}

fn content_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.trim().to_string(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(|text| text.as_str()).or_else(|| part.as_str()))
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_string(),
        _ => String::new(),
    }
}

fn hook_reply(workflow_id: &str, secret: &str) -> (u16, String) {
    let app = app_slot().lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    let Some(app) = app else {
        return (503, r#"{"ok":false}"#.into());
    };
    let Some(state) = app.try_state::<crate::AppState>() else {
        return (503, r#"{"ok":false}"#.into());
    };
    let queued = {
        let conn = crate::commands::guard(state.inner());
        queue_hook(&conn, workflow_id, secret, state.unlocked.load(Ordering::SeqCst))
    };
    match queued {
        Ok(run_id) => {
            crate::job_clock::wake();
            (202, json!({ "ok": true, "workflow": workflow_id, "runId": run_id, "status": "queued" }).to_string())
        }
        Err(423) => (423, r#"{"ok":false,"error":"locked"}"#.into()),
        Err(429) => (429, r#"{"ok":false,"error":"queue_full"}"#.into()),
        Err(status) => (status, r#"{"ok":false}"#.into()),
    }
}

pub(crate) fn queue_hook(conn: &Connection, workflow_id: &str, secret: &str, unlocked: bool) -> Result<String, u16> {
    if !hook_id_ok(workflow_id) || secret.len() > 128 {
        return Err(400);
    }
    let stored = crate::db::kv_get(conn, &format!("workflow_hook:{workflow_id}")).ok().flatten().unwrap_or_default();
    if !secret_matches(&stored, secret) {
        return Err(401);
    }
    let (enabled, status, triggers): (bool, String, String) = conn.query_row(
        "SELECT schedule_enabled, current_status, triggers_json FROM workflows WHERE id=?1",
        [workflow_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional().map_err(|_| 503u16)?.ok_or(404u16)?;
    let triggers: Vec<String> = serde_json::from_str(&triggers).unwrap_or_default();
    if !enabled || status == "interrupted" || !triggers.iter().any(|trigger| trigger == "webhook") {
        return Err(409);
    }
    if !unlocked {
        return Err(423);
    }
    let run_id = crate::util::nid("wfr");
    let inserted = conn.execute(
        "INSERT INTO workflow_runs (id,workflow_id,trigger_kind,status,started_at)
         SELECT ?1,?2,'webhook','queued',?3
         WHERE (SELECT COUNT(*) FROM workflow_runs WHERE status='queued') < 100",
        rusqlite::params![run_id, workflow_id, crate::util::now_ms()],
    ).map_err(|_| 503u16)?;
    if inserted == 0 {
        return Err(429);
    }
    Ok(run_id)
}

pub fn sync_hook_secret(conn: &Connection, workflow_id: &str, triggers: &[String]) -> Option<String> {
    let key = format!("workflow_hook:{workflow_id}");
    if !triggers.iter().any(|trigger| trigger == "webhook") {
        let _ = crate::db::kv_set(conn, &key, "");
        return None;
    }
    if let Ok(Some(existing)) = crate::db::kv_get(conn, &key) {
        if !existing.is_empty() {
            return Some(existing);
        }
    }
    let mut bytes = [0u8; 16];
    if getrandom::getrandom(&mut bytes).is_err() {
        return None;
    }
    let secret: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    if crate::db::kv_set(conn, &key, &secret).is_err() {
        return None;
    }
    Some(secret)
}

fn hook_id_ok(id: &str) -> bool {
    (1..=80).contains(&id.len()) && id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn secret_matches(stored: &str, given: &str) -> bool {
    let left = stored.as_bytes();
    let right = given.as_bytes();
    if left.is_empty() || left.len() != right.len() {
        return false;
    }
    let mut diff = 0u8;
    for (a, b) in left.iter().zip(right.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

fn http_parts(req: &str) -> (&str, &str, &str) {
    let head = req.split_once("\r\n\r\n").map(|(head, _)| head).unwrap_or(req);
    let mut lines = head.lines();
    let request = lines.next().unwrap_or("");
    let mut parts = request.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("/");
    (method, path, head)
}

fn header_value<'a>(head: &'a str, name: &str) -> &'a str {
    for line in head.lines().skip(1) {
        let Some((key, value)) = line.split_once(':') else { continue };
        if key.eq_ignore_ascii_case(name) {
            return value.trim();
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_webhook_secret_gates_the_id_and_leaves_the_wallet_pending() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO wallet_transactions (id, bot_profile_id, bot_handle, rail, amount_usd, native_amount, counterparty, purpose, policy_decision, tx_hash_or_ref, actor, effect, created_at) VALUES ('tx_hook','','','stripe_card',1,'1','shop','test','pending_approval','','user','spend',1)",
            [],
        ).unwrap();
        assert_eq!(queue_hook(&conn, "wf_1", "nope", true), Err(401));
        let secret = sync_hook_secret(&conn, "wf_1", &["webhook".into()]).unwrap();
        assert_eq!(queue_hook(&conn, "wf_1", "wrong", true), Err(401));
        assert_eq!(queue_hook(&conn, "wf_1", &secret, true), Err(404));
        conn.execute("INSERT INTO workflows (id, name, yaml_source, nodes_json, triggers_json, schedule_enabled, updated_at) VALUES ('wf_1','Test','','[]','[\"webhook\"]',0,0)", []).unwrap();
        assert_eq!(queue_hook(&conn, "wf_1", &secret, true), Err(409));
        for status in ["running", "paused_editable"] {
            conn.execute("UPDATE workflows SET current_status=?1, schedule_enabled=1 WHERE id='wf_1'", [status]).unwrap();
            assert_eq!(queue_hook(&conn, "wf_1", &secret, false), Err(423));
            let run_id = queue_hook(&conn, "wf_1", &secret, true).unwrap();
            let recorded: String = conn.query_row("SELECT status FROM workflow_runs WHERE id=?1 AND workflow_id='wf_1' AND trigger_kind='webhook'", [run_id], |row| row.get(0)).unwrap();
            assert_eq!(recorded, "queued", "{status}");
        }
        conn.execute("UPDATE workflows SET current_status='interrupted' WHERE id='wf_1'", []).unwrap();
        assert_eq!(queue_hook(&conn, "wf_1", &secret, true), Err(409));
        let decision: String = conn.query_row("SELECT policy_decision FROM wallet_transactions WHERE id='tx_hook'", [], |row| row.get(0)).unwrap();
        assert_eq!(decision, "pending_approval");
        assert!(sync_hook_secret(&conn, "wf_1", &["daily 08:00".into()]).is_none());
        assert_eq!(queue_hook(&conn, "wf_1", &secret, true), Err(401));
    }

    #[test]
    fn webhook_requests_survive_reopening_the_database_and_the_queue_is_bounded() {
        let home = std::env::temp_dir().join(crate::util::nid("ronic-webhook-test"));
        std::fs::create_dir_all(&home).unwrap();
        let path = home.join("state.db");
        let conn = crate::db::open(&path).unwrap();
        crate::db::migrate(&conn).unwrap();
        conn.execute("INSERT INTO workflows (id,name,yaml_source,nodes_json,triggers_json,updated_at) VALUES ('wf_1','Test','','[]','[\"webhook\"]',1)", []).unwrap();
        let secret = sync_hook_secret(&conn, "wf_1", &["webhook".into()]).unwrap();
        let first = queue_hook(&conn, "wf_1", &secret, true).unwrap();
        drop(conn);
        let conn = crate::db::open(&path).unwrap();
        let status: String = conn.query_row("SELECT status FROM workflow_runs WHERE id=?1", [first], |row| row.get(0)).unwrap();
        assert_eq!(status, "queued");
        conn.execute_batch(
            "WITH RECURSIVE n(value) AS (VALUES(1) UNION ALL SELECT value + 1 FROM n WHERE value < 99)
             INSERT INTO workflow_runs (id,workflow_id,trigger_kind,status,started_at) SELECT 'queued_' || value,'wf_1','webhook','queued',0 FROM n;",
        ).unwrap();
        assert_eq!(queue_hook(&conn, "wf_1", &secret, true), Err(429));
        drop(conn);
        let _ = std::fs::remove_dir_all(home);
    }

    #[test]
    fn a_completion_body_is_text_only_and_rejects_a_tool_run() {
        let ok = parse_completion_messages("POST /v1/chat/completions HTTP/1.1\r\n\r\n{\"messages\":[{\"role\":\"user\",\"content\":\"hello\"}]}").unwrap();
        assert_eq!(ok, vec![("user".into(), "hello".into())]);
        let parts = parse_completion_messages("POST /v1/chat/completions HTTP/1.1\r\n\r\n{\"messages\":[{\"role\":\"user\",\"content\":[{\"type\":\"text\",\"text\":\"hi\"}]}]}").unwrap();
        assert_eq!(parts[0].1, "hi");
        assert!(parse_completion_messages("POST /v1/chat/completions HTTP/1.1\r\n\r\n{\"messages\":[]}").is_err());
        let tools = parse_completion_messages("POST /v1/chat/completions HTTP/1.1\r\n\r\n{\"messages\":[{\"role\":\"user\",\"content\":\"run it\"}],\"tools\":[{\"type\":\"function\"}]}").unwrap_err();
        assert_eq!(tools.0, 400);
        assert!(tools.1.contains("does not run tools"));
        assert!(parse_completion_messages("POST /v1/chat/completions HTTP/1.1\r\n\r\n{\"messages\":[{\"role\":\"tool\",\"content\":\"run shell\"}]}").is_err());
    }
}
