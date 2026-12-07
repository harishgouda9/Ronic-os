use super::{curated, extract, router};
use crate::db;
use crate::error::{err, Result};
use crate::redact::redact;
use crate::textutil::wikilinks;
use crate::util::{documents_dir, nid, now_ms, user_home};
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

const MAX_DISCOVERED_SOURCES: usize = 120;
const MAX_FOLDER_FILES: usize = 250;
const MAX_SMALL_DOC_BYTES: u64 = 2 * 1024 * 1024;
const MAX_JSON_IMPORT_BYTES: u64 = 64 * 1024 * 1024;
const MAX_IMPORT_CANDIDATES: usize = 400;
const RONIC_BLOCK_START: &str = "<!-- ronic-memory:start -->";
const RONIC_BLOCK_END: &str = "<!-- ronic-memory:end -->";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MemorySourceHit {
    pub id: String,
    pub harness: String,
    pub harness_label: String,
    pub kind: String,
    pub path: String,
    pub detail: String,
    pub estimated_items: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportCandidate {
    pub key: String,
    pub title: String,
    pub content: String,
    pub harness: String,
    pub source_path: String,
    pub links: Vec<String>,
    pub bot_handle: Option<String>,
    pub kind: String,
    pub duplicate: bool,
    pub existing_title: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportPreview {
    pub candidates: Vec<ImportCandidate>,
    pub total_files_read: usize,
    pub skipped_files: usize,
    pub secrets_scrubbed: usize,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportCandidateInput {
    pub title: String,
    pub content: String,
    pub harness: String,
    #[serde(default)]
    pub source_path: String,
    #[serde(default)]
    pub links: Vec<String>,
    #[serde(default)]
    pub bot_handle: Option<String>,
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub curated_added: usize,
    pub curated_skipped: usize,
    pub secrets_scrubbed: usize,
}

pub struct ExistingIndex {
    titles: HashMap<String, String>,
    contents: HashSet<String>,
    curated: HashSet<String>,
}

pub fn snapshot_existing_index(conn: &Connection) -> ExistingIndex {
    let mut titles = HashMap::new();
    let mut contents = HashSet::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, title, content_markdown FROM memory_items WHERE invalid_at IS NULL",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }) {
            for (_id, title, body) in rows.flatten() {
                let norm_title = normalize_ws(&title);
                if !norm_title.is_empty() {
                    titles.entry(norm_title).or_insert(title);
                }
                let norm_body = normalize_ws(&body);
                if !norm_body.is_empty() {
                    contents.insert(norm_body);
                }
            }
        }
    }
    let mut curated_set = HashSet::new();
    if let Ok(entries) = curated::list_curated(conn) {
        for entry in entries {
            curated_set.insert(normalize_ws(&entry.content));
        }
    }
    ExistingIndex {
        titles,
        contents,
        curated: curated_set,
    }
}

pub fn discover_sources(
    project_root: &str,
    obsidian_vault: &str,
    active_db_path: Option<&Path>,
    extra_folder: Option<&str>,
) -> Vec<MemorySourceHit> {
    let mut hits = Vec::new();
    let mut seen_paths = HashSet::new();

    if let Some(folder) = extra_folder.map(str::trim).filter(|s| !s.is_empty()) {
        let dir = PathBuf::from(folder);
        if dir.is_dir() {
            scan_workspace_dir(&dir, active_db_path, true, &mut hits, &mut seen_paths);
        }
    }

    let proj = project_root.trim();
    if !proj.is_empty() {
        let dir = PathBuf::from(proj);
        if dir.is_dir() {
            scan_workspace_dir(&dir, active_db_path, false, &mut hits, &mut seen_paths);
        }
    }

    scan_global_harnesses(active_db_path, obsidian_vault, &mut hits, &mut seen_paths);
    hits.truncate(MAX_DISCOVERED_SOURCES);
    hits
}

fn scan_global_harnesses(
    active_db_path: Option<&Path>,
    configured_obsidian: &str,
    hits: &mut Vec<MemorySourceHit>,
    seen: &mut HashSet<String>,
) {
    let home = user_home();

    // Claude Code global instructions + per-project auto-memory files
    push_file_hit(&home.join(".claude").join("CLAUDE.md"), "claude_code", "Claude Code (Global)", hits, seen);
    let claude_projects = home.join(".claude").join("projects");
    if claude_projects.is_dir() {
        if let Ok(entries) = fs::read_dir(&claude_projects) {
            for entry in entries.flatten().take(40) {
                let mem_dir = entry.path().join("memory");
                if mem_dir.is_dir() {
                    scan_dir_markdown(&mem_dir, "claude_code", "Claude Code Memory", 30, hits, seen);
                }
            }
        }
    }

    // Gemini CLI & Antigravity
    push_file_hit(&home.join(".gemini").join("GEMINI.md"), "gemini", "Gemini CLI (Global)", hits, seen);
    scan_dir_markdown(&home.join(".gemini").join("rules"), "gemini", "Gemini Rules", 20, hits, seen);
    scan_dir_markdown(&home.join(".agents").join("rules"), "antigravity", "Antigravity Rules", 20, hits, seen);

    // Codex CLI
    push_file_hit(&home.join(".codex").join("AGENTS.md"), "codex", "Codex CLI (Global)", hits, seen);
    push_file_hit(&home.join(".codex").join("instructions.md"), "codex", "Codex Instructions", hits, seen);

    // Cursor, Continue, OpenCode
    scan_dir_rules(&home.join(".cursor").join("rules"), "cursor", "Cursor (Global Rules)", hits, seen);
    scan_dir_markdown(&home.join(".continue").join("rules"), "continue", "Continue Rules", 20, hits, seen);
    push_file_hit(
        &home.join(".config").join("opencode").join("AGENTS.md"),
        "opencode",
        "OpenCode (Global)",
        hits,
        seen,
    );

    // Obsidian vaults (configured + obsidian.json)
    let mut vaults = Vec::new();
    if !configured_obsidian.trim().is_empty() && Path::new(configured_obsidian.trim()).is_dir() {
        vaults.push(PathBuf::from(configured_obsidian.trim()));
    }
    for detected in read_obsidian_vault_paths() {
        if !vaults.iter().any(|p| p == &detected) {
            vaults.push(detected);
        }
    }
    for vault in vaults.into_iter().take(4) {
        let count = count_markdown_files(&vault, 200);
        if count > 0 {
            push_folder_hit(
                &vault,
                "obsidian",
                "Obsidian Vault",
                format!("{count}{} markdown notes", if count >= 200 { "+" } else { "" }),
                count,
                hits,
                seen,
            );
        }
    }

    // Ronic OS Memory Backups & Workspace Backups in Documents
    let docs = documents_dir();
    let mem_backups = docs.join("Ronic OS Memory Backups");
    if mem_backups.is_dir() {
        if let Ok(entries) = fs::read_dir(&mem_backups) {
            for entry in entries.flatten().take(20) {
                let p = entry.path();
                if p.is_file() && has_ext(&p, &["json", "md"]) {
                    push_file_hit(&p, "ronic_backup", "Ronic Memory Backup", hits, seen);
                }
            }
        }
    }
    let ws_backups = docs.join("Ronic OS backups");
    if ws_backups.is_dir() {
        if let Ok(entries) = fs::read_dir(&ws_backups) {
            for entry in entries.flatten().take(12) {
                let db_path = entry.path().join("state.db");
                if db_path.is_file() && !is_same_file(&db_path, active_db_path) {
                    if let Some(count) = inspect_ronic_sqlite_count(&db_path) {
                        if count > 0 {
                            push_sqlite_hit(&db_path, count, hits, seen);
                        }
                    }
                }
            }
        }
    }
}

fn scan_workspace_dir(
    dir: &Path,
    active_db_path: Option<&Path>,
    allow_generic_folder: bool,
    hits: &mut Vec<MemorySourceHit>,
    seen: &mut HashSet<String>,
) {
    let before = hits.len();

    // Ronic OS workspace DB or memories folder
    let db_path = dir.join("state.db");
    if db_path.is_file() && !is_same_file(&db_path, active_db_path) {
        if let Some(count) = inspect_ronic_sqlite_count(&db_path) {
            if count > 0 {
                push_sqlite_hit(&db_path, count, hits, seen);
            }
        }
    }
    let ronic_always = dir.join("memories").join("always.md");
    push_file_hit(&ronic_always, "ronic_workspace", "Ronic Always-On Notes", hits, seen);
    let ronic_notes = dir.join("memories").join("notes");
    if ronic_notes.is_dir() {
        let count = count_markdown_files(&ronic_notes, 200);
        if count > 0 {
            push_folder_hit(
                &ronic_notes,
                "ronic_workspace",
                "Ronic Workspace Notes",
                format!("{count} vault notes"),
                count,
                hits,
                seen,
            );
        }
    }

    // Harness instruction & rule files inside workspace
    push_file_hit(&dir.join("CLAUDE.md"), "claude_code", "Claude Code", hits, seen);
    push_file_hit(&dir.join("CLAUDE.local.md"), "claude_code", "Claude Code (Local)", hits, seen);
    push_file_hit(&dir.join(".claude").join("CLAUDE.md"), "claude_code", "Claude Code", hits, seen);
    scan_dir_markdown(&dir.join(".claude").join("memory"), "claude_code", "Claude Code Memory", 20, hits, seen);
    scan_dir_markdown(&dir.join(".claude").join("rules"), "claude_code", "Claude Code Rules", 20, hits, seen);

    push_file_hit(&dir.join("AGENTS.md"), "codex", "Codex / AGENTS.md", hits, seen);
    push_file_hit(&dir.join("AGENTS.override.md"), "codex", "Codex (Override)", hits, seen);
    push_file_hit(&dir.join("OPENCODE.md"), "opencode", "OpenCode", hits, seen);

    push_file_hit(&dir.join("GEMINI.md"), "gemini", "Gemini CLI", hits, seen);
    scan_dir_markdown(&dir.join(".gemini").join("rules"), "gemini", "Gemini Rules", 20, hits, seen);
    scan_dir_markdown(&dir.join(".agents").join("rules"), "antigravity", "Antigravity Rules", 20, hits, seen);

    push_file_hit(&dir.join(".cursorrules"), "cursor", "Cursor", hits, seen);
    scan_dir_rules(&dir.join(".cursor").join("rules"), "cursor", "Cursor Rules", hits, seen);

    push_file_hit(&dir.join(".github").join("copilot-instructions.md"), "vscode", "VS Code / Copilot", hits, seen);
    scan_dir_markdown(&dir.join(".github").join("instructions"), "vscode", "Copilot Instructions", 20, hits, seen);

    push_file_hit(&dir.join(".windsurfrules"), "windsurf", "Windsurf", hits, seen);
    scan_dir_markdown(&dir.join(".windsurf").join("rules"), "windsurf", "Windsurf Rules", 20, hits, seen);

    let clinerules = dir.join(".clinerules");
    if clinerules.is_file() {
        push_file_hit(&clinerules, "cline", "Cline", hits, seen);
    } else if clinerules.is_dir() {
        scan_dir_markdown(&clinerules, "cline", "Cline Rules", 20, hits, seen);
    }

    scan_dir_markdown(&dir.join(".continue").join("rules"), "continue", "Continue Rules", 20, hits, seen);
    push_file_hit(&dir.join("CONVENTIONS.md"), "aider", "Aider Conventions", hits, seen);

    // ChatGPT / Claude / Mem0 export files sitting directly in a picked folder
    for (name, harness, label) in [
        ("conversations.json", "ai_export", "ChatGPT / Claude Export"),
        ("memories.json", "claude_web", "Claude Memories Export"),
        ("projects.json", "claude_web", "Claude Projects Export"),
        ("MEMORY.md", "workspace", "Workspace MEMORY.md"),
    ] {
        push_file_hit(&dir.join(name), harness, label, hits, seen);
    }

    if allow_generic_folder && hits.len() == before {
        let md_count = count_markdown_files(dir, 200);
        if md_count > 0 {
            push_folder_hit(
                dir,
                "workspace",
                "AI Workspace / Vault Folder",
                format!("{md_count}{} markdown notes", if md_count >= 200 { "+" } else { "" }),
                md_count,
                hits,
                seen,
            );
        }
    }
}

pub fn preview_import(
    existing: &ExistingIndex,
    paths: &[String],
    raw_text: Option<&str>,
    source_hint: Option<&str>,
    mode: &str,
    inline_files: &[(String, String)],
) -> ImportPreview {
    let atomic_mode = !mode.trim().eq_ignore_ascii_case("notes");
    let mut candidates = Vec::new();
    let mut total_files_read = 0usize;
    let mut skipped_files = 0usize;
    let mut secrets_scrubbed = 0usize;
    let mut warnings = Vec::new();
    let mut seen_candidate_keys = HashSet::new();

    for raw_path in paths {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() {
            continue;
        }
        let path = PathBuf::from(trimmed);
        if path.is_dir() {
            let files = collect_import_files(&path, MAX_FOLDER_FILES);
            for file in files {
                if candidates.len() >= MAX_IMPORT_CANDIDATES {
                    warnings.push(format!("Reached preview limit of {MAX_IMPORT_CANDIDATES} memories; remaining files skipped."));
                    break;
                }
                read_one_path(
                    &file,
                    source_hint,
                    atomic_mode,
                    &mut candidates,
                    &mut total_files_read,
                    &mut skipped_files,
                    &mut secrets_scrubbed,
                    &mut warnings,
                    &mut seen_candidate_keys,
                );
            }
        } else if path.is_file() {
            read_one_path(
                &path,
                source_hint,
                atomic_mode,
                &mut candidates,
                &mut total_files_read,
                &mut skipped_files,
                &mut secrets_scrubbed,
                &mut warnings,
                &mut seen_candidate_keys,
            );
        } else {
            skipped_files += 1;
            warnings.push(format!("Path not found: {trimmed}"));
        }
    }

    for (file_name, file_text) in inline_files {
        if candidates.len() >= MAX_IMPORT_CANDIDATES {
            break;
        }
        let body = file_text.trim();
        if body.is_empty() {
            skipped_files += 1;
            continue;
        }
        total_files_read += 1;
        let harness = source_hint
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "auto")
            .map(str::to_string)
            .unwrap_or_else(|| infer_harness_from_path(Path::new(file_name)));
        let parsed = parse_text_or_json(body, &harness, file_name, atomic_mode);
        for mut item in parsed {
            if candidates.len() >= MAX_IMPORT_CANDIDATES {
                break;
            }
            if scrub_and_register(&mut item, &mut seen_candidate_keys, &mut secrets_scrubbed) {
                candidates.push(item);
            }
        }
    }

    if let Some(raw) = raw_text.map(str::trim).filter(|s| !s.is_empty()) {
        let hint = source_hint.unwrap_or("paste").trim();
        let harness = if hint.is_empty() { "paste" } else { hint };
        let parsed = parse_text_or_json(raw, harness, "pasted-input", atomic_mode);
        for mut item in parsed {
            if candidates.len() >= MAX_IMPORT_CANDIDATES {
                break;
            }
            if scrub_and_register(&mut item, &mut seen_candidate_keys, &mut secrets_scrubbed) {
                candidates.push(item);
            }
        }
    }

    // Annotate duplicates against current active vault
    for item in &mut candidates {
        if item.kind.starts_with("curated_") {
            let norm = normalize_ws(&item.content);
            if existing.curated.contains(&norm) {
                item.duplicate = true;
                item.existing_title = "Already in Always-on notes".into();
            }
        } else {
            let norm_body = normalize_ws(&item.content);
            let norm_title = normalize_ws(&item.title);
            if existing.contents.contains(&norm_body) {
                item.duplicate = true;
                item.existing_title = existing
                    .titles
                    .get(&norm_title)
                    .cloned()
                    .unwrap_or_else(|| "Exact content match".into());
            } else if let Some(prev_title) = existing.titles.get(&norm_title) {
                item.duplicate = true;
                item.existing_title = prev_title.clone();
            }
        }
    }

    ImportPreview {
        candidates,
        total_files_read,
        skipped_files,
        secrets_scrubbed,
        warnings,
    }
}

