//! Chief Officer delegation.
//!
//! A chief can assign work to any other bot. A group manager can assign work
//! only to members of that group. Contracts stay in progress until the owner
//! attests them. The stored commitment is a SHA-256 of the scoped sub-goal.

use crate::db::{kv_get, kv_set};
use crate::error::{err, Result};
use crate::models::{CommandResult, DelegationContract, DelegationReport};
use crate::util::{nid, now_ms};
use crate::AppState;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use tauri::{Emitter, State};

const CHIEF_KEY: &str = "chief_bot_id";
const REPORTS_KEY: &str = "team_reports";
const VERIFIER: &str = "The owner attests this sub-goal is done. It stays in progress until then.";
const HEAVY: &[&str] = &["refactor", "audit", "security", "payroll", "architecture", "migrate", "concurrency", "race", "ledger", "invariant"];
const MEDIUM: &[&str] = &["test", "verify", "patch", "fix", "bug", "implement", "review"];
const LIGHT: &[&str] = &["format", "csv", "json", "rename", "summary", "summarize", "list", "reformat"];
const OR_VERBS: &[&str] = &["lock", "convert", "send", "pay", "patch", "skip", "approve", "reject", "delete", "transfer", "withdraw", "rebalance", "merge"];

#[derive(Clone)]
pub struct BotRef {
    pub id: String,
    pub handle: String,
    pub role: String,
    pub soul: String,
    pub allow_computer_use: bool,
    pub allow_browser_use: bool,
    pub allow_code_exec: bool,
    pub allow_file_write: bool,
    pub primary_account_id: String,
    pub long_context_account_id: String,
    pub fallback_account_id: String,
    pub engine_kind: String,
}

#[derive(Clone)]
pub struct GroupRef {
    pub id: String,
    pub handle: String,
    pub name: String,
    pub manager_id: String,
    pub member_ids: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PlannedContract {
    pub assignee_id: String,
    pub sub_goal: String,
    pub complexity: i64,
    pub routed_endpoint: String,
    pub cost_tier: String,
    pub scopes: Vec<String>,
    pub verifier_rule: String,
    pub requires_human: bool,
    pub status: String,
    pub friction_reason: String,
}

#[derive(Debug)]
pub struct PlanOutcome {
    pub scope_label: String,
    pub plans: Vec<PlannedContract>,
}

pub struct DispatchOutcome {
    pub toast: String,
    pub card: String,
    pub contract_ids: Vec<String>,
}

#[derive(Clone)]
pub struct CardRow {
    pub issuer_handle: String,
    pub assignee_handle: String,
    pub sub_goal: String,
    pub status: String,
    pub cost_tier: String,
    pub routed_endpoint: String,
    pub commitment: String,
    pub friction_reason: String,
    pub scopes: Vec<String>,
}

#[derive(Debug)]
pub struct MobileRoute {
    pub issuer_id: String,
    pub group_id: String,
    pub objective: String,
    pub scope_label: String,
}

#[derive(Debug)]
pub enum PhoneCallback {
    Attest(String),
    Resolve { id: String, note: String },
}

pub fn score_complexity(text: &str) -> i64 {
    let lower = text.to_lowercase();
    let heavy_hits = HEAVY.iter().filter(|word| lower.contains(*word)).count();
    let medium = MEDIUM.iter().any(|word| lower.contains(*word));
    let light = LIGHT.iter().any(|word| lower.contains(*word));
    let mut score: i64 = 20;
    if heavy_hits > 0 {
        score += 30;
    }
    if heavy_hits >= 2 {
        score += 20;
    }
    if medium {
        score += 15;
    }
    if light && heavy_hits == 0 {
        score -= 15;
    }
    if text.chars().count() > 180 {
        score += 8;
    }
    score.clamp(1, 100)
}

pub fn friction_reason(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.chars().count() < 12 {
        return Some("Objective is too short to grade. Say what finished work looks like.".into());
    }
    let lower = trimmed.to_lowercase();
    if has_or_choice(&lower) {
        return Some("The objective offers two actions. Name one before a bot runs it.".into());
    }
    if currency_kinds(&lower) >= 2 && !has_rate_instruction(&lower) {
        return Some("Two currencies are named and no rate or lock is specified.".into());
    }
    if asks_to_move_money(&lower) {
        return Some("This asks a bot to move money. Confirm the amount in the workspace before it runs.".into());
    }
    None
}

pub fn split_clauses(text: &str) -> Vec<String> {
    let mut clauses = Vec::new();
    for line in text.split(['\n', '\r', ';']) {
        for part in split_and(line) {
            let part = part.trim();
            if !part.is_empty() {
                clauses.push(part.to_string());
            }
        }
    }
    clauses.truncate(8);
    clauses
}

pub fn verify_delegation_authority(issuer_id: &str, is_chief: bool, assignee_id: &str, group: Option<&GroupRef>) -> std::result::Result<(), String> {
    if assignee_id.trim().is_empty() {
        return Err("Missing assignee.".into());
    }
    if is_chief {
        return Ok(());
    }
    let group = group.ok_or_else(|| format!("AUTHORITY DENIED: {issuer_id} is not the chief officer and no group was given."))?;
    if group.manager_id != issuer_id {
        return Err(format!("AUTHORITY DENIED: this bot is not the manager of {}.", group.name));
    }
    if !group.member_ids.iter().any(|id| id == assignee_id) {
        return Err(format!("SCOPE VIOLATION: the manager of {} can only assign bots in that group.", group.name));
    }
    Ok(())
}

/// A thread this long prefers the long-context lane when that lane is set.
pub const LONG_CONTEXT_CHARS: usize = 32_000;

/// Empty, "none", and "unassigned" are the same unset lane.
pub fn lane_id(value: &str) -> &str {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") || trimmed == "unassigned" {
        ""
    } else {
        trimmed
    }
}

pub fn first_lane(lanes: &[&str]) -> String {
    for lane in lanes {
        let id = lane_id(lane);
        if !id.is_empty() {
            return id.to_string();
        }
    }
    String::new()
}

pub fn route_account(score: i64, bot: &BotRef) -> (String, String) {
    let primary = bot.primary_account_id.as_str();
    let long_context = bot.long_context_account_id.as_str();
    let fallback = bot.fallback_account_id.as_str();
    let (lanes, tier) = if score < 35 {
        ([fallback, primary, long_context], "lightweight")
    } else if score < 70 {
        ([primary, fallback, long_context], "balanced")
    } else {
        ([long_context, primary, fallback], "heavy")
    };
    let route = if matches!(bot.engine_kind.as_str(), "openai_api" | "subscription") {
        lane_id(primary).to_string()
    } else {
        first_lane(&lanes)
    };
    (route, tier.into())
}

/// Live turn: long context only after the thread grows. A single set lane is used for every turn.
pub fn pick_turn_account(primary: &str, long_context: &str, fallback: &str, context_chars: usize) -> String {
    if context_chars >= LONG_CONTEXT_CHARS {
        first_lane(&[long_context, primary, fallback])
    } else {
        first_lane(&[primary, fallback, long_context])
    }
}

pub fn scopes_for(bot: &BotRef) -> Vec<String> {
    let mut scopes = vec!["read:assigned_subgoal".into(), "deny:vault_secrets".into(), "deny:wallet_spend".into()];
    if bot.allow_code_exec {
        scopes.push("exec:code".into());
    }
    if bot.allow_browser_use {
        scopes.push("use:browser".into());
    }
    if bot.allow_computer_use {
        scopes.push("use:computer".into());
    }
    if bot.allow_file_write {
        scopes.push("write:bot_workspace".into());
    }
    scopes
}

pub fn execution_commitment(contract_id: &str, sub_goal: &str, scopes: &[String]) -> String {
    let mut payload = String::new();
    payload.push_str("ronic-delegation-v1\n");
    payload.push_str(contract_id);
    payload.push('\n');
    payload.push_str(sub_goal);
    payload.push('\n');
    for scope in scopes {
        payload.push_str(scope);
        payload.push('\n');
    }
    let digest = Sha256::digest(payload.as_bytes());
    format!("commit_sha256:{digest:x}")
}

pub fn plan_delegation(objective: &str, issuer_id: &str, chief_id: &str, group: Option<&GroupRef>, bots: &[BotRef], assignee: Option<&str>) -> std::result::Result<PlanOutcome, String> {
    let text = objective.trim();
    if text.is_empty() {
        return Err("Write an objective first.".into());
    }
    if text.chars().count() > 4000 {
        return Err("That objective is too long.".into());
    }
    let scoped = group.is_some();
    if !scoped && chief_id.is_empty() {
        return Err("Appoint a chief officer first.".into());
    }
    if !scoped && issuer_id != chief_id {
        return Err("Only the chief officer can delegate across the workspace.".into());
    }
    if let Some(group) = group {
        if group.manager_id != issuer_id {
            return Err(format!("AUTHORITY DENIED: this bot is not the manager of {}.", group.name));
        }
    }
    if !bots.iter().any(|bot| bot.id == issuer_id) {
        return Err("That bot does not exist.".into());
    }

    let assignee = assignee.map(str::trim).filter(|id| !id.is_empty());
    let candidates: Vec<&BotRef> = if let Some(target) = assignee {
        let bot = bots.iter().find(|bot| bot.id == target).ok_or_else(|| "That bot does not exist.".to_string())?;
        if !scoped && bot.id == issuer_id {
            return Err("Pick a different bot to delegate to.".into());
        }
        vec![bot]
    } else if let Some(group) = group {
        bots.iter().filter(|bot| group.member_ids.iter().any(|id| id == &bot.id)).collect()
    } else {
        bots.iter().filter(|bot| bot.id != issuer_id).collect()
    };
    if candidates.is_empty() {
        return Err(if scoped { "This group has no member bots.".into() } else { "The chief needs at least one other bot to delegate to.".into() });
    }
    for bot in &candidates {
        verify_delegation_authority(issuer_id, !scoped, &bot.id, group)?;
    }

    let whole = friction_reason(text);
    let clauses = if assignee.is_some() || whole.is_some() { vec![text.to_string()] } else { split_clauses(text) };
    if clauses.is_empty() {
        return Err("Write an objective first.".into());
    }
    let assigned = assign_clauses(&clauses, &candidates);
    let scope_label = group.map(|item| format!("GROUP: {}", item.name)).unwrap_or_else(|| "GLOBAL".into());
    let plans = assigned
        .into_iter()
        .map(|(clause, bot)| {
            let reason = friction_reason(&clause);
            let complexity = score_complexity(&clause);
            let (endpoint, tier) = route_account(complexity, bot);
            PlannedContract {
                assignee_id: bot.id.clone(),
                sub_goal: clause.clone(),
                complexity,
                routed_endpoint: if endpoint.is_empty() { "unassigned".into() } else { endpoint },
                cost_tier: tier,
                scopes: scopes_for(bot),
                verifier_rule: VERIFIER.into(),
                requires_human: reason.is_some() || needs_human(&clause),
                status: if reason.is_some() { "friction_challenged".into() } else { "in_progress".into() },
                friction_reason: reason.unwrap_or_default(),
            }
        })
        .collect::<Vec<_>>();
    Ok(PlanOutcome { scope_label, plans })
}

