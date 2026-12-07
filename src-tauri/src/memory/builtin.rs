use crate::db;
use crate::embed::{self, cosine};
#[cfg(test)]
use crate::error::Result;
use crate::util::now_ms;
use rusqlite::{params, Connection};
use std::collections::{HashMap, HashSet};

pub struct RankedNote {
    pub id: String,
    pub title: String,
    pub content: String,
    pub scope: String,
    pub wikilinks: Vec<String>,
    pub score: f32,
}

pub fn ensure_fresh_embeddings(conn: &Connection) {
    let ver = db::kv_get(conn, "memory_embed_v").ok().flatten();
    if ver.as_deref() == Some("2") {
        return;
    }
    let edges = edge_targets_map(conn);
    let rows: Vec<(String, String, String, String)> = conn
        .prepare("SELECT id, title, content_markdown, wikilinks_json FROM memory_items WHERE invalid_at IS NULL")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
                .map(|r| r.flatten().collect())
        })
        .unwrap_or_default();
    for (id, title, body, links_raw) in rows {
        let mut links: Vec<String> = serde_json::from_str(&links_raw).unwrap_or_default();
        if let Some(extra) = edges.get(&id) {
            links.extend(extra.iter().cloned());
        }
        let emb = embed::embed(&embed::note_text(&title, &body, &links));
        if let Ok(json) = serde_json::to_string(&emb) {
            let _ = conn.execute(
                "INSERT INTO memory_embeddings (memory_id, embedding_json) VALUES (?1,?2) ON CONFLICT(memory_id) DO UPDATE SET embedding_json=excluded.embedding_json",
                params![id, json],
            );
        }
    }
    let _ = db::kv_set(conn, "memory_embed_v", "2");
}

pub fn prompt_block(conn: &Connection, prompt: &str, engine_id: &str, bot_id: Option<&str>) -> String {
    let trimmed = prompt.trim();
    if trimmed.is_empty() {
        return "No matching vault notes for this turn.".into();
    }
    let ranked = rank_notes(conn, trimmed, engine_id, bot_id, true, 4, 0.14);
    if ranked.is_empty() {
        return "No matching vault notes for this turn.".into();
    }
    let mut lines: Vec<String> = ranked
        .iter()
        .map(|note| {
            let tag = if note.scope.is_empty() { String::new() } else { " [bot]".to_string() };
            format!("- {}{}: {}", note.title, tag, clip(&note.content, 200))
        })
        .collect();
    let hop_lines = graph_context_lines(conn, &ranked, bot_id);
    if !hop_lines.is_empty() {
        lines.push("Related graph context:".into());
        lines.extend(hop_lines);
    }
    lines.join("\n")
}

/// Rank active saved notes with hybrid lexical + subword-embedding + scope + recency scoring.
pub fn search_notes(conn: &Connection, query: &str, engine_id: &str, bot_id: Option<&str>, limit: usize) -> Vec<RankedNote> {
    rank_notes(conn, query, engine_id, bot_id, bot_id.is_some(), limit, 0.06)
}