#[allow(clippy::too_many_arguments)]
fn read_one_path(
    path: &Path,
    source_hint: Option<&str>,
    atomic_mode: bool,
    out: &mut Vec<ImportCandidate>,
    total_files_read: &mut usize,
    skipped_files: &mut usize,
    secrets_scrubbed: &mut usize,
    warnings: &mut Vec<String>,
    seen_keys: &mut HashSet<String>,
) {
    if is_ronic_generated_file(path) {
        return;
    }
    let Ok(meta) = fs::metadata(path) else {
        *skipped_files += 1;
        return;
    };
    let is_db = has_ext(path, &["db", "sqlite", "sqlite3"]);
    let is_json = has_ext(path, &["json"]);
    let cap = if is_json || is_db { MAX_JSON_IMPORT_BYTES } else { MAX_SMALL_DOC_BYTES };
    if meta.len() > cap {
        *skipped_files += 1;
        warnings.push(format!("Skipped oversized file: {}", path.display()));
        return;
    }

    if is_db {
        match parse_ronic_sqlite(path) {
            Ok(items) => {
                *total_files_read += 1;
                for mut item in items {
                    if out.len() >= MAX_IMPORT_CANDIDATES {
                        break;
                    }
                    if scrub_and_register(&mut item, seen_keys, secrets_scrubbed) {
                        out.push(item);
                    }
                }
            }
            Err(error) => {
                *skipped_files += 1;
                warnings.push(format!("Could not read SQLite {}: {}", path.display(), error.0));
            }
        }
        return;
    }

    let Ok(raw) = fs::read_to_string(path) else {
        *skipped_files += 1;
        return;
    };
    *total_files_read += 1;
    let harness = source_hint
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "auto")
        .map(str::to_string)
        .unwrap_or_else(|| infer_harness_from_path(path));
    let source_path = path.display().to_string();
    let parsed = parse_text_or_json(&raw, &harness, &source_path, atomic_mode);
    for mut item in parsed {
        if out.len() >= MAX_IMPORT_CANDIDATES {
            break;
        }
        if scrub_and_register(&mut item, seen_keys, secrets_scrubbed) {
            out.push(item);
        }
    }
}

