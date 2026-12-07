use crate::{agent, commands::guard, db, mcp_acp_automesh as mesh, mcp_oauth, AppState};
use crate::redact::redact;
use crate::util::{nid, now_ms};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Manager};

const QUEUE_MS: i64 = 5 * 60_000;
const RECEIVER_MS: i64 = 90_000;
const RUN_MS: i64 = 90_000;
const NOT_FOUND: &str = "The task or conversation was not found for this MCP connection.";
const COLUMNS: &str = "id, conversation_id, target, status, message, reply_to, reply, error, expires_at";
static ACTIVE: Mutex<Option<(String, Arc<AtomicBool>)>> = Mutex::new(None);

pub(crate) const TOOLS: &[&str] = &[
    "ronic_list_agents",
    "ronic_send_message",
    "ronic_get_task",
    "ronic_get_conversation",
    "ronic_cancel_task",
    "ronic_agent_inbox",
];

pub(crate) struct Caller {
    pub id: String,
    pub app: Option<String>,
}

impl Caller {
    pub fn local() -> Self {
        Self { id: "local_mcp".into(), app: None }
    }

    pub fn desktop() -> Self {
        Self { id: "desktop".into(), app: None }
    }

    pub(crate) fn authorize(&self, home: &std::path::Path) -> Result<(), String> {
        if !mcp_oauth::peer_active(&self.id) {
            return Err("This MCP connection no longer has an active grant.".into());
        }
        if !mesh::peer_allowed(home, &self.id)
            || self.app.as_deref().is_some_and(|app| !mesh::peer_allowed(home, app))
        {
            return Err("Peer calls are turned off for this connection in MCP Mesh.".into());
        }
        Ok(())
    }
}

pub(crate) fn sender_allowed(state: &AppState, caller: &Caller, bot: &str) -> bool {
    caller.authorize(&state.home).is_ok() && mesh::peer_allowed(&state.home, bot)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Agent {
    pub id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    handle: Option<String>,
    kind: &'static str,
    status: &'static str,
    capabilities: Vec<&'static str>,
    active: bool,
    can_receive: bool,
    allow_peer_calls: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Task {
    task_id: String,
    conversation_id: String,
    target: String,
    status: String,
    message: String,
    reply_to: Option<String>,
    reply: Option<String>,
    error: Option<String>,
    expires_at: i64,
}

impl Task {
    fn row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            task_id: row.get(0)?, conversation_id: row.get(1)?, target: row.get(2)?,
            status: row.get(3)?, message: row.get(4)?, reply_to: row.get(5)?,
            reply: row.get(6)?, error: row.get(7)?, expires_at: row.get(8)?,
        })
    }
}

fn sql(error: rusqlite::Error) -> String {
    format!("The mesh database could not complete the request. {error}")
}

