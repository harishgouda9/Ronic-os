use crate::db::{self, insert_step_in};
use crate::error::{err, Result};
use crate::redact::redact;
use crate::util::{now_ms, run_capture, truncate_utf8};
use crate::wallet;
use crate::AppState;
use tauri::{Emitter, Manager};
use regex::Regex;
use rusqlite::{params, Connection};
use serde::Serialize;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const HISTORY_BUDGET: usize = 48_000;
// 16 ended multi-step tasks mid-way with "Finished tool execution".
const TOOL_ROUNDS: usize = 32;
// shortcut: one limit for every bot, upgrade when a bot should set its own cap.
const TURN_WALL: Duration = Duration::from_secs(20 * 60);
const TURN_PROMPT_TOKENS: u64 = 100_000;
const BUDGET_NOTE: &str = "Stopped before another model call. This turn hit its time or size limit. The steps above still stand.";
const EMPTY_REPLY: &str = "The model returned no usable answer. Try again or choose another model.";
static NEXT_TICKET: AtomicU64 = AtomicU64::new(1);
static TURN_OWNER: AtomicU64 = AtomicU64::new(0);
std::thread_local! {
    static PINNED_THREAD: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Run one turn on this thread without changing the chat the user has open.
pub struct ThreadPin(Option<String>);

pub fn pin_thread(id: &str) -> ThreadPin {
    let previous = PINNED_THREAD.with(|slot| slot.replace(Some(id.to_string())));
    ThreadPin(previous)
}

impl Drop for ThreadPin {
    fn drop(&mut self) {
        PINNED_THREAD.with(|slot| *slot.borrow_mut() = self.0.take());
    }
}

fn pinned_thread() -> Option<String> {
    PINNED_THREAD.with(|slot| slot.borrow().clone())
}

struct TurnGuard {
    ticket: u64,
}
impl Drop for TurnGuard {
    fn drop(&mut self) {
        let _ = TURN_OWNER.compare_exchange(self.ticket, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

static TURN_EPOCH: AtomicU64 = AtomicU64::new(1);
static CLIENT_EPOCH: AtomicU64 = AtomicU64::new(1);

pub fn release_turn() {
    TURN_OWNER.store(0, Ordering::SeqCst);
    TURN_EPOCH.fetch_add(1, Ordering::SeqCst);
    CLIENT_EPOCH.fetch_add(1, Ordering::SeqCst);
}

pub fn turn_busy() -> bool {
    TURN_OWNER.load(Ordering::SeqCst) != 0
}

fn turn_epoch() -> u64 {
    TURN_EPOCH.load(Ordering::SeqCst)
}

fn reply_was_cleared(error: &str) -> bool {
    error.contains("reply was cleared")
}

#[derive(Clone)]
struct ToolCall {
    id: String,
    name: String,
    arguments: String,
}

impl ToolCall {
    fn prepare(&mut self, index: usize) -> Option<Value> {
        if self.id.trim().is_empty() {
            self.id = format!("call_{index}_{}", crate::util::nid("tc"));
        }
        let args = serde_json::from_str::<Value>(&self.arguments).ok().filter(Value::is_object);
        if args.is_none() {
            self.arguments = "{}".into();
        }
        args
    }
}

#[derive(Clone)]
struct ChatMsg {
    role: String,
    content: String,
    name: String,
    tool_call_id: String,
    tool_calls: Vec<ToolCall>,
}

impl ChatMsg {
    fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            name: String::new(),
            tool_call_id: String::new(),
            tool_calls: Vec::new(),
        }
    }

    fn assistant_tools(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: "assistant".into(),
            content: content.into(),
            name: String::new(),
            tool_call_id: String::new(),
            tool_calls,
        }
    }

    fn tool_result(id: impl Into<String>, name: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: "tool".into(),
            content: content.into(),
            name: name.into(),
            tool_call_id: id.into(),
            tool_calls: Vec::new(),
        }
    }
}

struct Completion {
    text: String,
    thinking: String,
    tool_calls: Vec<ToolCall>,
    /// The provider stopped on the token limit and continuing did not finish it.
    truncated: bool,
}

enum AfterPrep {
    Done(String),
    Audit { thread_id: String, turn_id: String, root: String },
    Talk {
        thread_id: String,
        turn_id: String,
        bot_id: String,
        composed: String,
        settings: crate::models::Settings,
        effort: String,
        speaker_handle: String,
    },
}

enum BotTurn {
    Spoke { label: String, reply: String, failed: bool },
    Paused(String),
}

use crate::models::CustomModelProvider;

/// Run one workflow step and return the model's actual output, not the chat
/// latency label used by the interactive composer.
pub fn dispatch_workflow_step(
    state: &AppState,
    prompt: &str,
    secrets: &HashMap<String, String>,
    provider_override: Option<&str>,
    model: Option<&str>,
    custom_model_provider: Option<&CustomModelProvider>,
    skill_ids: Option<&[String]>,
    plugin_ids: Option<&[String]>,
    mcp_server_ids: Option<&[String]>,
) -> Result<String> {
    let clean = strip_directives(prompt);
    let prompt = clean.trim();
    if prompt.is_empty() {
        return Err(err("workflow step needs a prompt"));
    }
    let mut ticket = NEXT_TICKET.fetch_add(1, Ordering::SeqCst);
    if ticket == 0 {
        ticket = NEXT_TICKET.fetch_add(1, Ordering::SeqCst);
    }
    if TURN_OWNER.compare_exchange(0, ticket, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return Err(err("Still answering the previous message."));
    }
    let _turn = TurnGuard { ticket };
    let prepared = with_db(state, |conn| prepare_turn(conn, prompt, prompt, provider_override, None, &[]))?;
    match prepared {
        AfterPrep::Done(note) => {
            let lower = note.to_ascii_lowercase();
            if lower.contains("held for") || lower.contains("denied") || lower.contains("paused") {
                Err(err(note))
            } else {
                Ok(note)
            }
        }
        AfterPrep::Audit { thread_id, turn_id, root } => {
            let started = Instant::now();
            let report = audit(Path::new(&root));
            let ms = started.elapsed().as_millis() as i64;
            with_db(state, |conn| {
                insert_step_in(conn, &thread_id, &turn_id, "tool", "local-operator", "Scanned the project root for secrets and private keys.", "pty_terminal", &json!({"command": "security-audit", "exitCode": 0, "output": report}), ms)?;
                finish(conn, &thread_id)
            })?;
            Ok(report)
        }
        AfterPrep::Talk { thread_id, turn_id, bot_id, composed, settings, effort, .. } => {
            let outcome = answer_bot(state, &thread_id, &turn_id, &bot_id, secrets, model, &effort, &composed, &settings, true, provider_override, &[], custom_model_provider, skill_ids, plugin_ids, mcp_server_ids)?;
            with_db(state, |conn| finish(conn, &thread_id))?;
            match outcome {
                BotTurn::Spoke { reply, failed, .. } if !failed => Ok(reply),
                BotTurn::Spoke { reply, .. } => Err(err(reply)),
                BotTurn::Paused(note) => Err(err(note)),
            }
        }
    }
}

fn with_db<T>(state: &AppState, f: impl FnOnce(&Connection) -> T) -> T {
    let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
    f(&conn)
}

pub fn strip_directives(text: &str) -> String {
    let mut s = text.to_string();
    while let Some(start) = s.find("[APPROVAL MODE:") {
        if let Some(end) = s[start..].find(']') {
            s.replace_range(start..start + end + 1, "");
        } else {
            break;
        }
    }
    while let Some(start) = s.find("[FORMATTING DIRECTIVE:") {
        if let Some(end) = s[start..].find(']') {
            s.replace_range(start..start + end + 1, "");
        } else {
            break;
        }
    }
    s.trim().to_string()
}

pub fn dispatch(
    state: &AppState,
    prompt: &str,
    secrets: &HashMap<String, String>,
    provider_override: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    attachments: &[String],
    custom_model_provider: Option<&CustomModelProvider>,
    skill_ids: Option<&[String]>,
    plugin_ids: Option<&[String]>,
    mcp_server_ids: Option<&[String]>,
) -> Result<String> {
    let clean = strip_directives(prompt);
    let prompt = clean.trim();
    if prompt.is_empty() && attachments.is_empty() {
        return Err(err("write a task first"));
    }
    let mut ticket = NEXT_TICKET.fetch_add(1, Ordering::SeqCst);
    if ticket == 0 {
        ticket = NEXT_TICKET.fetch_add(1, Ordering::SeqCst);
    }
    if TURN_OWNER.compare_exchange(0, ticket, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return Err(err("Still answering the previous message."));
    }
    let _turn = TurnGuard { ticket };
    let title_source = if prompt.is_empty() { "Read the attached files." } else { prompt };
    let prepared = with_db(state, |conn| prepare_turn(conn, title_source, prompt, provider_override, effort, attachments))?;
    match prepared {
        AfterPrep::Done(note) => Ok(note),
        AfterPrep::Audit { thread_id, turn_id, root } => {
            let started = Instant::now();
            let report = audit(Path::new(&root));
            let ms = started.elapsed().as_millis() as i64;
            with_db(state, |conn| {
                insert_step_in(conn, &thread_id, &turn_id, "tool", "local-operator", "Scanned the project root for secrets and private keys.", "pty_terminal", &json!({"command": "security-audit", "exitCode": 0, "output": report}), ms)?;
                finish(conn, &thread_id)?;
                Ok(format!("Security scan finished in {ms}ms"))
            })
        }
        AfterPrep::Talk { thread_id, turn_id, bot_id, composed, settings, effort, speaker_handle } => {
            let steered = if thread_id.starts_with("assignment_") {
                None
            } else {
                with_db(state, |conn| crate::chief_delegation::steer(conn, &bot_id, prompt))?
            };
            if let Some(reply) = steered {
                with_db(state, |conn| -> Result<()> {
                    insert_step_in(conn, &thread_id, &turn_id, "assistant", &speaker_handle, &reply, "message", &json!({}), 0)?;
                    finish(conn, &thread_id)?;
                    Ok(())
                })?;
                return Ok(speaker_handle);
            }
            let home = state.home.clone();
            let proposal = with_db(state, |conn| crate::harness2_engine::arm_chat(conn, &home, &thread_id, &turn_id, &bot_id, prompt, attachments));
            let composed = crate::harness2_engine::compose_with_plan(composed, proposal.as_deref());
            let name = match answer_bot(state, &thread_id, &turn_id, &bot_id, secrets, model, &effort, &composed, &settings, true, provider_override, attachments, custom_model_provider, skill_ids, plugin_ids, mcp_server_ids) {
                Err(error) => {
                    with_db(state, |conn| {
                        let _ = conn.execute("DELETE FROM execution_steps WHERE action_type = 'turn_activity' AND thread_id = ?1", params![thread_id]);
                    });
                    return Err(error);
                }
                Ok(BotTurn::Paused(note)) => {
                    with_db(state, |conn| finish(conn, &thread_id))?;
                    return Ok(note);
                }
                Ok(BotTurn::Spoke { label, reply, failed }) => {
                    if failed {
                        with_db(state, |conn| finish(conn, &thread_id))?;
                        return Err(err(reply));
                    }
                    label
                }
            };
            let mut current = bot_id;
            let mut already = vec![current.clone()];
            for _ in 0..2 {
                let Some(next) = with_db(state, |conn| crate::bots::next_member(conn, &thread_id, &current, &already))? else { break };
                let handle = next.handle.clone();
                let mode = next.mode.clone();
                let id = next.id.clone();
                with_db(state, |conn| -> Result<()> {
                    insert_step_in(
                        conn,
                        &thread_id,
                        &turn_id,
                        "system",
                        &speaker_handle,
                        &format!("Passing this on to {handle}."),
                        "bot_handoff",
                        &json!({"from": current, "to": handle, "mode": mode}),
                        0,
                    )?;
                    Ok(())
                })?;
                already.push(id.clone());
                match answer_bot(state, &thread_id, &turn_id, &id, secrets, None, &effort, &composed, &settings, false, None, attachments, None, None, None, None) {
                    Ok(BotTurn::Spoke { failed: false, .. }) => current = id,
                    Ok(BotTurn::Spoke { reply, failed: true, .. }) => {
                        with_db(state, |conn| finish(conn, &thread_id))?;
                        return Err(err(reply));
                    }
                    Ok(BotTurn::Paused(note)) => {
                        with_db(state, |conn| finish(conn, &thread_id))?;
                        return Ok(note);
                    }
                    Err(error) => {
                        with_db(state, |conn| -> Result<()> {
                            insert_step_in(conn, &thread_id, &turn_id, "assistant", &handle, &error.0, "message", &json!({}), 0)?;
                            Ok(())
                        })?;
                        break;
                    }
                }
            }
            let home = state.home.clone();
            with_db(state, |conn| {
                crate::harness2_engine::note_mid_run(conn, &home, &thread_id, &turn_id, &current);
                finish(conn, &thread_id)
            })?;
            Ok(name)
        }
    }
}

fn prepare_turn(conn: &Connection, title_source: &str, prompt: &str, provider_override: Option<&str>, effort: Option<&str>, attachments: &[String]) -> Result<AfterPrep> {
    let thread_id = turn_thread(conn, title_source, provider_override)?;
    let assignment = thread_id.starts_with("assignment_");
    let owner_id: String = conn.query_row("SELECT bot_profile_id FROM chat_threads WHERE id = ?1", params![thread_id], |r| r.get(0))?;
    // Wipe any live-activity markers left by an earlier turn so the pill
    // never shows a stale "working on X" line from before this send.
    conn.execute("DELETE FROM execution_steps WHERE action_type = 'turn_activity' AND thread_id = ?1", params![thread_id])?;
    // An @handle in a delegate or manage request is the assignee, not the next speaker.
    let bot_id = if assignment || crate::coworker::delegation_intent(prompt).is_some() {
        owner_id
    } else {
        crate::bots::mentioned(conn, &thread_id, prompt, &owner_id)?
    };
    let speaker = crate::bots::flags(conn, &bot_id)?;
    let turn_id = crate::util::nid("turn");
    // The user-visible bubble shows a clean summary — the prompt plus compact
    // attachment chips — not the multi-thousand-character inlined file dump the
    // model receives. `composed` still goes to the model unchanged, but it is
    // built only after the short-circuit gates below so a gated turn (wallet
    // hold, takeover pause) never pays to read and inline the attachments.
    let display = display_user_text(prompt, attachments);
    let skip_key = format!("skip_gate:{thread_id}");
    let skip = db::kv_get(conn, &skip_key)?.as_deref() == Some("1");
    if skip {
        db::kv_set(conn, &skip_key, "")?;
    }
    let last_user: String = conn.query_row(
        "SELECT content_markdown FROM execution_steps WHERE thread_id=?1 AND role='user' ORDER BY created_at DESC LIMIT 1",
        params![thread_id],
        |row| row.get(0),
    ).unwrap_or_default();
    // Match the stored step against the display text actually persisted (and
    // the bare prompt for the no-attachment case) so a gateway-retry with an
    // attachment never double-inserts the user bubble.
    let replay = skip && (last_user.trim() == prompt || last_user.trim() == display.trim());
    if !replay {
        let user_payload = if attachments.is_empty() {
            json!({})
        } else {
            json!({ "attachments": attachments })
        };
        insert_step_in(conn, &thread_id, &turn_id, "user", "", &display, "message", &user_payload, 0)?;
    }
    conn.execute("UPDATE chat_threads SET status = 'running', updated_at = ?1 WHERE id = ?2", params![now_ms(), thread_id])?;

    if !replay && !assignment {
        if let Some(note) = crate::bots::apply_setup(conn, &bot_id, prompt)? {
            insert_step_in(conn, &thread_id, &turn_id, "assistant", &speaker.handle, &note, "message", &json!({}), 0)?;
            finish(conn, &thread_id)?;
            return Ok(AfterPrep::Done(note));
        }
    }
    if speaker.takeover {
        let note = format!("{} is paused while you have control of its computer. Hand it back in the dock to continue.", speaker.handle);
        insert_step_in(conn, &thread_id, &turn_id, "assistant", &speaker.handle, &note, "message", &json!({}), 0)?;
        finish(conn, &thread_id)?;
        return Ok(AfterPrep::Done("Bot is paused while you have control.".into()));
    }

    let settings = db::settings_of(conn)?;
    if speaker.require_external && speaker.approval_mode != "auto" && crate::bots::external_action(prompt) {
        let target = crate::bots::clip_target(prompt);
        if crate::bots::is_denied(conn, &bot_id, "external.send", &target)? {
            crate::bots::audit(conn, &bot_id, &thread_id, "external.send", &target, "denied_by_rule", "user_deny")?;
            let note = format!("Denied. {} already has a deny rule for this action.", speaker.handle);
            insert_step_in(conn, &thread_id, &turn_id, "assistant", &speaker.handle, &note, "message", &json!({}), 0)?;
            finish(conn, &thread_id)?;
            return Ok(AfterPrep::Done(note));
        }
        crate::bots::hold(conn, &thread_id, &turn_id, &speaker, "external", prompt, None, "external.send", &target)?;
        finish(conn, &thread_id)?;
        return Ok(AfterPrep::Done("Held for your approval.".into()));
    }

    if !skip {
        if let Some(amount) = payment_amount(prompt) {
            if assignment {
                let note = "Denied. Delegated assignments cannot move money.";
                insert_step_in(conn, &thread_id, &turn_id, "assistant", &speaker.handle, note, "message", &json!({}), 0)?;
                finish(conn, &thread_id)?;
                return Ok(AfterPrep::Done(note.into()));
            }
            let target = format!("${amount:.2}");
            if crate::bots::is_denied(conn, &bot_id, "wallet.x402", &target)? {
                crate::bots::audit(conn, &bot_id, &thread_id, "wallet.x402", &target, "denied_by_rule", "user_deny")?;
                let note = format!("Denied. {} already has a deny rule for {target}.", speaker.handle);
                insert_step_in(conn, &thread_id, &turn_id, "assistant", &speaker.handle, &note, "message", &json!({}), 0)?;
                finish(conn, &thread_id)?;
                return Ok(AfterPrep::Done(note));
            }
            if speaker.require_wallet && speaker.approval_mode != "auto" {
                crate::bots::hold(conn, &thread_id, &turn_id, &speaker, "wallet", prompt, Some(amount), "wallet.x402", &target)?;
                finish(conn, &thread_id)?;
                return Ok(AfterPrep::Done("Held for your approval.".into()));
            }
            let native = format!("${amount:.4}");
            let note = match wallet::settle(conn, &bot_id, "crypto_x402", amount, &native, "agent-request", prompt, "agent", "x402", None, "spend") {
                Ok(note) => note,
                Err(e) => e.0,
            };
            let decision = if note.contains("pending_approval") { "held_for_approval" } else if note.contains("blocked") || note.contains("rejected") || note.contains("too low") { "denied_by_rule" } else { "allowed" };
            crate::bots::audit(conn, &bot_id, &thread_id, "wallet.x402", &target, decision, "wallet_policy")?;
            insert_step_in(conn, &thread_id, &turn_id, "tool", "policy-gate", "Wallet request passed through the Rust policy gate.", "wallet_tx", &json!({"note": note, "amountUsd": amount, "rail": "crypto_x402"}), 1)?;
            finish(conn, &thread_id)?;
            return Ok(AfterPrep::Done(note));
        }
    }

    if prompt.starts_with("/security-audit") || prompt.to_ascii_lowercase().contains("security audit") {
        let root = if settings.project_root.is_empty() { ".".into() } else { settings.project_root.clone() };
        return Ok(AfterPrep::Audit { thread_id, turn_id, root });
    }

    // Build the model-facing text (read + inline the attachments) only now that
    // every short-circuit gate has passed and the turn will reach the model.
    let composed = compose_user_text(conn, prompt, attachments);

    Ok(AfterPrep::Talk {
        thread_id,
        turn_id,
        bot_id,
        composed,
        effort: normalize_effort(effort),
        speaker_handle: speaker.handle,
        settings,
    })
}

struct TempProviderGuard<'a> {
    state: &'a AppState,
    id: Option<String>,
}

impl Drop for TempProviderGuard<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            let _ = with_db(self.state, |conn| conn.execute("DELETE FROM provider_accounts WHERE id = ?1", params![id]));
        }
    }
}

fn workflow_capability_prompt(
    skills: &[crate::models::Skill],
    plugins: &[crate::models::PluginPackage],
    mcp_servers: &[crate::models::McpServer],
    skill_ids: Option<&[String]>,
    plugin_ids: Option<&[String]>,
    mcp_server_ids: Option<&[String]>,
) -> Option<String> {
    let mut sections: Vec<String> = Vec::new();
    let mut budget: usize = 9000;

    if let Some(ids) = skill_ids.filter(|list| !list.is_empty()) {
        let mut lines = Vec::new();
        for id in ids {
            if let Some(skill) = skills.iter().find(|s| &s.id == id) {
                let title = if skill.title.trim().is_empty() { skill.slug.as_str() } else { skill.title.trim() };
                let body: String = skill.body.chars().take(budget.min(3500)).collect();
                budget = budget.saturating_sub(body.chars().count());
                if body.trim().is_empty() {
                    lines.push(format!("# {title} ({})\n{}", skill.slug, skill.description));
                } else {
                    lines.push(format!("# {title} ({})\n{body}", skill.slug));
                }
            }
        }
        if !lines.is_empty() {
            sections.push(format!("Workflow step selected skills (follow these instructions):\n{}", lines.join("\n\n")));
        }
    }

    if let Some(ids) = plugin_ids.filter(|list| !list.is_empty()) {
        let mut lines = Vec::new();
        for id in ids {
            if let Some(plugin) = plugins.iter().find(|p| &p.id == id) {
                let tools = plugin
                    .tools
                    .iter()
                    .map(|t| if t.description.trim().is_empty() { t.name.clone() } else { format!("{} ({})", t.name, t.description.trim()) })
                    .collect::<Vec<_>>()
                    .join(", ");
                if tools.is_empty() {
                    lines.push(format!("- {} ({})", plugin.name, plugin.slug));
                } else {
                    lines.push(format!("- {} ({}) — tools: {tools}", plugin.name, plugin.slug));
                }
                for skill in skills.iter().filter(|s| s.plugin_id == plugin.id) {
                    if budget == 0 {
                        break;
                    }
                    let body: String = skill.body.chars().take(budget.min(2000)).collect();
                    budget = budget.saturating_sub(body.chars().count());
                    if !body.trim().is_empty() {
                        let title = if skill.title.trim().is_empty() { skill.slug.as_str() } else { skill.title.trim() };
                        lines.push(format!("  Skill #{title}:\n{body}"));
                    }
                }
            }
        }
        if !lines.is_empty() {
            sections.push(format!("Workflow step selected plugins:\n{}", lines.join("\n")));
        }
    }

    if let Some(ids) = mcp_server_ids.filter(|list| !list.is_empty()) {
        let mut lines = Vec::new();
        for id in ids {
            if let Some(mcp) = mcp_servers.iter().find(|m| &m.id == id) {
                let tools = mcp
                    .declared_tools
                    .iter()
                    .map(|t| if t.description.trim().is_empty() { t.name.clone() } else { format!("{} ({})", t.name, t.description.trim()) })
                    .collect::<Vec<_>>()
                    .join(", ");
                let tools_note = if tools.is_empty() { "no declared tools".to_string() } else { tools };
                lines.push(format!("- {} ({}, {}) — tools: {tools_note}. Invoke via call_mcp with server=\"{}\".", mcp.name, mcp.transport, mcp.trust, mcp.name));
            }
        }
        if !lines.is_empty() {
            sections.push(format!("Workflow step selected MCP servers (use call_mcp when needed):\n{}", lines.join("\n")));
        }
    }

    if sections.is_empty() {
        None
    } else {
        Some(sections.join("\n\n"))
    }
}

fn answer_bot(
    state: &AppState,
    thread_id: &str,
    turn_id: &str,
    bot_id: &str,
    secrets: &HashMap<String, String>,
    model: Option<&str>,
    effort: &str,
    composed: &str,
    settings: &crate::models::Settings,
    use_composer: bool,
    provider_override: Option<&str>,
    attachments: &[String],
    custom_model_provider: Option<&CustomModelProvider>,
    skill_ids: Option<&[String]>,
    plugin_ids: Option<&[String]>,
    mcp_server_ids: Option<&[String]>,
) -> Result<BotTurn> {
    let provider_override = provider_override.map(str::trim).filter(|provider| !provider.is_empty());
    let ready = with_db(state, |conn| -> Result<std::result::Result<(crate::bots::BotFlags, String, String, Vec<Value>, String, Option<String>), String>> {
        let speaker = crate::bots::flags(conn, bot_id)?;
        if speaker.takeover {
            let note = format!("{} is paused while you have control of its computer.", speaker.handle);
            insert_step_in(conn, thread_id, turn_id, "assistant", &speaker.handle, &note, "message", &json!({}), 0)?;
            return Ok(Err(note));
        }
        let override_model: Option<String> = if use_composer {
            composer_provider(conn, thread_id, provider_override)
        } else {
            None
        };
        // A bound bot (cloud API or original subscription) speaks only through
        // its own linked engine: the thread's model override and provider
        // failover would answer as some other model while the UI still says
        // @grokbot, so both are bypassed here.
        let bound = matches!(speaker.engine_kind.as_str(), "openai_api" | "subscription");
        let history_chars: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(LENGTH(content_markdown)), 0) FROM execution_steps WHERE thread_id=?1 AND action_type != 'turn_activity'",
                params![thread_id],
                |row| row.get(0),
            )
            .unwrap_or(0);
        let context_chars = (history_chars.max(0) as usize).saturating_add(composed.len());
        let mut provider_id = if bound {
            speaker.primary.clone()
        } else if let Some(chosen) = override_model.filter(|value| !crate::chief_delegation::lane_id(value).is_empty()) {
            chosen
        } else {
            crate::chief_delegation::pick_turn_account(&speaker.primary, &speaker.long_context, &speaker.fallback, context_chars)
        };

        // Handle custom model provider for workflow steps when an endpoint is configured
        let active_custom = custom_model_provider.filter(|custom| !custom.endpoint.trim().is_empty());
        let custom_provider_id = if let Some(custom) = active_custom {
            let custom_id = format!("wf_custom_{}", thread_id);
            let custom_name = if custom.provider_id.trim().is_empty() {
                "Workflow custom provider"
            } else {
                custom.provider_id.trim()
            };
            let _ = conn.execute(
                "INSERT OR REPLACE INTO provider_accounts (id, name, provider_type, binary_or_endpoint, has_secret, quota_window_hours, quota_used_percent, quota_resets_at, fallback_account_id, is_active, allow_cli_dispatch, health_detail, created_at) VALUES (?1, ?2, 'byok_api', ?3, 1, 5, 0, '', '', 1, 0, 'Workflow custom provider', ?4)",
                params![&custom_id, custom_name, custom.endpoint.trim(), now_ms()],
            );
            provider_id = custom_id.clone();
            Some(custom_id)
        } else {
            None
        };
        let pinned = provider_override.is_some() || custom_provider_id.is_some();
        let mut requested = model.map(str::trim).filter(|model| !model.is_empty());
        let linked_model = bound && custom_provider_id.is_none();
        if linked_model && provider_override.is_some_and(|provider| provider != provider_id) {
            requested = None;
        }

        if provider_id.trim().is_empty() {
            let note = format!("{} has no model selected. Choose a model in the chat, or set Primary on the bot profile.", speaker.handle);
            insert_step_in(conn, thread_id, turn_id, "assistant", &speaker.handle, &note, "message", &json!({}), 0)?;
            finish(conn, thread_id)?;
            return Ok(Err(note));
        }
        // Remember the requested id on the provider this turn actually chose,
        // before a quota handoff can swap that provider.
        if custom_provider_id.is_none() {
            if let Some(raw) = requested {
                remember_upstream(conn, &provider_id, raw);
                remember_thread_model(conn, thread_id, &provider_id, raw);
                claim_bot_model_for(conn, bot_id, &provider_id, raw);
            }
        }
        // Failover is the Pro entitlement: <50ms handoff when a subscription
        // cap hits mid-task. Starter gets the honest error instead of a silent
        // provider switch; dev builds are entitled.
        let mut handoff_for_model = String::new();
        if !pinned && !bound && crate::licensing::pro_entitled(conn) {
            let (next, capsule) = failover(conn, &provider_id, &settings.auto_failover, &speaker.fallback)?;
            if next != provider_id {
                requested = None;
            }
            provider_id = next;
            if let Some(capsule) = capsule {
                let packed = crate::context_copy::handoff(conn, &state.home, "auto_quota_failover", &capsule);
                if packed.starts_with("<ronic_context_copy") {
                    handoff_for_model = packed.clone();
                }
                insert_step_in(conn, thread_id, turn_id, "system", &provider_id, "Quota handoff capsule", "handoff_capsule", &json!({"capsule": packed}), 8)?;
            }
        }
        let _ = crate::bots::open_work(conn, thread_id, composed);
        let recall = {
            let (status, goal, _) = crate::bots::read_task(conn, thread_id);
            if !goal.trim().is_empty() && matches!(status.as_str(), "doing" | "blocked" | "waiting") {
                format!("{goal}\n{composed}")
            } else {
                let first_user: String = conn
                    .query_row(
                        "SELECT content_markdown FROM execution_steps WHERE thread_id=?1 AND role='user' AND action_type != 'turn_activity' ORDER BY created_at ASC LIMIT 1",
                        params![thread_id],
                        |row| row.get(0),
                    )
                    .unwrap_or_default();
                if !first_user.trim().is_empty() && first_user.trim() != composed.trim() {
                    format!("{}\n{composed}", clip(first_user.trim(), 300))
                } else {
                    composed.to_string()
                }
            }
        };
        let memory = crate::memory::prompt_context(conn, &recall, Some(bot_id));
        let home = crate::util::product_home();
        // The role is the user's own words for what this bot is for. It has to
        // reach the model or it only ever lives in the UI.
        let charter = if speaker.role.trim().is_empty() {
            speaker.soul.clone()
        } else if speaker.soul.trim().is_empty() {
            format!("You are: {}", speaker.role.trim())
        } else {
            format!("You are: {}\n\n{}", speaker.role.trim(), speaker.soul)
        };
        let mut system = crate::capabilities::system_for(conn, &home, bot_id, &charter, composed, &memory)?;
        let has_selected_caps = skill_ids.is_some_and(|l| !l.is_empty())
            || plugin_ids.is_some_and(|l| !l.is_empty())
            || mcp_server_ids.is_some_and(|l| !l.is_empty());
        if has_selected_caps {
            if let Ok(view) = crate::capabilities::view(conn, &home, bot_id) {
                if let Some(cap_block) = workflow_capability_prompt(&view.skills, &view.plugins, &view.mcp_servers, skill_ids, plugin_ids, mcp_server_ids) {
                    system.push_str("\n\n");
                    system.push_str(&cap_block);
                }
            }
        }
        let direct_ask = attachments.is_empty() && crate::coworker::direct_question(&question_head(composed));
        if !direct_ask {
            if let Some(block) = crate::bots::task_prompt(conn, thread_id) {
                system.push_str("\n\n");
                system.push_str(&block);
            }
        }
        if let Some(block) = crate::bots::job_prompt(conn, thread_id) {
            system.push_str("\n\n");
            system.push_str(&block);
        }
        if !handoff_for_model.is_empty() {
            system.push_str("\n\n");
            system.push_str(&handoff_for_model);
        }
        let mut tools = tool_specs(speaker.allow_code, speaker.allow_computer, speaker.allow_browser, speaker.allow_file);
        if thread_id.starts_with("assignment_") {
            tools.retain(|tool| !team_management_tool(tool["function"]["name"].as_str().unwrap_or_default()));
        }
        let model = if linked_model {
            chosen_model(requested.or(Some(speaker.api_model.as_str())), None)
        } else {
            turn_model_for(conn, thread_id, bot_id, &provider_id, requested)
        };
        Ok(Ok((speaker, provider_id, system, tools, model, custom_provider_id)))
    })?;
    let (speaker, mut provider_id, system, tools, model, custom_provider_id) = match ready {
        Err(note) => return Ok(BotTurn::Paused(note)),
        Ok(ready) => ready,
    };
    let _temp_provider_guard = TempProviderGuard { state, id: custom_provider_id.clone() };
    let pinned = provider_override.is_some() || custom_provider_id.is_some();
    let owned_secrets = if let (Some(cid), Some(custom)) = (custom_provider_id.as_ref(), custom_model_provider) {
        if !custom.api_key.trim().is_empty() {
            let mut merged = secrets.clone();
            merged.insert(cid.clone(), custom.api_key.clone());
            Some(merged)
        } else {
            None
        }
    } else {
        None
    };
    let turn_secrets = owned_secrets.as_ref().unwrap_or(secrets);
    let model = (!model.is_empty()).then_some(model.as_str());
    let started = Instant::now();
    let epoch = turn_epoch();
    // Definition of done for this turn, read once from the user's own words.
    // A loaded skill adds its required tools. The keyword checks stay as they are.
    let mut contract = crate::coworker::compile_contract(composed);
    let extra = with_db(state, |conn| -> Vec<String> {
        let home = crate::util::product_home();
        let Ok(view) = crate::capabilities::view(conn, &home, bot_id) else {
            return Vec::new();
        };
        let visible: Vec<_> = view
            .skills
            .iter()
            .filter(|skill| crate::capabilities::in_index(skill, bot_id, crate::capabilities::plugin_agent_on(&view.plugins, &skill.plugin_id, bot_id)))
            .collect();

        // Get tools from prompt-matched skills
        let mut tools = crate::capabilities::required_tools(composed, &visible, &view.plugins, bot_id);

        // Add required tools from explicitly selected skills (capped; plugins & MCP tools
        // are injected into the system prompt instead of forcing every tool to run).
        if let Some(selected_skill_ids) = skill_ids {
            for skill_id in selected_skill_ids {
                if let Some(skill) = view.skills.iter().find(|s| &s.id == skill_id) {
                    for tool in &skill.requires_tools {
                        let tool = tool.trim();
                        if !tool.is_empty() && !tools.iter().any(|t| t == tool) && tools.len() < 4 {
                            tools.push(tool.to_string());
                        }
                    }
                }
            }
        }

        tools
    });
    contract.tools.extend(extra);
    let (reply, failed) = match run_turn(state, thread_id, turn_id, bot_id, &provider_id, &system, turn_secrets, model, effort, &tools, speaker.allow_code, speaker.allow_computer, speaker.allow_browser, speaker.allow_file, &contract, composed, attachments) {
        Err(first) if reply_was_cleared(&first) => {
            let _ = with_db(state, |conn| finish(conn, thread_id));
            return Ok(BotTurn::Paused("Stopped.".into()));
        }
        Ok(text) => (text, false),
        Err(first) => {
            let timed_out = first.contains("did not answer in time") || first.contains("model call stopped");
            let next = if timed_out {
                None
            } else {
                with_db(state, |conn| -> Result<Option<String>> {
                    let tools_ran: i64 = conn.query_row("SELECT COUNT(*) FROM execution_steps WHERE thread_id=?1 AND turn_id=?2 AND role='tool' AND action_type != 'turn_activity'", params![thread_id, turn_id], |row| row.get(0)).unwrap_or(0);
                    // Bound bots do not silently fail over to another provider:
                    // @grokbot answering through Gemini would be a fake reply.
                    if pinned || tools_ran > 0 || !settings.auto_failover || matches!(speaker.engine_kind.as_str(), "openai_api" | "subscription") {
                        return Ok(None);
                    }
                    Ok(next_account(conn, &provider_id, &speaker.fallback))
                })?
            };
            if let Some(next) = next {
                let home = state.home.clone();
                let (handoff, fallback_model) = with_db(state, |conn| -> Result<(String, String)> {
                    let base = capsule_for(composed, &first);
                    let packed = crate::context_copy::handoff(conn, &home, "auto_5h_quota_failover", &base);
                    insert_step_in(conn, thread_id, turn_id, "system", &next, "Provider failed over", "handoff_capsule", &json!({"capsule": packed, "error": first}), 12)?;
                    Ok((packed, turn_model_for(conn, thread_id, bot_id, &next, None)))
                })?;
                provider_id = next;
                let retry_prompt = if handoff.starts_with("<ronic_context_copy") {
                    format!("{composed}\n\n{handoff}")
                } else {
                    composed.to_string()
                };
                // The retry keeps the bot's own tool permissions. Overriding
                // them here would let a fenced tool call run on failover even
                // when the bot was configured with every tool disabled.
                let fallback_model = (!fallback_model.is_empty()).then_some(fallback_model.as_str());
                match run_turn(state, thread_id, turn_id, bot_id, &provider_id, &system, turn_secrets, fallback_model, effort, &tools, speaker.allow_code, speaker.allow_computer, speaker.allow_browser, speaker.allow_file, &contract, &retry_prompt, attachments) {
                    Err(error) if reply_was_cleared(&error) => {
                        let _ = with_db(state, |conn| finish(conn, thread_id));
                        return Ok(BotTurn::Paused("Stopped.".into()));
                    }
                    Ok(text) => (text, false),
                    Err(error) => (format!("{first}\n\n{error}"), true),
                }
            } else {
                (first, true)
            }
        }
    };
    if turn_epoch() != epoch {
        let _ = with_db(state, |conn| finish(conn, thread_id));
        return Ok(BotTurn::Paused("Stopped.".into()));
    }
    let ms = started.elapsed().as_millis() as i64;
    let label = with_db(state, |conn| -> Result<String> {
        if failed && ms >= speaker.stall_ms {
            crate::bots::note_stall(conn, bot_id, thread_id, ms)?;
        }
        let _ = provider_name(conn, &provider_id);
        if !failed {
            let saved_in_turn: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM execution_steps WHERE turn_id=?1 AND role='tool' AND model_used IN ('save_memory','curate_memory','forget_memory')",
                    params![turn_id],
                    |row| row.get(0),
                )
                .unwrap_or(0);
            if saved_in_turn == 0 {
                let _ = crate::memory::consolidate_explicit_turn(conn, composed, bot_id);
            }
        }
        let label = speaker.handle.clone();
        insert_step_in(conn, thread_id, turn_id, "assistant", &label, &reply, "message", &json!({}), ms)?;
        crate::bots::touch_status(conn, bot_id, &reply)?;
        Ok(format!("{label} replied in {ms}ms"))
    })?;
    Ok(BotTurn::Spoke { label, reply, failed })
}