fn scrub_and_register(
    item: &mut ImportCandidate,
    seen_keys: &mut HashSet<String>,
    secrets_scrubbed: &mut usize,
) -> bool {
    let raw_title_hits = item.title.matches("***REDACTED***").count();
    let raw_body_hits = item.content.matches("***REDACTED***").count();
    let clean_title = redact(item.title.trim());
    let clean_body = redact(item.content.trim());
    let after_hits = clean_title.matches("***REDACTED***").count() + clean_body.matches("***REDACTED***").count();
    *secrets_scrubbed += after_hits.saturating_sub(raw_title_hits + raw_body_hits);
    if clean_title.is_empty() || clean_body.chars().count() < 6 {
        return false;
    }
    item.title = clip_chars(&clean_title, 120);
    item.content = clean_body;
    let dedup_key = format!("{}|{}|{}", item.kind, normalize_ws(&item.title), normalize_ws(&item.content));
    if !seen_keys.insert(dedup_key) {
        return false;
    }
    item.key = format!("imp_{}", seen_keys.len());
    true
}

pub fn parse_text_or_json(raw: &str, harness: &str, source_path: &str, atomic_mode: bool) -> Vec<ImportCandidate> {
    let trimmed = raw.trim().trim_start_matches('\u{feff}');
    if trimmed.is_empty() {
        return Vec::new();
    }
    if (trimmed.starts_with('{') || trimmed.starts_with('[')) && serde_json::from_str::<Value>(trimmed).is_ok() {
        if let Ok(val) = serde_json::from_str::<Value>(trimmed) {
            let from_json = parse_json_value(&val, harness, source_path, atomic_mode);
            if !from_json.is_empty() {
                return from_json;
            }
        }
    }
    parse_markdown_or_rules(trimmed, harness, source_path, atomic_mode)
}

fn parse_json_value(val: &Value, harness: &str, source_path: &str, atomic_mode: bool) -> Vec<ImportCandidate> {
    // 1. Ronic OS Backup format: { vault_version, memories: [...] }
    if let Some(arr) = val.get("memories").and_then(Value::as_array) {
        let mut out = parse_generic_memory_array(arr, if harness == "paste" { "ronic_backup" } else { harness }, source_path);
        if let Some(curated_arr) = val.get("curated").and_then(Value::as_array) {
            out.extend(parse_curated_json_array(curated_arr, harness, source_path));
        }
        if !out.is_empty() {
            return out;
        }
    }

    // 2. Claude.ai memories.json object: { conversations_memory, project_memories }
    if val.get("conversations_memory").is_some() || val.get("project_memories").is_some() {
        let mut out = Vec::new();
        if let Some(text) = val.get("conversations_memory").and_then(Value::as_str) {
            out.extend(parse_markdown_or_rules(text, "claude_web", source_path, atomic_mode));
        }
        if let Some(proj) = val.get("project_memories").and_then(Value::as_object) {
            for (_pid, body) in proj {
                if let Some(text) = body.as_str() {
                    out.extend(parse_markdown_or_rules(text, "claude_web", source_path, atomic_mode));
                }
            }
        }
        return out;
    }

    // 3. Mem0 / Zep / Generic wrapper { results / data / facts }
    for key in ["results", "data", "facts", "items"] {
        if let Some(arr) = val.get(key).and_then(Value::as_array) {
            let out = parse_generic_memory_array(arr, harness, source_path);
            if !out.is_empty() {
                return out;
            }
        }
    }

    // 4. Array formats: ChatGPT conversations.json, Claude conversations.json / projects.json, or generic memory list
    if let Some(arr) = val.as_array() {
        if let Some(first) = arr.first().and_then(Value::as_object) {
            if first.contains_key("mapping") {
                return parse_chatgpt_conversations(arr, source_path);
            }
            if first.contains_key("chat_messages") {
                return parse_claude_conversations(arr, source_path);
            }
            if first.contains_key("prompt_template") || first.contains_key("docs") {
                return parse_claude_projects(arr, source_path, atomic_mode);
            }
        }
        return parse_generic_memory_array(arr, harness, source_path);
    }

    Vec::new()
}