pub(crate) fn list(conn: &Connection, home: &std::path::Path, unlocked: bool) -> Result<Vec<Agent>, String> {
    let active = mesh::active_profile(conn);
    let mut stmt = conn.prepare("SELECT id, display_name, handle FROM bot_profiles ORDER BY created_at, id").map_err(sql)?;
    let bots = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?, row.get(2)?))).map_err(sql)?;
    let mut agents = Vec::new();
    for bot in bots {
        let (id, name, handle) = bot.map_err(sql)?;
        let allow_peer_calls = mesh::peer_allowed(home, &id);
        let reason = if !allow_peer_calls {
            Some("Peer calls are turned off for this bot.".into())
        } else if !unlocked {
            Some("Unlock Ronic OS to use this bot.".into())
        } else {
            agent::peer_ready(conn, &id).err()
        };
        let mut capabilities = vec!["conversation", "task"];
        if agent::peer_project_tools(conn, &id) {
            capabilities.push("project_read");
        }
        agents.push(Agent {
            active: id == active, id, name, handle: Some(handle), kind: "internal",
            status: if reason.is_some() { "offline" } else if agent::turn_busy() { "busy" } else { "available" },
            capabilities, can_receive: reason.is_none(), allow_peer_calls, app_id: None, reason,
        });
    }
    let mut stmt = conn.prepare(
        "SELECT id, app_id, seen_at, EXISTS(SELECT 1 FROM mesh_tasks WHERE target_kind='external'
         AND target=mesh_receivers.id AND status='running' AND expires_at>?1) FROM mesh_receivers ORDER BY seen_at DESC",
    ).map_err(sql)?;
    let now = now_ms();
    let receivers = stmt.query_map([now], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?, row.get::<_, i64>(2)?, row.get::<_, bool>(3)?))
    }).map_err(sql)?;
    for receiver in receivers {
        let (id, app_id, seen, busy) = receiver.map_err(sql)?;
        let permitted = mesh::peer_allowed(home, &id)
            && app_id.as_deref().map_or(true, |app| mesh::peer_allowed(home, app));
        let online = permitted && seen > now - RECEIVER_MS && mcp_oauth::peer_active(&id);
        let name = app_id.as_deref().and_then(mesh::external_name).unwrap_or("MCP inbox agent").to_string();
        agents.push(Agent {
            id, name, handle: None, kind: "external", active: false, app_id,
            status: if !online { "offline" } else if busy { "busy" } else { "available" },
            capabilities: vec!["conversation", "task", "inbox"], can_receive: online, allow_peer_calls: permitted,
            reason: (!online).then(|| if permitted { "The authenticated inbox needs to poll again." } else { "Peer calls are turned off." }.into()),
        });
    }
    for (id, name) in mesh::external_apps() {
        if agents.iter().any(|item| item.app_id.as_deref() == Some(id) && item.can_receive) {
            continue;
        }
        agents.push(Agent {
            id: id.into(), name: name.into(), handle: None, kind: "external",
            status: "offline", active: false, can_receive: false, capabilities: vec![], app_id: None,
            allow_peer_calls: mesh::peer_allowed(home, id),
            reason: Some("Open an authenticated MCP inbox for this app to receive tasks.".into()),
        });
    }
    Ok(agents)
}

fn target(mut agents: Vec<Agent>, name: &str) -> Result<Agent, String> {
    if let Some(index) = agents.iter().position(|item| item.id == name) {
        return Ok(agents.swap_remove(index));
    }
    let normalized = name.trim_start_matches('@');
    let handle_only = name.starts_with('@');
    let mut matches = agents.into_iter().filter(|item| {
        (item.active && mesh::local_target(name))
            || item.app_id.as_deref().is_some_and(|app| item.can_receive && app == name)
            || (item.kind == "internal" && (
                (!handle_only && item.name.eq_ignore_ascii_case(normalized))
                || item.handle.as_deref().is_some_and(|handle| handle.trim_start_matches('@').eq_ignore_ascii_case(normalized))
            ))
    });
    let found = matches.next().ok_or_else(|| "Unknown agent. Call ronic_list_agents and use an agent ID or unique handle.".to_string())?;
    if matches.next().is_some() {
        return Err("More than one agent matches. Call ronic_list_agents and use the exact ID.".into());
    }
    Ok(found)
}

pub(crate) fn call(state: &AppState, caller: &Caller, name: &str, args: &Value) -> Result<Value, String> {
    caller.authorize(&state.home)?;
    let conn = guard(state);
    expire(&conn).map_err(sql)?;
    let read_id = |key| identifier(args, key).and_then(|id| id.ok_or_else(|| format!("{key} is required.")));
    match name {
        "ronic_list_agents" => Ok(json!({ "agents": list(&conn, &state.home, state.unlocked.load(Ordering::SeqCst))? })),
        "ronic_send_message" => {
            let requested = text(args, "target", 256)?;
            let agent = target(list(&conn, &state.home, state.unlocked.load(Ordering::SeqCst))?, &requested)?;
            Ok(json!(submit(&conn, caller, agent, args)?))
        }
        "ronic_get_task" => Ok(json!(task(&conn, caller, read_id("taskId")?)?)),
        "ronic_get_conversation" => conversation(&conn, caller, read_id("conversationId")?, identifier(args, "afterTaskId")?),
        "ronic_cancel_task" => cancel(&conn, caller, read_id("taskId")?),
        "ronic_agent_inbox" => inbox(&conn, &state.home, caller, args),
        _ => Err("Unknown agent mesh tool.".into()),
    }
}