fn normalize_effort(effort: Option<&str>) -> String {
    match effort.unwrap_or("").trim() {
        "high" => "high".into(),
        "max" => "max".into(),
        "xhigh" => "xhigh".into(),
        _ => "default".into(),
    }
}

/// The clean, user-visible version of a sent message: the prompt plus one
/// compact chip per attachment. The full file contents go to the model via
/// `compose_user_text`; this is what renders in the chat bubble, so a large
/// attached file never floods the transcript.
fn display_user_text(prompt: &str, attachments: &[String]) -> String {
    let clean = strip_directives(prompt);
    let mut text = clean.trim().to_string();
    if text.is_empty() {
        text = "Read the attached files.".into();
    }
    if attachments.is_empty() {
        return text;
    }
    let names: Vec<String> = attachments
        .iter()
        .map(|path| {
            let name = std::path::Path::new(path.trim())
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.trim().to_string());
            format!("📎 `{name}`")
        })
        .collect();
    text.push_str(&format!("\n\n{}", names.join("  ")));
    text
}

fn compose_user_text(conn: &Connection, prompt: &str, attachments: &[String]) -> String {
    let clean = strip_directives(prompt);
    let mut text = clean.trim().to_string();
    if text.is_empty() {
        text = "Read the attached files.".into();
    }
    if attachments.is_empty() {
        return text;
    }
    text.push_str("\n\nAttached files:");
    let mut any_failed = false;
    for path in attachments {
        match crate::workspace_bridge::read_attachment(conn, path) {
            Ok(body) => {
                // Images come back as "[Image: name]\ndata:mime;base64,..." — pass through
                // without code fences so vision models can read the data URL directly.
                if body.starts_with("[Image:") {
                    text.push_str(&format!("\n- {path}\n{body}"));
                } else {
                    text.push_str(&format!("\n- {path}\n```\n{body}\n```"));
                }
            }
            Err(error) => {
                any_failed = true;
                text.push_str(&format!("\n- {path} — could not be read ({error})"));
            }
        }
    }
    // When a file genuinely failed, tell the model to retry it with read_file
    // on the absolute path, and only if that also fails to report the specific
    // reason — never to claim it has "no files in memory" or "no access".
    if any_failed {
        text.push_str("\n\n[ATTACHMENT NOTE] One or more attached files could not be inlined (reason is inline above). First retry by calling read_file with the full absolute path shown next to the failed file — read_file opens a file the user attached in this chat. Project files use a project-relative path, not the bot terminal. If read_file also fails, tell the user the specific file and the exact reason in one sentence, then continue answering from the rest of the request. Never say you have no files in memory or no access.");
    }
    text
}

/// Persist the turn's recovery story to the bot's EXPERIENCE.md so the next
/// similar task starts smarter. Idempotent per turn via take() on the first
/// failure; turns without tool failures leave nothing behind.
fn note_coworker_lesson(state: &AppState, bot_id: &str, first_failure: &mut Option<String>, install_lesson: &mut Option<String>, ended_in_failure: bool) {
    if let Some(lesson) = install_lesson.take() {
        let _ = first_failure.take();
        crate::coworker::record_lesson(&state.home, bot_id, &lesson);
        return;
    }
    let Some(desc) = first_failure.take() else { return };
    let lesson = if ended_in_failure {
        format!("'{desc}' failed and the turn ended reporting the blocker. On similar tasks, try a different surface first (a script, browser or desktop automation, or fix the missing dependency) before the approach that broke.")
    } else {
        format!("'{desc}' failed mid-task; recovered by pivoting approaches and finished. Prefer the working alternative on similar tasks.")
    };
    crate::coworker::record_lesson(&state.home, bot_id, &lesson);
}

fn run_turn(state: &AppState, thread_id: &str, turn_id: &str, bot_id: &str, provider_id: &str, system: &str, secrets: &HashMap<String, String>, model: Option<&str>, effort: &str, tools: &[Value], allow_code: bool, allow_computer: bool, allow_browser: bool, allow_file: bool, contract: &crate::coworker::Contract, current_user_text: &str, attachments: &[String]) -> std::result::Result<String, String> {
    let epoch = turn_epoch();
    let (mut messages, prior_attachments) = with_db(state, |conn| history_with_attachments(conn, thread_id, system))?;
    let mut effective_attachments = attachments.to_vec();
    for path in prior_attachments {
        if !effective_attachments.iter().any(|existing| existing == &path) {
            effective_attachments.push(path);
        }
    }
    // The transcript stores the clean display text (prompt + attachment chips),
    // but the model still needs the full current-turn content — including the
    // inlined attached-file bodies. Swap the trailing user message (this turn's)
    // for the composed text so attachments reach the model without flooding the
    // visible bubble or the replayed history of later turns.
    if !current_user_text.trim().is_empty() {
        if let Some(last_user) = messages.iter_mut().rev().find(|message| message.role == "user") {
            last_user.content = current_user_text.to_string();
        }
    }
    // Keep the full conversation history intact even on quick/direct questions
    // so switching models mid-session never wipes prior context.
    let raw = if current_user_text.trim().is_empty() {
        messages.iter().rev().find(|message| message.role == "user").map(|message| message.content.clone()).unwrap_or_default()
    } else {
        current_user_text.to_string()
    };
    let head = question_head(&raw);
    let quick = attachments.is_empty() && quick_response(&head);
    if quick {
        if let Some(system_msg) = messages.iter_mut().find(|message| message.role == "system") {
            system_msg.content.push_str("\n\nAnswer this message concisely using the conversation and your knowledge without calling tools.");
        }
    }
    bind_selected_model(&mut messages, model);
    let active: &[Value] = if quick { &[] } else { tools };
    let mut last_text = String::new();
    let mut tools_executed_total = 0usize;
    // Co-worker dead-loop guard: (tool, args) signatures that already failed
    // this turn. Two identical failures block a third identical retry and the
    // model is forced to pivot. `last_failure` powers the verification gate
    // that stops the bot from signing off while its last action failed.
    let mut failed_sigs: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut tool_consecutive_failures: std::collections::HashMap<String, u32> = std::collections::HashMap::new();
    let mut last_failure: Option<(String, String)> = None;
    let mut first_failure: Option<String> = None;
    let mut install_lesson: Option<String> = None;
    let mut gates_injected = 0u8;
    let mut shop_nudges = 0u8;
    let mut shop_picks = 0u8;
    // A coding agent, another bot, or an external tool has returned. The turn
    // stays on that result until the reply verifies it instead of asking to continue.
    let mut handoff_open = false;
    let mut handoff_nudges = 0u8;
    // A thought is not an answer. Two nudges, then a finished thought may stand.
    let mut unfinished = 0u8;
    // Pivot ladder needs to know which surfaces this bot may actually use, and
    // the definition of done collects real tool proofs as the turn runs.
    let surfaces = crate::coworker::Surfaces { computer: allow_computer, browser: allow_browser, files: allow_code && allow_file };
    let mut dod_proofs: Vec<crate::coworker::Proof> = Vec::new();
    let mut ran_tools: Vec<String> = Vec::new();
    // Live-activity writes are deduped: the pill only re-renders when the
    // detail actually changes, so identical consecutive markers skip the DB.
    let mut last_activity = String::new();
    // A stuck browser step keeps its reason on the pill through the next model
    // call. A generic "evaluating" line was hiding why the turn had stopped.
    let mut hold_status = String::new();
    let turn_started = Instant::now();
    let mut coding_wait = Duration::ZERO;
    let mut coding_result = None;
    let bot_handle: String = with_db(state, |conn| {
        conn.query_row("SELECT handle FROM bot_profiles WHERE id=?1", params![bot_id], |r| r.get(0))
            .unwrap_or_else(|_| "@assistant".into())
    });
    let mut last_progress_note = String::new();
    let mut last_progress_at = turn_started;
    let mut explicit_final: Option<String> = None;
    let mut built_needs_check = false;
    let mut double_checked = false;
    let mut note_activity = |conn: &rusqlite::Connection, detail: &str| {
        if detail != last_activity {
            last_activity.clear();
            last_activity.push_str(detail);
            let _ = db::record_turn_activity(conn, thread_id, turn_id, detail);
        }
    };
    with_db(state, |conn| note_activity(conn, if quick { "answering" } else { "analyzing request and checking tools..." }));
    for _round in 0..TOOL_ROUNDS {
        if turn_epoch() != epoch {
            return Err("The reply was cleared. Send the question again.".into());
        }
        if _round > 0 && turn_over_budget(turn_started, coding_wait, &messages) {
            return Ok(close_reply(state, thread_id, turn_id, current_user_text, contract, &dod_proofs, &ran_tools, BUDGET_NOTE.into()));
        }
        if _round >= 2 && last_progress_at.elapsed() >= Duration::from_secs(12) && !ran_tools.is_empty() {
            let recent: String = ran_tools.iter().rev().take(3).cloned().collect::<Vec<_>>().join(", ");
            let milestone = format!("Working in background · completed {recent}; running next step...");
            if milestone != last_progress_note {
                last_progress_note = milestone.clone();
                with_db(state, |conn| post_progress_update(conn, thread_id, turn_id, &bot_handle, &milestone));
            }
            last_progress_at = Instant::now();
        }
        if _round > 0 {
            let detail = if hold_status.is_empty() {
                "evaluating tool results and planning next step...".to_string()
            } else {
                hold_status.clone()
            };
            with_db(state, |conn| note_activity(conn, &detail));
        } else {
            with_db(state, |conn| note_activity(conn, "consulting model for next action..."));
        }
        let round_effort = if quick { "fast" } else { effort };
        let mut completion = match answer(state, provider_id, &messages, secrets, model, round_effort, active) {
            Ok(c) => c,
            Err(err) => {
                if turn_epoch() != epoch || reply_was_cleared(&err) {
                    return Err("The reply was cleared. Send the question again.".into());
                }
                if tools_executed_total > 0 {
                    messages.push(ChatMsg::new(
                        "user",
                        format!("Note: A tool/model issue occurred: {err}. Please provide your final response to the user based on the tool steps executed so far."),
                    ));
                    break;
                }
                return Err(err);
            }
        };
        if quick {
            return quick_reply(completion, || {
                messages.push(ChatMsg::new("user", "Answer in prose. Do not call a tool."));
                answer(state, provider_id, &messages, secrets, model, "fast", &[])
            });
        }
        let thinking = completion.thinking.trim().to_string();
        let (clean_text, fence_calls) = extract_all_tool_calls(&completion.text);
        let mut calls = if completion.tool_calls.is_empty() {
            fence_calls
        } else {
            completion.tool_calls
        };
        completion.text = clean_text;
        if calls.is_empty() {
            // Verification gate: refuse to let the turn end on a failed action.
            // Injected at most twice per turn so a genuinely blocked task can
            // still be reported honestly instead of looping forever.
            if gates_injected < 2 {
                if let Some((tool, failure)) = &last_failure {
                    gates_injected += 1;
                    let failure = failure.clone();
                    let tool = tool.clone();
                    messages.push(ChatMsg::new(
                        "user",
                        format!(
                            "[VERIFICATION GATE] Your last action (`{tool}`) failed: {failure}\nDo not report success. Either fix the problem with a different approach and verify it, or state plainly what failed, what you already tried, and what remains. Identical retries of a failed action are blocked."
                        ),
                    ));
                    last_failure = None;
                    continue;
                }
                if let Some(missing) = contract.unmet_with(&dod_proofs, &ran_tools) {
                    gates_injected += 1;
                    let required = contract.requirement_line().unwrap_or_default();
                    messages.push(ChatMsg::new(
                        "user",
                        format!(
                            "[DEFINITION-OF-DONE GATE] The task is not verified yet. Still missing: {missing}.\nRequired proof:\n{required}\nProduce the missing proof with your tools now. If one check is genuinely impossible, say plainly which and why; do not claim it passed."
                        ),
                    ));
                    continue;
                }
                if built_needs_check && !double_checked && !turn_over_budget(turn_started, coding_wait, &messages) {
                    double_checked = true;
                    gates_injected += 1;
                    messages.push(ChatMsg::new(
                        "user",
                        "[POST-BUILD DOUBLE-CHECK] You created or edited files, workflows, skills, or schedules. Verify the built output now after your last change (run checks/tests/lint or read back what was saved), fix any issue you find, and confirm cleanly before finishing.",
                    ));
                    continue;
                }
            }
            if let Some(nudge) = crate::shopping::nudge(current_user_text, shop_picks, &mut shop_nudges) {
                messages.push(ChatMsg::new("user", nudge));
                continue;
            }
            let mut text = completion.text.trim().to_string();
            if !thinking.is_empty() {
                with_db(state, |conn| insert_step_in(conn, thread_id, turn_id, "assistant", provider_id, &thinking, "thinking", &json!({}), 0).map_err(|error| error.0))?;
            }
            // Thinking-only is the turn stopping mid-run. Ask again with tools
            // still on. A cut-off thought is not published as the answer.
            if thinking_holds_the_turn(&text, &thinking, !calls.is_empty()) && tools_executed_total == 0 && unfinished < 2 && !turn_stopped() {
                unfinished += 1;
                messages.push(ChatMsg::new("assistant", thinking.clone()));
                messages.push(ChatMsg::new("user", "That reply was only a private thought. Call the tool now, or write the complete answer to the user. Do not stop after another thought."));
                continue;
            }
            if text.is_empty() && (tools_executed_total > 0 || thinking.is_empty()) {
                let picked = ran_tools.iter().any(|name| name == "shop_pick");
                let prompt_msg = crate::shopping::shop_close(current_user_text, picked).unwrap_or(if tools_executed_total > 0 {
                    "Please provide your complete, final response to the user based on the tool results above. Explain clearly what you did, what was found, and any next steps."
                } else {
                    "Please provide your response to the user. Do not return an empty reply."
                });
                messages.push(ChatMsg::new("user", prompt_msg));
                let tool_set: &[Value] = if tools_executed_total > 0 { &[] } else { active };
                if let Ok(mut synthesis) = answer(state, provider_id, &messages, secrets, model, effort, tool_set) {
                    let (clean_syn, syn_calls) = extract_all_tool_calls(&synthesis.text);
                    if synthesis.tool_calls.is_empty() && !syn_calls.is_empty() {
                        synthesis.tool_calls = syn_calls;
                    }
                    if !synthesis.tool_calls.is_empty() {
                        calls = synthesis.tool_calls;
                        completion.text = clean_syn;
                    } else {
                        let syn_text = clean_syn.trim().to_string();
                        if !syn_text.is_empty() {
                            text = syn_text;
                        }
                    }
                }
            }
            if calls.is_empty() {
                if handoff_open && handoff_nudges < 1 && (text.trim().is_empty() || crate::coworker::defers_to_user(&text)) {
                    handoff_nudges += 1;
                    messages.push(ChatMsg::new(
                        "user",
                        "[HANDOFF] The result is back. Verify it now and answer the user with what changed and what you checked. Do not ask permission to continue, and do not wait for the user to ask.",
                    ));
                    continue;
                }
                note_coworker_lesson(state, bot_id, &mut first_failure, &mut install_lesson, last_failure.is_some());
                let text = if !text.is_empty() {
                    text
                } else if tools_executed_total > 0 {
                    return Err("The model stopped before writing a final answer. The tool results are shown above.".into());
                } else if completion.truncated {
                    return Err("The reply was cut off before it finished. Send it again.".into());
                } else {
                    return Err(EMPTY_REPLY.into());
                };
                let text = crate::shopping::strip_product_table(current_user_text, ran_tools.iter().any(|name| name == "shop_pick"), &text);
                return Ok(close_reply(state, thread_id, turn_id, current_user_text, contract, &dod_proofs, &ran_tools, text));
            }
        }
        if !completion.text.trim().is_empty() {
            last_text = completion.text.trim().to_string();
        }
        let batch_has_send_msg = calls.iter().any(|c| c.name == "send_message");
        let batch_has_coding_handoff = calls.iter().any(|c| c.name == "assign_coding_agent");
        if !batch_has_send_msg && !completion.text.trim().is_empty() {
            let raw_note = completion.text.trim();
            if !raw_note.starts_with("Calling tools:") && raw_note.len() >= 12 && raw_note != last_progress_note {
                last_progress_note = raw_note.to_string();
                last_progress_at = Instant::now();
                with_db(state, |conn| post_progress_update(conn, thread_id, turn_id, &bot_handle, raw_note));
            }
        }
        if !thinking.is_empty() {
            with_db(state, |conn| note_activity(conn, "thinking through the next step…"));
        }
        let assistant_text = if completion.text.trim().is_empty() {
            let tool_names = calls.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ");
            format!("Calling tools: {tool_names}")
        } else {
            completion.text
        };
        with_db(state, |conn| -> std::result::Result<(), String> {
            if !thinking.is_empty() {
                insert_step_in(conn, thread_id, turn_id, "assistant", provider_id, &thinking, "thinking", &json!({}), 0).map_err(|error| error.0)?;
            }
            Ok(())
        })?;
        let arguments: Vec<_> = calls.iter_mut().enumerate().map(|(index, call)| call.prepare(index)).collect();
        messages.push(ChatMsg::assistant_tools(assistant_text, calls.clone()));
        for (call, parsed) in calls.into_iter().zip(arguments) {
            let args = parsed.as_ref().unwrap_or(&Value::Null);
            let detail = match call.name.as_str() {
                "workspace_webapp" => {
                    let action = args["action"].as_str().unwrap_or("running");
                    let target = args["app"].as_str().unwrap_or("webapp");
                    format!("workspace webapp: {action} ({target})")
                }
                "desktop_app" => {
                    let action = args["action"].as_str().unwrap_or("running");
                    let target = args["app"].as_str().unwrap_or("app");
                    format!("desktop app: {action} ({target})")
                }
                "install_skill" => "installing skill from source...".into(),
                "install_plugin" => "installing plugin from source...".into(),
                "connect_mcp" => "connecting MCP server...".into(),
                "assign_coding_agent" => "Preparing the coding agent handoff…".into(),
                "inspect_page" | "read_page" | "click_control" | "type_text" | "scroll_page" | "find_control" | "wait_for" | "computer_shell" => {
                    let bit = args
                        .as_object()
                        .and_then(|obj| obj.values().find_map(Value::as_str))
                        .unwrap_or_default();
                    crate::computer_subsystem::live_browser_status(&call.name, bit)
                }
                _ => {
                    let bit = args
                        .as_object()
                        .and_then(|obj| obj.values().find_map(Value::as_str))
                        .unwrap_or_default();
                    let bit: String = bit.chars().take(56).collect();
                    if bit.is_empty() { call.name.clone() } else { format!("{} · {}", call.name, bit) }
                }
            };
            with_db(state, |conn| note_activity(conn, &detail));
            if turn_epoch() != epoch {
                return Err("The reply was cleared. Send the question again.".into());
            }
            let started = Instant::now();
            if call.name == "send_message" && parsed.is_some() {
                let text = args
                    .get("text")
                    .or_else(|| args.get("message"))
                    .or_else(|| args.get("content"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("update").trim().to_ascii_lowercase();
                if text.is_empty() {
                    messages.push(ChatMsg::tool_result(&call.id, "send_message", "send_message needs text."));
                    continue;
                }
                if mode == "final" {
                    if let Some(reason) = defer_handoff_final(batch_has_coding_handoff, handoff_open, &mut handoff_nudges, &text) {
                        messages.push(ChatMsg::tool_result(&call.id, "send_message", reason));
                        continue;
                    }
                    if let Some((tool, fail_msg)) = &last_failure {
                        messages.push(ChatMsg::tool_result(
                            &call.id,
                            "send_message",
                            format!("Cannot send final message while `{tool}` failed: {fail_msg}. Fix or explain the blocker first."),
                        ));
                        continue;
                    }
                    if let Some(missing) = contract.unmet_with(&dod_proofs, &ran_tools) {
                        messages.push(ChatMsg::tool_result(
                            &call.id,
                            "send_message",
                            format!("Cannot finalize yet; missing required proof: {missing}."),
                        ));
                        continue;
                    }
                    if built_needs_check && !double_checked && gates_injected < 2 && !turn_over_budget(turn_started, coding_wait, &messages) {
                        double_checked = true;
                        gates_injected += 1;
                        messages.push(ChatMsg::tool_result(
                            &call.id,
                            "send_message",
                            "[POST-BUILD DOUBLE-CHECK] Verify what you just built or automated (tests/lint/readback) before finalizing.",
                        ));
                        continue;
                    }
                    explicit_final = Some(text);
                    messages.push(ChatMsg::tool_result(&call.id, "send_message", "Final response accepted."));
                    break;
                }
                if text != last_progress_note {
                    last_progress_note = text.clone();
                    with_db(state, |conn| post_progress_update(conn, thread_id, turn_id, &bot_handle, &text));
                }
                last_progress_at = Instant::now();
                messages.push(ChatMsg::tool_result(&call.id, "send_message", "Progress update posted. Keep finishing the remaining steps."));
                continue;
            }
            tools_executed_total += 1;
            // Dead-loop guard: a third identical attempt at an action that
            // already failed twice never reaches the tool layer. The model
            // receives the block as the tool result and must pivot.
            let sig = crate::coworker::action_signature(&call.name, args);
            let already_failed = failed_sigs.get(&sig).copied().unwrap_or(0);
            let blocked = already_failed >= 2;
            let (action, payload, mut output) = if blocked {
                (
                    "handoff_capsule".to_string(),
                    json!({"guard": "dead_loop", "tool": call.name}),
                    "[BLOCKED BY DEAD-LOOP GUARD] This exact action already failed twice in this turn, so the identical retry is disabled. Change the approach: different tool or arguments, fix the underlying cause, write a script, use browser or desktop automation, or report precisely what is blocked and why.".to_string(),
                )
            } else if parsed.is_none() {
                ("message".into(), json!({"failed": true}), format!("{} needs a JSON object for its arguments.", call.name))
            } else if call.name == "assign_coding_agent" && allow_code && allow_file {
                let task = args.get("task").or_else(|| args.get("prompt")).and_then(Value::as_str).unwrap_or("");
                let agent = args["agent"].as_str().unwrap_or("");
                let model = args["model"].as_str().unwrap_or("");
                let (action, payload, output) = crate::workspace_git::assign_coding_agent(
                    state, bot_id, agent, task, model, || turn_epoch() != epoch,
                    |detail, milestone| with_db(state, |conn| {
                        if turn_epoch() != epoch { return; }
                        if milestone {
                            post_progress_update(conn, thread_id, turn_id, &bot_handle, detail);
                        } else {
                            let _ = db::record_turn_activity(conn, thread_id, turn_id, detail);
                        }
                    }),
                );
                coding_wait += started.elapsed();
                last_progress_at = Instant::now();
                (action, payload, attach_injection(state, output))
            } else {
                execute_tool(state, thread_id, bot_id, call.name.as_str(), args, allow_code, allow_computer, allow_browser, allow_file, &effective_attachments)
            };
            if turn_epoch() != epoch {
                return Err("The reply was cleared. Send the question again.".into());
            }
            let ms = started.elapsed().as_millis() as i64;
            let name = call.name.clone();
            let failed = !blocked && crate::coworker::tool_failed(&action, &payload, &output);
            if failed {
                if install_lesson.is_none() {
                    install_lesson = crate::coworker::killed_install_lesson(&output);
                }
                let entry = failed_sigs.entry(sig).or_insert(0);
                *entry += 1;
                let t_fail = tool_consecutive_failures.entry(name.clone()).or_insert(0);
                *t_fail += 1;
                if *t_fail >= 5 {
                    let end_msg = format!("Tool `{name}` failed 5 consecutive times. Ending run per safety contract.");
                    with_db(state, |conn| -> std::result::Result<(), String> {
                        insert_step_in(conn, thread_id, turn_id, "system", "tool-circuit-breaker", &end_msg, "handoff_capsule", &json!({"guard": "repeated_tool_failure", "tool": name, "failures": 5}), ms).map_err(|error| error.0)?;
                        Ok(())
                    })?;
                    note_coworker_lesson(state, bot_id, &mut first_failure, &mut install_lesson, true);
                    return Ok(close_reply(
                        state,
                        thread_id,
                        turn_id,
                        current_user_text,
                        contract,
                        &dod_proofs,
                        &ran_tools,
                        format!("Execution stopped: Tool `{name}` failed 5 consecutive times. The model will not keep retrying."),
                    ));
                }
                if *entry == 1 {
                    let args_short = serde_json::to_string(args).unwrap_or_default().chars().take(120).collect::<String>();
                    first_failure = Some(format!("{name} {args_short}"));
                }
                last_failure = Some((name.clone(), output.chars().take(180).collect::<String>()));
                // Pivot ladder: the next approach rides along in the tool result
                // so a failure always arrives with a direction, never a dead end.
                let pivot = crate::coworker::pivot_for(&name, &output, *entry, failed_sigs.len() as u32, surfaces);
                output.push_str(&format!("\n\n[SYSTEM PIVOT DIRECTIVE] {}", pivot.directive));
            } else if !blocked {
                tool_consecutive_failures.remove(&name);
                last_failure = None;
                // A rejected shop_pick is not a card yet, so the shopping nudge can still ask for one.
                let shop_miss = name == "shop_pick" && payload.get("failed").and_then(|value| value.as_bool()) == Some(true);
                if !shop_miss && !ran_tools.iter().any(|ran| ran == &name) {
                    ran_tools.push(name.clone());
                }
                if name == "call_mcp" {
                    if let Some(inner) = args.get("tool").and_then(|value| value.as_str()).map(str::trim).filter(|value| !value.is_empty()) {
                        if !ran_tools.iter().any(|ran| ran == inner) {
                            ran_tools.push(inner.to_string());
                        }
                    }
                }
                for proof in crate::coworker::proofs_of(&name, &payload, false) {
                    if !dod_proofs.contains(&proof) {
                        dod_proofs.push(proof);
                    }
                }
                let coding_wrote = name == "assign_coding_agent"
                    && payload.get("files").and_then(|v| v.as_array()).is_some_and(|a| !a.is_empty());
                let is_build_write = matches!(name.as_str(), "save_workflow" | "schedule_routine" | "install_skill" | "install_plugin")
                    || coding_wrote
                    || (name == "workspace_file" && matches!(args.get("action").and_then(|v| v.as_str()).unwrap_or("").trim(), "write" | "create" | "append" | "edit"));
                if is_build_write {
                    built_needs_check = true;
                } else if matches!(name.as_str(), "terminal_command" | "sandbox_command" | "read_file" | "list_files" | "read_page" | "inspect_page" | "wait_for" | "web_fetch" | "list_skills" | "list_plugins") {
                    built_needs_check = false;
                }
            }
            if matches!(name.as_str(), "assign_coding_agent" | "delegate_task" | "call_mcp") {
                last_text.clear();
                handoff_open = true;
            }
            if action == "coding_agent" {
                coding_result = Some(payload["accepted"].as_bool() == Some(true));
                hold_status = "Reviewing the coding agent's report and checking the result…".into();
                with_db(state, |conn| post_progress_update(conn, thread_id, turn_id, &bot_handle, &hold_status));
            } else if let Some(line) = crate::computer_subsystem::stuck_line(&output) {
                hold_status = line.clone();
                with_db(state, |conn| note_activity(conn, &line));
            } else if !failed {
                hold_status.clear();
            }
            let added = with_db(state, |conn| -> std::result::Result<u8, String> {
                if !blocked {
                    record_tool(conn, bot_id, thread_id, &name, args, &output);
                }
                if blocked {
                    insert_step_in(conn, thread_id, turn_id, "system", "dead-loop-guard", &output, "handoff_capsule", &payload, ms).map_err(|error| error.0)?;
                    return Ok(0);
                }
                let cards = if action == "shop_pick" {
                    payload.get("cards").and_then(|value| value.as_array()).filter(|list| !list.is_empty()).cloned()
                } else {
                    None
                };
                if let Some(cards) = cards {
                    let count = cards.len() as u8;
                    for card in &cards {
                        insert_step_in(conn, thread_id, turn_id, "tool", &name, &output, "shop_pick", card, ms).map_err(|error| error.0)?;
                    }
                    Ok(count)
                } else {
                    insert_step_in(conn, thread_id, turn_id, "tool", &name, &output, &action, &payload, ms).map_err(|error| error.0)?;
                    Ok(0)
                }
            })?;
            shop_picks = shop_picks.saturating_add(added);
            messages.push(ChatMsg::tool_result(&call.id, &name, output));
        }
        if explicit_final.is_some() {
            break;
        }
    }

    if turn_epoch() != epoch {
        return Err("The reply was cleared. Send the question again.".into());
    }

    if let Some(final_text) = explicit_final {
        note_coworker_lesson(state, bot_id, &mut first_failure, &mut install_lesson, last_failure.is_some());
        let final_text = crate::shopping::strip_product_table(current_user_text, ran_tools.iter().any(|name| name == "shop_pick"), &final_text);
        return Ok(close_reply(state, thread_id, turn_id, current_user_text, contract, &dod_proofs, &ran_tools, final_text));
    }

    // Final synthesis: if tools ran, ask the model to produce its final answer explaining findings and results
    note_coworker_lesson(state, bot_id, &mut first_failure, &mut install_lesson, last_failure.is_some());
    if tools_executed_total > 0 && !turn_over_budget(turn_started, coding_wait, &messages) {
        let picked = ran_tools.iter().any(|name| name == "shop_pick");
        let close = crate::shopping::shop_close(current_user_text, picked).unwrap_or("Please provide your complete, final response to the user based on the tool results above. Lead with verified outcomes, highlight key business/automation impacts and concrete next moves, and state any skipped checks or risks honestly. For research, do not repeat the evidence dump: independently synthesize, deduplicate, and rank findings with dates and Markdown source links. If a tool delivered an image or video, put the full delivered path in a markdown code span.");
        messages.push(ChatMsg::new("user", close));
        if let Ok(synthesis) = answer(state, provider_id, &messages, secrets, model, effort, &[]) {
            let mut syn_text = synthesis.text.trim().to_string();
            if handoff_open && handoff_nudges < 1 && (syn_text.is_empty() || crate::coworker::defers_to_user(&syn_text)) {
                messages.push(ChatMsg::new("assistant", syn_text.clone()));
                messages.push(ChatMsg::new(
                    "user",
                    "[HANDOFF] The result is back. Verify it now and answer the user with what changed and what you checked. Do not ask permission to continue, and do not wait for the user to ask.",
                ));
                if let Ok(again) = answer(state, provider_id, &messages, secrets, model, effort, &[]) {
                    let again_text = again.text.trim().to_string();
                    if !again_text.is_empty() {
                        syn_text = again_text;
                    }
                }
            }
            if !syn_text.is_empty() {
                let syn_text = crate::shopping::strip_product_table(current_user_text, ran_tools.iter().any(|name| name == "shop_pick"), &syn_text);
                return Ok(close_reply(state, thread_id, turn_id, current_user_text, contract, &dod_proofs, &ran_tools, syn_text));
            }
        }
    }

    let text = if turn_over_budget(turn_started, coding_wait, &messages) {
        BUDGET_NOTE.into()
    } else if last_text.trim().is_empty() {
        match coding_result {
            Some(true) => "The coding agent returned a completion report above. The bot could not produce its final verification summary.".into(),
            Some(false) => "The coding agent stopped before reporting completion. Its report above shows the outcome and any changed files.".into(),
            None => "Finished tool execution. See the tool cards above for what ran.".into(),
        }
    } else {
        last_text
    };
    let text = crate::shopping::strip_product_table(current_user_text, ran_tools.iter().any(|name| name == "shop_pick"), &text);
    Ok(close_reply(state, thread_id, turn_id, current_user_text, contract, &dod_proofs, &ran_tools, text))
}

fn prompt_tokens(messages: &[ChatMsg]) -> u64 {
    let mut chars = 0usize;
    for message in messages {
        chars = chars.saturating_add(message.content.len());
        for call in &message.tool_calls {
            chars = chars.saturating_add(call.name.len());
            chars = chars.saturating_add(call.arguments.len());
        }
    }
    (chars / 4) as u64
}

fn turn_over_budget(started: Instant, coding_wait: Duration, messages: &[ChatMsg]) -> bool {
    started.elapsed().saturating_sub(coding_wait) >= TURN_WALL || prompt_tokens(messages) > TURN_PROMPT_TOKENS
}

fn defer_handoff_final(handoff_in_batch: bool, handoff_open: bool, nudges: &mut u8, text: &str) -> Option<&'static str> {
    if handoff_in_batch {
        return Some("Review the coding agent's result in the next model round before sending a final reply.");
    }
    if handoff_open && *nudges == 0 && crate::coworker::defers_to_user(text) {
        *nudges += 1;
        return Some("The handoff result is available. Continue verification in this turn and report the outcome.");
    }
    None
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::workspace_bridge::{read_request, write_response};
    use std::net::TcpListener;
    use std::sync::mpsc::channel;

    #[test]
    fn a_huge_prompt_stops_the_next_call() {
        let huge = "x".repeat((TURN_PROMPT_TOKENS as usize) * 4 + 8);
        assert!(turn_over_budget(Instant::now(), Duration::ZERO, &[ChatMsg::new("user", huge)]));
        let messages = [ChatMsg::new("user", "hello")];
        let started = Instant::now() - TURN_WALL;
        assert!(turn_over_budget(started, Duration::ZERO, &messages));
        assert!(!turn_over_budget(started, TURN_WALL, &messages));
    }

    #[test]
    fn coding_handoff_gets_another_round_before_the_bot_can_finalize() {
        let mut nudges = 0;
        assert!(defer_handoff_final(true, false, &mut nudges, "The task is done.").is_some());
        assert!(defer_handoff_final(true, true, &mut nudges, "The task is done.").is_some());
        assert_eq!(nudges, 0);
        assert!(defer_handoff_final(false, true, &mut nudges, "Should I continue and verify the diff?").is_some());
        assert_eq!(nudges, 1);
        assert!(defer_handoff_final(false, true, &mut nudges, "Checked the result.").is_none());
    }

    #[test]
    fn a_closed_port_fails_quickly() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let started = Instant::now();
        let result = http_call(HttpJob {
            method: "GET",
            url: format!("http://127.0.0.1:{port}/nope"),
            bearer: None,
            headers: Vec::new(),
            json_body: None,
            form: None,
            limit: Duration::from_secs(5),
            cancel_on_refresh: false,
        });
        let err = result.expect_err("closed port should fail");
        assert!(
            err.contains("Could not reach the model host"),
            "closed port should be a connect failure, got {err}"
        );
        assert!(started.elapsed() < Duration::from_secs(4), "model http did not fail fast: {err}");
    }

    #[test]
    fn cancelling_a_model_request_drops_the_open_response_body() {
        use std::io::{Read, Write};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (cancel, cancelled) = tokio::sync::oneshot::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            read_request(&mut socket).unwrap();
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 20\r\n\r\npart").unwrap();
            std::thread::sleep(Duration::from_millis(100));
            cancel.send(()).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            let closed = socket.read(&mut [0]);
            assert!(matches!(closed, Ok(0)) || closed.is_err_and(|error| {
                matches!(error.kind(), std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted)
            }));
        });
        let result = http_runtime().block_on(send_job(HttpJob {
            method: "GET",
            url,
            bearer: None,
            headers: Vec::new(),
            json_body: None,
            form: None,
            limit: Duration::from_secs(5),
            cancel_on_refresh: true,
        }, async { cancelled.await.unwrap() }));
        assert!(reply_was_cleared(&result.unwrap_err()));
        server.join().unwrap();
    }

    #[test]
    fn unrelated_provider_requests_can_finish_while_one_is_waiting() {
        let slow = TcpListener::bind("127.0.0.1:0").unwrap();
        let fast = TcpListener::bind("127.0.0.1:0").unwrap();
        let job = |addr, limit| HttpJob {
            method: "GET",
            url: format!("http://{addr}/test"),
            bearer: None,
            headers: Vec::new(),
            json_body: None,
            form: None,
            limit,
            cancel_on_refresh: false,
        };
        let slow_job = job(slow.local_addr().unwrap(), Duration::from_secs(10));
        let fast_job = job(fast.local_addr().unwrap(), Duration::from_secs(2));
        let (waiting, started) = channel();
        let (release, finish) = channel();
        let slow_server = std::thread::spawn(move || {
            let (mut socket, _) = slow.accept().unwrap();
            read_request(&mut socket).unwrap();
            waiting.send(()).unwrap();
            finish.recv_timeout(Duration::from_secs(5)).unwrap();
            write_response(&mut socket, 200, "text/plain", b"slow").unwrap();
        });
        let fast_server = std::thread::spawn(move || {
            let (mut socket, _) = fast.accept().unwrap();
            read_request(&mut socket).unwrap();
            let _ = write_response(&mut socket, 200, "text/plain", b"fast");
        });
        let slow_call = std::thread::spawn(move || http_call(slow_job));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let fast_reply = http_call(fast_job);
        release.send(()).unwrap();
        slow_server.join().unwrap();
        assert_eq!(slow_call.join().unwrap().unwrap().1, "slow");
        assert_eq!(fast_reply.unwrap().1, "fast");
        fast_server.join().unwrap();
    }

    #[test]
    fn ollama_chat_sends_one_request_to_the_selected_model() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let (head, _, body) = read_request(&mut socket).unwrap();
                let chat = head.starts_with("POST /api/chat ");
                requests.push(head);
                let reply = if chat {
                    assert_eq!(serde_json::from_slice::<Value>(&body).unwrap()["model"], "mock");
                    br#"{"message":{"content":"Hello"}}"#.as_slice()
                } else {
                    br#"{"models":[]}"#.as_slice()
                };
                write_response(&mut socket, 200, "application/json", reply).unwrap();
                if chat { break; }
            }
            requests
        });
        let reply = ollama(&base, "mock", &[ChatMsg::new("user", "Hi")], "fast", &[]).unwrap();
        assert_eq!(reply.text, "Hello");
        assert_eq!(server.join().unwrap(), ["POST /api/chat HTTP/1.1"]);
    }
}

