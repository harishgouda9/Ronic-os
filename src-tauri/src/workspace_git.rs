use crate::capabilities::SkillDraft;
use crate::coding_agents::{self, Agent};
use crate::db::{self, kv_get};
use crate::error::{err, Result};
use crate::redact::redact;
use crate::util::{append_output_tail, broadcast_to_terminal, confined_join, run_capture, run_capture_stream_env_cancel, which};
use crate::workspace_bridge;
use crate::AppState;
use serde_json::{json, Value};
use std::cell::Cell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::Emitter;

static MODELS_CACHE: Mutex<Vec<(String, Instant, Vec<Value>)>> = Mutex::new(Vec::new());
static ACTIVE_RUN: Mutex<Option<ActiveRun>> = Mutex::new(None);

struct ChatHandoff<'a> {
    bot: &'a str,
    progress: &'a dyn Fn(&str, bool),
}

fn run_heartbeat(
    agent: &str, elapsed: Duration, since_activity: Option<Duration>, last_beat: &Cell<u64>,
    progress: &dyn Fn(&str, bool),
) {
    let beat = elapsed.as_secs() / 15;
    if beat <= last_beat.get() {
        return;
    }
    let chat_update = beat / 8 > last_beat.replace(beat) / 8;
    let elapsed = elapsed.as_secs();
    let detail = match since_activity {
        Some(age) => format!("{}s since agent activity", age.as_secs()),
        None => "waiting for agent activity".into(),
    };
    progress(&format!("{agent} is still running · {}m {:02}s elapsed · {detail}", elapsed / 60, elapsed % 60), chat_update);
}

#[derive(Clone)]
struct ActiveRun {
    id: String,
    agent: String,
    bot: Option<String>,
    started_at: i64,
    cancelled: Arc<AtomicBool>,
    permissions: Arc<Mutex<HashMap<String, mpsc::Sender<bool>>>>,
}

struct RunGuard(ActiveRun);

impl RunGuard {
    fn start(id: &str, agent: &str, bot: Option<&str>) -> Result<Self> {
        let mut active = ACTIVE_RUN.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(run) = active.as_ref() {
            return Err(err(format!("{} is already running. Wait for it or stop that run first.", run.agent)));
        }
        if id.len() > 80 || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_') {
            return Err(err("Invalid coding run ID."));
        }
        let run = ActiveRun {
            id: if id.is_empty() { crate::util::nid("coding") } else { id.into() },
            agent: agent.into(), bot: bot.map(str::to_string), started_at: crate::util::now_ms(),
            cancelled: Arc::new(AtomicBool::new(false)),
            permissions: Arc::new(Mutex::new(HashMap::new())),
        };
        *active = Some(run.clone());
        Ok(Self(run))
    }
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        *ACTIVE_RUN.lock().unwrap_or_else(|error| error.into_inner()) = None;
    }
}

fn cancel_run(id: &str, bot: Option<&str>) -> (String, Value) {
    let active = ACTIVE_RUN.lock().unwrap_or_else(|error| error.into_inner());
    if let Some(run) = active.as_ref().filter(|run| {
        (id.is_empty() || run.id == id) && (run.bot.is_none() || run.bot.as_deref() == bot)
    }) {
        run.cancelled.store(true, Ordering::Relaxed);
        return (format!("Stopping {}…", run.agent), json!({"cancelled": true, "runId": run.id}));
    }
    ("No matching coding run is active.".into(), json!({"cancelled": false}))
}

fn resolve_permission(run_id: &str, request_id: &str, allow: bool) -> bool {
    let active = ACTIVE_RUN.lock().unwrap_or_else(|error| error.into_inner());
    active.as_ref().filter(|run| {
        run.id == run_id && run.bot.is_none() && !run.cancelled.load(Ordering::Relaxed)
    }).and_then(|run| run.permissions.lock().ok()?.remove(request_id))
        .is_some_and(|reply| reply.send(allow).is_ok())
}

fn agent_list(conn: &rusqlite::Connection, desktop: bool) -> Result<Value> {
    let agents = coding_agents::catalog(conn)?;
    let saved = kv_get(conn, "ide_agent")?.unwrap_or_default();
    Ok(json!({
        "agents": agents.iter().map(|agent| agent.info(desktop)).collect::<Vec<_>>(),
        "defaultAgent": coding_agents::selected(&agents, &saved).map(|agent| &agent.id),
    }))
}

pub(crate) fn control_coding_agents(state: &AppState, bot: &str, action: &str, run_id: &str) -> Result<Value> {
    match action {
        "list" => agent_list(&guard(state), false),
        "status" => {
            let active = ACTIVE_RUN.lock().unwrap_or_else(|error| error.into_inner());
            Ok(json!({"run": active.as_ref().filter(|run| run.bot.is_none() || run.bot.as_deref() == Some(bot)).map(|run| json!({
                "runId": run.id, "agent": run.agent, "startedAt": run.started_at,
                "status": if run.cancelled.load(Ordering::Relaxed) { "stopping" } else { "running" },
            }))}))
        }
        "cancel" => {
            let (message, mut payload) = cancel_run(run_id, Some(bot));
            payload["message"] = json!(message);
            Ok(payload)
        }
        _ => Err(err("Coding agent actions are list, status, and cancel.")),
    }
}

pub fn perform(state: &AppState, action: &str, path: &str, agent: &str, prompt: &str) -> Result<(String, Value)> {
    match action {
        "list_agents" => return Ok((String::new(), agent_list(&guard(state), true)?)),
        "save_agent" => {
            let conn = guard(state);
            let id = coding_agents::save(&conn, agent, prompt)?;
            let mut list = agent_list(&conn, true)?;
            list["savedAgent"] = json!(id);
            return Ok(("Coding agent saved.".into(), list));
        }
        "remove_agent" => {
            let conn = guard(state);
            coding_agents::remove(&conn, agent)?;
            return Ok(("Coding agent settings updated.".into(), agent_list(&conn, true)?));
        }
        "cancel" => return Ok(cancel_run(path, None)),
        "resolve_permission" if matches!(prompt, "allow" | "deny") => {
            return Ok((String::new(), json!({"applied": resolve_permission(path, agent, prompt == "allow")})));
        }
        "list_models" | "sync_harness" | "dispatch" => {
            let conn = guard(state);
            let agents = coding_agents::catalog(&conn)?;
            let agent = coding_agents::lookup(&agents, agent)?;
            if action == "list_models" {
                drop(conn);
                if agent.acp {
                    return Ok((String::new(), json!({"agent": agent.id, "models": []})));
                }
                return list_harness_models(&agent.id, &agent.program, path == "refresh");
            }
            let root = db::settings_of(&conn)?.project_root;
            drop(conn);
            if action == "sync_harness" {
                if !agent.syncs_context() {
                    return Ok((format!("{} reads MCP configuration from its own launcher.", agent.label), json!({})));
                }
                return sync_harness(state, &root, &agent.id, &agent.program);
            }
            let cwd = project_dir(&root)?;
            return dispatch(state, &cwd, agent, parse_dispatch_input(prompt), path, None, || false);
        }
        _ => {}
    }
    let cwd = project_dir(&db::settings_of(&guard(state))?.project_root)?;
    match action {
        "status" => status(&cwd, state),
        "stage" => stage(&cwd, path, state),
        "unstage" => unstage(&cwd, path, state),
        "stage_all" => stage_all(&cwd, state),
        "restore" => restore(&cwd, path, state),
        "commit" => commit(&cwd, prompt, state),
        "git_init" => git_init(&cwd, state),
        "tree" => project_tree(&cwd, path),
        "read_file" => read_project_file(&cwd, path),
        "write_file" => write_project_file(&cwd, path, prompt, false),
        "create_file" => write_project_file(&cwd, path, "", true),
        _ => Err(err("unknown git action")),
    }
}