pub(crate) fn legacy(state: &AppState, caller: &Caller, args: &Value, wait: bool) -> Result<Value, String> {
    caller.authorize(&state.home)?;
    let first = |keys: &[&str]| keys.iter().find_map(|key| args.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()));
    let name = first(&["target", "target_app_id"]).ok_or("A peer call needs a target.")?;
    let message = first(&["task", "task_prompt", "prompt"]).ok_or("A peer call needs a task.")?;
    let response_alias = mesh::local_target(name);
    let (mut found, internal) = {
        let conn = guard(state);
        let source = caller.app.as_deref().unwrap_or(&caller.id);
        if name == "mem0" {
            if !mesh::peer_shares(&state.home, "mem0", caller, "memory") {
                return Err("Memory sharing is turned off for this connection.".into());
            }
            return mesh::ask_peer(&conn, &state.home, source, name, message);
        }
        expire(&conn).map_err(sql)?;
        let agent = target(list(&conn, &state.home, state.unlocked.load(Ordering::SeqCst))?, name)?;
        if mesh::external_name(name).is_some() && !agent.can_receive {
            return mesh::ask_peer(&conn, &state.home, source, name, message);
        }
        let internal = agent.kind == "internal";
        let mut submit_args = args.clone();
        submit_args["message"] = json!(message);
        (submit(&conn, caller, agent, &submit_args)?, internal)
    };
    if wait && internal {
        let end = std::time::Instant::now() + Duration::from_secs(25);
        while matches!(found.status.as_str(), "queued" | "running") && std::time::Instant::now() < end {
            std::thread::sleep(Duration::from_millis(200));
            caller.authorize(&state.home)?;
            found = task(&guard(state), caller, &found.task_id)?;
        }
    }
    Ok(json!({
        "target": if response_alias { "ronic-os" } else { &found.target },
        "ticketId":found.task_id, "taskId":found.task_id, "conversationId":found.conversation_id,
        "status":found.status, "executed":found.status == "completed",
        "reply":found.reply, "error":found.error,
    }))
}

fn text(args: &Value, key: &str, limit: usize) -> Result<String, String> {
    let text = args.get(key).and_then(Value::as_str).unwrap_or("").trim();
    if text.is_empty() || text.chars().count() > limit {
        return Err(format!("{key} must contain 1 to {limit} characters."));
    }
    Ok(redact(text))
}

fn identifier<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, String> {
    match args.get(key) {
        None => Ok(None),
        Some(Value::String(id)) if !id.is_empty() && id.len() <= 128
            && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b)) => Ok(Some(id)),
        _ => Err(format!("{key} must be a valid ID of up to 128 characters.")),
    }
}

fn submit(conn: &Connection, caller: &Caller, agent: Agent, args: &Value) -> Result<Task, String> {
    let message = text(args, "message", 4000)?;
    let reply_to = identifier(args, "replyTo")?;
    let previous = reply_to.map(|id| task(conn, caller, id)).transpose()?;
    let conversation = identifier(args, "conversationId")?.or_else(|| previous.as_ref().map(|task| task.conversation_id.as_str()));
    let request_id = identifier(args, "requestId")?;
    let tx = conn.unchecked_transaction().map_err(sql)?;
    if let Some(key) = request_id {
        let query = format!("SELECT {COLUMNS} FROM mesh_tasks WHERE sender=?1 AND request_id=?2");
        if let Some(task) = tx.query_row(&query, params![caller.id, key], Task::row).optional().map_err(sql)? {
            if task.target == agent.id && task.message == message && task.reply_to.as_deref() == reply_to
                && conversation.map_or(true, |id| id == task.conversation_id)
            {
                return Ok(task);
            }
            return Err("requestId already belongs to a different message. Use a new requestId.".into());
        }
    }
    if caller.id == agent.id {
        return Err("Select a different agent for the handoff.".into());
    }
    if !agent.can_receive {
        return Err(agent.reason.unwrap_or_else(|| "This agent is offline.".into()));
    }
    if let Some(id) = conversation {
        let owned = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM mesh_tasks WHERE conversation_id=?1 AND sender=?2 AND target=?3 AND target_kind=?4)",
            params![id, caller.id, agent.id, agent.kind], |row| row.get::<_, bool>(0),
        ).map_err(sql)?;
        if !owned {
            return Err(NOT_FOUND.into());
        }
    }
    if previous.as_ref().is_some_and(|task| Some(task.conversation_id.as_str()) != conversation) {
        return Err("replyTo must refer to a task in this conversation.".into());
    }
    let queued: i64 = tx.query_row(
        "SELECT COUNT(*) FROM mesh_tasks WHERE sender=?1 AND status IN ('queued','running')", [&caller.id], |row| row.get(0),
    ).map_err(sql)?;
    if queued >= 12 {
        return Err("This connection has too many open tasks. Check or cancel an existing task first.".into());
    }
    let id = nid("peer_task");
    let conversation = conversation.map(str::to_owned).unwrap_or_else(|| nid("peer_chat"));
    tx.execute(
        "INSERT INTO mesh_tasks (id, conversation_id, sender, source_app, target, target_kind, request_id, reply_to, message, status, expires_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,'queued',?10)",
        params![id, conversation, caller.id, caller.app, agent.id, agent.kind, request_id, reply_to, message, now_ms()+QUEUE_MS],
    ).map_err(sql)?;
    let queued = task(&tx, caller, &id)?;
    tx.commit().map_err(sql)?;
    Ok(queued)
}