fn parse_generic_memory_array(arr: &[Value], harness: &str, source_path: &str) -> Vec<ImportCandidate> {
    let mut out = Vec::new();
    for item in arr.iter().take(MAX_IMPORT_CANDIDATES) {
        if let Some(text) = item.as_str() {
            let body = text.trim();
            if body.chars().count() < 6 {
                continue;
            }
            out.push(ImportCandidate {
                key: String::new(),
                title: infer_short_title(body, None),
                content: body.to_string(),
                harness: harness.to_string(),
                source_path: source_path.to_string(),
                links: wikilinks(body),
                bot_handle: None,
                kind: "note".into(),
                duplicate: false,
                existing_title: String::new(),
            });
            continue;
        }
        let Some(obj) = item.as_object() else { continue };
        let body = obj
            .get("content")
            .or_else(|| obj.get("contentMarkdown"))
            .or_else(|| obj.get("memory"))
            .or_else(|| obj.get("fact"))
            .or_else(|| obj.get("text"))
            .or_else(|| obj.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if body.chars().count() < 6 {
            continue;
        }
        let raw_title = obj
            .get("title")
            .or_else(|| obj.get("name"))
            .or_else(|| obj.get("key"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let title = if raw_title.is_empty() {
            infer_short_title(body, None)
        } else {
            raw_title.to_string()
        };
        let mut links = Vec::new();
        for lk_key in ["wikilinks", "links", "tags", "categories"] {
            if let Some(tags) = obj.get(lk_key).and_then(Value::as_array) {
                for tag in tags {
                    if let Some(s) = tag.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                        if !links.iter().any(|existing: &String| existing.eq_ignore_ascii_case(s)) {
                            links.push(s.to_string());
                        }
                    }
                }
            }
        }
        for w in wikilinks(body) {
            if !links.iter().any(|existing| existing.eq_ignore_ascii_case(&w)) {
                links.push(w);
            }
        }
        let detected_harness = obj
            .get("sourceType")
            .and_then(Value::as_str)
            .and_then(|s| s.strip_prefix("import:"))
            .filter(|s| !s.is_empty())
            .unwrap_or(harness);
        out.push(ImportCandidate {
            key: String::new(),
            title,
            content: body.to_string(),
            harness: detected_harness.to_string(),
            source_path: obj
                .get("filePathOrUri")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(source_path)
                .to_string(),
            links: links.into_iter().take(6).collect(),
            bot_handle: None,
            kind: "note".into(),
            duplicate: false,
            existing_title: String::new(),
        });
    }
    out
}

fn parse_curated_json_array(arr: &[Value], harness: &str, source_path: &str) -> Vec<ImportCandidate> {
    let mut out = Vec::new();
    for item in arr {
        let Some(obj) = item.as_object() else { continue };
        let store = obj.get("store").and_then(Value::as_str).unwrap_or("").trim();
        let content = obj.get("content").and_then(Value::as_str).unwrap_or("").trim();
        if content.is_empty() || content.contains('\n') {
            continue;
        }
        let kind = match store {
            "user" => "curated_user",
            "memory" => "curated_memory",
            _ => continue,
        };
        out.push(ImportCandidate {
            key: String::new(),
            title: if kind == "curated_user" { "Always-on User Fact".into() } else { "Always-on Environment Fact".into() },
            content: content.to_string(),
            harness: harness.to_string(),
            source_path: source_path.to_string(),
            links: Vec::new(),
            bot_handle: None,
            kind: kind.into(),
            duplicate: false,
            existing_title: String::new(),
        });
    }
    out
}

fn parse_chatgpt_conversations(arr: &[Value], source_path: &str) -> Vec<ImportCandidate> {
    let mut convs: Vec<(f64, &serde_json::Map<String, Value>)> = arr
        .iter()
        .filter_map(|v| v.as_object())
        .map(|obj| {
            let ts = obj
                .get("update_time")
                .or_else(|| obj.get("create_time"))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            (ts, obj)
        })
        .collect();
    convs.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));

    let mut out = Vec::new();
    let mut custom_profile_seen = HashSet::new();
    for (_ts, conv) in convs.into_iter().take(150) {
        if out.len() >= MAX_IMPORT_CANDIDATES {
            break;
        }
        let conv_title = conv.get("title").and_then(Value::as_str).unwrap_or("ChatGPT Chat").trim();
        let Some(mapping) = conv.get("mapping").and_then(Value::as_object) else { continue };
        for node in mapping.values() {
            let Some(msg) = node.get("message").and_then(Value::as_object) else { continue };
            let role = msg
                .get("author")
                .and_then(|a| a.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let Some(content) = msg.get("content").and_then(Value::as_object) else { continue };
            let ctype = content.get("content_type").and_then(Value::as_str).unwrap_or("");

            // ChatGPT custom instructions embedded in export mapping
            if ctype == "user_editable_context" {
                for (field, label) in [
                    ("user_profile", "ChatGPT User Profile"),
                    ("user_instructions", "ChatGPT Custom Instructions"),
                ] {
                    if let Some(text) = content.get(field).and_then(Value::as_str).map(str::trim).filter(|s| s.len() >= 10) {
                        if custom_profile_seen.insert(normalize_ws(text)) {
                            let before_len = out.len();
                            for fact in extract::extract_local_facts(text) {
                                out.push(ImportCandidate {
                                    key: String::new(),
                                    title: fact.title,
                                    content: fact.content,
                                    harness: "chatgpt".into(),
                                    source_path: source_path.to_string(),
                                    links: fact.links,
                                    bot_handle: fact.bot_handle,
                                    kind: "note".into(),
                                    duplicate: false,
                                    existing_title: String::new(),
                                });
                            }
                            if out.len() == before_len {
                                out.push(ImportCandidate {
                                    key: String::new(),
                                    title: label.into(),
                                    content: text.to_string(),
                                    harness: "chatgpt".into(),
                                    source_path: source_path.to_string(),
                                    links: Vec::new(),
                                    bot_handle: None,
                                    kind: "note".into(),
                                    duplicate: false,
                                    existing_title: String::new(),
                                });
                            }
                        }
                    }
                }
                continue;
            }

            if role != "user" {
                continue;
            }
            let text = collect_chatgpt_parts(content);
            for fact in extract_high_signal_user_facts(&text, conv_title) {
                if out.len() >= MAX_IMPORT_CANDIDATES {
                    break;
                }
                out.push(ImportCandidate {
                    key: String::new(),
                    title: fact.title,
                    content: fact.content,
                    harness: "chatgpt".into(),
                    source_path: source_path.to_string(),
                    links: fact.links,
                    bot_handle: fact.bot_handle,
                    kind: "note".into(),
                    duplicate: false,
                    existing_title: String::new(),
                });
            }
        }
    }
    out
}

fn collect_chatgpt_parts(content: &serde_json::Map<String, Value>) -> String {
    let mut chunks = Vec::new();
    if let Some(parts) = content.get("parts").and_then(Value::as_array) {
        for part in parts {
            if let Some(s) = part.as_str() {
                chunks.push(s.to_string());
            } else if let Some(s) = part.get("text").and_then(Value::as_str) {
                chunks.push(s.to_string());
            }
        }
    } else if let Some(s) = content.get("text").and_then(Value::as_str) {
        chunks.push(s.to_string());
    }
    chunks.join("\n")
}

fn parse_claude_conversations(arr: &[Value], source_path: &str) -> Vec<ImportCandidate> {
    let mut out = Vec::new();
    for conv in arr.iter().take(150) {
        if out.len() >= MAX_IMPORT_CANDIDATES {
            break;
        }
        let conv_name = conv.get("name").and_then(Value::as_str).unwrap_or("Claude Chat").trim();
        let Some(msgs) = conv.get("chat_messages").and_then(Value::as_array) else { continue };
        for msg in msgs {
            let sender = msg.get("sender").and_then(Value::as_str).unwrap_or("");
            if sender != "human" && sender != "user" {
                continue;
            }
            let text = msg.get("text").and_then(Value::as_str).unwrap_or("");
            for fact in extract_high_signal_user_facts(text, conv_name) {
                if out.len() >= MAX_IMPORT_CANDIDATES {
                    break;
                }
                out.push(ImportCandidate {
                    key: String::new(),
                    title: fact.title,
                    content: fact.content,
                    harness: "claude_web".into(),
                    source_path: source_path.to_string(),
                    links: fact.links,
                    bot_handle: fact.bot_handle,
                    kind: "note".into(),
                    duplicate: false,
                    existing_title: String::new(),
                });
            }
        }
    }
    out
}

fn parse_claude_projects(arr: &[Value], source_path: &str, atomic_mode: bool) -> Vec<ImportCandidate> {
    let mut out = Vec::new();
    for proj in arr.iter().take(40) {
        let name = proj.get("name").and_then(Value::as_str).unwrap_or("Claude Project").trim();
        if let Some(prompt) = proj.get("prompt_template").and_then(Value::as_str).map(str::trim).filter(|s| s.len() >= 10) {
            if atomic_mode {
                for fact in extract::extract_local_facts(prompt) {
                    out.push(ImportCandidate {
                        key: String::new(),
                        title: format!("{name}: {}", fact.title),
                        content: fact.content,
                        harness: "claude_web".into(),
                        source_path: source_path.to_string(),
                        links: fact.links,
                        bot_handle: fact.bot_handle,
                        kind: "note".into(),
                        duplicate: false,
                        existing_title: String::new(),
                    });
                }
            } else {
                out.push(ImportCandidate {
                    key: String::new(),
                    title: format!("{name} Instructions"),
                    content: clip_chars(prompt, 12000),
                    harness: "claude_web".into(),
                    source_path: source_path.to_string(),
                    links: wikilinks(prompt),
                    bot_handle: None,
                    kind: "note".into(),
                    duplicate: false,
                    existing_title: String::new(),
                });
            }
        }
        if let Some(docs) = proj.get("docs").and_then(Value::as_array) {
            for doc in docs.iter().take(30) {
                let filename = doc.get("filename").and_then(Value::as_str).unwrap_or("Project Doc");
                let body = doc.get("content").and_then(Value::as_str).unwrap_or("").trim();
                if body.len() < 12 {
                    continue;
                }
                let mut parsed = parse_markdown_or_rules(body, "claude_web", filename, atomic_mode);
                for p in &mut parsed {
                    p.source_path = format!("{source_path}#{filename}");
                }
                out.extend(parsed);
            }
        }
    }
    out
}

fn extract_high_signal_user_facts(text: &str, _context_title: &str) -> Vec<extract::ExtractedFact> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 8000 {
        return Vec::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    let cues = [
        "remember ",
        "always ",
        "never ",
        "prefer ",
        "my preference",
        "from now on",
        "don't forget",
        "do not forget",
        "keep in mind",
        "our stack",
        "we use ",
        "i use ",
        "i work ",
        "i am ",
        "i'm ",
        "my name is",
        "must always",
        "rule:",
        "convention:",
    ];
    if !cues.iter().any(|cue| lower.contains(cue)) {
        return Vec::new();
    }
    extract::extract_local_facts(trimmed)
        .into_iter()
        .filter(|fact| {
            let fl = fact.content.to_ascii_lowercase();
            cues.iter().any(|cue| fl.contains(cue)) || fact.content.contains(':')
        })
        .take(5)
        .collect()
}

fn parse_markdown_or_rules(raw: &str, harness: &str, source_path: &str, atomic_mode: bool) -> Vec<ImportCandidate> {
    let cleaned = strip_ronic_fenced_blocks(raw);
    let (frontmatter, body) = split_frontmatter(&cleaned);
    let body = body.trim();
    if body.is_empty() {
        return Vec::new();
    }

    // Ronic OS `always.md` structured sheet
    if frontmatter.get("kind").map(String::as_str) == Some("always") {
        let mut curated_items = Vec::new();
        let mut current_kind = "";
        for line in body.lines() {
            let t = line.trim();
            if t.starts_with("## user") {
                current_kind = "curated_user";
                continue;
            }
            if t.starts_with("## memory") {
                current_kind = "curated_memory";
                continue;
            }
            if t.starts_with("## ") {
                current_kind = "";
                continue;
            }
            if !current_kind.is_empty() {
                if let Some(fact) = t.strip_prefix("- ").map(str::trim).filter(|s| !s.is_empty()) {
                    curated_items.push(ImportCandidate {
                        key: String::new(),
                        title: if current_kind == "curated_user" { "Always-on User Fact".into() } else { "Always-on Environment Fact".into() },
                        content: fact.to_string(),
                        harness: harness.to_string(),
                        source_path: source_path.to_string(),
                        links: Vec::new(),
                        bot_handle: None,
                        kind: current_kind.to_string(),
                        duplicate: false,
                        existing_title: String::new(),
                    });
                }
            }
        }
        if !curated_items.is_empty() {
            return curated_items;
        }
    }

    let doc_title = frontmatter
        .get("title")
        .or_else(|| frontmatter.get("description"))
        .cloned()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| title_from_markdown_or_path(body, source_path, harness));

    if atomic_mode {
        let facts = extract::extract_local_facts(body);
        if !facts.is_empty() {
            return facts
                .into_iter()
                .map(|fact| ImportCandidate {
                    key: String::new(),
                    title: fact.title,
                    content: fact.content,
                    harness: harness.to_string(),
                    source_path: source_path.to_string(),
                    links: fact.links,
                    bot_handle: fact.bot_handle,
                    kind: "note".into(),
                    duplicate: false,
                    existing_title: String::new(),
                })
                .collect();
        }
        // Fallback for compact paste / single-line rules that are < 14 chars or 2 tokens
        let lines: Vec<ImportCandidate> = body
            .lines()
            .map(|l| l.trim().trim_start_matches(['-', '*', '•']).trim())
            .filter(|l| l.chars().count() >= 6 && !l.starts_with('#') && !l.ends_with('?'))
            .take(25)
            .map(|l| ImportCandidate {
                key: String::new(),
                title: infer_short_title(l, Some(&doc_title)),
                content: l.to_string(),
                harness: harness.to_string(),
                source_path: source_path.to_string(),
                links: wikilinks(l),
                bot_handle: None,
                kind: "note".into(),
                duplicate: false,
                existing_title: String::new(),
            })
            .collect();
        if !lines.is_empty() {
            return lines;
        }
    }

    // Whole notes mode: split only if oversized (> 12,000 chars)
    if body.chars().count() > 12_000 {
        let sections = split_by_headings(body, &doc_title);
        if sections.len() > 1 {
            return sections
                .into_iter()
                .take(30)
                .map(|(sec_title, sec_body)| ImportCandidate {
                    key: String::new(),
                    title: sec_title,
                    content: clip_chars(&sec_body, 12_000),
                    harness: harness.to_string(),
                    source_path: source_path.to_string(),
                    links: wikilinks(&sec_body),
                    bot_handle: None,
                    kind: "note".into(),
                    duplicate: false,
                    existing_title: String::new(),
                })
                .collect();
        }
    }

    vec![ImportCandidate {
        key: String::new(),
        title: doc_title,
        content: clip_chars(body, 16_000),
        harness: harness.to_string(),
        source_path: source_path.to_string(),
        links: wikilinks(body),
        bot_handle: None,
        kind: "note".into(),
        duplicate: false,
        existing_title: String::new(),
    }]
}