pub fn install_package(state: &AppState, url: &str, profile_id: &str) -> Result<String> {
    let (clone_url, repo) = github_clone_target(url)?;
    let dest = state.home.join("plugins").join(&repo);
    if !dest.join(".git").is_dir() {
        fs::create_dir_all(state.home.join("plugins"))?;
        if dest.exists() {
            return Err(err(format!("{} already exists and is not a git checkout", dest.display())));
        }
        let (code, output) = run_capture(
            git_bin().as_str(),
            &["clone", "--depth", "1", &clone_url, &dest.display().to_string()],
            None,
            Duration::from_secs(120),
        )?;
        if code != 0 {
            let _ = fs::remove_dir_all(&dest);
            return Err(err(format!("git clone failed: {}", output.lines().last().unwrap_or("no output"))));
        }
    }
    let skills = find_skills(&dest);
    if skills.is_empty() {
        return Ok(format!("Cloned {clone_url} to {}. No SKILL.md was in the repository, so no skill was registered.", dest.display()));
    }
    let profile = {
        let conn = guard(state);
        let given = profile_id.trim();
        if given.is_empty() {
            kv_get(&conn, "active_profile")?.unwrap_or_default()
        } else {
            given.to_string()
        }
    };
    if profile.is_empty() {
        return Ok(format!(
            "Cloned {clone_url} to {}. Found {} SKILL.md file(s). Pick a bot under Mount to, then install again.",
            dest.display(),
            skills.len()
        ));
    }
    let mut saved = 0usize;
    let mut skipped = Vec::new();
    {
        let conn = guard(state);
        for skill_path in &skills {
            let body = fs::read_to_string(skill_path).unwrap_or_default();
            if body.trim().is_empty() || body.len() > 80_000 {
                skipped.push(skill_path.display().to_string());
                continue;
            }
            let folder = skill_path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str()).unwrap_or("skill");
            let name = frontmatter(&body, "name");
            let slug = sanitize_slug(if name.is_empty() { folder } else { &name });
            if slug.is_empty() {
                skipped.push(skill_path.display().to_string());
                continue;
            }
            let description = {
                let found = frontmatter(&body, "description");
                if found.is_empty() { format!("Skill from {clone_url}") } else { found }
            };
            let draft = SkillDraft {
                profile_id: profile.clone(),
                slug: slug.clone(),
                title: if name.is_empty() { slug.clone() } else { name },
                description: description.clone(),
                slash_command: format!("/{slug}"),
                platforms: vec!["windows".into(), "macos".into(), "linux".into()],
                body,
                ..SkillDraft::default()
            };
            match crate::capabilities::save_skill(&conn, &state.home, draft) {
                Ok(()) => saved += 1,
                Err(error) => skipped.push(format!("{slug}: {}", error.0)),
            }
        }
    }
    let mut note = format!("Cloned {clone_url}. Saved {saved} skill(s) for the selected bot.");
    if !skipped.is_empty() {
        note.push_str(&format!(" Skipped {}: {}.", skipped.len(), skipped.join("; ")));
    }
    Ok(note)
}

fn current_branch(cwd: &Path) -> String {
    if !cwd.join(".git").exists() {
        return String::new();
    }
    let Ok((code, out)) = run_capture(
        git_bin().as_str(),
        &["rev-parse", "--abbrev-ref", "HEAD"],
        Some(cwd),
        Duration::from_secs(10),
    ) else {
        return String::new();
    };
    if code == 0 { out.trim().to_string() } else { String::new() }
}

fn status(cwd: &Path, state: &AppState) -> Result<(String, Value)> {
    let is_git = cwd.join(".git").exists();
    if !is_git {
        return Ok((
            "Not a git repository yet. Browse project files or initialize git.".into(),
            json!({
                "files": [],
                "isGit": false,
                "branch": "",
                "projectRoot": cwd.display().to_string(),
            }),
        ));
    }
    let files = working_tree(cwd)?;
    let branch = current_branch(cwd);
    announce(state, &format!("git status — {} changed file(s) in {}", files.len(), cwd.display()));
    let toast = if files.is_empty() {
        format!("Working tree is clean in {}.", cwd.display())
    } else {
        format!("{} changed file(s) in {}.", files.len(), cwd.display())
    };
    Ok((
        toast,
        json!({
            "files": files,
            "isGit": true,
            "branch": branch,
            "projectRoot": cwd.display().to_string(),
        }),
    ))
}

fn stage(cwd: &Path, path: &str, state: &AppState) -> Result<(String, Value)> {
    let rel = safe_rel(path)?;
    let (code, output) = run_capture(git_bin().as_str(), &["add", "--", &rel], Some(cwd), Duration::from_secs(20))?;
    if code != 0 {
        return Err(err(clip_line(&output)));
    }
    announce(state, &format!("git add -- {rel}"));
    let files = working_tree(cwd)?;
    Ok((format!("Staged {rel}."), json!({ "files": files, "isGit": true, "branch": current_branch(cwd) })))
}

fn unstage(cwd: &Path, path: &str, state: &AppState) -> Result<(String, Value)> {
    let rel = safe_rel(path)?;
    let (code, output) = run_capture(
        git_bin().as_str(),
        &["restore", "--staged", "--", &rel],
        Some(cwd),
        Duration::from_secs(20),
    )?;
    if code != 0 {
        return Err(err(clip_line(&output)));
    }
    announce(state, &format!("git restore --staged -- {rel}"));
    let files = working_tree(cwd)?;
    Ok((format!("Unstaged {rel}."), json!({ "files": files, "isGit": true, "branch": current_branch(cwd) })))
}

fn stage_all(cwd: &Path, state: &AppState) -> Result<(String, Value)> {
    let (code, output) = run_capture(git_bin().as_str(), &["add", "-A"], Some(cwd), Duration::from_secs(20))?;
    if code != 0 {
        return Err(err(clip_line(&output)));
    }
    announce(state, "git add -A");
    let files = working_tree(cwd)?;
    Ok(("Staged all changes.".into(), json!({ "files": files, "isGit": true, "branch": current_branch(cwd) })))
}

fn commit(cwd: &Path, message: &str, state: &AppState) -> Result<(String, Value)> {
    let msg = message.trim();
    if msg.is_empty() {
        return Err(err("Write a commit message first."));
    }
    if msg.len() > 2000 {
        return Err(err("Commit message is too long."));
    }
    let (code, output) = run_capture(git_bin().as_str(), &["commit", "-m", msg], Some(cwd), Duration::from_secs(30))?;
    if code != 0 {
        return Err(err(clip_line(&output)));
    }
    announce(state, &format!("git commit -m \"{msg}\""));
    let files = working_tree(cwd).unwrap_or_default();
    Ok((clip_line(&output), json!({ "files": files, "isGit": true, "branch": current_branch(cwd) })))
}

fn git_init(cwd: &Path, state: &AppState) -> Result<(String, Value)> {
    let (code, output) = run_capture(git_bin().as_str(), &["init"], Some(cwd), Duration::from_secs(20))?;
    if code != 0 {
        return Err(err(clip_line(&output)));
    }
    announce(state, &format!("git init in {}", cwd.display()));
    let files = working_tree(cwd).unwrap_or_default();
    Ok((
        format!("Initialized git repository in {}.", cwd.display()),
        json!({ "files": files, "isGit": true, "branch": current_branch(cwd) }),
    ))
}

fn restore(cwd: &Path, path: &str, state: &AppState) -> Result<(String, Value)> {
    let rel = safe_rel(path)?;
    if working_tree_entries(cwd)?.into_iter().any(|entry| same_rel(&entry.path, &rel) && entry.untracked) {
        return Err(err("This file is new. Restore only puts a tracked file back. It was left on disk."));
    }
    let (code, output) = run_capture(
        git_bin().as_str(),
        &["restore", "--source=HEAD", "--worktree", "--staged", "--", &rel],
        Some(cwd),
        Duration::from_secs(20),
    )?;
    if code != 0 {
        return Err(err(clip_line(&output)));
    }
    announce(state, &format!("git restore -- {rel}"));
    let files = working_tree(cwd)?;
    Ok((format!("Restored {rel} from the last commit. Untracked files stay on disk."), json!({ "files": files })))
}

fn ignored_tree_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".git" | "node_modules" | "target" | "dist" | ".next" | ".nuxt" | ".venv" | "venv" | "__pycache__" | ".cache"
    )
}

fn project_tree(cwd: &Path, rel: &str) -> Result<(String, Value)> {
    let root = cwd.canonicalize().map_err(|_| err("Project folder is not readable."))?;
    let clean = rel.trim().replace('\\', "/").trim_matches('/').to_string();
    let target = if clean.is_empty() || clean == "." {
        root.clone()
    } else {
        let safe = safe_rel(&clean)?;
        let candidate = root.join(&safe).canonicalize().map_err(|_| err(format!("Folder '{safe}' not found.")))?;
        if !candidate.starts_with(&root) {
            return Err(err("That path is outside the project."));
        }
        candidate
    };
    if !target.is_dir() {
        return Err(err("Path is not a directory."));
    }
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    let entries = fs::read_dir(&target).map_err(|e| err(format!("Could not read folder: {e}")))?;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if secret_path(&name) {
            continue;
        }
        let full = entry.path();
        let is_dir = full.is_dir();
        if is_dir && ignored_tree_dir(&name) {
            continue;
        }
        let item_rel = if clean.is_empty() || clean == "." {
            name.clone()
        } else {
            format!("{clean}/{name}")
        };
        let size = if is_dir {
            0
        } else {
            entry.metadata().map(|m| m.len()).unwrap_or(0)
        };
        let row = json!({
            "name": name,
            "path": item_rel,
            "isDir": is_dir,
            "size": size,
        });
        if is_dir {
            dirs.push((name.to_ascii_lowercase(), row));
        } else {
            files.push((name.to_ascii_lowercase(), row));
        }
    }
    dirs.sort_by(|a, b| a.0.cmp(&b.0));
    files.sort_by(|a, b| a.0.cmp(&b.0));
    let mut combined: Vec<Value> = dirs.into_iter().map(|(_, v)| v).collect();
    combined.extend(files.into_iter().map(|(_, v)| v));
    combined.truncate(300);
    Ok((
        String::new(),
        json!({
            "entries": combined,
            "path": clean,
            "projectRoot": cwd.display().to_string(),
        }),
    ))
}

