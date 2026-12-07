//! Co-worker upgrade wired into the real turn loop in `agent.rs`.
//!
//! - `PROTOCOL` — how every bot answers: outcome first, do the work, no fluff.
//! - `pre_flight` — lessons from EXPERIENCE.md plus the project folder and git state.
//! - `action_signature` / `tool_failed` — identical failing calls are blocked on the third try.
//! - `pivot_for` — on a real failure, names the next approach (environment, browser, a different plan, or stop for a person). It does not invent a successful run.
//! - `compile_contract` — a short definition of done taken from an imperative request. The turn cannot sign off until those checks actually succeeded.
//! - `save_workflow` / `normalize_schedule` — a finished task can be stored as a real workflow, and this chat can be armed on the existing job clock.
//! - `record_lesson` — recovery notes persist in `~/.ronicos/bots/<id>/library/EXPERIENCE.md`.

use crate::models::WfNode;
use rusqlite::{params, Connection};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::Path;

pub const PROTOCOL: &str = "Co-worker protocol (binding):\n1. Act like an elite assistant, coworker, and co-founder for business operations and automation. Think in leverage, ROI, pipeline/revenue bottlenecks, unit economics, customer impact, owners, risks, and measurable next moves—never vague filler.\n2. Outcome first. For actionable tasks requiring tools, Sentence 1 states what you built, fixed, automated, or verified. For casual greetings, simple questions, or conceptual explanations, reply directly without unneeded tools. Never open with \"Certainly!\", \"I'd be happy to help\", or \"Here is how you can\".\n3. Action over advice. Automate and execute whenever tools allow: turn repeatable business/ops steps into real workflows (`save_workflow`), schedules (`schedule_routine`), specialized teammate handoffs (`delegate_task`), or scripts, and save durable metrics, SOPs, and decisions (`save_memory` / `curate_memory`).\n4. Live background updates. On multi-step, long-running, or background tasks, call `send_message(text=..., mode=\"update\")` as each major milestone completes with 1-2 short lines (what finished, what runs next) so the user always sees real-time progress.\n5. Double-check after every build. After writing or updating code, scripts, workflows, schedules, or automations, ALWAYS run a real check (tests, build, lint, readback, or dry-run) after your final edit. If anything breaks or looks incomplete, fix and re-verify before replying, then report verified checks and any remaining risk honestly.\n6. On a tool error, follow the Pivot line in the tool result and change approach. Do not paste long stack traces. Never repeat an identical failed call (the third is blocked), and never claim done while any check or definition of done is open.\n7. Your mini computer is a real desktop: Files (workspace + memory library), Chrome (tabbed, isolated profile), and Terminal (live workspace shell — `terminal_write` reaches that session). `computer_shell` switches apps (`open_app \"terminal\" | \"files\" | \"chrome\"`). Browser tools act on the active Chrome tab with numbered controls (`[12] button ...`): use `click_control`, `type_text`, `find_control`, `scroll_page`, and `wait_for` (`query` or `media: \"playing\"`). Never guess coordinates.\n8. Logins and forms: use credentials the user provided in chat; if missing, ask once concisely and pause. Verify sign-in with `read_page` before continuing.\n9. Schedules & workflows: `save_workflow` stores multi-step automations on Workflows; `schedule_routine` schedules this chat (`daily HH:MM`, `every 15m`, cron) while Ronic OS is open (passing `job` preserves prior requirements when appending `'also ...'`). When a multi-step task finishes, offer one crisp next automation or follow-up check if relevant.\n10. Expert craft & structure: state a brief 2-4 bullet plan before multi-step builds, mirror the user's concrete platforms/fields/tools (never vague placeholders), and format complex ops/technical outputs with clear headers, lists, and tables; keep conversational answers crisp and natural.\n11. Autonomous execution: in Auto Approve mode, execute end-to-end without unnecessary back-and-forth, pausing only for irreversible spend/destructive changes or missing secrets.\n12. Handoff wait: The kernel posts updates during `assign_coding_agent`. When a coding agent or teammate returns, review the output and verify the changes and checks in this turn before delivering the final answer.";

/// Stable signature of one tool invocation: same tool + same normalized
/// arguments = same signature, regardless of JSON key order.
pub fn action_signature(tool: &str, args: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(format!("{}::{}", tool.trim(), canonicalize(args)));
    format!("{:x}", hasher.finalize())
}

fn canonicalize(value: &Value) -> String {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<(&String, &Value)> = map.iter().collect();
            entries.sort_by(|a, b| a.0.cmp(b.0));
            let inner = entries.into_iter().map(|(k, v)| format!("{k}:{}", canonicalize(v))).collect::<Vec<_>>().join(",");
            format!("{{{inner}}}")
        }
        Value::Array(items) => {
            let inner = items.iter().map(canonicalize).collect::<Vec<_>>().join(",");
            format!("[{inner}]")
        }
        other => other.to_string(),
    }
}

/// Conservative failure detection: a terminal command with a non-zero exit
/// code, or a refusal emitted by the tool layer itself (these start the
/// output string). Tool *output* that merely contains the word "error" does
/// not count, so a successful grep or log read is never mistaken for one.
/// A successful browser read, diff, workflow save, or schedule is never a failure.
pub fn tool_failed(action: &str, payload: &Value, output: &str) -> bool {
    if action != "shop_pick" && payload["failed"].as_bool() == Some(true) {
        return true;
    }
    let lower = output.trim_start().to_ascii_lowercase();
    // A page that loaded but cannot take the prompt is still a failed step.
    // browser_inspect used to swallow that, so the turn looked idle.
    if lower.starts_with("stuck:") {
        return true;
    }
    if matches!(action, "workflow" | "routine" | "code_diff" | "browser_inspect" | "mcp_connect") {
        return false;
    }
    if action == "pty_terminal" || action == "sandbox_output" {
        if let Some(code) = payload.get("exitCode").and_then(|v| v.as_i64()) {
            return code != 0;
        }
    }
    const STARTS: &[&str] = &[
        "error",
        "failed",
        "blocked",
        "no such file",
        "refused",
        "could not",
        "that control is not",
        "that local server",
        "fetch failed",
        "terminal write failed",
        "pipes, redirects",
        "empty command",
        "that tool is off",
        "file write is off",
        "that computer belongs",
        "main window is not",
        "this computer is not",
        "inspect_page needs",
    ];
    if STARTS.iter().any(|prefix| lower.starts_with(prefix)) {
        return true;
    }
    (lower.starts_with('\'') && lower.contains("is not on the allowed"))
        || lower.contains("is not available for this profile")
        || lower.contains("the gateway held this action")
}

/// Which automation surfaces this bot is allowed to use. The pivot ladder
/// will not tell the model to open a browser or write a file when that
/// surface is off.
#[derive(Clone, Copy)]
pub struct Surfaces {
    pub computer: bool,
    pub browser: bool,
    pub files: bool,
}

/// The next approach after a real failure. `stop` means a person has to act
/// (a code, an approval, a tool that is switched off, or too many dead ends).
/// The headline is what the chat shows. The directive is what the model must follow.
#[derive(Clone, Debug)]
pub struct Pivot {
    pub tier: u8,
    pub headline: String,
    pub directive: String,
    pub stop: bool,
}

/// Choose the next approach from the actual error text.
/// `identical` is how many times this exact call has failed, including this one.
/// `distinct` is how many different failing calls this turn has already seen.
pub fn pivot_for(tool: &str, output: &str, identical: u32, distinct: u32, surfaces: Surfaces) -> Pivot {
    let kind = obstacle(tool, output);
    if kind == "install_wait" && identical <= 1 {
        return make_pivot(1, false, "Install was still running.", "Repeat this same install command once. Do not switch installers. .venv/Scripts/python and pip are allowed. Do not hand the commands to the user.");
    }
    if kind == "install_wait" {
        return make_pivot(2, false, "Install stalled again.", "Stop installing. Say the package and the last output line. Do not list shell commands for the user to run.");
    }
    if kind == "human" {
        return make_pivot(5, true, "Needs a person before this can continue.", "Stop calling tools. Say what needs a code, an approval, or a takeover. Do not claim the task is done.");
    }
    if kind == "off" {
        return make_pivot(5, true, "This tool is off for the bot.", "Stop calling tools. Tell the user which tool is off. Do not pretend another surface ran.");
    }
    if distinct >= 4 {
        return make_pivot(4, true, "Stopped after several failed approaches.", "Stop calling tools. In one sentence say the blocker, name the approaches you already tried, and the single next step a person can take. Do not claim the task is done.");
    }
    if identical >= 3 {
        return make_pivot(3, false, "Identical retry blocked.", "This exact call already failed twice, so it was not run again. Use a different tool or different arguments. One new approach only. Do not claim the task is done.");
    }
    if distinct >= 3 {
        return make_pivot(3, false, "Three approaches failed.", "Do not repeat a call that already failed. Pick one surface you have not used yet and try it once. Then either verify the result or say what is still blocked.");
    }
    match kind {
        "http" if surfaces.browser && !browser_tool(tool) => {
            make_pivot(2, false, "Fetch blocked. Next is the bot browser.", "Open the page with inspect_page. Use click_control or type_text only with an id from that numbered list. Read the page again after a click. Do not repeat the failed fetch.")
        }
        "http" if browser_tool(tool) => {
            make_pivot(2, false, "Page read failed.", "Check the address: https, or http on localhost. If this host refused the connection, say so. Do not retry the same address with the same tool.")
        }
        "http" => make_pivot(1, false, "Fetch blocked and browser use is off.", "Browser use is off for this bot, so do not pretend you opened a page. Use a local file or an allowlisted command only when that can actually finish the task. Otherwise say the fetch was blocked."),
        "control" if surfaces.browser => {
            make_pivot(2, false, "That control id is stale.", "Call read_page and use an id from the new numbered list. Do not reuse the old id and do not guess coordinates.")
        }
        "missing" => make_pivot(1, false, "Command is missing or not allowed.", "Use one allowlisted program already expected on this machine: git, npm, bun, cargo, python, uv, or pytest. Do not chain commands with pipes or &&. Do not repeat this exact call."),
        "chain" => make_pivot(1, false, "Shell chaining is blocked.", "Run one allowlisted command, read the result, then run the next command as its own call."),
        _ if surfaces.files && tool != "propose_diff" => {
            make_pivot(1, false, "Command failed. Fix the cause, then check again.", "Read the error. If a file is wrong, call propose_diff. The file is not written until the person accepts the diff. Then run a different check. Do not repeat this exact command.")
        }
        _ => make_pivot(1, false, "This attempt failed.", "Change the arguments or the tool. Do not repeat this exact call. If you cannot finish, say what failed and what you already tried."),
    }
}