pub(crate) fn rank_notes(
    conn: &Connection,
    query: &str,
    engine_id: &str,
    bot_id: Option<&str>,
    strict_scope: bool,
    limit: usize,
    min_score: f32,
) -> Vec<RankedNote> {
    let query = query.trim();
    if query.is_empty() || limit == 0 {
        return Vec::new();
    }
    ensure_fresh_embeddings(conn);
    let q_emb = embed::embed(query);
    let q_terms = embed::query_terms(query);
    let caller = bot_id.map(str::trim).filter(|id| !id.is_empty()).unwrap_or("");
    let edges = edge_targets_map(conn);
    let synced_pattern = format!("%\"{}\"%", engine_id.replace('%', "\\%").replace('_', "\\_"));
    let sql = if strict_scope {
        "SELECT m.id, m.title, m.content_markdown, COALESCE(m.scoped_bot_id, ''), m.wikilinks_json, m.updated_at, COALESCE(e.embedding_json, '') \
         FROM memory_items m LEFT JOIN memory_embeddings e ON e.memory_id = m.id \
         WHERE m.invalid_at IS NULL AND (m.engine_origin=?1 OR m.sync_json LIKE ?2 ESCAPE '\\') AND (m.scoped_bot_id IS NULL OR m.scoped_bot_id='' OR m.scoped_bot_id=?3)"
    } else {
        "SELECT m.id, m.title, m.content_markdown, COALESCE(m.scoped_bot_id, ''), m.wikilinks_json, m.updated_at, COALESCE(e.embedding_json, '') \
         FROM memory_items m LEFT JOIN memory_embeddings e ON e.memory_id = m.id \
         WHERE m.invalid_at IS NULL AND (m.engine_origin=?1 OR m.sync_json LIKE ?2 ESCAPE '\\')"
    };
    let mut stmt = match conn.prepare(sql) {
        Ok(stmt) => stmt,
        Err(_) => return Vec::new(),
    };
    let mapper = |row: &rusqlite::Row<'_>| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
            row.get::<_, String>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, String>(6)?,
        ))
    };
    let rows: Vec<_> = if strict_scope {
        stmt.query_map(params![engine_id, synced_pattern, caller], mapper).map(|r| r.flatten().collect()).unwrap_or_default()
    } else {
        stmt.query_map(params![engine_id, synced_pattern], mapper).map(|r| r.flatten().collect()).unwrap_or_default()
    };
    let now = now_ms();
    let mut ranked = Vec::new();
    for (id, title, content, scope, links_raw, updated_at, emb_json) in rows {
        let wikilinks: Vec<String> = serde_json::from_str(&links_raw).unwrap_or_default();
        let mut combined_links = wikilinks.clone();
        if let Some(extra) = edges.get(&id) {
            combined_links.extend(extra.iter().cloned());
        }
        let emb: Vec<f32> = if emb_json.trim().is_empty() {
            embed::embed(&embed::note_text(&title, &content, &combined_links))
        } else {
            serde_json::from_str(&emb_json).unwrap_or_else(|_| embed::embed(&embed::note_text(&title, &content, &combined_links)))
        };
        let cos = cosine(&q_emb, &emb).max(0.0);
        let lex = embed::lexical_overlap(&q_terms, &title, &combined_links, &content);
        if lex == 0.0 && cos < 0.08 {
            continue;
        }
        let scope_boost = if !caller.is_empty() && scope == caller { 0.06 } else { 0.0 };
        let age_days = ((now.saturating_sub(updated_at)).max(0) as f32) / 86_400_000.0;
        let recency = (1.0 / (1.0 + age_days / 14.0)) * 0.03;
        let score = (0.52 * cos + 0.48 * lex + scope_boost + recency).min(1.0);
        if score < min_score {
            continue;
        }
        ranked.push(RankedNote { id, title, content, scope, wikilinks, score });
    }
    ranked.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    ranked.truncate(limit);
    ranked
}

fn edge_targets_map(conn: &Connection) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let Ok(mut stmt) = conn.prepare("SELECT memory_id, target FROM memory_edges") else {
        return map;
    };
    if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))) {
        for (id, target) in rows.flatten() {
            map.entry(id).or_default().push(target);
        }
    }
    map
}