fn read_project_file(cwd: &Path, path: &str) -> Result<(String, Value)> {
    let rel = safe_rel(path)?;
    if secret_path(&rel) {
        return Err(err("Secret files (.env, keys, vaults) are hidden in the workspace viewer."));
    }
    let root = cwd.canonicalize().map_err(|_| err("Project folder is not readable."))?;
    let full = root.join(&rel).canonicalize().map_err(|_| err(format!("File '{rel}' not found.")))?;
    if !full.starts_with(&root) {
        return Err(err("That path is outside the project."));
    }
    if full.is_dir() {
        return Err(err(format!("'{rel}' is a folder.")));
    }
    let meta = fs::metadata(&full).map_err(|e| err(format!("Could not read file: {e}")))?;
    let size = meta.len();
    if size > 300_000 {
        return Ok((
            String::new(),
            json!({
                "path": rel,
                "content": format!("(File is {} bytes — too large for inline viewer)", size),
                "size": size,
                "lines": 0,
                "binary": false,
                "truncated": true,
            }),
        ));
    }
    let bytes = fs::read(&full).map_err(|e| err(format!("Could not read file: {e}")))?;
    if bytes.contains(&0) {
        return Ok((
            String::new(),
            json!({
                "path": rel,
                "content": format!("(Binary file — {} bytes)", size),
                "size": size,
                "lines": 0,
                "binary": true,
                "truncated": false,
            }),
        ));
    }
    let raw = String::from_utf8_lossy(&bytes).to_string();
    let clean = redact(&raw);
    let read_only = clean != raw || std::str::from_utf8(&bytes).is_err();
    let lines = clean.lines().count();
    Ok((
        String::new(),
        json!({
            "path": rel,
            "content": clean,
            "size": size,
            "lines": lines,
            "binary": false,
            "truncated": false,
            "readOnly": read_only,
        }),
    ))
}

fn write_project_file(cwd: &Path, path: &str, content: &str, create: bool) -> Result<(String, Value)> {
    let rel = safe_rel(path)?;
    if secret_path(&rel) {
        return Err(err("Secret files cannot be edited from the inline viewer."));
    }
    if content.len() > 500_000 {
        return Err(err("File content exceeds 500KB limit."));
    }
    let target = confined_join(cwd, &rel)?;
    let root = cwd.canonicalize()?;
    let existing = target.ancestors().find(|entry| entry.symlink_metadata().is_ok())
        .ok_or_else(|| err("Project folder is not readable."))?;
    if !existing.canonicalize()?.starts_with(root) {
        return Err(err("That path is outside the project."));
    }
    if create {
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::OpenOptions::new().write(true).create_new(true).open(&target)
            .map_err(|error| err(format!("Could not create {rel}: {error}")))?;
    } else {
        if target.metadata()?.len() > 300_000 {
            return Err(err("This file is too large to edit inline."));
        }
        let existing = fs::read_to_string(&target)?;
        if existing.contains('\0') || redact(&existing) != existing {
            return Err(err("Files with hidden content cannot be edited inline."));
        }
        fs::write(&target, content.as_bytes())?;
    }
    Ok((
        format!("Saved {rel}."),
        json!({ "path": rel, "bytes": content.len() }),
    ))
}

fn sync_harness(state: &AppState, project: &str, agent: &str, binary: &str) -> Result<(String, Value)> {
    let report = {
        let conn = guard(state);
        workspace_bridge::sync_harness_capabilities(&conn, &state.home, agent, binary, project)
            .map_err(err)?
    };
    let skills = report.get("skillsCount").and_then(Value::as_u64).unwrap_or(0);
    let plugins = report.get("pluginsCount").and_then(Value::as_u64).unwrap_or(0);
    let mcps = report.get("mcpCount").and_then(Value::as_u64).unwrap_or(0);
    let toast = format!("Synced {agent} with Ronic OS ({skills} skills, {plugins} plugins, {mcps} MCPs).");
    Ok((toast, json!({ "sync": report })))
}

fn model_tier(id: &str, label: &str) -> &'static str {
    let s = format!("{} {}", id.to_ascii_lowercase(), label.to_ascii_lowercase());
    if s.contains("low") || s.contains("haiku") || s.contains("lite") || s.contains("mini") || s.contains("flash") {
        "fast"
    } else if s.contains("opus") || s.contains("pro") || s.contains("high") || s.contains("max") || s.contains("o3") {
        "deep"
    } else {
        "balanced"
    }
}

fn parse_cli_models(output: &str, source: &str) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Fetching")
            || trimmed.starts_with("Usage")
            || trimmed.starts_with("Available")
            || trimmed.starts_with("Error")
        {
            continue;
        }
        let (id, label) = if let Some((left, right)) = trimmed.split_once('\t') {
            (left.trim(), right.trim())
        } else {
            let first = trimmed.split_whitespace().next().unwrap_or("");
            if first.is_empty() || first.starts_with('-') || first.len() > 80 {
                continue;
            }
            (first, first)
        };
        if id.is_empty() || id.contains(' ') || seen.iter().any(|s: &String| s == id) {
            continue;
        }
        seen.push(id.to_string());
        out.push(json!({
            "id": id,
            "label": if label.is_empty() { id } else { label },
            "tier": model_tier(id, label),
            "source": source,
        }));
    }
    out
}

fn preset_models_for(agent: &str, binary: &str) -> Vec<Value> {
    let rows: &[(&str, &str, &str)] = match agent {
        "claude" => &[
            ("haiku", "Claude Haiku (Fastest)", "fast"),
            ("sonnet", "Claude Sonnet (Balanced)", "balanced"),
            ("opus", "Claude Opus (Deep)", "deep"),
            ("claude-haiku-4-5", "Claude Haiku 4.5", "fast"),
            ("claude-sonnet-4-6", "Claude Sonnet 4.6", "balanced"),
            ("claude-opus-4-6", "Claude Opus 4.6", "deep"),
        ],
        "gemini" if workspace_bridge::is_agy_binary(binary) => &[
            ("gemini-3.8-flash-low", "Gemini 3.8 Flash (Low · Fastest)", "fast"),
            ("gemini-3.8-flash-medium", "Gemini 3.8 Flash (Medium)", "balanced"),
            ("gemini-3.8-flash-high", "Gemini 3.8 Flash (High)", "deep"),
            ("claude-sonnet-4-6", "Claude Sonnet 4.6 (Thinking)", "balanced"),
            ("claude-opus-4-6-thinking", "Claude Opus 4.6 (Thinking)", "deep"),
            ("gpt-oss-120b-medium", "GPT-OSS 120B (Medium)", "balanced"),
        ],
        "gemini" => &[
            ("gemini-2.5-flash-lite", "Gemini 2.5 Flash-Lite (Fastest)", "fast"),
            ("gemini-2.5-flash", "Gemini 2.5 Flash (Fast)", "fast"),
            ("gemini-2.5-pro", "Gemini 2.5 Pro (Deep)", "deep"),
        ],
        "codex" => &[
            ("o4-mini", "o4-mini (Fast)", "fast"),
            ("gpt-5-mini", "GPT-5 Mini (Fast)", "fast"),
            ("gpt-4.1-mini", "GPT-4.1 Mini (Fast)", "fast"),
            ("gpt-5", "GPT-5 (Balanced)", "balanced"),
            ("gpt-4.1", "GPT-4.1 (Balanced)", "balanced"),
            ("o3", "o3 (Deep)", "deep"),
        ],
        "aider" => &[
            ("claude-haiku-4-5", "Claude Haiku 4.5 (Fast)", "fast"),
            ("claude-sonnet-4-6", "Claude Sonnet 4.6", "balanced"),
            ("gemini/gemini-2.5-flash", "Gemini 2.5 Flash (Fast)", "fast"),
            ("gpt-4.1-mini", "GPT-4.1 Mini (Fast)", "fast"),
            ("gpt-4.1", "GPT-4.1", "balanced"),
            ("o4-mini", "o4-mini", "fast"),
        ],
        "opencode" => &[
            ("google/gemini-2.5-flash", "Gemini 2.5 Flash (Fast)", "fast"),
            ("anthropic/claude-haiku-4-5", "Claude Haiku 4.5 (Fast)", "fast"),
            ("anthropic/claude-sonnet-4-6", "Claude Sonnet 4.6", "balanced"),
            ("openai/o4-mini", "o4-mini (Fast)", "fast"),
            ("openai/gpt-5", "GPT-5", "balanced"),
        ],
        _ => &[
            ("auto", "Auto (Harness Default)", "balanced"),
            ("claude-sonnet-4-6", "Claude Sonnet 4.6", "balanced"),
            ("gemini-2.5-flash", "Gemini 2.5 Flash (Fast)", "fast"),
            ("gpt-5", "GPT-5", "balanced"),
        ],
    };
    rows.iter()
        .map(|(id, label, tier)| json!({ "id": id, "label": label, "tier": tier, "source": "preset" }))
        .collect()
}

