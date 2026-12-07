use crate::db::{self, insert_step_in, kv_get, kv_set};
use crate::error::{err, Result};
use crate::models::BotProfile;
use crate::util::{nid, now_ms};
use regex::Regex;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;

pub struct BotFlags {
    pub id: String,
    pub handle: String,
    pub soul: String,
    pub role: String,
    pub primary: String,
    pub long_context: String,
    pub fallback: String,
    pub engine_kind: String,
    pub api_model: String,
    pub allow_code: bool,
    pub allow_computer: bool,
    pub allow_browser: bool,
    pub allow_file: bool,
    pub require_external: bool,
    pub require_wallet: bool,
    pub approval_mode: String,
    pub stall_ms: i64,
    pub takeover: bool,
}

pub struct NextBot {
    pub id: String,
    pub handle: String,
    pub mode: String,
}

pub fn ensure_computer(conn: &Connection, home: &Path, profile: &mut BotProfile) -> Result<()> {
    let partition = if profile.browser_partition.trim().is_empty() {
        format!("persist:bot_{}", profile.id)
    } else {
        profile.browser_partition.clone()
    };
    let dir = match crate::bot_screen::shell_cwd(home, &profile.id, &profile.workspace_dir) {
        Ok(dir) => dir,
        Err(_) => {
            profile.workspace_files.clear();
            fill_screen(conn, profile);
            return Ok(());
        }
    };
    let dir_text = dir.display().to_string();
    let stall = if profile.stall_timeout_ms <= 0 { 45_000 } else { profile.stall_timeout_ms };
    let status = if profile.status_line.trim().is_empty() { "Ready for tasks".to_string() } else { profile.status_line.clone() };
    let same = profile.browser_partition == partition && profile.workspace_dir == dir_text && profile.stall_timeout_ms == stall && profile.status_line == status;
    if !same || !dir.is_dir() {
        fs::create_dir_all(&dir)?;
        conn.execute(
            "UPDATE bot_profiles SET browser_partition=?1, workspace_dir=?2, stall_timeout_ms=?3, status_line=?4 WHERE id=?5",
            params![partition, dir_text, stall, status, profile.id],
        )?;
        profile.browser_partition = partition;
        profile.workspace_dir = dir_text;
        profile.stall_timeout_ms = stall;
        profile.status_line = status;
    }
    profile.workspace_files = list_workspace(&dir);
    fill_screen(conn, profile);
    Ok(())
}

fn fill_screen(conn: &Connection, profile: &mut BotProfile) {
    let (url, nodes, ms, shell) = crate::bot_screen::load_screen(conn, &profile.id);
    profile.screen_url = url;
    profile.screen_nodes = nodes;
    profile.screen_ms = ms;
    profile.shell_output = shell;
    profile.takeover = kv_get(conn, &takeover_key(&profile.id)).ok().flatten().as_deref() == Some("1");
}

pub fn flags(conn: &Connection, id: &str) -> Result<BotFlags> {
    let row = conn.query_row(
        "SELECT handle, soul_markdown, primary_account_id, allow_code_exec, allow_computer_use, allow_browser_use, allow_file_write, require_approval_external, require_approval_wallet, stall_timeout_ms, role, engine_kind, api_model, approval_mode, long_context_account_id, fallback_account_id FROM bot_profiles WHERE id=?1",
        params![id],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
                row.get::<_, i64>(6)?,
                row.get::<_, i64>(7)?,
                row.get::<_, i64>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, String>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, String>(13)?,
                row.get::<_, String>(14)?,
                row.get::<_, String>(15)?,
            ))
        },
    ).map_err(|_| err("profile not found"))?;
    Ok(BotFlags {
        id: id.to_string(),
        handle: row.0,
        soul: row.1,
        primary: row.2,
        long_context: row.14,
        fallback: row.15,
        engine_kind: row.11,
        api_model: row.12,
        allow_code: row.3 != 0,
        allow_computer: row.4 != 0,
        allow_browser: row.5 != 0,
        allow_file: row.6 != 0,
        require_external: row.7 != 0,
        require_wallet: row.8 != 0,
        approval_mode: if row.13.is_empty() { "ask".to_string() } else { row.13 },
        stall_ms: if row.9 <= 0 { 45_000 } else { row.9 },
        takeover: kv_get(conn, &takeover_key(id))?.as_deref() == Some("1"),
        role: row.10,
    })
}

pub fn mentioned(conn: &Connection, thread_id: &str, prompt: &str, fallback: &str) -> Result<String> {
    let members = member_ids(conn, thread_id)?;
    if members.is_empty() {
        return Ok(fallback.to_string());
    }
    let mut best: Option<(usize, String)> = None;
    let lower = prompt.to_ascii_lowercase();
    for id in members {
        let handle: String = conn.query_row("SELECT handle FROM bot_profiles WHERE id=?1", params![id], |row| row.get(0)).unwrap_or_default();
        let needle = handle.to_ascii_lowercase();
        if needle.len() < 2 {
            continue;
        }
        if lower.contains(&needle) && best.as_ref().map(|(len, _)| needle.len() > *len).unwrap_or(true) {
            best = Some((needle.len(), id));
        }
    }
    Ok(best.map(|(_, id)| id).unwrap_or_else(|| fallback.to_string()))
}

pub fn next_member(conn: &Connection, thread_id: &str, current: &str, already: &[String]) -> Result<Option<NextBot>> {
    let Some((mode, lead, members)) = group_of_thread(conn, thread_id)? else {
        return Ok(None);
    };
    if members.len() < 2 {
        return Ok(None);
    }
    let next_id = match mode.as_str() {
        "parallel_swarm" => members.into_iter().find(|id| id != current && !already.contains(id)),
        "lead_delegated" => {
            let lead = if lead.is_empty() { String::new() } else { lead };
            if !lead.is_empty() && current == lead {
                members.into_iter().find(|id| id != &lead && !already.contains(id))
            } else {
                None
            }
        }
        _ => {
            let idx = members.iter().position(|id| id == current).unwrap_or(0);
            members.get(idx + 1).filter(|id| !already.contains(id)).cloned()
        }
    };
    let Some(id) = next_id else {
        return Ok(None);
    };
    let handle: String = conn.query_row("SELECT handle FROM bot_profiles WHERE id=?1", params![id], |row| row.get(0)).unwrap_or_else(|_| id.clone());
    Ok(Some(NextBot { id, handle, mode }))
}