fn parse_ronic_sqlite(path: &Path) -> Result<Vec<ImportCandidate>> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    let has_table: bool = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='memory_items'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        > 0;
    if !has_table {
        return Err(err("database does not contain Ronic memory_items"));
    }
    let mut out = Vec::new();
    let mut stmt = conn.prepare(
        "SELECT title, content_markdown, wikilinks_json, source_type FROM memory_items WHERE invalid_at IS NULL ORDER BY updated_at DESC LIMIT 400",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
        ))
    })?;
    for row in rows.flatten() {
        let (title, body, links_raw, source_type) = row;
        let links: Vec<String> = serde_json::from_str(&links_raw).unwrap_or_default();
        let harness = source_type
            .strip_prefix("import:")
            .filter(|s| !s.is_empty())
            .unwrap_or("ronic_workspace");
        out.push(ImportCandidate {
            key: String::new(),
            title,
            content: body,
            harness: harness.to_string(),
            source_path: path.display().to_string(),
            links,
            bot_handle: None,
            kind: "note".into(),
            duplicate: false,
            existing_title: String::new(),
        });
    }
    if let Ok(mut cstmt) = conn.prepare("SELECT store, content FROM curated_entries ORDER BY store, updated_at") {
        if let Ok(crows) = cstmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))) {
            for (store, content) in crows.flatten() {
                let kind = match store.as_str() {
                    "user" => "curated_user",
                    "memory" => "curated_memory",
                    _ => continue,
                };
                out.push(ImportCandidate {
                    key: String::new(),
                    title: if kind == "curated_user" { "Always-on User Fact".into() } else { "Always-on Environment Fact".into() },
                    content,
                    harness: "ronic_workspace".into(),
                    source_path: path.display().to_string(),
                    links: Vec::new(),
                    bot_handle: None,
                    kind: kind.into(),
                    duplicate: false,
                    existing_title: String::new(),
                });
            }
        }
    }
    Ok(out)
}

pub fn commit_import(
    conn: &Connection,
    candidates: &[ImportCandidateInput],
    target_bot_id: Option<&str>,
    conflict_policy: &str,
) -> Result<ImportReport> {
    let mut report = ImportReport::default();
    let policy = conflict_policy.trim().to_ascii_lowercase();
    let base_bot = target_bot_id
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("global") && !s.eq_ignore_ascii_case("Workspace default"));

    let existing = snapshot_existing_index(conn);
    let mut existing_titles_id: HashMap<String, String> = HashMap::new();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT id, title, COALESCE(scoped_bot_id, '') FROM memory_items WHERE invalid_at IS NULL",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))) {
            for (id, title, scope) in rows.flatten() {
                let want_scope = base_bot.unwrap_or("");
                if scope == want_scope || scope.is_empty() {
                    existing_titles_id.entry(normalize_ws(&title)).or_insert(id);
                }
            }
        }
    }

    for item in candidates.iter().take(MAX_IMPORT_CANDIDATES) {
        let title_raw = item.title.trim();
        let body_raw = item.content.trim();
        if title_raw.is_empty() || body_raw.is_empty() {
            report.skipped += 1;
            continue;
        }
        let title = redact(title_raw);
        let body = redact(body_raw);
        let scrubbed_now = title.matches("***REDACTED***").count() + body.matches("***REDACTED***").count();
        let scrubbed_before = title_raw.matches("***REDACTED***").count() + body_raw.matches("***REDACTED***").count();
        report.secrets_scrubbed += scrubbed_now.saturating_sub(scrubbed_before);

        if item.kind == "curated_user" || item.kind == "curated_memory" {
            let target = if item.kind == "curated_user" { "user" } else { "memory" };
            let one_line = body.replace(['\r', '\n'], " ");
            match curated::curate(conn, target, "add", "", &one_line, base_bot) {
                Ok(msg) if msg.starts_with("Added") => report.curated_added += 1,
                _ => report.curated_skipped += 1,
            }
            continue;
        }

        let norm_body = normalize_ws(&body);
        let norm_title = normalize_ws(&title);
        if policy != "keep_both" && existing.contents.contains(&norm_body) {
            report.skipped += 1;
            continue;
        }

        let matched_id = existing_titles_id.get(&norm_title).cloned();
        if matched_id.is_some() && policy == "skip" {
            report.skipped += 1;
            continue;
        }

        let harness_slug = sanitize_slug(&item.harness);
        let source_type = format!("import:{}", if harness_slug.is_empty() { "workspace" } else { &harness_slug });
        let resolved_bot = resolve_bot_scope(conn, item.bot_handle.as_deref(), base_bot);
        // Use import:// URI so router::project_file never treats an external OS path as an Obsidian relative path.
        let safe_uri = if matched_id.is_some() && policy == "update" {
            String::new()
        } else {
            import_uri(&harness_slug, &item.source_path)
        };

        let saved = router::remember(
            conn,
            &router::MemoryInput {
                id: if policy == "update" { matched_id } else { None },
                title: clip_chars(&title, 120),
                content_markdown: body,
                source_type,
                scoped_bot_id: resolved_bot.clone(),
                file_path_or_uri: safe_uri,
                engine_id: None,
                keep_identity: false,
            },
        )?;
        if saved.replaced {
            report.updated += 1;
        } else {
            report.added += 1;
        }
        for link in item.links.iter().take(5) {
            let clean_link = link.trim();
            if !clean_link.is_empty() && !clean_link.eq_ignore_ascii_case(&title) {
                let _ = router::link_graph(conn, &saved.id, clean_link, "RELATES", false, resolved_bot.as_deref());
            }
        }
    }

    Ok(report)
}

pub fn export_bundle(conn: &Connection, format: &str, include_curated: bool) -> Result<(String, String, usize)> {
    let mut stmt = conn.prepare(
        "SELECT id, source_type, scoped_bot_id, file_path_or_uri, title, content_markdown, wikilinks_json, updated_at, engine_origin FROM memory_items WHERE invalid_at IS NULL ORDER BY updated_at DESC",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, String>(8)?,
            ))
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?;

    let curated_rows = if include_curated {
        curated::list_curated(conn)?
    } else {
        Vec::new()
    };
    let count = rows.len() + curated_rows.len();

    if format.trim().eq_ignore_ascii_case("markdown") {
        let mut out = format!("# Ronic OS Memory Vault Export\n> Notes: {}\n\n", rows.len());
        if !curated_rows.is_empty() {
            out.push_str("## Always-on Notes\n");
            for item in &curated_rows {
                out.push_str(&format!("- [{}] {}\n", item.store, redact(&item.content)));
            }
            out.push('\n');
        }
        for (idx, (id, source, scope, uri, title, body, links_raw, updated_at, origin)) in rows.iter().enumerate() {
            let links: Vec<String> = serde_json::from_str(links_raw).unwrap_or_default();
            let wiki_line = if links.is_empty() {
                "None".to_string()
            } else {
                links.iter().map(|w| format!("[[{w}]]")).collect::<Vec<_>>().join(", ")
            };
            out.push_str(&format!(
                "## {}. {}\n- **ID**: `{id}`\n- **Origin**: `{origin}` · **Source**: `{source}`\n- **Scope**: `{}`\n- **Updated**: {updated_at}\n- **Wikilinks**: {wiki_line}{}\n\n{}\n\n---\n\n",
                idx + 1,
                redact(title),
                scope.as_deref().filter(|s| !s.is_empty()).unwrap_or("workspace"),
                if uri.is_empty() { String::new() } else { format!(" · `{uri}`") },
                redact(body)
            ));
        }
        return Ok(("ronic-memory-vault.md".into(), out, count));
    }

    let memories_json: Vec<Value> = rows
        .iter()
        .map(|(id, source, scope, uri, title, body, links_raw, updated_at, origin)| {
            let links: Vec<String> = serde_json::from_str(links_raw).unwrap_or_default();
            json!({
                "id": id,
                "title": redact(title),
                "content": redact(body),
                "sourceType": source,
                "scopedBotId": scope,
                "filePathOrUri": uri,
                "wikilinks": links,
                "updatedAt": updated_at,
                "engineOrigin": origin,
            })
        })
        .collect();

    let payload = json!({
        "vault_version": "2.2.0",
        "export_timestamp": now_ms(),
        "system": {
            "app": "Ronic OS",
            "format": "ronic-memory-vault-v2"
        },
        "total_memories": memories_json.len(),
        "memories": memories_json,
        "curated": curated_rows,
    });
    let text = serde_json::to_string_pretty(&payload)?;
    Ok(("ronic-memory-vault.json".into(), text, count))
}