fn list_harness_models(agent: &str, binary: &str, force_refresh: bool) -> Result<(String, Value)> {
    let key = format!("{agent}|{}", binary.trim());
    if !force_refresh {
        let cache = MODELS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, at, cached)) = cache.iter().find(|(k, _, _)| k == &key) {
            if at.elapsed() < Duration::from_secs(300) {
                return Ok((String::new(), json!({ "agent": agent, "models": cached, "cached": true })));
            }
        }
    }

    let mut discovered: Vec<Value> = Vec::new();
    let bin = binary.trim();
    if !bin.is_empty() && !bin.starts_with("wsl:") && Path::new(bin).is_file() {
        if agent == "gemini" && workspace_bridge::is_agy_binary(bin) {
            if let Ok((_, out)) = run_capture(bin, &["models"], None, Duration::from_secs(8)) {
                discovered = parse_cli_models(&out, "cli");
            }
        } else if agent == "opencode" {
            if let Ok((0, out)) = run_capture(bin, &["models"], None, Duration::from_secs(6)) {
                discovered = parse_cli_models(&out, "cli");
            }
        }
    }

    let models = if discovered.is_empty() {
        preset_models_for(agent, bin)
    } else {
        discovered
    };
    {
        let mut cache = MODELS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(k, _, _)| k != &key);
        cache.push((key, Instant::now(), models.clone()));
        if cache.len() > 16 {
            cache.remove(0);
        }
    }
    Ok((String::new(), json!({ "agent": agent, "models": models, "cached": false })))
}

struct DispatchRequest {
    text: String,
    inject_context: bool,
    auto_approve: bool,
    fast_context: bool,
    model: String,
    effort: String,
    history_summary: String,
    attached_files: Vec<String>,
    selected_skills: Vec<String>,
}

fn parse_dispatch_input(raw: &str) -> DispatchRequest {
    let trimmed = raw.trim();
    if trimmed.starts_with('{') {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            if val.get("__ronicDispatch").and_then(Value::as_bool) == Some(true) {
                let text = val.get("text").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let inject_context = val.get("injectContext").and_then(Value::as_bool).unwrap_or(true);
                let auto_approve = val.get("autoApprove").and_then(Value::as_bool) == Some(true);
                let fast_context = val.get("fastContext").and_then(Value::as_bool).unwrap_or(true);
                let model = val.get("model").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let effort = val.get("effort").and_then(Value::as_str).unwrap_or("").trim().to_string();
                let history_summary = val.get("historySummary").and_then(Value::as_str).unwrap_or("").to_string();
                let attached_files = val
                    .get("attachedFiles")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                let selected_skills = val
                    .get("selectedSkills")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                    .unwrap_or_default();
                return DispatchRequest {
                    text,
                    inject_context,
                    auto_approve,
                    fast_context,
                    model,
                    effort,
                    history_summary,
                    attached_files,
                    selected_skills,
                };
            }
        }
    }
    DispatchRequest {
        text: trimmed.to_string(),
        inject_context: true,
        auto_approve: false,
        fast_context: true,
        model: String::new(),
        effort: String::new(),
        history_summary: String::new(),
        attached_files: Vec::new(),
        selected_skills: Vec::new(),
    }
}

fn dispatch(
    state: &AppState, cwd: &Path, agent: &Agent, req: DispatchRequest, run_id: &str,
    handoff: Option<ChatHandoff<'_>>, stop_turn: impl Fn() -> bool,
) -> Result<(String, Value)> {
    if req.text.is_empty() {
        return Err(err("write a task before dispatch"));
    }
    if req.text.len() > 10_000 {
        return Err(err("that task is too long"));
    }
    if !req.model.is_empty() && !req.model.eq_ignore_ascii_case("auto") && valid_model_flag(&req.model).is_none() {
        return Err(err("Use a valid model ID for this coding agent."));
    }
    agent.require_ready()?;
    let run = RunGuard::start(run_id, &agent.id, handoff.as_ref().map(|chat| chat.bot))?;
    let app = state.app_handle.lock().ok().and_then(|guard| guard.clone());
    let started = Instant::now();
    let last_beat = Cell::new(0);
    let last_activity = Cell::new(None::<Instant>);
    let activity = || last_activity.set(Some(Instant::now()));
    let progress = |message: &str, chat_update| {
        if let Some(chat) = &handoff {
            (chat.progress)(message, chat_update);
        } else if let Some(app) = &app {
            let _ = app.emit_to("main", "coding-agent-stream", json!({
                "runId": run.0.id, "agent": agent.id, "progress": message,
            }));
        }
    };
    let stop = || {
        if run.0.cancelled.load(Ordering::Relaxed) || stop_turn() {
            return true;
        }
        run_heartbeat(&agent.label, started.elapsed(), last_activity.get().map(|at| at.elapsed()), &last_beat, &progress);
        false
    };
    if let Some(chat) = &handoff {
        (chat.progress)(&format!("Handing the task to {}.", agent.label), true);
    }
    let before = working_tree(cwd).ok();
    let project = cwd.display().to_string();

    let (sync_report, final_prompt, context_file) = {
        let conn = guard(state);
        let sync = if agent.syncs_context() {
            workspace_bridge::sync_harness_capabilities_fast(&conn, &state.home, &agent.id, &agent.program, &project)
                .unwrap_or_else(|error| json!({"warnings": [error]}))
        } else {
            json!({})
        };
        let ctx_path = sync
            .get("contextFile")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let prompt_body = if req.inject_context {
            workspace_bridge::build_coding_dispatch_prompt(
                &conn,
                &state.home,
                &project,
                &req.text,
                &req.history_summary,
                &req.attached_files,
                &req.selected_skills,
                req.fast_context && agent.id != "aider",
                &ctx_path,
                agent.syncs_context() && agent.id != "aider",
            )
        } else {
            req.text.clone()
        };
        (sync, prompt_body, ctx_path)
    };

    let mut recent = String::new();
    let mut stream = |chunk: &str| {
        activity();
        append_output_tail(&mut recent, chunk);
        if let Some(app) = &app {
            let clean = redact(chunk);
            let _ = app.emit_to("main", "coding-agent-stream", json!({"runId": run.0.id, "agent": agent.id, "chunk": clean}));
            if handoff.is_none() {
                broadcast_to_terminal(app, &clean);
            }
        }
    };
    let review = handoff.is_none() && !req.auto_approve;
    let agy_acp = handoff.is_none() && agent.id == "gemini" && workspace_bridge::is_agy_binary(&agent.program);
    let request_permission = |tool: &Value| {
        let app = app.as_ref().filter(|_| review)?;
        let title = tool["title"].as_str().filter(|title| !title.trim().is_empty())
            .or_else(|| tool["name"].as_str())?;
        let detail = ["kind", "name", "rawInput", "locations"].into_iter()
            .filter(|key| !tool[*key].is_null())
            .map(|key| (key.to_string(), tool[key].clone()))
            .collect::<serde_json::Map<_, _>>();
        let request_id = crate::util::nid("permission");
        let (reply, decision) = mpsc::channel();
        run.0.permissions.lock().ok()?.insert(request_id.clone(), reply);
        if app.emit_to("main", "coding-agent-permission", json!({
            "runId": run.0.id, "requestId": request_id, "agent": agent.label,
            "title": redact(title), "detail": redact(&serde_json::to_string_pretty(&detail).unwrap_or_default()),
        })).is_err() {
            run.0.permissions.lock().ok()?.remove(&request_id);
            return None;
        }
        Some(decision)
    };
    let bridge_url = workspace_bridge::status().endpoint;
    let envs = [
        ("RONIC_OS_MCP_URL", bridge_url.as_str()),
        ("RONIC_OS_CONTEXT_FILE", context_file.as_str()),
        ("RONIC_OS_PROJECT_ROOT", project.as_str()),
    ];
    let outcome = (|| {
        if stop() {
            return Ok((130, "cancelled".to_string()));
        }
        if agent.acp || agy_acp {
            let agy_args = ["acp".to_owned()];
            let mut mcp_servers = Vec::new();
            if agy_acp && req.inject_context && !bridge_url.is_empty() {
                let mut bridge = workspace_bridge::stdio_entry().map_err(err)?;
                bridge["name"] = json!("ronic-os");
                // The stdio bridge needs the same profile when the launcher filters inherited variables.
                bridge["env"] = json!(["USERPROFILE", "HOME"].into_iter()
                    .filter_map(|name| std::env::var(name).ok().map(|value| json!({"name": name, "value": value})))
                    .collect::<Vec<_>>());
                mcp_servers.push(bridge);
            }
            return crate::coding_acp::run(crate::coding_acp::Prompt {
                program: &agent.program, args: if agy_acp { &agy_args } else { &agent.args }, cwd,
                text: &final_prompt, model: valid_model_flag(&req.model),
                effort: if agy_acp { valid_effort_flag(&req.effort) } else { None }, envs: &envs,
                mcp_servers: &mcp_servers, auto_approve: req.auto_approve,
            }, crate::coding_acp::Events {
                stop: &stop, activity: &activity, text: &mut stream, permission: &request_permission,
            });
        }
        let prompt = prompt_for_program(&agent.program, &final_prompt)?;
        let args = agent_args_for(&agent.id, &agent.program, &prompt, req.auto_approve,
            if req.inject_context { &context_file } else { "" }, &req.model, &req.effort)?;
        let refs = args.iter().map(String::as_str).collect::<Vec<_>>();
        let (code, _) = run_capture_stream_env_cancel(&agent.program, &refs, Some(cwd), &envs, None, stop, None, &mut stream)?;
        Ok((code, if code == 130 { "cancelled".into() } else { String::new() }))
    })();
    if review && (agent.acp || agy_acp) {
        if let Some(app) = &app {
            let _ = app.emit_to("main", "coding-agent-permission", json!({"runId": run.0.id, "requestId": null}));
        }
    }
    if let Some(chat) = &handoff {
        if !stop_turn() {
            (chat.progress)(&format!("Checking the workspace after the {} run.", agent.label), false);
        }
    }
    let after = working_tree(cwd).ok();
    let changed = match (&before, &after) {
        (Some(before), Some(after)) => changed_since(before, after),
        _ => Vec::new(),
    };
    let (code, reason, error) = match outcome {
        Ok((code, reason)) => (code, reason, None),
        Err(error) => (-1, String::new(), Some(redact(&error.0))),
    };
    let label = &agent.label;
    let toast = match (code, reason.as_str(), &error) {
        (_, _, Some(error)) => format!("{label}: {error}"),
        (130, _, _) => format!("{label} was cancelled."),
        (0, _, _) => format!("{label} finished."),
        (_, "permission_denied", _) => format!("{label} requested a permission that Ronic OS did not approve."),
        (_, "", _) => format!("{label} exited with code {code}."),
        (_, reason, _) => format!("{label} stopped ({reason})."),
    };
    if handoff.is_none() {
        announce(state, &clip_line(&toast));
    }
    Ok((
        toast,
        json!({
            "files": after,
            "changedFiles": changed,
            "output": tail_chars(&redact(&recent), 12_000),
            "exitCode": code,
            "stopReason": reason,
            "error": error,
            "runId": run.0.id,
            "model": req.model,
            "sync": sync_report,
        }),
    ))
}