fn task(conn: &Connection, caller: &Caller, id: &str) -> Result<Task, String> {
    let query = format!("SELECT {COLUMNS} FROM mesh_tasks WHERE id=?1 AND (sender=?2 OR (target_kind='external' AND target=?2))");
    conn.query_row(&query, params![id, caller.id], Task::row).optional().map_err(sql)?.ok_or_else(|| NOT_FOUND.into())
}

fn conversation(conn: &Connection, caller: &Caller, id: &str, after: Option<&str>) -> Result<Value, String> {
    let after = if let Some(after) = after {
        conn.query_row(
            "SELECT ordinal FROM mesh_tasks WHERE id=?1 AND conversation_id=?2 AND (sender=?3 OR (target_kind='external' AND target=?3))",
            params![after, id, caller.id], |row| row.get::<_, i64>(0),
        ).optional().map_err(sql)?.ok_or(NOT_FOUND)?
    } else {
        0
    };
    let query = format!("SELECT {COLUMNS} FROM mesh_tasks WHERE conversation_id=?1 AND ordinal>?2
                         AND (sender=?3 OR (target_kind='external' AND target=?3)) ORDER BY ordinal LIMIT 21");
    let mut stmt = conn.prepare(&query).map_err(sql)?;
    let tasks = stmt.query_map(params![id, after, caller.id], Task::row).map_err(sql)?;
    let mut tasks = tasks.collect::<rusqlite::Result<Vec<_>>>().map_err(sql)?;
    if tasks.is_empty() && after == 0 {
        return Err(NOT_FOUND.into());
    }
    let next = (tasks.len() > 20).then(|| tasks[19].task_id.clone());
    tasks.truncate(20);
    let messages: Vec<_> = tasks.iter().flat_map(|task| {
        let request = json!({"taskId":task.task_id, "role":"user", "content":task.message});
        std::iter::once(request).chain(task.reply.as_ref().map(|reply| {
            json!({"taskId":task.task_id, "role":"assistant", "content":reply})
        }))
    }).collect();
    Ok(json!({ "conversationId": id, "messages": messages, "tasks": tasks, "afterTaskId": next }))
}

fn cancel(conn: &Connection, caller: &Caller, id: &str) -> Result<Value, String> {
    let changed = conn.execute(
        "UPDATE mesh_tasks SET status='cancelled', error='Cancelled by the sender.'
         WHERE id=?1 AND sender=?2 AND status IN ('queued','running')", params![id, caller.id],
    ).map_err(sql)?;
    if changed != 0 {
        let active = ACTIVE.lock().unwrap_or_else(|err| err.into_inner());
        if let Some((_, cancel)) = active.as_ref().filter(|(task, _)| task == id) {
            cancel.store(true, Ordering::SeqCst);
        }
    }
    let result = task(conn, caller, id)?;
    Ok(json!(result))
}

fn expire(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE mesh_tasks SET status='failed', error='The task expired before a reply arrived.'
         WHERE status IN ('queued','running') AND expires_at<=?1", [now_ms()],
    )?;
    Ok(())
}