pub fn delegation_toast(plans: &[PlannedContract]) -> String {
    let noun = if plans.len() == 1 { "contract" } else { "contracts" };
    let waiting = plans.iter().filter(|plan| plan.status == "friction_challenged").count();
    if waiting > 0 {
        format!("Delegated {} {noun}. {waiting} need a decision before they run.", plans.len())
    } else {
        format!("Delegated {} {noun}. They stay in progress until you attest them.", plans.len())
    }
}

pub fn route_mobile(text: &str, chief_id: &str, groups: &[GroupRef], bots: &[BotRef]) -> std::result::Result<MobileRoute, String> {
    let raw = text.trim();
    let trimmed = match raw.strip_prefix("/chief") {
        Some(rest) if rest.is_empty() || rest.starts_with(|ch: char| ch.is_whitespace()) => rest.trim(),
        _ => raw,
    };
    if trimmed.is_empty() {
        return Err("Write an objective first.".into());
    }
    let first = trimmed.split_whitespace().next().unwrap_or("");
    let rest = trimmed[first.len()..].trim();
    if first.starts_with('#') {
        let group = find_group(first, groups).ok_or_else(|| format!("No group matches {first}."))?;
        let objective = if rest.is_empty() { trimmed.to_string() } else { rest.to_string() };
        return Ok(MobileRoute { issuer_id: group.manager_id.clone(), group_id: group.id.clone(), objective, scope_label: format!("GROUP: {}", group.name) });
    }
    if first.starts_with('@') {
        let bot = bots.iter().find(|item| same_handle(&item.handle, first)).ok_or_else(|| format!("No bot matches {first}."))?;
        let led: Vec<&GroupRef> = groups.iter().filter(|group| group.manager_id == bot.id).collect();
        if let Some(group) = led.first() {
            return Ok(MobileRoute {
                issuer_id: bot.id.clone(),
                group_id: group.id.clone(),
                objective: if rest.is_empty() { trimmed.to_string() } else { rest.to_string() },
                scope_label: format!("GROUP: {}", group.name),
            });
        }
        if bot.id == chief_id {
            return Ok(MobileRoute { issuer_id: chief_id.to_string(), group_id: String::new(), objective: if rest.is_empty() { trimmed.to_string() } else { rest.to_string() }, scope_label: "GLOBAL".into() });
        }
        return Err("That bot is not the chief officer or a group manager.".into());
    }
    if chief_id.is_empty() {
        return Err("Appoint a chief officer before sending a workspace command.".into());
    }
    Ok(MobileRoute { issuer_id: chief_id.to_string(), group_id: String::new(), objective: trimmed.to_string(), scope_label: "GLOBAL".into() })
}

pub fn authorize_mobile(connected: bool, channel_id: &str, stored_owner: &str, sender_id: &str) -> std::result::Result<(), String> {
    authorize_mobile_with_display(connected, channel_id, stored_owner, sender_id, "")
}

/// Numeric ids match as written. An owner saved as @username also matches the
/// platform display string, for example "Hari (@harish_g_9449)".
pub fn owner_matches(stored_owner: &str, sender_id: &str, sender_display: &str) -> bool {
    let stored = stored_owner.trim();
    if stored.is_empty() {
        return false;
    }
    let stored_key = stored.trim_start_matches('@').to_ascii_lowercase();
    let sender = sender_id.trim();
    if !sender.is_empty()
        && (sender.eq_ignore_ascii_case(stored) || sender.trim_start_matches('@').eq_ignore_ascii_case(&stored_key))
    {
        return true;
    }
    username_in_display(sender_display).is_some_and(|user| user.eq_ignore_ascii_case(&stored_key))
}

/// Only the trailing `(@username)` this app appends from the platform username field.
fn username_in_display(display: &str) -> Option<&str> {
    let trimmed = display.trim_end();
    let start = trimmed.rfind("(@")?;
    if start > 0 && !trimmed.as_bytes().get(start - 1).is_some_and(|byte| byte.is_ascii_whitespace()) {
        return None;
    }
    let rest = &trimmed[start + 2..];
    let end = rest.find(')')?;
    if end + 1 != rest.len() {
        return None;
    }
    let name = &rest[..end];
    if name.len() >= 4 && name.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_') {
        Some(name)
    } else {
        None
    }
}

pub fn authorize_mobile_with_display(
    connected: bool,
    channel_id: &str,
    stored_owner: &str,
    sender_id: &str,
    sender_display: &str,
) -> std::result::Result<(), String> {
    if !connected {
        return Err(format!("BLOCKED: Messaging channel '{channel_id}' is not connected. Connect it first."));
    }
    if stored_owner.trim().is_empty() {
        return Err("BLOCKED: This channel has no allowlisted owner. Connect it again and set an owner id.".into());
    }
    if !owner_matches(stored_owner, sender_id, sender_display) {
        return Err("UNAUTHORIZED: Sender ID does not match the allowlisted owner.".into());
    }
    Ok(())
}

pub fn parse_callback(callback: &str) -> std::result::Result<PhoneCallback, String> {
    let raw = callback.trim();
    if let Some(rest) = raw.strip_prefix("attest:") {
        let id = rest.trim();
        if id.is_empty() {
            return Err("Missing contract id.".into());
        }
        return Ok(PhoneCallback::Attest(id.to_string()));
    }
    if let Some(rest) = raw.strip_prefix("resolve:") {
        let (id, note) = rest.split_once(':').unwrap_or((rest, ""));
        let id = id.trim();
        let note = note.trim();
        if id.is_empty() || note.chars().count() < 8 {
            return Err("A resolve callback needs a contract id and a clarification.".into());
        }
        return Ok(PhoneCallback::Resolve { id: id.to_string(), note: note.to_string() });
    }
    Err("That phone button is not a delegation action.".into())
}

pub fn executive_card(commander: &str, scope: &str, objective: &str, rows: &[CardRow]) -> String {
    let mut lines = vec![
        "RONIC OS — Executive report".to_string(),
        format!("Commander: {commander}"),
        format!("Scope: {scope}"),
        format!("Objective: {objective}"),
        String::new(),
    ];
    for (index, row) in rows.iter().enumerate() {
        lines.push(format!("{}. {} → {}", index + 1, row.issuer_handle, row.assignee_handle));
        lines.push(format!("   {}", row.sub_goal));
        lines.push(format!("   Status: {} · {} · {}", row.status, row.cost_tier, row.routed_endpoint));
        lines.push(format!("   Commitment: {}", row.commitment));
        lines.push(format!("   Permissions: {}", row.scopes.join(", ")));
        if !row.friction_reason.is_empty() {
            lines.push(format!("   Needs a decision: {}", row.friction_reason));
        }
    }
    let waiting = rows.iter().filter(|row| row.status == "friction_challenged").count();
    let open = rows.iter().filter(|row| row.status == "in_progress").count();
    lines.push(String::new());
    lines.push(format!("{open} in progress, {waiting} waiting on you. Nothing is marked done until you attest it."));
    let card = lines.join("\n");
    if card.chars().count() > 3500 {
        let mut cut = String::new();
        for ch in card.chars().take(3400) {
            cut.push(ch);
        }
        cut.push_str("\n…");
        cut
    } else {
        card
    }
}

pub fn load_view(conn: &Connection) -> Result<(String, Vec<DelegationContract>, Vec<DelegationReport>)> {
    let mut chief = kv_get(conn, CHIEF_KEY)?.unwrap_or_default();
    if !chief.is_empty() {
        let live: i64 = conn.query_row("SELECT COUNT(*) FROM bot_profiles WHERE id=?1", params![chief], |row| row.get(0))?;
        if live == 0 {
            kv_set(conn, CHIEF_KEY, "")?;
            chief.clear();
        }
    }
    let contracts = load_contracts(conn)?;
    let reports = load_reports(conn)?;
    Ok((chief, contracts, reports))
}

pub fn appoint_chief(conn: &Connection, bot_id: &str) -> Result<String> {
    let bot_id = bot_id.trim();
    if bot_id.is_empty() {
        kv_set(conn, CHIEF_KEY, "")?;
        return Ok("Chief officer cleared.".into());
    }
    let count: i64 = conn.query_row("SELECT COUNT(*) FROM bot_profiles WHERE id=?1", params![bot_id], |row| row.get(0))?;
    if count == 0 {
        return Err(err("That bot does not exist."));
    }
    kv_set(conn, CHIEF_KEY, bot_id)?;
    Ok("Chief officer saved.".into())
}

pub fn load_team_reports(conn: &Connection) -> Result<Option<HashMap<String, String>>> {
    let Some(raw) = kv_get(conn, REPORTS_KEY)? else { return Ok(None); };
    let parsed: HashMap<String, String> = serde_json::from_str(&raw).unwrap_or_default();
    let ids = bot_ids(conn)?;
    let mut clean = HashMap::new();
    for (bot, manager) in parsed {
        if bot != manager && ids.contains(&bot) && ids.contains(&manager) {
            clean.insert(bot, manager);
        }
    }
    Ok(Some(clean))
}

pub fn save_team_reports(conn: &Connection, reports: &HashMap<String, String>) -> Result<String> {
    let ids = bot_ids(conn)?;
    let mut clean = HashMap::new();
    for (bot, manager) in reports {
        let bot = bot.trim();
        let manager = manager.trim();
        if bot.is_empty() || manager.is_empty() {
            continue;
        }
        if !ids.contains(bot) || !ids.contains(manager) {
            return Err(err("That bot does not exist."));
        }
        if bot == manager {
            return Err(err("A bot cannot report to themself."));
        }
        clean.insert(bot.to_string(), manager.to_string());
    }
    if report_loop(&clean) {
        return Err(err("That line would make a loop."));
    }
    kv_set(conn, REPORTS_KEY, &serde_json::to_string(&clean)?)?;
    Ok("Team updated.".into())
}

fn bot_ids(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare("SELECT id FROM bot_profiles")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut ids = HashSet::new();
    for id in rows {
        ids.insert(id?);
    }
    Ok(ids)
}

fn report_loop(map: &HashMap<String, String>) -> bool {
    for start in map.keys() {
        let mut cursor = start.as_str();
        let mut seen = HashSet::new();
        loop {
            if !seen.insert(cursor.to_string()) {
                return true;
            }
            match map.get(cursor) {
                Some(next) => cursor = next.as_str(),
                None => break,
            }
        }
    }
    false
}

pub fn is_chief(conn: &Connection, bot_id: &str) -> Result<bool> {
    let chief = kv_get(conn, CHIEF_KEY)?.unwrap_or_default();
    Ok(!bot_id.trim().is_empty() && chief == bot_id.trim())
}