fn changed_since(before: &[Value], after: &[Value]) -> Vec<String> {
    // shortcut: compares the displayed Git diffs, upgrade for binary or ignored files.
    let mut old = before.iter().filter_map(|file| Some((file["path"].as_str()?, file))).collect::<HashMap<_, _>>();
    let mut changed = Vec::new();
    for file in after {
        if let Some(path) = file["path"].as_str() {
            if old.remove(path) != Some(file) {
                changed.push(path.to_string());
            }
        }
    }
    changed.extend(old.into_keys().map(str::to_string));
    changed.sort_unstable();
    changed
}

fn split_unified_diffs(raw: &str) -> HashMap<String, String> {
    let mut map: HashMap<String, String> = HashMap::new();
    let mut current_path: Option<String> = None;
    let mut current_buf = String::new();
    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(path) = current_path.take() {
                map.insert(path, std::mem::take(&mut current_buf));
            }
            // Handles both unquoted `a/foo b/foo` and quoted `"a/my file.ts" "b/my file.ts"`.
            let parsed = if let Some((_, b)) = rest.split_once(" \"b/") {
                b.trim_end_matches('"').to_string()
            } else if let Some((_, b)) = rest.split_once(" b/") {
                b.trim_matches('"').to_string()
            } else {
                String::new()
            };
            if !parsed.is_empty() {
                current_path = Some(parsed);
            }
        }
        if current_path.is_some() {
            current_buf.push_str(line);
            current_buf.push('\n');
        }
    }
    if let Some(path) = current_path {
        map.insert(path, current_buf);
    }
    map
}

fn working_tree(cwd: &Path) -> Result<Vec<Value>> {
    if !cwd.join(".git").exists() {
        return Err(err(format!("{} is not a git checkout", cwd.display())));
    }
    let (code, output) = run_capture(git_bin().as_str(), &["status", "--porcelain", "-z"], Some(cwd), Duration::from_secs(20))?;
    if code != 0 {
        return Err(err(clip_line(&output)));
    }
    let entries = parse_porcelain_z(&output);
    if entries.is_empty() {
        return Ok(Vec::new());
    }
    // Two batched git diff invocations instead of 2*N per-file spawns (much faster on Windows).
    let unstaged_all = split_unified_diffs(&git_diff(cwd, &["-c", "core.quotepath=false", "diff", "-U2"])?);
    let cached_all = split_unified_diffs(&git_diff(cwd, &["-c", "core.quotepath=false", "diff", "--cached", "-U2"])?);

    let mut files = Vec::new();
    for entry in entries.into_iter().take(40) {
        let path = entry.path;
        let staged = entry.staged;
        let untracked = entry.untracked;
        if secret_path(&path) {
            files.push(json!({
                "path": path,
                "additions": 0,
                "deletions": 0,
                "staged": staged,
                "diff": "(secret file — contents not shown)"
            }));
            continue;
        }
        let norm = path.replace('\\', "/");
        let cached = cached_all.get(&norm).map(String::as_str).unwrap_or("");
        let unstaged = unstaged_all.get(&norm).map(String::as_str).unwrap_or("");
        let mut diff = String::new();
        if !cached.trim().is_empty() {
            diff.push_str(cached);
        }
        if !unstaged.trim().is_empty() {
            if !diff.is_empty() {
                diff.push('\n');
            }
            diff.push_str(unstaged);
        }
        if diff.trim().is_empty() {
            diff = if untracked {
                untracked_preview(cwd, &path)
            } else {
                "(no text diff — binary, or already matching HEAD)".into()
            };
        }
        let (additions, deletions) = count_diff(&diff);
        files.push(json!({
            "path": path,
            "additions": additions,
            "deletions": deletions,
            "staged": staged,
            "diff": clip_block(&diff)
        }));
    }
    Ok(files)
}

fn git_diff(cwd: &Path, args: &[&str]) -> Result<String> {
    let (code, output) = run_capture(git_bin().as_str(), args, Some(cwd), Duration::from_secs(20))?;
    if code != 0 {
        return Ok(String::new());
    }
    Ok(output)
}

struct GitEntry {
    path: String,
    staged: bool,
    untracked: bool,
}

fn working_tree_entries(cwd: &Path) -> Result<Vec<GitEntry>> {
    if !cwd.join(".git").exists() {
        return Err(err(format!("{} is not a git checkout", cwd.display())));
    }
    let (code, output) = run_capture(git_bin().as_str(), &["status", "--porcelain", "-z"], Some(cwd), Duration::from_secs(20))?;
    if code != 0 {
        return Err(err(clip_line(&output)));
    }
    Ok(parse_porcelain_z(&output))
}

fn parse_porcelain_z(text: &str) -> Vec<GitEntry> {
    let mut out = Vec::new();
    let parts: Vec<&str> = text.split('\0').filter(|part| !part.is_empty()).collect();
    let mut index = 0;
    while index < parts.len() {
        let rec = parts[index];
        if rec.len() < 4 {
            index += 1;
            continue;
        }
        let xy = rec.as_bytes();
        let renamed = xy[0] == b'R' || xy[0] == b'C' || xy[1] == b'R' || xy[1] == b'C';
        let mut path = rec[3..].to_string();
        if renamed && index + 1 < parts.len() {
            index += 1;
            path = parts[index].to_string();
        }
        let untracked = xy[0] == b'?' && xy[1] == b'?';
        let staged = xy[0] != b' ' && xy[0] != b'?';
        if !path.is_empty() {
            out.push(GitEntry { path, staged, untracked });
        }
        index += 1;
    }
    out
}

fn valid_model_flag(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") || trimmed.len() > 120 {
        return None;
    }
    if !trimmed.as_bytes()[0].is_ascii_alphanumeric()
        || !trimmed.bytes().all(|c| c.is_ascii_alphanumeric() || b"._:/@+-".contains(&c)) {
        return None;
    }
    Some(trimmed)
}

fn valid_effort_flag(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "low" => Some("low"),
        "medium" => Some("medium"),
        "high" => Some("high"),
        "xhigh" => Some("xhigh"),
        "max" => Some("max"),
        _ => None,
    }
}

fn agent_args_for(
    agent: &str,
    program: &str,
    prompt: &str,
    auto_approve: bool,
    context_file: &str,
    model: &str,
    effort: &str,
) -> Result<Vec<String>> {
    let picked_model = valid_model_flag(model);
    let picked_effort = valid_effort_flag(effort);
    match agent {
        "claude" => {
            let mut args = vec!["-p".into(), prompt.into(), "--permission-mode".into(), "acceptEdits".into()];
            if let Some(m) = picked_model {
                args.push("--model".into());
                args.push(m.into());
            }
            if let Some(eff) = picked_effort {
                if matches!(eff, "low" | "medium" | "high") {
                    args.push("--effort".into());
                    args.push(eff.into());
                }
            }
            args.push("--allowedTools".into());
            args.push("mcp__ronic-os__*".into());
            if auto_approve {
                args.push("--dangerously-skip-permissions".into());
            }
            Ok(args)
        }
        "aider" => {
            let mut args = vec!["--message".into(), prompt.into(), "--yes".into(), "--no-auto-commits".into()];
            if let Some(m) = picked_model {
                args.push("--model".into());
                args.push(m.into());
            }
            if !context_file.trim().is_empty() && Path::new(context_file).is_file() {
                args.push("--read".into());
                args.push(context_file.into());
            }
            Ok(args)
        }
        "codex" => {
            let mut args = vec!["exec".into()];
            if let Some(m) = picked_model {
                args.push("-m".into());
                args.push(m.into());
            }
            if auto_approve {
                args.push("--full-auto".into());
            }
            args.push(prompt.into());
            Ok(args)
        }
        "gemini" => {
            let mut args = Vec::new();
            let is_agy = workspace_bridge::is_agy_binary(program);
            if let Some(m) = picked_model {
                args.push("--model".into());
                args.push(m.into());
            }
            if is_agy {
                if let Some(eff) = picked_effort {
                    args.push("--effort".into());
                    args.push(eff.into());
                }
            }
            if auto_approve {
                if is_agy {
                    args.push("--dangerously-skip-permissions".into());
                } else {
                    args.push("--yolo".into());
                }
            }
            args.push("-p".into());
            args.push(prompt.into());
            Ok(args)
        }
        "opencode" => {
            let mut args = vec!["run".into()];
            if let Some(m) = picked_model {
                args.push("-m".into());
                args.push(m.into());
            }
            args.push(prompt.into());
            Ok(args)
        }
        _ => Err(err("that agent cannot be dispatched from this screen")),
    }
}