pub fn push_memories_to_workspace(conn: &Connection, folder: &str, targets: &[String]) -> Result<(Vec<String>, usize)> {
    let dir = Path::new(folder.trim());
    if folder.trim().is_empty() || !dir.is_dir() {
        return Err(err("Set a valid project or workspace folder first."));
    }
    let curated_rows = curated::list_curated(conn)?;
    let mut stmt = conn.prepare(
        "SELECT title, content_markdown, COALESCE(scoped_bot_id, '') FROM memory_items WHERE invalid_at IS NULL ORDER BY updated_at DESC LIMIT 60",
    )?;
    let notes = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let count = curated_rows.len() + notes.len();

    let mut body = String::from("# Ronic OS Shared Workspace Memories\n\n");
    if !curated_rows.is_empty() {
        body.push_str("## Always-on Facts\n");
        for row in &curated_rows {
            body.push_str(&format!("- [{}] {}\n", row.store, redact(&row.content)));
        }
        body.push('\n');
    }
    if !notes.is_empty() {
        body.push_str("## Vault Notes\n");
        for (title, content, scope) in &notes {
            let scope_tag = if scope.trim().is_empty() { String::new() } else { format!(" ({scope})") };
            body.push_str(&format!("- **{}**{scope_tag}: {}\n", redact(title), clip_chars(&redact(&content.replace('\n', " ")), 280)));
        }
    }

    let mut written = Vec::new();
    for target in targets {
        match target.trim() {
            "cursor" => {
                let p = dir.join(".cursor").join("rules").join("ronic-memories.mdc");
                let mdc = format!(
                    "---\ndescription: Ronic OS shared workspace memories\nglobs: [\"**/*\"]\nalwaysApply: true\n---\n\n{body}"
                );
                write_safe_file(&p, &mdc)?;
                written.push(p.display().to_string());
            }
            "claude" => {
                let p = dir.join(".claude").join("rules").join("ronic-memories.md");
                write_safe_file(&p, &body)?;
                written.push(p.display().to_string());
            }
            "gemini" => {
                let p = dir.join(".gemini").join("rules").join("ronic-memories.md");
                write_safe_file(&p, &body)?;
                written.push(p.display().to_string());
            }
            "agents" => {
                let p = dir.join("AGENTS.md");
                upsert_fenced_file(&p, &body)?;
                written.push(p.display().to_string());
            }
            _ => {}
        }
    }
    if written.is_empty() {
        return Err(err("Choose at least one harness target (Cursor, Claude Code, Gemini, or AGENTS.md)."));
    }
    Ok((written, count))
}

pub fn maintain_vault(conn: &Connection, action: &str, source_type: Option<&str>) -> Result<(usize, String)> {
    let now = now_ms();
    match action.trim() {
        "dedup" => {
            let mut stmt = conn.prepare(
                "SELECT id, COALESCE(scoped_bot_id, ''), title, content_markdown FROM memory_items WHERE invalid_at IS NULL ORDER BY updated_at DESC",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            let mut seen = HashSet::new();
            let mut removed = 0usize;
            for (id, scope, title, body) in rows {
                let key = format!("{}|{}|{}", scope, normalize_ws(&title), normalize_ws(&body));
                if !seen.insert(key) {
                    conn.execute("DELETE FROM memory_embeddings WHERE memory_id=?1", params![id])?;
                    conn.execute("UPDATE memory_items SET invalid_at=?1, updated_at=?1 WHERE id=?2", params![now, id])?;
                    conn.execute(
                        "INSERT INTO memory_events (id, op, memory_id, payload_json, created_at) VALUES (?1,'dedup',?2,?3,?4)",
                        params![nid("mev"), id, json!({"title": title}).to_string(), now],
                    )?;
                    let _ = super::sheet::remove_note(conn, &id);
                    removed += 1;
                }
            }
            let msg = if removed == 0 {
                "No duplicate notes found in the active vault.".into()
            } else {
                format!("Removed {removed} duplicate note{}.", if removed == 1 { "" } else { "s" })
            };
            Ok((removed, msg))
        }
        "clear_source" => {
            let src = source_type.unwrap_or("").trim();
            if src.is_empty() {
                return Err(err("Choose a source to clear."));
            }
            let mut stmt = conn.prepare("SELECT id, title FROM memory_items WHERE invalid_at IS NULL AND source_type=?1")?;
            let ids = stmt
                .query_map(params![src], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            for (id, title) in &ids {
                conn.execute("DELETE FROM memory_embeddings WHERE memory_id=?1", params![id])?;
                conn.execute("UPDATE memory_items SET invalid_at=?1, updated_at=?1 WHERE id=?2", params![now, id])?;
                conn.execute(
                    "INSERT INTO memory_events (id, op, memory_id, payload_json, created_at) VALUES (?1,'clear_source',?2,?3,?4)",
                    params![nid("mev"), id, json!({"title": title, "source": src}).to_string(), now],
                )?;
                let _ = super::sheet::remove_note(conn, id);
            }
            let count = ids.len();
            Ok((count, format!("Cleared {count} memory note{} from {src}.", if count == 1 { "" } else { "s" })))
        }
        "purge_invalid" => {
            let removed = conn.execute("DELETE FROM memory_items WHERE invalid_at IS NOT NULL", [])?;
            Ok((removed, format!("Purged {removed} archived/invalidated memory row{}.", if removed == 1 { "" } else { "s" })))
        }
        _ => Err(err("Unknown vault maintenance action.")),
    }
}

fn upsert_fenced_file(path: &Path, block_body: &str) -> Result<()> {
    let fenced = format!("{RONIC_BLOCK_START}\n{}\n{RONIC_BLOCK_END}", block_body.trim());
    let next = if path.is_file() {
        let existing = fs::read_to_string(path)?;
        if let (Some(start), Some(end)) = (existing.find(RONIC_BLOCK_START), existing.find(RONIC_BLOCK_END)) {
            if end >= start {
                let after = end + RONIC_BLOCK_END.len();
                format!("{}{}{}", &existing[..start], fenced, &existing[after..])
            } else {
                format!("{}\n\n{fenced}\n", existing.trim_end())
            }
        } else if existing.trim().is_empty() {
            format!("{fenced}\n")
        } else {
            format!("{}\n\n{fenced}\n", existing.trim_end())
        }
    } else {
        format!("{fenced}\n")
    };
    write_safe_file(path, &next)
}

fn write_safe_file(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    if path.exists() && fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(err("refusing to write through a symlink"));
    }
    fs::write(path, body)?;
    Ok(())
}

fn strip_ronic_fenced_blocks(raw: &str) -> String {
    let mut out = raw.to_string();
    while let (Some(start), Some(end)) = (out.find(RONIC_BLOCK_START), out.find(RONIC_BLOCK_END)) {
        if end < start {
            break;
        }
        let after = end + RONIC_BLOCK_END.len();
        out = format!("{}{}", &out[..start], &out[after..]);
    }
    out
}

fn split_frontmatter(raw: &str) -> (HashMap<String, String>, &str) {
    let mut meta = HashMap::new();
    let trimmed = raw.trim_start();
    let rest = if let Some(r) = trimmed.strip_prefix("---\r\n") {
        r
    } else if let Some(r) = trimmed.strip_prefix("---\n") {
        r
    } else {
        return (meta, raw);
    };
    let end_idx = rest
        .find("\n---\r\n")
        .map(|i| (i, i + 6))
        .or_else(|| rest.find("\n---\n").map(|i| (i, i + 5)));
    let Some((end, body_start)) = end_idx else {
        return (meta, raw);
    };
    let yaml = &rest[..end];
    for line in yaml.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().trim_matches('"').trim_matches('\'').to_string();
            if !key.is_empty() && !val.is_empty() {
                meta.insert(key, val);
            }
        }
    }
    (meta, &rest[body_start..])
}