fn graph_context_lines(conn: &Connection, hits: &[RankedNote], bot_id: Option<&str>) -> Vec<String> {
    let caller = bot_id.map(str::trim).filter(|id| !id.is_empty()).unwrap_or("");
    let hit_ids: HashSet<&str> = hits.iter().map(|h| h.id.as_str()).collect();
    let hit_titles: HashSet<String> = hits.iter().map(|h| h.title.to_lowercase()).collect();
    let mut lines = Vec::new();
    let mut seen = HashSet::new();

    for hit in hits {
        if lines.len() >= 3 {
            break;
        }
        let mut edges: Vec<(String, String)> = conn
            .prepare("SELECT relation, target FROM memory_edges WHERE memory_id=?1 ORDER BY updated_at DESC LIMIT 6")
            .and_then(|mut s| s.query_map(params![hit.id], |r| Ok((r.get(0)?, r.get(1)?))).map(|r| r.flatten().collect()))
            .unwrap_or_default();
        for link in &hit.wikilinks {
            edges.push(("LINKS".into(), link.clone()));
        }
        for (relation, target) in edges {
            if lines.len() >= 3 {
                break;
            }
            let target_lower = target.trim().to_lowercase();
            if target_lower.is_empty() || hit_titles.contains(&target_lower) {
                continue;
            }
            let linked = linked_note_excerpt(conn, &target, caller);
            if let Some((ref linked_id, _)) = linked {
                if hit_ids.contains(linked_id.as_str()) {
                    continue;
                }
            }
            let dedupe = format!("{}|{}|{}", hit.title.to_lowercase(), relation.to_lowercase(), target_lower);
            if !seen.insert(dedupe) {
                continue;
            }
            if let Some((_, excerpt)) = linked {
                lines.push(format!("- ({}) —[{relation}]→ {target}: {excerpt}", hit.title));
            } else {
                lines.push(format!("- ({}) —[{relation}]→ {target}", hit.title));
            }
        }
        let incoming: Vec<(String, String, String)> = conn
            .prepare(
                "SELECT m.id, m.title, e.relation FROM memory_edges e JOIN memory_items m ON m.id = e.memory_id \
                 WHERE m.invalid_at IS NULL AND lower(e.target)=lower(?1) AND (m.scoped_bot_id IS NULL OR m.scoped_bot_id='' OR m.scoped_bot_id=?2) LIMIT 4",
            )
            .and_then(|mut s| s.query_map(params![hit.title, caller], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map(|r| r.flatten().collect()))
            .unwrap_or_default();
        for (src_id, src_title, relation) in incoming {
            if lines.len() >= 3 || hit_ids.contains(src_id.as_str()) {
                continue;
            }
            let dedupe = format!("{}|{}|{}", src_title.to_lowercase(), relation.to_lowercase(), hit.title.to_lowercase());
            if !seen.insert(dedupe) {
                continue;
            }
            if let Some((_, excerpt)) = linked_note_excerpt(conn, &src_title, caller) {
                lines.push(format!("- ({src_title}) —[{relation}]→ ({}): {excerpt}", hit.title));
            }
        }
    }
    lines
}

fn linked_note_excerpt(conn: &Connection, title: &str, caller: &str) -> Option<(String, String)> {
    conn.query_row(
        "SELECT id, content_markdown FROM memory_items WHERE invalid_at IS NULL AND lower(title)=lower(?1) AND (scoped_bot_id IS NULL OR scoped_bot_id='' OR scoped_bot_id=?2) ORDER BY CASE WHEN scoped_bot_id=?2 THEN 0 ELSE 1 END, updated_at DESC LIMIT 1",
        params![title, caller],
        |row| Ok((row.get::<_, String>(0)?, clip(&row.get::<_, String>(1)?, 140))),
    )
    .ok()
}

fn clip(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if out.chars().count() >= limit {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
pub fn count(conn: &Connection, table: &str) -> Result<i64> {
    let sql = match table {
        "memory_items" => "SELECT COUNT(*) FROM memory_items",
        "memory_embeddings" => "SELECT COUNT(*) FROM memory_embeddings",
        "memory_events" => "SELECT COUNT(*) FROM memory_events",
        _ => return Ok(0),
    };
    Ok(conn.query_row(sql, [], |row| row.get(0))?)
}

#[cfg(test)]
pub fn event_count(conn: &Connection, op: &str) -> Result<i64> {
    Ok(conn.query_row("SELECT COUNT(*) FROM memory_events WHERE op=?1", params![op], |row| row.get(0))?)
}