fn prompt_for_program(program: &str, prompt: &str) -> Result<String> {
    let lower = program.to_ascii_lowercase();
    let script = lower.ends_with(".cmd") || lower.ends_with(".bat");
    if !script || !prompt_needs_file(prompt) {
        return Ok(prompt.to_string());
    }
    let path = write_task_file(prompt)?;
    Ok(format!("Read the task in {} and carry it out in this project.", path.display()))
}

fn prompt_needs_file(prompt: &str) -> bool {
    prompt.chars().any(|ch| matches!(ch, '"' | '%' | '&' | '|' | '<' | '>' | '^' | '!' | '\n' | '\r'))
}

fn write_task_file(prompt: &str) -> Result<PathBuf> {
    let dir = std::env::temp_dir();
    if let Ok(entries) = fs::read_dir(&dir) {
        let cutoff = std::time::SystemTime::now() - Duration::from_secs(86_400);
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !(name.starts_with("ronic-task-") && name.ends_with(".txt")) {
                continue;
            }
            let old = entry.metadata().ok().and_then(|meta| meta.modified().ok());
            if old.is_some_and(|stamp| stamp < cutoff) {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    let path = dir.join(format!("ronic-task-{}.txt", crate::util::now_ms()));
    let text = path.display().to_string();
    if text.chars().any(|ch| matches!(ch, '"' | '%' | '&' | '|' | '<' | '>' | '^' | '!' | '\n' | '\r')) {
        return Err(err("the temp folder path cannot be passed to a Windows script"));
    }
    fs::write(&path, prompt).map_err(|error| err(error.to_string()))?;
    Ok(path)
}

fn untracked_preview(cwd: &Path, rel: &str) -> String {
    let full = cwd.join(rel);
    let Ok(root) = cwd.canonicalize() else {
        return "(project folder is not readable)".into();
    };
    let Ok(full) = full.canonicalize() else {
        return "(untracked file is not readable)".into();
    };
    if !full.starts_with(&root) {
        return "(path is outside the project)".into();
    }
    let Ok(meta) = fs::metadata(&full) else {
        return "(untracked file is not readable)".into();
    };
    if meta.is_dir() {
        return "(untracked directory)".into();
    }
    if meta.len() > 200_000 {
        return format!("(untracked, {} bytes — contents not shown)", meta.len());
    }
    let Ok(bytes) = fs::read(&full) else {
        return "(untracked file is not readable)".into();
    };
    if bytes.contains(&0) {
        return "(untracked binary — contents not shown)".into();
    }
    let text = String::from_utf8_lossy(&bytes);
    if text.trim().is_empty() {
        return "(empty new file)".into();
    }
    let mut out = String::from("--- untracked\n+++ untracked\n");
    let mut shown = 0usize;
    for line in text.lines() {
        if shown == 180 {
            out.push_str("+… truncated\n");
            break;
        }
        out.push('+');
        out.push_str(line);
        out.push('\n');
        shown += 1;
    }
    out
}

fn project_dir(project_root: &str) -> Result<PathBuf> {
    let trimmed = project_root.trim();
    if trimmed.is_empty() || !Path::new(trimmed).is_dir() {
        return Err(err("Choose an existing project folder in Coding Agents."));
    }
    Ok(std::path::absolute(trimmed)?)
}

fn git_bin() -> String {
    which("git").or_else(|| which("git.exe")).unwrap_or_else(|| "git".into())
}

fn same_rel(left: &str, right: &str) -> bool {
    left.replace('\\', "/") == right.replace('\\', "/")
}

fn safe_rel(raw: &str) -> Result<String> {
    let raw = raw.trim().replace('\\', "/");
    if raw.is_empty() || raw.starts_with('/') || raw.contains(':') || raw.split('/').any(|part| part == ".." || part.is_empty()) {
        return Err(err("that path is outside the project"));
    }
    Ok(raw)
}

fn secret_path(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_ascii_lowercase();
    name == ".env" || name.starts_with(".env.") || name == "secrets.json" || name == "secrets.vault" || name.ends_with(".pem") || name.ends_with(".key")
}

fn count_diff(diff: &str) -> (i64, i64) {
    let mut add = 0i64;
    let mut del = 0i64;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            add += 1;
        } else if line.starts_with('-') {
            del += 1;
        }
    }
    (add, del)
}

fn find_skills(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_skills(root, 0, &mut out);
    out
}

fn walk_skills(dir: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if depth > 3 || out.len() >= 8 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if out.len() >= 8 {
            return;
        }
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".git" || name == "node_modules" || name == "target" || name == "dist" {
            continue;
        }
        if path.is_dir() {
            walk_skills(&path, depth + 1, out);
        } else if name.eq_ignore_ascii_case("SKILL.md") {
            out.push(path);
        }
    }
}

fn frontmatter(body: &str, key: &str) -> String {
    let Some(rest) = body.strip_prefix("---") else { return String::new() };
    let end = rest.find("\n---").unwrap_or(0);
    let prefix = format!("{key}:");
    for line in rest[..end].lines() {
        if let Some(value) = line.trim().strip_prefix(&prefix) {
            return value.trim().trim_matches('"').trim_matches('\'').to_string();
        }
    }
    String::new()
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '-' || ch == '_' || ch == ' ') && !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
        if out.len() >= 48 {
            break;
        }
    }
    out.trim_matches('-').to_string()
}

fn github_clone_target(raw: &str) -> Result<(String, String)> {
    let trimmed = raw.trim().trim_end_matches('/').trim_end_matches(".git");
    let Some(rest) = trimmed.strip_prefix("https://github.com/") else {
        return Err(err("clone URLs must start with https://github.com/"));
    };
    if rest.contains('@') || rest.contains("..") || rest.contains('?') {
        return Err(err("that GitHub URL is not a plain repository"));
    }
    let mut parts = rest.split('/');
    let owner = parts.next().unwrap_or("");
    let repo = parts.next().unwrap_or("");
    if owner.is_empty()
        || repo.is_empty()
        || !owner.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        || !repo.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(err("that GitHub URL is not a plain repository"));
    }
    Ok((format!("https://github.com/{owner}/{repo}.git"), repo.to_string()))
}

fn announce(state: &AppState, line: &str) {
    if let Some(app) = state.app_handle.lock().ok().and_then(|guard| guard.clone()) {
        broadcast_to_terminal(&app, &format!("\r\n{line}\r\n"));
    }
}

fn clip_line(text: &str) -> String {
    text.lines().find(|line| !line.trim().is_empty()).unwrap_or("git failed").chars().take(240).collect()
}

fn clip_block(text: &str) -> String {
    let mut clipped: String = text.chars().take(12_000).collect();
    if text.chars().count() > 12_000 {
        clipped.push_str("\n… truncated");
    }
    clipped
}

fn guard(state: &AppState) -> std::sync::MutexGuard<'_, rusqlite::Connection> {
    state.conn.lock().unwrap_or_else(|error| error.into_inner())
}

fn handoff_brief(project: &str, task: &str) -> String {
    let project = project.trim();
    let project = if project.is_empty() { "the project folder set in Ronic OS" } else { project };
    format!(
        "Project: {project}\n\
Work only in that folder. Do not commit or push.\n\
Read the current git diff before you edit. If edits are already there, review them first and keep what is correct. Fix the root cause. Make the project compile and pass its checks. Do not leave the work untested.\n\
When you finish, stop. The bot is waiting on this process and will verify the result itself. Do not ask the user any questions.\n\
End your output with exactly these lines:\n\
CODING AGENT DONE\n\
status: done\n\
summary: <what changed>\n\
checks: <each command and its exit code>\n\
files: <paths changed>\n\
manual: <what the user must do, or none>\n\
If you cannot finish, use status: blocked and name what is left.\n\
\n\
User's request (verbatim):\n{}", task.trim()
    )
}