/// Resolve an @handle or bot id to the stored bot id.
pub fn bot_id_for(conn: &Connection, token: &str) -> Result<String> {
    let token = token.trim();
    if token.is_empty() {
        return Err(err("Name the bot's @handle."));
    }
    let bots = load_bots(conn)?;
    bots.iter()
        .find(|bot| bot.id == token || same_handle(&bot.handle, token))
        .map(|bot| bot.id.clone())
        .ok_or_else(|| err(format!("No bot matches {token}. Call list_coworkers for the handles.")))
}

/// Resolve a #group handle or title to the stored group id.
pub fn group_id_for(conn: &Connection, token: &str) -> Result<String> {
    let token = token.trim();
    if token.is_empty() {
        return Err(err("Name the group's #handle."));
    }
    let groups = load_groups(conn)?;
    find_group(token, &groups)
        .map(|group| group.id.clone())
        .ok_or_else(|| err(format!("No group matches {token}. Call list_coworkers for the roster.")))
}

/// The coworker roster a bot can read before delegating.
pub fn roster(conn: &Connection, viewer_id: &str) -> Result<String> {
    let bots = load_bots(conn)?;
    let groups = load_groups(conn)?;
    let chief = kv_get(conn, CHIEF_KEY)?.unwrap_or_default();
    let mut lines = vec![if chief.is_empty() {
        "Chief officer: none appointed. A person can appoint one on the Chief Delegation screen.".to_string()
    } else {
        format!("Chief officer: {}", handle_of(&bots, &chief))
    }];
    lines.push("Bots:".into());
    for bot in &bots {
        let role = if bot.role.trim().is_empty() { "coworker" } else { bot.role.trim() };
        let mut line = format!("- {} — {role}", bot.handle.trim());
        if bot.id == chief {
            line.push_str(" · chief");
        }
        if bot.id == viewer_id {
            line.push_str(" · you");
        }
        for group in &groups {
            if group.manager_id == bot.id {
                line.push_str(&format!(" · leads {}", group.handle));
            } else if group.member_ids.iter().any(|id| id == &bot.id) {
                line.push_str(&format!(" · member of {}", group.handle));
            }
        }
        lines.push(line);
    }
    lines.push("Groups:".into());
    if groups.is_empty() {
        lines.push("- none".into());
    }
    for group in &groups {
        let members = group.member_ids.iter().map(|id| handle_of(&bots, id)).collect::<Vec<_>>().join(", ");
        let members = if members.is_empty() { "none".to_string() } else { members };
        lines.push(format!("- {} — {} · lead {} · members: {members}", group.handle, group.name, handle_of(&bots, &group.manager_id)));
    }
    Ok(lines.join("\n"))
}

pub fn dispatch(conn: &Connection, issuer_id: &str, group_id: &str, objective: &str, assignee: Option<&str>) -> Result<DispatchOutcome> {
    let bots = load_bots(conn)?;
    let groups = load_groups(conn)?;
    let chief_id = kv_get(conn, CHIEF_KEY)?.unwrap_or_default();
    let group = if group_id.trim().is_empty() {
        None
    } else {
        Some(groups.iter().find(|group| group.id == group_id).cloned().ok_or_else(|| err("Group not found."))?)
    };
    let planned = plan_delegation(objective, issuer_id, &chief_id, group.as_ref(), &bots, assignee).map_err(err)?;
    let issuer_handle = handle_of(&bots, issuer_id);
    let now = now_ms();
    let tx = conn.unchecked_transaction()?;
    let mut ids = Vec::new();
    let mut rows = Vec::new();
    for plan in &planned.plans {
        let id = nid("ctr");
        let commitment = execution_commitment(&id, &plan.sub_goal, &plan.scopes);
        let scopes_json = serde_json::to_string(&plan.scopes)?;
        let group_key = group.as_ref().map(|item| item.id.as_str()).unwrap_or("");
        tx.execute(
            "INSERT INTO delegation_contracts (id, issuer_bot_id, assignee_bot_id, group_id, scope_label, sub_goal, complexity_score, routed_endpoint, cost_tier, scopes_json, verifier_rule, requires_human, status, commitment, friction_reason, created_at, updated_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?16)",
            params![id, issuer_id, plan.assignee_id, group_key, planned.scope_label, plan.sub_goal, plan.complexity, plan.routed_endpoint, plan.cost_tier, scopes_json, plan.verifier_rule, if plan.requires_human { 1 } else { 0 }, plan.status, commitment, plan.friction_reason, now],
        )?;
        let summary = if plan.status == "friction_challenged" {
            plan.friction_reason.clone()
        } else {
            crate::bots::queue_assignment(&tx, &assignment_thread_id(&id), &plan.assignee_id, &plan.sub_goal)?;
            format!("Queued for {}. Route: {} via {}.", handle_of(&bots, &plan.assignee_id), plan.cost_tier, plan.routed_endpoint)
        };
        let report_type = if plan.status == "friction_challenged" { "cognitive_friction_challenge" } else { "delegated" };
        let (from_bot, to_bot) = if plan.status == "friction_challenged" { (plan.assignee_id.as_str(), issuer_id) } else { (issuer_id, plan.assignee_id.as_str()) };
        insert_report(&tx, &id, from_bot, to_bot, report_type, &summary, &commitment, now)?;
        ids.push(id);
        rows.push(CardRow {
            issuer_handle: issuer_handle.clone(),
            assignee_handle: handle_of(&bots, &plan.assignee_id),
            sub_goal: plan.sub_goal.clone(),
            status: plan.status.clone(),
            cost_tier: plan.cost_tier.clone(),
            routed_endpoint: plan.routed_endpoint.clone(),
            commitment,
            friction_reason: plan.friction_reason.clone(),
            scopes: plan.scopes.clone(),
        });
    }
    tx.commit()?;
    crate::job_clock::wake();
    let card = executive_card(&issuer_handle, &planned.scope_label, objective.trim(), &rows);
    Ok(DispatchOutcome { toast: delegation_toast(&planned.plans), card, contract_ids: ids })
}

pub fn resolve_friction(conn: &Connection, contract_id: &str, note: &str) -> Result<String> {
    let note = note.trim();
    if note.chars().count() < 8 {
        return Err(err("Add a clarification of at least 8 characters."));
    }
    if note.chars().count() > 4000 {
        return Err(err("That clarification is too long."));
    }
    let current = load_contract(conn, contract_id)?;
    if current.status != "friction_challenged" {
        return Err(err("That contract is not waiting on a decision."));
    }
    let now = now_ms();
    let tx = conn.unchecked_transaction()?;
    if let Some(reason) = friction_reason(note) {
        tx.execute("UPDATE delegation_contracts SET friction_reason=?1, updated_at=?2 WHERE id=?3", params![reason, now, contract_id])?;
        insert_report(&tx, contract_id, &current.assignee_bot_id, &current.issuer_bot_id, "cognitive_friction_challenge", &reason, &current.commitment, now)?;
        tx.commit()?;
        return Ok(format!("Still waiting on a decision: {reason}"));
    }
    let sub_goal = if asks_to_move_money(&current.sub_goal.to_lowercase()) {
        note.to_string()
    } else {
        format!("{} Clarification: {note}", current.sub_goal)
    };
    if !bot_ids(&tx)?.contains(&current.assignee_bot_id) {
        return Err(err("The assignee no longer exists."));
    }
    let commitment = execution_commitment(contract_id, &sub_goal, &current.scopes);
    let human = needs_human(note);
    tx.execute(
        "UPDATE delegation_contracts SET sub_goal=?1, status='in_progress', friction_reason='', commitment=?2, requires_human=?3, updated_at=?4 WHERE id=?5",
        params![sub_goal, commitment, if human { 1 } else { 0 }, now, contract_id],
    )?;
    crate::bots::queue_assignment(&tx, &assignment_thread_id(contract_id), &current.assignee_bot_id, &sub_goal)?;
    insert_report(&tx, contract_id, &current.issuer_bot_id, &current.assignee_bot_id, "friction_resolved", note, &commitment, now)?;
    tx.commit()?;
    crate::job_clock::wake();
    Ok("Clarification saved. The assignment is queued.".into())
}

pub fn attest_contract(conn: &Connection, contract_id: &str, note: &str) -> Result<String> {
    let note = note.trim();
    if note.chars().count() < 8 {
        return Err(err("Add a note of at least 8 characters."));
    }
    let current = load_contract(conn, contract_id)?;
    if current.status != "in_progress" {
        return Err(err("Attest a contract only after it is in progress."));
    }
    let thread_id = assignment_thread_id(contract_id);
    let thread_status: Option<String> = conn.query_row("SELECT status FROM chat_threads WHERE id=?1", params![thread_id], |row| row.get(0)).optional()?;
    if matches!(thread_status.as_deref(), Some("queued" | "running")) {
        return Err(err("Wait for the assignment to finish before attesting."));
    }
    let now = now_ms();
    let tx = conn.unchecked_transaction()?;
    tx.execute("UPDATE delegation_contracts SET status='verified_complete', updated_at=?1 WHERE id=?2", params![now, contract_id])?;
    tx.execute(
        "UPDATE chat_threads SET task_status='done', task_next='', status='completed', updated_at=?1 WHERE id=?2",
        params![now, thread_id],
    )?;
    insert_report(&tx, contract_id, &current.issuer_bot_id, &current.assignee_bot_id, "owner_attestation", note, &current.commitment, now)?;
    tx.commit()?;
    Ok("Attested. The contract is marked done by you.".into())
}

enum Assignment {
    Status,
    Work { group_id: String, objective: String, assignee: Option<String> },
}

/// Run a delegate or manage request without asking the model.
/// None means the message is ordinary chat.
pub fn steer(conn: &Connection, issuer_id: &str, prompt: &str) -> Result<Option<String>> {
    match crate::coworker::delegation_intent(prompt) {
        None => return Ok(None),
        Some(crate::coworker::DelegationIntent::Status) => {
            let reply = format!("```\n{}\n\n{}\n```\n\nName the bot with @handle and the work to assign.", roster(conn, issuer_id)?, open_contract_lines(conn)?);
            return Ok(Some(reply));
        }
        Some(crate::coworker::DelegationIntent::Handoff) => {}
    }
    let bots = load_bots(conn)?;
    let groups = load_groups(conn)?;
    let chief_id = kv_get(conn, CHIEF_KEY)?.unwrap_or_default();
    match parse_assignment(prompt, &bots, &groups, issuer_id, &chief_id) {
        Assignment::Status => {
            let reply = format!("```\n{}\n\n{}\n```\n\nName the bot with @handle and the work to assign.", roster(conn, issuer_id)?, open_contract_lines(conn)?);
            Ok(Some(reply))
        }
        Assignment::Work { group_id, objective, assignee } => match dispatch(conn, issuer_id, &group_id, &objective, assignee.as_deref()) {
            Ok(outcome) => Ok(Some(format!("{}\n\n```\n{}\n```", outcome.toast, outcome.card))),
            Err(error) => Ok(Some(error.0)),
        },
    }
}