fn split_by_headings(body: &str, fallback_title: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut cur_title = fallback_title.to_string();
    let mut cur_lines = Vec::new();
    for line in body.lines() {
        if let Some(h) = line.trim_start().strip_prefix("## ").or_else(|| line.trim_start().strip_prefix("# ")) {
            let clean = h.trim();
            if !cur_lines.is_empty() {
                let text = cur_lines.join("\n").trim().to_string();
                if !text.is_empty() {
                    out.push((cur_title.clone(), text));
                }
                cur_lines.clear();
            }
            if !clean.is_empty() {
                cur_title = clean.to_string();
            }
        } else {
            cur_lines.push(line);
        }
    }
    if !cur_lines.is_empty() {
        let text = cur_lines.join("\n").trim().to_string();
        if !text.is_empty() {
            out.push((cur_title, text));
        }
    }
    out
}

fn title_from_markdown_or_path(body: &str, source_path: &str, harness: &str) -> String {
    for line in body.lines().take(12) {
        let trimmed = line.trim();
        if let Some(h) = trimmed.strip_prefix('#') {
            let clean = h.trim_start_matches('#').trim();
            if !clean.is_empty() && clean.chars().count() <= 80 {
                return clean.to_string();
            }
        }
    }
    let stem = Path::new(source_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Imported Memory");
    if stem.eq_ignore_ascii_case("memory") || stem.eq_ignore_ascii_case("claude") || stem.eq_ignore_ascii_case("agents") || stem.eq_ignore_ascii_case("gemini") {
        format!("{} · {}", harness_display(harness), stem)
    } else {
        stem.to_string()
    }
}

fn harness_display(harness: &str) -> &str {
    match harness {
        "claude_code" => "Claude Code",
        "claude_web" => "Claude",
        "chatgpt" => "ChatGPT",
        "cursor" => "Cursor",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "antigravity" => "Antigravity",
        "vscode" => "VS Code",
        "windsurf" => "Windsurf",
        "cline" => "Cline",
        "continue" => "Continue",
        "opencode" => "OpenCode",
        "aider" => "Aider",
        "obsidian" => "Obsidian",
        "ronic_workspace" | "ronic_backup" => "Ronic OS",
        _ => "Workspace",
    }
}

fn infer_harness_from_path(path: &Path) -> String {
    let lower = path.to_string_lossy().to_ascii_lowercase().replace('\\', "/");
    if lower.contains("/.claude/") || lower.ends_with("/claude.md") || lower.ends_with("/claude.local.md") {
        "claude_code".into()
    } else if lower.contains("/.cursor") || lower.ends_with(".mdc") {
        "cursor".into()
    } else if lower.contains("/.codex/") || lower.ends_with("/agents.md") || lower.ends_with("/agents.override.md") {
        "codex".into()
    } else if lower.contains("/.gemini/") || lower.ends_with("/gemini.md") {
        "gemini".into()
    } else if lower.contains("/.agents/") {
        "antigravity".into()
    } else if lower.contains("/.github/") {
        "vscode".into()
    } else if lower.contains("/.windsurf") {
        "windsurf".into()
    } else if lower.contains(".clinerules") {
        "cline".into()
    } else if lower.contains("/.continue/") {
        "continue".into()
    } else if lower.contains("opencode") {
        "opencode".into()
    } else if lower.ends_with("/conventions.md") {
        "aider".into()
    } else if lower.contains("ronic") {
        "ronic_backup".into()
    } else {
        "workspace".into()
    }
}

fn push_file_hit(path: &Path, harness: &str, label: &str, hits: &mut Vec<MemorySourceHit>, seen: &mut HashSet<String>) {
    if hits.len() >= MAX_DISCOVERED_SOURCES || !path.is_file() || is_ronic_generated_file(path) {
        return;
    }
    let key = path.to_string_lossy().to_ascii_lowercase();
    if !seen.insert(key) {
        return;
    }
    let bytes = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if bytes == 0 {
        return;
    }
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    hits.push(MemorySourceHit {
        id: format!("src_{}", hits.len() + 1),
        harness: harness.to_string(),
        harness_label: label.to_string(),
        kind: "file".into(),
        path: path.display().to_string(),
        detail: format!("{name} · {}", human_bytes(bytes)),
        estimated_items: 1,
    });
}

fn push_folder_hit(
    path: &Path,
    harness: &str,
    label: &str,
    detail: String,
    estimated_items: usize,
    hits: &mut Vec<MemorySourceHit>,
    seen: &mut HashSet<String>,
) {
    if hits.len() >= MAX_DISCOVERED_SOURCES || !path.is_dir() {
        return;
    }
    let key = path.to_string_lossy().to_ascii_lowercase();
    if !seen.insert(key) {
        return;
    }
    hits.push(MemorySourceHit {
        id: format!("src_{}", hits.len() + 1),
        harness: harness.to_string(),
        harness_label: label.to_string(),
        kind: "folder".into(),
        path: path.display().to_string(),
        detail,
        estimated_items,
    });
}

fn push_sqlite_hit(path: &Path, count: usize, hits: &mut Vec<MemorySourceHit>, seen: &mut HashSet<String>) {
    if hits.len() >= MAX_DISCOVERED_SOURCES {
        return;
    }
    let key = path.to_string_lossy().to_ascii_lowercase();
    if !seen.insert(key) {
        return;
    }
    hits.push(MemorySourceHit {
        id: format!("src_{}", hits.len() + 1),
        harness: "ronic_workspace".into(),
        harness_label: "Ronic OS Workspace DB".into(),
        kind: "sqlite".into(),
        path: path.display().to_string(),
        detail: format!("{count} active memory notes in state.db"),
        estimated_items: count,
    });
}

fn scan_dir_markdown(dir: &Path, harness: &str, label: &str, limit: usize, hits: &mut Vec<MemorySourceHit>, seen: &mut HashSet<String>) {
    scan_dir_with_exts(dir, harness, label, &["md", "txt"], limit, hits, seen);
}

fn scan_dir_rules(dir: &Path, harness: &str, label: &str, hits: &mut Vec<MemorySourceHit>, seen: &mut HashSet<String>) {
    scan_dir_with_exts(dir, harness, label, &["mdc", "md"], 25, hits, seen);
}

fn scan_dir_with_exts(
    dir: &Path,
    harness: &str,
    label: &str,
    exts: &[&str],
    limit: usize,
    hits: &mut Vec<MemorySourceHit>,
    seen: &mut HashSet<String>,
) {
    if !dir.is_dir() {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten().take(limit) {
        let p = entry.path();
        if p.is_file() && has_ext(&p, exts) {
            push_file_hit(&p, harness, label, hits, seen);
        }
    }
}

fn collect_import_files(root: &Path, limit: usize) -> Vec<PathBuf> {
    let mut out = Vec::new();
    walk_import_files(root, &mut out, limit, 0);
    out
}

fn walk_import_files(dir: &Path, out: &mut Vec<PathBuf>, limit: usize, depth: usize) {
    if out.len() >= limit || depth > 5 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        if out.len() >= limit {
            break;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if ft.is_dir() {
            let lower = name_str.to_ascii_lowercase();
            if matches!(
                lower.as_str(),
                ".git" | "node_modules" | "target" | "dist" | "build" | ".next" | ".venv" | "venv" | ".shadow-git" | "vendor"
            ) {
                continue;
            }
            walk_import_files(&path, out, limit, depth + 1);
        } else if ft.is_file()
            && !is_ronic_generated_file(&path)
            && (has_ext(&path, &["md", "mdc", "txt", "json"])
                || matches!(
                    name_str.as_ref(),
                    ".cursorrules" | ".windsurfrules" | ".clinerules" | "state.db"
                ))
        {
            out.push(path);
        }
    }
}

fn count_markdown_files(dir: &Path, cap: usize) -> usize {
    collect_import_files(dir, cap)
        .into_iter()
        .filter(|p| has_ext(p, &["md", "mdc"]))
        .count()
}

fn inspect_ronic_sqlite_count(path: &Path) -> Option<usize> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM memory_items WHERE invalid_at IS NULL", [], |r| r.get(0))
        .ok()?;
    Some(count.max(0) as usize)
}

fn read_obsidian_vault_paths() -> Vec<PathBuf> {
    let windows = std::env::var_os("APPDATA").map(|r| PathBuf::from(r).join("obsidian").join("obsidian.json"));
    let mac = std::env::var_os("HOME").map(|r| PathBuf::from(r).join("Library").join("Application Support").join("obsidian").join("obsidian.json"));
    let Some(cfg) = [windows, mac].into_iter().flatten().find(|p| p.is_file()) else {
        return Vec::new();
    };
    let Ok(raw) = fs::read_to_string(cfg) else { return Vec::new() };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else { return Vec::new() };
    let Some(obj) = val.get("vaults").and_then(Value::as_object) else { return Vec::new() };
    obj.values()
        .filter_map(|v| v.get("path").and_then(Value::as_str))
        .map(PathBuf::from)
        .filter(|p| p.is_dir())
        .collect()
}

fn is_ronic_generated_file(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    matches!(
        name.as_str(),
        "ronic-memories.md" | "ronic-memories.mdc" | "ronic-context-copy.mdc"
    )
}

fn is_same_file(candidate: &Path, active: Option<&Path>) -> bool {
    let Some(active) = active else { return false };
    match (candidate.canonicalize(), active.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => candidate == active,
    }
}

fn has_ext(path: &Path, exts: &[&str]) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| exts.iter().any(|want| ext.eq_ignore_ascii_case(want)))
        .unwrap_or(false)
}