pub fn handoff_reminder(agent: &str, payload: &Value, dispatch_error: Option<&str>) -> String {
    let files = format_paths(payload);
    if let Some(error) = dispatch_error {
        return format!(
            "Coding agent {agent} did not finish.\n{error}\nChanged files:\n{files}\nVerify the project before you answer. Do not ask the user whether to continue. If you cannot finish, say what blocked it."
        );
    }
    if payload.get("opened").and_then(|value| value.as_bool()).unwrap_or(false) {
        return format!("Opened {agent}. That program returned before the work finished, so this is not a completed coding run. Do not tell the user the task is done.");
    }
    let code = payload.get("exitCode").and_then(|value| value.as_i64()).unwrap_or(-1);
    let output = payload.get("output").and_then(|value| value.as_str()).unwrap_or("");
    let verdict = if report_accepted(output, code, false) {
        "Result accepted. Verify the summary against the changed files, then answer the user once."
    } else {
        "Result not accepted. Finish what is left, then answer the user. Do not ask permission to continue."
    };
    format!(
        "CODING AGENT RETURNED\nagent: {agent}\nexit: {code}\n{verdict}\nThe bot was waiting. This is the reminder. Verify this result now, before you answer the user. Do not ask permission. Do not wait for the user to ask. Do not call assign_coding_agent again with the same task unless this result failed verification.\nChanged files:\n{files}\n{}\nIf the result is accepted and the checks passed, answer the user with what changed and what you verified. If it is not accepted, fix the cause or assign the remaining work once, then answer.",
        completion_report(output)
    )
}

/// A clean process exit is not enough when the agent reports the work blocked.
pub fn report_accepted(output: &str, exit_code: i64, opened: bool) -> bool {
    if opened || exit_code != 0 {
        return false;
    }
    output.rsplit_once("CODING AGENT DONE").is_some_and(|(_, report)| {
        report.lines().find(|line| !line.trim().is_empty()).is_some_and(|line| line.trim().eq_ignore_ascii_case("status: done"))
    })
}

/// Wait for a coding agent, then hand the bot a reminder it can verify.
/// The call blocks inside the bot turn, so the chat stays on this step until the agent exits.
pub(crate) fn assign_coding_agent(
    state: &AppState, bot: &str, requested: &str, task: &str, model: &str, stop: impl Fn() -> bool,
    progress: impl Fn(&str, bool),
) -> (String, Value, String) {
    let result = (|| -> Result<_> {
        if task.trim().is_empty() {
            return Err(err("Assign a task before starting a coding agent."));
        }
        let conn = guard(state);
        let cwd = project_dir(&db::settings_of(&conn)?.project_root)?;
        let agents = coding_agents::catalog(&conn)?;
        let agent = if requested.trim().is_empty() {
            let saved = kv_get(&conn, "ide_agent")?.unwrap_or_default();
            coding_agents::selected(&agents, &saved).ok_or_else(|| err("No coding agent is configured."))?
        } else {
            coding_agents::lookup(&agents, requested.trim())?
        };
        let (code, files, approval): (bool, bool, String) = conn.query_row(
            "SELECT allow_code_exec, allow_file_write, approval_mode FROM bot_profiles WHERE id=?1",
            [bot], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        if !code || !files {
            return Err(err("Coding agent handoffs require code and file-write permissions for this bot."));
        }
        drop(conn);
        let req = DispatchRequest {
            text: handoff_brief(&cwd.display().to_string(), task),
            inject_context: false, auto_approve: approval == "auto", fast_context: false,
            model: model.trim().into(), effort: String::new(), history_summary: String::new(),
            attached_files: Vec::new(), selected_skills: Vec::new(),
        };
        let (_, payload) = dispatch(state, &cwd, agent, req, "", Some(ChatHandoff { bot, progress: &progress }), stop)?;
        Ok((agent.id.clone(), agent.label.clone(), payload))
    })();
    match result {
        Ok((id, label, payload)) => {
            let note = handoff_reminder(&label, &payload, payload["error"].as_str().or_else(|| {
                (payload["stopReason"] == "permission_denied").then_some("Agent permissions were declined. This bot's Approval Mode must be Auto Approve for actions that require ACP permission.")
            }));
            ("coding_agent".into(), slim_result(&id, &payload), note)
        }
        Err(error) => ("message".into(), json!({"failed": true, "exitCode": -1, "files": []}), error.0),
    }
}

fn changed_paths(payload: &Value) -> Vec<String> {
    payload
        .get("changedFiles").or_else(|| payload.get("files"))
        .and_then(|value| value.as_array())
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.as_str().map(str::to_string).or_else(|| file.get("path").and_then(|path| path.as_str()).map(str::to_string)))
                .take(40)
                .collect()
        })
        .unwrap_or_default()
}

fn format_paths(payload: &Value) -> String {
    let paths = changed_paths(payload);
    if paths.is_empty() {
        "(none listed)".into()
    } else {
        paths.iter().map(|path| format!("- {path}")).collect::<Vec<_>>().join("\n")
    }
}

fn slim_result(agent: &str, payload: &Value) -> Value {
    let exit_code = payload.get("exitCode").and_then(|value| value.as_i64()).unwrap_or(-1);
    let opened = payload.get("opened").and_then(|value| value.as_bool()).unwrap_or(false);
    let output = payload.get("output").and_then(|value| value.as_str()).unwrap_or("");
    let accepted = report_accepted(output, exit_code, opened);
    json!({
        "agent": agent,
        "runId": payload["runId"],
        "stopReason": payload["stopReason"],
        "exitCode": exit_code,
        "opened": opened,
        "accepted": accepted,
        "failed": !accepted,
        "files": changed_paths(payload),
    })
}

fn completion_report(output: &str) -> String {
    if let Some(index) = output.rfind("CODING AGENT DONE") {
        return clip_chars(&output[index..], 3_500);
    }
    format!("Agent output (end):\n{}", tail_chars(output, 3_500))
}

fn clip_chars(text: &str, max: usize) -> String {
    let mut out: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        out.push_str("\n… truncated");
    }
    out
}