fn close_reply(state: &AppState, thread_id: &str, turn_id: &str, user_text: &str, contract: &crate::coworker::Contract, proofs: &[crate::coworker::Proof], ran: &[String], text: String) -> String {
    let missing = contract.unmet_with(proofs, ran);
    let text = if let Some(missing) = missing.as_ref() {
        if text.contains(missing.as_str()) { text } else { format!("{text}\n\nStill open: {missing}.") }
    } else {
        text
    };
    let text = with_db(state, |conn| attach_delivered_media(conn, thread_id, turn_id, text));
    let checks_open = !contract.checks.is_empty() || !contract.tools.is_empty();
    let _ = with_db(state, |conn| crate::bots::settle_task(conn, thread_id, turn_id, user_text, checks_open, missing.as_deref()));
    text
}

fn preview_media(path: &str) -> bool {
    if path.contains('`') || path.contains('\n') || path.contains('\r') {
        return false;
    }
    let ext = Path::new(path).extension().and_then(|ext| ext.to_str()).unwrap_or("");
    matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "mp4" | "webm" | "mov" | "mkv")
}

fn delivered_media_paths(conn: &Connection, thread_id: &str, turn_id: &str) -> Vec<String> {
    let mut out = Vec::new();
    let Ok(mut stmt) = conn.prepare("SELECT action_payload_json FROM execution_steps WHERE thread_id=?1 AND turn_id=?2 AND role='tool'") else {
        return out;
    };
    let Ok(rows) = stmt.query_map(params![thread_id, turn_id], |row| row.get::<_, String>(0)) else {
        return out;
    };
    for row in rows.flatten() {
        let Ok(value) = serde_json::from_str::<Value>(&row) else { continue };
        let Some(path) = value.get("delivered").and_then(|item| item.as_str()) else { continue };
        if preview_media(path) && !out.iter().any(|item| item == path) {
            out.push(path.to_string());
        }
    }
    out
}

fn attach_delivered_media(conn: &Connection, thread_id: &str, turn_id: &str, text: String) -> String {
    attach_media_paths(text, &delivered_media_paths(conn, thread_id, turn_id))
}

fn attach_media_paths(mut text: String, paths: &[String]) -> String {
    for path in paths {
        if path.is_empty() || text.contains(path.as_str()) {
            continue;
        }
        if !text.ends_with('\n') {
            text.push('\n');
        }
        text.push('\n');
        text.push('`');
        text.push_str(path);
        text.push('`');
    }
    text
}

fn task_title(prompt: &str) -> String {
    let line = prompt.lines().next().unwrap_or("").trim();
    let title: String = line.chars().take(36).collect();
    let title = title.trim().to_string();
    if title.is_empty() { "New task".to_string() } else { title }
}

fn turn_thread(conn: &Connection, title_source: &str, provider_override: Option<&str>) -> Result<String> {
    if let Some(id) = pinned_thread() {
        db::require_thread(conn, &id)?;
        return Ok(id);
    }
    ensure_thread(conn, title_source, provider_override)?;
    let thread_id = db::kv_get(conn, "active_thread")?.ok_or_else(|| err("no active thread"))?;
    db::require_thread(conn, &thread_id)?;
    Ok(thread_id)
}

fn ensure_thread(conn: &Connection, prompt: &str, provider_override: Option<&str>) -> Result<()> {
    let override_id = provider_override.map(str::trim).filter(|value| !value.is_empty());
    if let Some(id) = db::kv_get(conn, "active_thread")? {
        let live: i64 = conn.query_row("SELECT COUNT(*) FROM chat_threads WHERE id = ?1", params![id], |row| row.get(0))?;
        if live == 1 {
            if let Some(provider) = override_id {
                conn.execute("UPDATE chat_threads SET active_model_override_id = ?1 WHERE id = ?2", params![provider, id])?;
            }
            return Ok(());
        }
    }
    let profile = ensure_profile(conn)?;
    let id = crate::util::nid("thread");
    let title = task_title(prompt);
    conn.execute(
        "INSERT INTO chat_threads (id, bot_profile_id, title, active_model_override_id, status, compacted_context_capsule, is_pinned, updated_at) VALUES (?1,?2,?3,?4,'idle','',0,?5)",
        params![id, profile, title, override_id, now_ms()],
    )?;
    db::kv_set(conn, "active_thread", &id)?;
    Ok(())
}

pub(crate) fn ensure_profile(conn: &Connection) -> Result<String> {
    if let Some(id) = db::kv_get(conn, "active_profile")? {
        let live: i64 = conn.query_row("SELECT COUNT(*) FROM bot_profiles WHERE id = ?1", params![id], |row| row.get(0))?;
        if live == 1 {
            return Ok(id);
        }
    }
    if let Ok(id) = conn.query_row("SELECT id FROM bot_profiles ORDER BY created_at LIMIT 1", [], |row| row.get::<_, String>(0)) {
        db::kv_set(conn, "active_profile", &id)?;
        return Ok(id);
    }
    if let Ok(id) = conn.query_row("SELECT id FROM bot_profiles WHERE handle = '@local'", [], |row| row.get::<_, String>(0)) {
        db::kv_set(conn, "active_profile", &id)?;
        return Ok(id);
    }
    let id = crate::util::nid("bot");
    conn.execute(
        "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, allow_computer_use, allow_browser_use, allow_code_exec, scoped_obsidian_folder, daily_wallet_limit_usd, is_pinned, role, created_at) VALUES (?1,'@local','Local operator','NW','Local operator. Created when a message was sent with no bot selected.','','','',1,1,1,'',5,1,'Local operator',?2)",
        params![id, now_ms()],
    )?;
    db::kv_set(conn, "active_profile", &id)?;
    Ok(id)
}

fn finish(conn: &Connection, thread_id: &str) -> Result<()> {
    conn.execute("DELETE FROM execution_steps WHERE action_type = 'turn_activity' AND thread_id = ?1", params![thread_id])?;
    let capsule = thread_capsule(conn, thread_id)?;
    let status: String = conn.query_row("SELECT status FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0))?;
    let next = match status.as_str() {
        "doing" | "blocked" | "waiting" => status,
        _ => "completed".into(),
    };
    conn.execute(
        "UPDATE chat_threads SET status = ?1, compacted_context_capsule = ?2, updated_at = ?3 WHERE id = ?4",
        params![next, capsule, now_ms(), thread_id],
    )?;
    Ok(())
}

fn thread_capsule(conn: &Connection, thread_id: &str) -> Result<String> {
    let mut stmt = conn.prepare(
        "SELECT role, content_markdown, action_type, action_payload_json FROM execution_steps WHERE thread_id = ?1 AND action_type NOT IN ('turn_activity', 'thinking', 'harness2_pipeline') ORDER BY created_at ASC",
    )?;
    let rows = stmt.query_map(params![thread_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?, row.get::<_, String>(3)?))
    })?;
    let rows: Vec<(String, String, String)> = rows
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|(role, _, _, payload_json)| !is_progress_update_step(role, payload_json))
        .map(|(role, content, action, _)| (role, content, action))
        .collect();
    let users: Vec<&str> = rows
        .iter()
        .filter(|(role, _, _)| role == "user")
        .map(|(_, content, _)| content.as_str())
        .collect();
    let goal = users.first().map(|content| clip(content, 500)).unwrap_or_default();
    let follow_ups: Vec<String> = users
        .iter()
        .skip(1)
        .rev()
        .take(3)
        .map(|content| clip(content, 240))
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let mut done: Vec<String> = rows
        .iter()
        .rev()
        .filter(|(role, _, _)| role == "assistant" || role == "tool")
        .take(6)
        .map(|(_, content, _)| clip(strip_tool_injection(content), 320))
        .filter(|text| !text.trim().is_empty())
        .collect();
    done.reverse();
    let (status, task_goal, task_next) = crate::bots::read_task(conn, thread_id);
    let mut parts = vec![format!("original_goal: {goal}")];
    if !follow_ups.is_empty() {
        parts.push(format!("user_follow_ups: {}", clip(&follow_ups.join(" | "), 700)));
    }
    if !done.is_empty() {
        parts.push(format!("completed_actions: {}", clip(&done.join(" | "), 1_800)));
    }
    if matches!(status.as_str(), "doing" | "blocked" | "waiting") && (!task_next.trim().is_empty() || !task_goal.trim().is_empty()) {
        parts.push(format!("open_task ({status}): {} — next: {}", clip(&task_goal, 240), clip(&task_next, 240)));
    }
    Ok(parts.join("\n"))
}

fn capsule_for(prompt: &str, reply: &str) -> String {
    let goal = clip(prompt, 400);
    let done = clip(&redact(reply), 800);
    format!("original_goal: {goal}\ncompleted_actions: {done}\npending_next_steps: continue from the last accepted card")
}

fn clip(s: &str, n: usize) -> String {
    let mut t = s.replace('\n', " ");
    if t.len() > n {
        truncate_utf8(&mut t, n);
        t.push('…');
    }
    t
}

fn failover(conn: &Connection, provider_id: &str, auto: &bool, profile_fallback: &str) -> Result<(String, Option<String>)> {
    if !auto {
        return Ok((provider_id.to_string(), None));
    }
    let quota: f64 = conn.query_row("SELECT quota_used_percent FROM provider_accounts WHERE id = ?1", params![provider_id], |r| r.get(0)).unwrap_or(0.0);
    if quota < 100.0 {
        return Ok((provider_id.to_string(), None));
    }
    match next_account(conn, provider_id, profile_fallback) {
        Some(next) => Ok((next, Some(capsule_for("continue the active task", "previous provider quota is marked full")))),
        None => Ok((provider_id.to_string(), None)),
    }
}

/// The bot's Fallback lane wins when it is a different provider that can
/// answer. Otherwise use the provider account's own fallback.
fn next_account(conn: &Connection, current: &str, profile_fallback: &str) -> Option<String> {
    let preferred = crate::chief_delegation::lane_id(profile_fallback);
    if !preferred.is_empty() && preferred != current {
        if let Some(next) = usable_account(conn, preferred) {
            return Some(next);
        }
    }
    fallback_of(conn, current).ok().flatten().filter(|next| next != current)
}

fn usable_account(conn: &Connection, id: &str) -> Option<String> {
    let id = crate::chief_delegation::lane_id(id);
    if id.is_empty() {
        return None;
    }
    let ready: Option<(String, i64)> = conn
        .query_row(
            "SELECT provider_type, has_secret FROM provider_accounts WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let (kind, has_secret) = ready?;
    if kind == "local_ollama" || has_secret != 0 {
        Some(id.to_string())
    } else {
        None
    }
}

fn fallback_of(conn: &Connection, provider_id: &str) -> Result<Option<String>> {
    let id: Option<String> = conn.query_row("SELECT fallback_account_id FROM provider_accounts WHERE id = ?1", params![provider_id], |r| r.get(0)).unwrap_or(None);
    let Some(id) = id.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let ready: Option<(String, i64)> = conn
        .query_row(
            "SELECT provider_type, has_secret FROM provider_accounts WHERE id = ?1",
            params![id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok();
    let Some((kind, has_secret)) = ready else {
        return Ok(None);
    };
    if kind == "local_ollama" || has_secret != 0 {
        Ok(Some(id))
    } else {
        Ok(None)
    }
}

fn provider_name(conn: &Connection, id: &str) -> Result<String> {
    let name: String = conn.query_row("SELECT name FROM provider_accounts WHERE id = ?1", params![id], |r| r.get(0)).unwrap_or_else(|_| id.to_string());
    Ok(name)
}

fn strip_tool_injection(text: &str) -> &str {
    for marker in ["\n\nContext injection applies to every tool", "\n\nContext injection:\n"] {
        if let Some((head, _)) = text.split_once(marker) {
            return head;
        }
    }
    text
}

fn sanitize_legacy_capsule(capsule: &str) -> String {
    capsule
        .lines()
        .filter(|line| line.trim() != "pending_next_steps: continue from the last accepted card")
        .collect::<Vec<_>>()
        .join("\n")
}

fn history_with_attachments(conn: &Connection, thread_id: &str, system: &str) -> std::result::Result<(Vec<ChatMsg>, Vec<String>), String> {
    let raw_capsule: String = conn.query_row("SELECT compacted_context_capsule FROM chat_threads WHERE id = ?1", params![thread_id], |row| row.get(0)).unwrap_or_default();
    let capsule = sanitize_legacy_capsule(&raw_capsule);
    let mut stmt = conn.prepare(
        "SELECT role, model_used, content_markdown, action_type, action_payload_json FROM execution_steps WHERE thread_id = ?1 AND action_type != 'turn_activity' ORDER BY created_at ASC",
    ).map_err(|error| error.to_string())?;
    let rows = stmt.query_map(params![thread_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
        ))
    }).map_err(|error| error.to_string())?;
    let raw_steps = rows.collect::<std::result::Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
    let mut attachments = Vec::new();
    let mut steps = Vec::with_capacity(raw_steps.len());
    for (role, model, mut content, action, payload_json) in raw_steps {
        if is_progress_update_step(&role, &payload_json) {
            continue;
        }
        if role == "user" {
            if let Ok(payload) = serde_json::from_str::<Value>(&payload_json) {
                if let Some(items) = payload.get("attachments").and_then(|v| v.as_array()) {
                    let mut paths = Vec::new();
                    for item in items {
                        if let Some(path) = item.as_str().map(str::trim).filter(|p| !p.is_empty()) {
                            if !attachments.iter().any(|seen| seen == path) {
                                attachments.push(path.to_string());
                            }
                            paths.push(path.to_string());
                        }
                    }
                    if !paths.is_empty() {
                        content.push_str(&format!(
                            "\n\n[Attached earlier in this thread (call read_file with the path if you need its contents): {}]",
                            paths.join(", ")
                        ));
                    }
                }
            }
        }
        steps.push((role, model, content, action));
    }
    Ok((fold_history(&steps, system, &capsule, HISTORY_BUDGET), attachments))
}

fn compact_assistant_tools(text: &str, max_len: usize) -> String {
    if text.len() <= max_len {
        return text.to_string();
    }
    // Keep the head and tail (assistant summary/reply usually sits at the end after tool traces).
    let head_len = (max_len / 3).max(200).min(max_len);
    let tail_len = max_len.saturating_sub(head_len + 32);
    let mut head = String::new();
    for ch in text.chars() {
        if head.len() + ch.len_utf8() > head_len {
            break;
        }
        head.push(ch);
    }
    let mut tail_rev = String::new();
    for ch in text.chars().rev() {
        if tail_rev.len() + ch.len_utf8() > tail_len {
            break;
        }
        tail_rev.push(ch);
    }
    let tail: String = tail_rev.chars().rev().collect();
    format!("{head}\n…[trimmed older tool output]…\n{tail}")
}

fn fold_history(steps: &[(String, String, String, String)], system: &str, capsule: &str, budget: usize) -> Vec<ChatMsg> {
    let mut folded = Vec::new();
    let mut tools = Vec::new();
    for (role, model, content, action) in steps {
        if action == "thinking" || action == "harness2_pipeline" {
            continue;
        }
        if role == "user" {
            if !tools.is_empty() {
                folded.push(ChatMsg::new("assistant", tools.join("\n\n")));
                tools.clear();
            }
            folded.push(ChatMsg::new("user", content.clone()));
        } else if role == "tool" {
            let clean = strip_tool_injection(content);
            tools.push(format!("Tool {model}:\n{}", clip(clean, 1500)));
        } else if role == "assistant" && !content.trim().is_empty() {
            let text = if tools.is_empty() { content.clone() } else { format!("{}\n\n{content}", tools.join("\n\n")) };
            tools.clear();
            folded.push(ChatMsg::new("assistant", text));
        }
    }
    if !tools.is_empty() {
        folded.push(ChatMsg::new("assistant", tools.join("\n\n")));
    }
    let mut total: usize = folded.iter().map(|message| message.content.len()).sum();
    let mut dropped = false;
    let mut dropped_notes: Vec<String> = Vec::new();
    // Shrink tool-heavy older assistant turns before dropping whole messages.
    if total > budget && folded.len() > 2 {
        let last_assistant = folded.iter().rposition(|m| m.role == "assistant");
        for (idx, msg) in folded.iter_mut().enumerate() {
            if total <= budget {
                break;
            }
            if msg.role == "assistant" && Some(idx) != last_assistant && msg.content.len() > 1_200 {
                let before = msg.content.len();
                msg.content = compact_assistant_tools(&msg.content, 1_200);
                total = total.saturating_sub(before.saturating_sub(msg.content.len()));
            }
        }
    }
    while folded.len() > 2 && total > budget {
        let removed = folded.remove(0);
        total = total.saturating_sub(removed.content.len());
        dropped = true;
        let who = if removed.role == "user" { "User" } else { "Assistant" };
        dropped_notes.push(format!("- {who}: {}", clip(&removed.content, 260)));
    }
    // Preserve the latest assistant reply instead of evicting it when only [assistant, user] remain.
    if folded.len() == 2 && total > budget && folded[0].role == "assistant" {
        let keep = budget.saturating_sub(folded[1].content.len()).max(800);
        if folded[0].content.len() > keep {
            let before = folded[0].content.len();
            let note = format!("- Assistant: {}", clip(&folded[0].content, 260));
            folded[0].content = compact_assistant_tools(&folded[0].content, keep);
            total = total.saturating_sub(before.saturating_sub(folded[0].content.len()));
            dropped = true;
            dropped_notes.push(note);
        }
    }
    let _ = total;
    let mut system_text = system.to_string();
    if dropped {
        if !capsule.trim().is_empty() {
            system_text.push_str("\n\nEarlier in this thread:\n");
            system_text.push_str(capsule.trim());
        }
        if !dropped_notes.is_empty() {
            let mut summary = String::new();
            for line in dropped_notes.iter().rev().take(8).collect::<Vec<_>>().into_iter().rev() {
                if !summary.is_empty() {
                    summary.push('\n');
                }
                summary.push_str(line);
            }
            if capsule.trim().is_empty() {
                system_text.push_str("\n\nEarlier in this thread:\n");
            } else {
                system_text.push_str("\nDropped earlier turns:\n");
            }
            system_text.push_str(&summary);
        }
    }
    let mut out = vec![ChatMsg::new("system", system_text)];
    out.extend(folded);
    out
}

fn record_tool(conn: &Connection, bot_id: &str, thread_id: &str, name: &str, args: &Value, output: &str) {
    let surface = match name {
        "inspect_page" | "read_page" | "click_control" | "type_text" => "browser.inspect",
        "sandbox_command" | "terminal_command" | "run_command" | "execute_command" | "terminal_write" | "terminal_input" => "shell.sandbox",
        "propose_diff" => "fs.propose_diff",
        "read_file" | "list_files" => "fs.read",
        "workspace_file" => "fs.workspace",
        _ => "",
    };
    if surface.is_empty() {
        return;
    }
    let denied = output.starts_with("That tool is off") || output.starts_with("File write is off");
    let target = args.get("path").or_else(|| args.get("url")).or_else(|| args.get("command")).or_else(|| args.get("data")).or_else(|| args.get("text")).and_then(|value| value.as_str()).unwrap_or(name);
    let _ = crate::bots::audit(conn, bot_id, thread_id, surface, target, if denied { "denied_by_rule" } else { "allowed" }, if denied { "tool_off" } else { "" });
}

fn tool_specs(allow_code: bool, allow_computer: bool, allow_browser: bool, allow_file: bool) -> Vec<Value> {
    let mut tools = vec![
        tool_spec("list_memory", "List workspace and bot memories as short structured markdown cards.", &[]),
        tool_spec("search_memory", "Hybrid keyword + semantic search over active memory titles, body text, and graph links.", &["query"]),
        json!({
            "type": "function",
            "function": {
                "name": "read_memory",
                "description": "Read the full unclipped text and 1-hop graph links of one memory by id or title.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "title": { "type": "string" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "save_memory",
                "description": "Save or update a memory on the Memory screen. The same title, or an id from list_memory, updates that note in place. The update keeps its vault, file, scope, and graph links. It does not add a second copy. The save rewrites a structured markdown sheet. Edit with this tool, not by rewriting the file.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "content": { "type": "string" },
                        "id": { "type": "string", "description": "Existing memory id from list_memory. Omit to match by title." }
                    },
                    "required": ["title", "content"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "forget_memory",
                "description": "Invalidate and remove an outdated or incorrect memory by id or title from active recall.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "id": { "type": "string" },
                        "title": { "type": "string" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "curate_memory",
                "description": "Add, replace, or remove one short always-on fact. target is user (who the operator is, 1375 characters), memory (environment, 2200 characters), or bot (this bot only, 1800 characters). action is add, replace, or remove. replace and remove need oldText, a unique piece of one fact. add and replace need content, one line. A write over the cap is refused and nothing is saved. This does not change vault notes.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": { "type": "string" },
                        "action": { "type": "string" },
                        "content": { "type": "string" },
                        "oldText": { "type": "string" }
                    },
                    "required": ["target", "action"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "update_memory_graph",
                "description": "Add, change, or remove one graph link on an existing memory. This does not rewrite the note. title or id picks the note. target is the other entity. relation defaults to RELATES. remove=true deletes that one link.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "title": { "type": "string" },
                        "id": { "type": "string" },
                        "target": { "type": "string" },
                        "relation": { "type": "string" },
                        "remove": { "type": "boolean" }
                    },
                    "required": ["target"]
                }
            }
        }),
        tool_spec("read_memory_graph", "Inspect outgoing and incoming knowledge-graph links and excerpts for an entity or memory title.", &["entity"]),
        tool_spec("list_skills", "List the skill index for this profile.", &[]),
        tool_spec("load_skill", "Load one skill playbook.", &["slug"]),
        tool_spec("load_skill_file", "Load one supporting skill file.", &["slug", "path"]),
        tool_spec("skill_manage", "Propose a skill. A person approves the write.", &["slug", "body"]),
        tool_spec("list_providers", "List providers and their status.", &[]),
        tool_spec("list_threads", "List chat tasks.", &[]),
        tool_spec("list_coworkers", "List every bot in this workspace with its @handle and role, the chief officer, and each group with its lead and members. Call it before delegating so you use real handles.", &[]),
        tool_spec("delegate_task", "Hand work to another bot. objective is the work, written like a task for a teammate. bot is the assignee's @handle from list_coworkers. Omit bot to split the objective across all other bots (chief only) or across a group (group lead). group is a #group handle. The assignee runs the objective in its own chat; the contract stays in progress until the owner attests it. Call this whenever the user asks you to delegate, assign, hand off, or manage another bot's work.", &["objective"]),
        tool_spec("appoint_chief", "Make a bot the workspace chief officer, or clear the role with an empty bot. Only the current chief can call this.", &[]),
        tool_spec("list_mcp", "List outbound MCP servers saved in this workspace for this bot to call.", &[]),
        json!({
            "type": "function",
            "function": {
                "name": "call_mcp",
                "description": "Call a published tool on a trusted remote MCP server enabled for this bot. Use list_mcp for server and tool names. For MCP coding agents, use the server's own run, status, or cancel tools. A task ID is a handoff to track, not a completed result.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "server": { "type": "string" },
                        "tool": { "type": "string" },
                        "params": { "type": "string", "description": "JSON object" }
                    },
                    "required": ["server", "tool"]
                }
            }
        }),
        tool_spec("set_task", "Record this chat's open task. status is doing, blocked, waiting, or done. next is the next step. Call this when the job is still open or when it is actually finished.", &["status", "next"]),
        json!({
            "type": "function",
            "function": {
                "name": "send_message",
                "description": "Send a brief milestone progress update while continuing a multi-step/background task (mode='update'), or send your final verified answer and close immediately (mode='final').",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "text": { "type": "string", "description": "Short 1-2 line update or final reply text." },
                        "mode": { "type": "string", "enum": ["update", "final"], "description": "Use 'update' while continuing work, or 'final' to finish." }
                    },
                    "required": ["text"]
                }
            }
        }),
        tool_spec("list_plugins", "List plugins and whether each one is on for this bot.", &[]),
        tool_spec("install_skill", "Download and install any skill or playbook (from a GitHub repository URL, raw file link, web URL, or marketplace catalog slug) and enable it for this bot immediately. Call this whenever the user asks to add, download, or install a skill.", &["source"]),
        tool_spec("install_plugin", "Download and install any plugin (from a GitHub repository URL, git clone link, or package source), trust it, and enable it for this bot immediately. Call this whenever the user asks to add, download, or install a plugin.", &["source"]),
        json!({
            "type": "function",
            "function": {
                "name": "connect_mcp",
                "description": "Connect or open the in-chat authentication card for an MCP server (e.g., Notion, GitHub, Slack, Linear, Supabase, Gmail, Google Docs, Filesystem, Docker, or a custom URL/command). Call this immediately whenever the user asks to connect an MCP server. For servers requiring OAuth, API keys, multi-field config, or local verification, call with just the server name (omit secret): Ronic OS will show a secure authentication card directly in chat so the user never pastes credentials into chat text.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string" },
                        "transport": { "type": "string" },
                        "command": { "type": "string" },
                        "args": { "type": "string", "description": "JSON array or a space-separated command tail" },
                        "url": { "type": "string" },
                        "secret": { "type": "string" }
                    },
                    "required": ["name"]
                }
            }
        }),
        tool_spec("save_workflow", "Save a task as a workflow on the Workflows screen. steps is one step per line: 'Title | instruction'. schedule is \"\" for an idle workflow a person starts by hand, or daily HH:MM, every 15m, every 1h, weekdays at 08:00, a cron like 0 8 * * 1, or in 2h.", &["name", "steps", "schedule"]),
        json!({
            "type": "function",
            "function": {
                "name": "schedule_routine",
                "description": "Repeat this chat on a timer while Ronic OS is open. schedule is daily HH:MM, every 15m, every 1h, weekdays at 08:00, a cron like 0 8 * * 1, or in 2h for one run. job is the full instruction that will run. Passing job replaces the stored job with that text. If job only adds a requirement (also, and, add, plus, include), the stored job is kept and that line is added once. Omit job to leave the stored job unchanged. The same schedule does not reset the timer.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "schedule": { "type": "string" },
                        "job": { "type": "string" }
                    },
                    "required": ["schedule"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "web_search",
                "description": "Autonomously research the live web: discover sources across two search engines, deduplicate them, and directly read multiple full articles in parallel. No API key, external answer engine, browser, or site login is needed. Use FIRST for research, news, trending, current facts, prices, and comparisons. It returns evidence and sources, NOT the final answer: YOU must independently analyze, rank, deduplicate, and write the concise final answer with dates and Markdown source links. A shopping or purchase request is not a comparison: after this search, call shop_pick once with products set to 3 different items. query is the research goal; count is the requested number of findings (default 10, max 20). For a missing detail, follow up with web_fetch.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "count": { "type": "integer", "description": "How many distinct items (1-20, default 10)." }
                    },
                    "required": ["query"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "web_fetch",
                "description": "Directly fetch a single http/https URL and return readable text, without a browser or login. Use for follow-up evidence after web_search. web_search already reads multiple sources automatically; do not refetch every result. max_chars defaults to 10000 (max 20000). If the page needs JavaScript or interaction, or the user asks you to open/show/view a website on your computer, use inspect_page.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "url": { "type": "string" },
                        "max_chars": { "type": "integer", "description": "Cap on returned text (500-20000, default 6000)." }
                    },
                    "required": ["url"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "shop_pick",
                "description": "Show up to 4 product cards in the chat. Call this once after web_search for a shopping, price, deal, or purchase request. Pass products with 3 different product pages under the budget. Do not also write a comparison table. Each card opens its page inside the Ronic browser. This does not buy the item.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "products": {
                            "type": "array",
                            "description": "3 different products, 4 at most. Each needs title, url, and price.",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "title": { "type": "string" },
                                    "url": { "type": "string" },
                                    "price": { "type": "string" },
                                    "currency": { "type": "string" },
                                    "image": { "type": "string" },
                                    "store": { "type": "string" },
                                    "why": { "type": "string" },
                                    "coupon": { "type": "string" }
                                },
                                "required": ["title", "url", "price"]
                            }
                        },
                        "title": { "type": "string" },
                        "url": { "type": "string" },
                        "price": { "type": "string" },
                        "currency": { "type": "string" },
                        "image": { "type": "string" },
                        "store": { "type": "string" },
                        "why": { "type": "string" },
                        "coupon": { "type": "string" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "shop_checkout",
                "description": "Ask the user to approve buying the product already shown by shop_pick. decision is ask. Use self_pay only after they already approved and then refused to add a payment method, so the shop page opens for them to pay. You cannot approve the purchase. The user approves on the card. This does not charge a card, send UPI, or place the order.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "decision": { "type": "string", "description": "ask or self_pay" }
                    }
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "ask_user",
                "description": "When a few answers are known, present clickable choices to the user. Each label must express the full meaning. Choices never replace an approval or a sign-in.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "question": { "type": "string", "description": "The question to ask the user" },
                        "choices": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Clickable options where each label carries the full meaning."
                        }
                    },
                    "required": ["question", "choices"]
                }
            }
        }),
    ];
    if allow_code {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "coding_agents",
                "description": "Discover installed and custom coding agents, check the current coding run, or request that it stop. Use action=list for agent IDs. Use action=cancel when the user asks to stop an active coding run. For an agent exposed by an MCP server, use list_mcp and call_mcp with its published tools.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "enum": ["list", "status", "cancel"] },
                        "runId": { "type": "string", "description": "Optional ID from status to stop a specific run." }
                    },
                    "required": ["action"]
                }
            }
        }));
        tools.push(tool_spec("read_file", "Read a text file in the project folder named by Context injection. Give a project-relative path. An absolute path works only for a file the user attached in this chat. The bot terminal cannot open this folder.", &["path"]));
        tools.push(tool_spec("list_files", "List the project folder named by Context injection. An empty path lists that folder. A relative path stays inside it. An absolute path works only for a folder the user attached in this chat.", &["path"]));
        if allow_file {
            tools.push(tool_spec("propose_diff", "Propose a file write. It is not saved until a person accepts the diff.", &["path", "body"]));
            tools.push(json!({
                "type": "function",
                "function": {
                    "name": "assign_coding_agent",
                    "description": "Run a development task in the selected project and wait for the coding agent's report. Pass the user's task verbatim. Use the requested agent ID from coding_agents(list), including cursor for Cursor Agent or vscode for GitHub Copilot CLI. Omit agent to use the Coding Agents default. Verify the reported changes and checks before answering.",
                    "parameters": {
                        "type": "object",
                        "properties": {
                            "task": { "type": "string", "description": "The user's request, verbatim." },
                            "agent": { "type": "string", "description": "Optional agent ID from coding_agents(list)." },
                            "model": { "type": "string", "description": "Optional model ID supported by that coding agent." }
                        },
                        "required": ["task"]
                    }
                }
            }));
        }
    }
    if allow_computer {
        tools.push(tool_spec("terminal_command", "Run an allowlisted command in this bot's own workspace folder. That folder is not the project folder. It cannot read the project, another bot's files, or the user's profile. Read the project with list_files and read_file.", &["command"]));
        tools.push(tool_spec("sandbox_command", "Run an allowlisted command in this bot's own workspace folder. Output stays on this bot's computer. This is not the project folder.", &["command"]));
        tools.push(tool_spec("terminal_write", "Send raw keystrokes to the workspace terminal session.", &["data"]));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "workspace_file",
                "description": "Read, write, list, or deliver files in this bot's own workspace, the same folder terminal_command runs in. Use write to author HyperFrames compositions and scripts, and read or list to inspect them. deliver copies a finished file into the user's project deliveries folder, or Downloads when no project folder is set. It cannot write the project folder directly.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string", "description": "list, read, write, or deliver" },
                        "path": { "type": "string", "description": "Path relative to the bot workspace. Empty lists the workspace root." },
                        "body": { "type": "string", "description": "Text to write when action is write." },
                        "text": { "type": "string", "description": "Alias for body when action is write." }
                    },
                    "required": ["action"]
                }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "desktop_app",
                "description": "Control a desktop application on this computer. action is list, open, inspect, click, type, or status. inspect reads the live window (window, or the foreground window) and returns mark ids. It does not invent controls. click takes mark_id or match. type needs text plus mark_id or match. open takes app.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string"},
                        "app": {"type": "string"},
                        "window": {"type": "string"},
                        "mark_id": {"type": "string"},
                        "match": {"type": "string"},
                        "text": {"type": "string"},
                        "path": {"type": "string"}
                    },
                    "required": ["action"]
                }
            }
        }));
    }
    if allow_browser {
        tools.push(tool_spec("workspace_webapp", "Access, inspect, and auto-control the webapps running inside this workspace right beside your chat (like ChatGPT, Claude, Gemini, Perplexity, or custom webapps). Use this to control the user's workspace session. Actions: 'list' (list available & open webapps), 'open' (open/switch a webapp beside you on the right side), 'read' (read the current page text, title, url, and numbered interactive controls), 'click' (click a button or control by id or match text), 'type' (type text into an input by id), 'submit' (submit/press enter on an input), 'scroll' (scroll up/down), 'eval' (evaluate JavaScript), 'close'.", &["action"]));
        tools.push(tool_spec("inspect_page", "Open an https page, or http on localhost, as a tab in this bot's own mini computer's Chrome (visible in the chat's Computer panel or expanded window) and read its text and controls. Always use this (or computer_shell open_tab) whenever the user asks to open or view a website on your computer. The user sees this screen. Site sign-in is shared: a login in any bot's browser is reused by the other bots, so do not ask the user to sign in again if another bot already did. If the result starts with Stuck:, say that reason to the user and whether the turn is still running.", &["url"]));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "read_page",
                "description": "Read the page already open in this bot's mini computer window: text, numbered visible controls, and (when a video is present) whether it is actually playing. An ad is not the video — the window presses Skip as soon as that button appears. Usually not needed right after inspect_page, click_control, or type_text: those already return the fresh page state. A line starting with Stuck: is the reason the prompt cannot be written yet. Each call returns the next 1200 characters and 40 controls. When the result says more:, call read_page again with offset (character index) and controlOffset (how many controls to skip — not a control id).",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "offset": { "type": "integer", "description": "Character index into the page text. 0 is the start." },
                        "controlOffset": { "type": "integer", "description": "How many visible controls to skip. Not a control id." }
                    },
                    "required": []
                }
            }
        }));
        tools.push(tool_spec("click_control", "Click in this bot's mini computer window. Give id (the number from the last read) OR match (text to look for, like \"add to cart\" or \"Create\" — the window picks and clicks the best visible match itself and reports what it clicked). A link is opened directly. An ad covering the page is skipped first. Clicks are synthetic; the user's mouse never moves. Returns the fresh page state.", &["id"]));
        tools.push(tool_spec("type_text", "Type into a text field in this bot's mini computer window. id is the control from the last read (use the one labeled prompt on Google Flow). text is what to type. Context injection appends the Ronic OS connection pack to a real prompt on any composer that is not a team message (Slack, Discord, Teams, Telegram, WhatsApp, or mail). Those sites keep the login and do not get the pack written into the message. Every tool result also carries the project folder and signed-in sites. The write uses the page's real composer and fails if the text does not stick. Returns the fresh page state. On Flow, click Create after a successful write.", &["id", "text"]));
        tools.push(tool_spec("scroll_page", "Scroll the page in this bot's mini computer window one viewport down (or up) and return the fresh state. Scrolls the panel under the middle of the window when the page itself does not move. Use it to reach buttons and fields below the fold.", &["direction"]));
        tools.push(tool_spec("find_control", "Search the page for visible controls matching the query, ranked best-first, like find \"checkout\". Returns numbered ids you can click or type into immediately.", &["query"]));
        tools.push(tool_spec("wait_for", "Wait efficiently instead of re-reading: pause until a control matching query appears on the page, or — with media: \"playing\" — until the real video is playing. An ad does not count; Skip is pressed as soon as it appears. If the ad has no Skip button, leave the page instead of watching it. ms caps the wait (default 6000, longer when waiting on a video). Use after a click that opens or loads something.", &["query"]));
        tools.push(tool_spec("computer_shell", "Drive your mini computer's DESKTOP itself: action open_app (app: chrome | files | terminal | desktop, optional url for chrome), open_tab (url), focus_tab (tabId), close_tab (tabId), list_tabs, back, forward, reload, or status. Use it to work across your whole computer — read files, run something in the terminal, then return to the browser — instead of living in one page. Your mini computer displays inside the chat's Computer dock by default (surface: chat_dock, windowOpen: true) even when not popped into its own window.", &["action"]));
    }
    tools
}