fn open_contract_lines(conn: &Connection) -> Result<String> {
    let contracts = load_contracts(conn)?;
    let bots = load_bots(conn)?;
    let open: Vec<_> = contracts.iter().filter(|contract| contract.status == "in_progress" || contract.status == "friction_challenged").collect();
    if open.is_empty() {
        return Ok("Open contracts: none.".into());
    }
    let mut lines = vec!["Open contracts:".to_string()];
    for contract in open.iter().take(8) {
        lines.push(format!(
            "- {} → {}: {} ({})",
            handle_of(&bots, &contract.issuer_bot_id),
            handle_of(&bots, &contract.assignee_bot_id),
            contract.sub_goal,
            contract.status.replace('_', " ")
        ));
    }
    Ok(lines.join("\n"))
}

fn parse_assignment(prompt: &str, bots: &[BotRef], groups: &[GroupRef], issuer_id: &str, chief_id: &str) -> Assignment {
    let clean = crate::agent::strip_directives(prompt);
    let head = clean.split("\n\nAttached files:").next().unwrap_or(&clean).split("\nAttached files:").next().unwrap_or(&clean);
    let assignee = mentioned_bot(head, bots, issuer_id);
    let mut group_id = mentioned_group(head, groups, issuer_id).unwrap_or_default();
    let objective = objective_text(head, bots, assignee.as_deref().and_then(|id| bots.iter().find(|bot| bot.id == id)));
    if is_filler(&objective) {
        return Assignment::Status;
    }
    let is_chief = !chief_id.is_empty() && issuer_id == chief_id;
    if !is_chief && group_id.is_empty() {
        if let Some(bot_id) = &assignee {
            if let Some(group) = groups.iter().find(|group| group.manager_id == issuer_id && group.member_ids.iter().any(|id| id == bot_id)) {
                group_id = group.id.clone();
            }
        } else {
            let led: Vec<_> = groups.iter().filter(|group| group.manager_id == issuer_id).collect();
            if led.len() == 1 {
                group_id = led[0].id.clone();
            }
        }
    }
    Assignment::Work { group_id, objective, assignee }
}

fn mentioned_bot(text: &str, bots: &[BotRef], issuer_id: &str) -> Option<String> {
    let mut found = None;
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '@' && c != '_' && c != '-');
        if !token.starts_with('@') {
            continue;
        }
        if let Some(bot) = bots.iter().find(|bot| same_handle(&bot.handle, token)) {
            if bot.id != issuer_id {
                found = Some(bot.id.clone());
            }
        }
    }
    if found.is_some() {
        return found;
    }
    let lower = text.to_ascii_lowercase();
    let mut best: Option<(usize, String)> = None;
    for bot in bots {
        if bot.id == issuer_id {
            continue;
        }
        let bare = bot.handle.trim().trim_start_matches('@').to_ascii_lowercase();
        if bare.len() < 3 || !has_word(&lower, &bare) {
            continue;
        }
        if best.as_ref().map(|(len, _)| bare.len() > *len).unwrap_or(true) {
            best = Some((bare.len(), bot.id.clone()));
        }
    }
    best.map(|(_, id)| id)
}

fn mentioned_group(text: &str, groups: &[GroupRef], issuer_id: &str) -> Option<String> {
    let mut found = None;
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '#' && c != '_' && c != '-');
        if !token.starts_with('#') {
            continue;
        }
        if let Some(group) = find_group(token, groups) {
            if group.manager_id == issuer_id {
                found = Some(group.id.clone());
            }
        }
    }
    found
}

const ROUTING_PREFIXES: &[&str] = &[
    "i need you to ",
    "i want you to ",
    "could you ",
    "would you ",
    "can you ",
    "please ",
    "hand this off to ",
    "hand it off to ",
    "hand this off ",
    "hand this to ",
    "hand it to ",
    "hand off ",
    "assign this to ",
    "assign it to ",
    "assign the task to ",
    "assign the task ",
    "assign this ",
    "assign ",
    "give this to ",
    "give it to ",
    "give the task to ",
    "pass this to ",
    "delegate this to ",
    "delegate the task to ",
    "delegate ",
    "tell ",
    "have ",
    "ask ",
    "manage the other bots",
    "manage the other bot",
    "manage the bots",
    "manage the bot",
    "manage bots",
    "manage ",
];

fn objective_text(text: &str, bots: &[BotRef], assignee: Option<&BotRef>) -> String {
    let mut rest = strip_prefixes(text);
    for phrase in [" to the other bots", " to the other bot", " to another bot", " the other bots", " the other bot"] {
        rest = remove_ci(&rest, phrase);
    }
    for bot in bots {
        let bare = bot.handle.trim().trim_start_matches('@');
        if !bare.is_empty() {
            rest = remove_word_span(&rest, &format!("@{bare}"));
        }
    }
    if let Some(bot) = assignee {
        let bare = bot.handle.trim().trim_start_matches('@');
        if !bare.is_empty() {
            rest = remove_word_span(&rest, bare);
        }
    }
    collapse(&tidy(&peel_edges(&rest)))
}

fn strip_prefixes(text: &str) -> String {
    let mut rest = text.trim().to_string();
    loop {
        let lower = rest.to_ascii_lowercase();
        let mut best = 0;
        for prefix in ROUTING_PREFIXES {
            if lower.starts_with(prefix) && prefix.len() > best {
                best = prefix.len();
            }
        }
        if best == 0 {
            break;
        }
        rest = rest[best..].trim().to_string();
    }
    rest
}

fn peel_edges(text: &str) -> String {
    let mut rest = text.trim().to_string();
    loop {
        let lower = rest.to_ascii_lowercase();
        let next = if lower.starts_with("to ") {
            rest[3..].trim().to_string()
        } else if lower.starts_with("and ") {
            rest[4..].trim().to_string()
        } else if lower.ends_with(" to") {
            rest[..rest.len() - 3].trim().to_string()
        } else if lower.ends_with(" and") {
            rest[..rest.len() - 4].trim().to_string()
        } else {
            break;
        };
        if next == rest {
            break;
        }
        rest = next;
    }
    rest
}

fn remove_ci(text: &str, needle: &str) -> String {
    if needle.is_empty() {
        return text.to_string();
    }
    let lower = text.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut out = String::new();
    let mut index = 0;
    while index < lower.len() {
        if let Some(pos) = lower[index..].find(&needle) {
            let at = index + pos;
            out.push_str(&text[index..at]);
            index = at + needle.len();
        } else {
            out.push_str(&text[index..]);
            break;
        }
    }
    out
}

fn remove_word_span(text: &str, word: &str) -> String {
    if word.is_empty() {
        return text.to_string();
    }
    let lower = text.to_ascii_lowercase();
    let needle = word.to_ascii_lowercase();
    if needle.len() != word.len() {
        return text.to_string();
    }
    let bytes = lower.as_bytes();
    let mut out = String::new();
    let mut start = 0;
    let mut copied = 0;
    while let Some(pos) = lower[start..].find(&needle) {
        let at = start + pos;
        let end = at + needle.len();
        let before_ok = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            out.push_str(&text[copied..at]);
            copied = end;
        }
        start = if end == start { end + 1 } else { end };
        if start > lower.len() {
            break;
        }
    }
    out.push_str(&text[copied..]);
    out
}

fn has_word(lower: &str, word: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower[start..].find(word) {
        let at = start + pos;
        let end = at + word.len();
        let before_ok = at == 0 || !bytes[at - 1].is_ascii_alphanumeric();
        let after_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

fn is_filler(text: &str) -> bool {
    let lower = tidy(text).to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "" | "the task"
            | "this task"
            | "a task"
            | "it"
            | "this"
            | "that"
            | "them"
            | "the bots"
            | "bots"
            | "a bot"
            | "another bot"
            | "the team"
            | "the other bot"
            | "the other bots"
            | "other bot"
            | "other bots"
            | "the bot"
            | "bot"
    )
}

fn tidy(text: &str) -> String {
    text.trim().trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ':' | ';' | '-' | '"' | '\'')).trim().to_string()
}

fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn contract_card(conn: &Connection, contract_id: &str) -> Result<String> {
    let contract = load_contract(conn, contract_id)?;
    let bots = load_bots(conn)?;
    let row = CardRow {
        issuer_handle: handle_of(&bots, &contract.issuer_bot_id),
        assignee_handle: handle_of(&bots, &contract.assignee_bot_id),
        sub_goal: contract.sub_goal.clone(),
        status: contract.status.clone(),
        cost_tier: contract.cost_tier.clone(),
        routed_endpoint: contract.routed_endpoint.clone(),
        commitment: contract.commitment.clone(),
        friction_reason: contract.friction_reason.clone(),
        scopes: contract.scopes.clone(),
    };
    let commander = row.issuer_handle.clone();
    Ok(executive_card(&commander, &contract.scope_label, &contract.sub_goal, &[row]))
}

#[tauri::command]
pub async fn appoint_chief_officer(state: State<'_, AppState>, bot_id: String) -> Result<CommandResult> {
    let toast = {
        let conn = crate::commands::guard(&state);
        appoint_chief(&conn, &bot_id)?
    };
    crate::commands::finish(&state, Some(toast))
}

#[tauri::command]
pub async fn set_team_reports(state: State<'_, AppState>, reports: HashMap<String, String>) -> Result<CommandResult> {
    let toast = {
        let conn = crate::commands::guard(&state);
        save_team_reports(&conn, &reports)?
    };
    crate::commands::finish(&state, Some(toast))
}

#[tauri::command]
pub async fn dispatch_delegation(state: State<'_, AppState>, issuer_bot_id: String, group_id: String, objective: String, assignee_bot_id: String) -> Result<CommandResult> {
    let outcome = {
        let conn = crate::commands::guard(&state);
        let assignee = {
            let id = assignee_bot_id.trim();
            if id.is_empty() { None } else { Some(id.to_string()) }
        };
        dispatch(&conn, &issuer_bot_id, &group_id, &objective, assignee.as_deref())?
    };
    crate::commands::finish_payload(&state, Some(outcome.toast), Some(json!({ "card": outcome.card, "contractIds": outcome.contract_ids })))
}

#[tauri::command]
pub async fn resolve_delegation_friction(state: State<'_, AppState>, contract_id: String, note: String) -> Result<CommandResult> {
    let toast = {
        let conn = crate::commands::guard(&state);
        resolve_friction(&conn, &contract_id, &note)?
    };
    crate::commands::finish(&state, Some(toast))
}

#[tauri::command]
pub async fn attest_delegation_contract(state: State<'_, AppState>, contract_id: String, note: String) -> Result<CommandResult> {
    let toast = {
        let conn = crate::commands::guard(&state);
        attest_contract(&conn, &contract_id, &note)?
    };
    crate::commands::finish(&state, Some(toast))
}