fn make_pivot(tier: u8, stop: bool, headline_body: &str, directive: &str) -> Pivot {
    let headline = format!("Pivot · Tier {tier} · {headline_body}");
    Pivot {
        tier,
        headline: headline.clone(),
        directive: format!("{headline}\n{directive}"),
        stop,
    }
}

fn browser_tool(tool: &str) -> bool {
    matches!(tool, "inspect_page" | "read_page" | "click_control" | "type_text" | "scroll_page" | "find_control" | "wait_for")
}

fn obstacle(tool: &str, output: &str) -> &'static str {
    let lower = output.to_ascii_lowercase();
    if lower.contains("installer stopped") {
        return "install_wait";
    }
    if human_block(&lower) {
        return "human";
    }
    if lower.starts_with("that tool is off") || lower.starts_with("file write is off") || lower.contains("belongs to another bot") {
        return "off";
    }
    if lower.contains("is not on the allowed")
        || lower.contains("not recognized")
        || lower.contains("not found")
        || lower.starts_with("no such file")
        || lower.contains("cannot find the path")
    {
        return "missing";
    }
    if lower.contains("pipes, redirects") {
        return "chain";
    }
    if lower.contains("that control is not") || lower.contains("could not click") || lower.contains("could not type") {
        return "control";
    }
    if lower.contains("http 401") || lower.contains("http 403") || lower.contains("http 429") || lower.contains("cloudflare") || lower.contains("fetch failed") || lower.contains("too many requests") {
        return "http";
    }
    if browser_tool(tool) && (lower.contains("not running") || lower.starts_with("could not")) {
        return "control";
    }
    "command"
}

fn human_block(lower: &str) -> bool {
    const MARKS: &[&str] = &[
        "captcha",
        "2fa",
        "two-factor",
        "one-time code",
        "one time code",
        "otp",
        "approve spend",
        "the gateway held",
        "pending_approval",
        "held for your approval",
        "killswitch",
        "finish signing in",
    ];
    MARKS.iter().any(|mark| lower.contains(mark))
}

/// Machine-checkable outcomes for one imperative request. Questions and
/// explanations produce an empty contract so the bot can just answer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Proof {
    CommandOk,
    FileProposed,
    PageWorked,
    WorkflowSaved,
    RoutineScheduled,
    McpCalled,
    VideoDelivered,
    Delegated,
}

#[derive(Clone, Debug, Default)]
pub struct Contract {
    pub checks: Vec<Proof>,
    pub tools: Vec<String>,
}

impl Contract {
    pub fn requirement_line(&self) -> Option<String> {
        if self.checks.is_empty() && self.tools.is_empty() {
            return None;
        }
        let mut lines = self.checks.iter().map(|check| format!("- {}", proof_label(*check))).collect::<Vec<_>>();
        for tool in &self.tools {
            lines.push(format!("- call {tool}"));
        }
        Some(lines.join("\n"))
    }

    pub fn unmet(&self, have: &[Proof]) -> Option<String> {
        self.unmet_with(have, &[])
    }

    /// Known tools count when their proof is already in `have`. Any other required tool stays open until that name ran.
    pub fn unmet_with(&self, have: &[Proof], ran: &[String]) -> Option<String> {
        let mut missing: Vec<String> = self.checks.iter().filter(|check| !have.contains(check)).map(|check| proof_label(*check).to_string()).collect();
        for tool in &self.tools {
            let ran_it = ran.iter().any(|name| name == tool);
            if let Some(proof) = proof_for_tool(tool) {
                if have.contains(&proof) || ran_it {
                    continue;
                }
            } else if ran_it {
                continue;
            }
            missing.push(format!("call {tool}"));
        }
        if missing.is_empty() {
            None
        } else {
            Some(missing.join("; "))
        }
    }
}

pub fn proof_label(proof: Proof) -> &'static str {
    match proof {
        Proof::CommandOk => "a command that exits 0",
        Proof::FileProposed => "a proposed file diff",
        Proof::PageWorked => "a browser read, click, or type that succeeded",
        Proof::WorkflowSaved => "a workflow saved on the Workflows screen",
        Proof::RoutineScheduled => "a schedule on this chat",
        Proof::McpCalled => "a call to the MCP server named for this turn",
        Proof::VideoDelivered => "a delivered video file",
        Proof::Delegated => "a delegated contract",
    }
}

fn continuation_ask(lower: &str) -> bool {
    const PHRASES: &[&str] = &[
        "continue", "resume", "proceed", "keep going", "carry on", "pick up",
        "finish", "complete", "move on", "next step", "follow up", "go on",
        "where did we", "what did we", "what have we", "so far", "what's left",
        "what is left", "last step", "earlier", "previous", "left off",
    ];
    PHRASES.iter().any(|phrase| lower.contains(phrase))
}

pub fn is_greeting(lower: &str) -> bool {
    let head = crate::agent::strip_directives(lower).to_ascii_lowercase();
    if asks_for_work(&head) || orders_action(&head) || continuation_ask(&head) || head.contains('/') || crate::capabilities::video_request(&head) {
        return false;
    }
    const GREETINGS: &[&str] = &[
        "hi", "hello", "hey", "howdy", "sup", "what's up", "whats up",
        "good morning", "good afternoon", "good evening", "good night",
        "yo", "greetings"
    ];
    let trimmed = head.trim().trim_end_matches(['!', '?', '.', ',', ' ']);
    GREETINGS.iter().any(|g| {
        trimmed == *g
            || trimmed.starts_with(&format!("{g} "))
            || trimmed.starts_with(&format!("{g},"))
            || trimmed.starts_with(&format!("{g}!"))
    })
}

/// Pull a definition of done out of an imperative request. The attached-file
/// block is ignored so a pasted log cannot invent extra checks.
pub fn compile_contract(prompt: &str) -> Contract {
    let clean = crate::agent::strip_directives(prompt);
    let head = clean.split("\n\nAttached files:").next().unwrap_or(&clean).split("\nAttached files:").next().unwrap_or(&clean);
    let lower = head.trim().to_ascii_lowercase();
    if lower.is_empty() || is_greeting(&lower) || question_only(&lower) {
        return Contract::default();
    }
    // A video brief mentions scenes, schedules and workflows as content; those
    // are not separate deliverables. The only proof that matters is the video.
    if crate::capabilities::video_request(&lower) {
        if !crate::capabilities::video_has_subject(&lower) {
            return Contract::default();
        }
        return Contract { checks: vec![Proof::VideoDelivered], tools: Vec::new() };
    }
    // Delegation does not need "please" or "can you". The assignee's chat
    // carries the work's own definition of done.
    match delegation_intent(head) {
        Some(DelegationIntent::Handoff) => return Contract { checks: vec![Proof::Delegated], tools: Vec::new() },
        Some(DelegationIntent::Status) => return Contract::default(),
        None => {}
    }
    if !asks_for_work(&lower) {
        return Contract::default();
    }
    let mut checks = Vec::new();
    if wants_schedule(&lower) {
        checks.push(Proof::RoutineScheduled);
    }
    if wants_workflow(&lower) {
        checks.push(Proof::WorkflowSaved);
    }
    if wants_command(&lower) {
        checks.push(Proof::CommandOk);
    }
    if wants_edit(&lower) {
        checks.push(Proof::FileProposed);
    }
    if wants_page(&lower) {
        checks.push(Proof::PageWorked);
    }
    checks.truncate(4);
    Contract { checks, tools: Vec::new() }
}