pub fn apply_setup(conn: &Connection, bot_id: &str, prompt: &str) -> Result<Option<String>> {
    let trimmed = prompt.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("rename to ").map(|_| &trimmed["rename to ".len()..]) {
        let name = rest.trim();
        if name.is_empty() {
            return Ok(Some("Say rename to, then the new name.".into()));
        }
        let handle = if name.starts_with('@') {
            name.to_string()
        } else {
            format!("@{}", name.replace(' ', "-"))
        };
        let clash: i64 = conn.query_row(
            "SELECT COUNT(*) FROM bot_profiles WHERE handle=?1 AND id<>?2",
            params![handle, bot_id],
            |row| row.get(0),
        )?;
        if clash > 0 {
            return Ok(Some(format!("{handle} is already used by another bot.")));
        }
        conn.execute(
            "UPDATE bot_profiles SET handle=?1, display_name=?2, status_line='Renamed from chat' WHERE id=?3",
            params![handle, name.trim_start_matches('@'), bot_id],
        )?;
        return Ok(Some(format!("Renamed this bot to {handle}.")));
    }
    let status: String = conn.query_row("SELECT status_line FROM bot_profiles WHERE id=?1", params![bot_id], |row| row.get(0)).unwrap_or_default();
    let fresh = status == "Ready for tasks" || status.starts_with("Just created");
    let job = lower.starts_with("you are my ") || lower.starts_with("you're my ") || lower.starts_with("your job is ") || (fresh && (lower.starts_with("you are ") || lower.starts_with("you're ")));
    if job {
        let line = clip_target(trimmed);
        conn.execute("UPDATE bot_profiles SET soul_markdown=?1, status_line=?2 WHERE id=?3", params![trimmed, line, bot_id])?;
        return Ok(Some("Saved that as this bot's job. Send the first task when you want it to start.".into()));
    }
    Ok(None)
}

pub fn external_action(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    if lower.contains("send to ") || lower.contains("send an email") || lower.contains("send the email") || lower.contains("post to ") || lower.contains("wire transfer") {
        return true;
    }
    Regex::new(r"\b(email|e-mail|slack|merge|submit|charge|publish|tweet)\b")
        .map(|re| re.is_match(&lower))
        .unwrap_or(false)
}

pub fn clip_target(prompt: &str) -> String {
    let line = prompt.lines().next().unwrap_or("").trim();
    let mut text = line.to_string();
    if text.chars().count() > 120 {
        text = text.chars().take(120).collect();
        text.push('…');
    }
    text
}

pub fn is_denied(conn: &Connection, bot_id: &str, surface: &str, target: &str) -> Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM bot_gateway_audit_logs WHERE bot_id=?1 AND tool_or_surface=?2 AND target_resource=?3 AND gateway_decision='denied_by_rule'",
        params![bot_id, surface, target],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

pub fn audit(conn: &Connection, bot_id: &str, conversation_id: &str, surface: &str, target: &str, decision: &str, rule: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO bot_gateway_audit_logs (id, bot_id, conversation_id, tool_or_surface, target_resource, gateway_decision, rule_matched, recorded_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![nid("aud"), bot_id, conversation_id, surface, target, decision, rule, now_ms()],
    )?;
    Ok(())
}

pub fn hold(conn: &Connection, thread_id: &str, turn_id: &str, bot: &BotFlags, kind: &str, prompt: &str, amount: Option<f64>, surface: &str, target: &str) -> Result<()> {
    let sentence = if kind == "wallet" {
        format!("{} wants to spend {target} on the sandbox wallet. Nothing moves until you approve.", bot.handle)
    } else {
        format!("{} wants to take an external action. Nothing is sent until you approve.", bot.handle)
    };
    let payload = json!({
        "approvalState": "pending",
        "botId": bot.id,
        "botHandle": bot.handle,
        "kind": kind,
        "prompt": prompt,
        "amountUsd": amount,
        "surface": surface,
        "target": target,
    });
    insert_step_in(conn, thread_id, turn_id, "system", &bot.handle, &sentence, "gateway_approval", &payload, 0)?;
    audit(conn, &bot.id, thread_id, surface, target, "held_for_approval", "fail_closed")?;
    Ok(())
}

pub fn note_stall(conn: &Connection, bot_id: &str, thread_id: &str, ms: i64) -> Result<()> {
    audit(conn, bot_id, thread_id, "agent.stream_stalled", &format!("{ms}ms"), "stalled", "AGENT_STALL_TIMEOUT_MS")?;
    Ok(())
}

pub fn touch_status(conn: &Connection, bot_id: &str, reply: &str) -> Result<()> {
    let line = clip_target(reply);
    if line.is_empty() {
        return Ok(());
    }
    conn.execute("UPDATE bot_profiles SET status_line=?1 WHERE id=?2", params![line, bot_id])?;
    Ok(())
}

pub fn set_takeover(conn: &Connection, bot_id: &str, on: bool) -> Result<()> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM bot_profiles WHERE id=?1", params![bot_id], |row| row.get(0))?;
    if n == 0 {
        return Err(err("profile not found"));
    }
    kv_set(conn, &takeover_key(bot_id), if on { "1" } else { "0" })?;
    let line = if on { "You have control of this computer" } else { "Ready for tasks" };
    conn.execute("UPDATE bot_profiles SET status_line=?1 WHERE id=?2", params![line, bot_id])?;
    Ok(())
}