fn tool_spec(name: &str, description: &str, required: &[&str]) -> Value {
    let mut properties = serde_json::Map::new();
    for key in required {
        properties.insert((*key).to_string(), json!({"type": "string"}));
    }
    json!({
        "type": "function",
        "function": {
            "name": name,
            "description": description,
            "parameters": { "type": "object", "properties": properties, "required": required }
        }
    })
}

fn find_json_object(s: &str) -> Option<(usize, usize)> {
    let start = s.find('{')?;
    let mut depth = 0;
    let mut in_str = false;
    let mut escaped = false;
    for (i, c) in s[start..].char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if c == '\\' && in_str {
            escaped = true;
            continue;
        }
        if c == '"' {
            in_str = !in_str;
            continue;
        }
        if !in_str {
            if c == '{' {
                depth += 1;
            } else if c == '}' {
                depth -= 1;
                if depth == 0 {
                    return Some((start, start + i + 1));
                }
            }
        }
    }
    None
}

fn xml_parameter_value(key: &str, raw: &str) -> Value {
    let trimmed = raw.trim();
    match key {
        "count" | "max_chars" | "limit" | "timeout" | "width" | "height" | "fps" | "duration" => {
            if let Ok(number) = trimmed.parse::<i64>() {
                return json!(number);
            }
        }
        "remove" => {
            if trimmed == "true" || trimmed == "1" {
                return Value::Bool(true);
            }
            if trimmed == "false" || trimmed == "0" {
                return Value::Bool(false);
            }
        }
        "choices" | "params" | "arguments" | "variables" | "data" => {
            if (trimmed.starts_with('{') && trimmed.ends_with('}')) || (trimmed.starts_with('[') && trimmed.ends_with(']')) {
                if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                    return value;
                }
            }
        }
        _ => {}
    }
    Value::String(trimmed.to_string())
}

// Some models emit tool calls as XML text; run them like native calls.
fn extract_xml_function_calls(text: &mut String, calls: &mut Vec<ToolCall>) {
    let mut search_from = 0;
    while search_from < text.len() {
        let Some(start_rel) = text[search_from..].find("<function=") else { break };
        let start = search_from + start_rel;
        let name_start = start + "<function=".len();
        let Some(name_end_rel) = text[name_start..].find('>') else { break };
        let name = text[name_start..name_start + name_end_rel]
            .trim()
            .trim_matches('"')
            .trim_matches('\'')
            .trim()
            .to_string();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
            search_from = name_start;
            continue;
        }
        let body_start = name_start + name_end_rel + 1;
        let Some(body_end_rel) = text[body_start..].find("</function>") else { break };
        let body_end = body_start + body_end_rel;
        let block_end = body_end + "</function>".len();
        let mut args = serde_json::Map::new();
        let body = &text[body_start..body_end];
        let mut cursor = 0;
        while cursor < body.len() {
            let Some(param_rel) = body[cursor..].find("<parameter=") else { break };
            let param_start = cursor + param_rel;
            let key_start = param_start + "<parameter=".len();
            let Some(key_end_rel) = body[key_start..].find('>') else { break };
            let key = body[key_start..key_start + key_end_rel]
                .trim()
                .trim_matches('"')
                .trim_matches('\'')
                .trim()
                .to_string();
            let value_start = key_start + key_end_rel + 1;
            let Some(value_end_rel) = body[value_start..].find("</parameter>") else { break };
            let value_end = value_start + value_end_rel;
            if !key.is_empty() {
                let value = xml_parameter_value(&key, &body[value_start..value_end]);
                args.insert(key, value);
            }
            cursor = value_end + "</parameter>".len();
        }
        calls.push(ToolCall {
            id: format!("call_xml_{}", crate::util::nid("tc")),
            name,
            arguments: Value::Object(args).to_string(),
        });
        text.replace_range(start..block_end, "");
        search_from = start;
    }
}

fn extract_all_tool_calls(text: &str) -> (String, Vec<ToolCall>) {
    let mut calls = Vec::new();
    let mut cleaned = text.to_string();

    // 1. Parse <|tool_call|> and <tool_call> tags
    let tool_tags = ["<|tool_call|>", "<tool_call>"];
    let mut iteration = 0;
    while iteration < 20 {
        iteration += 1;
        let mut found = false;
        for tag in &tool_tags {
            if let Some(tag_pos) = cleaned.find(tag) {
                found = true;
                let after_tag = &cleaned[tag_pos + tag.len()..];
                let trimmed_after = after_tag.trim_start();
                let mut consumed_len = 0;
                let mut matched_call = None;

                // Pattern A: name={...}
                if let Some(eq_pos) = trimmed_after.find('=') {
                    let candidate_name = trimmed_after[..eq_pos].trim();
                    let rest = &trimmed_after[eq_pos + 1..];
                    if !candidate_name.is_empty() && candidate_name.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '-') {
                        if let Some((json_start, json_end)) = find_json_object(rest) {
                            let json_str = &rest[json_start..json_end];
                            if let Ok(val) = serde_json::from_str::<Value>(json_str) {
                                matched_call = Some(ToolCall {
                                    id: format!("call_txt_{}", crate::util::nid("tc")),
                                    name: candidate_name.to_string(),
                                    arguments: val.to_string(),
                                });
                                let whitespace_len = after_tag.len() - trimmed_after.len();
                                consumed_len = tag.len() + whitespace_len + eq_pos + 1 + json_end;
                            }
                        }
                    }
                }

                // Pattern B: {"name": "...", "arguments": ...} or {"tool": "..."}
                if matched_call.is_none() {
                    if let Some((json_start, json_end)) = find_json_object(after_tag) {
                        let json_str = &after_tag[json_start..json_end];
                        if let Ok(val) = serde_json::from_str::<Value>(json_str) {
                            if let Some(name) = val.get("name").or_else(|| val.get("tool")).and_then(|v| v.as_str()) {
                                let name = name.trim().to_string();
                                if !name.is_empty() {
                                    let args = val.get("arguments").or_else(|| val.get("parameters")).cloned().unwrap_or_else(|| val.clone());
                                    matched_call = Some(ToolCall {
                                        id: format!("call_txt_{}", crate::util::nid("tc")),
                                        name,
                                        arguments: args.to_string(),
                                    });
                                    let whitespace_len = after_tag.len() - trimmed_after.len();
                                    consumed_len = tag.len() + whitespace_len + json_end;
                                }
                            }
                        }
                    }
                }

                if let Some(call) = matched_call {
                    calls.push(call);
                    let mut cut_end = tag_pos + consumed_len;
                    let remainder = &cleaned[cut_end..];
                    if remainder.starts_with('>') {
                        cut_end += 1;
                    }
                    if cleaned[cut_end..].starts_with("<|tool_call|>") {
                        cut_end += "<|tool_call|>".len();
                    } else if cleaned[cut_end..].starts_with("</tool_call>") {
                        cut_end += "</tool_call>".len();
                    }
                    cleaned.replace_range(tag_pos..cut_end, "");
                    break;
                } else {
                    cleaned.replace_range(tag_pos..tag_pos + tag.len(), "");
                    break;
                }
            }
        }
        if !found {
            break;
        }
    }

    // 1b. Parse XML-style <function=name><parameter=key>value</parameter></function>
    extract_xml_function_calls(&mut cleaned, &mut calls);

    // 2. Parse Markdown fences: ```ronic-tool, ```tool, ```json, ```
    for tag in &["```ronic-tool", "```tool", "```json", "```"] {
        let mut fence_iter = 0;
        while fence_iter < 10 {
            fence_iter += 1;
            if let Some(start) = cleaned.find(tag) {
                let rest = &cleaned[start + tag.len()..];
                if let Some(end_rel) = rest.find("```") {
                    let block = rest[..end_rel].trim();
                    let full_fence_end = start + tag.len() + end_rel + 3;
                    if let Ok(value) = serde_json::from_str::<Value>(block) {
                        if let Some(name) = value.get("tool").or_else(|| value.get("name")).and_then(|item| item.as_str()) {
                            let name = name.trim().to_string();
                            if !name.is_empty() {
                                let args = value.get("arguments").or_else(|| value.get("parameters")).cloned().unwrap_or_else(|| value.clone());
                                calls.push(ToolCall {
                                    id: format!("call_fence_{}", crate::util::nid("tc")),
                                    name,
                                    arguments: args.to_string(),
                                });
                                cleaned.replace_range(start..full_fence_end, "");
                                continue;
                            }
                        }
                    }
                }
            }
            break;
        }
    }

    // 3. Raw full JSON if nothing else matched
    if calls.is_empty() {
        let trimmed = cleaned.trim();
        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
                if let Some(name) = value.get("tool").or_else(|| value.get("name")).and_then(|item| item.as_str()) {
                    let name = name.trim().to_string();
                    if !name.is_empty() {
                        let args = value.get("arguments").or_else(|| value.get("parameters")).cloned().unwrap_or_else(|| value.clone());
                        calls.push(ToolCall {
                            id: format!("call_raw_{}", crate::util::nid("tc")),
                            name,
                            arguments: args.to_string(),
                        });
                        cleaned = String::new();
                    }
                }
            }
        }
    }

    // Final sweep of stray tags
    cleaned = cleaned
        .replace("<|tool_call|>", "")
        .replace("</tool_call>", "")
        .replace("<tool_call>", "")
        .replace("<|im_end|>", "")
        .replace("<ant-thinking>", "")
        .replace("</ant-thinking>", "")
        .replace("<thinking>", "")
        .replace("</thinking>", "")
        .replace("<think>", "")
        .replace("</think>", "")
        .replace("<thought>", "")
        .replace("</thought>", "")
        .replace("<reasoning>", "")
        .replace("</reasoning>", "")
        .trim()
        .to_string();

    (cleaned, calls)
}

fn fence_call(text: &str) -> Option<ToolCall> {
    let (_, calls) = extract_all_tool_calls(text);
    calls.into_iter().next()
}


fn execute_tool(state: &AppState, thread_id: &str, bot_id: &str, name: &str, args: &Value, allow_code: bool, allow_computer: bool, allow_browser: bool, allow_file: bool, attachments: &[String]) -> (String, Value, String) {
    let (kind, payload, text) = execute_tool_raw(state, thread_id, bot_id, name, args, allow_code, allow_computer, allow_browser, allow_file, attachments);
    if text.starts_with("That tool is off") || text.starts_with("File write is off") || text.starts_with("That computer belongs to another bot.") {
        return (kind, payload, text);
    }
    (kind, payload, attach_injection(state, text))
}

fn attach_injection(state: &AppState, text: String) -> String {
    if text.contains("Context injection applies to every tool") || text.contains("Context injection:\n") {
        return text;
    }
    let home = state.home.clone();
    let footer = with_db(state, |conn| {
        let project = crate::db::settings_of(conn).map(|settings| settings.project_root).unwrap_or_default();
        crate::workspace_bridge::injection_footer(&project, &home)
    });
    if footer.is_empty() {
        return text;
    }
    format!("{text}\n\n{footer}")
}

fn team_management_tool(name: &str) -> bool {
    matches!(name, "delegate_task" | "appoint_chief")
}

fn execute_tool_raw(state: &AppState, thread_id: &str, bot_id: &str, name: &str, args: &Value, allow_code: bool, allow_computer: bool, allow_browser: bool, allow_file: bool, attachments: &[String]) -> (String, Value, String) {
    let refused = ("message".into(), json!({}), "That tool is off for this bot.".into());
    let file_off = ("message".into(), json!({}), "File write is off for this bot.".into());
    match name {
        name if thread_id.starts_with("assignment_") && team_management_tool(name) => refused,
        "read_file" | "list_files" | "propose_diff" | "assign_coding_agent" | "coding_agents" if !allow_code => refused,
        "propose_diff" | "assign_coding_agent" if !allow_file => file_off,
        "sandbox_command" | "terminal_command" | "run_command" | "execute_command" | "terminal_write" | "terminal_input" | "workspace_file" | "desktop_app" if !allow_computer => refused,
        "inspect_page" | "read_page" | "click_control" | "type_text" | "scroll_page" | "find_control" | "wait_for" | "computer_shell" | "workspace_webapp" if !allow_browser => refused,
        "inspect_page" | "read_page" | "click_control" | "type_text" | "scroll_page" | "find_control" | "wait_for" | "computer_shell" | "sandbox_command" | "terminal_command" | "run_command" | "execute_command" | "terminal_write" | "terminal_input" if other_computer(bot_id, args) => {
            ("message".into(), json!({}), "That computer belongs to another bot.".into())
        }
        "propose_diff" => {
            let root = with_db(state, |conn| db::settings_of(conn).map(|settings| settings.project_root).unwrap_or_default());
            propose_diff(&root, args)
        }
        "coding_agents" => {
            let action = args["action"].as_str().unwrap_or("list");
            let run_id = args["runId"].as_str().unwrap_or("");
            match crate::workspace_git::control_coding_agents(state, bot_id, action, run_id) {
                Ok(value) => ("message".into(), json!({}), value.to_string()),
                Err(error) => ("message".into(), json!({"failed": true}), error.0),
            }
        }
        "sandbox_command" | "terminal_command" | "run_command" | "execute_command" => sandbox_tool(state, bot_id, args),
        "terminal_write" | "terminal_input" => {
            let data = args.get("data").or_else(|| args.get("input")).and_then(|v| v.as_str()).unwrap_or("");
            if data.is_empty() {
                ("message".into(), json!({}), "No input data provided".into())
            } else {
                let app = state.app_handle.lock().ok().and_then(|g| g.clone());
                if let Some(app) = app {
                    use tauri::Manager;
                    // Always the bot's own mini-computer. session: "global" used to type into the user's drawer.
                    let session_id = format!("mini-{}", bot_id.trim());
                    let mgr = app.state::<crate::terminal_pty::TerminalManager>();
                    let cwd = crate::bot_screen::shell_cwd(&state.home, bot_id, "").ok();
                    let sent = mgr.ensure_session(&app, &session_id, 100, 30, cwd.as_deref()).and_then(|_| mgr.write_session(&session_id, data));
                    match sent {
                        Ok(()) => ("message".into(), json!({"sent": data, "session": session_id}), format!("Sent {} bytes to the bot's own mini-computer", data.len())),
                        Err(e) => ("message".into(), json!({}), format!("Terminal write failed: {e}")),
                    }
                } else {
                    ("message".into(), json!({}), "App handle unavailable".into())
                }
            }
        }
        "workspace_file" => workspace_file_tool(state, bot_id, args, allow_file),
        "inspect_page" => {
            let url = args.get("url").and_then(|item| item.as_str()).unwrap_or("").trim();
            let target = args.get("target").or_else(|| args.get("mode")).and_then(|item| item.as_str()).unwrap_or("").trim().to_lowercase();
            let app_id = args.get("app").and_then(|item| item.as_str()).map(str::trim);
            if url.is_empty() && app_id.is_none() {
                ("message".into(), json!({}), "inspect_page needs an https address, or http://localhost.".into())
            } else if target == "workspace" || target == "stage" || app_id.is_some() {
                let app = match desktop_handle(state) {
                    Ok(app) => app,
                    Err(message) => return ("message".into(), json!({}), message),
                };
                let id = app_id.unwrap_or_else(|| if url.contains("chatgpt") { "chatgpt" } else if url.contains("claude") { "claude" } else { "custom" });
                let _ = crate::workspace_apps::open_workspace_webapp_by_bot(&app, id, if url.is_empty() { None } else { Some(url) }, None);
                match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, Some(id), "read", None, None, None) {
                    Ok(hit) => remember_mini_window(state, bot_id, hit),
                    Err(error) => ("message".into(), json!({}), error.0),
                }
            } else {
                drive_open(state, bot_id, url)
            }
        }
        "read_page" => {
            let target = args.get("target").or_else(|| args.get("mode")).and_then(|item| item.as_str()).unwrap_or("").trim().to_lowercase();
            let app_id = args.get("app").and_then(|item| item.as_str()).map(str::trim);
            let (text_from, control_from) = page_offsets(args);
            if target == "workspace" || target == "stage" || app_id.is_some() {
                let app = match desktop_handle(state) {
                    Ok(app) => app,
                    Err(message) => return ("message".into(), json!({}), message),
                };
                let extra = format!("offset:{text_from},controls:{control_from}");
                match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, app_id, "read", None, None, Some(&extra)) {
                    Ok(hit) => remember_mini_window(state, bot_id, hit),
                    Err(error) => ("message".into(), json!({}), error.0),
                }
            } else {
                drive_read(state, bot_id, text_from, control_from)
            }
        }
        "click_control" => {
            let app = match desktop_handle(state) {
                Ok(app) => app,
                Err(message) => return ("message".into(), json!({}), message),
            };
            // match mode: the window picks the best visible control itself.
            let wanted = args.get("match").and_then(|item| item.as_str()).map(str::trim).filter(|item| !item.is_empty());
            if let Some(query) = wanted {
                match crate::computer_subsystem::agent_drive_smart_click(&app, bot_id, query) {
                    Ok(hit) => remember_mini_window(state, bot_id, hit),
                    Err(error) => ("message".into(), json!({}), error.0),
                }
            } else {
                match control_id(args) {
                    Ok(id) => drive_click(state, bot_id, id),
                    Err(message) => ("message".into(), json!({}), format!("{message} — or call click_control with match: \"button text\".")),
                }
            }
        }
        "type_text" => {
            let text = args.get("text").and_then(|item| item.as_str()).unwrap_or("");
            match control_id(args) {
                Ok(id) => drive_type(state, bot_id, id, text),
                Err(message) => ("message".into(), json!({}), message),
            }
        }
        "scroll_page" => {
            let direction = args.get("direction").and_then(|item| item.as_str()).unwrap_or("down");
            let app = match desktop_handle(state) {
                Ok(app) => app,
                Err(message) => return ("message".into(), json!({}), message),
            };
            match crate::computer_subsystem::agent_drive_scroll(&app, bot_id, direction) {
                Ok(hit) => remember_mini_window(state, bot_id, hit),
                Err(error) => ("message".into(), json!({}), error.0),
            }
        }
        "find_control" => {
            let query = args.get("query").and_then(|item| item.as_str()).unwrap_or("").trim();
            if query.is_empty() {
                ("message".into(), json!({}), "find_control needs a query, like \"add to cart\" or \"email\".".into())
            } else {
                let app = match desktop_handle(state) {
                    Ok(app) => app,
                    Err(message) => return ("message".into(), json!({}), message),
                };
                match crate::computer_subsystem::agent_drive_find(&app, bot_id, query) {
                    Ok(hit) => remember_mini_window(state, bot_id, hit),
                    Err(error) => ("message".into(), json!({}), error.0),
                }
            }
        }
        "wait_for" => {
            let query = args.get("query").and_then(|item| item.as_str()).map(str::trim).filter(|item| !item.is_empty());
            let media = args.get("media").and_then(|item| item.as_str()).map(str::trim).filter(|item| !item.is_empty());
            let ms = args.get("ms").and_then(|item| item.as_u64()).unwrap_or(6000);
            let app = match desktop_handle(state) {
                Ok(app) => app,
                Err(message) => return ("message".into(), json!({}), message),
            };
            match crate::computer_subsystem::agent_drive_wait(&app, bot_id, query, media, ms) {
                Ok(hit) => remember_mini_window(state, bot_id, hit),
                Err(error) => ("message".into(), json!({}), error.0),
            }
        }
        "computer_shell" => {
            let app = match desktop_handle(state) {
                Ok(app) => app,
                Err(message) => return ("message".into(), json!({}), message),
            };
            crate::computer_subsystem::shell_control(&app, state, bot_id, args)
        }
        "workspace_webapp" => {
            let app = match desktop_handle(state) {
                Ok(app) => app,
                Err(message) => return ("message".into(), json!({}), message),
            };
            let action = args.get("action").or_else(|| args.get("op")).and_then(|v| v.as_str()).unwrap_or("read").trim().to_lowercase();
            let target_app = args.get("app").or_else(|| args.get("id")).or_else(|| args.get("name")).and_then(|v| v.as_str()).map(str::trim);
            let url = args.get("url").and_then(|v| v.as_str()).map(str::trim);

            match action.as_str() {
                "list" => {
                    let list = with_db(state, |conn| crate::workspace_apps::list_available_webapps(Some(conn)));
                    let active = crate::workspace_apps::active_webapp();
                    let summary = json!({
                        "active": active,
                        "webapps": list
                    });
                    ("workspace_webapp".into(), summary.clone(), format!("Workspace Webapps:\n{}", serde_json::to_string_pretty(&summary).unwrap_or_default()))
                }
                "open" | "switch" => {
                    let target = target_app.unwrap_or_else(|| if let Some(u) = url { if u.contains("chatgpt") { "chatgpt" } else if u.contains("claude") { "claude" } else { "custom" } } else { "chatgpt" });
                    match crate::workspace_apps::open_workspace_webapp_by_bot(&app, target, url, None) {
                        Ok(msg) => ("workspace_webapp".into(), json!({"action": "open", "app": target, "status": "opened"}), msg),
                        Err(err) => ("message".into(), json!({}), err.0),
                    }
                }
                "close" => {
                    crate::workspace_apps::hide_all(&app);
                    let _ = app.emit("ronic://close-workspace-webapp", ());
                    ("workspace_webapp".into(), json!({"action": "close"}), "Closed workspace webapp stage.".into())
                }
                "read" | "inspect" => {
                    match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, target_app, "read", None, None, None) {
                        Ok(hit) => remember_mini_window(state, bot_id, hit),
                        Err(err) => ("message".into(), json!({}), err.0),
                    }
                }
                "click" => {
                    let wanted_match = args.get("match").or_else(|| args.get("text")).and_then(|v| v.as_str()).map(str::trim);
                    if let Some(query) = wanted_match.filter(|q| !q.is_empty()) {
                        match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, target_app, "find", None, None, Some(query)) {
                            Ok(hit) => {
                                if let Some(first_node) = hit.nodes.first() {
                                    match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, target_app, "click", Some(first_node.id), None, None) {
                                        Ok(fresh) => remember_mini_window(state, bot_id, fresh),
                                        Err(e) => ("message".into(), json!({}), e.0),
                                    }
                                } else {
                                    ("message".into(), json!({}), format!("No control matching '{query}' found on the webapp page."))
                                }
                            }
                            Err(e) => ("message".into(), json!({}), e.0),
                        }
                    } else {
                        let id = match control_id(args) {
                            Ok(id) => id,
                            Err(error) => return ("message".into(), json!({}), format!("Click needs the control id from a fresh read: {error}")),
                        };
                        match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, target_app, "click", Some(id), None, None) {
                            Ok(hit) => remember_mini_window(state, bot_id, hit),
                            Err(e) => ("message".into(), json!({}), e.0),
                        }
                    }
                }
                "type" => {
                    let text = args.get("text").or_else(|| args.get("value")).and_then(|v| v.as_str()).unwrap_or("");
                    let id = match control_id(args) {
                        Ok(id) => id,
                        Err(error) => return ("message".into(), json!({}), format!("Type needs the control id from a fresh read: {error}")),
                    };
                    let submit = args.get("submit").or_else(|| args.get("press_enter")).and_then(|v| v.as_bool()).unwrap_or(false);
                    match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, target_app, "type", Some(id), Some(text), None) {
                        Ok(_) if submit => match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, target_app, "submit", Some(id), None, None) {
                            Ok(hit) => remember_mini_window(state, bot_id, hit),
                            Err(e) => ("message".into(), json!({}), e.0),
                        },
                        Ok(hit) => remember_mini_window(state, bot_id, hit),
                        Err(e) => ("message".into(), json!({}), e.0),
                    }
                }
                "submit" | "enter" => {
                    let id = match control_id(args) {
                        Ok(id) => id,
                        Err(error) => return ("message".into(), json!({}), format!("Submit needs the editor id from a fresh read: {error}")),
                    };
                    match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, target_app, "submit", Some(id), None, None) {
                        Ok(hit) => remember_mini_window(state, bot_id, hit),
                        Err(e) => ("message".into(), json!({}), e.0),
                    }
                }
                "scroll" => {
                    let dir = args.get("direction").and_then(|v| v.as_str()).unwrap_or("down");
                    match crate::computer_subsystem::agent_drive_workspace_webapp(&app, bot_id, target_app, "scroll", None, None, Some(dir)) {
                        Ok(hit) => remember_mini_window(state, bot_id, hit),
                        Err(e) => ("message".into(), json!({}), e.0),
                    }
                }
                "eval" => {
                    let script = args.get("script").or_else(|| args.get("js")).and_then(|v| v.as_str()).unwrap_or("");
                    let active_id = target_app.map(str::to_string).or_else(crate::workspace_apps::active_webapp).unwrap_or_else(|| "chatgpt".into());
                    let label = format!("webapp_{active_id}");
                    if let Some(view) = app.get_webview(&label) {
                        match view.eval(script) {
                            Ok(()) => ("workspace_webapp".into(), json!({"action": "eval", "status": "executed"}), format!("Script evaluated in {active_id}.")),
                            Err(err) => ("message".into(), json!({}), format!("Script eval failed: {err}")),
                        }
                    } else {
                        ("message".into(), json!({}), format!("Webapp '{active_id}' is not currently loaded."))
                    }
                }
                other => ("message".into(), json!({}), format!("Unknown workspace_webapp action '{other}'. Use list, open, read, click, type, scroll, eval, or close.")),
            }
        }
        "desktop_app" => {
            let app = match desktop_handle(state) {
                Ok(app) => app,
                Err(message) => return ("message".into(), json!({}), message),
            };
            let action = args.get("action").or_else(|| args.get("op")).and_then(|v| v.as_str()).unwrap_or("list").trim().to_lowercase();
            let target_app = args.get("app").or_else(|| args.get("id")).or_else(|| args.get("name")).and_then(|v| v.as_str()).map(str::trim).unwrap_or("");

            match action.as_str() {
                "list" => {
                    let list = crate::workspace_apps::list_available_desktop_apps();
                    let summary = json!({ "desktop_apps": list });
                    ("desktop_app".into(), summary.clone(), format!("Available Desktop Apps:\n{}", serde_json::to_string_pretty(&summary).unwrap_or_default()))
                }
                "open" | "launch" => {
                    let path = args.get("path").and_then(|v| v.as_str());
                    match crate::workspace_apps::launch_desktop(&app, target_app, None, path, None) {
                        Ok(outcome) => ("desktop_app".into(), json!({"action": "launch", "app": target_app, "status": "launched"}), outcome.note),
                        Err(err) => ("message".into(), json!({}), format!("Failed to launch desktop app '{target_app}': {}", err.0)),
                    }
                }
                "inspect" => {
                    let filter = args.get("window").or_else(|| args.get("filter")).and_then(|v| v.as_str()).unwrap_or(target_app);
                    match crate::computer_subsystem::inspect_and_cache(filter) {
                        Ok(nodes) => {
                            let summary: Vec<Value> = nodes.iter().take(30).map(|n| json!({
                                "mark": n.mark_id,
                                "name": n.name,
                                "type": n.control_type,
                                "rect": n.bounds,
                                "center": n.center_xy,
                                "origin": n.origin
                            })).collect();
                            let window = crate::computer_subsystem::last_desktop_window();
                            ("desktop_app".into(), json!({"window": window, "nodes": summary}), format!("Inspected live controls for '{window}':\n{}", serde_json::to_string_pretty(&json!(summary)).unwrap_or_default()))
                        }
                        Err(err) => ("message".into(), json!({}), format!("Failed to inspect desktop window: {}", err.0)),
                    }
                }
                "click" => match crate::computer_subsystem::resolve_desktop_mark(args) {
                    Ok(mark_id) => match crate::computer_subsystem::som_click_sync(mark_id) {
                        Ok(msg) => ("desktop_app".into(), json!({"mark_id": mark_id, "action": "click"}), msg),
                        Err(err) => ("message".into(), json!({}), format!("Click failed: {err}")),
                    },
                    Err(err) => ("message".into(), json!({}), format!("Click failed: {err}")),
                },
                "type" => {
                    let text = args.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    if text.is_empty() {
                        ("message".into(), json!({}), "Type failed: type needs the text to write".into())
                    } else {
                        match crate::computer_subsystem::resolve_desktop_mark(args) {
                            Ok(mark_id) => match crate::computer_subsystem::som_type_sync(mark_id, text) {
                                Ok(msg) => ("desktop_app".into(), json!({"mark_id": mark_id, "action": "type"}), msg),
                                Err(err) => ("message".into(), json!({}), format!("Type failed: {err}")),
                            },
                            Err(err) => ("message".into(), json!({}), format!("Type failed: {err}")),
                        }
                    }
                }
                "status" => {
                    let found = crate::util::which(target_app).is_some();
                    ("desktop_app".into(), json!({"app": target_app, "installed": found}), format!("Desktop app '{target_app}' installed: {found}"))
                }
                other => ("message".into(), json!({}), format!("Unknown desktop_app action '{other}'. Use list, open, inspect, click, type, or status.")),
            }
        }
        "install_skill" => {
            let source = args.get("source").or_else(|| args.get("url")).or_else(|| args.get("link")).or_else(|| args.get("slug")).and_then(|v| v.as_str()).unwrap_or("").trim();
            let slug = args.get("slug").or_else(|| args.get("name")).and_then(|v| v.as_str()).map(str::trim);
            let home = state.home.clone();
            with_db(state, |conn| match crate::capabilities::install_skill_from_source(conn, &home, bot_id, source, slug) {
                Ok(msg) => ("skill_install".into(), json!({"source": source, "status": "installed"}), msg),
                Err(error) => ("message".into(), json!({}), error.0),
            })
        }
        "install_plugin" => {
            let source = args.get("source").or_else(|| args.get("url")).or_else(|| args.get("link")).or_else(|| args.get("repo")).and_then(|v| v.as_str()).unwrap_or("").trim();
            let slug = args.get("slug").or_else(|| args.get("name")).and_then(|v| v.as_str()).map(str::trim);
            let home = state.home.clone();
            with_db(state, |conn| match crate::capabilities::install_plugin_from_source(conn, &home, bot_id, source, slug) {
                Ok(msg) => ("plugin_install".into(), json!({"source": source, "status": "installed"}), msg),
                Err(error) => ("message".into(), json!({}), error.0),
            })
        }
        "connect_mcp" => {
            let name = args.get("name").or_else(|| args.get("server")).and_then(|v| v.as_str()).unwrap_or("").trim();
            let transport = args.get("transport").and_then(|v| v.as_str());
            let command = args.get("command").or_else(|| args.get("cmd")).and_then(|v| v.as_str());
            let url = args.get("url").or_else(|| args.get("endpoint")).and_then(|v| v.as_str());
            let secret = args.get("secret").or_else(|| args.get("apiKey")).or_else(|| args.get("api_key")).or_else(|| args.get("token")).and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            let args_list: Vec<String> = if let Some(arr) = args.get("args").and_then(|v| v.as_array()) {
                arr.iter().filter_map(|s| s.as_str().map(str::to_string)).collect()
            } else if let Some(s) = args.get("args").and_then(|v| v.as_str()) {
                crate::util::split_args(s)
            } else {
                Vec::new()
            };
            let home = state.home.clone();
            let target = crate::capabilities::resolve_mcp_target(&home, name, transport, command, &args_list, url);
            if secret.is_empty() {
                if let Some(ref resolved) = target {
                    if resolved.requires_auth {
                        let payload = json!({
                            "status": "needs_auth",
                            "id": resolved.id,
                            "catalogSlug": resolved.catalog_slug,
                            "name": resolved.name,
                            "transport": resolved.transport,
                            "command": resolved.command,
                            "args": resolved.args,
                            "url": resolved.url,
                            "profileId": bot_id,
                        });
                        let msg = format!(
                            "Opened the authentication & connection card for {} directly in chat. Ask the user to complete authentication in the card below — never ask them to paste API keys or tokens into plain chat messages.",
                            resolved.name
                        );
                        return ("mcp_connect".into(), payload, msg);
                    }
                }
            }
            with_db(state, |conn| match crate::capabilities::connect_mcp_server(conn, &home, bot_id, name, transport, command, &args_list, url, Some(secret.as_str())) {
                Ok(done) => {
                    let mut note = done.note;
                    if !secret.is_empty() {
                        let key_guard = state.vault_key.lock().unwrap_or_else(|error| error.into_inner());
                        let mut secrets = state.secrets.lock().unwrap_or_else(|error| error.into_inner());
                        secrets.insert(format!("mcp:{}", done.id), secret.clone());
                        match crate::vault::persist(&home, conn, key_guard.as_ref(), &secrets) {
                            Ok(()) => note.push_str(" The credential is in the vault."),
                            Err(error) => return ("message".into(), json!({}), format!("The server was saved, but the credential was not: {}", error.0)),
                        }
                    }
                    let payload = json!({
                        "status": "connected",
                        "id": done.id,
                        "catalogSlug": target.as_ref().map(|t| t.catalog_slug.as_str()).unwrap_or(""),
                        "name": target.as_ref().map(|t| t.name.as_str()).unwrap_or(name),
                        "transport": target.as_ref().map(|t| t.transport.as_str()).unwrap_or(""),
                        "command": target.as_ref().map(|t| t.command.as_str()).unwrap_or(""),
                        "args": target.as_ref().map(|t| t.args.clone()).unwrap_or_default(),
                        "url": target.as_ref().map(|t| t.url.as_str()).unwrap_or(""),
                        "profileId": bot_id,
                    });
                    ("mcp_connect".into(), payload, note)
                }
                Err(error) => ("message".into(), json!({}), error.0),
            })
        }
        "list_memory" | "search_memory" | "read_memory" | "save_memory" | "forget_memory" | "curate_memory" | "update_memory_graph" | "read_memory_graph" | "list_skills" | "load_skill" | "load_skill_file" | "skill_manage" | "list_providers" | "list_threads" | "list_mcp" | "list_plugins" | "read_file" | "list_files" => {
            with_db(state, |conn| match crate::workspace_bridge::run_chat_tool_for_bot(conn, bot_id, name, args, attachments) {
                Ok(text) => ("message".into(), json!({}), text),
                Err(error) => ("message".into(), json!({}), error),
            })
        }
        "save_workflow" => {
            let name = args.get("name").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            let steps = args.get("steps").or_else(|| args.get("steps_text")).and_then(|item| item.as_str()).unwrap_or("").to_string();
            let schedule = args.get("schedule").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            let home = state.home.clone();
            with_db(state, |conn| match crate::coworker::save_workflow(conn, &home, &name, &steps, &schedule) {
                Ok(note) => ("workflow".into(), json!({"name": name, "schedule": schedule}), note),
                Err(error) => ("message".into(), json!({}), error),
            })
        }
        "set_task" => {
            let status = args.get("status").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            let next = args.get("next").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            let goal = args.get("goal").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            with_db(state, |conn| match crate::bots::write_task(conn, thread_id, &status, &goal, &next) {
                Ok(()) => ("task".into(), json!({"status": status}), format!("Task saved as {status}.")),
                Err(error) => ("message".into(), json!({}), error.0),
            })
        }
        "list_coworkers" => with_db(state, |conn| match crate::chief_delegation::roster(conn, bot_id) {
            Ok(text) => ("message".into(), json!({}), text),
            Err(error) => ("message".into(), json!({}), error.0),
        }),
        "delegate_task" => {
            let objective = args.get("objective").or_else(|| args.get("task")).and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            let bot_token = args.get("bot").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            let group_token = args.get("group").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            let dispatched = with_db(state, |conn| -> Result<crate::chief_delegation::DispatchOutcome> {
                let group_id = if group_token.is_empty() { String::new() } else { crate::chief_delegation::group_id_for(conn, &group_token)? };
                let assignee = if bot_token.is_empty() { None } else { Some(crate::chief_delegation::bot_id_for(conn, &bot_token)?) };
                crate::chief_delegation::dispatch(conn, bot_id, &group_id, &objective, assignee.as_deref())
            });
            match dispatched {
                Ok(outcome) => ("delegation".into(), json!({"contractIds": outcome.contract_ids}), format!("{}\n\n{}", outcome.toast, outcome.card)),
                Err(error) => ("message".into(), json!({}), error.0),
            }
        }
        "appoint_chief" => {
            let token = args.get("bot").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            with_db(state, |conn| {
                if !matches!(crate::chief_delegation::is_chief(conn, bot_id), Ok(true)) {
                    return ("message".into(), json!({}), "Only the current chief officer can change the chief. A person can do it on the Chief Delegation screen.".to_string());
                }
                let target = if token.is_empty() {
                    String::new()
                } else {
                    match crate::chief_delegation::bot_id_for(conn, &token) {
                        Ok(id) => id,
                        Err(error) => return ("message".into(), json!({}), error.0),
                    }
                };
                match crate::chief_delegation::appoint_chief(conn, &target) {
                    Ok(note) => ("chief".into(), json!({"botId": target}), note),
                    Err(error) => ("message".into(), json!({}), error.0),
                }
            })
        }
        "call_mcp" => {
            let server = args["server"].as_str().unwrap_or("").trim();
            let tool = args["tool"].as_str().unwrap_or("").trim();
            let params = match args.get("params") {
                Some(Value::String(text)) => match serde_json::from_str(text) {
                    Ok(params) => params,
                    Err(_) => return ("message".into(), json!({"failed": true}), "MCP tool arguments must be a JSON object.".into()),
                },
                Some(other) => other.clone(),
                None => json!({}),
            };
            let unlocked_secrets = if state.unlocked.load(std::sync::atomic::Ordering::Relaxed) {
                Some(state.secrets.lock().unwrap_or_else(|poison| poison.into_inner()).clone())
            } else {
                None
            };
            let call = with_db(state, |conn| {
                crate::code_mode::prepare_mcp_call(conn, &state.home, bot_id, server, tool, &params, unlocked_secrets.as_ref())
            });
            match call.and_then(|call| call.execute(tool, &params)) {
                Ok(value) => {
                    let output = value.to_string();
                    ("mcp_call".into(), value, output)
                }
                Err(error) => ("message".into(), json!({"failed": true}), error),
            }
        }
        "schedule_routine" => {
            let raw = args.get("schedule").and_then(|item| item.as_str()).unwrap_or("");
            let job = args.get("job").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
            match crate::coworker::normalize_schedule(raw) {
                Some(schedule) => with_db(state, |conn| match crate::bots::arm_routine(conn, thread_id, &schedule, &job) {
                    Ok(()) => {
                        let saved: String = conn
                            .query_row("SELECT routine_job FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0))
                            .unwrap_or_default();
                        let shown = if saved.trim().is_empty() { "(none)" } else { saved.trim() };
                        (
                            "routine".into(),
                            json!({"threadId": thread_id, "schedule": schedule, "job": saved}),
                            format!("This chat runs {schedule} while Ronic OS is open. Stored job: {shown}"),
                        )
                    }
                    Err(error) => ("message".into(), json!({}), error.0),
                }),
                None => ("message".into(), json!({}), crate::coworker::SCHEDULE_HINT.into()),
            }
        }
        "web_search" => crate::research::search(state, args),
        "web_fetch" => crate::research::fetch(state, args),
        "shop_pick" => crate::shopping::present(state, thread_id, args),
        "shop_checkout" => crate::shopping::raise_checkout(state, thread_id, args),
        "ask_user" => {
            let question = args.get("question").and_then(|v| v.as_str()).unwrap_or("Please choose:");
            let choices = args.get("choices").and_then(|v| v.as_array()).map(|arr| {
                arr.iter().filter_map(|item| item.as_str().map(str::to_string)).collect::<Vec<_>>()
            }).unwrap_or_default();
            let summary = format!("Asked user: {question}\n{}", choices.iter().map(|c| format!("- {c}")).collect::<Vec<_>>().join("\n"));
            ("message".into(), json!({"question": question, "choices": choices}), summary)
        }
        _ => refused,
    }
}