fn import_uri(harness: &str, source_path: &str) -> String {
    let tail = Path::new(source_path)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("note");
    let h = if harness.is_empty() { "workspace" } else { harness };
    format!("import://{h}/{tail}")
}

fn sanitize_slug(raw: &str) -> String {
    raw.trim()
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .collect::<String>()
        .trim_matches('_')
        .to_string()
}

fn resolve_bot_scope(conn: &Connection, mention: Option<&str>, fallback: Option<&str>) -> Option<String> {
    if let Some(handle) = mention.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(id) = conn.query_row(
            "SELECT id FROM bot_profiles WHERE lower(handle)=lower(?1) OR lower(id)=lower(?1) LIMIT 1",
            params![handle],
            |row| row.get::<_, String>(0),
        ) {
            return Some(id);
        }
    }
    fallback.map(str::to_string)
}

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn infer_short_title(fact: &str, heading: Option<&str>) -> String {
    if let Some((left, right)) = fact.split_once(':') {
        let key = left.trim();
        if key.chars().count() >= 2 && key.chars().count() <= 48 && !right.trim().is_empty() && !key.contains("://") {
            return key.to_string();
        }
    }
    let words: Vec<&str> = fact.split_whitespace().take(6).collect();
    let snippet = words.join(" ").trim_end_matches([',', '.', ';', ':']).to_string();
    if let Some(h) = heading.map(str::trim).filter(|h| !h.is_empty()) {
        if !snippet.to_lowercase().contains(&h.to_lowercase()) {
            return clip_chars(&format!("{h}: {snippet}"), 64);
        }
    }
    clip_chars(&snippet, 58)
}

fn clip_chars(text: &str, max: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= max {
        text.to_string()
    } else {
        chars[..max].iter().collect()
    }
}

fn human_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", (bytes as f64) / 1024.0)
    } else {
        format!("{:.1} MB", (bytes as f64) / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_conn() -> (PathBuf, Connection) {
        let dir = std::env::temp_dir().join(nid("ronicport"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let conn = db::open(&dir.join("state.db")).unwrap();
        db::migrate(&conn).unwrap();
        (dir, conn)
    }

    #[test]
    fn parses_chatgpt_claude_cursor_and_scrubs_secrets() {
        let chatgpt = r#"[{
          "title": "Dev setup",
          "update_time": 1730000000.0,
          "mapping": {
            "n1": { "message": { "author": { "role": "system" }, "content": { "content_type": "user_editable_context", "user_profile": "Senior Rust engineer using Windows 11.", "user_instructions": "Always keep functions concise and well-tested." } } },
            "n2": { "message": { "author": { "role": "user" }, "content": { "content_type": "text", "parts": ["Remember that we use pnpm instead of npm in this monorepo with sk-ant-api03-secretsecret123."] } } },
            "n3": { "message": { "author": { "role": "user" }, "content": { "content_type": "text", "parts": ["What is the weather today?"] } } }
          }
        }]"#;
        let idx = ExistingIndex { titles: HashMap::new(), contents: HashSet::new(), curated: HashSet::new() };
        let preview_gpt = preview_import(&idx, &[], Some(chatgpt), Some("chatgpt"), "atomic", &[]);
        assert!(preview_gpt.secrets_scrubbed >= 1);
        assert!(preview_gpt.candidates.iter().any(|c| c.content.contains("Senior Rust engineer")));
        assert!(preview_gpt.candidates.iter().any(|c| c.content.contains("pnpm instead of npm") && !c.content.contains("secretsecret123") && c.content.contains("REDACTED")));
        assert!(!preview_gpt.candidates.iter().any(|c| c.content.contains("weather today")));

        let claude_mem = r#"{"conversations_memory":"- Prefers PostgreSQL on port 5433.\n- Uses Tauri v2 for desktop shells.","project_memories":{"p1":"Deploy rule: Run cargo test before tagging releases."}}"#;
        let preview_cl = preview_import(&idx, &[], Some(claude_mem), Some("claude_web"), "atomic", &[]);
        assert!(preview_cl.candidates.len() >= 3, "{:?}", preview_cl.candidates);

        let cursor_mdc = "---\ndescription: Workspace Rust rules\nalwaysApply: true\n---\n\n<!-- ronic-memory:start -->\nignore me\n<!-- ronic-memory:end -->\n\n- Error handling: Return typed Result errors instead of panicking in commands.\n";
        let preview_cu = preview_import(&idx, &[], Some(cursor_mdc), Some("cursor"), "atomic", &[]);
        assert_eq!(preview_cu.candidates.len(), 1);
        assert!(preview_cu.candidates[0].content.contains("Return typed Result errors"));
    }

    #[test]
    fn imports_from_other_ronic_sqlite_dedups_and_pushes_non_destructively() {
        let (dir_src, conn_src) = temp_conn();
        router::remember(&conn_src, &router::MemoryInput {
            id: None,
            title: "Build Rule".into(),
            content_markdown: "Always run tsc --noEmit before vite build [[TypeScript]].".into(),
            source_type: "manual".into(),
            scoped_bot_id: None,
            file_path_or_uri: String::new(),
            engine_id: None,
            keep_identity: false,
        }).unwrap();
        curated::curate(&conn_src, "user", "add", "", "Prefers short direct answers.", None).unwrap();

        let (dir_dst, conn_dst) = temp_conn();
        let src_db = dir_src.join("state.db").display().to_string();
        let idx = snapshot_existing_index(&conn_dst);
        let preview = preview_import(&idx, &[src_db], None, None, "notes", &[]);
        assert_eq!(preview.candidates.len(), 2);

        let inputs: Vec<ImportCandidateInput> = preview.candidates.iter().map(|c| ImportCandidateInput {
            title: c.title.clone(),
            content: c.content.clone(),
            harness: c.harness.clone(),
            source_path: c.source_path.clone(),
            links: c.links.clone(),
            bot_handle: c.bot_handle.clone(),
            kind: c.kind.clone(),
        }).collect();
        let report = commit_import(&conn_dst, &inputs, None, "skip").unwrap();
        assert_eq!(report.added, 1);
        assert_eq!(report.curated_added, 1);

        // Re-importing same batch skips duplicates
        let report2 = commit_import(&conn_dst, &inputs, None, "skip").unwrap();
        assert_eq!(report2.added, 0);
        assert_eq!(report2.skipped, 1);
        assert_eq!(report2.curated_skipped, 1);

        // Push to workspace preserves existing AGENTS.md content
        let proj = dir_dst.join("proj");
        fs::create_dir_all(&proj).unwrap();
        fs::write(proj.join("AGENTS.md"), "# Existing Team Rules\nKeep this untouched.\n").unwrap();
        let (written, count) = push_memories_to_workspace(&conn_dst, &proj.display().to_string(), &["cursor".into(), "agents".into()]).unwrap();
        assert_eq!(written.len(), 2);
        assert_eq!(count, 2);
        let agents_after = fs::read_to_string(proj.join("AGENTS.md")).unwrap();
        assert!(agents_after.contains("Keep this untouched."));
        assert!(agents_after.contains("Build Rule"));

        // Clear by imported source removes imported note
        let (cleared, _) = maintain_vault(&conn_dst, "clear_source", Some("import:ronic_workspace")).unwrap();
        assert_eq!(cleared, 1);

        drop(conn_src);
        drop(conn_dst);
        let _ = fs::remove_dir_all(dir_src);
        let _ = fs::remove_dir_all(dir_dst);
    }

    #[test]
    fn discovers_harness_files_in_project_folder() {
        let dir = std::env::temp_dir().join(nid("ronicdisc"));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join(".cursor").join("rules")).unwrap();
        fs::write(dir.join("CLAUDE.md"), "# Project\n- Use sqlite WAL.\n").unwrap();
        fs::write(dir.join(".cursor").join("rules").join("style.mdc"), "Always keep diffs small.").unwrap();
        let hits = discover_sources(&dir.display().to_string(), "", None, None);
        assert!(hits.iter().any(|h| h.harness == "claude_code" && h.path.ends_with("CLAUDE.md")));
        assert!(hits.iter().any(|h| h.harness == "cursor" && h.path.ends_with("style.mdc")));
        let _ = fs::remove_dir_all(&dir);
    }
}