pub fn create_group(conn: &Connection, home: &Path, title: &str, purpose: &str, mode: &str, members: &[String]) -> Result<String> {
    let mode = match mode {
        "parallel_swarm" | "lead_delegated" | "autonomous_handoff" => mode,
        _ => return Err(err("unknown coordination mode")),
    };
    let unique = unique_members(conn, members)?;
    if unique.len() < 2 || unique.len() > 8 {
        return Err(err("a group needs 2 to 8 bots"));
    }
    let handle = group_handle(title)?;
    let clash: i64 = conn.query_row("SELECT COUNT(*) FROM bot_groups WHERE group_handle=?1", params![handle], |row| row.get(0))?;
    if clash > 0 {
        return Err(err("that group name is already used"));
    }
    let id = nid("grp");
    let dir = home.join("bots").join("groups").join(&id).join("workspace");
    fs::create_dir_all(&dir)?;
    let lead = unique[0].clone();
    conn.execute(
        "INSERT INTO bot_groups (id, group_handle, title, purpose, coordination_mode, lead_bot_id, member_bot_ids_json, shared_workspace_dir, routine_schedule, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'',?9)",
        params![id, handle, title.trim(), purpose.trim(), mode, lead, json!(unique).to_string(), dir.display().to_string(), now_ms()],
    )?;
    Ok(id)
}