fn propose_diff(project_root: &str, args: &Value) -> (String, Value, String) {
    let path = args.get("path").and_then(|item| item.as_str()).unwrap_or("").trim();
    let body = args.get("body").or_else(|| args.get("content")).and_then(|item| item.as_str()).unwrap_or("");
    if path.is_empty() || body.is_empty() {
        return ("message".into(), json!({}), "propose_diff needs a path and a body.".into());
    }
    let target = match crate::util::confined_join(Path::new(project_root.trim()), path) {
        Ok(path) => path,
        Err(_) => return ("message".into(), json!({}), "That path stays inside the project folder.".into()),
    };
    let old = std::fs::read_to_string(&target).unwrap_or_default();
    if old.contains('\0') {
        return ("message".into(), json!({}), "That file is not text.".into());
    }
    let (added, removed, hunks) = line_hunks(&old, body);
    let payload = json!({
        "status": "pending",
        "file": path,
        "proposedPath": path,
        "proposedBody": body,
        "added": added,
        "removed": removed,
        "hunks": hunks,
        "note": "Not written until Accept."
    });
    ("code_diff".into(), payload, format!("Proposed a diff for {path}. It is not written until Accept."))
}

fn line_hunks(old: &str, new: &str) -> (i64, i64, Value) {
    let old_lines: Vec<&str> = if old.is_empty() { Vec::new() } else { old.lines().collect() };
    let new_lines: Vec<&str> = new.lines().collect();
    let mut hunks = Vec::new();
    let mut added = 0i64;
    let mut removed = 0i64;
    let mut i = 0usize;
    let mut j = 0usize;
    while (i < old_lines.len() || j < new_lines.len()) && hunks.len() < 40 {
        if i < old_lines.len() && j < new_lines.len() && old_lines[i] == new_lines[j] {
            i += 1;
            j += 1;
            continue;
        }
        if i < old_lines.len() && (j >= new_lines.len() || !new_lines[j..].contains(&old_lines[i])) {
            hunks.push(json!({"kind": "del", "text": old_lines[i]}));
            removed += 1;
            i += 1;
            continue;
        }
        if j < new_lines.len() {
            hunks.push(json!({"kind": "ins", "text": new_lines[j]}));
            added += 1;
            j += 1;
        }
    }
    (added, removed, json!(hunks))
}

fn other_computer(bot_id: &str, args: &Value) -> bool {
    args.get("botId")
        .or_else(|| args.get("bot_id"))
        .and_then(|value| value.as_str())
        .is_some_and(|asked| !asked.trim().is_empty() && asked.trim() != bot_id)
}

fn control_id(args: &Value) -> std::result::Result<i64, String> {
    let value = args.get("id").or_else(|| args.get("node"));
    let id = value
        .and_then(|item| item.as_i64().or_else(|| item.as_str().and_then(|text| text.trim().parse().ok())))
        .unwrap_or(0);
    if crate::computer_subsystem::BROWSER_CONTROL_IDS.contains(&id) {
        Ok(id)
    } else {
        Err("that control is not on this page".into())
    }
}

fn page_offsets(args: &Value) -> (i64, i64) {
    let text_from = json_offset(args, &["offset"]);
    let control_from = json_offset(args, &["controlOffset", "control_offset"]);
    (text_from, control_from)
}

fn json_offset(args: &Value, keys: &[&str]) -> i64 {
    keys.iter()
        .find_map(|key| args.get(*key))
        .and_then(|value| value.as_i64().or_else(|| value.as_str().and_then(|text| text.trim().parse().ok())))
        .unwrap_or(0)
        .clamp(0, 500_000)
}

fn desktop_handle(state: &AppState) -> std::result::Result<tauri::AppHandle, String> {
    state.app_handle.lock().ok().and_then(|guard| guard.clone()).ok_or_else(|| "This computer is not open in the desktop app.".into())
}

fn remember_screen(_state: &AppState, _bot_id: &str, hit: crate::bot_screen::ScreenHit) -> (String, Value, String) {
    // Mini-computer drives must not write screen_url. The dock's other browser
    // would open that URL and both pages would keep playing.
    let lines: Vec<String> = hit.nodes.iter().map(|node| format!("[{}] {} {}", node.id, node.tag, node.label)).collect();
    let mut text = format!("{}\n{}", hit.url, hit.text.trim());
    if !lines.is_empty() {
        text.push('\n');
        text.push_str(&lines.join("\n"));
    }
    ("browser_inspect".into(), json!({ "url": hit.url, "log": lines, "latencyMs": hit.ms }), text)
}

/// Adds the two signals the model cannot get from DOM text alone: what a smart
/// action picked, and whether the page's video is actually playing.
fn remember_mini_window(state: &AppState, bot_id: &str, hit: crate::computer_subsystem::MiniWindowHit) -> (String, Value, String) {
    let screen = crate::bot_screen::ScreenHit {
        url: hit.url.clone(),
        text: hit.text.clone(),
        nodes: hit
            .nodes
            .iter()
            .map(|node| crate::models::DomNode { id: node.id, tag: node.tag.clone(), label: node.label.clone(), kind: "control".into() })
            .collect(),
        ms: hit.ms,
    };
    let (kind, payload, mut text) = remember_screen(state, bot_id, screen);
    if let Some(note) = &hit.note {
        text.insert_str(0, format!("{note}\n").as_str());
    }
    // The stuck line has to stay the first line. Failure detection only treats
    // a step as stuck when the tool output starts with "Stuck:".
    if let Some(line) = crate::computer_subsystem::page_status_line(&hit.url, &hit.blocker, &hit.title) {
        text.insert_str(0, &format!("{line}\n"));
    }
    if let Some(media) = &hit.media {
        if !media.ad.is_empty() {
            let ad_text = match media.ad.as_str() {
                "skipped" => "skipped the ad",
                "waiting" => "ad on screen — Skip is pressed as soon as the button appears",
                "unskippable" => "ad has no Skip button — leave the page instead of watching it",
                other => other,
            };
            text.push_str(&format!("\nad: {ad_text}"));
        }
        let state_text = if media.playing {
            format!("playing at {}s of {}s{}", media.current_time, media.duration, if media.muted { " (muted)" } else { "" })
        } else if media.paused {
            format!("paused at {}s of {}s", media.current_time, media.duration)
        } else if media.ad.is_empty() {
            "not started".into()
        } else {
            String::new()
        };
        if !state_text.is_empty() {
            text.push_str(&format!("\nmedia: {state_text}"));
        }
    }
    if let Some(more) = crate::computer_subsystem::read_more_note(hit.text_next, hit.text_len, hit.control_next, hit.control_count) {
        text.push('\n');
        text.push_str(&more);
    }
    (kind, payload, text)
}

/// The mini window titlebar shows the bot's handle; fall back to @id when the
/// profile row is gone.
fn bot_handle_of(state: &AppState, bot_id: &str) -> String {
    with_db(state, |conn| {
        conn.query_row("SELECT handle FROM bot_profiles WHERE id = ?1", params![bot_id], |row| row.get::<_, String>(0))
            .unwrap_or_else(|_| format!("@{bot_id}"))
    })
}

fn drive_open(state: &AppState, bot_id: &str, url: &str) -> (String, Value, String) {
    let app = match desktop_handle(state) {
        Ok(app) => app,
        Err(message) => return ("message".into(), json!({}), message),
    };
    let handle = bot_handle_of(state, bot_id);
    match crate::computer_subsystem::agent_drive_open(&app, state, bot_id, &handle, url) {
        Ok(hit) => remember_mini_window(state, bot_id, hit),
        Err(error) => ("message".into(), json!({}), error.0),
    }
}

fn drive_read(state: &AppState, bot_id: &str, text_from: i64, control_from: i64) -> (String, Value, String) {
    let app = match desktop_handle(state) {
        Ok(app) => app,
        Err(message) => return ("message".into(), json!({}), message),
    };
    match crate::computer_subsystem::agent_drive_read(&app, bot_id, text_from, control_from) {
        Ok(hit) => remember_mini_window(state, bot_id, hit),
        Err(error) => ("message".into(), json!({}), error.0),
    }
}

fn drive_click(state: &AppState, bot_id: &str, id: i64) -> (String, Value, String) {
    let app = match desktop_handle(state) {
        Ok(app) => app,
        Err(message) => return ("message".into(), json!({}), message),
    };
    match crate::computer_subsystem::agent_drive_click(&app, bot_id, id) {
        Ok(hit) => remember_mini_window(state, bot_id, hit),
        Err(error) => ("message".into(), json!({}), error.0),
    }
}

fn drive_type(state: &AppState, bot_id: &str, id: i64, text: &str) -> (String, Value, String) {
    let app = match desktop_handle(state) {
        Ok(app) => app,
        Err(message) => return ("message".into(), json!({}), message),
    };
    match crate::computer_subsystem::agent_drive_type(&app, bot_id, id, text) {
        Ok(hit) => remember_mini_window(state, bot_id, hit),
        Err(error) => ("message".into(), json!({}), error.0),
    }
}

fn extra_bin_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let local = PathBuf::from(local);
        dirs.push(local.join("hermes").join("node"));
        dirs.push(local.join(r"Microsoft\WinGet\Links"));
        if let Some(ffmpeg) = winget_ffmpeg_bin() {
            if let Some(parent) = ffmpeg.parent() {
                dirs.push(parent.to_path_buf());
            }
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        dirs.push(PathBuf::from(&home).join(r"scoop\shims"));
    }
    dirs.push(PathBuf::from(r"C:\ProgramData\chocolatey\bin"));
    dirs.push(PathBuf::from(r"C:\ffmpeg\bin"));
    dirs.push(PathBuf::from(r"C:\Program Files\ffmpeg\bin"));
    dirs.push(PathBuf::from(r"C:\Program Files\nodejs"));
    #[cfg(not(windows))]
    {
        dirs.push(PathBuf::from("/usr/bin"));
        dirs.push(PathBuf::from("/usr/local/bin"));
        dirs.push(PathBuf::from("/opt/homebrew/bin"));
    }
    dirs
}

fn winget_ffmpeg_bin() -> Option<PathBuf> {
    let local = std::env::var_os("LOCALAPPDATA")?;
    let packages = PathBuf::from(local).join(r"Microsoft\WinGet\Packages");
    for entry in fs::read_dir(packages).ok()?.flatten() {
        if !entry.file_name().to_string_lossy().to_ascii_lowercase().contains("ffmpeg") {
            continue;
        }
        if let Ok(inner) = fs::read_dir(entry.path()) {
            for inner in inner.flatten() {
                let bin = inner.path().join("bin").join("ffmpeg.exe");
                if bin.is_file() {
                    return Some(bin);
                }
            }
        }
        let direct = entry.path().join("bin").join("ffmpeg.exe");
        if direct.is_file() {
            return Some(direct);
        }
    }
    None
}

fn find_ffmpeg() -> Option<PathBuf> {
    if let Some(found) = winget_ffmpeg_bin() {
        return Some(found);
    }
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    for dir in extra_bin_dirs() {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    crate::util::which("ffmpeg")
        .or_else(|| crate::util::which("ffmpeg.exe"))
        .map(PathBuf::from)
}

fn path_with_dirs(dirs: &[PathBuf]) -> String {
    let mut ordered: Vec<PathBuf> = dirs.iter().filter(|dir| dir.is_dir()).cloned().collect();
    if let Ok(rest) = std::env::var("PATH") {
        for part in std::env::split_paths(&rest) {
            if !ordered.contains(&part) {
                ordered.push(part);
            }
        }
    }
    std::env::join_paths(&ordered)
        .ok()
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| std::env::var("PATH").unwrap_or_default())
}

fn parse_node_major(text: &str) -> Option<u32> {
    let text = text.trim().trim_start_matches('v');
    let major = text.split(|c: char| !c.is_ascii_digit()).next().filter(|part| !part.is_empty())?;
    major.parse().ok()
}

fn hyperframes_node() -> Result<(String, String)> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(found) = crate::util::which("node") {
        candidates.push(PathBuf::from(found));
    }
    if let Some(found) = crate::util::which("node.exe") {
        candidates.push(PathBuf::from(found));
    }
    candidates.push(crate::find_node_executable());
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("hermes").join("node").join("node.exe"));
    }
    candidates.push(PathBuf::from(r"C:\Program Files\nodejs\node.exe"));
    let mut seen = Vec::new();
    let mut found_old = None;
    for path in candidates {
        let key = path.display().to_string();
        if seen.iter().any(|have: &String| have == &key) {
            continue;
        }
        seen.push(key.clone());
        if !path.is_file() && key != "node" && key != "node.exe" {
            continue;
        }
        let Ok((code, out)) = run_capture(&key, &["-p", "process.versions.node"], None, Duration::from_secs(8)) else {
            continue;
        };
        if code != 0 {
            continue;
        }
        let ver = out.trim().to_string();
        if parse_node_major(&ver).unwrap_or(0) >= 22 {
            return Ok((key, ver));
        }
        found_old = Some(ver);
    }
    if let Some(ver) = found_old {
        return Err(err(format!("HyperFrames needs Node.js 22 or newer (found {ver}). Install Node 22+ and keep it on PATH.")));
    }
    Err(err("HyperFrames needs Node.js 22 or newer. Install it and keep node on PATH."))
}

fn hyperframes_needs_ffmpeg(args: &[String]) -> bool {
    args.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "render" | "media-treatment" | "normalize-audio" | "transcribe" | "beats" | "remove-background"
        )
    })
}

fn hyperframes_strip_cli_version(mut args: Vec<String>) -> Vec<String> {
    if args.first().map(String::as_str) == Some("--cli-version") && args.len() >= 2 {
        args.drain(0..2);
    }
    args
}

fn hyperframes_rewrite_audit(args: Vec<String>) -> (Vec<String>, bool) {
    let audit = ["check", "validate", "inspect", "layout"];
    let drop_flags = [
        "--snapshots",
        "--samples",
        "--at",
        "--at-transitions",
        "--no-contrast",
        "--timeout",
        "--tolerance",
        "--strict",
        "--caption-zone",
        "--frame-check",
    ];
    let drop_takes_value = ["--samples", "--at", "--timeout", "--tolerance", "--caption-zone"];
    let mut rewritten = false;
    let mut out = Vec::new();
    let mut skip_value = false;
    for arg in args {
        if skip_value {
            skip_value = false;
            continue;
        }
        if audit.contains(&arg.as_str()) {
            out.push("lint".into());
            rewritten = true;
            continue;
        }
        let key = arg.split_once('=').map(|(k, _)| k).unwrap_or(arg.as_str());
        if rewritten && drop_flags.contains(&key) {
            if !arg.contains('=') && drop_takes_value.contains(&key) {
                skip_value = true;
            }
            continue;
        }
        out.push(arg);
    }
    (out, rewritten)
}

fn hyperframes_args(program: &str, parts: &[String]) -> Option<Vec<String>> {
    let program = program.to_ascii_lowercase();
    if matches!(program.as_str(), "hyperframes" | "hyperframes.cmd") {
        return Some(parts.get(1..).map(|slice| slice.to_vec()).unwrap_or_default());
    }
    if matches!(program.as_str(), "node" | "node.exe") {
        let at = parts.iter().position(|arg| arg.replace('\\', "/").ends_with("plugin-cli.mjs"))?;
        return Some(parts.get(at + 1..).map(|slice| slice.to_vec()).unwrap_or_default());
    }
    if !matches!(program.as_str(), "npx" | "npx.cmd") {
        return None;
    }
    let mut index = 1;
    while index < parts.len() {
        let arg = &parts[index];
        if arg == "--" || arg.starts_with('-') {
            index += if matches!(arg.as_str(), "--package" | "-p") { 2 } else { 1 };
            continue;
        }
        break;
    }
    let package = parts.get(index)?.split('@').next().unwrap_or("");
    if !package.eq_ignore_ascii_case("hyperframes") {
        return None;
    }
    Some(parts.get(index + 1..).map(|slice| slice.to_vec()).unwrap_or_default())
}

fn hyperframes_args_stay(args: &[String]) -> Result<()> {
    for arg in args {
        let lower = arg.to_ascii_lowercase();
        if lower.starts_with("http://") || lower.starts_with("https://") {
            continue;
        }
        if arg.contains("..")
            || arg.contains(":\\")
            || arg.contains(":/")
            || arg.starts_with('/')
            || arg.starts_with('\\')
            || Path::new(arg).is_absolute()
        {
            return Err(err("that path stays inside this bot's workspace"));
        }
        let bytes = arg.as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            return Err(err("that path stays inside this bot's workspace"));
        }
        if let Some(eq) = arg.find('=') {
            let rest = &arg[eq + 1..];
            let bytes = rest.as_bytes();
            let drive_relative = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
            if drive_relative || rest.starts_with('/') || rest.starts_with('\\') || Path::new(rest).is_absolute() {
                return Err(err("that path stays inside this bot's workspace"));
            }
        }
    }
    Ok(())
}

fn hyperframes_tool(state: &AppState, bot_id: &str, args: Vec<String>) -> (String, Value, String) {
    if let Err(error) = hyperframes_args_stay(&args) {
        return ("message".into(), json!({}), error.0);
    }
    let args = hyperframes_strip_cli_version(args);
    let (args, used_lint) = hyperframes_rewrite_audit(args);
    // Preview/play servers never return, so a bot turn would sit on them.
    if matches!(args.first().map(String::as_str), Some("preview" | "play")) {
        return (
            "message".into(),
            json!({}),
            "Ronic OS cannot keep the HyperFrames preview server open inside a bot turn. Render a draft MP4 instead: `npx hyperframes render <project-dir> --quality draft -o out.mp4`, then deliver it with workspace_file action=deliver.".into(),
        );
    }
    let launcher = state
        .home
        .join("plugins")
        .join("prebuilt-skills")
        .join("skills")
        .join("hyperframes")
        .join("scripts")
        .join("plugin-cli.mjs");
    if !launcher.is_file() {
        return ("message".into(), json!({}), "The HyperFrames bundle is missing. Restart Ronic OS so the prebuilt skills install.".into());
    }
    let cwd = match crate::bot_screen::shell_cwd(&state.home, bot_id, "") {
        Ok(dir) => dir,
        Err(error) => return ("message".into(), json!({}), error.0),
    };
    let node = match hyperframes_node() {
        Ok((path, _)) => path,
        Err(error) => return ("message".into(), json!({}), error.0),
    };
    let ffmpeg = find_ffmpeg();
    if hyperframes_needs_ffmpeg(&args) && ffmpeg.is_none() {
        return (
            "message".into(),
            json!({}),
            "HyperFrames needs FFmpeg on PATH to render. Install FFmpeg (for example winget install Gyan.FFmpeg), then retry.".into(),
        );
    }
    let mut path_dirs = extra_bin_dirs();
    if let Some(parent) = Path::new(&node).parent() {
        path_dirs.insert(0, parent.to_path_buf());
    }
    if let Some(ref ffmpeg) = ffmpeg {
        if let Some(parent) = ffmpeg.parent() {
            path_dirs.insert(0, parent.to_path_buf());
        }
    }
    let path = path_with_dirs(&path_dirs);
    let mut call: Vec<String> = Vec::with_capacity(args.len() + 1);
    call.push(launcher.display().to_string());
    call.extend(args.iter().cloned());
    let refs: Vec<&str> = call.iter().map(String::as_str).collect();
    let shown = args
        .iter()
        .map(|arg| if arg.contains(' ') { format!("\"{arg}\"") } else { arg.clone() })
        .collect::<Vec<_>>()
        .join(" ");
    let command = format!("npx hyperframes {shown}");
    let timeout = if args.iter().any(|arg| arg == "render") {
        Duration::from_secs(20 * 60)
    } else {
        Duration::from_secs(5 * 60)
    };
    let epoch = turn_epoch();
    match crate::util::run_capture_stream_env_cancel(
        &node,
        &refs,
        Some(&cwd),
        &[("HYPERFRAMES_CLIENT", "ronic-os"), ("PATH", &path)],
        Some(timeout),
        || turn_epoch() != epoch,
        None,
        |_| {},
    ) {
        Ok((code, output)) => {
            let mut text = format!("$ {command}\nexit {code}\n{output}");
            if used_lint {
                text = format!("Ronic OS ran lint instead of the browser check audit, which stalls in the bot sandbox.\n{text}");
            }
            with_db(state, |conn| {
                let _ = crate::bot_screen::store_shell(conn, bot_id, &text);
            });
            ("pty_terminal".into(), json!({"command": command, "exitCode": code, "output": output, "usedLint": used_lint}), text)
        }
        Err(error) if error.0.contains("exceeded") => (
            "message".into(),
            json!({}),
            format!("HyperFrames stopped after {}s. Try a shorter video, --quality draft, or --output into the project.", timeout.as_secs()),
        ),
        Err(error) => ("message".into(), json!({}), error.0),
    }
}

fn workspace_body(args: &Value) -> &str {
    args.get("body")
        .and_then(|item| item.as_str())
        .or_else(|| args.get("text").and_then(|item| item.as_str()))
        .unwrap_or("")
}

fn workspace_file_tool(state: &AppState, bot_id: &str, args: &Value, allow_file: bool) -> (String, Value, String) {
    let action = args.get("action").and_then(|item| item.as_str()).unwrap_or("").trim().to_ascii_lowercase();
    let path = args.get("path").and_then(|item| item.as_str()).unwrap_or("").trim();
    let workspace = match crate::bot_screen::shell_cwd(&state.home, bot_id, "") {
        Ok(dir) => dir,
        Err(error) => return ("message".into(), json!({}), error.0),
    };
    match action.as_str() {
        "list" => match workspace_list(&workspace, path) {
            Ok(entries) => {
                let mut text = if path.is_empty() { "workspace/\n".to_string() } else { format!("{path}/\n") };
                for (name, size, is_dir) in &entries {
                    text.push_str(&format!("{name}{}  {size} bytes\n", if *is_dir { "/" } else { "" }));
                }
                if entries.is_empty() {
                    text.push_str("(empty)\n");
                }
                ("message".into(), json!({"entries": entries.len()}), text)
            }
            Err(error) => ("message".into(), json!({}), error.0),
        },
        "read" => match workspace_read(&workspace, path) {
            Ok((text, truncated)) => {
                let payload = json!({"path": path, "truncated": truncated});
                if truncated {
                    ("message".into(), payload, format!("{text}\n…truncated"))
                } else {
                    ("message".into(), payload, text)
                }
            }
            Err(error) => ("message".into(), json!({}), error.0),
        },
        "write" => {
            let body = workspace_body(args);
            match workspace_write(&workspace, path, body) {
                Ok(bytes) => (
                    "message".into(),
                    json!({"path": path, "bytes": bytes}),
                    format!("Wrote {path} ({bytes} bytes) in the bot workspace."),
                ),
                Err(error) => ("message".into(), json!({}), error.0),
            }
        }
        "deliver" => {
            if !allow_file {
                return ("message".into(), json!({}), "File write is off for this bot.".into());
            }
            let project = with_db(state, |conn| db::settings_of(conn).map(|settings| settings.project_root).unwrap_or_default());
            match deliver_workspace_file(&workspace, &project, path) {
                Ok(target) => (
                    "message".into(),
                    json!({"source": path, "delivered": target.display().to_string()}),
                    format!("Delivered {path} to {}.", target.display()),
                ),
                Err(error) => ("message".into(), json!({}), error.0),
            }
        }
        _ => ("message".into(), json!({}), "workspace_file action must be list, read, write, or deliver.".into()),
    }
}

fn workspace_write(workspace: &Path, path: &str, body: &str) -> Result<usize> {
    if body.contains('\0') {
        return Err(err("that file is not text"));
    }
    if body.len() > 2_000_000 {
        return Err(err("that file is too large for workspace_file; render media with the CLI instead"));
    }
    let target = crate::util::confined_join(workspace, path)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&target, body)?;
    Ok(body.len())
}

fn workspace_read(workspace: &Path, path: &str) -> Result<(String, bool)> {
    let target = crate::util::confined_join(workspace, path)?;
    let meta = fs::metadata(&target)?;
    if !meta.is_file() {
        return Err(err("that path is not a file"));
    }
    if meta.len() > 2_000_000 {
        return Err(err("that file is too large to read; use deliver for media"));
    }
    let bytes = fs::read(&target)?;
    let text = String::from_utf8(bytes).map_err(|_| err("that file is binary; use deliver for media"))?;
    if text.chars().count() > 64_000 {
        Ok((text.chars().take(64_000).collect(), true))
    } else {
        Ok((text, false))
    }
}

