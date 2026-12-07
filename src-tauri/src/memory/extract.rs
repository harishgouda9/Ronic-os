use super::{builtin, router};
use crate::embed;
use crate::error::Result;
use crate::textutil::wikilinks;
use crate::util::{nid, now_ms};
use rusqlite::{params, Connection};
use serde_json::{json, Value};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExtractedFact {
    pub title: String,
    pub content: String,
    pub links: Vec<String>,
    pub bot_handle: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct ExtractSummary {
    pub added: usize,
    pub updated: usize,
    pub skipped: usize,
    pub notes: Vec<String>,
}

pub fn extraction_prompt(raw: &str) -> String {
    format!(
        "Extract durable atomic facts, preferences, rules, and entities from the text below.\n\
         Return ONLY a valid JSON array (no prose). Each element must be an object:\n\
         {{\"title\":\"short 2-6 word title\",\"content\":\"concise self-contained atomic fact\",\"links\":[\"Related Entity\"],\"bot\":\"optional @handle or empty\"}}\n\
         Skip questions, greetings, and ephemeral filler. Keep at most 15 facts.\n\n\
         Text:\n{}",
        raw.trim().chars().take(6000).collect::<String>()
    )
}

pub fn parse_llm_facts(raw: &str) -> Vec<ExtractedFact> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let slice = json_array_slice(trimmed).unwrap_or(trimmed);
    let Ok(val) = serde_json::from_str::<Value>(slice) else {
        return Vec::new();
    };
    let items = if let Some(arr) = val.as_array() {
        arr
    } else if let Some(arr) = val.get("facts").and_then(Value::as_array) {
        arr
    } else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in items.iter().take(25) {
        let Some(obj) = item.as_object() else { continue };
        let content = obj
            .get("content")
            .or_else(|| obj.get("fact"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if content.chars().count() < 8 {
            continue;
        }
        let raw_title = obj.get("title").and_then(Value::as_str).unwrap_or("").trim();
        let title = if raw_title.is_empty() { infer_title(&content, None) } else { clip_chars(raw_title, 120) };
        let mut links: Vec<String> = obj
            .get("links")
            .or_else(|| obj.get("tags"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().trim_matches(|c| c == '[' || c == ']').to_string())
                    .filter(|s| !s.is_empty() && s.chars().count() <= 80 && !s.contains('\n'))
                    .take(5)
                    .collect()
            })
            .unwrap_or_default();
        for link in wikilinks(&content) {
            if !links.iter().any(|existing| existing.eq_ignore_ascii_case(&link)) && links.len() < 5 {
                links.push(link);
            }
        }
        let bot = obj
            .get("bot")
            .or_else(|| obj.get("scope"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("workspace") && !s.eq_ignore_ascii_case("global"))
            .map(|s| if s.starts_with('@') { s.to_string() } else { format!("@{s}") });
        out.push(ExtractedFact { title, content, links, bot_handle: bot });
    }
    out
}

pub fn extract_local_facts(raw: &str) -> Vec<ExtractedFact> {
    let mut out = Vec::new();
    let mut active_heading: Option<String> = None;
    for raw_line in raw.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(heading) = line.strip_prefix('#') {
            let clean = heading.trim_start_matches('#').trim().trim_end_matches(':').trim();
            if !clean.is_empty() && clean.chars().count() <= 60 {
                active_heading = Some(clean.to_string());
            }
            continue;
        }
        let cleaned = strip_list_prefix(line);
        let units = if cleaned.len() > 140 || cleaned.contains(". ") {
            split_sentences(cleaned)
        } else {
            vec![cleaned.to_string()]
        };
        for unit in units {
            let fact = unit.trim();
            if !is_durable_candidate(fact) {
                continue;
            }
            let bot_handle = first_mention(fact);
            let links = wikilinks(fact).into_iter().take(5).collect();
            let title = infer_title(fact, active_heading.as_deref());
            out.push(ExtractedFact {
                title,
                content: fact.to_string(),
                links,
                bot_handle,
            });
            if out.len() >= 25 {
                return out;
            }
        }
    }
    out
}

pub fn consolidate_facts(
    conn: &Connection,
    facts: &[ExtractedFact],
    source: &str,
    default_bot_id: Option<&str>,
) -> Result<ExtractSummary> {
    let mut summary = ExtractSummary::default();
    let base_bot = default_bot_id.map(str::trim).filter(|id| !id.is_empty());
    let engine = router::resolve_engine_id(conn, base_bot);
    for fact in facts {
        let target_bot_owned = resolve_bot_scope(conn, fact.bot_handle.as_deref(), base_bot);
        let target_bot = target_bot_owned.as_deref();
        let query = format!("{} {}", fact.title, fact.content);
        let hits = builtin::search_notes(conn, &query, &engine, target_bot, 5);
        let norm_new = normalize_ws(&fact.content);

        // Exact title match check in accessible scope or exact content duplicate check.
        let mut matched_same_title: Option<(String, String)> = None;
        let mut duplicate = false;
        let mut supersede_target: Option<(String, String)> = None;
        for hit in &hits {
            if !scope_allows(&hit.scope, target_bot) {
                continue;
            }
            if normalize_ws(&hit.content) == norm_new {
                duplicate = true;
                break;
            }
            if hit.title.eq_ignore_ascii_case(fact.title.trim()) {
                matched_same_title = Some((hit.id.clone(), hit.title.clone()));
                break;
            }
            if supersede_target.is_none() && hit.score >= 0.86 {
                supersede_target = Some((hit.id.clone(), hit.title.clone()));
            }
        }
        if duplicate {
            summary.skipped += 1;
            continue;
        }
        let saved = if let Some((existing_id, _)) = matched_same_title {
            let res = router::remember(
                conn,
                &router::MemoryInput {
                    id: Some(existing_id),
                    title: fact.title.clone(),
                    content_markdown: fact.content.clone(),
                    source_type: source.into(),
                    scoped_bot_id: target_bot.map(str::to_string),
                    file_path_or_uri: String::new(),
                    engine_id: None,
                    keep_identity: true,
                },
            )?;
            summary.updated += 1;
            summary.notes.push(fact.title.clone());
            res
        } else {
            if let Some((old_id, old_title)) = supersede_target {
                let now = now_ms();
                let _ = conn.execute("DELETE FROM memory_embeddings WHERE memory_id=?1", params![old_id]);
                let _ = conn.execute("UPDATE memory_items SET invalid_at=?1, updated_at=?1 WHERE id=?2", params![now, old_id]);
                let _ = conn.execute(
                    "INSERT INTO memory_events (id, op, memory_id, payload_json, created_at) VALUES (?1,'supersede',?2,?3,?4)",
                    params![nid("mev"), old_id, serde_json::to_string(&json!({"title": old_title, "replacedBy": fact.title, "source": source}))?, now],
                );
                let _ = super::sheet::remove_note(conn, &old_id);
                summary.updated += 1;
            } else {
                summary.added += 1;
            }
            let res = router::remember(
                conn,
                &router::MemoryInput {
                    id: None,
                    title: fact.title.clone(),
                    content_markdown: fact.content.clone(),
                    source_type: source.into(),
                    scoped_bot_id: target_bot.map(str::to_string),
                    file_path_or_uri: String::new(),
                    engine_id: None,
                    keep_identity: false,
                },
            )?;
            summary.notes.push(fact.title.clone());
            res
        };
        for link in fact.links.iter().take(5) {
            if !link.eq_ignore_ascii_case(&fact.title) {
                let _ = router::link_graph(conn, &saved.id, link, "RELATES", false, target_bot);
            }
        }
    }
    Ok(summary)
}

pub fn consolidate_explicit_turn(conn: &Connection, prompt: &str, bot_id: &str) -> usize {
    let clean = prompt.trim();
    if clean.is_empty() || clean.len() > 2500 {
        return 0;
    }
    let lower = clean.to_ascii_lowercase();
    let has_cue = [
        "remember that ",
        "remember this:",
        "always remember ",
        "don't forget ",
        "do not forget ",
        "keep in mind ",
        "from now on always ",
        "from now on never ",
        "my preference is ",
        "save this rule:",
    ]
    .iter()
    .any(|cue| lower.contains(cue));
    if !has_cue {
        return 0;
    }
    let facts: Vec<ExtractedFact> = extract_local_facts(clean).into_iter().take(3).collect();
    if facts.is_empty() {
        return 0;
    }
    let caller = if bot_id.trim().is_empty() { None } else { Some(bot_id.trim()) };
    match consolidate_facts(conn, &facts, "auto_turn", caller) {
        Ok(report) => report.added + report.updated,
        Err(_) => 0,
    }
}

fn scope_allows(note_scope: &str, caller: Option<&str>) -> bool {
    let note_scope = note_scope.trim();
    match caller {
        None => true,
        Some(bot) => note_scope.is_empty() || note_scope == bot,
    }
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

fn strip_list_prefix(line: &str) -> &str {
    let s = line.trim_start_matches(['-', '*', '•']).trim_start();
    if let Some(idx) = s.find(". ") {
        if idx > 0 && idx <= 3 && s[..idx].chars().all(|c| c.is_ascii_digit()) {
            return s[idx + 2..].trim_start();
        }
    }
    s
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let ch = text[i..].chars().next().unwrap_or(' ');
        let step = ch.len_utf8();
        if matches!(ch, '.' | '!' | '?') && (i + step >= bytes.len() || text[i + step..].starts_with(char::is_whitespace)) {
            let chunk = text[start..=i].trim();
            if !chunk.is_empty() {
                out.push(chunk.to_string());
            }
            start = i + step;
        }
        i += step;
    }
    if start < text.len() {
        let tail = text[start..].trim();
        if !tail.is_empty() {
            out.push(tail.to_string());
        }
    }
    out
}

fn is_durable_candidate(text: &str) -> bool {
    let t = text.trim();
    if t.chars().count() < 14 || t.ends_with('?') {
        return false;
    }
    embed::tokenize(t).len() >= 3
}

fn first_mention(text: &str) -> Option<String> {
    for part in text.split_whitespace() {
        if let Some(rest) = part.strip_prefix('@') {
            let name: String = rest.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-').collect();
            if !name.is_empty() {
                return Some(format!("@{name}"));
            }
        }
    }
    None
}

fn infer_title(fact: &str, heading: Option<&str>) -> String {
    if let Some((left, right)) = fact.split_once(':') {
        let key = left.trim();
        if key.chars().count() >= 2 && key.chars().count() <= 48 && !right.trim().is_empty() && !key.contains("://") && !key.eq_ignore_ascii_case("http") && !key.eq_ignore_ascii_case("https") {
            return key.to_string();
        }
    }
    let words: Vec<&str> = fact.split_whitespace().take(6).collect();
    let snippet = words.join(" ").trim_end_matches([',', '.', ';', ':']).to_string();
    if let Some(h) = heading.map(str::trim).filter(|h| !h.is_empty()) {
        if snippet.to_lowercase().contains(&h.to_lowercase()) {
            return clip_chars(&snippet, 58);
        }
        return clip_chars(&format!("{h}: {snippet}"), 64);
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

fn normalize_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn json_array_slice(raw: &str) -> Option<&str> {
    let start_arr = raw.find('[');
    let start_obj = raw.find('{');
    match (start_arr, start_obj) {
        (Some(a), Some(o)) if o < a => raw.rfind('}').filter(|&end| end > o).map(|end| &raw[o..=end]),
        (Some(a), _) => raw.rfind(']').filter(|&end| end > a).map(|end| &raw[a..=end]),
        (None, Some(o)) => raw.rfind('}').filter(|&end| end > o).map(|end| &raw[o..=end]),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db;

    fn temp_conn() -> (std::path::PathBuf, Connection) {
        let dir = std::env::temp_dir().join(nid("ronicext"));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conn = db::open(&dir.join("state.db")).unwrap();
        db::migrate(&conn).unwrap();
        (dir, conn)
    }

    #[test]
    fn extract_parses_bullets_headings_and_json_fences() {
        let md = "## Database\n- Postgres port: Always connect via port 5433 with [[PgBouncer]].\n- What should we deploy tonight?";
        let local = extract_local_facts(md);
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].title, "Postgres port");
        assert_eq!(local[0].links, vec!["PgBouncer".to_string()]);

        let llm = "```json\n[{\"title\":\"Deploy rule\",\"content\":\"Run cargo test before release tags.\",\"links\":[\"Cargo\"]}]\n```";
        let parsed = parse_llm_facts(llm);
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].title, "Deploy rule");
        assert_eq!(parsed[0].links, vec!["Cargo".to_string()]);
    }

    #[test]
    fn consolidate_dedups_and_explicit_turn_saves_rules() {
        let (dir, conn) = temp_conn();
        let facts = extract_local_facts("Database host: Always use localhost:5433 for Postgres tests.");
        let first = consolidate_facts(&conn, &facts, "extract", None).unwrap();
        assert_eq!(first.added, 1);

        let dup = consolidate_facts(&conn, &facts, "extract", None).unwrap();
        assert_eq!(dup.added, 0);
        assert_eq!(dup.skipped, 1);

        let saved = consolidate_explicit_turn(&conn, "Remember that pnpm is preferred over npm in this repo.", "bot_default");
        assert_eq!(saved, 1);
        let hits = router::search_notes_for(&conn, "pnpm repo", Some("bot_default"), 5);
        assert!(!hits.is_empty());
        assert!(hits.iter().any(|h| h.content.contains("pnpm")));

        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
    }
}