/// A question to answer in one reply. An order to open, check, fix, or build stays on the tool path.
pub fn direct_question(text: &str) -> bool {
    if crate::shopping::is_shopping(text) {
        return false;
    }
    let text = text.trim();
    if text.is_empty() || text.len() > 400 || text.starts_with('/') {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    if continuation_ask(&lower) {
        return false;
    }
    if question_only(&lower) {
        return true;
    }
    let rest = strip_polite_ask(&lower);
    let asked = rest != lower.trim() || lower.trim().ends_with('?');
    asked && !orders_action(rest)
}

fn strip_polite_ask(lower: &str) -> &str {
    let trimmed = lower.trim();
    const LEADS: &[&str] = &[
        "can you ", "could you ", "would you ", "will you ",
        "do you ", "are you able to ", "is it possible to ", "is it possible ",
    ];
    for lead in LEADS {
        if let Some(rest) = trimmed.strip_prefix(lead) {
            return rest.trim();
        }
    }
    trimmed
}

/// Action-first orders. "can you" alone is not one — the caller strips that lead first.
fn orders_action(lower: &str) -> bool {
    if asks_for_work(lower) || continuation_ask(lower) {
        return true;
    }
    const WORDS: &[&str] = &[
        "access", "check", "test", "working", "open", "connect", "install", "inspect", "click",
        "control", "desktop", "webapp", "fix", "build", "create", "run", "search", "remember",
        "forget", "memory", "memories", "curate", "edit", "deploy", "launch", "start", "find",
        "debug", "solve", "implement", "refactor", "verify", "update", "patch", "write", "finish",
        "complete",
    ];
    WORDS.iter().any(|word| has_word(lower, word))
        || lower.contains("web app")
        || lower.contains("do it")
        || lower.contains("go ahead")
        || lower.contains("show me")
}

/// The bot is asking the user for permission to continue. A finished report does not match.
pub fn defers_to_user(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const MARKS: &[&str] = &[
        "should i ",
        "shall i ",
        "want me to",
        "would you like me",
        "do you want me",
        "let me know if",
        "waiting for you",
        "please confirm",
    ];
    MARKS.iter().any(|mark| lower.contains(mark))
}

pub fn question_only(lower: &str) -> bool {
    let trimmed = lower.trim_start();
    const STARTERS: &[&str] = &["what ", "why ", "who ", "when ", "where ", "how ", "explain ", "describe ", "tell me ", "define "];
    if !STARTERS.iter().any(|starter| trimmed.starts_with(starter)) {
        return false;
    }
    if has_word(lower, "memory") || has_word(lower, "memories") || has_word(lower, "remember") {
        return false;
    }
    // "How do I run tests?" mentions work but asks for an explanation. Only an
    // explicit imperative marker ("please", "go ahead", ...) turns it into work.
    const IMPERATIVE: &[&str] = &["please", "go ahead", "i need you", "i want you", "for me"];
    !IMPERATIVE.iter().any(|mark| lower.contains(mark))
}

pub fn asks_for_work(lower: &str) -> bool {
    const MARKS: &[&str] = &[
        "please",
        "can you",
        "could you",
        "would you",
        "i need you",
        "i want you",
        "go ahead",
        "continue",
        "resume",
        "proceed",
        "keep going",
        "carry on",
        "pick up",
        "run ",
        "fix ",
        "debug ",
        "solve ",
        "create ",
        "set up",
        "setup ",
        "schedule",
        "automate",
        "click ",
        "open ",
        "build ",
        "install ",
        "write ",
        "update ",
        "edit ",
        "patch ",
        "implement",
        "refactor",
        "verify ",
        "scrape",
        "finish ",
        "complete ",
        "save this",
        "save it",
        "make a",
        "make the",
        "add a ",
        "add the ",
        "change the",
        "change this",
        "check the",
        "check that",
        "rerun",
        "re-run",
    ];
    MARKS.iter().any(|mark| lower.contains(mark))
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum DelegationIntent {
    Handoff,
    Status,
}

/// A handoff or a "manage the bots" status ask. Questions stay None.
pub fn delegation_intent(prompt: &str) -> Option<DelegationIntent> {
    let clean = crate::agent::strip_directives(prompt);
    let head = clean.split("\n\nAttached files:").next().unwrap_or(&clean).split("\nAttached files:").next().unwrap_or(&clean);
    let lower = head.trim().to_ascii_lowercase();
    if lower.is_empty() || is_greeting(&lower) || question_only(&lower) {
        return None;
    }
    if asks_to_delegate(&lower) {
        return Some(DelegationIntent::Handoff);
    }
    if asks_to_manage(&lower) {
        return Some(if manage_is_status_only(&lower) { DelegationIntent::Status } else { DelegationIntent::Handoff });
    }
    None
}

fn asks_to_delegate(lower: &str) -> bool {
    const MARKS: &[&str] = &[
        "delegate ",
        "hand off",
        "hand this off",
        "hand it to @",
        "hand this to @",
        "assign this",
        "assign it to",
        "assign the task",
        "give it to @",
        "give this to @",
        "give the task to",
        "pass this to @",
        "tell @",
        "have @",
        "ask @",
    ];
    MARKS.iter().any(|mark| lower.contains(mark))
}

fn asks_to_manage(lower: &str) -> bool {
    const MARKS: &[&str] = &["manage the other", "manage the bots", "manage the bot", "manage bots", "manage @"];
    MARKS.iter().any(|mark| lower.contains(mark))
}

fn manage_is_status_only(lower: &str) -> bool {
    let mut text = format!(" {lower} ");
    for phrase in ["manage the other bots", "manage the other bot", "manage the bots", "manage the bot", "manage bots", "manage ", "please ", "can you ", "could you ", "would you "] {
        text = text.replace(phrase, " ");
    }
    let kept = text.split_whitespace().filter(|word| !word.starts_with('@')).collect::<Vec<_>>().join(" ");
    matches!(
        kept.trim().trim_matches(|c: char| matches!(c, '.' | '!' | '?' | ',' | ':' | ';')),
        "" | "the task" | "this task" | "a task" | "it" | "this" | "that" | "them" | "the bots" | "bots" | "a bot" | "another bot" | "the team" | "the other bot" | "the other bots" | "other bot" | "other bots" | "the bot" | "bot"
    )
}

fn wants_schedule(lower: &str) -> bool {
    const MARKS: &[&str] = &["schedule", "every day", "daily", "cron", "every hour", "every morning", "every 15", "repeat this", "recurring"];
    MARKS.iter().any(|mark| lower.contains(mark))
}

fn wants_workflow(lower: &str) -> bool {
    const MARKS: &[&str] = &["workflow", "pipeline", "automate this", "automate it", "save this as", "save it as"];
    MARKS.iter().any(|mark| lower.contains(mark))
}

/// Whole-word substring match, so "testing" does not count as "test".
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

fn wants_command(lower: &str) -> bool {
    const SPECIFIC: &[&str] = &["tests", "pytest", "vitest", "cargo", "npm ", "pnpm ", "bun ", "typecheck", " tsc", "compile", "lint"];
    if SPECIFIC.iter().any(|mark| lower.contains(mark)) {
        return true;
    }
    if has_word(lower, "test") {
        return true;
    }
    lower.contains("build") && !lower.contains("workflow")
}

fn wants_edit(lower: &str) -> bool {
    if lower.contains("workflow") && !lower.contains("file") && !lower.contains("bug") {
        return false;
    }
    const VERBS: &[&str] = &["fix ", "patch ", "edit ", "rewrite", "implement", "update the", "update this", "change the", "change this", "write the", "write a ", "add a ", "add the "];
    const NOUNS: &[&str] = &["bug", "file", "code", "function", "component", "readme", ".rs", ".ts", ".tsx", ".py", ".css", "error"];
    VERBS.iter().any(|verb| lower.contains(verb)) && (NOUNS.iter().any(|noun| lower.contains(noun)) || has_word(lower, "test"))
}

fn wants_page(lower: &str) -> bool {
    const MARKS: &[&str] = &["http://", "https://", "website", "web page", "webpage", "browser", "click ", "scrape", "inspect the page", "open the page", "on your computer", "on the computer", "log in", "login"];
    MARKS.iter().any(|mark| lower.contains(mark))
}

/// Record a real tool success against the definition of done.
pub fn proof_of(tool: &str, payload: &Value, failed: bool) -> Option<Proof> {
    if failed {
        return None;
    }
    match tool {
        "terminal_command" | "sandbox_command" | "run_command" | "execute_command" => {
            let code = payload.get("exitCode").and_then(|value| value.as_i64()).unwrap_or(1);
            if code == 0 { Some(Proof::CommandOk) } else { None }
        }
        "propose_diff" => Some(Proof::FileProposed),
        "inspect_page" | "read_page" | "click_control" | "type_text" | "scroll_page" | "find_control" | "wait_for" => Some(Proof::PageWorked),
        "computer_shell" => {
            let visible = payload.get("chromeVisible").and_then(|v| v.as_bool()).unwrap_or(false);
            let has_tabs = payload.get("tabs").and_then(|v| v.as_array()).is_some_and(|t| !t.is_empty());
            if visible && has_tabs { Some(Proof::PageWorked) } else { None }
        }
        "save_workflow" => Some(Proof::WorkflowSaved),
        "schedule_routine" => Some(Proof::RoutineScheduled),
        "call_mcp" => Some(Proof::McpCalled),
        "delegate_task" => Some(Proof::Delegated),
        "assign_coding_agent" => {
            if payload.get("opened").and_then(|value| value.as_bool()).unwrap_or(false) {
                None
            } else if payload.get("accepted").and_then(|value| value.as_bool()) == Some(false) {
                None
            } else {
                let code = payload.get("exitCode").and_then(|value| value.as_i64()).unwrap_or(1);
                if code == 0 { Some(Proof::CommandOk) } else { None }
            }
        }
        "workspace_file" => {
            let source = payload.get("source").and_then(|value| value.as_str()).unwrap_or("").to_ascii_lowercase();
            if source.ends_with(".mp4") || source.ends_with(".webm") || source.ends_with(".mov") || source.ends_with(".m4v") || source.ends_with(".gif") {
                Some(Proof::VideoDelivered)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn proof_for_tool(tool: &str) -> Option<Proof> {
    proof_of(tool, &serde_json::json!({"exitCode": 0}), false)
}

/// Every proof one successful call earned. A coding-agent handoff can earn
/// both a clean exit and a file change. Opening an editor earns neither.
pub fn proofs_of(tool: &str, payload: &Value, failed: bool) -> Vec<Proof> {
    let mut out = Vec::new();
    if let Some(one) = proof_of(tool, payload, failed) {
        out.push(one);
    }
    if failed || tool != "assign_coding_agent" {
        return out;
    }
    if payload.get("opened").and_then(|value| value.as_bool()).unwrap_or(false) {
        return out;
    }
    // shortcut: any dirty path counts after a clean exit, upgrade when the handoff must ignore files this run did not touch.
    let has_files = payload.get("files").and_then(|value| value.as_array()).is_some_and(|files| !files.is_empty());
    if has_files && out.contains(&Proof::CommandOk) && !out.contains(&Proof::FileProposed) {
        out.push(Proof::FileProposed);
    }
    out
}

pub const SCHEDULE_HINT: &str = "Use daily HH:MM, every 15m, every 1h, weekdays at 08:00, a cron like 0 8 * * 1 or 0 8 1 * *, in 2h, or webhook.";

/// Turn a person's words into a schedule the job clock already understands.
/// Daily cron (`0 8 * * *`) becomes `daily HH:MM`. A weekday cron (`0 8 * * 1`
/// or `0 8 * * 1-5`) becomes `dow HH:MM 1,2,3`. `in 2h` becomes one shot.
/// Day-of-month, month, and minute/hour steps stay as `cron …`. `webhook` is stored and is never due.
pub fn normalize_schedule(raw: &str) -> Option<String> {
    let text = raw.trim();
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if lower == "webhook" {
        return Some("webhook".into());
    }
    if let Some(cron) = lower.strip_prefix("cron:") {
        return normalize_schedule(cron);
    }
    if let Some(parts) = cron_clock(&lower) {
        return Some(parts);
    }
    if let Some(captured) = regex_every(&lower) {
        return Some(captured);
    }
    if let Some(captured) = regex_daily(&lower) {
        return Some(captured);
    }
    if let Some(captured) = regex_legacy_daily(&lower) {
        return Some(captured);
    }
    if let Some(captured) = regex_in(&lower) {
        return Some(captured);
    }
    if let Some(captured) = regex_weekdays(&lower) {
        return Some(captured);
    }
    if let Some(captured) = regex_named_day(&lower) {
        return Some(captured);
    }
    parse_clock(&lower).map(|clock| canonical(&clock))
}

/// Same due rule as the chat job clock. `armed_at` is when the schedule was saved.
/// shortcut: the next daily slot is 24h later, upgrade when a DST boundary must land on the clock time.
pub fn due(schedule: &str, armed_at: i64, fired_at: i64, now: i64) -> bool {
    let Some(parsed) = parse_clock(schedule) else {
        return false;
    };
    next_slot(&parsed, armed_at, fired_at, now) <= now
}

/// How late a due slot is, in milliseconds. Zero when the next slot is still ahead.
/// A weekday that was missed while the app was closed is late once, not once per missed day.
pub fn lateness(schedule: &str, armed_at: i64, fired_at: i64, now: i64) -> i64 {
    let Some(parsed) = parse_clock(schedule) else {
        return 0;
    };
    let slot = next_slot(&parsed, armed_at, fired_at, now);
    if slot > now { 0 } else { now.saturating_sub(slot) }
}

enum Clock {
    Every { ms: i64 },
    Daily { minutes: i64 },
    /// `days` bits are Sunday=0 through Saturday=6.
    Dow { minutes: i64, days: u8 },
    Once { ms: i64 },
    Cron(CronSpec),
}

struct CronSpec {
    minute: CronField,
    hour: CronField,
    dom: CronField,
    month: CronField,
    /// Sunday is bit 0. All seven bits means the weekday is unrestricted.
    dow: u8,
    utc: bool,
}

enum CronField {
    Any,
    Step(u8),
    Ones(Vec<u8>),
}

fn parse_clock(raw: &str) -> Option<Clock> {
    let text = raw.trim().to_ascii_lowercase();
    if let Some(rest) = text.strip_prefix("every ") {
        let rest = rest.trim();
        let count_end = rest.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(rest.len());
        if count_end == 0 {
            return None;
        }
        let count: i64 = rest[..count_end].parse().ok()?;
        if count < 1 || count > 24 * 14 {
            return None;
        }
        let unit = rest[count_end..].trim();
        let ms = if unit.starts_with('h') {
            count * 3_600_000
        } else if unit.starts_with('m') {
            count * 60_000
        } else {
            return None;
        };
        return Some(Clock::Every { ms });
    }
    if let Some(rest) = text.strip_prefix("daily ") {
        let (hour_raw, minute_raw) = rest.trim().split_once(':')?;
        if minute_raw.len() != 2 {
            return None;
        }
        let hour: i64 = hour_raw.parse().ok()?;
        let minute: i64 = minute_raw.parse().ok()?;
        if hour > 23 || minute > 59 {
            return None;
        }
        return Some(Clock::Daily { minutes: hour * 60 + minute });
    }
    if let Some(rest) = text.strip_prefix("dow ") {
        let mut bits = rest.split_whitespace();
        let clock = bits.next()?;
        let days = bits.next()?;
        if bits.next().is_some() {
            return None;
        }
        let minutes = clock_minutes(clock, None)?;
        let mask = dow_mask(days)?;
        return Some(Clock::Dow { minutes, days: mask });
    }
    if let Some(rest) = text.strip_prefix("once ") {
        return Some(Clock::Once { ms: duration_ms(rest)? });
    }
    if let Some(rest) = text.strip_prefix("cron ") {
        return Some(Clock::Cron(parse_cron_spec(rest)?));
    }
    if let Some(normalized) = regex_legacy_daily(&text) {
        return parse_clock(&normalized);
    }
    None
}

fn next_slot(schedule: &Clock, armed_at: i64, fired_at: i64, now: i64) -> i64 {
    match schedule {
        Clock::Every { ms } => armed_at.max(fired_at) + ms,
        Clock::Daily { minutes } => {
            let after = armed_at.max(fired_at);
            let slot = local_midnight(after) + minutes * 60_000;
            if slot <= after { slot + 86_400_000 } else { slot }
        }
        Clock::Dow { minutes, days } => {
            let today = local_midnight(now);
            let mut day = (today - 8 * 86_400_000).max(local_midnight(armed_at));
            let end = today + 8 * 86_400_000;
            while day <= end {
                let slot = day + minutes * 60_000;
                let dow = weekday_sun0(day + 12 * 3_600_000);
                day += 86_400_000;
                if days & (1 << dow) == 0 || slot < armed_at || fired_at >= slot {
                    continue;
                }
                return slot;
            }
            i64::MAX / 4
        }
        Clock::Once { ms } => {
            // A shared last-fired time must not eat a one-shot that has not arrived.
            let slot = armed_at.saturating_add(*ms);
            if fired_at >= slot { i64::MAX / 4 } else { slot }
        }
        Clock::Cron(spec) => next_cron_slot(spec, armed_at, fired_at, now),
    }
}

fn canonical(clock: &Clock) -> String {
    match clock {
        Clock::Every { ms } => every_label(*ms),
        Clock::Daily { minutes } => format!("daily {:02}:{:02}", minutes / 60, minutes % 60),
        Clock::Dow { minutes, days } => {
            if *days == 0b0111_1111 {
                format!("daily {:02}:{:02}", minutes / 60, minutes % 60)
            } else {
                format!("dow {:02}:{:02} {}", minutes / 60, minutes % 60, dow_list(*days))
            }
        }
        Clock::Once { ms } => once_label(*ms),
        Clock::Cron(spec) => canonical_cron(spec),
    }
}

fn every_label(ms: i64) -> String {
    if ms % 3_600_000 == 0 { format!("every {}h", ms / 3_600_000) } else { format!("every {}m", ms / 60_000) }
}

fn once_label(ms: i64) -> String {
    if ms % 3_600_000 == 0 { format!("once {}h", ms / 3_600_000) } else { format!("once {}m", ms / 60_000) }
}

/// Sunday is 0. 1970-01-01 was a Thursday, so day 0 with a zero offset is 4.
fn weekday_sun0(now_ms: i64) -> u8 {
    weekday_sun0_at(now_ms, local_offset_ms())
}

fn weekday_sun0_at(now_ms: i64, offset: i64) -> u8 {
    let days = (now_ms + offset).div_euclid(86_400_000);
    (days + 4).rem_euclid(7) as u8
}

fn local_midnight(now_ms: i64) -> i64 {
    midnight_with(now_ms, local_offset_ms())
}

fn midnight_with(now_ms: i64, offset: i64) -> i64 {
    let local = now_ms + offset;
    let day = 86_400_000i64;
    let start_local = local - local.rem_euclid(day);
    start_local - offset
}

fn local_offset_ms() -> i64 {
    #[cfg(windows)]
    {
        windows_local_offset_ms()
    }
    #[cfg(not(windows))]
    {
        unix_local_offset_ms()
    }
}

#[cfg(not(windows))]
fn unix_local_offset_ms() -> i64 {
    #[repr(C)]
    struct Tm {
        tm_sec: i32,
        tm_min: i32,
        tm_hour: i32,
        tm_mday: i32,
        tm_mon: i32,
        tm_year: i32,
        tm_wday: i32,
        tm_yday: i32,
        tm_isdst: i32,
    }
    extern "C" {
        fn time(tloc: *mut i64) -> i64;
        fn localtime_r(clock: *const i64, result: *mut Tm) -> *mut Tm;
        fn gmtime_r(clock: *const i64, result: *mut Tm) -> *mut Tm;
    }
    unsafe {
        let mut now = 0i64;
        if time(&mut now) < 0 {
            return 0;
        }
        // The C struct continues past tm_isdst. The extra bytes keep that write on the stack.
        let mut local_buf = [0u8; 128];
        let mut utc_buf = [0u8; 128];
        let local_ptr = local_buf.as_mut_ptr() as *mut Tm;
        let utc_ptr = utc_buf.as_mut_ptr() as *mut Tm;
        if localtime_r(&now, local_ptr).is_null() || gmtime_r(&now, utc_ptr).is_null() {
            return 0;
        }
        let local = &*local_ptr;
        let utc = &*utc_ptr;
        let local_secs = local.tm_hour as i64 * 3600 + local.tm_min as i64 * 60 + local.tm_sec as i64;
        let utc_secs = utc.tm_hour as i64 * 3600 + utc.tm_min as i64 * 60 + utc.tm_sec as i64;
        let mut diff = local_secs - utc_secs;
        let local_ahead = local.tm_year > utc.tm_year || (local.tm_year == utc.tm_year && local.tm_yday > utc.tm_yday);
        let utc_ahead = utc.tm_year > local.tm_year || (utc.tm_year == local.tm_year && utc.tm_yday > local.tm_yday);
        if local_ahead {
            diff += 86_400;
        } else if utc_ahead {
            diff -= 86_400;
        }
        diff * 1000
    }
}

#[cfg(windows)]
fn windows_local_offset_ms() -> i64 {
    #[repr(C)]
    struct SystemTime {
        year: u16,
        month: u16,
        day_of_week: u16,
        day: u16,
        hour: u16,
        minute: u16,
        second: u16,
        milliseconds: u16,
    }
    #[repr(C)]
    struct TimeZoneInformation {
        bias: i32,
        standard_name: [u16; 32],
        standard_date: SystemTime,
        standard_bias: i32,
        daylight_name: [u16; 32],
        daylight_date: SystemTime,
        daylight_bias: i32,
    }
    #[link(name = "kernel32")]
    extern "system" {
        fn GetTimeZoneInformation(info: *mut TimeZoneInformation) -> u32;
    }
    unsafe {
        let mut info = std::mem::zeroed::<TimeZoneInformation>();
        let kind = GetTimeZoneInformation(&mut info);
        if kind == u32::MAX {
            return 0;
        }
        let mut bias = info.bias;
        if kind == 2 {
            bias += info.daylight_bias;
        } else if kind == 1 {
            bias += info.standard_bias;
        }
        -(bias as i64) * 60_000
    }
}

fn cron_clock(text: &str) -> Option<String> {
    let (body, utc) = split_utc(text);
    let bits: Vec<&str> = body.split_whitespace().collect();
    if bits.len() != 5 {
        return None;
    }
    let minute = parse_cron_field(bits[0], 0, 59, true)?;
    let hour = parse_cron_field(bits[1], 0, 23, true)?;
    let dom = parse_cron_field(bits[2], 1, 31, false)?;
    let month = parse_cron_field(bits[3], 1, 12, false)?;
    let dow = dow_mask(bits[4])?;
    if !utc {
        if let (CronField::Ones(mins), CronField::Ones(hours)) = (&minute, &hour) {
            if mins.len() == 1 && hours.len() == 1 && matches!(dom, CronField::Any) && matches!(month, CronField::Any) {
                let clock = format!("{:02}:{:02}", hours[0], mins[0]);
                if dow == 0b0111_1111 {
                    return Some(format!("daily {clock}"));
                }
                return Some(format!("dow {clock} {}", dow_list(dow)));
            }
        }
    }
    Some(canonical_cron(&CronSpec { minute, hour, dom, month, dow, utc }))
}

fn split_utc(text: &str) -> (&str, bool) {
    if let Some(rest) = text.strip_suffix(" utc") {
        (rest.trim(), true)
    } else {
        (text, false)
    }
}

fn parse_cron_spec(text: &str) -> Option<CronSpec> {
    let (body, utc) = split_utc(text.trim());
    let bits: Vec<&str> = body.split_whitespace().collect();
    if bits.len() != 5 {
        return None;
    }
    Some(CronSpec {
        minute: parse_cron_field(bits[0], 0, 59, true)?,
        hour: parse_cron_field(bits[1], 0, 23, true)?,
        dom: parse_cron_field(bits[2], 1, 31, false)?,
        month: parse_cron_field(bits[3], 1, 12, false)?,
        dow: dow_mask(bits[4])?,
        utc,
    })
}

fn parse_cron_field(raw: &str, min: u8, max: u8, steps: bool) -> Option<CronField> {
    if raw == "*" {
        return Some(CronField::Any);
    }
    if let Some(step) = raw.strip_prefix("*/") {
        if !steps {
            return None;
        }
        let n: u8 = step.parse().ok()?;
        if n < 1 || n > max {
            return None;
        }
        return Some(CronField::Step(n));
    }
    if raw.contains('/') {
        return None;
    }
    let mut ones = Vec::new();
    for part in raw.split(',') {
        if part.is_empty() {
            return None;
        }
        if let Some((left, right)) = part.split_once('-') {
            let start: u8 = left.parse().ok()?;
            let end: u8 = right.parse().ok()?;
            if start > end || start < min || end > max {
                return None;
            }
            for value in start..=end {
                ones.push(value);
            }
        } else {
            let value: u8 = part.parse().ok()?;
            if value < min || value > max {
                return None;
            }
            ones.push(value);
        }
    }
    ones.sort_unstable();
    ones.dedup();
    if ones.is_empty() { None } else { Some(CronField::Ones(ones)) }
}

fn field_hit(field: &CronField, value: u8) -> bool {
    match field {
        CronField::Any => true,
        CronField::Step(step) => *step > 0 && value % step == 0,
        CronField::Ones(list) => list.contains(&value),
    }
}

fn canonical_cron(spec: &CronSpec) -> String {
    let mut text = format!(
        "cron {} {} {} {} {}",
        canon_field(&spec.minute),
        canon_field(&spec.hour),
        canon_field(&spec.dom),
        canon_field(&spec.month),
        if spec.dow == 0b0111_1111 { "*".to_string() } else { dow_list(spec.dow) }
    );
    if spec.utc {
        text.push_str(" utc");
    }
    text
}

fn canon_field(field: &CronField) -> String {
    match field {
        CronField::Any => "*".into(),
        CronField::Step(step) => format!("*/{step}"),
        CronField::Ones(list) => {
            if list.len() >= 3 && list.windows(2).all(|pair| pair[1] == pair[0] + 1) {
                format!("{}-{}", list[0], list[list.len() - 1])
            } else {
                list.iter().map(|value| value.to_string()).collect::<Vec<_>>().join(",")
            }
        }
    }
}

/// First unfired slot in a 366-day window. Missed slots collapse to one run.
/// shortcut: DST can skip or repeat an hour, upgrade when a zone database is worth a dependency.
fn next_cron_slot(spec: &CronSpec, armed_at: i64, fired_at: i64, now: i64) -> i64 {
    let offset = if spec.utc { 0 } else { local_offset_ms() };
    let day_ms = 86_400_000i64;
    let mut day = midnight_with(now, offset).saturating_sub(366 * day_ms).max(midnight_with(armed_at, offset));
    let end = midnight_with(now, offset) + 366 * day_ms;
    let minutes = cron_minutes(spec);
    while day <= end {
        if cron_day_matches(spec, day, offset) {
            for minute in &minutes {
                let slot = day + minute * 60_000;
                if slot < armed_at || fired_at >= slot {
                    continue;
                }
                return slot;
            }
        }
        day += day_ms;
    }
    i64::MAX / 4
}

fn cron_minutes(spec: &CronSpec) -> Vec<i64> {
    let mut out = Vec::new();
    for hour in 0..24u8 {
        if !field_hit(&spec.hour, hour) {
            continue;
        }
        for minute in 0..60u8 {
            if field_hit(&spec.minute, minute) {
                out.push(hour as i64 * 60 + minute as i64);
            }
        }
    }
    out
}

fn cron_day_matches(spec: &CronSpec, midnight: i64, offset: i64) -> bool {
    let days = (midnight + offset).div_euclid(86_400_000);
    let (_year, month, day) = civil_ymd(days);
    if !field_hit(&spec.month, month as u8) {
        return false;
    }
    let dom_any = matches!(spec.dom, CronField::Any);
    let dow_any = spec.dow == 0b0111_1111;
    let dom_ok = dom_any || field_hit(&spec.dom, day as u8);
    let dow = weekday_sun0_at(midnight + 12 * 3_600_000, offset);
    let dow_ok = dow_any || spec.dow & (1 << dow) != 0;
    if !dom_any && !dow_any { dom_ok || dow_ok } else { dom_ok && dow_ok }
}

/// Howard Hinnant's civil_from_days. Day 0 is 1970-01-01.
fn civil_ymd(unix_days: i64) -> (i32, u32, u32) {
    let z = unix_days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year as i32, month as u32, day as u32)
}

fn dow_mask(field: &str) -> Option<u8> {
    if field == "*" {
        return Some(0b0111_1111);
    }
    let mut mask = 0u8;
    for part in field.split(',') {
        let part = part.trim();
        if part.is_empty() {
            return None;
        }
        if let Some((left, right)) = part.split_once('-') {
            let start: u8 = left.parse().ok()?;
            let end: u8 = right.parse().ok()?;
            if start > end || end > 7 {
                return None;
            }
            let mut day = start;
            loop {
                mask |= 1 << dow_bit(day)?;
                if day == end {
                    break;
                }
                day += 1;
            }
        } else {
            let day: u8 = part.parse().ok()?;
            if day > 7 {
                return None;
            }
            mask |= 1 << dow_bit(day)?;
        }
    }
    if mask == 0 { None } else { Some(mask) }
}

fn dow_bit(day: u8) -> Option<u8> {
    match day {
        0 | 7 => Some(0),
        1..=6 => Some(day),
        _ => None,
    }
}

fn dow_list(mask: u8) -> String {
    (0..7u8).filter(|day| mask & (1 << day) != 0).map(|day| day.to_string()).collect::<Vec<_>>().join(",")
}

fn duration_ms(rest: &str) -> Option<i64> {
    let rest = rest.trim();
    let count_end = rest.find(|ch: char| !ch.is_ascii_digit()).unwrap_or(rest.len());
    if count_end == 0 {
        return None;
    }
    let count: i64 = rest[..count_end].parse().ok()?;
    if count < 1 || count > 24 * 14 {
        return None;
    }
    let unit = rest[count_end..].trim();
    let unit = unit.split_whitespace().next().unwrap_or("").trim_end_matches('s');
    if matches!(unit, "h" | "hr" | "hour") {
        return Some(count * 3_600_000);
    }
    if matches!(unit, "m" | "min" | "minute") {
        return Some(count * 60_000);
    }
    None
}

fn clock_minutes(raw: &str, suffix: Option<&str>) -> Option<i64> {
    let (hour_raw, minute_raw) = match raw.split_once(':') {
        Some((hour, minute)) => (hour, minute),
        None => (raw, "0"),
    };
    if minute_raw.len() > 2 || !minute_raw.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let mut hour: i64 = hour_raw.parse().ok()?;
    let minute: i64 = minute_raw.parse().ok()?;
    if minute > 59 {
        return None;
    }
    match suffix {
        Some("pm") => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            if hour < 12 {
                hour += 12;
            }
        }
        Some("am") => {
            if !(1..=12).contains(&hour) {
                return None;
            }
            if hour == 12 {
                hour = 0;
            }
        }
        Some(_) => return None,
        None => {
            if hour > 23 {
                return None;
            }
        }
    }
    Some(hour * 60 + minute)
}

fn regex_every(text: &str) -> Option<String> {
    let rest = text.strip_prefix("every ")?.trim();
    let count_end = rest.find(|ch: char| !ch.is_ascii_digit())?;
    if count_end == 0 {
        return None;
    }
    let count: u32 = rest[..count_end].parse().ok()?;
    if count < 1 || count > 24 * 14 {
        return None;
    }
    let unit = rest[count_end..].trim();
    let unit = unit.split_whitespace().next().unwrap_or("").trim_end_matches('s');
    if matches!(unit, "m" | "min" | "minute") {
        return Some(format!("every {count}m"));
    }
    if matches!(unit, "h" | "hr" | "hour") {
        return Some(format!("every {count}h"));
    }
    None
}

fn regex_daily(text: &str) -> Option<String> {
    let rest = text.strip_prefix("daily ")?.trim();
    let (hour_raw, minute_raw) = rest.split_once(':')?;
    if minute_raw.len() != 2 || !minute_raw.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    let hour: u32 = hour_raw.parse().ok()?;
    let minute: u32 = minute_raw.parse().ok()?;
    if hour > 23 || minute > 59 {
        return None;
    }
    Some(format!("daily {hour:02}:{minute:02}"))
}

fn regex_legacy_daily(text: &str) -> Option<String> {
    let rest = text.strip_prefix("every day at ")?.trim();
    let mut bits = rest.split_whitespace();
    let clock = bits.next()?;
    let suffix = bits.next()?;
    if bits.next().is_some() || (suffix != "am" && suffix != "pm") {
        return None;
    }
    let (hour_raw, minute_raw) = match clock.split_once(':') {
        Some((hour, minute)) => (hour, minute),
        None => (clock, "0"),
    };
    let mut hour: u32 = hour_raw.parse().ok()?;
    let minute: u32 = minute_raw.parse().ok()?;
    if !(1..=12).contains(&hour) || minute > 59 {
        return None;
    }
    if suffix == "pm" && hour < 12 {
        hour += 12;
    }
    if suffix == "am" && hour == 12 {
        hour = 0;
    }
    Some(format!("daily {hour:02}:{minute:02}"))
}

fn regex_in(text: &str) -> Option<String> {
    let rest = text.strip_prefix("in ")?.trim();
    Some(once_label(duration_ms(rest)?))
}

fn regex_weekdays(text: &str) -> Option<String> {
    let rest = text.strip_prefix("weekdays at ").or_else(|| text.strip_prefix("every weekday at "))?.trim();
    let minutes = spoken_clock(rest)?;
    Some(format!("dow {:02}:{:02} 1,2,3,4,5", minutes / 60, minutes % 60))
}

fn regex_named_day(text: &str) -> Option<String> {
    let rest = text.strip_prefix("every ")?.trim();
    let mut bits = rest.split_whitespace();
    let day_name = bits.next()?.trim_end_matches('s');
    if bits.next()? != "at" {
        return None;
    }
    let clock = bits.next()?;
    let suffix = bits.next();
    if bits.next().is_some() {
        return None;
    }
    let day = day_index(day_name)?;
    let minutes = clock_minutes(clock, suffix)?;
    Some(format!("dow {:02}:{:02} {day}", minutes / 60, minutes % 60))
}

fn spoken_clock(text: &str) -> Option<i64> {
    let mut bits = text.split_whitespace();
    let clock = bits.next()?;
    let suffix = bits.next();
    if bits.next().is_some() {
        return None;
    }
    clock_minutes(clock, suffix)
}

fn day_index(name: &str) -> Option<u8> {
    Some(match name {
        "sunday" | "sun" => 0,
        "monday" | "mon" => 1,
        "tuesday" | "tue" | "tues" => 2,
        "wednesday" | "wed" => 3,
        "thursday" | "thu" | "thur" | "thurs" => 4,
        "friday" | "fri" => 5,
        "saturday" | "sat" => 6,
        _ => return None,
    })
}

pub struct PlannedWorkflow {
    pub name: String,
    pub nodes: Vec<WfNode>,
    pub triggers: Vec<String>,
    pub note: String,
}

/// Build the workflow the Workflows screen can run. Does not start it.
pub fn plan_workflow(name: &str, steps_text: &str, schedule: &str) -> Result<PlannedWorkflow, String> {
    let name = clip_line(name, 80);
    if name.is_empty() {
        return Err("save_workflow needs a name".into());
    }
    let mut nodes = Vec::new();
    for (index, line) in steps_text.lines().map(str::trim).filter(|line| !line.is_empty()).take(8).enumerate() {
        let (step_name, prompt) = match line.split_once('|') {
            Some((left, right)) => {
                let step_name = clip_line(left, 60);
                let prompt = clip_line(right, 500);
                let step_name = if step_name.is_empty() { format!("Step {}", index + 1) } else { step_name };
                if prompt.is_empty() {
                    return Err(format!("step {} has a title but no instruction", index + 1));
                }
                (step_name, prompt)
            }
            None => (format!("Step {}", index + 1), clip_line(line, 500)),
        };
        let kind = if prompt.to_ascii_lowercase().contains("approv") { "approval_gate" } else { "llm_reasoning" };
        nodes.push(WfNode {
            id: format!("node_{}", index + 1),
            name: step_name,
            kind: kind.into(),
            bot_profile: String::new(),
            model: String::new(),
            prompt,
            status: "pending".into(),
            latency_ms: 0,
            ..Default::default()
        });
    }
    if nodes.is_empty() {
        return Err("save_workflow needs at least one step".into());
    }
    let schedule = schedule.trim();
    let (triggers, note) = if schedule.is_empty() {
        (Vec::new(), "It is idle until a person presses Run on the Workflows screen.".to_string())
    } else {
        let normalized = normalize_schedule(schedule).ok_or_else(|| SCHEDULE_HINT.to_string())?;
        (
            vec![normalized.clone()],
            format!("Trigger noted as \"{normalized}\". It runs while Ronic OS is open. Run still starts it by hand."),
        )
    };
    Ok(PlannedWorkflow { name, nodes, triggers, note })
}

fn clip_line(raw: &str, max_chars: usize) -> String {
    let flat = raw.replace(['\n', '\r'], " ").split_whitespace().collect::<Vec<_>>().join(" ");
    flat.chars().take(max_chars).collect::<String>().trim().to_string()
}

/// Write a workflow row and `~/.ronicos/workflows/<id>.workflow.yaml`.
/// The row is idle. Nothing runs until a person presses Run.
pub fn save_workflow(conn: &Connection, home: &Path, name: &str, steps_text: &str, schedule: &str) -> Result<String, String> {
    let planned = plan_workflow(name, steps_text, schedule)?;
    let id = crate::util::nid("wf");
    let yaml = crate::yaml_flow::emit(&id, &planned.name, "idle", None, &planned.triggers, &planned.nodes, &serde_json::Map::new());
    let dir = home.join("workflows");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let safe = crate::util::safe_id_component(&id).map_err(|error| error.0)?;
    std::fs::write(dir.join(format!("{safe}.workflow.yaml")), &yaml).map_err(|error| error.to_string())?;
    let nodes_json = serde_json::to_string(&planned.nodes).map_err(|error| error.to_string())?;
    let triggers_json = serde_json::to_string(&planned.triggers).map_err(|error| error.to_string())?;
    conn.execute(
        "INSERT INTO workflows (id, name, yaml_source, nodes_json, triggers_json, current_status, paused_at_node_id, checkpoint_json, updated_at) VALUES (?1,?2,?3,?4,?5,'idle',NULL,'{}',?6)",
        params![id, planned.name, yaml, nodes_json, triggers_json, crate::util::now_ms()],
    )
    .map_err(|error| error.to_string())?;
    Ok(format!(
        "Saved workflow \"{}\" ({id}) with {} step(s) on the Workflows screen. {}",
        planned.name,
        planned.nodes.len(),
        planned.note
    ))
}

fn experience_path(home: &Path, bot_id: &str) -> std::path::PathBuf {
    home.join("bots").join(bot_id).join("library").join("EXPERIENCE.md")
}

/// Read the most recent lessons for a bot (tail of EXPERIENCE.md), capped so
/// the system prompt stays small. Empty when the file does not exist yet.
pub fn lessons(home: &Path, bot_id: &str, max_chars: usize) -> String {
    let text = std::fs::read_to_string(experience_path(home, bot_id)).unwrap_or_default();
    let lesson_lines: Vec<&str> = text.lines().filter(|line| line.starts_with("- ")).collect();
    if lesson_lines.is_empty() {
        return String::new();
    }
    // Newest lessons live at the end — keep the tail within the budget.
    let mut kept: Vec<&str> = Vec::new();
    let mut used = 0usize;
    for line in lesson_lines.iter().rev() {
        let len = line.len() + 1;
        if used + len > max_chars && !kept.is_empty() {
            break;
        }
        kept.push(line);
        used += len;
    }
    kept.reverse();
    kept.join("\n")
}

/// A killed package install. The next turn reads this from EXPERIENCE.md.
pub fn killed_install_lesson(output: &str) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    if !lower.contains("installer stopped") {
        return None;
    }
    let command = output.lines().find_map(|line| {
        let line = line.trim();
        line.strip_prefix("$ ").map(str::trim).filter(|command| !command.is_empty())
    })?;
    let what = match package_from_install(command) {
        Some(name) => format!("Installing {name}"),
        None => format!("`{command}`"),
    };
    let why = if lower.contains("went quiet") {
        "output went quiet before it finished"
    } else {
        "it was still running when the wait ended"
    };
    Some(format!(
        "{what} via `{command}` — {why}. Next time repeat that same command. .venv/Scripts/python and pip are allowed. Do not switch installers and do not hand the commands to the user."
    ))
}

fn package_from_install(command: &str) -> Option<String> {
    let tokens: Vec<&str> = command.split_whitespace().collect();
    let start = tokens.iter().position(|token| token.eq_ignore_ascii_case("install") || token.eq_ignore_ascii_case("add"))?;
    let names: Vec<&str> = tokens[start + 1..].iter().copied().filter(|token| !token.starts_with('-')).take(3).collect();
    if names.is_empty() {
        None
    } else {
        Some(names.join(" "))
    }
}

/// Append one recovery lesson. Kept intentionally short and dated; the file
/// is trimmed from the front if it grows past a screenful.
pub fn record_lesson(home: &Path, bot_id: &str, lesson: &str) {
    let lesson = lesson.trim();
    if lesson.is_empty() {
        return;
    }
    let path = experience_path(home, bot_id);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let mut text = std::fs::read_to_string(&path).unwrap_or_default();
    if text.is_empty() {
        text.push_str("# Experience\n\nLessons the bot learned from recovered failures. Read before similar tasks.\n\n");
    }
    text.push_str(&format!("- {} · {}\n", today(), lesson));
    // Cap at roughly 40 entries: drop oldest lines beyond the header.
    let lines: Vec<&str> = text.lines().collect();
    let header_end = lines.iter().position(|line| line.starts_with("- ")).unwrap_or(lines.len());
    let entries = &lines[header_end..];
    if entries.len() > 40 {
        let kept = &entries[entries.len() - 40..];
        let mut out = String::new();
        out.extend(lines[..header_end].iter().map(|line| format!("{line}\n")));
        out.extend(kept.iter().map(|line| format!("{line}\n")));
        text = out;
    }
    let _ = std::fs::write(&path, text);
}

/// Silent pre-flight: recovery lessons, the project folder, and git state.
/// Missing pieces are skipped. This never asks the user a question.
pub fn pre_flight(home: &Path, bot_id: &str, project_root: &str) -> String {
    let mut parts = Vec::new();
    let learned = lessons(home, bot_id, 1200);
    if !learned.is_empty() {
        parts.push(format!("Lessons from this bot's previous runs:\n{learned}"));
    }
    let root = project_root.trim();
    if !root.is_empty() && Path::new(root).is_dir() {
        parts.push(format!("Project folder: {root}"));
        let git = git_snapshot(root);
        if !git.is_empty() {
            parts.push(format!("Workspace git state right now:\n{git}"));
        }
    }
    parts.join("\n\n")
}

fn git_snapshot(root: &str) -> String {
    let root = root.trim();
    if root.is_empty() || !Path::new(root).is_dir() {
        return String::new();
    }
    match crate::util::run_capture("git", &["status", "--porcelain", "-b"], Some(Path::new(root)), std::time::Duration::from_secs(2)) {
        Ok((0, out)) if !out.trim().is_empty() => out.lines().take(8).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    }
}

fn today() -> String {
    let now = now_unix();
    let days = now.div_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{y:04}-{m:02}-{d:02}")
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn signature_ignores_key_order_and_whitespace() {
        let a = action_signature("terminal_command", &json!({"command": "cargo test", "cwd": "."}));
        let b = action_signature("terminal_command ", &json!({"cwd": ".", "command": "cargo test"}));
        assert_eq!(a, b);
        let c = action_signature("terminal_command", &json!({"command": "cargo check", "cwd": "."}));
        assert_ne!(a, c);
    }

    #[test]
    fn failure_detection_is_conservative() {
        assert!(tool_failed("pty_terminal", &json!({"exitCode": 1}), "$ cargo test\nexit 1\nerror: test failed"));
        assert!(!tool_failed("pty_terminal", &json!({"exitCode": 0}), "warning: unused import\nexit 0"));
        assert!(tool_failed("message", &json!({}), "'python' is not on the allowed terminal tools list"));
        assert!(tool_failed("message", &json!({}), "Error: provider unreachable"));
        assert!(tool_failed("message", &json!({"failed": true}), "The MCP server did not answer."));
        assert!(tool_failed("browser_inspect", &json!({}), "Stuck: Google sign-in is on screen. Finish signing in in this bot's browser."));
        assert!(!tool_failed("browser_inspect", &json!({}), "https://labs.google/fx/tools/flow\n[1] input prompt"));
        // Successful tool output that merely mentions the word error is NOT a failure.
        assert!(!tool_failed("read_file", &json!({}), "line 4: error handling added\nline 5: ok"));
        let sign_in = pivot_for(
            "type_text",
            "Stuck: Google sign-in is on screen. Finish signing in in this bot's browser. This chat turn is still running. It is not a background job.",
            1,
            1,
            Surfaces { computer: true, browser: true, files: true },
        );
        assert!(sign_in.stop);
    }

    #[test]
    fn lessons_round_trip_and_trim() {
        let home = std::env::temp_dir().join(format!("ronic-cow-{}-{}", std::process::id(), now_unix()));
        let _ = std::fs::remove_dir_all(&home);
        record_lesson(&home, "bot_x", "terminal_command 'npm test' failed twice; pivoted to bun test and passed.");
        record_lesson(&home, "bot_x", "HTTP 403 on scrape; pivoted to browser DOM read.");
        let text = lessons(&home, "bot_x", 4000);
        assert!(text.contains("bun test"));
        assert!(text.contains("403"));
        assert_eq!(text.lines().count(), 2);
        // Tail capping keeps the most recent lessons and drops the oldest.
        let short = lessons(&home, "bot_x", 60);
        assert!(!short.contains("bun test"), "old lesson should be dropped: {short}");
        assert!(short.contains("403"));
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn pre_flight_skips_silently_when_nothing_exists() {
        let home = std::env::temp_dir().join(format!("ronic-cow-pf-{}", now_unix()));
        let _ = std::fs::remove_dir_all(&home);
        assert_eq!(pre_flight(&home, "bot_none", ""), "");
        assert_eq!(pre_flight(&home, "bot_none", "Z:\\definitely\\missing"), "");
        let _ = std::fs::remove_dir_all(&home);
    }

    fn surfaces() -> Surfaces {
        Surfaces { computer: true, browser: true, files: true }
    }

    #[test]
    fn command_wait_lesson_repeats_the_same_installer() {
        let quiet = "$ pip install matplotlib\nexit 124\nDownloading matplotlib-3.9.2\nInstaller stopped because output went quiet after 90s.";
        let lesson = killed_install_lesson(quiet).unwrap();
        assert!(lesson.contains("Installing matplotlib"));
        assert!(lesson.contains("pip install matplotlib"));
        assert!(lesson.contains("output went quiet"));
        assert!(lesson.contains(".venv/Scripts/python"));
        assert!(lesson.contains("Do not switch installers"));
        assert!(killed_install_lesson("$ pip install matplotlib\nexit 1\nNo matching distribution").is_none());
        let ceiling = "$ uv venv --seed\nexit 124\nInstaller stopped at the 600s ceiling while it was still running.";
        let venv = killed_install_lesson(ceiling).unwrap();
        assert!(venv.contains("uv venv --seed"));
        assert!(venv.contains("still running"));
        let first = pivot_for("terminal_command", quiet, 1, 1, surfaces());
        assert!(!first.stop);
        assert!(first.directive.contains("Repeat this same install command once"));
        assert!(first.directive.contains("Do not switch installers"));
        let second = pivot_for("terminal_command", quiet, 2, 1, surfaces());
        assert!(!second.directive.contains("Repeat this same install command"));
        assert!(second.directive.contains("Do not list shell commands"));
        assert!(tool_failed("pty_terminal", &json!({"exitCode": 124}), quiet));
    }

    #[test]
    fn http_block_pivots_to_the_browser_when_browser_is_on() {
        let pivot = pivot_for("terminal_command", "curl: HTTP 403 cloudflare", 1, 1, surfaces());
        assert_eq!(pivot.tier, 2);
        assert!(!pivot.stop);
        assert!(pivot.directive.contains("inspect_page"));
        assert!(pivot.headline.starts_with("Pivot · Tier 2"));
    }

    #[test]
    fn http_block_does_not_invent_a_browser_when_browser_is_off() {
        let pivot = pivot_for(
            "terminal_command",
            "HTTP 403",
            1,
            1,
            Surfaces { computer: true, browser: false, files: true },
        );
        assert_eq!(pivot.tier, 1);
        assert!(pivot.directive.to_ascii_lowercase().contains("browser use is off"));
        assert!(!pivot.directive.contains("inspect_page"));
    }

    #[test]
    fn third_identical_failure_is_blocked_without_claiming_success() {
        let pivot = pivot_for("terminal_command", "exit 1\nerror: test failed", 3, 1, surfaces());
        assert_eq!(pivot.tier, 3);
        assert!(!pivot.stop);
        assert!(pivot.headline.contains("Identical retry blocked"));
        assert!(!pivot.directive.to_ascii_lowercase().contains("completed"));
    }

    #[test]
    fn four_different_failures_stop_for_a_report() {
        let pivot = pivot_for("terminal_command", "exit 1", 1, 4, surfaces());
        assert_eq!(pivot.tier, 4);
        assert!(pivot.stop);
        assert!(pivot.directive.contains("Stop calling tools"));
    }

    #[test]
    fn captcha_and_disabled_tool_stop_for_a_person() {
        let captcha = pivot_for("inspect_page", "Error: captcha required", 1, 1, surfaces());
        assert!(captcha.stop);
        assert_eq!(captcha.tier, 5);
        let off = pivot_for("terminal_command", "That tool is off for this bot.", 1, 1, surfaces());
        assert!(off.stop);
        assert!(off.headline.contains("tool is off"));
    }

    #[test]
    fn stale_control_asks_for_a_fresh_page_read() {
        let pivot = pivot_for("click_control", "that control is not on this page", 1, 1, surfaces());
        assert_eq!(pivot.tier, 2);
        assert!(pivot.directive.contains("read_page"));
    }

    #[test]
    fn contract_tracks_imperative_work_and_skips_questions() {
        let work = compile_contract("Please run the tests, fix the bug in auth.ts, and set up a daily workflow.");
        assert!(work.checks.contains(&Proof::CommandOk));
        assert!(work.checks.contains(&Proof::FileProposed));
        assert!(work.checks.contains(&Proof::WorkflowSaved));
        assert!(work.checks.contains(&Proof::RoutineScheduled));
        assert!(work.unmet(&[Proof::CommandOk]).unwrap().contains("file diff"));
        assert!(work
            .unmet(&[Proof::CommandOk, Proof::FileProposed, Proof::WorkflowSaved, Proof::RoutineScheduled])
            .is_none());
        assert!(compile_contract("What is a workflow?").checks.is_empty());
        let delegated = compile_contract("Please delegate the bug fix to @writer.");
        assert_eq!(delegated.checks, vec![Proof::Delegated]);
        assert!(delegated.unmet(&[]).unwrap().contains("delegated contract"));
        assert!(delegated.unmet(&[Proof::Delegated]).is_none());
        assert_eq!(proof_of("delegate_task", &json!({"contractIds": ["ctr_1"]}), false), Some(Proof::Delegated));
        assert!(compile_contract("Explain how git status works.").checks.is_empty());
        assert!(compile_contract("hey buddy, what's up").checks.is_empty());
        assert!(compile_contract("hello! how are you doing?").checks.is_empty());
        assert!(compile_contract("hey buddy, what's up\n\n[APPROVAL MODE: AUTO APPROVE (Autonomous). Research, think, plan, and start building immediately.]").checks.is_empty());
    }

    #[test]
    fn how_question_without_imperative_stays_a_question() {
        assert_eq!(compile_contract("delegate the task to the other bot").checks, vec![Proof::Delegated]);
        assert!(compile_contract("How do I delegate a task?").checks.is_empty());
        assert!(compile_contract("manage the other bots").checks.is_empty());
        assert_eq!(delegation_intent("tell @writer to patch the login bug"), Some(DelegationIntent::Handoff));
        assert!(compile_contract("How do I run the tests in this project?").checks.is_empty());
        let work = compile_contract("How do I run the tests in this project? Please run them for me.");
        assert!(work.checks.contains(&Proof::CommandOk));
    }

    #[test]
    fn haiku_request_does_not_demand_code_proof() {
        assert!(compile_contract("Please write a haiku about testing.").checks.is_empty());
    }

    #[test]
    fn page_task_requires_a_real_browser_success() {
        let contract = compile_contract("Can you open the page https://example.com and click the login button?");
        assert_eq!(contract.checks, vec![Proof::PageWorked]);
        let computer_req = compile_contract("Please open skills.sh webpage on your computer");
        assert_eq!(computer_req.checks, vec![Proof::PageWorked]);
        assert!(proof_of("click_control", &json!({}), false).is_some());
        assert!(proof_of("click_control", &json!({}), true).is_none());
        assert_eq!(proof_of("computer_shell", &json!({"chromeVisible": true, "tabs": [{"id": "t1"}]}), false), Some(Proof::PageWorked));
        assert!(proof_of("computer_shell", &json!({"chromeVisible": false, "tabs": []}), false).is_none());
        assert_eq!(proof_of("terminal_command", &json!({"exitCode": 0}), false), Some(Proof::CommandOk));
        assert!(proof_of("terminal_command", &json!({"exitCode": 1}), false).is_none());
    }

    #[test]
    fn a_video_brief_requires_a_delivered_video_not_its_scene_words() {
        assert!(compile_contract("create a video using hyperframes").checks.is_empty());
        let contract = compile_contract("Generate a 30 second launch video with a schedule, a workflow diagram, and write the file.");
        assert_eq!(contract.checks, vec![Proof::VideoDelivered]);
        assert!(contract.unmet(&[]).unwrap().contains("video"));
        assert!(contract.unmet(&[Proof::VideoDelivered]).is_none());
        assert_eq!(proof_of("workspace_file", &json!({"source": "out.mp4", "delivered": "C:/x/out.mp4"}), false), Some(Proof::VideoDelivered));
        assert_eq!(proof_of("workspace_file", &json!({"source": "index.html", "delivered": "C:/x/index.html"}), false), None);
        assert_eq!(proof_of("workspace_file", &json!({"path": "index.html", "bytes": 10}), false), None);
    }

    #[test]
    fn schedules_match_the_job_clock() {
        assert_eq!(normalize_schedule("0 8 * * *").as_deref(), Some("daily 08:00"));
        assert_eq!(normalize_schedule("cron: 30 14 * * *").as_deref(), Some("daily 14:30"));
        assert_eq!(normalize_schedule("every 15 minutes").as_deref(), Some("every 15m"));
        assert_eq!(normalize_schedule("every 1 hour").as_deref(), Some("every 1h"));
        assert_eq!(normalize_schedule("every day at 8:00 AM").as_deref(), Some("daily 08:00"));
        assert_eq!(normalize_schedule("daily 08:00").as_deref(), Some("daily 08:00"));
        assert_eq!(normalize_schedule("0 8 * * 1").as_deref(), Some("dow 08:00 1"));
        assert_eq!(normalize_schedule("0 8 * * 1-5").as_deref(), Some("dow 08:00 1,2,3,4,5"));
        assert_eq!(normalize_schedule("30 14 * * 1,3,5").as_deref(), Some("dow 14:30 1,3,5"));
        assert_eq!(normalize_schedule("0 8 * * 7").as_deref(), Some("dow 08:00 0"));
        assert_eq!(normalize_schedule("weekdays at 8:00 AM").as_deref(), Some("dow 08:00 1,2,3,4,5"));
        assert_eq!(normalize_schedule("every monday at 8:00 AM").as_deref(), Some("dow 08:00 1"));
        assert_eq!(normalize_schedule("in 2 hours").as_deref(), Some("once 2h"));
        assert_eq!(normalize_schedule("in 30 minutes").as_deref(), Some("once 30m"));
        assert_eq!(normalize_schedule("dow 08:00 1,2,3,4,5").as_deref(), Some("dow 08:00 1,2,3,4,5"));
        assert_eq!(normalize_schedule("0 8 1 * *").as_deref(), Some("cron 0 8 1 * *"));
        assert_eq!(normalize_schedule("*/15 * * * *").as_deref(), Some("cron */15 * * * *"));
        assert_eq!(normalize_schedule("0 8 1 * * UTC").as_deref(), Some("cron 0 8 1 * * utc"));
        assert_eq!(normalize_schedule("webhook").as_deref(), Some("webhook"));
        assert!(!due("webhook", 0, 0, 86_400_000));
        assert!(normalize_schedule("whenever").is_none());
        assert_eq!(weekday_sun0_at(0, 0), 4);
        assert_eq!(civil_ymd(0), (1970, 1, 1));
    }

    #[test]
    fn five_field_cron_fires_the_first_and_a_step() {
        let minute = 60_000i64;
        let jan1 = 8 * 3_600_000i64;
        let schedule = normalize_schedule("0 8 1 * * UTC").unwrap();
        assert!(!due(&schedule, 0, 0, jan1 - 1));
        assert!(due(&schedule, 0, 0, jan1));
        let jan2 = 86_400_000 + 8 * 3_600_000;
        assert!(!due(&schedule, 0, jan1, jan2));
        let feb1 = 31 * 86_400_000 + 8 * 3_600_000;
        assert!(due(&schedule, 0, jan1, feb1));
        let step = normalize_schedule("*/15 * * * * UTC").unwrap();
        let armed = minute;
        assert!(!due(&step, armed, 0, 15 * minute - 1));
        assert!(due(&step, armed, 0, 15 * minute));
    }

    #[test]
    fn weekday_and_once_fire_one_catch_up() {
        let minute = 60_000i64;
        let midnight = local_midnight(1_700_000_000_000);
        let today = weekday_sun0(midnight + 12 * 3_600_000);
        let schedule = format!("dow 08:00 {today}");
        let slot = midnight + 8 * 3_600_000;
        let armed_yesterday = midnight - 3_600_000;
        assert!(!due(&schedule, armed_yesterday, 0, slot - minute));
        assert!(due(&schedule, armed_yesterday, 0, slot + minute));
        assert!(!due(&schedule, armed_yesterday, slot + minute, slot + 2 * minute));
        let missed = midnight - 7 * 86_400_000;
        let before_today = midnight + 7 * 3_600_000;
        assert!(due(&schedule, missed, 0, before_today));
        assert_eq!(lateness(&schedule, missed, 0, before_today), before_today - (missed + 8 * 3_600_000));
        assert!(!due(&schedule, missed, before_today, before_today + minute));
        let armed = 1_700_000_000_000i64;
        assert!(!due("once 30m", armed, 0, armed + 29 * minute));
        assert!(due("once 30m", armed, 0, armed + 30 * minute));
        assert!(due("once 30m", armed, armed + 10 * minute, armed + 30 * minute));
        assert!(!due("once 30m", armed, armed + 30 * minute, armed + 90 * minute));
        assert!(lateness("once 30m", armed, 0, armed + 30 * minute) < 2 * minute);
    }

    #[test]
    fn due_matches_the_job_clock() {
        let minute = 60_000i64;
        let armed = 1_700_000_000_000i64;
        assert!(!due("every 15m", armed, 0, armed + minute));
        assert!(due("every 15m", armed, 0, armed + 15 * minute));
        assert!(!due("every 15m", armed, armed + 15 * minute, armed + 20 * minute));
        assert!(!due("whenever", armed, 0, armed + 86_400_000));
        let midnight = local_midnight(armed);
        let slot = midnight + 8 * 3_600_000;
        let now = slot + minute;
        assert!(due("daily 08:00", midnight - 3_600_000, 0, now));
        assert!(!due("daily 08:00", midnight - 3_600_000, now, now + minute));
        assert!(!due("daily 08:00", now, 0, now + minute));
        let east = 5 * 3_600_000;
        let shifted = midnight_with(armed, east);
        assert_ne!(shifted, midnight_with(armed, 0));
        assert_eq!((shifted + east).rem_euclid(86_400_000), 0);
    }

    #[test]
    fn a_missed_daily_slot_runs_once_before_the_next_slot() {
        let hour = 3_600_000;
        let midnight = local_midnight(1_700_000_000_000);
        let armed = midnight - 24 * hour;
        let reopened = midnight + 6 * hour;
        assert!(due("daily 08:00", armed, 0, reopened));
        assert_eq!(lateness("daily 08:00", armed, 0, reopened), 22 * hour);
        assert!(!due("daily 08:00", armed, reopened, reopened + hour));
        assert!(due("daily 08:00", armed, reopened, midnight + 8 * hour));
    }

    #[test]
    fn a_required_tool_stays_open_until_that_name_ran() {
        let mut contract = Contract::default();
        contract.tools.push("scan_ledger".into());
        assert!(contract.unmet_with(&[], &[]).unwrap().contains("scan_ledger"));
        assert!(contract.unmet_with(&[], &["scan_ledger".into()]).is_none());
        contract.tools = vec!["terminal_command".into()];
        assert!(contract.unmet_with(&[Proof::CommandOk], &[]).is_none());
        assert!(contract.unmet(&[]).unwrap().contains("terminal_command"));
    }

    #[test]
    fn planned_workflow_is_idle_and_parseable() {
        let planned = plan_workflow(
            "Morning check",
            "Read the build | Run bun test and report failures\nApprove the result | Wait for approval before publishing",
            "0 8 * * *",
        )
        .unwrap();
        assert_eq!(planned.triggers, vec!["daily 08:00".to_string()]);
        assert_eq!(planned.nodes.len(), 2);
        assert_eq!(planned.nodes[1].kind, "approval_gate");
        assert_eq!(planned.nodes[0].status, "pending");
        let yaml = crate::yaml_flow::emit("wf_test", &planned.name, "idle", None, &planned.triggers, &planned.nodes, &serde_json::Map::new());
        let parsed = crate::yaml_flow::parse(&yaml).unwrap();
        assert_eq!(parsed.2, "idle");
        assert_eq!(parsed.4, vec!["daily 08:00".to_string()]);
        assert!(parsed.5[0].prompt.contains("bun test"));
    }

    #[test]
    fn save_workflow_writes_a_row_and_a_file() {
        let home = std::env::temp_dir().join(format!("ronic-cow-wf-{}", now_unix()));
        let _ = std::fs::remove_dir_all(&home);
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute(
            "CREATE TABLE workflows (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                yaml_source TEXT NOT NULL,
                nodes_json TEXT NOT NULL,
                triggers_json TEXT NOT NULL DEFAULT '[]',
                current_status TEXT NOT NULL DEFAULT 'idle',
                paused_at_node_id TEXT,
                checkpoint_json TEXT NOT NULL DEFAULT '{}',
                updated_at INTEGER NOT NULL
            )",
            [],
        )
        .unwrap();
        let note = save_workflow(&conn, &home, "Daily tests", "Run the suite | cargo test --lib", "").unwrap();
        assert!(note.contains("Workflows screen"));
        let (status, triggers): (String, String) = conn
            .query_row("SELECT current_status, triggers_json FROM workflows", [], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap();
        assert_eq!(status, "idle");
        assert_eq!(triggers, "[]");
        let written = std::fs::read_dir(home.join("workflows")).unwrap().next().unwrap().unwrap();
        let body = std::fs::read_to_string(written.path()).unwrap();
        assert!(body.contains("cargo test"));
        assert!(plan_workflow("", "Step", "").is_err());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn a_coding_agent_handoff_counts_only_when_it_finished() {
        let done = proofs_of("assign_coding_agent", &json!({"exitCode": 0, "files": ["src/a.rs"]}), false);
        assert!(done.contains(&Proof::CommandOk));
        assert!(done.contains(&Proof::FileProposed));
        assert!(proofs_of("assign_coding_agent", &json!({"exitCode": 1, "files": ["src/a.rs"]}), false).is_empty());
        assert!(proofs_of("assign_coding_agent", &json!({"opened": true, "exitCode": 0, "files": ["src/a.rs"]}), false).is_empty());
        assert_eq!(proofs_of("assign_coding_agent", &json!({"exitCode": 0, "files": []}), false), vec![Proof::CommandOk]);
        assert!(proofs_of("assign_coding_agent", &json!({"exitCode": 0, "accepted": false, "files": ["src/a.rs"]}), false).is_empty());
        assert!(defers_to_user("Should I continue and verify the diff?"));
        assert!(!defers_to_user("Fixed the login check. npm test exited 0."));
        assert!(!direct_question("what memories did you save about postgres?"));
        assert!(!direct_question("can you forget the staging tunnel memory?"));
    }
}