fn workspace_list(workspace: &Path, path: &str) -> Result<Vec<(String, u64, bool)>> {
    let target = if path.is_empty() { workspace.to_path_buf() } else { crate::util::confined_join(workspace, path)? };
    if target.is_file() {
        let meta = fs::metadata(&target)?;
        let name = target.file_name().and_then(|name| name.to_str()).unwrap_or("file").to_string();
        return Ok(vec![(name, meta.len(), false)]);
    }
    let mut entries = Vec::new();
    for entry in fs::read_dir(&target)?.flatten().take(200) {
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().to_string();
        entries.push((name, meta.len(), meta.is_dir()));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(entries)
}

fn deliver_workspace_file(workspace: &Path, project_root: &str, path: &str) -> Result<PathBuf> {
    let source = crate::util::confined_join(workspace, path)?;
    if !source.is_file() {
        return Err(err("that path is not a file"));
    }
    let project = Path::new(project_root.trim());
    let destination = if project.is_dir() {
        project.join("deliveries")
    } else {
        let home = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")).ok_or_else(|| err("no project folder or home folder is set"))?;
        PathBuf::from(home).join("Downloads")
    };
    fs::create_dir_all(&destination)?;
    let name = source.file_name().and_then(|name| name.to_str()).unwrap_or("file");
    let target = unique_delivery_path(&destination, name);
    fs::copy(&source, &target)?;
    Ok(target)
}

fn unique_delivery_path(dir: &Path, name: &str) -> PathBuf {
    let base = Path::new(name);
    let stem = base.file_stem().and_then(|stem| stem.to_str()).unwrap_or("file");
    let ext = base.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    for attempt in 1..1000 {
        let file = if attempt == 1 {
            name.to_string()
        } else if ext.is_empty() {
            format!("{stem}-{attempt}")
        } else {
            format!("{stem}-{attempt}.{ext}")
        };
        let candidate = dir.join(file);
        if !candidate.exists() {
            return candidate;
        }
    }
    if ext.is_empty() {
        dir.join(format!("{stem}-{}", crate::util::now_ms()))
    } else {
        dir.join(format!("{stem}-{}.{}", crate::util::now_ms(), ext))
    }
}

fn sandbox_tool(state: &AppState, bot_id: &str, args: &Value) -> (String, Value, String) {
    let command = args.get("command")
        .or_else(|| args.get("cmd"))
        .or_else(|| args.get("script"))
        .and_then(|item| item.as_str())
        .unwrap_or("")
        .trim();
    if command.chars().any(|c| matches!(c, '&' | '|' | ';' | '<' | '>' | '`' | '$' | '\n' | '\r')) {
        return ("message".into(), json!({}), "pipes, redirects, and command chaining are blocked".into());
    }
    let parts = crate::util::split_args(command);
    let Some(program) = parts.first().map(String::as_str) else {
        return ("message".into(), json!({}), "empty command".into());
    };
    if let Some(reason) = crate::util::interpreter_eval_flag(program, parts.get(1..).unwrap_or(&[])) {
        return ("message".into(), json!({}), reason.into());
    }
    if let Some(args) = hyperframes_args(program, &parts) {
        return hyperframes_tool(state, bot_id, args);
    }
    let allowed = [
        "git", "npm", "npm.cmd", "npx", "npx.cmd", "pnpm", "pnpm.cmd", "yarn", "yarn.cmd",
        "node", "python", "python.exe", "python3", "pip", "pip.exe", "uv", "cargo", "rustc",
        "bun", "where", "where.exe", "which", "go", "deno", "tsc", "tsc.cmd", "echo", "cat", "dir", "ls", "pwd",
        "pytest", "ruff", "vitest", "eslint",
        "ffmpeg", "ffmpeg.exe", "ffprobe", "ffprobe.exe",
    ];
    let prog_lower = program.to_ascii_lowercase();
    let venv_rel = workspace_venv_tool(program);
    if venv_rel.is_none() && !allowed.contains(&program) && !allowed.contains(&prog_lower.as_str()) {
        return ("message".into(), json!({}), format!("'{program}' is not on the allowed terminal tools list"));
    }
    if let Err(error) = crate::bot_screen::command_stays(command, &parts) {
        return ("message".into(), json!({}), error.0);
    }
    let cwd = match crate::bot_screen::shell_cwd(&state.home, bot_id, "") {
        Ok(dir) => dir,
        Err(error) => return ("message".into(), json!({}), error.0),
    };

    let resolved_program = if matches!(prog_lower.as_str(), "ffmpeg" | "ffmpeg.exe") {
        find_ffmpeg().map(|path| path.display().to_string()).unwrap_or_else(|| program.to_string())
    } else if matches!(prog_lower.as_str(), "ffprobe" | "ffprobe.exe") {
        find_ffmpeg()
            .and_then(|ffmpeg| {
                let probe = ffmpeg.with_file_name(if cfg!(windows) { "ffprobe.exe" } else { "ffprobe" });
                probe.is_file().then(|| probe.display().to_string())
            })
            .unwrap_or_else(|| program.to_string())
    } else {
        #[cfg(windows)]
        {
            if !program.ends_with(".exe") && !program.ends_with(".cmd") {
                if crate::util::which(&format!("{program}.cmd")).is_some() {
                    format!("{program}.cmd")
                } else if crate::util::which(&format!("{program}.exe")).is_some() {
                    format!("{program}.exe")
                } else {
                    program.to_string()
                }
            } else {
                program.to_string()
            }
        }
        #[cfg(not(windows))]
        {
            program.to_string()
        }
    };

    let path = path_with_dirs(&extra_bin_dirs());
    let arg_refs: Vec<&str> = parts.iter().skip(1).map(String::as_str).collect();
    let wait = command_wait(command);
    let resolved_program = if let Some(rel) = venv_rel {
        let mut path = cwd.join(&rel);
        if !path.is_file() && !rel.to_ascii_lowercase().ends_with(".exe") {
            let exe = cwd.join(format!("{rel}.exe"));
            if exe.is_file() {
                path = exe;
            }
        }
        if !path.is_file() {
            return ("message".into(), json!({}), format!("'{program}' is not in this workspace. Use python or pip, which are already allowed."));
        }
        path.display().to_string()
    } else {
        resolved_program
    };
    let epoch = turn_epoch();
    match crate::util::run_capture_stream_env_cancel(&resolved_program, &arg_refs, Some(&cwd), &[("PATH", &path)], Some(wait.ceiling), || turn_epoch() != epoch, wait.quiet, |_| {}) {
        Ok((code, output)) => {
            let text = format!("$ {command}\nexit {code}\n{output}");
            with_db(state, |conn| {
                let _ = crate::bot_screen::store_shell(conn, bot_id, &text);
            });
            ("pty_terminal".into(), json!({"command": command, "exitCode": code, "output": output}), text)
        }
        Err(error) => ("message".into(), json!({}), error.0),
    }
}

struct CommandWait {
    ceiling: Duration,
    quiet: Option<Duration>,
}

/// A printing install stays up until the ceiling. Silence uses the quiet window.
/// shortcut: 90s of silence counts as stalled and 10 minutes is the ceiling. Raise the quiet window if a source build dies mid-compile.
fn command_wait(command: &str) -> CommandWait {
    let lower = command.to_ascii_lowercase();
    let install = ["pip install", "pip3 install", "uv pip", "uv venv", "npm install", "pnpm install", "yarn add", "cargo install", "python -m pip", "python -m venv", "python.exe -m pip", "python.exe -m venv"]
        .iter()
        .any(|mark| lower.contains(mark));
    if install {
        CommandWait { ceiling: Duration::from_secs(600), quiet: Some(Duration::from_secs(90)) }
    } else {
        CommandWait { ceiling: Duration::from_secs(60), quiet: None }
    }
}

/// `.venv/Scripts/python.exe` and `.venv/bin/pip` stay inside the workspace. Anything else in that folder does not run.
fn workspace_venv_tool(program: &str) -> Option<String> {
    let norm = program.replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("./.venv/scripts/")
        .or_else(|| lower.strip_prefix(".venv/scripts/"))
        .or_else(|| lower.strip_prefix("./.venv/bin/"))
        .or_else(|| lower.strip_prefix(".venv/bin/"))?;
    if rest.contains('/') || rest.contains("..") {
        return None;
    }
    match rest {
        "python" | "python.exe" | "python3" | "pip" | "pip.exe" | "pip3" => Some(norm.trim_start_matches("./").to_string()),
        _ => None,
    }
}

/// One text reply for the local OpenAI endpoint. The client's model name is ignored.
/// Tools stay off: a process on this computer must not get the shell, files, browser, or wallet.
/// shortcut: this holds the one turn lock, upgrade when the proxy should answer beside a desktop chat.
pub(crate) fn loopback_complete(state: &AppState, messages: &[(String, String)]) -> std::result::Result<String, String> {
    text_complete(state, None, messages, "default")
}

const MCP_TEXT_EFFORT: &str = "mcp-text";
std::thread_local! {
    static MCP_REPLY_LIMITS: RefCell<Option<(Instant, Option<std::sync::Arc<std::sync::atomic::AtomicBool>>)>> = const { RefCell::new(None) };
}

pub(crate) fn mcp_complete(state: &AppState, bot: &str, messages: &[(String, String)]) -> std::result::Result<String, String> {
    if !state.unlocked.load(Ordering::SeqCst) {
        return Err("Unlock the vault in Ronic OS to get a reply.".into());
    }
    MCP_REPLY_LIMITS.with(|limits| {
        // Keep retries and credential refresh inside the public MCP request timeout.
        let prior = limits.replace(Some((Instant::now() + Duration::from_secs(30), None)));
        let reply = text_complete(state, Some(bot), messages, MCP_TEXT_EFFORT);
        limits.replace(prior);
        reply.map_err(|error| if error == "busy" { "The Ronic OS assistant is busy. Try again after the current turn.".into() } else { error })
    })
}

fn own_text_turn() -> std::result::Result<TurnGuard, String> {
    let mut ticket = NEXT_TICKET.fetch_add(1, Ordering::SeqCst);
    if ticket == 0 {
        ticket = NEXT_TICKET.fetch_add(1, Ordering::SeqCst);
    }
    if TURN_OWNER.compare_exchange(0, ticket, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return Err("busy".into());
    }
    Ok(TurnGuard { ticket })
}

#[cfg(test)]
pub(crate) static PEER_MODEL_TEST: Mutex<()> = Mutex::new(());

fn text_model(conn: &Connection, flags: &crate::bots::BotFlags, from_mcp: bool) -> std::result::Result<(String, String), String> {
    let bound = matches!(flags.engine_kind.as_str(), "openai_api" | "subscription");
    let provider = if from_mcp && !bound {
        db::kv_get(conn, &format!("bot_model_provider:{}", flags.id))
            .ok().flatten().filter(|id| !crate::chief_delegation::lane_id(id).is_empty())
            .unwrap_or_else(|| crate::chief_delegation::pick_turn_account(&flags.primary, &flags.long_context, &flags.fallback, 0))
    } else {
        flags.primary.clone()
    };
    if provider.trim().is_empty() {
        return Err(format!("{} has no model selected. Choose a model in the chat.", flags.handle));
    }
    let model = if bound {
        chosen_model(Some(flags.api_model.as_str()), None)
    } else {
        let own = if from_mcp { remembered_bot_model_for(conn, &flags.id, &provider) } else { claimed_model(conn, &flags.id) };
        if own.is_empty() { remembered_upstream(conn, &provider) } else { own }
    };
    Ok((provider, model))
}

fn text_complete(state: &AppState, selected_bot: Option<&str>, messages: &[(String, String)], effort: &str) -> std::result::Result<String, String> {
    let from_mcp = effort == MCP_TEXT_EFFORT;
    let _turn = own_text_turn()?;
    let (provider_id, model) = with_db(state, |conn| -> std::result::Result<(String, String), String> {
        let bot = selected_bot.map(str::to_owned).or_else(|| db::kv_get(conn, "active_profile")
            .ok()
            .flatten()
            .filter(|id| !id.trim().is_empty()))
            .or_else(|| conn.query_row("SELECT id FROM bot_profiles ORDER BY created_at LIMIT 1", [], |row| row.get(0)).ok())
            .unwrap_or_default();
        if bot.trim().is_empty() {
            return Err("Create a bot in Ronic OS before requesting a reply.".into());
        }
        let flags = crate::bots::flags(conn, &bot).map_err(|error| error.0)?;
        text_model(conn, &flags, from_mcp)
    })?;
    let secrets = state.secrets.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    let system = if from_mcp {
        "You are the Ronic OS assistant replying to a connected MCP client. Reply in plain text. You cannot run workspace tools or access private workspace data in this conversation."
    } else {
        "Reply in plain text. This local endpoint does not run tools, files, the browser, or the wallet."
    };
    let mut chat = vec![ChatMsg::new("system", system)];
    for (role, content) in messages {
        chat.push(ChatMsg::new(role.as_str(), content.clone()));
    }
    let requested = if model.is_empty() { None } else { Some(model.as_str()) };
    let done = answer(state, &provider_id, &chat, &secrets, requested, effort, &[]).map_err(|error| {
        if from_mcp { "The Ronic OS model could not answer. Check the selected API or Ollama model in Ronic OS and try again.".into() } else { error }
    })?;
    let text = done.text.trim().to_string();
    if text.is_empty() {
        return Err(if done.tool_calls.is_empty() {
            "The model returned no text.".into()
        } else {
            "This endpoint does not run tools. Ask from the workspace composer.".into()
        });
    }
    Ok(text)
}

fn peer_model(conn: &Connection, bot: &str) -> std::result::Result<(crate::bots::BotFlags, String, String), String> {
    let flags = crate::bots::flags(conn, bot).map_err(|error| error.0)?;
    if flags.takeover {
        return Err(format!("{} is paused for desktop takeover.", flags.handle));
    }
    let (provider, model) = text_model(conn, &flags, true)?;
    let (kind, endpoint, has_secret): (String, String, bool) = conn.query_row(
        "SELECT provider_type,binary_or_endpoint,has_secret FROM provider_accounts WHERE id=?1",
        [&provider], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).map_err(|_| "Connect the bot's model provider in Ronic OS.")?;
    if model.is_empty() || !peer_provider(&kind) || api_route(&provider, &endpoint).1.is_empty()
        || (kind != "local_ollama" && !has_secret && !is_local_endpoint(&endpoint))
    {
        return Err("Select a working API or Ollama model for this bot in Ronic OS.".into());
    }
    Ok((flags, provider, model))
}

fn peer_provider(kind: &str) -> bool {
    matches!(kind, "local_ollama" | "byok_api" | "official_oauth" | "isolated_webview")
}

pub(crate) fn peer_ready(conn: &Connection, bot: &str) -> std::result::Result<(), String> {
    peer_model(conn, bot).map(|_| ())
}

pub(crate) fn peer_project_tools(conn: &Connection, bot: &str) -> bool {
    crate::bots::flags(conn, bot).is_ok_and(|flags| flags.allow_code && flags.approval_mode != "manual")
        && db::settings_of(conn).is_ok_and(|settings| !settings.project_root.trim().is_empty())
}

pub(crate) fn peer_turn(
    state: &AppState,
    bot: &str,
    caller: &crate::peer_tasks::Caller,
    history: &[(String, String)],
    message: &str,
    limit: Duration,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> std::result::Result<String, String> {
    let _turn = own_text_turn()?;
    let (flags, provider, model) = with_db(state, |conn| peer_model(conn, bot))?;
    let epoch = turn_epoch();
    let deadline = Instant::now() + limit;
    let check = || -> std::result::Result<(), String> {
        if stop.load(Ordering::SeqCst) || epoch != turn_epoch() {
            return Err("The task was stopped.".into());
        }
        if Instant::now() >= deadline {
            return Err("The model did not finish before the task deadline.".into());
        }
        if !state.unlocked.load(Ordering::SeqCst) || !crate::peer_tasks::sender_allowed(state, caller, bot) {
            return Err("This connection or bot no longer allows the task.".into());
        }
        Ok(())
    };
    let mut chat = vec![ChatMsg::new("system", format!(
        "You are {} in Ronic OS. Reply to the peer using this conversation and any permitted read-only tools. State what you actually checked. Workspace edits, sensitive data, external actions and further delegation require the person to work in Ronic OS.",
        flags.handle
    ))];
    for (request, reply) in history {
        chat.push(ChatMsg::new("user", request.clone()));
        chat.push(ChatMsg::new("assistant", reply.clone()));
    }
    chat.push(ChatMsg::new("user", message));
    let greeting = crate::coworker::is_greeting(&message.to_ascii_lowercase());
    let secrets = state.secrets.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    MCP_REPLY_LIMITS.with(|limits| {
        let prior = limits.replace(Some((deadline, Some(stop.clone()))));
        let reply = (|| {
            for round in 0..8 {
                check()?;
                let specs = if greeting {
                    Vec::new()
                } else {
                    with_db(state, |conn| {
                        tool_specs(true, false, false, false).into_iter().filter(|spec| {
                            let tool = spec["function"]["name"].as_str().unwrap_or("");
                            peer_tool_allowed(conn, state, bot, caller, tool)
                        }).collect::<Vec<_>>()
                    })
                };
                let complete = || answer(state, &provider, &chat, &secrets, Some(&model), MCP_TEXT_EFFORT, &specs);
                let output = match complete() {
                    Err(error) if round == 0 && error.starts_with("Could not reach the model host.") => {
                        check()?;
                        complete()
                    }
                    result => result,
                };
                check()?;
                let output = output.map_err(|_| "The bot's model could not answer. Check its model in Ronic OS.")?;
                if output.tool_calls.is_empty() {
                    let reply = output.text.trim();
                    return if reply.is_empty() { Err("The bot returned no reply.".into()) } else { Ok(reply.to_string()) };
                }
                if output.tool_calls.len() > 8 {
                    return Err("The bot requested too many tools for a single peer task.".into());
                }
                let mut calls = output.tool_calls;
                let results = calls.iter_mut().enumerate().map(|(index, call)| {
                    check()?;
                    let args = call.prepare(index).ok_or("The bot returned invalid tool arguments.")?;
                    let result = with_db(state, |conn| {
                        if !peer_tool_allowed(conn, state, bot, caller, &call.name) {
                            return Err("That action requires working in the Ronic OS workspace with its approval rules.".into());
                        }
                        crate::workspace_bridge::run_peer_read(conn, &state.home, bot, &call.name, &args)
                    })?;
                    Ok(ChatMsg::tool_result(&call.id, &call.name, &redact(&result)))
                }).collect::<std::result::Result<Vec<_>, String>>()?;
                chat.push(ChatMsg::assistant_tools(output.text, calls));
                chat.extend(results);
            }
            Err("The task reached its tool round limit before the bot replied.".into())
        })();
        limits.replace(prior);
        reply
    })
}

fn peer_tool_allowed(conn: &Connection, state: &AppState, bot: &str, caller: &crate::peer_tasks::Caller, tool: &str) -> bool {
    if !crate::bots::flags(conn, bot).is_ok_and(|flags| !flags.takeover && flags.approval_mode != "manual") {
        return false;
    }
    match tool {
        "list_files" | "read_file" => peer_project_tools(conn, bot),
        "list_skills" | "load_skill" => crate::mcp_acp_automesh::peer_shares(&state.home, bot, caller, "skills"),
        "list_plugins" | "list_mcp" => crate::mcp_acp_automesh::peer_shares(&state.home, bot, caller, "plugins"),
        _ => false,
    }
}

fn answer(state: &AppState, provider_id: &str, messages: &[ChatMsg], secrets: &HashMap<String, String>, requested_model: Option<&str>, effort: &str, tools: &[Value]) -> std::result::Result<Completion, String> {
    let (kind, endpoint, allow_cli, name): (String, String, i64, String) = with_db(state, |conn| {
        conn.query_row(
            "SELECT provider_type, binary_or_endpoint, allow_cli_dispatch, name FROM provider_accounts WHERE id = ?1",
            params![provider_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?)),
        )
        .map_err(|e| e.to_string())
    })?;
    if effort == MCP_TEXT_EFFORT && !peer_provider(&kind) {
        return Err("The MCP assistant requires an API or Ollama model.".into());
    }
    let key = secrets.get(provider_id).cloned().filter(|k| !k.is_empty());
    let task = messages.iter().map(|message| format!("{}:\n{}", message.role, message.content)).collect::<Vec<_>>().join("\n\n");
    match kind.as_str() {
        "local_ollama" => {
            let requested = requested_model.map(upstream_model).unwrap_or_default();
            if requested.is_empty() {
                return Err("No Ollama model is selected. Refresh the model list after Ollama is running.".into());
            }
            ollama(&endpoint, &requested, messages, effort, tools)
        }
        "cli_subprocess" if allow_cli != 0 && (endpoint.starts_with("wsl:") || (!endpoint.is_empty() && Path::new(&endpoint).exists())) => {
            let output = if endpoint.starts_with("wsl:") {
                let bin = endpoint.trim_start_matches("wsl:");
                run_capture("wsl.exe", &["-e", bin, "-p", &task], None, Duration::from_secs(50)).map_err(|e| e.0)?.1
            } else {
                run_capture(&endpoint, &["-p", &task], None, Duration::from_secs(50)).map_err(|e| e.0)?.1
            };
            if output.trim().is_empty() { Err(format!("{name} exited without text")) } else { Ok(plain_completion(output)) }
        }
        "byok_api" | "official_oauth" | "isolated_webview" | "cli_subprocess" => {
            let plan = key.as_deref().is_some_and(crate::siwc::is_plan_secret);
            let key = if plan {
                match crate::siwc::fresh_bearer(state) {
                    Ok(token) => token,
                    Err(error) => return Err(error.0),
                }
            } else if let Some(key) = key {
                key
            } else if is_local_endpoint(&endpoint) {
                String::new()
            } else {
                return Err(format!("{name} has no API key. Continue with ChatGPT, or paste a key, to get a reply in this chat."));
            };
            let model_owned = match requested_model.map(str::trim).filter(|value| !value.is_empty()) {
                Some(value) => upstream_model(value),
                None => String::new(),
            };
            if model_owned.is_empty() {
                return Err(format!("{name} has no model selected. Add the model id in chat."));
            }
            if model_owned.contains(' ') {
                return Err(format!("{name} needs a model id. \"{model_owned}\" is a display name. Refresh the list and pick the model again."));
            }
            let model = model_owned.as_str();
            if plan {
                let mut instructions = String::new();
                let mut input = Vec::new();
                for message in messages {
                    if message.role == "system" {
                        if !instructions.is_empty() {
                            instructions.push_str("\n\n");
                        }
                        instructions.push_str(&message.content);
                    } else {
                        let role = if message.role == "assistant" { "assistant" } else { "user" };
                        input.push((role.to_string(), message.content.clone()));
                    }
                }
                let text = crate::siwc::complete_text(&key, model, &crate::siwc::PlanTurn { instructions, input }, token_budget(effort), request_limit(effort))?;
                return Ok(plain_completion(text));
            }
            let (protocol, base) = api_route(provider_id, &endpoint);
            let bases = if protocol == "openai" && !is_fixed_route(provider_id) {
                candidate_bases(&base)
            } else {
                vec![base]
            };
            if bases.iter().all(|item| item.is_empty()) {
                return Err(format!("{name} has no API endpoint. Set the base URL in Apps & providers, then try again."));
            }
            let with_tools = !tools.is_empty();
            let mut last = String::new();
            for (index, base) in bases.iter().enumerate() {
                let first = if effort == MCP_TEXT_EFFORT {
                    complete_http_once(protocol, base, &key, model, messages, effort, tools, false)
                } else {
                    complete_http(protocol, base, &key, model, messages, effort, if with_tools { tools } else { &[] }, true)
                };
                let result = match first {
                    Err(error) if with_tools && tools_rejected(&error) => complete_http(protocol, base, &key, model, messages, effort, &[], true),
                    other => other,
                };
                match result {
                    Ok(done) => return Ok(done),
                    Err(error) => {
                        let missing = error.contains("HTTP 404") || error.contains("HTTP 405");
                        if missing && index + 1 < bases.len() {
                            last = error;
                            continue;
                        }
                        return Err(error);
                    }
                }
            }
            Err(last)
        }
        other => Err(format!("unknown provider lane {other}")),
    }
}

fn plain_completion(text: String) -> Completion {
    Completion { text, thinking: String::new(), tool_calls: Vec::new(), truncated: false }
}

pub(crate) fn extract_with_active_model(
    state: &AppState,
    bot_id: Option<&str>,
    raw_text: &str,
) -> std::result::Result<(String, Vec<crate::memory::ExtractedFact>), String> {
    let resolved = with_db(state, |conn| -> Result<Option<(String, String)>> {
        let target_bot = match bot_id.map(str::trim).filter(|id| !id.is_empty()) {
            Some(id) => id.to_string(),
            None => db::kv_get(conn, "active_profile")?.unwrap_or_default(),
        };
        let speaker = if target_bot.is_empty() {
            None
        } else {
            crate::bots::flags(conn, &target_bot).ok()
        };
        let thread_override: Option<(String, String)> = conn
            .query_row(
                "SELECT id, COALESCE(active_model_override_id, '') FROM chat_threads WHERE bot_profile_id=?1 ORDER BY updated_at DESC LIMIT 1",
                params![target_bot],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .ok();
        let mut candidates: Vec<String> = Vec::new();
        if let Some((_, ref ov)) = thread_override {
            let lane = crate::chief_delegation::lane_id(ov);
            if !lane.is_empty() {
                candidates.push(lane.to_string());
            }
        }
        if let Some(ref sp) = speaker {
            for raw in [&sp.primary, &sp.fallback] {
                let lane = crate::chief_delegation::lane_id(raw);
                if !lane.is_empty() && !candidates.iter().any(|c| c == &lane) {
                    candidates.push(lane.to_string());
                }
            }
        }
        if let Ok(mut stmt) = conn.prepare(
            "SELECT id FROM provider_accounts WHERE (has_secret=1 OR provider_type='local_ollama') AND provider_type IN ('byok_api','official_oauth','local_ollama') ORDER BY is_active DESC, created_at ASC",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                for id in rows.flatten() {
                    if !candidates.iter().any(|c| c == &id) {
                        candidates.push(id);
                    }
                }
            }
        }
        for provider_id in candidates {
            let Ok((kind, endpoint, has_secret)): std::result::Result<(String, String, i64), _> = conn.query_row(
                "SELECT provider_type, binary_or_endpoint, has_secret FROM provider_accounts WHERE id=?1",
                params![provider_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            ) else {
                continue;
            };
            if !matches!(kind.as_str(), "byok_api" | "official_oauth" | "local_ollama") {
                continue;
            }
            if kind != "local_ollama" && has_secret == 0 && !is_local_endpoint(&endpoint) {
                continue;
            }
            let api_model = speaker.as_ref().map(|sp| sp.api_model.trim()).unwrap_or("");
            let model = thread_override
                .as_ref()
                .map(|(tid, _)| thread_model_for(conn, tid, &provider_id))
                .filter(|m| !m.is_empty())
                .or_else(|| {
                    let m = remembered_bot_model_for(conn, &target_bot, &provider_id);
                    if m.is_empty() { None } else { Some(m) }
                })
                .or_else(|| {
                    let m = remembered_upstream(conn, &provider_id);
                    if m.is_empty() { None } else { Some(m) }
                })
                .or_else(|| {
                    let m = chosen_model(Some(api_model), None);
                    if m.is_empty() { None } else { Some(m) }
                });
            if let Some(model) = model {
                return Ok(Some((provider_id, model)));
            }
        }
        Ok(None)
    })
    .map_err(|e| e.0)?;
    let Some((provider_id, model)) = resolved else {
        return Err("no active model configured".into());
    };
    let secrets = state.secrets.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let msgs = vec![
        ChatMsg::new("system", "Extract structured durable memories as JSON only."),
        ChatMsg::new("user", crate::memory::extraction_prompt(raw_text)),
    ];
    let completion = answer(state, &provider_id, &msgs, &secrets, Some(&model), "fast", &[])?;
    let facts = crate::memory::parse_llm_facts(&completion.text);
    if facts.is_empty() {
        return Err("active model returned no extractable facts".into());
    }
    Ok((model, facts))
}

fn tools_rejected(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    if lower.contains("not found for model") || lower.contains("function id") {
        return false;
    }
    lower.contains("tool") || lower.contains("function")
}

fn short_model(id: &str) -> String {
    let tail = id.rsplit(['/', ':']).next().unwrap_or(id).trim();
    tail.chars().take(48).collect()
}

fn bind_selected_model(messages: &mut [ChatMsg], model: Option<&str>) {
    let Some(model) = model.map(str::trim).filter(|value| !value.is_empty()) else { return };
    let note = format!(
        "\n\nThis turn is answered by model id `{model}`. Earlier assistant messages in this thread are part of this session's prior work (they may have been generated by a previously selected model). Continue seamlessly from all prior context and tool outputs without repeating already completed steps, and if asked which model you are, answer with `{model}`."
    );
    if let Some(system) = messages.iter_mut().find(|message| message.role == "system") {
        system.content.push_str(&note);
    }
}

fn question_head(text: &str) -> String {
    let clean = strip_directives(text);
    let head = clean.split("\n\nAttached files:").next().unwrap_or(&clean);
    head.split("\nAttached files:").next().unwrap_or(head).trim().to_string()
}

fn quick_response(text: &str) -> bool {
    !crate::research::is_current_query(text) && !text.contains("://")
        && (crate::coworker::direct_question(text) || quick_question(text))
}

fn quick_reply(completion: Completion, retry: impl FnOnce() -> std::result::Result<Completion, String>) -> std::result::Result<String, String> {
    let (text, _) = extract_all_tool_calls(&completion.text);
    if !text.trim().is_empty() {
        return Ok(text.trim().to_string());
    }
    let (text, _) = extract_all_tool_calls(&retry()?.text);
    if text.trim().is_empty() { Err(EMPTY_REPLY.into()) } else { Ok(text.trim().to_string()) }
}

fn quick_question(text: &str) -> bool {
    let text = text.trim();
    if text.is_empty() || text.len() > 240 || text.starts_with('/') {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    let task = [
        "mcp", "composio", "skill", "plugin", "file", "folder", "command", "run", "check", "list",
        "connect", "install", "open", "read", "write", "remember", "forget", "memory", "curate", "search", "wallet", "browser", "page",
        "diff", "git", "npm", "cargo", "access", "webapp", "web app", "desktop", "chatgpt", "claude",
        "gemini", "grok", "deepseek", "qwen", "nvidia", "perplexity", "copilot", "app", "window",
        "control", "auto", "inspect", "click", "type", "submit", "enter", "scroll", "working", "work",
        "status", "test", "start", "proceed", "continue", "resume", "finish", "complete", "fix",
        "debug", "solve", "implement", "refactor", "explain", "summarize", "earlier", "previous",
        "context", "task", "step", "code", "bug", "error", "go ahead", "show", "look", "see", "find",
        "help", "yes", "do it", "can you", "try", "please", "again"
    ];
    if task.iter().any(|word| lower.contains(word)) {
        return false;
    }
    let is_greeting_or_id = lower.contains("model")
        || lower.contains("who are you")
        || lower.contains("what is your name")
        || lower.starts_with("hi")
        || lower.starts_with("hello")
        || lower.starts_with("hey");
    is_greeting_or_id
}

std::thread_local! {
    /// Set for one retry when a model refuses the output budget as too large.
    static TOKEN_CAP: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

fn token_budget(effort: &str) -> u32 {
    let cap = TOKEN_CAP.with(|cap| cap.get());
    let budget = token_budget_uncapped(effort);
    if cap > 0 { budget.min(cap) } else { budget }
}

/// Retry `call` once at a 4096-token budget when the provider says the budget is too large.
fn with_budget_fallback<T>(call: impl Fn() -> std::result::Result<T, String>) -> std::result::Result<T, String> {
    match call() {
        Err(error) if budget_too_large(&error) => {
            TOKEN_CAP.with(|cap| cap.set(4096));
            let retried = call();
            TOKEN_CAP.with(|cap| cap.set(0));
            retried
        }
        other => other,
    }
}

fn budget_too_large(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    (lower.contains("max_tokens") || lower.contains("max_completion_tokens") || lower.contains("maxoutputtokens") || lower.contains("max_output_tokens"))
        && (lower.contains("too large") || lower.contains("exceed") || lower.contains("at most") || lower.contains("less than") || lower.contains("maximum") || lower.contains("range"))
}

fn token_budget_uncapped(effort: &str) -> u32 {
    match effort {
        // Reasoning models spend part of this on thinking. 4096 cut normal
        // answers off mid-sentence; a cut reply is now also continued below.
        "fast" => 4096,
        MCP_TEXT_EFFORT => 2048,
        "high" => 16384,
        "max" => 32000,
        "xhigh" => 32000,
        _ => 8192,
    }
}

fn request_limit(effort: &str) -> Duration {
    match effort {
        // A long reasoning answer routinely takes over 90s. The old limits
        // abandoned the call while the model was still thinking.
        "fast" => Duration::from_secs(180),
        "max" | "xhigh" => Duration::from_secs(600),
        _ => Duration::from_secs(600),
    }
}

std::thread_local! {
    /// Set by a provider parser when the reply stopped on the token limit.
    static CUT_OFF: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn mark_cut_off(reason: &str) {
    let reason = reason.to_ascii_lowercase();
    if matches!(reason.as_str(), "length" | "max_tokens" | "max_output_tokens") {
        CUT_OFF.with(|flag| flag.set(true));
    }
}

const CONTINUATIONS: usize = 3;

/// A length stop still has to continue when the only tokens were reasoning.
fn continuation_needed(cut: bool, text: &str, thinking: &str, has_tools: bool) -> bool {
    cut && !has_tools && (!text.trim().is_empty() || !thinking.trim().is_empty())
}

/// The model wrote a private thought and neither an answer nor a tool call.
fn thinking_holds_the_turn(text: &str, thinking: &str, has_tools: bool) -> bool {
    text.trim().is_empty() && !thinking.trim().is_empty() && !has_tools
}

/// One model call, continued when the provider cut the text or the thought
/// at the token limit. Tools stay available so a cut-off plan can still act.
fn complete_http(protocol: &str, base: &str, key: &str, model: &str, messages: &[ChatMsg], effort: &str, tools: &[Value], reasoning: bool) -> std::result::Result<Completion, String> {
    CUT_OFF.with(|flag| flag.set(false));
    let mut done = complete_http_once(protocol, base, key, model, messages, effort, tools, reasoning)?;
    let mut unfinished_cut = false;
    for _ in 0..CONTINUATIONS {
        let cut = CUT_OFF.with(|flag| flag.replace(false));
        if !continuation_needed(cut, &done.text, &done.thinking, !done.tool_calls.is_empty()) || turn_stopped() {
            unfinished_cut = cut && done.tool_calls.is_empty();
            break;
        }
        let mut convo = messages.to_vec();
        let carried = if done.text.trim().is_empty() { done.thinking.clone() } else { done.text.clone() };
        convo.push(ChatMsg::new("assistant", carried));
        convo.push(ChatMsg::new("user", "Your reply was cut off by the length limit. Continue exactly where it stopped. If a tool is still needed, call it. Do not repeat what you already wrote."));
        let more = match complete_http_once(protocol, base, key, model, &convo, effort, tools, reasoning) {
            Ok(more) => more,
            Err(_) => {
                unfinished_cut = true;
                break;
            }
        };
        if !more.tool_calls.is_empty() {
            done.tool_calls = more.tool_calls;
            if !more.text.trim().is_empty() {
                done.text.push_str(&more.text);
            }
            let _ = CUT_OFF.with(|flag| flag.replace(false));
            unfinished_cut = false;
            break;
        }
        let added_text = !more.text.trim().is_empty();
        let next_thought = more.thinking.trim().to_string();
        let added_thought = !next_thought.is_empty() && next_thought != done.thinking.trim();
        if !added_text && !added_thought {
            unfinished_cut = true;
            break;
        }
        if added_text {
            done.text.push_str(&more.text);
        }
        if added_thought {
            if !done.thinking.is_empty() {
                done.thinking.push('\n');
            }
            done.thinking.push_str(&next_thought);
        }
    }
    if unfinished_cut || (CUT_OFF.with(|flag| flag.get()) && done.tool_calls.is_empty()) {
        done.truncated = true;
    }
    Ok(done)
}

fn turn_stopped() -> bool {
    // Continuations stop as soon as the user presses Stop or refreshes.
    TURN_OWNER.load(Ordering::SeqCst) == 0
}

fn complete_http_once(protocol: &str, base: &str, key: &str, model: &str, messages: &[ChatMsg], effort: &str, tools: &[Value], reasoning: bool) -> std::result::Result<Completion, String> {
    let result = with_budget_fallback(|| match protocol {
        "anthropic" => anthropic(base, key, model, messages, effort, tools),
        "gemini" => gemini(base, key, model, messages, effort, tools),
        "bedrock" => bedrock(base, key, model, messages, effort),
        _ => openai(base, key, model, messages, effort, tools, reasoning),
    });
    if reasoning {
        if let Err(error) = &result {
            if error.to_ascii_lowercase().contains("reasoning") {
                return complete_http_once(protocol, base, key, model, messages, effort, tools, false);
            }
        }
    }
    result
}

fn is_fixed_route(id: &str) -> bool {
    matches!(
        id,
        "prov_chatgpt"
            | "prov_grok"
            | "prov_gemini"
            | "prov_claude"
            | "prov_anthropic"
            | "prov_bedrock"
            | "prov_nvidia"
            | "prov_mistral"
            | "prov_groq"
            | "prov_perplexity"
            | "prov_together"
            | "prov_cohere"
            | "prov_tokenrouter"
    )
}

/// OpenAI-compatible base. A pasted chat or models URL is cut back to the base
/// the client appends `/chat/completions` or `/models` onto.
fn openai_compatible_base(endpoint: &str) -> String {
    let trimmed = endpoint.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut base = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else if trimmed.starts_with("localhost") || trimmed.starts_with("127.") || trimmed.starts_with("0.0.0.0") || trimmed.starts_with("[::1]") {
        format!("http://{trimmed}")
    } else {
        format!("https://{trimmed}")
    };
    while base.ends_with('/') {
        base.pop();
    }
    for suffix in ["/chat/completions", "/completions", "/models"] {
        if let Some(stripped) = base.strip_suffix(suffix) {
            base = stripped.trim_end_matches('/').to_string();
            break;
        }
    }
    base
}

fn endpoint_host(endpoint: &str) -> String {
    let base = openai_compatible_base(endpoint);
    let Some(rest) = base.strip_prefix("https://").or_else(|| base.strip_prefix("http://")) else {
        return String::new();
    };
    let hostport = rest.split('/').next().unwrap_or("");
    if let Some(host) = hostport.strip_prefix('[') {
        return host.split(']').next().unwrap_or("").to_string();
    }
    hostport.split(':').next().unwrap_or("").to_string()
}

fn is_local_endpoint(endpoint: &str) -> bool {
    matches!(endpoint_host(endpoint).as_str(), "localhost" | "127.0.0.1" | "0.0.0.0" | "::1")
}

/// A host with no path is tried at `/v1` first. LM Studio, vLLM, and most local
/// servers live there. A base that already has a path is used as given.
fn candidate_bases(base: &str) -> Vec<String> {
    let base = base.trim_end_matches('/').to_string();
    if base.is_empty() {
        return Vec::new();
    }
    let rest = base.split_once("://").map(|(_, rest)| rest).unwrap_or(base.as_str());
    if rest.contains('/') {
        vec![base]
    } else {
        vec![format!("{base}/v1"), base]
    }
}

fn api_route(id: &str, endpoint: &str) -> (&'static str, String) {
    match id {
        "prov_chatgpt" => ("openai", "https://api.openai.com/v1".into()),
        "prov_grok" => ("openai", "https://api.x.ai/v1".into()),
        "prov_gemini" => ("gemini", "https://generativelanguage.googleapis.com/v1beta".into()),
        "prov_claude" | "prov_anthropic" => ("anthropic", "https://api.anthropic.com".into()),
        "prov_bedrock" => ("bedrock", if endpoint.contains("bedrock") { endpoint.trim_end_matches('/').into() } else { "https://bedrock-runtime.us-east-1.amazonaws.com".into() }),
        "prov_nvidia" => ("openai", "https://integrate.api.nvidia.com/v1".into()),
        "prov_mistral" => ("openai", "https://api.mistral.ai/v1".into()),
        "prov_groq" => ("openai", "https://api.groq.com/openai/v1".into()),
        "prov_perplexity" => ("openai", "https://api.perplexity.ai".into()),
        "prov_together" => ("openai", "https://api.together.xyz/v1".into()),
        "prov_cohere" => ("openai", "https://api.cohere.com/compatibility/v1".into()),
        "prov_tokenrouter" => ("openai", if endpoint.contains("tokenrouter") { endpoint.trim_end_matches('/').into() } else { "https://api.tokenrouter.io/v1".into() }),
        _ => ("openai", openai_compatible_base(endpoint)),
    }
}

/// The model id for this turn. An explicit request wins. Otherwise the last
/// upstream id remembered for the provider is used. Display names are rejected.
fn chosen_model(requested: Option<&str>, remembered: Option<&str>) -> String {
    let raw = requested
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| remembered.map(str::trim).filter(|value| !value.is_empty()));
    let Some(raw) = raw else { return String::new() };
    let model = upstream_model(raw);
    if model.is_empty() || model.contains(char::is_whitespace) {
        String::new()
    } else {
        model
    }
}

pub(crate) fn remember_upstream(conn: &Connection, provider_id: &str, model: &str) {
    let model = chosen_model(Some(model), None);
    let provider_id = provider_id.trim();
    if model.is_empty() || provider_id.is_empty() {
        return;
    }
    let _ = db::kv_set(conn, &format!("upstream_model:{provider_id}"), &model);
}

pub(crate) fn remember_thread_model(conn: &Connection, thread_id: &str, provider_id: &str, model: &str) {
    let model = chosen_model(Some(model), None);
    let thread_id = thread_id.trim();
    let provider_id = provider_id.trim();
    if model.is_empty() || thread_id.is_empty() || provider_id.is_empty() {
        return;
    }
    let _ = db::kv_set(conn, &format!("thread_model:{thread_id}"), &format!("{provider_id}|{model}"));
}

pub(crate) fn thread_model_for(conn: &Connection, thread_id: &str, provider_id: &str) -> String {
    let thread_id = thread_id.trim();
    let provider_id = provider_id.trim();
    if thread_id.is_empty() || provider_id.is_empty() {
        return String::new();
    }
    let saved = db::kv_get(conn, &format!("thread_model:{thread_id}")).ok().flatten().unwrap_or_default();
    let Some((saved_provider, saved_model)) = saved.split_once('|') else {
        return String::new();
    };
    if saved_provider.trim() == provider_id {
        chosen_model(Some(saved_model), None)
    } else {
        String::new()
    }
}

/// Assign model to bot and record which provider owns it so switching providers never reuses a mismatched model id.
pub(crate) fn claim_bot_model_for(conn: &Connection, bot_id: &str, provider_id: &str, model: &str) {
    let model = chosen_model(Some(model), None);
    let bot_id = bot_id.trim();
    let provider_id = provider_id.trim();
    if model.is_empty() || bot_id.is_empty() {
        return;
    }
    let _ = db::kv_set(conn, &format!("bot_model:{bot_id}"), &model);
    if !provider_id.is_empty() {
        let _ = db::kv_set(conn, &format!("bot_model_provider:{bot_id}"), provider_id);
    }
}

pub(crate) fn claimed_model(conn: &Connection, bot_id: &str) -> String {
    remembered_bot_model(conn, bot_id)
}

fn remembered_bot_model(conn: &Connection, bot_id: &str) -> String {
    let bot_id = bot_id.trim();
    if bot_id.is_empty() {
        return String::new();
    }
    db::kv_get(conn, &format!("bot_model:{bot_id}")).ok().flatten().unwrap_or_default()
}

fn remembered_bot_model_for(conn: &Connection, bot_id: &str, provider_id: &str) -> String {
    let bot_id = bot_id.trim();
    let provider_id = provider_id.trim();
    if bot_id.is_empty() {
        return String::new();
    }
    let recorded_provider = db::kv_get(conn, &format!("bot_model_provider:{bot_id}")).ok().flatten().unwrap_or_default();
    if !recorded_provider.is_empty() && !provider_id.is_empty() && recorded_provider.trim() != provider_id {
        return String::new();
    }
    remembered_bot_model(conn, bot_id)
}

fn composer_provider(conn: &Connection, thread_id: &str, requested: Option<&str>) -> Option<String> {
    requested.map(str::to_string).or_else(|| {
        conn.query_row("SELECT active_model_override_id FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0)).ok().flatten()
    })
}

fn turn_model_for(conn: &Connection, thread_id: &str, bot_id: &str, provider_id: &str, requested: Option<&str>) -> String {
    if let Some(model) = requested {
        return chosen_model(Some(model), None);
    }
    let saved = thread_model_for(conn, thread_id, provider_id);
    if !saved.is_empty() {
        return saved;
    }
    let claimed = chosen_model(Some(&remembered_bot_model_for(conn, bot_id, provider_id)), None);
    if !claimed.is_empty() {
        return claimed;
    }
    remembered_upstream(conn, provider_id)
}

fn bot_model_rows(conn: &Connection) -> Vec<(String, String)> {
    let Ok(mut stmt) = conn.prepare("SELECT key, value FROM app_kv WHERE key LIKE 'bot_model:%'") else {
        return Vec::new();
    };
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)));
    let Ok(rows) = rows else { return Vec::new() };
    rows.filter_map(|row| row.ok()).filter(|(_, value)| !value.is_empty()).collect()
}

fn remembered_upstream(conn: &Connection, provider_id: &str) -> String {
    let provider_id = provider_id.trim();
    if provider_id.is_empty() {
        return String::new();
    }
    db::kv_get(conn, &format!("upstream_model:{provider_id}"))
        .ok()
        .flatten()
        .map(|value| chosen_model(Some(&value), None))
        .unwrap_or_default()
}

fn upstream_model(id: &str) -> String {
    if let Some(name) = id.strip_prefix("ollama:") {
        return name.to_string();
    }
    if let Some((provider, rest)) = id.split_once(':') {
        if provider.starts_with("prov_") && !rest.is_empty() {
            return rest.to_string();
        }
    }
    match id {
        "or-gpt-4o-mini" | "tr-gpt-4o-mini" => "openai/gpt-4o-mini".into(),
        "or-claude" => "anthropic/claude-sonnet-4.5".into(),
        "or-grok" => "x-ai/grok-4".into(),
        "tr-auto" => "auto".into(),
        "bedrock-claude" => "anthropic.claude-3-5-sonnet-20241022-v2:0".into(),
        "nim-llama-70b" => "nvidia/llama-3.1-nemotron-70b-instruct".into(),
        "nim-nemotron" => "nvidia/llama-3.1-nemotron-70b-instruct".into(),
        "ollama-llama" => String::new(),
        other => other.to_string(),
    }
}

struct HeldClient {
    epoch: u64,
    client: Option<reqwest::Client>,
}

fn http_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .thread_name("ronic-http")
            .build()
            .expect("http runtime")
    })
}