#[tauri::command]
pub async fn handle_mobile_chief_command(
    state: State<'_, AppState>,
    gateway: State<'_, std::sync::Arc<crate::gateway_connections::GatewayManager>>,
    channel_id: String,
    sender_id: String,
    sender_display: Option<String>,
    chat_id: String,
    text: String,
    callback: String,
) -> Result<CommandResult> {
    let mgr = gateway.inner();
    let connected = mgr.is_connected(&channel_id);
    let mut owner = mgr.stored_owner(&channel_id);
    // The first person to message a connected bot with no owner becomes the owner.
    if connected && owner.trim().is_empty() {
        let sender = sender_id.trim();
        if !sender.is_empty() {
            mgr.remember_owner(&channel_id, sender);
            owner = sender.to_string();
        }
    }
    let display = sender_display.unwrap_or_default();
    authorize_mobile_with_display(connected, &channel_id, &owner, &sender_id, &display).map_err(err)?;
    let chat = if chat_id.trim().is_empty() { sender_id.trim().to_string() } else { chat_id.trim().to_string() };

    let (toast, card, ids) = if callback.trim().is_empty() {
        let outcome = {
            let conn = crate::commands::guard(&state);
            let bots = load_bots(&conn)?;
            let groups = load_groups(&conn)?;
            let chief_id = kv_get(&conn, CHIEF_KEY)?.unwrap_or_default();
            let route = route_mobile(&text, &chief_id, &groups, &bots).map_err(err)?;
            dispatch(&conn, &route.issuer_id, &route.group_id, &route.objective, None)?
        };
        (outcome.toast, outcome.card, outcome.contract_ids)
    } else {
        let parsed = parse_callback(&callback).map_err(err)?;
        let (toast, id) = {
            let conn = crate::commands::guard(&state);
            match parsed {
                PhoneCallback::Attest(id) => {
                    let toast = attest_contract(&conn, &id, "Confirmed from the connected phone by the allowlisted owner.")?;
                    (toast, id)
                }
                PhoneCallback::Resolve { id, note } => {
                    let toast = resolve_friction(&conn, &id, &note)?;
                    (toast, id)
                }
            }
        };
        let card = {
            let conn = crate::commands::guard(&state);
            contract_card(&conn, &id).unwrap_or_else(|_| toast.clone())
        };
        (toast, card, vec![id])
    };
    let mut delivered = false;
    let mut delivery_error = String::new();
    match crate::gateway_connections::deliver_plain_text(mgr, &channel_id, &chat, &card).await {
        Ok(_) => delivered = true,
        Err(error) => delivery_error = error,
    }
    if delivered && channel_id == "telegram" {
        let buttons = telegram_attest_buttons(&ids, state.inner());
        if !buttons.is_empty() {
            if let Err(error) = crate::gateway_connections::deliver_telegram_buttons(mgr, &chat, "Confirm a contract only after the work is done.", buttons).await {
                if delivery_error.is_empty() {
                    delivery_error = error;
                }
            }
        }
    }
    let payload = json!({
        "card": card,
        "delivered": delivered,
        "deliveryError": if delivery_error.is_empty() { serde_json::Value::Null } else { json!(delivery_error) },
        "contractIds": ids,
    });
    crate::commands::finish_payload(&state, Some(toast), Some(payload))
}

#[tauri::command]
pub async fn handle_phone_control(
    state: State<'_, AppState>,
    gateway: State<'_, std::sync::Arc<crate::gateway_connections::GatewayManager>>,
    channel_id: String,
    sender_id: String,
    sender_display: Option<String>,
    chat_id: String,
    text: String,
) -> Result<CommandResult> {
    let mgr = gateway.inner();
    let connected = mgr.is_connected(&channel_id);
    // The stored owner is the allowlist. This command does not adopt the sender.
    let owner = mgr.stored_owner(&channel_id);
    let display = sender_display.unwrap_or_default();
    let Some(control) = parse_phone_control(&text) else {
        return Err(err("That phone button is not a halt, resume, screen, or wallet review."));
    };
    let chat = if chat_id.trim().is_empty() { sender_id.trim().to_string() } else { chat_id.trim().to_string() };
    let decision = {
        let conn = crate::commands::guard(&state);
        decide_phone_control(&conn, connected, &channel_id, &owner, &sender_id, &display, &control, crate::computer_subsystem::halt_engaged())
    };
    let sentence = match decision {
        Ok(PhoneDecision::Halt(engaged)) => {
            crate::computer_subsystem::set_emergency_halt(engaged);
            let sentence = crate::computer_subsystem::halt_sentence(engaged).to_string();
            if let Ok(slot) = state.app_handle.lock() {
                if let Some(app) = slot.as_ref() {
                    let _ = app.emit("ronic://computer-halt", json!({ "engaged": engaged, "message": sentence }));
                }
            }
            sentence
        }
        Ok(PhoneDecision::Say(text)) => text,
        Err(reason) => {
            if connected && !chat.is_empty() {
                let _ = crate::gateway_connections::deliver_plain_text(mgr, &channel_id, &chat, &reason).await;
            }
            return Err(err(reason));
        }
    };
    if connected && !chat.is_empty() {
        let _ = crate::gateway_connections::deliver_plain_text(mgr, &channel_id, &chat, &sentence).await;
    }
    crate::commands::finish(&state, Some(sentence))
}

fn assignment_thread_id(contract_id: &str) -> String {
    format!("assignment_{contract_id}")
}

fn next_assignment(conn: &Connection) -> Result<Option<StoredContract>> {
    let id: Option<String> = conn.query_row(
        "SELECT contract.id FROM delegation_contracts AS contract
         JOIN chat_threads AS chat ON chat.id='assignment_' || contract.id
         WHERE contract.status='in_progress' AND chat.status='queued'
         ORDER BY contract.rowid LIMIT 1",
        [], |row| row.get(0),
    ).optional()?;
    id.map(|id| load_contract(conn, &id)).transpose()
}

pub(crate) fn run_next_assignment(state: &AppState) -> bool {
    if crate::agent::turn_busy() {
        return false;
    }
    let Ok(Some(job)) = next_assignment(&crate::commands::guard(state)) else {
        return false;
    };
    let thread = assignment_thread_id(&job.id);
    let _pin = crate::agent::pin_thread(&thread);
    let secrets = state.secrets.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
    let provider = lane_id(&job.routed_endpoint);
    let result = crate::agent::dispatch_workflow_step(
        state, &job.sub_goal, &secrets, (!provider.is_empty()).then_some(provider),
        None, None, None, None, None,
    );
    if matches!(&result, Err(error) if error.0 == "Still answering the previous message.") {
        return false;
    }
    let (status, report, detail) = match result {
        Ok(_) => ("completed", "assignee_reply", "The assignee replied. Review the assignment chat before attesting.".to_string()),
        Err(error) => ("error", "assignment_blocked", crate::redact::redact(&error.0)),
    };
    let saved = (|| -> Result<()> {
        let conn = crate::commands::guard(state);
        if load_contract(&conn, &job.id)?.status != "in_progress" {
            return Ok(());
        }
        let tx = conn.unchecked_transaction()?;
        tx.execute("UPDATE chat_threads SET status=?1, updated_at=?2 WHERE id=?3", params![status, now_ms(), thread])?;
        if status == "error" {
            crate::bots::write_task(&tx, &thread, "blocked", &job.sub_goal, &detail)?;
        }
        insert_report(&tx, &job.id, &job.assignee_bot_id, &job.issuer_bot_id, report, &detail, &job.commitment, now_ms())?;
        tx.commit()?;
        Ok(())
    })();
    if let Err(error) = saved {
        crate::util::ipc_push(&state.ipc, &format!("Could not record assignment result: {}", crate::redact::redact(&error.0)));
        return false;
    }
    true
}

fn telegram_attest_buttons(ids: &[String], state: &AppState) -> Vec<(String, String)> {
    let conn = state.conn.lock().unwrap_or_else(|error| error.into_inner());
    ids.iter()
        .filter_map(|id| load_contract(&conn, id).ok())
        .filter(|contract| contract.status == "in_progress")
        .take(4)
        .map(|contract| {
            let suffix: String = contract.id.chars().skip(4).take(6).collect();
            (format!("Confirm done {suffix}"), format!("attest:{}", contract.id))
        })
        .collect()
}