pub fn open_group(conn: &Connection, group_id: &str) -> Result<()> {
    let (handle, lead, members_json): (String, String, String) = conn.query_row(
        "SELECT group_handle, lead_bot_id, member_bot_ids_json FROM bot_groups WHERE id=?1",
        params![group_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).map_err(|_| err("group not found"))?;
    let existing: Option<String> = conn.query_row(
        "SELECT id FROM chat_threads WHERE group_id=?1 ORDER BY updated_at DESC LIMIT 1",
        params![group_id],
        |row| row.get(0),
    ).ok();
    let thread_id = if let Some(id) = existing {
        id
    } else {
        let members: Vec<String> = serde_json::from_str(&members_json).unwrap_or_default();
        let owner = if lead.is_empty() { members.first().cloned().unwrap_or_default() } else { lead };
        if owner.is_empty() {
            return Err(err("group has no bots"));
        }
        let id = nid("thread");
        conn.execute(
            "INSERT INTO chat_threads (id, bot_profile_id, title, status, compacted_context_capsule, is_pinned, updated_at, target_type, group_id, routine_schedule) VALUES (?1,?2,?3,'idle','',0,?4,'bot_group',?5,'')",
            params![id, owner, handle, now_ms(), group_id],
        )?;
        id
    };
    kv_set(conn, "active_thread", &thread_id)?;
    let owner: String = conn.query_row("SELECT bot_profile_id FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0))?;
    kv_set(conn, "active_profile", &owner)?;
    Ok(())
}

pub fn set_mode(conn: &Connection, group_id: &str, mode: &str) -> Result<()> {
    let mode = match mode {
        "parallel_swarm" | "lead_delegated" | "autonomous_handoff" => mode,
        _ => return Err(err("unknown coordination mode")),
    };
    let n = conn.execute("UPDATE bot_groups SET coordination_mode=?1 WHERE id=?2", params![mode, group_id])?;
    if n == 0 {
        return Err(err("group not found"));
    }
    Ok(())
}

pub fn set_routine(conn: &Connection, thread_id: &str, schedule: &str) -> Result<()> {
    arm_routine(conn, thread_id, schedule, "")
}

/// Store the schedule and the instruction the clock will replay.
/// An empty schedule clears the job. An empty job leaves a stored job as it is.
/// A non-empty job replaces that text, or adds one new requirement, without touching the timer.
pub fn arm_routine(conn: &Connection, thread_id: &str, schedule: &str, job: &str) -> Result<()> {
    db::require_thread(conn, thread_id)?;
    let schedule = schedule.trim();
    let group_id: String = conn.query_row("SELECT group_id FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0)).unwrap_or_default();
    if schedule.is_empty() {
        conn.execute(
            "UPDATE chat_threads SET routine_schedule='', routine_job='', routine_armed_at=0, routine_fired_at=0, updated_at=?1 WHERE id=?2",
            params![now_ms(), thread_id],
        )?;
        if !group_id.is_empty() {
            conn.execute("UPDATE bot_groups SET routine_schedule='' WHERE id=?1", params![group_id])?;
        }
        return Ok(());
    }
    let (old_schedule, old_job, old_armed): (String, String, i64) = conn.query_row(
        "SELECT routine_schedule, routine_job, routine_armed_at FROM chat_threads WHERE id=?1",
        params![thread_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let now = now_ms();
    let armed = if old_schedule != schedule || old_armed == 0 { now } else { old_armed };
    let fired_reset = old_schedule != schedule;
    let stored = if job.trim().is_empty() && old_job.trim().is_empty() {
        snapshot_job(conn, thread_id)?
    } else {
        apply_job(&old_job, job)
    };
    if fired_reset {
        conn.execute(
            "UPDATE chat_threads SET routine_schedule=?1, routine_job=?2, routine_armed_at=?3, routine_fired_at=0, updated_at=?4 WHERE id=?5",
            params![schedule, stored, armed, now, thread_id],
        )?;
    } else {
        conn.execute(
            "UPDATE chat_threads SET routine_schedule=?1, routine_job=?2, routine_armed_at=?3, updated_at=?4 WHERE id=?5",
            params![schedule, stored, armed, now, thread_id],
        )?;
    }
    if !group_id.is_empty() {
        conn.execute("UPDATE bot_groups SET routine_schedule=?1 WHERE id=?2", params![schedule, group_id])?;
    }
    Ok(())
}

/// Replace the stored instruction, or add one new requirement once.
/// Empty text, a greeting, and "thanks" leave a stored job unchanged.
/// shortcut: an addition is a line that starts with also, and, add, plus, or include; upgrade when a real edit should merge any sentence.
fn apply_job(stored: &str, incoming: &str) -> String {
    let stored_raw = stored.trim();
    let incoming_raw = incoming.trim();
    if incoming_raw.is_empty() || (!stored_raw.is_empty() && chatter(incoming_raw)) {
        return stored_raw.to_string();
    }
    if stored_raw.is_empty() {
        return incoming_raw.to_string();
    }
    let old = flat(stored_raw);
    let new = flat(incoming_raw);
    if old == new || new.contains(&old) {
        return incoming_raw.to_string();
    }
    if addition_line(incoming_raw) {
        if old.contains(&new) {
            return stored_raw.to_string();
        }
        return format!("{stored_raw}\n{incoming_raw}");
    }
    incoming_raw.to_string()
}

fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

fn addition_line(text: &str) -> bool {
    let mut lower = flat(text);
    for lead in ["please ", "can you ", "could you ", "just "] {
        if let Some(rest) = lower.strip_prefix(lead) {
            lower = rest.to_string();
            break;
        }
    }
    const HEADS: &[&str] = &[
        "also ", "and ", "add ", "plus ", "include ", "additionally ",
        "as well ", "along with ", "don't forget ", "do not forget ",
    ];
    HEADS.iter().any(|head| lower.starts_with(head))
}

fn chatter(text: &str) -> bool {
    if crate::coworker::is_greeting(&text.to_ascii_lowercase()) {
        return true;
    }
    const NOISE: &[&str] = &[
        "thanks", "thank you", "thx", "ty", "ok", "okay", "k", "got it", "cool", "nice", "great", "perfect", "yes", "no", "sure", "np", "done", "yep", "yeah", "alright", "sounds good",
    ];
    let trimmed = text.trim().trim_end_matches(['!', '?', '.', ',', ' ']).to_ascii_lowercase();
    NOISE.iter().any(|word| trimmed == *word)
}

/// The clock replays the stored job. A later "thanks" is not the job.
pub fn job_text(stored: &str, fallback: &str) -> String {
    let body = if stored.trim().is_empty() { fallback.trim() } else { stored.trim() };
    if body.is_empty() {
        String::new()
    } else {
        format!("Scheduled job. Do this again: {body}")
    }
}

pub fn routine_prompt(conn: &Connection, thread_id: &str) -> Result<String> {
    db::require_thread(conn, thread_id)?;
    let stored: String = conn.query_row("SELECT routine_job FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0)).unwrap_or_default();
    Ok(job_text(&stored, &fallback_prompt(conn, thread_id)?))
}

fn fallback_prompt(conn: &Connection, thread_id: &str) -> Result<String> {
    let saved: Option<String> = conn.query_row(
        "SELECT content_markdown FROM execution_steps WHERE thread_id=?1 AND role='user' ORDER BY created_at DESC LIMIT 1",
        params![thread_id],
        |row| row.get(0),
    ).ok();
    if let Some(text) = saved.filter(|text| !text.trim().is_empty()) {
        return Ok(text);
    }
    let group_id: String = conn.query_row("SELECT group_id FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0)).unwrap_or_default();
    if !group_id.is_empty() {
        let purpose: String = conn.query_row("SELECT purpose FROM bot_groups WHERE id=?1", params![group_id], |row| row.get(0)).unwrap_or_default();
        if !purpose.trim().is_empty() {
            return Ok(purpose);
        }
    }
    let title: String = conn.query_row("SELECT title FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0))?;
    Ok(title)
}

fn snapshot_job(conn: &Connection, thread_id: &str) -> Result<String> {
    let goal: String = conn.query_row("SELECT task_goal FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0)).unwrap_or_default();
    if !goal.trim().is_empty() {
        return Ok(goal.trim().to_string());
    }
    let mut stmt = conn.prepare("SELECT content_markdown FROM execution_steps WHERE thread_id=?1 AND role='user' AND action_type != 'turn_activity' ORDER BY created_at DESC LIMIT 12")?;
    let rows = stmt.query_map(params![thread_id], |row| row.get::<_, String>(0))?.collect::<std::result::Result<Vec<_>, _>>()?;
    for text in &rows {
        let trimmed = text.trim();
        if trimmed.chars().count() < 12 {
            continue;
        }
        if crate::coworker::is_greeting(&trimmed.to_ascii_lowercase()) {
            continue;
        }
        return Ok(trimmed.to_string());
    }
    if let Some(text) = rows.into_iter().find(|text| !text.trim().is_empty()) {
        return Ok(text.trim().to_string());
    }
    fallback_prompt(conn, thread_id)
}

pub fn read_task(conn: &Connection, thread_id: &str) -> (String, String, String) {
    conn.query_row(
        "SELECT task_status, task_goal, task_next FROM chat_threads WHERE id=?1",
        params![thread_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap_or_default()
}

pub fn write_task(conn: &Connection, thread_id: &str, status: &str, goal: &str, next: &str) -> Result<()> {
    let status = match status {
        "doing" | "blocked" | "waiting" | "done" | "" => status,
        _ => return Err(err("status is doing, blocked, waiting, or done")),
    };
    let (old_goal, old_next) = {
        let (_, goal, next) = read_task(conn, thread_id);
        (goal, next)
    };
    let goal = if goal.trim().is_empty() { old_goal } else { goal.trim().to_string() };
    let next = if status == "done" {
        String::new()
    } else if next.trim().is_empty() {
        old_next
    } else {
        next.trim().to_string()
    };
    conn.execute(
        "UPDATE chat_threads SET task_status=?1, task_goal=?2, task_next=?3, updated_at=?4 WHERE id=?5",
        params![status, goal, next, now_ms(), thread_id],
    )?;
    Ok(())
}

/// A real work turn opens a task. An open task keeps its goal. A greeting does not.
pub fn open_work(conn: &Connection, thread_id: &str, prompt: &str) -> Result<()> {
    let head = prompt.split("\n\nAttached files:").next().unwrap_or(prompt);
    let lower = head.trim().to_ascii_lowercase();
    if lower.is_empty() || crate::coworker::is_greeting(&lower) || (!crate::coworker::asks_for_work(&lower) && !crate::capabilities::video_request(&lower)) {
        return Ok(());
    }
    let (status, goal, _) = read_task(conn, thread_id);
    if matches!(status.as_str(), "doing" | "blocked" | "waiting") && !goal.trim().is_empty() {
        return Ok(());
    }
    let line = head.lines().next().unwrap_or(head).trim();
    let goal: String = line.chars().take(240).collect();
    write_task(conn, thread_id, "doing", goal.trim(), "Start this task.")
}

/// The standing note the model uses when it revises a scheduled job.
pub fn job_prompt(conn: &Connection, thread_id: &str) -> Option<String> {
    let (schedule, job): (String, String) = conn
        .query_row(
            "SELECT routine_schedule, routine_job FROM chat_threads WHERE id=?1",
            params![thread_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .ok()
        .unwrap_or_default();
    let schedule = schedule.trim();
    if schedule.is_empty() {
        return None;
    }
    let job = job.trim();
    let shown = if job.is_empty() { "(none yet)" } else { job };
    Some(format!(
        "Stored job ({schedule}): {shown}\nTo revise it, call schedule_routine with this same schedule. Pass the complete new instruction to replace this text. A line that only adds a requirement is added once. Omit job to keep this text."
    ))
}

pub fn task_prompt(conn: &Connection, thread_id: &str) -> Option<String> {
    let (status, goal, next) = read_task(conn, thread_id);
    if !matches!(status.as_str(), "doing" | "blocked" | "waiting") {
        return None;
    }
    let lower_goal = goal.to_ascii_lowercase();
    if !crate::coworker::question_only(&lower_goal) && crate::capabilities::video_request(&lower_goal) {
        if !crate::capabilities::video_has_subject(&lower_goal) {
            return Some(format!("Open task ({status}): {goal}\nThe user has not given a topic or script. If their latest message names what the video is about, render that MP4 with HyperFrames and deliver it with workspace_file action=deliver. If it does not, ask for the topic or script and do not invent one."));
        }
        return Some(format!("Open task ({status}): {goal}\nNext step: render the MP4 with HyperFrames and deliver it with workspace_file action=deliver.\nContinue until the MP4 is delivered; do not stop at lint or a plan."));
    }
    Some(format!("Open task ({status}): {goal}\nNext step: {next}\nContinue this task. A greeting does not close it."))
}

/// The model called set_task, so the turn must not overwrite that row.
pub fn settle_task(conn: &Connection, thread_id: &str, turn_id: &str, user_text: &str, checks_open: bool, missing: Option<&str>) -> Result<()> {
    let set: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM execution_steps WHERE thread_id=?1 AND turn_id=?2 AND role='tool' AND model_used='set_task'",
            params![thread_id, turn_id],
            |row| row.get(0),
        )
        .unwrap_or(0);
    if set > 0 {
        return Ok(());
    }
    let head = user_text.split("\n\nAttached files:").next().unwrap_or(user_text);
    let lower = head.trim().to_ascii_lowercase();
    if crate::coworker::is_greeting(&lower) {
        return Ok(());
    }
    let (_, existing, _) = read_task(conn, thread_id);
    let goal = if existing.trim().is_empty() {
        head.lines().next().unwrap_or(head).trim().chars().take(240).collect::<String>()
    } else {
        existing
    };
    if let Some(missing) = missing {
        return write_task(conn, thread_id, "blocked", &goal, missing);
    }
    if checks_open {
        return write_task(conn, thread_id, "done", &goal, "");
    }
    if crate::coworker::asks_for_work(&lower) {
        return write_task(conn, thread_id, "doing", &goal, "Turn ended. Continue if work remains.");
    }
    Ok(())
}

pub(crate) fn queue_assignment(conn: &Connection, thread_id: &str, bot_id: &str, goal: &str) -> Result<()> {
    let title: String = goal.trim().chars().take(36).collect();
    let title = if title.trim().is_empty() { "Assignment".to_string() } else { title };
    conn.execute(
        "INSERT INTO chat_threads (id, bot_profile_id, title, status, updated_at, task_status, task_goal, task_next) VALUES (?1,?2,?3,'queued',?4,'waiting',?5,'Waiting for the assignee to be available.')",
        params![thread_id, bot_id, title, now_ms(), goal],
    )?;
    Ok(())
}

pub fn teach(conn: &Connection, home: &Path, bot_id: &str, title: &str, notes: &str, url: &str) -> Result<String> {
    let n: i64 = conn.query_row("SELECT COUNT(*) FROM bot_profiles WHERE id=?1", params![bot_id], |row| row.get(0))?;
    if n == 0 {
        return Err(err("profile not found"));
    }
    let title = if title.trim().is_empty() { "Taught workflow".to_string() } else { title.trim().to_string() };
    let slug = {
        let raw = slugify(&title);
        if raw.is_empty() { "taught-workflow".to_string() } else { raw }
    };
    let body = format!("---\nname: {slug}\ndescription: Taught from a demonstration on this bot's computer.\n---\n\n# {title}\n\nURL: {url}\n\n{}\n", if notes.trim().is_empty() { "The person demonstrated this workflow and asked to save it." } else { notes.trim() });
    crate::capabilities::save_skill(conn, home, crate::capabilities::SkillDraft {
        id: String::new(),
        profile_id: bot_id.to_string(),
        slug: slug.clone(),
        title: title.clone(),
        description: clip_target(notes),
        slash_command: format!("/{slug}"),
        requires_tools: Vec::new(),
        platforms: vec!["windows".into(), "macos".into(), "linux".into()],
        body: body.clone(),
        files: Vec::new(),
    })?;
    let workspace: String = conn.query_row("SELECT workspace_dir FROM bot_profiles WHERE id=?1", params![bot_id], |row| row.get(0)).unwrap_or_default();
    if !workspace.trim().is_empty() {
        let path = Path::new(workspace.trim()).join("skills").join(&slug).join("SKILL.md");
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, &body)?;
    }
    if let Some(thread_id) = kv_get(conn, "active_thread")? {
        if db::require_thread(conn, &thread_id).is_ok() {
            let handle: String = conn.query_row("SELECT handle FROM bot_profiles WHERE id=?1", params![bot_id], |row| row.get(0)).unwrap_or_default();
            insert_step_in(
                conn,
                &thread_id,
                &nid("turn"),
                "assistant",
                &handle,
                &format!("Saved this demonstration as /{slug}. It is on this bot's skill list."),
                "message",
                &json!({"kind": "taught_skill", "slug": format!("/{slug}"), "url": url}),
                0,
            )?;
        }
    }
    Ok(format!("/{slug}"))
}

pub fn attach_names(conn: &Connection, home: &Path, bot_id: &str, skills: &str, plugins: &str) -> Result<()> {
    for token in split_list(skills) {
        let needle = token.trim_start_matches('/').to_ascii_lowercase();
        if needle.is_empty() {
            continue;
        }
        let view = crate::capabilities::view(conn, home, bot_id)?;
        if let Some(skill) = view.skills.iter().find(|skill| skill.slug.trim_start_matches('/').eq_ignore_ascii_case(&needle) || skill.slash_command.trim_start_matches('/').eq_ignore_ascii_case(&needle)) {
            let _ = crate::capabilities::toggle_skill(conn, home, &skill.id, bot_id, true);
        }
    }
    for token in split_list(plugins) {
        let needle = token.to_ascii_lowercase();
        let view = crate::capabilities::view(conn, home, bot_id)?;
        if let Some(plugin) = view.plugins.iter().find(|plugin| plugin.slug.eq_ignore_ascii_case(&needle) || plugin.name.eq_ignore_ascii_case(token)) {
            let _ = crate::capabilities::toggle_plugin_agent(conn, &plugin.id, bot_id, true);
        }
    }
    Ok(())
}

enum DecideNext {
    Done(String),
    Run { prompt: String, thread_id: String },
}

fn decide_locked(conn: &Connection, step_id: &str, approve: bool) -> Result<DecideNext> {
    let (thread_id, raw): (String, String) = conn.query_row(
        "SELECT thread_id, action_payload_json FROM execution_steps WHERE id=?1 AND action_type='gateway_approval'",
        params![step_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).map_err(|_| err("approval not found"))?;
    let mut payload: Value = serde_json::from_str(&raw).unwrap_or_else(|_| json!({}));
    if payload.get("approvalState").and_then(|value| value.as_str()) != Some("pending") {
        return Err(err("that approval is already decided"));
    }
    let bot_id = payload.get("botId").and_then(|value| value.as_str()).unwrap_or("").to_string();
    let surface = payload.get("surface").and_then(|value| value.as_str()).unwrap_or("gateway").to_string();
    let target = payload.get("target").and_then(|value| value.as_str()).unwrap_or("").to_string();
    let kind = payload.get("kind").and_then(|value| value.as_str()).unwrap_or("external").to_string();
    let prompt = payload.get("prompt").and_then(|value| value.as_str()).unwrap_or("").to_string();
    let amount = payload.get("amountUsd").and_then(|value| value.as_f64());
    if !approve {
        payload["approvalState"] = json!("declined");
        conn.execute("UPDATE execution_steps SET action_payload_json=?1 WHERE id=?2", params![payload.to_string(), step_id])?;
        audit(conn, &bot_id, &thread_id, &surface, &target, "denied_by_rule", "user_deny")?;
        insert_step_in(conn, &thread_id, &nid("turn"), "assistant", "gateway", "Declined. A deny rule was saved for this action.", "message", &json!({}), 0)?;
        return Ok(DecideNext::Done("Declined. A deny rule was saved.".into()));
    }
    payload["approvalState"] = json!("approved");
    conn.execute("UPDATE execution_steps SET action_payload_json=?1 WHERE id=?2", params![payload.to_string(), step_id])?;
    audit(conn, &bot_id, &thread_id, &surface, &target, "allowed", "user_approve")?;
    kv_set(conn, "active_thread", &thread_id)?;
    if kind == "wallet" {
        let Some(amount) = amount else {
            return Err(err("the held spend has no amount"));
        };
        let native = format!("${amount:.2}");
        let note = match crate::wallet::settle(conn, &bot_id, "crypto_x402", amount, &native, "agent-request", &prompt, "agent", "x402", None, "spend") {
            Ok(note) => note,
            Err(error) => error.0,
        };
        insert_step_in(conn, &thread_id, &nid("turn"), "tool", "policy-gate", &note, "wallet_tx", &json!({"note": note, "amountUsd": amount, "rail": "crypto_x402"}), 1)?;
        return Ok(DecideNext::Done(note));
    }
    kv_set(conn, &format!("skip_gate:{thread_id}"), "1")?;
    Ok(DecideNext::Run { prompt, thread_id })
}

pub fn decide(state: &crate::AppState, step_id: &str, approve: bool, secrets: &std::collections::HashMap<String, String>, provider: Option<&str>, model: Option<&str>, effort: Option<&str>) -> Result<String> {
    let next = {
        let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
        decide_locked(&conn, step_id, approve)?
    };
    match next {
        DecideNext::Done(note) => Ok(note),
        DecideNext::Run { prompt, thread_id } => {
            let result = crate::agent::dispatch(state, &prompt, secrets, provider, model, effort, &[], None, None, None, None);
            if result.is_err() {
                let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
                let _ = crate::db::kv_set(&conn, &format!("skip_gate:{thread_id}"), "");
            }
            result
        }
    }
}

fn takeover_key(id: &str) -> String {
    format!("takeover:{id}")
}

fn member_ids(conn: &Connection, thread_id: &str) -> Result<Vec<String>> {
    Ok(group_of_thread(conn, thread_id)?.map(|(_, _, members)| members).unwrap_or_default())
}

fn group_of_thread(conn: &Connection, thread_id: &str) -> Result<Option<(String, String, Vec<String>)>> {
    let row: Option<(String, String)> = conn.query_row(
        "SELECT target_type, group_id FROM chat_threads WHERE id=?1",
        params![thread_id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).ok();
    let Some((target, group_id)) = row else {
        return Ok(None);
    };
    if target != "bot_group" || group_id.is_empty() {
        return Ok(None);
    }
    let found: Option<(String, String, String)> = conn.query_row(
        "SELECT coordination_mode, lead_bot_id, member_bot_ids_json FROM bot_groups WHERE id=?1",
        params![group_id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).ok();
    let Some((mode, lead, raw)) = found else {
        return Ok(None);
    };
    let members = serde_json::from_str(&raw).unwrap_or_default();
    Ok(Some((mode, lead, members)))
}

fn unique_members(conn: &Connection, members: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for id in members {
        let id = id.trim();
        if id.is_empty() || out.iter().any(|seen: &String| seen == id) {
            continue;
        }
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM bot_profiles WHERE id=?1", params![id], |row| row.get(0))?;
        if n == 0 {
            return Err(err("a selected bot no longer exists"));
        }
        out.push(id.to_string());
    }
    Ok(out)
}

fn group_handle(title: &str) -> Result<String> {
    let raw = title.trim().trim_start_matches('#').trim();
    let slug = slugify(raw);
    if slug.is_empty() {
        return Err(err("a group needs a name"));
    }
    Ok(format!("#{slug}"))
}

fn slugify(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    out.trim_matches('-').chars().take(40).collect()
}

fn split_list(value: &str) -> Vec<&str> {
    value.split([',', '\n']).map(str::trim).filter(|token| !token.is_empty()).collect()
}

fn list_workspace(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    let Ok(read) = fs::read_dir(dir) else {
        return names;
    };
    for entry in read.flatten() {
        if names.len() >= 24 {
            break;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        names.push(name);
    }
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn temp_db() -> (std::path::PathBuf, Connection) {
        // Two tests can start inside the same millisecond; the sequence number
        // keeps their temp homes (and state.db files) from colliding.
        use std::sync::atomic::{AtomicU32, Ordering};
        static SEQ: AtomicU32 = AtomicU32::new(0);
        let unique = SEQ.fetch_add(1, Ordering::SeqCst);
        let home = std::env::temp_dir().join(format!("ronic-bots-{}-{}-{}", std::process::id(), now_ms(), unique));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let conn = db::open(&home.join("state.db")).unwrap();
        db::migrate(&conn).unwrap();
        db::seed_if_empty(&conn, &home).unwrap();
        (home, conn)
    }

    fn bot(conn: &Connection, id: &str, handle: &str) {
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, created_at) VALUES (?1,?2,?2,'NW','soul','prov_ollama','prov_gemini','prov_openrouter',1)",
            params![id, handle],
        ).unwrap();
    }

    #[test]
    fn factory_model_lanes_reset_to_none_until_a_key_exists() {
        let (_home, conn) = temp_db();
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, created_at) VALUES ('bot_stamp','@stamp','Stamp','NW','soul','prov_claude','prov_gemini','prov_openrouter',1)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, engine_kind, created_at) VALUES ('bot_bound','@bound','Bound','NW','soul','botprov_grok','prov_gemini','prov_openrouter','openai_api',1)",
            [],
        ).unwrap();
        db::clear_factory_model_lanes(&conn).unwrap();
        let stamp: (String, String, String) = conn.query_row(
            "SELECT primary_account_id, long_context_account_id, fallback_account_id FROM bot_profiles WHERE id='bot_stamp'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(stamp, ("".into(), "".into(), "".into()));
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, created_at) VALUES ('bot_local','@local','Local','NW','soul','prov_ollama','prov_gemini','prov_openrouter',1)",
            [],
        ).unwrap();
        db::clear_factory_model_lanes(&conn).unwrap();
        let local: (String, String, String) = conn.query_row(
            "SELECT primary_account_id, long_context_account_id, fallback_account_id FROM bot_profiles WHERE id='bot_local'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(local, ("prov_ollama".into(), "".into(), "".into()));
        let bound: (String, String, String) = conn.query_row(
            "SELECT primary_account_id, long_context_account_id, fallback_account_id FROM bot_profiles WHERE id='bot_bound'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).unwrap();
        assert_eq!(bound.0, "botprov_grok");
        assert_eq!(bound.1, "");
        assert_eq!(bound.2, "");
        conn.execute("UPDATE provider_accounts SET has_secret = 1 WHERE id = 'prov_claude'", []).unwrap();
        conn.execute(
            "UPDATE bot_profiles SET primary_account_id='prov_claude', long_context_account_id='prov_gemini', fallback_account_id='prov_openrouter' WHERE id='bot_stamp'",
            [],
        ).unwrap();
        db::clear_factory_model_lanes(&conn).unwrap();
        let kept: String = conn.query_row("SELECT primary_account_id FROM bot_profiles WHERE id='bot_stamp'", [], |row| row.get(0)).unwrap();
        assert_eq!(kept, "prov_claude");
    }

    #[test]
    fn cloud_bot_engine_columns_round_trip() {
        let (_home, conn) = temp_db();
        bot(&conn, "bot_x", "@grokbot");
        conn.execute(
            "UPDATE bot_profiles SET engine_kind = 'openai_api', api_base = 'https://api.x.ai/v1', api_model = 'grok-4', primary_account_id = 'botprov_grokbot', run_status = 'ready', status_line = 'Live endpoint · grok-4' WHERE id = 'bot_x'",
            [],
        ).unwrap();
        let flags = flags(&conn, "bot_x").unwrap();
        assert_eq!(flags.engine_kind, "openai_api");
        assert_eq!(flags.api_model, "grok-4");
        assert_eq!(flags.primary, "botprov_grokbot");
        let (kind, base, model): (String, String, String) = conn
            .query_row("SELECT engine_kind, api_base, api_model FROM bot_profiles WHERE id = 'bot_x'", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap();
        assert_eq!((kind.as_str(), base.as_str(), model.as_str()), ("openai_api", "https://api.x.ai/v1", "grok-4"));
    }

    #[test]
    fn a_video_task_prompt_names_the_video_next_step() {
        let (_home, conn) = temp_db();
        bot(&conn, "bot_v", "@video");
        conn.execute(
            "INSERT INTO chat_threads (id, bot_profile_id, title, active_model_override_id, status, compacted_context_capsule, is_pinned, updated_at) VALUES ('thread_v','bot_v','Video','','blocked','',0,1)",
            [],
        ).unwrap();
        write_task(&conn, "thread_v", "blocked", "generate a launch video", "a schedule on this chat; a workflow; a file diff").unwrap();
        let prompt = task_prompt(&conn, "thread_v").unwrap();
        assert!(prompt.contains("render the MP4"), "{prompt}");
        assert!(!prompt.contains("a schedule on this chat"), "{prompt}");
        write_task(&conn, "thread_v", "blocked", "create a video using hyperframes", "render it").unwrap();
        let waiting = task_prompt(&conn, "thread_v").unwrap();
        assert!(waiting.contains("topic or script"), "{waiting}");
        assert!(!waiting.contains("render the MP4"), "{waiting}");
        write_task(&conn, "thread_v", "blocked", "fix the login bug", "run the tests").unwrap();
        let prompt = task_prompt(&conn, "thread_v").unwrap();
        assert!(prompt.contains("run the tests"), "{prompt}");
    }

    #[test]
    fn group_handoff_and_wallet_hold() {
        let (home, conn) = temp_db();
        bot(&conn, "bot_a", "@alpha");
        bot(&conn, "bot_b", "@beta");
        let id = create_group(&conn, &home, "Launch squad", "Ship the patch", "autonomous_handoff", &["bot_a".into(), "bot_b".into()]).unwrap();
        open_group(&conn, &id).unwrap();
        let thread: String = kv_get(&conn, "active_thread").unwrap().unwrap();
        let flags = flags(&conn, "bot_a").unwrap();
        assert!(flags.require_wallet);
        hold(&conn, &thread, "turn", &flags, "wallet", "pay $12", Some(12.0), "wallet.x402", "$12.00").unwrap();
        let pending: String = conn.query_row("SELECT action_payload_json FROM execution_steps WHERE action_type='gateway_approval'", [], |row| row.get(0)).unwrap();
        assert!(pending.contains("pending"));
        let step_id: String = conn.query_row("SELECT id FROM execution_steps WHERE action_type='gateway_approval'", [], |row| row.get(0)).unwrap();
        let note = decide_locked(&conn, &step_id, false).unwrap();
        let DecideNext::Done(note) = note else {
            panic!("a decline must not start a model turn");
        };
        assert!(note.contains("deny"));
        assert!(is_denied(&conn, "bot_a", "wallet.x402", "$12.00").unwrap());
        let next = next_member(&conn, &thread, "bot_a", &["bot_a".into()]).unwrap().unwrap();
        assert_eq!(next.handle, "@beta");
        assert!(external_action("submit the checkout form"));
        assert!(!external_action("summarize the docs"));
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn a_later_thanks_does_not_replace_the_stored_job() {
        assert!(job_text("Check the build", "thanks").contains("Check the build"));
        assert!(!job_text("Check the build", "thanks").contains("thanks"));
        assert!(job_text("", "thanks").contains("thanks"));
        let (home, conn) = temp_db();
        bot(&conn, "bot_a", "@alpha");
        conn.execute(
            "INSERT INTO chat_threads (id, bot_profile_id, title, status, updated_at) VALUES ('th1','bot_a','Chat','idle',1)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO execution_steps (id, thread_id, role, content_markdown, action_type, created_at) VALUES ('s1','th1','user','Check the build and report failures','message',1)",
            [],
        ).unwrap();
        arm_routine(&conn, "th1", "daily 08:00", "").unwrap();
        conn.execute(
            "INSERT INTO execution_steps (id, thread_id, role, content_markdown, action_type, created_at) VALUES ('s2','th1','user','thanks','message',2)",
            [],
        ).unwrap();
        arm_routine(&conn, "th1", "daily 08:00", "").unwrap();
        let prompt = routine_prompt(&conn, "th1").unwrap();
        assert!(prompt.contains("Check the build"), "{prompt}");
        assert!(!prompt.contains("thanks"), "{prompt}");
        conn.execute("UPDATE chat_threads SET routine_fired_at=77 WHERE id='th1'", []).unwrap();
        arm_routine(&conn, "th1", "daily 08:00", "thanks").unwrap();
        arm_routine(&conn, "th1", "daily 08:00", "also check the logs").unwrap();
        arm_routine(&conn, "th1", "daily 08:00", "also check the logs").unwrap();
        let job: String = conn.query_row("SELECT routine_job FROM chat_threads WHERE id='th1'", [], |row| row.get(0)).unwrap();
        assert_eq!(job, "Check the build and report failures\nalso check the logs");
        let fired: i64 = conn.query_row("SELECT routine_fired_at FROM chat_threads WHERE id='th1'", [], |row| row.get(0)).unwrap();
        assert_eq!(fired, 77);
        arm_routine(&conn, "th1", "daily 08:00", "Check the build and report failures, and check the logs and the wallet").unwrap();
        let job: String = conn.query_row("SELECT routine_job FROM chat_threads WHERE id='th1'", [], |row| row.get(0)).unwrap();
        assert_eq!(job, "Check the build and report failures, and check the logs and the wallet");
        let fired: i64 = conn.query_row("SELECT routine_fired_at FROM chat_threads WHERE id='th1'", [], |row| row.get(0)).unwrap();
        assert_eq!(fired, 77);
        assert_eq!(
            apply_job("Check the deploy", "Check the deploy and the logs"),
            "Check the deploy and the logs"
        );
        assert_eq!(apply_job("Check the deploy", ""), "Check the deploy");
        arm_routine(&conn, "th1", "", "").unwrap();
        let job: String = conn.query_row("SELECT routine_job FROM chat_threads WHERE id='th1'", [], |row| row.get(0)).unwrap();
        assert!(job.is_empty());
        let _ = fs::remove_dir_all(&home);
    }
}