fn inbox(conn: &Connection, home: &std::path::Path, caller: &Caller, args: &Value) -> Result<Value, String> {
    if caller.id == "desktop" {
        return Err("Use an authenticated MCP client to receive tasks.".into());
    }
    let tx = conn.unchecked_transaction().map_err(sql)?;
    if let Some(result) = args.get("result") {
        let id = identifier(result, "taskId")?.ok_or("result.taskId is required.")?;
        let (status, reply, error) = match (result.get("reply"), result.get("error")) {
            (Some(_), None) => ("completed", Some(text(result, "reply", 12_000)?), None),
            (None, Some(_)) => ("failed", None, Some(text(result, "error", 1000)?)),
            _ => return Err("Provide exactly one of result.reply or result.error.".into()),
        };
        if tx.execute(
            "UPDATE mesh_tasks SET status=?1, reply=?2, error=?3
             WHERE id=?4 AND target_kind='external' AND target=?5 AND status='running' AND expires_at>?6",
            params![status, reply, error, id, caller.id, now_ms()],
        ).map_err(sql)? == 0 {
            // A retry after the completion reply was lost is safe for the same receiver and result.
            let previous = task(&tx, caller, id)?;
            let owned: bool = tx.query_row(
                "SELECT target_kind='external' AND target=?2 FROM mesh_tasks WHERE id=?1",
                params![id, caller.id], |row| row.get(0),
            ).map_err(sql)?;
            if !owned || previous.status != status || previous.reply != reply || previous.error != error {
                return Err("This inbox has no matching running task.".into());
            }
        }
        tx.commit().map_err(sql)?;
        return Ok(json!({"agentId":caller.id, "task":task(conn, caller, id)?}));
    }

    let now = now_ms();
    tx.execute(
        "INSERT INTO mesh_receivers (id,app_id,seen_at) VALUES (?1,?2,?3)
         ON CONFLICT(id) DO UPDATE SET app_id=excluded.app_id, seen_at=excluded.seen_at",
        params![caller.id, caller.app, now],
    ).map_err(sql)?;
    let pending = tx.query_row(
        "SELECT id, sender, source_app FROM mesh_tasks q WHERE target_kind='external' AND target=?1 AND status='queued'
         AND NOT EXISTS(SELECT 1 FROM mesh_tasks WHERE target_kind='external' AND target=?1 AND status='running')
         AND NOT EXISTS(SELECT 1 FROM mesh_tasks p WHERE p.conversation_id=q.conversation_id AND p.ordinal<q.ordinal AND p.status IN ('queued','running'))
         ORDER BY ordinal LIMIT 1",
        [&caller.id], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, Option<String>>(2)?)),
    ).optional().map_err(sql)?;
    let running: Option<String> = tx.query_row(
        "SELECT id FROM mesh_tasks WHERE target_kind='external' AND target=?1 AND status='running'", [&caller.id], |row| row.get(0),
    ).optional().map_err(sql)?;
    let claimed = if let Some((id, sender, app)) = pending {
        let sender = Caller { id: sender, app };
        if sender.authorize(home).is_ok() {
            tx.execute("UPDATE mesh_tasks SET status='running', expires_at=MIN(expires_at, ?2) WHERE id=?1", params![id, now+RUN_MS]).map_err(sql)?;
            Some(task(&tx, caller, &id)?)
        } else {
            tx.execute(
                "UPDATE mesh_tasks SET status='failed', error='The sender no longer allows this task.' WHERE id=?1", [&id],
            ).map_err(sql)?;
            None
        }
    } else {
        None
    };
    tx.commit().map_err(sql)?;
    Ok(json!({"agentId":caller.id, "task":claimed, "runningTaskId":running}))
}