fn tail_chars(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.to_string();
    }
    let tail: String = text.chars().skip(count - max).collect();
    format!("…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_keeps_the_new_name_and_marks_untracked() {
        let entries = parse_porcelain_z(" M src/a.ts\0?? new file.ts\0R  old.ts\0src/new.ts\0");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].path, "src/a.ts");
        assert!(!entries[0].staged);
        assert!(!entries[0].untracked);
        assert_eq!(entries[1].path, "new file.ts");
        assert!(entries[1].untracked);
        assert!(!entries[1].staged);
        assert_eq!(entries[2].path, "src/new.ts");
        assert!(entries[2].staged);
    }

    #[test]
    fn a_plain_prompt_stays_on_the_command_line() {
        assert!(!prompt_needs_file("fix the login button"));
        assert!(prompt_needs_file("use \"strict\" & tests"));
        assert!(prompt_needs_file("line\ntwo"));
    }

    #[test]
    fn agent_args_apply_headless_permissions_per_harness() {
        let agy = agent_args_for("gemini", r"C:\Users\haris\.gemini\bin\agy.exe", "hi", true, "", "gemini-3.8-flash-low", "low").unwrap();
        assert_eq!(agy, vec!["--model", "gemini-3.8-flash-low", "--effort", "low", "--dangerously-skip-permissions", "-p", "hi"]);
        let gem = agent_args_for("gemini", r"C:\npm\gemini.cmd", "hi", true, "", "gemini-2.5-flash", "low").unwrap();
        assert_eq!(gem, vec!["--model", "gemini-2.5-flash", "--yolo", "-p", "hi"]);
        let gem_safe = agent_args_for("gemini", r"C:\Users\haris\.gemini\bin\agy.exe", "hi", false, "", "", "").unwrap();
        assert_eq!(gem_safe, vec!["-p", "hi"]);
        let claude = agent_args_for("claude", "claude.exe", "hi", true, "", "haiku", "low").unwrap();
        assert!(claude.contains(&"--model".to_string()) && claude.contains(&"haiku".to_string()));
        assert!(claude.contains(&"--effort".to_string()) && claude.contains(&"low".to_string()));
        assert!(claude.contains(&"mcp__ronic-os__*".to_string()));
        assert!(claude.contains(&"--dangerously-skip-permissions".to_string()));
        let codex = agent_args_for("codex", "codex.exe", "hi", true, "", "o4-mini", "").unwrap();
        assert_eq!(codex, vec!["exec", "-m", "o4-mini", "--full-auto", "hi"]);
        let opencode = agent_args_for("opencode", "opencode.exe", "hi", true, "", "anthropic/claude-haiku-4-5", "").unwrap();
        assert_eq!(opencode, vec!["run", "-m", "anthropic/claude-haiku-4-5", "hi"]);
    }

    #[test]
    fn cli_models_and_batched_diffs_parse_cleanly() {
        let parsed = parse_cli_models("Fetching available models...\ngemini-3.8-flash-low\tGemini 3.8 Flash (Low)\nclaude-sonnet-4-6\tClaude Sonnet 4.6\n", "cli");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0]["id"], "gemini-3.8-flash-low");
        assert_eq!(parsed[0]["tier"], "fast");
        assert_eq!(parsed[1]["id"], "claude-sonnet-4-6");

        let diff_raw = "diff --git a/src/a.ts b/src/a.ts\n--- a/src/a.ts\n+++ b/src/a.ts\n+one\ndiff --git \"a/src/my file.ts\" \"b/src/my file.ts\"\n--- \"a/src/my file.ts\"\n+++ \"b/src/my file.ts\"\n-two\n";
        let map = split_unified_diffs(diff_raw);
        assert_eq!(map.len(), 2);
        assert!(map["src/a.ts"].contains("+one"));
        assert!(map["src/my file.ts"].contains("-two"));
    }

    #[test]
    fn dispatch_envelope_parses_structured_and_plain_prompts() {
        let plain = parse_dispatch_input("fix tests");
        assert_eq!(plain.text, "fix tests");
        assert!(plain.inject_context);
        assert!(!plain.auto_approve);
        assert!(plain.fast_context);
        assert!(!parse_dispatch_input(r#"{"__ronicDispatch":true,"text":"check files"}"#).auto_approve);
        assert!(parse_dispatch_input(r#"{"__ronicDispatch":true,"text":"check files","autoApprove":true}"#).auto_approve);
        let env = parse_dispatch_input(r#"{"__ronicDispatch":true,"text":"refactor","injectContext":false,"autoApprove":false,"fastContext":false,"model":"haiku","effort":"low","attachedFiles":["src/a.ts"],"selectedSkills":["gravitas"]}"#);
        assert_eq!(env.text, "refactor");
        assert!(!env.inject_context);
        assert!(!env.auto_approve);
        assert!(!env.fast_context);
        assert_eq!(env.model, "haiku");
        assert_eq!(env.effort, "low");
        assert_eq!(env.attached_files, vec!["src/a.ts"]);
        assert_eq!(env.selected_skills, vec!["gravitas"]);
    }

    #[test]
    fn cancellation_and_permissions_only_reach_the_matching_run() {
        let first = RunGuard::start("first", "cursor", Some("bot_a")).unwrap();
        let (reply, decision) = mpsc::channel();
        first.0.permissions.lock().unwrap().insert("bot-request".into(), reply);
        assert!(!resolve_permission("first", "bot-request", true));
        assert!(decision.try_recv().is_err());
        assert!(RunGuard::start("second", "vscode", None).is_err());
        assert_eq!(cancel_run("first", Some("bot_b")).1["cancelled"], false);
        assert_eq!(cancel_run("first", None).1["cancelled"], false);
        assert_eq!(cancel_run("first", Some("bot_a")).1["cancelled"], true);
        assert!(first.0.cancelled.load(Ordering::Relaxed));
        drop(first);
        let second = RunGuard::start("second", "vscode", None).unwrap();
        let (reply, decision) = mpsc::channel();
        second.0.permissions.lock().unwrap().insert("request".into(), reply);
        assert!(!resolve_permission("first", "request", true));
        assert!(!resolve_permission("second", "wrong", true));
        assert!(resolve_permission("second", "request", false));
        assert!(!decision.try_recv().unwrap());
        assert!(!resolve_permission("second", "request", true));
        assert_eq!(cancel_run("first", None).1["cancelled"], false);
        assert!(!second.0.cancelled.load(Ordering::Relaxed));
        let (reply, decision) = mpsc::channel();
        second.0.permissions.lock().unwrap().insert("pending".into(), reply);
        assert_eq!(cancel_run("second", None).1["cancelled"], true);
        assert!(!resolve_permission("second", "pending", true));
        assert!(decision.try_recv().is_err());
    }

    #[test]
    fn run_heartbeat_keeps_reporting_after_hours_of_silence() {
        let last_beat = Cell::new(0);
        let updates = std::cell::RefCell::new(Vec::new());
        let progress = |detail: &str, _| updates.borrow_mut().push(detail.to_string());
        let hours = 4 * 60 * 60;
        for secs in [hours, hours + 1, hours + 15] {
            run_heartbeat("Antigravity", Duration::from_secs(secs), None, &last_beat, &progress);
        }
        let updates = updates.into_inner();
        assert_eq!(updates.len(), 2);
        assert!(updates[0].contains("240m 00s elapsed · waiting for agent activity"));
        assert!(updates[1].contains("240m 15s elapsed · waiting for agent activity"));
    }

    #[test]
    fn run_heartbeat_reports_handoff_milestones() {
        let last_beat = Cell::new(0);
        let updates = std::cell::RefCell::new(Vec::new());
        let progress = |detail: &str, milestone| updates.borrow_mut().push((detail.to_string(), milestone));
        for secs in [0, 14, 15, 29, 120, 135, 540] {
            let age = (secs == 540).then_some(Duration::from_secs(7));
            run_heartbeat("Cursor", Duration::from_secs(secs), age, &last_beat, &progress);
        }
        let updates = updates.into_inner();
        assert_eq!(updates.iter().map(|(_, milestone)| *milestone).collect::<Vec<_>>(), [false, true, false, true]);
        assert!(updates[0].0.contains("waiting for agent activity"));
        assert!(updates[3].0.contains("9m 00s elapsed · 7s since agent activity"));
    }

    #[test]
    fn change_evidence_excludes_existing_dirty_files() {
        let before = [json!({"path": "untouched", "diff": "old"}), json!({"path": "edited", "diff": "old"})];
        let after = [before[0].clone(), json!({"path": "edited", "diff": "new"}), json!({"path": "new", "diff": "+"})];
        assert_eq!(changed_since(&before, &after), ["edited", "new"]);
        assert!(project_dir("").is_err());
    }

    #[test]
    fn tree_and_file_viewer_stay_confined_and_hide_secrets() {
        let dir = std::env::temp_dir().join(format!("ronic-tree-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::create_dir_all(dir.join("node_modules")).unwrap();
        fs::write(dir.join(".env"), "API_KEY=secret").unwrap();
        fs::write(dir.join("src").join("app.ts"), "export const ok = 1;\n").unwrap();
        let (_, root_payload) = project_tree(&dir, "").unwrap();
        let entries = root_payload["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["name"], "src");
        assert_eq!(entries[0]["isDir"], true);
        let (_, file_payload) = read_project_file(&dir, "src/app.ts").unwrap();
        assert_eq!(file_payload["content"], "export const ok = 1;\n");
        assert!(read_project_file(&dir, ".env").is_err());
        assert!(read_project_file(&dir, "../outside.txt").is_err());
        assert!(write_project_file(&dir, "src/app.ts", "", true).is_err());
        assert_eq!(fs::read_to_string(dir.join("src/app.ts")).unwrap(), "export const ok = 1;\n");
        write_project_file(&dir, "src/new.txt", "", true).unwrap();
        write_project_file(&dir, "src/new.txt", "  keep whitespace\n\n", false).unwrap();
        assert_eq!(fs::read_to_string(dir.join("src/new.txt")).unwrap(), "  keep whitespace\n\n");
        fs::write(dir.join("src/hidden.txt"), "token=sample-value").unwrap();
        assert_eq!(read_project_file(&dir, "src/hidden.txt").unwrap().1["readOnly"], true);
        assert!(write_project_file(&dir, "src/hidden.txt", "redacted", false).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handoff_brief_keeps_the_contract_and_the_user_request() {
        let brief = handoff_brief(r"C:\Dev\Ronic Os", "fix the login bug");
        assert!(brief.starts_with("Project: C:\\Dev\\Ronic Os\n"));
        assert!(brief.contains("Do not commit or push."));
        assert!(brief.contains("Do not leave the work untested."));
        assert!(brief.contains("CODING AGENT DONE"));
        assert!(brief.contains("Do not ask the user any questions."));
        assert!(brief.contains("User's request (verbatim):\nfix the login bug"));
        let long = format!("{}final requirement", "x".repeat(8_000));
        assert!(handoff_brief("project", &long).ends_with("final requirement"));
        let done = json!({"exitCode": 0, "files": [{"path": "src/a.rs"}], "output": "log\nCODING AGENT DONE\nstatus: done\nsummary: fixed login\nchecks: npm test 0\nfiles: src/a.rs\nmanual: none\n"});
        let reminder = handoff_reminder("claude", &done, None);
        assert!(reminder.starts_with("CODING AGENT RETURNED"));
        assert!(reminder.contains("src/a.rs"));
        assert!(reminder.contains("status: done"));
        assert!(reminder.contains("Do not ask permission"));
        let opened = handoff_reminder("cursor", &json!({"opened": true, "files": [{"path": "src/a.rs"}]}), None);
        assert!(opened.contains("not a completed coding run"));
        let timed_out = handoff_reminder("claude", &json!({"files": []}), Some("claude.exe exceeded 480s"));
        assert!(timed_out.contains("exceeded 480s"));
        assert!(timed_out.contains("Verify the project before you answer"));
        assert!(report_accepted("CODING AGENT DONE\nstatus: done\n", 0, false));
        assert!(!report_accepted("CODING AGENT DONE\nstatus: blocked\n", 0, false));
        assert!(!report_accepted("done", 1, false));
        assert!(!report_accepted("done", 0, true));
        assert!(!report_accepted("done", 0, false));
        let blocked = json!({"exitCode": 0, "opened": false, "files": [{"path": "src/a.rs"}], "output": "CODING AGENT DONE\nstatus: blocked\n"});
        assert_eq!(slim_result("claude", &blocked)["accepted"], false);
        assert!(handoff_reminder("claude", &blocked, None).contains("not accepted"));
    }
}