fn load_contracts(conn: &Connection) -> Result<Vec<DelegationContract>> {
    let mut stmt = conn.prepare(
        "SELECT id, issuer_bot_id, assignee_bot_id, group_id, scope_label, sub_goal, complexity_score, routed_endpoint, cost_tier, scopes_json, verifier_rule, requires_human, status, commitment, friction_reason, created_at, updated_at
         FROM delegation_contracts
         ORDER BY (status IN ('in_progress','friction_challenged')) DESC, updated_at DESC, rowid DESC
         LIMIT (SELECT 40 + COUNT(*) FROM delegation_contracts WHERE status IN ('in_progress','friction_challenged'))",
    )?;
    let rows = stmt.query_map([], |row| {
        let scopes_raw: String = row.get(9)?;
        Ok(DelegationContract {
            id: row.get(0)?,
            issuer_bot_id: row.get(1)?,
            assignee_bot_id: row.get(2)?,
            group_id: row.get(3)?,
            scope_label: row.get(4)?,
            sub_goal: row.get(5)?,
            complexity_score: row.get(6)?,
            routed_endpoint: row.get(7)?,
            cost_tier: row.get(8)?,
            scopes: serde_json::from_str(&scopes_raw).unwrap_or_default(),
            verifier_rule: row.get(10)?,
            requires_human: row.get::<_, i64>(11)? != 0,
            status: row.get(12)?,
            commitment: row.get(13)?,
            friction_reason: row.get(14)?,
            created_at: row.get(15)?,
            updated_at: row.get(16)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn load_reports(conn: &Connection) -> Result<Vec<DelegationReport>> {
    let mut stmt = conn.prepare("SELECT id, contract_id, from_bot_id, to_bot_id, report_type, summary, commitment, created_at FROM delegation_reports ORDER BY created_at DESC, rowid DESC LIMIT 40")?;
    let rows = stmt.query_map([], |row| {
        Ok(DelegationReport {
            id: row.get(0)?,
            contract_id: row.get(1)?,
            from_bot_id: row.get(2)?,
            to_bot_id: row.get(3)?,
            report_type: row.get(4)?,
            summary: row.get(5)?,
            commitment: row.get(6)?,
            created_at: row.get(7)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

struct StoredContract {
    id: String,
    issuer_bot_id: String,
    assignee_bot_id: String,
    scope_label: String,
    sub_goal: String,
    routed_endpoint: String,
    cost_tier: String,
    scopes: Vec<String>,
    status: String,
    commitment: String,
    friction_reason: String,
}

fn load_contract(conn: &Connection, contract_id: &str) -> Result<StoredContract> {
    conn.query_row(
        "SELECT id, issuer_bot_id, assignee_bot_id, scope_label, sub_goal, routed_endpoint, cost_tier, scopes_json, status, commitment, friction_reason FROM delegation_contracts WHERE id=?1",
        params![contract_id],
        |row| {
            let scopes_raw: String = row.get(7)?;
            Ok(StoredContract {
                id: row.get(0)?,
                issuer_bot_id: row.get(1)?,
                assignee_bot_id: row.get(2)?,
                scope_label: row.get(3)?,
                sub_goal: row.get(4)?,
                routed_endpoint: row.get(5)?,
                cost_tier: row.get(6)?,
                scopes: serde_json::from_str(&scopes_raw).unwrap_or_default(),
                status: row.get(8)?,
                commitment: row.get(9)?,
                friction_reason: row.get(10)?,
            })
        },
    )
    .map_err(|_| err("Contract not found."))
}

fn load_bots(conn: &Connection) -> Result<Vec<BotRef>> {
    let mut stmt = conn.prepare("SELECT id, handle, role, soul_markdown, allow_computer_use, allow_browser_use, allow_code_exec, allow_file_write, primary_account_id, long_context_account_id, fallback_account_id, engine_kind FROM bot_profiles")?;
    let rows = stmt.query_map([], |row| {
        Ok(BotRef {
            id: row.get(0)?,
            handle: row.get(1)?,
            role: row.get(2)?,
            soul: row.get(3)?,
            allow_computer_use: row.get::<_, i64>(4)? != 0,
            allow_browser_use: row.get::<_, i64>(5)? != 0,
            allow_code_exec: row.get::<_, i64>(6)? != 0,
            allow_file_write: row.get::<_, i64>(7)? != 0,
            primary_account_id: row.get(8)?,
            long_context_account_id: row.get(9)?,
            fallback_account_id: row.get(10)?,
            engine_kind: row.get(11)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn load_groups(conn: &Connection) -> Result<Vec<GroupRef>> {
    let mut stmt = conn.prepare("SELECT id, group_handle, title, lead_bot_id, member_bot_ids_json FROM bot_groups")?;
    let rows = stmt.query_map([], |row| {
        let raw: String = row.get(4)?;
        Ok(GroupRef {
            id: row.get(0)?,
            handle: row.get(1)?,
            name: row.get(2)?,
            manager_id: row.get(3)?,
            member_ids: serde_json::from_str(&raw).unwrap_or_default(),
        })
    })?;
    Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
}

fn insert_report(conn: &Connection, contract_id: &str, from_bot: &str, to_bot: &str, report_type: &str, summary: &str, commitment: &str, created_at: i64) -> Result<()> {
    let summary = summary.chars().take(500).collect::<String>();
    conn.execute(
        "INSERT INTO delegation_reports (id, contract_id, from_bot_id, to_bot_id, report_type, summary, commitment, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
        params![nid("rep"), contract_id, from_bot, to_bot, report_type, summary, commitment, created_at],
    )?;
    Ok(())
}

fn handle_of(bots: &[BotRef], id: &str) -> String {
    bots.iter().find(|bot| bot.id == id).map(|bot| bot.handle.clone()).unwrap_or_else(|| id.to_string())
}

fn needs_human(text: &str) -> bool {
    let lower = text.to_lowercase();
    ["which ", "prefer", "should we", "looks better"].iter().any(|word| lower.contains(word))
}

fn has_or_choice(lower: &str) -> bool {
    let Some((left, right)) = lower.split_once(" or ") else { return false };
    let hit = |side: &str| OR_VERBS.iter().any(|verb| side.contains(verb));
    hit(left) && hit(right)
}

fn currency_kinds(lower: &str) -> usize {
    let mut count = 0;
    if lower.contains('$') || lower.contains("usd") || lower.contains("usdc") { count += 1; }
    if lower.contains('₹') || lower.contains("inr") || lower.contains("rupee") { count += 1; }
    if lower.contains("eur") || lower.contains('€') { count += 1; }
    if lower.contains("gbp") || lower.contains('£') { count += 1; }
    count
}

fn has_rate_instruction(lower: &str) -> bool {
    ["spot", "lock rate", "locked rate", "fixed rate", "exchange rate", "at rate"].iter().any(|word| lower.contains(word))
}

fn asks_to_move_money(lower: &str) -> bool {
    let verb = ["pay ", "pay the", "send ", "transfer ", "withdraw ", "approve payment"].iter().any(|word| lower.contains(word));
    let money = lower.contains('$') || lower.contains('₹') || lower.contains("usd") || lower.contains("inr") || lower.contains("usdc") || lower.contains("payment");
    verb && money && !lower.contains("do not pay") && !lower.contains("don't pay") && !lower.contains("do not send")
}

fn split_and(input: &str) -> Vec<String> {
    let lower = input.to_lowercase();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < lower.len() {
        if lower[index..].starts_with(" and ") {
            let left = input[start..index].trim();
            let right = input[index + 5..].trim();
            if left.chars().count() >= 8 && right.chars().count() >= 8 {
                parts.push(left.to_string());
                start = index + 5;
                index = start;
                continue;
            }
        }
        let step = lower[index..].chars().next().map(|ch| ch.len_utf8()).unwrap_or(1);
        index += step;
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        parts.push(tail.to_string());
    }
    parts
}

fn fit_words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| word.len() >= 3 && !is_stop(word))
        .map(|word| word.to_string())
        .collect()
}

fn is_stop(word: &str) -> bool {
    matches!(word, "the" | "and" | "for" | "with" | "this" | "that" | "from" | "into" | "your" | "you" | "are" | "was" | "were" | "have" | "has" | "will" | "then" | "than" | "not" | "but" | "all" | "any" | "our" | "its" | "per")
}

fn fit_score(clause: &str, bot: &BotRef) -> i32 {
    let hay = format!("{} {} {}", bot.handle, bot.role, bot.soul).to_lowercase();
    fit_words(clause).into_iter().filter(|word| hay.contains(word)).count() as i32
}

fn assign_clauses<'a>(clauses: &[String], candidates: &[&'a BotRef]) -> Vec<(String, &'a BotRef)> {
    let mut used = vec![0i32; candidates.len()];
    clauses
        .iter()
        .map(|clause| {
            let mut best = 0usize;
            let mut best_score = i32::MIN;
            for (index, bot) in candidates.iter().enumerate() {
                let score = fit_score(clause, bot) * 100 - used[index];
                if score > best_score {
                    best_score = score;
                    best = index;
                }
            }
            used[best] += 1;
            (clause.clone(), candidates[best])
        })
        .collect()
}

fn find_group<'a>(token: &str, groups: &'a [GroupRef]) -> Option<&'a GroupRef> {
    let bare = token.trim_start_matches('#');
    groups.iter().find(|group| {
        let handle_bare = group.handle.trim_start_matches('#');
        group.handle.eq_ignore_ascii_case(token) || handle_bare.eq_ignore_ascii_case(bare) || group.name.eq_ignore_ascii_case(bare) || group.name.eq_ignore_ascii_case(token)
    })
}

fn same_handle(handle: &str, token: &str) -> bool {
    let left = handle.trim().trim_start_matches('@');
    let right = token.trim().trim_start_matches('@');
    !left.is_empty() && left.eq_ignore_ascii_case(right)
}

#[derive(Debug)]
pub enum PhoneControl {
    Halt,
    Resume,
    Screen,
    Review { id: String, approve: bool },
    NeedTx,
}

#[derive(Debug)]
pub enum PhoneDecision {
    Halt(bool),
    Say(String),
}

/// `/halt`, `/resume`, `/screen`, and `approve_tx_{id}` from a phone message.
/// An empty id names nothing, so nothing is signed.
pub fn parse_phone_control(text: &str) -> Option<PhoneControl> {
    let body = bracket_body(text.trim());
    let command = body.trim();
    if eq_cmd(command, "/halt") || eq_cmd(command, "halt") {
        return Some(PhoneControl::Halt);
    }
    if eq_cmd(command, "/resume") || eq_cmd(command, "resume") {
        return Some(PhoneControl::Resume);
    }
    if eq_cmd(command, "/screen") || eq_cmd(command, "view_pip_screenshot") {
        return Some(PhoneControl::Screen);
    }
    if let Some(id) = strip_prefix_ignore(command, "approve_tx_") {
        return Some(review_control(id, true));
    }
    if let Some(id) = strip_prefix_ignore(command, "reject_tx_") {
        return Some(review_control(id, false));
    }
    if let Some(id) = spaced_arg(command, "/approve") {
        return Some(review_control(id, true));
    }
    if let Some(id) = spaced_arg(command, "/reject") {
        return Some(review_control(id, false));
    }
    None
}

pub fn screen_sentence(engaged: bool) -> String {
    let state = if engaged { "Emergency halt is on." } else { "Emergency halt is off." };
    format!("{state} A phone cannot capture the computer window. Open the desktop computer view.")
}

/// Owner check, then either a halt decision or `wallet::review`. Does not adopt an empty allowlist and does not set the process halt flag.
pub fn decide_phone_control(
    conn: &Connection,
    connected: bool,
    channel_id: &str,
    stored_owner: &str,
    sender_id: &str,
    sender_display: &str,
    control: &PhoneControl,
    halt_now: bool,
) -> std::result::Result<PhoneDecision, String> {
    authorize_mobile_with_display(connected, channel_id, stored_owner, sender_id, sender_display)?;
    match control {
        PhoneControl::Halt => Ok(PhoneDecision::Halt(true)),
        PhoneControl::Resume => Ok(PhoneDecision::Halt(false)),
        PhoneControl::Screen => Ok(PhoneDecision::Say(screen_sentence(halt_now))),
        PhoneControl::NeedTx => Ok(PhoneDecision::Say("Name the pending transaction id. Nothing was signed.".into())),
        PhoneControl::Review { id, approve } => match crate::wallet::review(conn, id, *approve) {
            Ok(note) => Ok(PhoneDecision::Say(note)),
            Err(error) => Err(error.0),
        },
    }
}

fn review_control(id: &str, approve: bool) -> PhoneControl {
    let id = id.trim();
    if tx_id_ok(id) {
        PhoneControl::Review { id: id.to_string(), approve }
    } else {
        PhoneControl::NeedTx
    }
}

fn tx_id_ok(id: &str) -> bool {
    (1..=80).contains(&id.len()) && id.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
}

fn eq_cmd(text: &str, expected: &str) -> bool {
    text.eq_ignore_ascii_case(expected)
}

fn bracket_body(text: &str) -> &str {
    let Some(rest) = text.strip_prefix("[button_tap:") else {
        return text;
    };
    rest.strip_suffix(']').unwrap_or(rest)
}

fn strip_prefix_ignore<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if text.len() < prefix.len() || !text.is_char_boundary(prefix.len()) {
        return None;
    }
    if text[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&text[prefix.len()..])
    } else {
        None
    }
}

fn spaced_arg<'a>(text: &'a str, command: &str) -> Option<&'a str> {
    if text.eq_ignore_ascii_case(command) {
        return Some("");
    }
    if text.len() < command.len() || !text.is_char_boundary(command.len()) {
        return None;
    }
    if !text[..command.len()].eq_ignore_ascii_case(command) {
        return None;
    }
    let rest = text[command.len()..].strip_prefix(|ch: char| ch.is_whitespace())?;
    Some(rest.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn bot(id: &str, handle: &str, role: &str, soul: &str) -> BotRef {
        BotRef {
            id: id.into(),
            handle: handle.into(),
            role: role.into(),
            soul: soul.into(),
            allow_computer_use: false,
            allow_browser_use: true,
            allow_code_exec: true,
            allow_file_write: false,
            primary_account_id: "prov_main".into(),
            long_context_account_id: "prov_long".into(),
            fallback_account_id: "prov_fast".into(),
            engine_kind: String::new(),
        }
    }

    fn sample_bots() -> Vec<BotRef> {
        vec![
            bot("chief", "@chief", "Coordinates the workspace", ""),
            bot("writer", "@writer", "formats csv reports", ""),
            bot("auditor", "@auditor", "security reviews", "reviews webhook bugs and security audits"),
        ]
    }

    #[test]
    fn complexity_matches_the_cost_tiers() {
        assert_eq!(score_complexity("Reformat the csv export"), 5);
        assert_eq!(score_complexity("Patch the webhook bug"), 35);
        // audit, payroll, and ledger are each heavy, so the two-or-more bonus applies.
        assert_eq!(score_complexity("Audit the payroll ledger"), 70);
        assert_eq!(score_complexity("Refactor the security architecture and migrate the ledger"), 70);
        let light = route_account(5, &sample_bots()[1]);
        assert_eq!(light, ("prov_fast".into(), "lightweight".into()));
        let heavy = route_account(70, &sample_bots()[1]);
        assert_eq!(heavy.1, "heavy");
        assert_eq!(heavy.0, "prov_long");
        let mut bare = bot("bare", "@bare", "", "");
        bare.primary_account_id.clear();
        bare.long_context_account_id = "none".into();
        bare.fallback_account_id.clear();
        assert_eq!(route_account(70, &bare).0, "");
        bare.fallback_account_id = "prov_fast".into();
        assert_eq!(route_account(70, &bare).0, "prov_fast");
        assert_eq!(pick_turn_account("", "prov_long", "prov_fast", 100), "prov_fast");
        assert_eq!(pick_turn_account("prov_main", "prov_long", "prov_fast", LONG_CONTEXT_CHARS), "prov_long");
        assert_eq!(pick_turn_account("none", "none", "none", 10), "");
    }

    #[test]
    fn friction_catches_short_choice_currency_and_payment() {
        assert!(friction_reason("do it").unwrap().contains("too short"));
        assert!(friction_reason("lock the reserve or convert the balance").unwrap().contains("two actions"));
        assert!(friction_reason("compare usd and inr totals").unwrap().contains("Two currencies"));
        assert!(friction_reason("pay the $20 invoice now").unwrap().contains("move money"));
        assert!(friction_reason("Patch the 429 webhook retry").is_none());
        assert!(friction_reason("compare usd and inr totals at the spot rate").is_none());
    }

    #[test]
    fn manager_cannot_assign_outside_the_group() {
        let group = GroupRef { id: "grp".into(), handle: "#ops".into(), name: "ops".into(), manager_id: "writer".into(), member_ids: vec!["writer".into(), "auditor".into()] };
        assert!(verify_delegation_authority("writer", false, "outsider", Some(&group)).unwrap_err().contains("SCOPE VIOLATION"));
        assert!(verify_delegation_authority("writer", false, "auditor", Some(&group)).is_ok());
        assert!(verify_delegation_authority("chief", true, "outsider", None).is_ok());
        assert!(verify_delegation_authority("writer", false, "auditor", None).unwrap_err().contains("AUTHORITY DENIED"));
    }

    #[test]
    fn split_keeps_a_short_side_intact() {
        let clauses = split_clauses("Patch the webhook bug and reformat the csv export");
        assert_eq!(clauses, vec!["Patch the webhook bug".to_string(), "reformat the csv export".to_string()]);
        assert_eq!(split_clauses("Fix it and go"), vec!["Fix it and go".to_string()]);
    }

    #[test]
    fn plan_assigns_real_bots_and_does_not_mark_them_done() {
        let bots = sample_bots();
        let group = GroupRef { id: "grp".into(), handle: "#ops".into(), name: "ops".into(), manager_id: "writer".into(), member_ids: vec!["writer".into(), "auditor".into()] };
        let planned = plan_delegation("Patch the webhook bug and reformat the csv export", "writer", "chief", Some(&group), &bots, None).unwrap();
        assert_eq!(planned.plans.len(), 2);
        assert_eq!(planned.plans[0].assignee_id, "auditor");
        assert_eq!(planned.plans[1].assignee_id, "writer");
        assert!(planned.plans.iter().all(|plan| plan.status == "in_progress"));
        assert!(planned.plans.iter().all(|plan| plan.scopes.contains(&"deny:wallet_spend".to_string())));
        assert!(planned.plans.iter().all(|plan| plan.scopes.contains(&"deny:vault_secrets".to_string())));
        let blocked = plan_delegation("Patch the webhook bug", "auditor", "chief", None, &bots, None).unwrap_err();
        assert!(blocked.contains("Only the chief"));
        let friction = plan_delegation("pay the $20 invoice and reformat the csv export", "chief", "chief", None, &bots, None).unwrap();
        assert_eq!(friction.plans.len(), 1);
        assert_eq!(friction.plans[0].status, "friction_challenged");
        let targeted = plan_delegation("Patch the webhook bug", "chief", "chief", None, &bots, Some("writer")).unwrap();
        assert_eq!(targeted.plans.len(), 1);
        assert_eq!(targeted.plans[0].assignee_id, "writer");
        let outside = plan_delegation("Patch the webhook bug", "writer", "chief", Some(&group), &bots, Some("chief")).unwrap_err();
        assert!(outside.contains("SCOPE VIOLATION"));
    }

    #[test]
    fn phone_route_and_callback_stay_closed() {
        let bots = sample_bots();
        let groups = vec![GroupRef { id: "grp".into(), handle: "#ops".into(), name: "ops".into(), manager_id: "writer".into(), member_ids: vec!["writer".into(), "auditor".into()] }];
        let scoped = route_mobile("#ops Patch the webhook bug", "chief", &groups, &bots).unwrap();
        assert_eq!(scoped.issuer_id, "writer");
        assert_eq!(scoped.group_id, "grp");
        assert_eq!(scoped.objective, "Patch the webhook bug");
        let global = route_mobile("/chief Audit the payroll ledger", "chief", &groups, &bots).unwrap();
        assert_eq!(global.issuer_id, "chief");
        assert!(global.group_id.is_empty());
        assert_eq!(global.objective, "Audit the payroll ledger");
        let literal = route_mobile("/chiefdom stays whole", "chief", &groups, &bots).unwrap();
        assert_eq!(literal.objective, "/chiefdom stays whole");
        assert!(route_mobile("Audit the payroll ledger", "", &groups, &bots).is_err());
        assert!(authorize_mobile(false, "telegram", "owner", "owner").unwrap_err().contains("BLOCKED"));
        assert!(authorize_mobile(true, "telegram", "owner", "intruder").unwrap_err().contains("UNAUTHORIZED"));
        assert!(authorize_mobile(true, "telegram", " owner ", "owner").is_ok());
        assert!(owner_matches("@harish_g_9449", "8512444167", "Hari (@harish_g_9449)"));
        assert!(!owner_matches("@harish_g_9449", "999", "@harish_g_9449 (@notowner)"));
        assert!(owner_matches("8512444167", "8512444167", ""));
        assert!(!owner_matches("8512444167", "999", "Other (@someone)"));
        assert!(!owner_matches("", "8512444167", "Hari (@harish_g_9449)"));
        assert!(matches!(parse_callback("attest:ctr_1").unwrap(), PhoneCallback::Attest(_)));
        assert!(parse_callback("approve_tx_901").unwrap_err().contains("not a delegation"));
        let card = executive_card(" @chief", "GLOBAL", "Patch the webhook bug", &[]);
        assert!(!card.contains("tests passed"));
        assert!(!card.contains("zkp"));
    }

    #[test]
    fn persisted_contracts_require_attestation() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        for (id, handle, role, soul) in [
            ("chief", "@chief", "Coordinates the workspace", ""),
            ("writer", "@writer", "formats csv reports", ""),
            ("auditor", "@auditor", "security reviews", "reviews webhook bugs and security audits"),
        ] {
            conn.execute(
                "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, role, created_at, allow_computer_use, allow_browser_use, allow_code_exec, allow_file_write) VALUES (?1,?2,?2,'NW',?3,'prov_main','prov_long','prov_fast',?4,1,0,1,1,0)",
                params![id, handle, soul, role],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO bot_groups (id, group_handle, title, purpose, coordination_mode, lead_bot_id, member_bot_ids_json, shared_workspace_dir, routine_schedule, created_at) VALUES ('grp','#ops','ops','', 'lead_delegated','writer','[\"writer\",\"auditor\"]','', '',1)",
            [],
        ).unwrap();
        appoint_chief(&conn, "chief").unwrap();
        let view = roster(&conn, "chief").unwrap();
        assert!(view.contains("Chief officer: @chief"));
        assert!(view.contains("@writer"));
        assert!(view.contains("leads #ops"));
        assert!(view.contains("members: @writer, @auditor"));
        assert_eq!(bot_id_for(&conn, "@writer").unwrap(), "writer");
        assert_eq!(group_id_for(&conn, "#ops").unwrap(), "grp");
        assert!(is_chief(&conn, "chief").unwrap());
        assert!(!is_chief(&conn, "writer").unwrap());
        let outcome = dispatch(&conn, "writer", "grp", "Patch the webhook bug and reformat the csv export", None).unwrap();
        assert_eq!(outcome.contract_ids.len(), 2);
        assert!(outcome.card.contains("in_progress"));
        assert!(!outcome.card.contains("verified_complete"));
        let (chief, contracts, reports) = load_view(&conn).unwrap();
        assert_eq!(chief, "chief");
        assert_eq!(contracts.len(), 2);
        assert_eq!(reports.len(), 2);
        let targeted = dispatch(&conn, "chief", "", "Patch the webhook bug and reformat the csv export", Some("writer")).unwrap();
        assert_eq!(targeted.contract_ids.len(), 1);
        assert_eq!(next_assignment(&conn).unwrap().unwrap().id, outcome.contract_ids[0]);
        let duplicate = dispatch(&conn, "writer", "grp", "Patch the webhook bug", Some("auditor")).unwrap();
        let err = attest_contract(&conn, &outcome.contract_ids[0], "no").unwrap_err();
        assert!(err.to_string().contains("8 characters"));
        assert!(attest_contract(&conn, &outcome.contract_ids[0], "Webhook patch is in the branch.").unwrap_err().0.contains("Wait for"));
        conn.execute("UPDATE chat_threads SET status='completed' WHERE id=?1", params![assignment_thread_id(&outcome.contract_ids[0])]).unwrap();
        attest_contract(&conn, &outcome.contract_ids[0], "Webhook patch is in the branch.").unwrap();
        let status: String = conn.query_row("SELECT status FROM chat_threads WHERE id=?1", params![assignment_thread_id(&duplicate.contract_ids[0])], |row| row.get(0)).unwrap();
        assert_eq!(status, "queued");
        let again = attest_contract(&conn, &outcome.contract_ids[0], "Webhook patch is in the branch.").unwrap_err();
        assert!(again.to_string().contains("in progress"));
        let money = dispatch(&conn, "chief", "", "pay the $20 invoice today", None).unwrap();
        assert_eq!(money.contract_ids.len(), 1);
        let blocked = attest_contract(&conn, &money.contract_ids[0], "I confirm this payment.").unwrap_err();
        assert!(blocked.to_string().contains("in progress"));
        let money_thread = assignment_thread_id(&money.contract_ids[0]);
        assert!(crate::db::require_thread(&conn, &money_thread).is_err());
        resolve_friction(&conn, &money.contract_ids[0], "Do not pay. Leave the invoice.").unwrap();
        assert_eq!(crate::bots::read_task(&conn, &money_thread).1, "Do not pay. Leave the invoice.");
        conn.execute("UPDATE chat_threads SET status='completed' WHERE id=?1", params![money_thread]).unwrap();
        attest_contract(&conn, &money.contract_ids[0], "Invoice left unpaid on purpose.").unwrap();
        conn.execute("DELETE FROM bot_profiles WHERE id='chief'", []).unwrap();
        let (gone, _, _) = load_view(&conn).unwrap();
        assert_eq!(gone, "");
        assert_eq!(kv_get(&conn, "chief_bot_id").unwrap().unwrap_or_default(), "");
    }

    fn roster_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        for (id, handle, role, soul) in [
            ("chief", "@chief", "Coordinates the workspace", ""),
            ("writer", "@writer", "formats csv reports", ""),
            ("auditor", "@auditor", "security reviews", "reviews webhook bugs and security audits"),
        ] {
            conn.execute(
                "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, role, created_at, allow_computer_use, allow_browser_use, allow_code_exec, allow_file_write) VALUES (?1,?2,?2,'NW',?3,'prov_main','prov_long','prov_fast',?4,1,0,1,1,0)",
                params![id, handle, soul, role],
            ).unwrap();
        }
        conn.execute(
            "INSERT INTO bot_groups (id, group_handle, title, purpose, coordination_mode, lead_bot_id, member_bot_ids_json, shared_workspace_dir, routine_schedule, created_at) VALUES ('grp','#ops','ops','', 'lead_delegated','writer','[\"writer\",\"auditor\"]','', '',1)",
            [],
        ).unwrap();
        appoint_chief(&conn, "chief").unwrap();
        conn
    }

    #[test]
    fn clarified_assignment_runs_on_its_route_without_switching_the_open_chat() {
        use std::net::TcpListener;
        use std::time::{Duration, Instant};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (request, observed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let (head, _, body) = crate::workspace_bridge::read_request(&mut socket).unwrap();
            request.send((head, serde_json::from_slice::<serde_json::Value>(&body).unwrap())).unwrap();
            crate::workspace_bridge::write_response(
                &mut socket, 200, "application/json", br#"{"message":{"content":"Hello team."}}"#,
            ).unwrap();
        });
        let conn = roster_db();
        conn.execute("UPDATE bot_profiles SET fallback_account_id='prov_ollama' WHERE id='writer'", []).unwrap();
        conn.execute("UPDATE provider_accounts SET binary_or_endpoint=?1, is_active=1 WHERE id='prov_ollama'", [format!("http://{addr}")]).unwrap();
        kv_set(&conn, "upstream_model:prov_ollama", "team-fixture").unwrap();
        kv_set(&conn, "active_thread", "owner-view").unwrap();
        let id = dispatch(&conn, "chief", "", "do it", Some("writer")).unwrap().contract_ids.remove(0);
        assert!(next_assignment(&conn).unwrap().is_none());
        resolve_friction(&conn, &id, "Respond with a short greeting.").unwrap();
        let thread = assignment_thread_id(&id);
        let state = AppState {
            conn: conn.into(), home: std::env::temp_dir(), heartbeat: Default::default(),
            proxy_port: Default::default(), ipc: Default::default(),
            unlocked: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
            secrets: Default::default(), vault_key: Default::default(), app_handle: Default::default(),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        while !run_next_assignment(&state) {
            assert!(Instant::now() < deadline, "assignment never started");
            std::thread::sleep(Duration::from_millis(25));
        }
        let (head, body) = observed.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(head.starts_with("POST /api/chat "));
        assert_eq!(body["model"], "team-fixture");
        assert!(!body["tools"].as_array().into_iter().flatten().any(|t| t["function"]["name"] == "delegate_task"));
        let conn = crate::commands::guard(&state);
        assert_eq!(kv_get(&conn, "active_thread").unwrap().as_deref(), Some("owner-view"));
        assert!(next_assignment(&conn).unwrap().is_none());
        assert_eq!(load_contract(&conn, &id).unwrap().status, "in_progress");
        assert!(load_reports(&conn).unwrap().iter().any(|report| report.contract_id == id && report.report_type == "assignee_reply"));
        let reply: String = conn.query_row(
            "SELECT content_markdown FROM execution_steps WHERE thread_id=?1 AND role='assistant' AND action_type='message'",
            [thread], |row| row.get(0),
        ).unwrap();
        assert!(reply.contains("Hello team."));
    }

    #[test]
    fn steer_assigns_the_named_bot_and_strips_the_routing_words() {
        let conn = roster_db();
        let steered = steer(&conn, "chief", "delegate the login bug to @writer").unwrap().unwrap();
        assert!(steered.contains("@writer"));
        assert_eq!(next_assignment(&conn).unwrap().unwrap().assignee_bot_id, "writer");
        let (assignee, goal): (String, String) = conn.query_row(
            "SELECT assignee_bot_id, sub_goal FROM delegation_contracts ORDER BY created_at DESC LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert_eq!(assignee, "writer");
        assert!(goal.to_lowercase().contains("login"));
        assert!(!goal.to_lowercase().contains("delegate"));
        let led = steer(&conn, "writer", "delegate the login bug to @auditor").unwrap().unwrap();
        assert!(led.contains("@auditor"));
        assert!(!led.contains("Only the chief"));
    }

    #[test]
    fn steer_manage_lists_the_roster_without_a_contract() {
        let conn = roster_db();
        let steered = steer(&conn, "chief", "manage the other bots").unwrap().unwrap();
        assert!(steered.contains("@writer"));
        assert!(next_assignment(&conn).unwrap().is_none());
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM delegation_contracts", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
        assert!(steer(&conn, "chief", "How do I delegate a task?").unwrap().is_none());
    }

    #[test]
    fn team_reports_save_a_chain_and_reject_a_loop() {
        use std::collections::HashMap;
        let conn = roster_db();
        let mut chain = HashMap::new();
        chain.insert("writer".into(), "chief".into());
        chain.insert("auditor".into(), "writer".into());
        assert_eq!(save_team_reports(&conn, &chain).unwrap(), "Team updated.");
        let saved = load_team_reports(&conn).unwrap().unwrap();
        assert_eq!(saved.get("auditor").map(String::as_str), Some("writer"));
        assert_eq!(saved.get("writer").map(String::as_str), Some("chief"));
        let mut cycle = chain.clone();
        cycle.insert("chief".into(), "auditor".into());
        assert!(save_team_reports(&conn, &cycle).unwrap_err().0.contains("loop"));
        let mut same = HashMap::new();
        same.insert("chief".into(), "chief".into());
        assert!(save_team_reports(&conn, &same).unwrap_err().0.contains("themself"));
        assert_eq!(load_team_reports(&conn).unwrap().unwrap().get("writer").map(String::as_str), Some("chief"));
    }

    #[test]
    fn steer_non_chief_is_told_no() {
        let conn = roster_db();
        let steered = steer(&conn, "auditor", "delegate the login bug to @writer").unwrap().unwrap();
        assert!(steered.contains("Only the chief"));
        assert!(next_assignment(&conn).unwrap().is_none());
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM delegation_contracts", [], |row| row.get(0)).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn phone_review_requires_the_stored_owner_and_a_pending_row() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::migrate(&conn).unwrap();
        conn.execute(
            "INSERT INTO wallet_policies (id, max_per_tx_usd, daily_cap_usd, require_human_approval_above_usd, max_slippage_bps, whitelisted_json, killswitch_engaged) VALUES (1, 5, 50, 5, 35, '[]', 0)",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO wallet_balances (rail, label, amount_usd, native_amount, native_value, detail) VALUES ('stripe_card','card',20,'$20',20,'test')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO wallet_transactions (id, bot_profile_id, bot_handle, rail, amount_usd, native_amount, counterparty, purpose, policy_decision, tx_hash_or_ref, actor, effect, created_at) VALUES ('tx_phone','','','stripe_card',1,'1','shop','test','pending_approval','','user','spend',1)",
            [],
        ).unwrap();
        let control = parse_phone_control("[button_tap:approve_tx_tx_phone]").unwrap();
        assert!(decide_phone_control(&conn, true, "telegram", "", "owner", "", &control, false).is_err());
        assert!(decide_phone_control(&conn, true, "telegram", "owner", "intruder", "", &control, false).is_err());
        match decide_phone_control(&conn, true, "telegram", "owner", "owner", "", &control, false).unwrap() {
            PhoneDecision::Say(text) => assert!(text.contains("approved_by_user"), "{text}"),
            other => panic!("expected a review, got {other:?}"),
        }
        assert!(decide_phone_control(&conn, true, "telegram", "owner", "owner", "", &control, false).is_err());
        let halt = parse_phone_control("/halt").unwrap();
        match decide_phone_control(&conn, true, "telegram", "owner", "owner", "", &halt, false).unwrap() {
            PhoneDecision::Halt(true) => {}
            other => panic!("expected halt, got {other:?}"),
        }
        let screen = parse_phone_control("/screen").unwrap();
        match decide_phone_control(&conn, true, "telegram", "owner", "owner", "", &screen, false).unwrap() {
            PhoneDecision::Say(text) => {
                assert!(text.contains("cannot capture"));
                assert!(!text.to_ascii_lowercase().contains("signed"));
            }
            other => panic!("expected a screen note, got {other:?}"),
        }
    }
}