pub(crate) fn spawn(app: AppHandle) {
    std::thread::spawn(move || {
        let Some(state) = app.try_state::<AppState>() else { return };
        let _ = guard(&state).execute(
            "UPDATE mesh_tasks SET status='failed', error='The desktop stopped before this task completed.'
             WHERE target_kind='internal' AND status='running'", [],
        );
        loop {
            if state.unlocked.load(Ordering::SeqCst) && !agent::turn_busy() {
                if let Err(error) = tick(&state) {
                    crate::util::ipc_push(&state.ipc, &error);
                    std::thread::sleep(Duration::from_secs(5));
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

fn tick(state: &AppState) -> Result<(), String> {
    let stop = Arc::new(AtomicBool::new(false));
    let (id, bot, message, history, expires, sender, source_app) = {
        let conn = guard(state);
        expire(&conn).map_err(sql)?;
        let pending = conn.query_row(
            "SELECT id, target, message, conversation_id, ordinal, expires_at, sender, source_app
             FROM mesh_tasks WHERE target_kind='internal' AND status='queued' ORDER BY ordinal LIMIT 1",
            [], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?,
                row.get::<_, String>(3)?, row.get::<_, i64>(4)?, row.get::<_, i64>(5)?,
                row.get::<_, String>(6)?, row.get::<_, Option<String>>(7)?)),
        ).optional().map_err(sql)?;
        let Some((id, bot, message, conversation, ordinal, expires, sender, source_app)) = pending else { return Ok(()) };
        let mut stmt = conn.prepare(
            "SELECT message, reply FROM (SELECT ordinal,message,reply FROM mesh_tasks
             WHERE conversation_id=?1 AND ordinal<?2 AND status='completed' ORDER BY ordinal DESC LIMIT 6) ORDER BY ordinal",
        ).map_err(sql)?;
        let history = stmt.query_map(params![conversation, ordinal], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).map_err(sql)?;
        let history = history.collect::<rusqlite::Result<Vec<_>>>().map_err(sql)?;
        conn.execute("UPDATE mesh_tasks SET status='running' WHERE id=?1", [&id]).map_err(sql)?;
        *ACTIVE.lock().unwrap_or_else(|err| err.into_inner()) = Some((id.clone(), stop.clone()));
        (id, bot, message, history, expires, sender, source_app)
    };
    let caller = Caller { id: sender, app: source_app };
    let result = if !sender_allowed(state, &caller, &bot) {
        Err("The sender or target no longer allows this task.".into())
    } else {
        let limit = Duration::from_millis((expires-now_ms()).clamp(0, RUN_MS) as u64);
        agent::peer_turn(state, &bot, &caller, &history, &message, limit, stop)
    };
    let conn = guard(state);
    *ACTIVE.lock().unwrap_or_else(|err| err.into_inner()) = None;
    match result {
        Ok(reply) => conn.execute(
            "UPDATE mesh_tasks SET status='completed', reply=?2 WHERE id=?1 AND status='running' AND expires_at>?3",
            params![id, redact(&reply).chars().take(12_000).collect::<String>(), now_ms()],
        ),
        Err(error) if error == "busy" => conn.execute(
            "UPDATE mesh_tasks SET status='queued' WHERE id=?1 AND status='running'", [&id],
        ),
        Err(error) => conn.execute(
            "UPDATE mesh_tasks SET status='failed', error=?2 WHERE id=?1 AND status='running'", params![id, error],
        ),
    }.map_err(sql)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn fixture(home: std::path::PathBuf) -> AppState {
        let conn = Connection::open_in_memory().unwrap();
        db::migrate(&conn).unwrap();
        db::ensure_default_profile(&conn).unwrap();
        AppState {
            conn: Mutex::new(conn), home,
            heartbeat: Default::default(), proxy_port: Default::default(), ipc: Default::default(),
            unlocked: Arc::new(AtomicBool::new(true)), secrets: Default::default(),
            vault_key: Default::default(), app_handle: Default::default(),
        }
    }

    #[test]
    fn peer_named_bot_runs_messages_and_project_tasks_with_persistent_context() {
        let _serial = agent::PEER_MODEL_TEST.lock().unwrap_or_else(|err| err.into_inner());
        use crate::workspace_bridge::{read_request, write_response};
        let model = TcpListener::bind("127.0.0.1:0").unwrap();
        let dir = std::env::temp_dir().join(nid("ronic-peer-project"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("architecture.txt"), "The worker owns the persistent queue.").unwrap();
        let state = fixture(dir.join("unused-home"));
        {
            let conn = guard(&state);
            db::save_settings(&conn, &crate::models::Settings { project_root: dir.display().to_string(), ..Default::default() }).unwrap();
            conn.execute(
                "INSERT INTO provider_accounts (id,name,provider_type,binary_or_endpoint,created_at)
                 VALUES ('mock','Test provider','local_ollama',?1,0)",
                [format!("http://{}", model.local_addr().unwrap())],
            ).unwrap();
            conn.execute(
                "INSERT INTO bot_profiles (id,handle,display_name,avatar,soul_markdown,primary_account_id,
                    long_context_account_id,fallback_account_id,created_at,approval_mode)
                 VALUES ('reviewer','@reviewer','Reviewer','','Private bot instructions','mock','','',1,'auto')", [],
            ).unwrap();
            agent::claim_bot_model_for(&conn, "reviewer", "mock", "reviewer-model");
        }
        let (blocked, blocked_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            for step in 0..5 {
                let (mut socket, _) = model.accept().unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let (path, _, body) = read_request(&mut socket).unwrap();
                assert!(path.starts_with("POST /api/chat "));
                let request: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(request["model"], "reviewer-model");
                assert!(request["messages"][0]["content"].as_str().unwrap().contains("@reviewer"));
                assert!(!request["messages"][0]["content"].as_str().unwrap().contains("Private bot instructions"));
                if step == 0 {
                    assert!(request.get("tools").is_none());
                } else {
                    let tools = request["tools"].as_array().unwrap();
                    assert!(tools.iter().any(|tool| tool["function"]["name"] == "read_file"));
                    assert!(tools.iter().all(|tool| !matches!(tool["function"]["name"].as_str(), Some("read_memory" | "terminal_command" | "delegate_task"))));
                }
                let messages = request["messages"].as_array().unwrap();
                let reply = match step {
                    0 => {
                        assert_eq!(messages.len(), 2);
                        assert_eq!(messages[1]["content"], "hi");
                        json!({"content":"Hello from Reviewer."})
                    }
                    1 => {
                        assert_eq!(messages[2]["content"], "Hello from Reviewer.");
                        json!({"content":"You said hi."})
                    }
                    2 => json!({"content":"","tool_calls":[{"function":{"name":"read_file","arguments":{"path":"architecture.txt"}}}]}),
                    3 => {
                        assert_eq!(messages.last().unwrap()["role"], "tool");
                        assert!(messages.last().unwrap()["content"].as_str().unwrap().contains("persistent queue"));
                        json!({"content":"The worker owns the persistent queue."})
                    }
                    _ => {
                        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{").unwrap();
                        blocked.send(()).unwrap();
                        assert!(match socket.read(&mut [0]) {
                            Ok(0) => true,
                            Err(error) => matches!(error.kind(), std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::ConnectionReset),
                            _ => false,
                        });
                        break;
                    }
                };
                let body = json!({"message":reply,"done":true});
                write_response(&mut socket, 200, "application/json", body.to_string().as_bytes()).unwrap();
            }
        });
        let local = Caller::local();
        let invoke = |name, args: Value| call(&state, &local, name, &args).unwrap();
        let discovery = invoke("ronic_list_agents", json!({}));
        let agents = discovery["agents"].as_array().unwrap();
        assert!(agents.iter().any(|item| item["id"] == "bot_default" && item["active"] == true && item["status"] == "offline"));
        assert!(agents.iter().any(|item| item["id"] == "reviewer" && item["status"] != "offline"));
        let greeting = json!({"target":"Reviewer","message":"hi","requestId":"unique-1","sender":"desktop"});
        let first = invoke("ronic_send_message", greeting.clone());
        assert_eq!(first["status"], "queued");
        assert_eq!(invoke("ronic_send_message", greeting.clone())["taskId"], first["taskId"]);
        assert!(call(&state, &Caller::desktop(), "ronic_get_task", &json!({"taskId":first["taskId"]})).is_err());
        tick(&state).unwrap();
        assert_eq!(invoke("ronic_get_task", json!({"taskId":first["taskId"]}))["reply"], "Hello from Reviewer.");
        assert_eq!(invoke("ronic_send_message", greeting)["status"], "completed");
        let follow = invoke("ronic_send_message", json!({"target":"@reviewer","replyTo":first["taskId"],"message":"What did I say?"}));
        assert_eq!(follow["conversationId"], first["conversationId"]);
        tick(&state).unwrap();
        assert_eq!(invoke("ronic_get_task", json!({"taskId":follow["taskId"]}))["reply"], "You said hi.");
        let handoff = invoke("ronic_send_message", json!({"target":"reviewer","conversationId":first["conversationId"],"message":"Review the project architecture."}));
        tick(&state).unwrap();
        let result = invoke("ronic_get_task", json!({"taskId":handoff["taskId"]}));
        assert_eq!(result["status"], "completed");
        assert_eq!(result["reply"], "The worker owns the persistent queue.");
        let history = invoke("ronic_get_conversation", json!({"conversationId":first["conversationId"]}));
        assert_eq!(history["messages"].as_array().unwrap().len(), 6);
        assert!(call(&state, &Caller::desktop(), "ronic_get_conversation", &json!({"conversationId":first["conversationId"]})).is_err());
        assert!(call(&state, &local, "ronic_send_message", &json!({"target":"absent","message":"hi"})).unwrap_err().contains("ronic_list_agents"));
        let slow = invoke("ronic_send_message", json!({"target":"reviewer","message":"Take a moment."}));
        std::thread::scope(|scope| {
            let tick = scope.spawn(|| tick(&state).unwrap());
            blocked_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(invoke("ronic_cancel_task", json!({"taskId":slow["taskId"]}))["status"], "cancelled");
            tick.join().unwrap();
        });
        assert_eq!(invoke("ronic_get_task", json!({"taskId":slow["taskId"]}))["status"], "cancelled");
        assert_eq!(db::kv_get(&guard(&state), "active_profile").unwrap().as_deref(), Some("bot_default"));
        worker.join().unwrap();
        std::fs::remove_file(dir.join("architecture.txt")).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn peer_inbox_claims_once_and_only_the_assigned_connection_can_finish() {
        let state = fixture(std::env::temp_dir().join(nid("ronic-peer-flags")));
        let sender = Caller::desktop();
        let receiver = Caller::local();
        let invoke = |caller, name, args: Value| call(&state, caller, name, &args).unwrap();
        let registration = invoke(&receiver, "ronic_agent_inbox", json!({}));
        let first = invoke(&sender, "ronic_send_message", json!({"target":registration["agentId"],"message":"Review this draft."}));
        let pending = invoke(&receiver, "ronic_agent_inbox", json!({}));
        assert_eq!(pending["task"]["status"], "running");
        assert_eq!(pending["task"]["taskId"], first["taskId"]);
        let retry = invoke(&receiver, "ronic_agent_inbox", json!({}));
        assert_eq!(retry["task"], Value::Null);
        assert_eq!(retry["runningTaskId"], first["taskId"]);
        let result = json!({"result":{"taskId":first["taskId"],"reply":"Reviewed."}});
        let stranger = Caller { id: "unrelated".into(), app: None };
        assert!(call(&state, &stranger, "ronic_agent_inbox", &result).is_err());
        assert_eq!(invoke(&receiver, "ronic_agent_inbox", result.clone())["task"]["status"], "completed");
        assert_eq!(invoke(&receiver, "ronic_agent_inbox", result)["task"]["reply"], "Reviewed.");
        assert_eq!(invoke(&sender, "ronic_get_task", json!({"taskId":first["taskId"]}))["reply"], "Reviewed.");
        guard(&state).execute("UPDATE mesh_receivers SET seen_at=1", []).unwrap();
        let offline = invoke(&sender, "ronic_list_agents", json!({}));
        assert!(offline["agents"].as_array().unwrap().iter().any(|item| item["id"] == registration["agentId"] && item["status"] == "offline"));
        assert!(call(&state, &sender, "ronic_send_message", &json!({"target":registration["agentId"],"message":"hi"})).is_err());
    }
}