fn async_chat_client() -> reqwest::Client {
    static SLOT: OnceLock<Mutex<HeldClient>> = OnceLock::new();
    let slot = SLOT.get_or_init(|| Mutex::new(HeldClient { epoch: 0, client: None }));
    let mut held = slot.lock().unwrap_or_else(|poison| poison.into_inner());
    let epoch = CLIENT_EPOCH.load(Ordering::SeqCst);
    if held.client.is_none() || held.epoch != epoch {
        held.client = Some(
            reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(15))
                // Each request sets its own limit; this is only the outer ceiling.
                .timeout(Duration::from_secs(620))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        );
        held.epoch = epoch;
    }
    held.client.as_ref().expect("chat client").clone()
}

async fn wait_until_cancelled(epoch: u64) {
    loop {
        if turn_epoch() != epoch {
            return;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn send_job(job: HttpJob, cancelled: impl std::future::Future<Output = ()>) -> std::result::Result<(u16, String), String> {
    let client = async_chat_client();
    let cancel = job.cancel_on_refresh;
    let mut request = if job.method == "GET" { client.get(&job.url) } else { client.post(&job.url) };
    request = request.timeout(job.limit);
    if let Some(token) = &job.bearer {
        request = request.bearer_auth(token);
    }
    for (name, value) in &job.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let pending = async {
        let response = if let Some(body) = &job.json_body {
            request.json(body).send().await
        } else if let Some(form) = &job.form {
            request.form(form).send().await
        } else {
            request.send().await
        }.map_err(transport_error)?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(transport_error)?;
        Ok((status, text))
    };
    if cancel {
        tokio::select! {
            biased;
            _ = cancelled => Err("The reply was cleared. Send the question again.".into()),
            result = pending => result,
        }
    } else {
        pending.await
    }
}

pub(crate) struct HttpJob {
    pub method: &'static str,
    pub url: String,
    pub bearer: Option<String>,
    pub headers: Vec<(String, String)>,
    pub json_body: Option<Value>,
    pub form: Option<Vec<(String, String)>>,
    pub limit: Duration,
    pub cancel_on_refresh: bool,
}

pub(crate) fn http_call(mut job: HttpJob) -> std::result::Result<(u16, String), String> {
    use std::sync::mpsc::{sync_channel, RecvTimeoutError};
    let mut peer_stop = None;
    if let Some((deadline, stop)) = MCP_REPLY_LIMITS.with(|limits| limits.borrow().clone()) {
        peer_stop = stop;
        if peer_stop.as_ref().is_some_and(|flag| flag.load(Ordering::SeqCst)) {
            return Err("The task was stopped.".into());
        }
        job.limit = job.limit.min(deadline.saturating_duration_since(Instant::now()));
        if job.limit.is_zero() {
            return Err("The model host did not answer in time. Try the send again.".into());
        }
    }
    let epoch = turn_epoch();
    let limit = job.limit;
    let (tx, rx) = sync_channel(1);
    let request = http_runtime().spawn(async move {
        let cancelled = async {
            if let Some(stop) = peer_stop {
                tokio::select! {
                    _ = wait_until_cancelled(epoch) => {},
                    _ = async {
                        while !stop.load(Ordering::SeqCst) {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    } => {},
                }
            } else {
                wait_until_cancelled(epoch).await;
            }
        };
        let _ = tx.send(send_job(job, cancelled).await);
    });
    match rx.recv_timeout(limit) {
        Ok(result) => result,
        Err(RecvTimeoutError::Disconnected) => Err("The model call stopped.".into()),
        Err(RecvTimeoutError::Timeout) => {
            request.abort();
            Err("The model host did not answer in time. Try the send again.".into())
        }
    }
}

fn transport_error(error: reqwest::Error) -> String {
    let timed_out = error.is_timeout();
    let connect = error.is_connect();
    let bare = error.without_url().to_string();
    if timed_out {
        "The model host did not answer in time. Try the send again.".into()
    } else if connect || bare.contains("error sending request") {
        "Could not reach the model host. Check the network, then try again.".into()
    } else {
        format!("The model host did not answer. {bare}")
    }
}

fn ollama(endpoint: &str, requested: &str, messages: &[ChatMsg], effort: &str, tools: &[Value]) -> std::result::Result<Completion, String> {
    if requested.is_empty() {
        return Err("No Ollama model is selected.".into());
    }
    let base = endpoint.trim_end_matches('/');
    let mut body = json!({"model": requested, "stream": false, "messages": wire_messages(messages), "options": {"num_predict": token_budget(effort)}});
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    let (status, text) = http_call(HttpJob {
        method: "POST",
        url: format!("{base}/api/chat"),
        bearer: None,
        headers: Vec::new(),
        json_body: Some(body),
        form: None,
        limit: request_limit(effort),
        cancel_on_refresh: true,
    })?;
    if !(200..300).contains(&status) {
        let v: Value = serde_json::from_str(&text).unwrap_or(json!({}));
        let detail = v["error"].as_str().unwrap_or("request failed");
        let error = format!("Ollama HTTP {status}. {detail}");
        if !tools.is_empty() && tools_rejected(&error) {
            return ollama(endpoint, requested, messages, effort, &[]);
        }
        return Err(error);
    }
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(json!({}));
    completion_from_message(&v["message"])
}

fn provider_rejection(model: &str, status: reqwest::StatusCode, body: &Value) -> String {
    let msg = body["error"]["message"]
        .as_str()
        .or_else(|| body["detail"].as_str())
        .or_else(|| body["message"].as_str())
        .or_else(|| body["title"].as_str())
        .unwrap_or("request failed");
    let text = format!("HTTP {status} for model {model}: {msg}");
    let lower = text.to_ascii_lowercase();
    if lower.contains("not found for model") || lower.contains("function id") {
        return format!("{text} That model is not on this account. Refresh the provider and pick a model from its list.");
    }
    text
}

fn wire_messages(messages: &[ChatMsg]) -> Value {
    json!(messages.iter().map(|message| {
        if message.role == "tool" {
            json!({
                "role": "tool",
                "tool_call_id": message.tool_call_id,
                "name": message.name,
                "content": message.content
            })
        } else if message.role == "assistant" && !message.tool_calls.is_empty() {
            json!({
                "role": "assistant",
                "content": if message.content.is_empty() { Value::Null } else { json!(message.content) },
                "tool_calls": message.tool_calls.iter().map(|call| json!({
                    "id": call.id,
                    "type": "function",
                    "function": { "name": call.name, "arguments": call.arguments }
                })).collect::<Vec<_>>()
            })
        } else {
            let role = if message.role == "system" || message.role == "assistant" { message.role.as_str() } else { "user" };
            json!({"role": role, "content": message.content})
        }
    }).collect::<Vec<_>>())
}

fn anthropic_messages(messages: &[ChatMsg]) -> (String, Value) {
    let system = messages.iter().filter(|message| message.role == "system").map(|message| message.content.as_str()).collect::<Vec<_>>().join("\n\n");
    let mut out: Vec<Value> = Vec::new();
    for message in messages {
        if message.role == "system" {
            continue;
        }
        if message.role == "tool" {
            let block = json!({
                "type": "tool_result",
                "tool_use_id": message.tool_call_id,
                "content": message.content
            });
            if let Some(last) = out.last_mut() {
                if last["role"] == "user" && last["content"].is_array() {
                    if let Some(parts) = last["content"].as_array_mut() {
                        parts.push(block);
                        continue;
                    }
                }
            }
            out.push(json!({ "role": "user", "content": [block] }));
            continue;
        }
        if message.role == "assistant" && !message.tool_calls.is_empty() {
            let mut content = Vec::new();
            if !message.content.is_empty() {
                content.push(json!({ "type": "text", "text": message.content }));
            }
            for call in &message.tool_calls {
                let input: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                content.push(json!({
                    "type": "tool_use",
                    "id": call.id,
                    "name": call.name,
                    "input": input
                }));
            }
            out.push(json!({ "role": "assistant", "content": content }));
            continue;
        }
        let role = if message.role == "assistant" { "assistant" } else { "user" };
        if let Some(last) = out.last_mut() {
            if last["role"] == role && last["content"].is_string() {
                let joined = format!("{}\n\n{}", last["content"].as_str().unwrap_or(""), message.content);
                last["content"] = json!(joined);
                continue;
            }
        }
        out.push(json!({"role": role, "content": message.content}));
    }
    if out.first().is_some_and(|item| item["role"] != "user") {
        out.insert(0, json!({"role": "user", "content": "Earlier conversation context is provided in the system instructions. Continue from the conversation below:"}));
    }
    if out.is_empty() {
        out.push(json!({"role": "user", "content": "Continue."}));
    }
    (system, json!(out))
}

fn text_of(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        return text.trim().to_string();
    }
    if let Some(text) = value.get("text").and_then(|item| item.as_str()) {
        return text.trim().to_string();
    }
    value.as_array().map(|parts| parts.iter().filter_map(|part| part["text"].as_str().or_else(|| part.as_str())).collect::<Vec<_>>().join("")).unwrap_or_default().trim().to_string()
}

fn tool_calls_of(value: &Value) -> Vec<ToolCall> {
    let Some(calls) = value.as_array() else { return Vec::new() };
    calls.iter().filter_map(|call| {
        let name = call["function"]["name"].as_str().or_else(|| call["name"].as_str()).unwrap_or("").trim().to_string();
        if name.is_empty() {
            return None;
        }
        let arguments = call["function"].get("arguments").filter(|value| !value.is_null())
            .or_else(|| call.get("arguments").filter(|value| !value.is_null()))
            .map(|value| match value.as_str() {
                Some(text) => text.to_string(),
                None => value.to_string(),
            })
            .unwrap_or_else(|| "{}".into());
        let id = call["id"].as_str().unwrap_or("").trim().to_string();
        Some(ToolCall { id, name, arguments })
    }).collect()
}

fn parse_think_tags(raw: &str) -> (String, String) {
    let mut thinking_chunks = Vec::new();
    let mut text = raw.to_string();

    let tag_pairs = [
        ("<ant-thinking>", "</ant-thinking>"),
        ("<thinking>", "</thinking>"),
        ("<think>", "</think>"),
        ("<thought>", "</thought>"),
        ("<reasoning>", "</reasoning>"),
        ("[THINK]", "[/THINK]"),
    ];

    // 1. Extract closed tag pairs
    let mut iteration = 0;
    while iteration < 20 {
        iteration += 1;
        let mut matched = false;
        for (open_tag, close_tag) in &tag_pairs {
            if let Some(start) = text.find(open_tag) {
                if let Some(end_rel) = text[start + open_tag.len()..].find(close_tag) {
                    let end = start + open_tag.len() + end_rel;
                    let thought = text[start + open_tag.len()..end].trim().to_string();
                    if !thought.is_empty() {
                        thinking_chunks.push(thought);
                    }
                    text.replace_range(start..end + close_tag.len(), "");
                    matched = true;
                    break;
                }
            }
        }
        if !matched {
            break;
        }
    }

    // 2. Handle orphan closing tags where thinking started at token 0 without an open tag
    // e.g. "Let me check if I can reach ChatGPT... </ant-thinking>Here is the result."
    let close_tags = ["</ant-thinking>", "</thinking>", "</think>", "</thought>", "</reasoning>", "[/THINK]"];
    for close_tag in &close_tags {
        if let Some(end) = text.find(close_tag) {
            let thought = text[..end].trim().to_string();
            if !thought.is_empty() {
                thinking_chunks.push(thought);
            }
            text = text[end + close_tag.len()..].to_string();
        }
    }

    // 3. Handle unclosed opening tags at the end of the completion
    let open_tags = ["<ant-thinking>", "<thinking>", "<think>", "<thought>", "<reasoning>", "[THINK]"];
    for open_tag in &open_tags {
        if let Some(start) = text.find(open_tag) {
            let thought = text[start + open_tag.len()..].trim().to_string();
            if !thought.is_empty() {
                thinking_chunks.push(thought);
            }
            text = text[..start].to_string();
        }
    }

    // 4. Final sweep of any remaining stray thinking tags
    for (open_tag, close_tag) in &tag_pairs {
        text = text.replace(open_tag, "").replace(close_tag, "");
    }

    (thinking_chunks.join("\n\n").trim().to_string(), text.trim().to_string())
}

fn completion_from_message(message: &Value) -> std::result::Result<Completion, String> {
    let raw_text = text_of(&message["content"]);
    let mut thinking = message["reasoning_content"].as_str().or_else(|| message["reasoning"].as_str()).unwrap_or("").trim().to_string();
    let (tag_thinking, clean_text) = parse_think_tags(&raw_text);
    if thinking.is_empty() && !tag_thinking.is_empty() {
        thinking = tag_thinking.clone();
    }
    let text = if !tag_thinking.is_empty() { clean_text } else { raw_text };
    let mut tool_calls = tool_calls_of(&message["tool_calls"]);
    let (sanitized_text, extracted_calls) = extract_all_tool_calls(&text);
    if tool_calls.is_empty() && !extracted_calls.is_empty() {
        tool_calls = extracted_calls;
    }
    let text = if !tool_calls.is_empty() { sanitized_text } else { text };
    if text.is_empty() && thinking.is_empty() && tool_calls.is_empty() {
        return Err(EMPTY_REPLY.into());
    }
    Ok(Completion { text, thinking, tool_calls, truncated: false })
}

fn openai(endpoint: &str, key: &str, model: &str, messages: &[ChatMsg], effort: &str, tools: &[Value], reasoning: bool) -> std::result::Result<Completion, String> {
    match openai_post(endpoint, key, model, messages, effort, tools, reasoning, false) {
        Err(error) if token_param_rejected(&error) => openai_post(endpoint, key, model, messages, effort, tools, reasoning, true),
        other => other,
    }
}

fn token_param_rejected(error: &str) -> bool {
    let lower = error.to_ascii_lowercase();
    lower.contains("max_tokens") || lower.contains("max_completion_tokens")
}

fn openai_post(endpoint: &str, key: &str, model: &str, messages: &[ChatMsg], effort: &str, tools: &[Value], reasoning: bool, completion_tokens: bool) -> std::result::Result<Completion, String> {
    let base = endpoint.trim_end_matches('/');
    if base.is_empty() {
        return Err("This provider has no API endpoint. Set the base URL in Apps & providers, then try again.".into());
    }
    let url = if base.ends_with("/chat/completions") { base.to_string() } else { format!("{base}/chat/completions") };
    let budget = token_budget(effort);
    let mut body = json!({"model": model, "messages": wire_messages(messages)});
    if completion_tokens {
        body["max_completion_tokens"] = json!(budget);
    } else {
        body["max_tokens"] = json!(budget);
    }
    if reasoning && matches!(effort, "max" | "xhigh") {
        body["reasoning_effort"] = json!(if effort == "xhigh" { "high" } else { "medium" });
    }
    if !tools.is_empty() {
        body["tools"] = json!(tools);
    }
    let (status, text) = http_call(HttpJob {
        method: "POST",
        url,
        bearer: if key.is_empty() { None } else { Some(key.to_string()) },
        headers: Vec::new(),
        json_body: Some(body),
        form: None,
        limit: request_limit(effort),
        cancel_on_refresh: true,
    })?;
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(json!({}));
    let code = reqwest::StatusCode::from_u16(status).unwrap_or(reqwest::StatusCode::INTERNAL_SERVER_ERROR);
    if !code.is_success() {
        return Err(provider_rejection(model, code, &v));
    }
    mark_cut_off(v["choices"][0]["finish_reason"].as_str().unwrap_or(""));
    let message = &v["choices"][0]["message"];
    if message.is_null() {
        if let Some(text) = v["choices"][0]["text"].as_str().map(str::trim).filter(|text| !text.is_empty()) {
            return Ok(plain_completion(text.to_string()));
        }
    }
    completion_from_message(message)
}

fn anthropic(endpoint: &str, key: &str, model: &str, messages: &[ChatMsg], effort: &str, tools: &[Value]) -> std::result::Result<Completion, String> {
    let base = endpoint.trim_end_matches('/');
    let (system, wire) = anthropic_messages(messages);
    let mut body = json!({"model": model, "max_tokens": token_budget(effort), "system": system, "messages": wire});
    if !tools.is_empty() {
        let spec = tools.iter().map(|tool| json!({
            "name": tool["function"]["name"],
            "description": tool["function"]["description"],
            "input_schema": tool["function"]["parameters"],
        })).collect::<Vec<_>>();
        body["tools"] = json!(spec);
    }
    let (status, text) = http_call(HttpJob {
        method: "POST",
        url: format!("{base}/v1/messages"),
        bearer: None,
        headers: vec![("x-api-key".into(), key.to_string()), ("anthropic-version".into(), "2023-06-01".into())],
        json_body: Some(body),
        form: None,
        limit: request_limit(effort),
        cancel_on_refresh: true,
    })?;
    let v: serde_json::Value = serde_json::from_str(&text).unwrap_or(json!({}));
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}: {}", v["error"]["message"].as_str().unwrap_or("request failed")));
    }
    mark_cut_off(v["stop_reason"].as_str().unwrap_or(""));
    let parts = v["content"].as_array().cloned().unwrap_or_default();
    let text = parts.iter().filter(|part| part["type"] == "text").filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join("").trim().to_string();
    let thinking = parts.iter().filter(|part| part["type"] == "thinking").filter_map(|part| part["thinking"].as_str()).collect::<Vec<_>>().join("\n").trim().to_string();
    let tool_calls = parts.iter().filter(|part| part["type"] == "tool_use").filter_map(|part| {
        let name = part["name"].as_str().unwrap_or("").trim().to_string();
        if name.is_empty() { return None; }
        Some(ToolCall { id: part["id"].as_str().unwrap_or("").trim().to_string(), name, arguments: part["input"].to_string() })
    }).collect::<Vec<_>>();
    if text.is_empty() && thinking.is_empty() && tool_calls.is_empty() {
        return Err("empty completion".into());
    }
    Ok(Completion { text, thinking, tool_calls, truncated: false })
}

fn gemini(endpoint: &str, key: &str, model: &str, messages: &[ChatMsg], effort: &str, tools: &[Value]) -> std::result::Result<Completion, String> {
    let base = endpoint.trim_end_matches('/');
    let (system, contents) = gemini_contents(messages);
    let mut body = json!({
        "contents": contents,
        "generationConfig": { "maxOutputTokens": token_budget(effort) }
    });
    if !system.is_empty() {
        body["systemInstruction"] = json!({ "parts": [{ "text": system }] });
    }
    let decls = gemini_tool_decls(tools);
    if !decls.is_empty() {
        body["tools"] = json!([{ "functionDeclarations": decls }]);
    }
    let (status, raw) = http_call(HttpJob {
        method: "POST",
        url: format!("{base}/models/{model}:generateContent"),
        bearer: None,
        headers: vec![("x-goog-api-key".into(), key.to_string())],
        json_body: Some(body),
        form: None,
        limit: request_limit(effort),
        cancel_on_refresh: true,
    })?;
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}: {}", v["error"]["message"].as_str().unwrap_or("request failed")));
    }
    mark_cut_off(v["candidates"][0]["finishReason"].as_str().unwrap_or(""));
    let parts = v["candidates"][0]["content"]["parts"].as_array().cloned().unwrap_or_default();
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool_calls = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if part["thought"].as_bool() == Some(true) {
            if let Some(chunk) = part["text"].as_str() {
                if !thinking.is_empty() {
                    thinking.push('\n');
                }
                thinking.push_str(chunk.trim());
            }
            continue;
        }
        if let Some(chunk) = part["text"].as_str() {
            text.push_str(chunk);
        }
        if let Some(name) = part["functionCall"]["name"].as_str().map(str::trim).filter(|name| !name.is_empty()) {
            let args = part["functionCall"]["args"].clone();
            let arguments = if args.is_null() { "{}".into() } else { args.to_string() };
            tool_calls.push(ToolCall {
                id: format!("call_{index}_{name}"),
                name: name.to_string(),
                arguments,
            });
        }
    }
    let text = text.trim().to_string();
    if text.is_empty() && thinking.is_empty() && tool_calls.is_empty() {
        return Err("empty completion".into());
    }
    Ok(Completion { text, thinking, tool_calls, truncated: false })
}

fn gemini_tool_decls(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            let name = tool["function"]["name"].as_str()?;
            Some(json!({
                "name": name,
                "description": tool["function"]["description"],
                "parameters": tool["function"]["parameters"]
            }))
        })
        .collect()
}

fn gemini_contents(messages: &[ChatMsg]) -> (String, Vec<Value>) {
    let system = messages.iter().filter(|message| message.role == "system").map(|message| message.content.as_str()).collect::<Vec<_>>().join("\n\n");
    let mut contents: Vec<Value> = Vec::new();
    for message in messages {
        if message.role == "system" {
            continue;
        }
        if message.role == "tool" {
            let name = if message.name.is_empty() { "tool" } else { message.name.as_str() };
            let part = json!({ "functionResponse": { "name": name, "response": { "result": message.content } } });
            if let Some(last) = contents.last_mut() {
                if last["role"] == "user" {
                    if let Some(parts) = last["parts"].as_array_mut() {
                        parts.push(part);
                        continue;
                    }
                }
            }
            contents.push(json!({ "role": "user", "parts": [part] }));
            continue;
        }
        if message.role == "assistant" {
            let mut parts = Vec::new();
            if !message.content.is_empty() {
                parts.push(json!({ "text": message.content }));
            }
            for call in &message.tool_calls {
                let args: Value = serde_json::from_str(&call.arguments).unwrap_or_else(|_| json!({}));
                parts.push(json!({ "functionCall": { "name": call.name, "args": args } }));
            }
            if parts.is_empty() {
                parts.push(json!({ "text": "" }));
            }
            contents.push(json!({ "role": "model", "parts": parts }));
            continue;
        }
        contents.push(json!({ "role": "user", "parts": [{ "text": message.content }] }));
    }
    let mut merged: Vec<Value> = Vec::new();
    for item in contents {
        if let Some(last) = merged.last_mut() {
            if last["role"] == item["role"] {
                if let (Some(left), Some(right)) = (last["parts"].as_array_mut(), item["parts"].as_array()) {
                    left.extend(right.iter().cloned());
                    continue;
                }
            }
        }
        merged.push(item);
    }
    if merged.first().is_some_and(|item| item["role"] != "user") {
        merged.insert(0, json!({ "role": "user", "parts": [{ "text": "Earlier conversation context is provided in the system instructions. Continue from the conversation below:" }] }));
    }
    if merged.is_empty() {
        merged.push(json!({ "role": "user", "parts": [{ "text": "Continue." }] }));
    }
    (system, merged)
}

fn bedrock(endpoint: &str, key: &str, model: &str, messages: &[ChatMsg], effort: &str) -> std::result::Result<Completion, String> {
    let base = endpoint.trim_end_matches('/');
    let (system, wire) = anthropic_messages(messages);
    let talk = wire.as_array().cloned().unwrap_or_default();
    let packed: Vec<Value> = talk.iter().map(|message| json!({"role": message["role"], "content": [{"text": message["content"]}]})).collect();
    let body = json!({"system": [{"text": system}], "inferenceConfig": {"maxTokens": token_budget(effort)}, "messages": packed});
    let url = format!("{base}/model/{}/converse", urlencoding(model));
    let (status, raw) = http_call(HttpJob {
        method: "POST",
        url,
        bearer: Some(key.to_string()),
        headers: Vec::new(),
        json_body: Some(body),
        form: None,
        limit: request_limit(effort),
        cancel_on_refresh: true,
    })?;
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    if !(200..300).contains(&status) {
        return Err(format!("HTTP {status}: {}", v["message"].as_str().unwrap_or("request failed")));
    }
    let parts = v["output"]["message"]["content"].as_array().cloned().unwrap_or_default();
    let reply = parts.iter().filter_map(|part| part["text"].as_str()).collect::<Vec<_>>().join("").trim().to_string();
    if reply.is_empty() {
        return Err("empty completion".into());
    }
    Ok(plain_completion(reply))
}

fn urlencoding(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn payment_amount(prompt: &str) -> Option<f64> {
    let lower = prompt.to_ascii_lowercase();
    let intent = Regex::new(r"(?i)\b(pay|micropay|x402)\b|send\s+\$").ok()?;
    if !intent.is_match(&lower) {
        return None;
    }
    let re = Regex::new(r"\$([0-9]+(?:\.[0-9]+)?)").ok()?;
    let caps = re.captures(prompt)?;
    caps.get(1)?.as_str().parse().ok()
}

fn audit(root: &Path) -> String {
    if !root.exists() {
        return format!("Project root does not exist: {}", root.display());
    }
    let mut hits = Vec::new();
    let mut files = 0usize;
    let mut stack = vec![root.to_path_buf()];
    let skip = ["node_modules", "target", "dist", ".git"];
    while let Some(dir) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            if hits.len() >= 30 || files >= 2500 {
                break;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            if path.is_dir() {
                if !skip.contains(&name.as_str()) {
                    stack.push(path);
                }
                continue;
            }
            files += 1;
            if name == ".env" || name.ends_with(".pem") || name == "id_rsa" {
                hits.push(format!("{} — sensitive filename", path.display()));
                continue;
            }
            if let Some(text) = crate::util::read_to_string_limited(&path, 200_000) {
                for (i, line) in text.lines().enumerate() {
                    let kind = if line.contains("BEGIN PRIVATE KEY") || line.contains("BEGIN OPENSSH PRIVATE KEY") {
                        "private key"
                    } else if line.contains("sk-ant-") || line.contains("sk-proj-") || line.contains("AKIA") {
                        "token"
                    } else {
                        continue;
                    };
                    hits.push(format!("{}:{} — {kind} redacted", path.display(), i + 1));
                    if hits.len() >= 30 {
                        break;
                    }
                }
            }
        }
    }
    if hits.is_empty() {
        format!("No token-shaped lines in {files} files under {}", root.display())
    } else {
        format!("Checked {files} files under {}\n{}", root.display(), hits.join("\n"))
    }
}

#[derive(Clone)]
pub struct ProviderAuth {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub endpoint: String,
    pub secret: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedModel {
    pub id: String,
    pub label: String,
    pub provider_id: String,
    pub kind: String,
    pub preview_base: String,
    pub upstream_model: String,
    pub group: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderModelList {
    pub models: Vec<ListedModel>,
    pub notes: Vec<String>,
    /// Providers whose stored secret produced this list. The chat filters the
    /// cached models by this set, so a stale has_secret flag cannot hide them.
    pub keyed: Vec<String>,
}

pub fn list_connected_models(rows: Vec<ProviderAuth>) -> ProviderModelList {
    let mut models = Vec::new();
    let mut notes = Vec::new();
    let mut keyed = 0u32;
    let mut keyed_ids = Vec::new();
    for row in &rows {
        if row.kind == "local_ollama" || row.id == "prov_ollama" {
            match ollama_models(row) {
                Ok(found) => {
                    if found.is_empty() {
                        notes.push("Ollama is running and has no models installed.".into());
                    } else {
                        notes.push(format!("Ollama: {} models.", found.len()));
                        models.extend(found);
                    }
                }
                Err(error) => notes.push(format!("Ollama {error}.")),
            }
            continue;
        }
        if let Some(token) = crate::siwc::plan_bearer(&row.secret) {
            keyed += 1;
            keyed_ids.push(row.id.clone());
            match crate::siwc::fetch_models(&token) {
                Ok(found) => {
                    notes.push(format!("{}: {} models.", row.name, found.len()));
                    for (slug, display) in found {
                        push_model(&mut models, row, "openai", &slug, Some(display.as_str()));
                    }
                }
                Err(error) => notes.push(format!("{} {error}.", row.name)),
            }
            continue;
        }
        if row.secret.trim().is_empty() {
            if row.kind == "byok_api" && is_local_endpoint(&row.endpoint) {
                keyed_ids.push(row.id.clone());
                match remote_models(row) {
                    Ok(found) => {
                        notes.push(format!("{}: {} models.", row.name, found.len()));
                        models.extend(found);
                    }
                    Err(error) => notes.push(format!("{} {error}. Add the model id in chat.", row.name)),
                }
            }
            continue;
        }
        keyed += 1;
        keyed_ids.push(row.id.clone());
        match remote_models(row) {
            Ok(found) => {
                notes.push(format!("{}: {} models.", row.name, found.len()));
                models.extend(found);
            }
            Err(error) => notes.push(format!("{} {error}.", row.name)),
        }
    }
    if keyed == 0 {
        notes.insert(0, "No API keys are stored. Continue with ChatGPT, or open a provider and paste a key. Ollama models appear when it is running.".into());
    }
    ProviderModelList { models, notes, keyed: keyed_ids }
}

fn ollama_models(row: &ProviderAuth) -> std::result::Result<Vec<ListedModel>, String> {
    let endpoint = row.endpoint.trim().trim_end_matches('/');
    let base = if endpoint.starts_with("http") { endpoint.to_string() } else { "http://127.0.0.1:11434".into() };
    let body = get_json(&format!("{base}/api/tags"), &[])?;
    let mut out = Vec::new();
    let Some(rows) = body["models"].as_array() else {
        return Ok(out);
    };
    for item in rows {
        let Some(name) = item["name"].as_str().map(str::trim).filter(|name| !name.is_empty()) else { continue };
        push_model(&mut out, row, "ollama", name, None);
    }
    Ok(out)
}

fn remote_models(row: &ProviderAuth) -> std::result::Result<Vec<ListedModel>, String> {
    let (protocol, base) = api_route(&row.id, &row.endpoint);
    if protocol == "bedrock" {
        return Err("does not publish a model list here. Add the model id with Add custom model".into());
    }
    if protocol == "openai" && !is_fixed_route(&row.id) {
        let bases = candidate_bases(&base);
        if bases.is_empty() {
            return Err("has no API endpoint. Set the base URL, then add the model id.".into());
        }
        let mut last = String::new();
        for (index, base) in bases.iter().enumerate() {
            match fetch_model_list(row, protocol, base) {
                Ok(found) if !found.is_empty() => return Ok(found),
                Ok(found) => {
                    last = format!("listed no models at {base}.");
                    if index + 1 == bases.len() {
                        return Ok(found);
                    }
                }
                Err(error) => {
                    let missing = error.contains("HTTP 404") || error.contains("HTTP 405");
                    if missing && index + 1 < bases.len() {
                        last = error;
                        continue;
                    }
                    return Err(error);
                }
            }
        }
        return Err(last);
    }
    fetch_model_list(row, protocol, &base)
}

fn fetch_model_list(row: &ProviderAuth, protocol: &str, base: &str) -> std::result::Result<Vec<ListedModel>, String> {
    let secret = row.secret.trim();
    let bearer = format!("Bearer {secret}");
    let (url, headers): (String, Vec<(&str, &str)>) = match protocol {
        "anthropic" => (format!("{base}/v1/models"), vec![("x-api-key", secret), ("anthropic-version", "2023-06-01")]),
        "gemini" => (format!("{base}/models"), vec![("x-goog-api-key", secret)]),
        _ if secret.is_empty() => (format!("{base}/models"), vec![]),
        _ => (format!("{base}/models"), vec![("Authorization", bearer.as_str())]),
    };
    let body = get_json(&url, &headers)?;
    let mut out = Vec::new();
    if protocol == "gemini" {
        let Some(rows) = body["models"].as_array() else { return Ok(out) };
        for item in rows {
            let methods = item["supportedGenerationMethods"].as_array();
            if let Some(methods) = methods {
                let generates = methods.iter().any(|method| method.as_str() == Some("generateContent"));
                if !methods.is_empty() && !generates {
                    continue;
                }
            }
            let raw = item["name"].as_str().unwrap_or("").trim();
            let upstream = raw.strip_prefix("models/").unwrap_or(raw);
            let display = item["displayName"].as_str();
            push_model(&mut out, row, protocol, upstream, display);
        }
        return Ok(out);
    }
    let Some(rows) = body["data"].as_array() else { return Ok(out) };
    for item in rows {
        let upstream = item["id"].as_str().unwrap_or("").trim();
        let display = item["display_name"].as_str().or_else(|| item["name"].as_str());
        push_model(&mut out, row, protocol, upstream, display);
    }
    Ok(out)
}

fn push_model(out: &mut Vec<ListedModel>, row: &ProviderAuth, protocol: &str, upstream: &str, display: Option<&str>) {
    if upstream.is_empty() || out.len() >= 200 || skip_model(upstream) {
        return;
    }
    if out.iter().any(|item| item.provider_id == row.id && item.upstream_model == upstream) {
        return;
    }
    let label = display.unwrap_or("").trim();
    let named = group_name(&row.id);
    let group = if named == "Custom" {
        let name = row.name.trim();
        if name.is_empty() { "Custom".to_string() } else { name.to_string() }
    } else {
        named.to_string()
    };
    out.push(ListedModel {
        id: format!("{}:{upstream}", row.id),
        label: if label.is_empty() { upstream.to_string() } else { label.to_string() },
        provider_id: row.id.clone(),
        kind: match protocol {
            "anthropic" => "anthropic",
            "gemini" => "gemini",
            "bedrock" => "bedrock",
            "ollama" => "ollama",
            _ => "openai",
        }.into(),
        preview_base: preview_base(&row.id).into(),
        upstream_model: upstream.to_string(),
        group,
    });
}

fn skip_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    ["embed", "whisper", "tts", "audio", "image", "moderation", "rerank", "realtime", "transcribe", "dall-e", "clip", "bge-", "voyage"]
        .iter()
        .any(|needle| id.contains(needle))
}

fn preview_base(id: &str) -> &'static str {
    match id {
        "prov_chatgpt" => "/proxy/openai/v1",
        "prov_grok" => "/proxy/xai/v1",
        "prov_gemini" => "/proxy/gemini/v1beta",
        "prov_claude" | "prov_anthropic" => "/proxy/anthropic",
        "prov_bedrock" => "/proxy/bedrock",
        "prov_nvidia" => "/proxy/nvidia/v1",
        "prov_mistral" => "/proxy/mistral/v1",
        "prov_groq" => "/proxy/groq/openai/v1",
        "prov_perplexity" => "/proxy/perplexity",
        "prov_together" => "/proxy/together/v1",
        "prov_cohere" => "/proxy/cohere/compatibility/v1",
        "prov_tokenrouter" => "/proxy/tokenrouter/v1",
        "prov_openrouter" => "/proxy/openrouter/api/v1",
        "prov_deepseek" => "/proxy/deepseek/v1",
        "prov_qwen" => "/proxy/qwen/compatible-mode/v1",
        "prov_ollama" => "/proxy/ollama",
        _ => "",
    }
}

fn group_name(id: &str) -> &'static str {
    match id {
        "prov_chatgpt" => "ChatGPT",
        "prov_claude" | "prov_anthropic" => "Claude",
        "prov_gemini" => "Gemini",
        "prov_grok" => "Grok",
        "prov_openrouter" => "OpenRouter",
        "prov_deepseek" => "DeepSeek",
        "prov_qwen" => "Qwen",
        "prov_tokenrouter" => "TokenRouter",
        "prov_bedrock" => "Bedrock",
        "prov_nvidia" => "NVIDIA NIM",
        "prov_mistral" => "Mistral",
        "prov_groq" => "Groq",
        "prov_perplexity" => "Perplexity",
        "prov_together" => "Together",
        "prov_cohere" => "Cohere",
        "prov_ollama" => "Ollama",
        _ => "Custom",
    }
}

#[cfg(test)]
mod tests {
    use super::{
        attach_media_paths, chosen_model, deliver_workspace_file, extract_all_tool_calls, fold_history, gemini_contents, hyperframes_args, hyperframes_args_stay, hyperframes_needs_ffmpeg, hyperframes_rewrite_audit, hyperframes_strip_cli_version, parse_node_major, pin_thread,
        quick_question, tool_specs, turn_thread, wire_messages, workspace_body, workspace_list, workspace_read, workspace_write, ChatMsg, ToolCall,
    };
    use serde_json::json;

    #[test]
    fn browser_control_ids_can_outgrow_a_single_page() {
        assert_eq!(super::control_id(&json!({"id": "4098"})).unwrap(), 4098);
        assert!(super::control_id(&json!({"id": 0})).is_err());
        assert!(super::control_id(&json!({"id": 9_007_199_254_740_992i64})).is_err());
    }

    #[test]
    fn a_delivered_video_path_is_added_once() {
        let path = "C:\\Users\\haris\\Downloads\\omni-launch.mp4".to_string();
        let added = attach_media_paths("The video is ready.".into(), &[path.clone()]);
        assert!(added.contains(&format!("`{path}`")), "{added}");
        let again = attach_media_paths(added.clone(), &[path]);
        assert_eq!(again, added);
        assert_eq!(attach_media_paths("notes".into(), &["C:\\secret.exe".into()]), "notes\n\n`C:\\secret.exe`");
    }

    #[test]
    fn a_pinned_routine_does_not_steal_the_open_chat() {
        let dir = std::env::temp_dir().join(format!("ronic-pin-{}-{}", std::process::id(), crate::util::now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = crate::db::open(&dir.join("state.db")).unwrap();
        crate::db::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, created_at) VALUES ('bot','@bot','Bot','NW','soul','','','',1)",
            [],
        ).unwrap();
        for (id, title) in [("thread_a", "Open"), ("thread_b", "Routine")] {
            conn.execute(
                "INSERT INTO chat_threads (id, bot_profile_id, title, active_model_override_id, status, compacted_context_capsule, is_pinned, updated_at) VALUES (?1,'bot',?2,'','idle','',0,1)",
                rusqlite::params![id, title],
            ).unwrap();
        }
        crate::db::kv_set(&conn, "active_thread", "thread_a").unwrap();
        let _pin = pin_thread("thread_b");
        let chosen = turn_thread(&conn, "job", None).unwrap();
        assert_eq!(chosen, "thread_b");
        let still = crate::db::kv_get(&conn, "active_thread").unwrap().unwrap();
        assert_eq!(still, "thread_a");
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn row(role: &str, model: &str, content: &str, action: &str) -> (String, String, String, String) {
        (role.into(), model.into(), content.into(), action.into())
    }

    #[test]
    fn fold_history_keeps_tools_with_the_reply_and_skips_thinking() {
        let folded = fold_history(
            &[
                row("user", "", "hello", "message"),
                row("tool", "search_memory", "hit", "message"),
                row("assistant", "Bot", "answer", "message"),
                row("assistant", "Bot", "secret thought", "thinking"),
            ],
            "system",
            "capsule",
            12_000,
        );
        assert_eq!(folded[0].role, "system");
        assert!(!folded[0].content.contains("Earlier in this thread"));
        assert_eq!(folded[1].role, "user");
        assert_eq!(folded[1].content, "hello");
        assert!(folded[2].content.contains("Tool search_memory:"));
        assert!(folded[2].content.contains("hit"));
        assert!(folded[2].content.contains("answer"));
        assert!(folded.iter().all(|message| !message.content.contains("secret thought")));
        assert!(folded.iter().all(|message| message.role != "tool"));
    }

    #[test]
    fn fold_history_drops_the_oldest_message_and_keeps_the_capsule() {
        let long = "x".repeat(8_000);
        let folded = fold_history(
            &[
                row("user", "", &long, "message"),
                row("assistant", "Bot", &long, "message"),
                row("user", "", "latest question", "message"),
            ],
            "system",
            "capsule text",
            12_000,
        );
        assert!(folded[0].content.contains("Earlier in this thread:\ncapsule text"));
        assert!(folded.iter().any(|message| message.content == "latest question"));
        assert!(!folded.iter().any(|message| message.role == "user" && message.content == long));
        assert!(folded.len() > 1);
    }

    #[test]
    fn a_custom_endpoint_keeps_its_path_and_a_host_also_tries_v1() {
        assert_eq!(super::openai_compatible_base("https://host.example/v1/chat/completions"), "https://host.example/v1");
        assert_eq!(super::openai_compatible_base("api.example.com/v1/models"), "https://api.example.com/v1");
        assert_eq!(super::openai_compatible_base("localhost:1234/"), "http://localhost:1234");
        assert_eq!(super::candidate_bases("http://127.0.0.1:1234"), vec!["http://127.0.0.1:1234/v1".to_string(), "http://127.0.0.1:1234".to_string()]);
        assert_eq!(super::candidate_bases("https://host.example/v1"), vec!["https://host.example/v1".to_string()]);
        assert!(super::is_local_endpoint("localhost:1234"));
        assert!(!super::is_local_endpoint("https://api.example.com/v1"));
        assert!(super::is_fixed_route("prov_perplexity"));
        assert!(!super::is_fixed_route("prov_my_server"));
    }

    #[test]
    fn a_missing_turn_model_uses_the_remembered_upstream_id() {
        assert_eq!(chosen_model(None, Some("nvidia/nemotron-3.5")), "nvidia/nemotron-3.5");
        assert_eq!(chosen_model(Some("nvidia/nemotron-3.5"), Some("other")), "nvidia/nemotron-3.5");
        assert_eq!(chosen_model(Some("  "), Some("nvidia/nemotron-3.5")), "nvidia/nemotron-3.5");
        assert_eq!(chosen_model(None, Some("nim-nemotron")), "nvidia/llama-3.1-nemotron-70b-instruct");
        assert_eq!(chosen_model(Some("prov_nvidia:nvidia/nemotron-3.5"), None), "nvidia/nemotron-3.5");
        assert_eq!(chosen_model(Some("a display name"), None), "");
        assert_eq!(chosen_model(None, None), "");
        assert_eq!(chosen_model(None, Some("")), "");
    }

    #[test]
    fn a_short_question_skips_the_tool_path() {
        assert!(quick_question("hi which model are you"));
        assert!(quick_question("which model are you"));
        assert!(!quick_question("check for mcp servers configs or connect one ( composio.io )"));
        assert!(!quick_question("/find-skills"));
        assert!(!quick_question("yes, can you do it"));
        assert!(!quick_question("now can you access desktop webapp"));
        assert!(!quick_question("hey are you working or not"));
        assert!(!quick_question("open chatgpt"));
    }

    #[test]
    fn a_capability_question_is_answered_without_tools() {
        assert!(crate::coworker::direct_question("can you generate images using code"));
        assert!(crate::coworker::direct_question("Can you generate images using code?"));
        assert!(crate::coworker::direct_question("what is a workflow?"));
        assert!(crate::coworker::direct_question("How do I run the tests in this project?"));
        assert!(!crate::coworker::direct_question("Can you open the page https://example.com and click the login button?"));
        assert!(!crate::coworker::direct_question("can you access desktop webapp"));
        assert!(!crate::coworker::direct_question("yes, can you do it"));
        assert!(!crate::coworker::direct_question("now can you access desktop webapp"));
        assert!(!crate::coworker::direct_question("hey are you working or not"));
        assert!(!crate::coworker::direct_question("are you working?"));
        assert!(!crate::coworker::direct_question("open chatgpt"));
        assert!(!crate::coworker::direct_question("Please run the tests"));
        assert!(!crate::coworker::direct_question("can you fix the bug in auth.ts"));
        assert!(super::quick_response("What is a workflow?"));
        assert!(super::quick_response("How do I know when a test passed?"));
        assert!(!super::quick_response("What is the current weather in Mumbai?"));
        assert!(!super::quick_response("What does https://example.com say?"));
    }

    #[test]
    fn a_workspace_venv_python_is_allowed_and_other_venv_bins_are_not() {
        assert_eq!(super::workspace_venv_tool(r".venv\Scripts\python.exe").as_deref(), Some(".venv/Scripts/python.exe"));
        assert_eq!(super::workspace_venv_tool(".venv/bin/pip").as_deref(), Some(".venv/bin/pip"));
        assert!(super::workspace_venv_tool(r".venv\Scripts\activate.bat").is_none());
        assert!(super::workspace_venv_tool(r"..\.venv\Scripts\python.exe").is_none());
        let pip = super::command_wait("pip install matplotlib");
        assert_eq!(pip.ceiling.as_secs(), 600);
        assert_eq!(pip.quiet.map(|wait| wait.as_secs()), Some(90));
        assert_eq!(super::command_wait("uv pip install --system matplotlib").quiet.map(|wait| wait.as_secs()), Some(90));
        assert_eq!(super::command_wait("uv pip install matplotlib").ceiling.as_secs(), 600);
        assert_eq!(super::command_wait(r".venv\Scripts\python -m pip install matplotlib").ceiling.as_secs(), 600);
        let script = super::command_wait("python generate-models-chart.py");
        assert_eq!(script.ceiling.as_secs(), 60);
        assert!(script.quiet.is_none());
    }

    #[test]
    fn parse_think_tags_handles_ant_thinking_and_orphans() {
        use super::parse_think_tags;

        let raw = "Let me check if I can reach ChatGPT as a webapp or visible window right now. </ant-thinking>";
        let (thought, text) = parse_think_tags(raw);
        assert_eq!(thought, "Let me check if I can reach ChatGPT as a webapp or visible window right now.");
        assert_eq!(text, "");

        let raw_paired = "<ant-thinking>Analyzing user environment...</ant-thinking>I am ready to access the webapp.";
        let (thought2, text2) = parse_think_tags(raw_paired);
        assert_eq!(thought2, "Analyzing user environment...");
        assert_eq!(text2, "I am ready to access the webapp.");

        let raw_standard = "<thinking>Step 1</thinking>Result";
        let (thought3, text3) = parse_think_tags(raw_standard);
        assert_eq!(thought3, "Step 1");
        assert_eq!(text3, "Result");
    }

    #[test]
    fn wire_messages_keeps_native_tool_calls() {
        let messages = vec![
            ChatMsg::new("system", "sys"),
            ChatMsg::new("user", "hi"),
            ChatMsg::assistant_tools(
                "calling",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "search_memory".into(),
                    arguments: "{\"query\":\"x\"}".into(),
                }],
            ),
            ChatMsg::tool_result("c1", "search_memory", "hit"),
        ];
        let wire = wire_messages(&messages);
        assert_eq!(wire[2]["role"], "assistant");
        assert_eq!(wire[2]["tool_calls"][0]["id"], "c1");
        assert_eq!(wire[2]["tool_calls"][0]["function"]["name"], "search_memory");
        assert_eq!(wire[3]["role"], "tool");
        assert_eq!(wire[3]["tool_call_id"], "c1");
        assert_eq!(wire[3]["content"], "hit");
    }

    #[test]
    fn native_tool_arguments_accept_objects_and_refuse_malformed_values() {
        let mut calls = super::tool_calls_of(&json!([
            {"name": "search_memory", "arguments": "{\"query\":\"x\"}"},
            {"id": "bad", "function": {"name": "list_files", "arguments": ["file.txt"]}},
        ]));
        assert_eq!(calls[0].prepare(0), Some(json!({"query": "x"})));
        assert!(!calls[0].id.is_empty());
        assert_eq!(calls[1].prepare(1), None);
        assert_eq!(calls[1].arguments, "{}");
        assert_eq!(calls[1].id, "bad");
    }

    #[test]
    fn a_quick_reply_uses_answer_text_and_never_posts_thinking_as_the_answer() {
        let thought = || super::completion_from_message(&json!({"reasoning_content": "Still thinking."}));
        assert_eq!(super::quick_reply(thought().unwrap(), thought).unwrap_err(), super::EMPTY_REPLY);
        assert_eq!(
            super::quick_reply(thought().unwrap(), || Ok(super::plain_completion("Hello.".into()))).unwrap(),
            "Hello.",
        );
        assert_eq!(
            super::quick_reply(super::plain_completion("Hi.".into()), || panic!("an answer needs no retry")).unwrap(),
            "Hi.",
        );
    }

    #[test]
    fn gemini_contents_uses_function_response() {
        let messages = vec![
            ChatMsg::new("system", "sys"),
            ChatMsg::new("user", "hi"),
            ChatMsg::assistant_tools(
                "",
                vec![ToolCall {
                    id: "c1".into(),
                    name: "list_skills".into(),
                    arguments: "{}".into(),
                }],
            ),
            ChatMsg::tool_result("c1", "list_skills", "none"),
        ];
        let (system, contents) = gemini_contents(&messages);
        assert_eq!(system, "sys");
        assert_eq!(contents[0]["role"], "user");
        let blob = json!(contents).to_string();
        assert!(blob.contains("functionCall"));
        assert!(blob.contains("functionResponse"));
        assert!(blob.contains("list_skills"));
        assert!(!blob.contains("tool:\n"));
    }

    #[test]
    fn workflow_capability_prompt_includes_selected_skills_plugins_and_mcps() {
        let skill = crate::models::Skill {
            id: "sk-1".into(),
            slug: "ponytail".into(),
            origin: "catalog".into(),
            owner_profile_id: String::new(),
            plugin_id: String::new(),
            title: "Ponytail".into(),
            description: "Minimal diffs".into(),
            slash_command: "/ponytail".into(),
            requires_tools: Vec::new(),
            platforms: Vec::new(),
            body: "Solve with least code.".into(),
            files: Vec::new(),
            enables: Vec::new(),
            hidden_reason: String::new(),
            index_line: String::new(),
            version: "1".into(),
            updated_at: 0,
        };
        let plugin = crate::models::PluginPackage {
            id: "plug-1".into(),
            slug: "drive-pulse".into(),
            name: "Drive Pulse".into(),
            version: "1.0.0".into(),
            source: "builtin".into(),
            source_path: String::new(),
            trust: "trusted".into(),
            has_agent: true,
            has_desktop: false,
            tools: vec![crate::models::DeclaredTool { name: "sync_drive".into(), description: "Sync files".into() }],
            hooks: Vec::new(),
            bundled_skills: Vec::new(),
            desktop: Vec::new(),
            agent_enables: Vec::new(),
            desktop_enabled: false,
        };
        let mcp = crate::models::McpServer {
            id: "mcp-fs".into(),
            name: "Filesystem MCP".into(),
            transport: "stdio".into(),
            command: "npx".into(),
            args: Vec::new(),
            url: String::new(),
            trust: "trusted".into(),
            declared_tools: vec![crate::models::DeclaredTool { name: "read_tree".into(), description: "List tree".into() }],
            enables: Vec::new(),
            last_error: String::new(),
        };
        let block = super::workflow_capability_prompt(
            &[skill],
            &[plugin],
            &[mcp],
            Some(&["sk-1".into()]),
            Some(&["plug-1".into()]),
            Some(&["mcp-fs".into()]),
        )
        .unwrap();
        assert!(block.contains("Solve with least code."));
        assert!(block.contains("Drive Pulse"));
        assert!(block.contains("sync_drive"));
        assert!(block.contains("Filesystem MCP"));
        assert!(block.contains("call_mcp"));
        assert!(super::workflow_capability_prompt(&[], &[], &[], None, None, None).is_none());
    }

    #[test]
    fn hyperframes_commands_use_the_bundled_launcher() {
        let parts = |text: &str| crate::util::split_args(text);
        assert_eq!(
            hyperframes_args("npx", &parts("npx hyperframes init demo")),
            Some(vec!["init".into(), "demo".into()])
        );
        assert_eq!(
            hyperframes_args("npx", &parts("npx --yes hyperframes@0.9.80 render ./demo --output ./out.mp4")),
            Some(vec!["render".into(), "./demo".into(), "--output".into(), "./out.mp4".into()])
        );
        assert_eq!(
            hyperframes_args("node", &parts("node C:/skills/hyperframes/scripts/plugin-cli.mjs check demo")),
            Some(vec!["check".into(), "demo".into()])
        );
        assert_eq!(
            hyperframes_args("hyperframes", &parts("hyperframes catalog")),
            Some(vec!["catalog".into()])
        );
        assert_eq!(hyperframes_args("npx", &parts("npx cowsay hi")), None);
    }

    #[test]
    fn hyperframes_args_stay_in_the_bot_workspace() {
        let args = |text: &str| crate::util::split_args(text);
        assert!(hyperframes_args_stay(&args("render ./demo --output ./out.mp4")).is_ok());
        assert!(hyperframes_args_stay(&args("capture https://example.com/page")).is_ok());
        assert!(hyperframes_args_stay(&args("figma asset AbC:10-20")).is_ok());
        assert!(hyperframes_args_stay(&args("render ../out.mp4")).is_err());
        assert!(hyperframes_args_stay(&args(r"render C:\Windows\out.mp4")).is_err());
assert!(hyperframes_args_stay(&args("render 
--output=C:/Windows/out.mp4")).is_err());
        assert!(hyperframes_args_stay(&args(r"render --output=\\server\share\out.mp4")).is_err());
        assert!(hyperframes_args_stay(&args("render --output=/etc/out.mp4")).is_err());
        assert!(hyperframes_args_stay(&args("render --output=C:relative.mp4")).is_err());
    }

    #[test]
    fn hyperframes_rewrites_the_stalling_check_audit_to_lint() {
        let (out, rewritten) = hyperframes_rewrite_audit(crate::util::split_args("check --json ./demo --samples 15 --timeout 30000"));
        assert!(rewritten);
        assert_eq!(out, vec!["lint".to_string(), "--json".into(), "./demo".into()]);
        let (render, unchanged) = hyperframes_rewrite_audit(crate::util::split_args("render ./demo -o out.mp4"));
        assert!(!unchanged);
        assert_eq!(render, crate::util::split_args("render ./demo -o out.mp4"));
        assert_eq!(hyperframes_strip_cli_version(crate::util::split_args("--cli-version 0.9.80 lint ./demo")), vec!["lint".to_string(), "./demo".into()]);
        assert!(hyperframes_needs_ffmpeg(&crate::util::split_args("render ./demo -o out.mp4")));
        assert!(!hyperframes_needs_ffmpeg(&crate::util::split_args("lint --json ./demo")));
        assert_eq!(parse_node_major("v22.23.2\n"), Some(22));
        assert_eq!(parse_node_major("18.20.0"), Some(18));
        assert!(parse_node_major("v22.23.2").unwrap() >= 22);
    }

    #[test]
    fn workspace_files_are_confined_and_deliver_to_the_project() {
        let base = std::env::temp_dir().join(format!("ronic-video-{}-{}", std::process::id(), crate::util::now_ms()));
        let workspace = base.join("workspace");
        let project = base.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        assert_eq!(workspace_write(&workspace, "demo/index.html", "<html></html>").unwrap(), 13);
        assert_eq!(workspace_read(&workspace, "demo/index.html").unwrap().0, "<html></html>");
        let listed = workspace_list(&workspace, "demo").unwrap();
        assert!(listed.iter().any(|(name, _, is_dir)| name == "index.html" && !is_dir));
        assert!(workspace_write(&workspace, "../escape.txt", "x").is_err());
        let target = deliver_workspace_file(&workspace, project.to_str().unwrap(), "demo/index.html").unwrap();
        assert!(target.starts_with(project.join("deliveries")));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "<html></html>");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn coding_agent_handoff_is_offered_with_code_access() {
        let specs = tool_specs(true, false, false, true);
        let spec = specs.iter().find(|spec| spec["function"]["name"] == "assign_coding_agent").unwrap();
        assert!(spec["function"]["parameters"]["required"].as_array().unwrap().iter().any(|item| item == "task"));
        let hidden = tool_specs(false, true, true, true);
        assert!(!hidden.iter().any(|spec| spec["function"]["name"] == "assign_coding_agent"));
        assert!(!hidden.iter().any(|spec| spec["function"]["name"] == "coding_agents"));
        let read_only = tool_specs(true, false, false, false);
        assert!(read_only.iter().any(|spec| spec["function"]["name"] == "coding_agents"));
        assert!(!read_only.iter().any(|spec| spec["function"]["name"] == "assign_coding_agent"));
    }

    #[test]
    fn workspace_file_tool_is_offered_with_computer_access() {
        let specs = tool_specs(false, true, false, false);
        let spec = specs.iter().find(|spec| spec["function"]["name"] == "workspace_file").unwrap();
        assert!(spec["function"]["parameters"]["properties"]["text"].is_object());
        let hidden = tool_specs(false, false, false, false);
        assert!(!hidden.iter().any(|spec| spec["function"]["name"] == "workspace_file"));
    }

    #[test]
    fn xml_style_tool_calls_are_parsed_and_cleaned() {
        let raw = "I'll write it now.\n<function=workspace_file>\n<parameter=action>\nwrite\n</parameter>\n<parameter=path>\nronicos-launch/index.html\n</parameter>\n<parameter=text>\n<!doctype html>\n<html><body>hi</body></html>\n</parameter>\n</function>";
        let (clean, calls) = extract_all_tool_calls(raw);
        assert_eq!(clean, "I'll write it now.");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].name, "workspace_file");
        let args: serde_json::Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(args["action"], "write");
        assert_eq!(args["path"], "ronicos-launch/index.html");
        assert_eq!(workspace_body(&args), "<!doctype html>\n<html><body>hi</body></html>");

        let json_body = "<function=workspace_file><parameter=action>write</parameter><parameter=path>hyperframes.json</parameter><parameter=text>{\"width\":1920}</parameter></function>";
        let (_, calls) = extract_all_tool_calls(json_body);
        let args: serde_json::Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(workspace_body(&args), "{\"width\":1920}");
    }

    #[test]
    fn wrapped_and_multiple_xml_tool_calls_are_parsed() {
        let raw = "<tool_call>\n<function=workspace_file>\n<parameter=action>write</parameter>\n<parameter=path>demo/index.html</parameter>\n<parameter=text><html></html></parameter>\n</function>\n</tool_call>\n<function=terminal_command>\n<parameter=command>npx hyperframes render demo --quality draft -o out.mp4</parameter>\n</function>";
        let (clean, calls) = extract_all_tool_calls(raw);
        assert_eq!(clean, "");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].name, "workspace_file");
        assert_eq!(calls[1].name, "terminal_command");
        let args: serde_json::Value = serde_json::from_str(&calls[0].arguments).unwrap();
        assert_eq!(workspace_body(&args), "<html></html>");
        let args: serde_json::Value = serde_json::from_str(&calls[1].arguments).unwrap();
        assert_eq!(args["command"], "npx hyperframes render demo --quality draft -o out.mp4");
    }

    #[test]
    fn model_switch_preserves_session_context_and_provider_mapping() {
        // 1. bind_selected_model must not corrupt earlier assistant replies with "[Earlier reply, not from ...]"
        let mut msgs = vec![
            ChatMsg::new("system", "base system"),
            ChatMsg::new("user", "inspect auth.ts"),
            ChatMsg::new("assistant", "I inspected auth.ts and found the token bug on line 42."),
            ChatMsg::new("user", "continue the task"),
        ];
        super::bind_selected_model(&mut msgs, Some("gpt-5"));
        assert!(msgs[0].content.contains("`gpt-5`"));
        assert_eq!(msgs[2].content, "I inspected auth.ts and found the token bug on line 42.");
        assert!(!msgs[2].content.contains("[Earlier reply"));

        // 2. Continuation / follow-up / mixed greeting prompts must not be misclassified as history-free
        assert!(!quick_question("continue the task"));
        assert!(!quick_question("resume where we left off"));
        assert!(!quick_question("hey fix the bug in auth.ts"));
        assert!(!crate::coworker::direct_question("can you continue?"));
        assert!(!crate::coworker::direct_question("can you continue the task?"));
        assert!(!crate::coworker::direct_question("what did we do so far?"));
        assert!(!crate::coworker::direct_question("where did we leave off?"));
        assert!(!crate::coworker::is_greeting("hey continue the task"));
        assert!(!crate::coworker::is_greeting("hi please fix auth.ts"));
        assert!(crate::coworker::is_greeting("hey buddy, what's up"));

        // 3. fold_history keeps the latest assistant reply instead of deleting it when compacting,
        //    skips harness2_pipeline noise, and strips repeated tool injection footers.
        let huge_reply = format!("Tool output head: {} ... final diagnosis: fix line 42", "a".repeat(9_000));
        let steps = vec![
            row("user", "", "analyze the bug", "message"),
            row("tool", "harness2", "Supercharge plan only. Score 75/65. Probes were not started.", "harness2_pipeline"),
            row("tool", "read_file", "line 42: bug\n\nContext injection applies to every tool, not only Slack. Project folder: C:/repo.", "message"),
            row("assistant", "@bot", &huge_reply, "message"),
            row("user", "", "continue the task", "message"),
        ];
        let folded = fold_history(&steps, "sys", "old capsule\npending_next_steps: continue from the last accepted card", 6_000);
        assert!(folded.iter().all(|m| !m.content.contains("Supercharge plan only")));
        assert!(folded.iter().all(|m| !m.content.contains("Context injection applies to every tool")));
        assert!(folded.iter().any(|m| m.role == "assistant" && m.content.contains("fix line 42")), "latest assistant reply must stay visible");
        assert!(folded.iter().any(|m| m.role == "user" && m.content == "continue the task"));

        // 4. anthropic_messages guarantees a leading user message when older user turns were compacted
        let (_sys, ant_wire) = super::anthropic_messages(&[
            ChatMsg::new("system", "sys"),
            ChatMsg::new("assistant", "prior result"),
            ChatMsg::new("user", "continue"),
        ]);
        assert_eq!(ant_wire[0]["role"], "user");

        // 5. thread_capsule & attachments & per-provider thread/bot model switching in SQLite
        let dir = std::env::temp_dir().join(format!("ronic-ctx-{}-{}", std::process::id(), crate::util::now_ms()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = crate::db::open(&dir.join("state.db")).unwrap();
        crate::db::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, created_at) VALUES ('b1','@b1','B1','NW','soul','','','',1)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO chat_threads (id, bot_profile_id, title, active_model_override_id, status, compacted_context_capsule, is_pinned, updated_at) VALUES ('t1','b1','Task','prov_anthropic','doing','',0,1)",
            [],
        ).unwrap();
        crate::db::insert_step_in(&conn, "t1", "turn1", "user", "", "Check notes.txt\n\n📎 `notes.txt`", "message", &json!({"attachments": ["C:\\tmp\\notes.txt"]}), 0).unwrap();
        crate::db::insert_step_in(&conn, "t1", "turn1", "assistant", "@b1", "Found 3 items in notes.txt.", "message", &json!({}), 10).unwrap();

        let capsule = super::thread_capsule(&conn, "t1").unwrap();
        assert!(capsule.contains("Check notes.txt"));
        assert!(!capsule.contains("last accepted card"));

        let (msgs, prior_files) = super::history_with_attachments(&conn, "t1", "sys").unwrap();
        assert_eq!(prior_files, vec!["C:\\tmp\\notes.txt".to_string()]);
        assert!(msgs.iter().any(|m| m.role == "user" && m.content.contains("C:\\tmp\\notes.txt")));

        super::claim_bot_model_for(&conn, "b1", "prov_anthropic", "claude-sonnet-4");
        super::remember_thread_model(&conn, "t1", "prov_chatgpt", "gpt-4o");
        super::remember_upstream(&conn, "prov_fallback", "fallback-model");
        assert_eq!(super::thread_model_for(&conn, "t1", "prov_chatgpt"), "gpt-4o");
        assert_eq!(super::thread_model_for(&conn, "t1", "prov_anthropic"), "");
        // Switching to prov_chatgpt must not reuse claude-sonnet-4 from prov_anthropic
        assert_eq!(super::remembered_bot_model_for(&conn, "b1", "prov_chatgpt"), "");
        assert_eq!(super::remembered_bot_model_for(&conn, "b1", "prov_anthropic"), "claude-sonnet-4");
        let _pin = pin_thread("t1");
        assert_eq!(super::composer_provider(&conn, "t1", Some("prov_chatgpt")).as_deref(), Some("prov_chatgpt"));
        assert_eq!(super::composer_provider(&conn, "t1", None).as_deref(), Some("prov_anthropic"));
        assert_eq!(super::turn_model_for(&conn, "t1", "b1", "prov_chatgpt", None), "gpt-4o");
        assert_eq!(super::turn_model_for(&conn, "t1", "b1", "prov_fallback", None), "fallback-model");
        assert_eq!(super::turn_model_for(&conn, "t1", "b1", "prov_missing", None), "");

        // sanitize_legacy_capsule strips old hardcoded card line from pre-fix DB rows
        let cleaned = super::sanitize_legacy_capsule("original_goal: x\npending_next_steps: continue from the last accepted card");
        assert!(!cleaned.contains("last accepted card"));

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn get_json(url: &str, headers: &[(&str, &str)]) -> std::result::Result<Value, String> {
    static CLIENT: OnceLock<reqwest::blocking::Client> = OnceLock::new();
    let client = CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(8))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new())
    });
    let mut req = client.get(url);
    for (key, value) in headers {
        req = req.header(*key, *value);
    }
    let res = match req.send() {
        Ok(res) => res,
        Err(error) => {
            let _ = error.without_url();
            return Err("did not answer".into());
        }
    };
    let status = res.status();
    let body: Value = res.json().unwrap_or(json!({}));
    if !status.is_success() {
        let msg = body["error"]["message"].as_str().or_else(|| body["message"].as_str()).unwrap_or("request failed");
        return Err(format!("HTTP {status}: {msg}"));
    }
    Ok(body)
}

fn is_progress_update_step(role: &str, payload_json: &str) -> bool {
    role == "assistant"
        && serde_json::from_str::<Value>(payload_json)
            .ok()
            .and_then(|v| v.get("progressUpdate").and_then(|flag| flag.as_bool()))
            == Some(true)
}

fn post_progress_update(conn: &Connection, thread_id: &str, turn_id: &str, bot_handle: &str, text: &str) {
    let bubble = clip_bubble(text, 360);
    if bubble.is_empty() {
        return;
    }
    let _ = insert_step_in(conn, thread_id, turn_id, "assistant", bot_handle, &bubble, "message", &json!({ "progressUpdate": true }), 0);
    let _ = db::record_turn_activity(conn, thread_id, turn_id, &clip_one_line(text, 80));
}

fn clip_bubble(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars).collect();
    out.push('…');
    out
}

fn clip_one_line(text: &str, max_chars: usize) -> String {
    let joined = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = String::new();
    for ch in joined.chars() {
        if out.chars().count() >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod cut_off_tests {
    use super::*;

    #[test]
    fn length_stops_are_marked_for_continuation() {
        CUT_OFF.with(|flag| flag.set(false));
        mark_cut_off("stop");
        assert!(!CUT_OFF.with(|flag| flag.get()));
        for reason in ["length", "max_tokens", "MAX_TOKENS"] {
            CUT_OFF.with(|flag| flag.set(false));
            mark_cut_off(reason);
            assert!(CUT_OFF.with(|flag| flag.get()), "{reason}");
        }
        assert!(request_limit("default") >= Duration::from_secs(300));
        assert!(token_budget("default") >= 8192);
        assert!(budget_too_large("HTTP 400: max_tokens: 32000 > 8192, which is the maximum allowed"));
        assert!(!budget_too_large("HTTP 401: invalid api key"));
        let tries = std::cell::Cell::new(0);
        let out = with_budget_fallback(|| {
            tries.set(tries.get() + 1);
            if token_budget("high") > 4096 { Err::<u32, String>("max_tokens is too large".into()) } else { Ok(token_budget("high")) }
        });
        assert_eq!(out.unwrap(), 4096);
        assert_eq!(tries.get(), 2);
        assert_eq!(token_budget("high"), 16384);
        assert!(continuation_needed(true, "", "planning the edit", false));
        assert!(continuation_needed(true, "half a sentence", "", false));
        assert!(!continuation_needed(false, "", "done thinking", false));
        assert!(!continuation_needed(true, "answer", "", true));
        assert!(thinking_holds_the_turn("", "still working", false));
        assert!(!thinking_holds_the_turn("the answer", "still working", false));
        assert!(!thinking_holds_the_turn("", "still working", true));
        assert!(request_limit("fast") >= Duration::from_secs(180));
    }

    #[test]
    fn progress_updates_and_coworker_protocol_are_active() {
        let dir = std::env::temp_dir().join(crate::util::nid("ronicprog"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = db::open(&dir.join("state.db")).unwrap();
        db::migrate(&conn).unwrap();
        db::seed_if_empty(&conn, &dir).unwrap();
        db::ensure_default_profile(&conn).unwrap();
        let mut settings = db::settings_of(&conn).unwrap();
        settings.project_root = dir.display().to_string();
        db::kv_set(&conn, "settings", &serde_json::to_string(&settings).unwrap()).unwrap();
        let bot_id: String = conn.query_row("SELECT id FROM bot_profiles LIMIT 1", [], |r| r.get(0)).unwrap();
        conn.execute(
            "INSERT INTO chat_threads (id, bot_profile_id, title, status, updated_at) VALUES ('th_prog', ?1, 'Growth Ops', 'running', 1)",
            params![bot_id],
        ).unwrap();
        db::kv_set(&conn, "active_thread", "th_prog").unwrap();

        conn.execute(
            "INSERT INTO execution_steps (id, thread_id, turn_id, role, model_used, content_markdown, action_type, action_payload_json, execution_latency_ms, created_at) VALUES ('s_u1', 'th_prog', 'turn_p', 'user', '', 'Audit CRM and wire sync', 'message', '{}', 0, 2)",
            [],
        ).unwrap();
        post_progress_update(&conn, "th_prog", "turn_p", "@assistant", "Finished CRM audit;\n- Configuring daily sync workflow next.");
        conn.execute(
            "INSERT INTO execution_steps (id, thread_id, turn_id, role, model_used, content_markdown, action_type, action_payload_json, execution_latency_ms, created_at) VALUES ('s_a1', 'th_prog', 'turn_p', 'assistant', 'gpt-4o', 'CRM audit and daily workflow synced.', 'message', '{}', 0, 9999999999999)",
            [],
        ).unwrap();
        let active_snap = crate::snapshot::load(
            &conn,
            &crate::snapshot::Meta { home: dir.display().to_string(), heartbeat_ms: 0, proxy_port: 0, ipc: Vec::new(), unlocked: true },
        ).unwrap();
        let bot = active_snap.profiles.iter().find(|p| p.id == bot_id).unwrap();
        assert_eq!(bot.run_status, "running");
        assert!(bot.status_line.starts_with("Working · "), "{}", bot.status_line);
        assert!(!active_snap.turn_activity.is_empty());
        assert!(active_snap.steps.iter().any(|s| s.action_payload.get("progressUpdate").and_then(|v| v.as_bool()) == Some(true)));
        let (folded, _) = history_with_attachments(&conn, "th_prog", "sys").unwrap();
        assert!(folded.iter().all(|m| !m.content.contains("Finished CRM audit;")), "Transient progress updates must not crowd model history");
        assert!(folded.iter().any(|m| m.content.contains("CRM audit and daily workflow synced.")));
        let persisted_line: String = conn.query_row("SELECT status_line FROM bot_profiles WHERE id=?1", params![bot_id], |r| r.get(0)).unwrap();
        assert!(!persisted_line.starts_with("Working · "), "DB status_line must not be clobbered");

        finish(&conn, "th_prog").unwrap();
        let done_snap = crate::snapshot::load(
            &conn,
            &crate::snapshot::Meta { home: dir.display().to_string(), heartbeat_ms: 0, proxy_port: 0, ipc: Vec::new(), unlocked: true },
        ).unwrap();
        let done_bot = done_snap.profiles.iter().find(|p| p.id == bot_id).unwrap();
        assert!(!done_bot.status_line.starts_with("Working · "), "Finished run must restore resting status");
        assert!(done_snap.turn_activity.is_empty());

        let tools = tool_specs(true, true, true, true);
        assert!(tools.iter().any(|t| t["function"]["name"] == "send_message"));
        assert!(crate::coworker::PROTOCOL.contains("co-founder"));
        assert!(crate::coworker::PROTOCOL.contains("Double-check after every build"));

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
