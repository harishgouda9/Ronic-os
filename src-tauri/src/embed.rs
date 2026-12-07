use crate::textutil::hash_token;

pub const DIM: usize = 256;

fn is_glue(token: &str) -> bool {
    matches!(
        token,
        "an" | "as"
            | "at"
            | "be"
            | "by"
            | "do"
            | "for"
            | "if"
            | "in"
            | "is"
            | "it"
            | "no"
            | "of"
            | "on"
            | "or"
            | "so"
            | "to"
            | "up"
            | "we"
            | "the"
            | "and"
            | "are"
            | "but"
            | "was"
            | "you"
            | "our"
            | "this"
            | "that"
            | "with"
            | "from"
            | "have"
            | "will"
    )
}

pub fn stem_token(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    let len = chars.len();
    if len <= 4 {
        return token.to_string();
    }
    if token.ends_with("ies") && len >= 6 {
        let mut base: String = chars[..len - 3].iter().collect();
        base.push('y');
        return base;
    }
    for suffix in ["ing", "ed", "es"] {
        if let Some(stem) = token.strip_suffix(suffix) {
            if stem.chars().count() >= 3 {
                return stem.to_string();
            }
        }
    }
    if token.ends_with('e') && !token.ends_with("ee") {
        return chars[..len - 1].iter().collect();
    }
    if token.ends_with('s') && !token.ends_with("ss") {
        let base: String = chars[..len - 1].iter().collect();
        if base.ends_with('e') && base.chars().count() >= 5 && !base.ends_with("ee") {
            let bchars: Vec<char> = base.chars().collect();
            return bchars[..bchars.len() - 1].iter().collect();
        }
        return base;
    }
    token.to_string()
}

pub fn tokenize(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(|part| part.to_lowercase())
        .filter(|part| part.chars().count() >= 2)
        .collect()
}

pub fn query_terms(text: &str) -> Vec<String> {
    let mut terms = Vec::new();
    for tok in tokenize(text) {
        if is_glue(&tok) {
            continue;
        }
        if !terms.contains(&tok) {
            terms.push(tok);
        }
    }
    if terms.is_empty() {
        for tok in tokenize(text) {
            if !terms.contains(&tok) {
                terms.push(tok);
            }
        }
    }
    terms
}

fn add_feature(v: &mut [f32], key: &str, weight: f32) {
    let h = hash_token(key);
    let idx = (h as usize) % DIM;
    let sign = if h & 1 == 0 { 1.0 } else { -1.0 };
    v[idx] += sign * weight;
}

pub fn note_text(title: &str, content: &str, links: &[String]) -> String {
    let title = title.trim();
    let content = content.trim();
    let mut out = String::new();
    if !title.is_empty() {
        out.push_str(title);
        out.push('\n');
        out.push_str(title);
    }
    if !links.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(&links.join(" "));
    }
    if !content.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str(content);
    }
    out
}

pub fn lexical_overlap(terms: &[String], title: &str, links: &[String], content: &str) -> f32 {
    if terms.is_empty() {
        return 0.0;
    }
    let title_toks: Vec<(String, String)> = tokenize(title).into_iter().map(|t| { let s = stem_token(&t); (t, s) }).collect();
    let link_text = links.join(" ");
    let link_toks: Vec<(String, String)> = tokenize(&link_text).into_iter().map(|t| { let s = stem_token(&t); (t, s) }).collect();
    let body_toks: Vec<(String, String)> = tokenize(content).into_iter().map(|t| { let s = stem_token(&t); (t, s) }).collect();
    let mut total = 0.0f32;
    let mut max_possible = 0.0f32;
    for q in terms {
        let q_stem = stem_token(q);
        let q_len = q.chars().count();
        max_possible += 1.5;
        let matches_pair = |(t, s): &(String, String)| -> f32 {
            if t == q {
                1.0
            } else if s == &q_stem && q_stem.chars().count() >= 3 {
                0.85
            } else if q_len >= 4 && (t.starts_with(q.as_str()) || q.starts_with(t.as_str())) && t.chars().count() >= 4 {
                0.6
            } else {
                0.0
            }
        };
        let in_title = title_toks.iter().map(matches_pair).fold(0.0f32, f32::max);
        let in_links = link_toks.iter().map(matches_pair).fold(0.0f32, f32::max);
        let in_body = body_toks.iter().map(matches_pair).fold(0.0f32, f32::max);
        let hit = (in_title * 1.5).max(in_links * 1.25).max(in_body);
        total += hit;
    }
    (total / max_possible).min(1.0)
}

pub fn embed(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; DIM];
    let mut prev_content: Option<String> = None;
    for token in tokenize(text) {
        let base_weight = if is_glue(&token) { 0.2 } else { 1.0 };
        add_feature(&mut v, &token, base_weight);
        let stem = stem_token(&token);
        if stem != token {
            add_feature(&mut v, &format!("s:{stem}"), base_weight * 0.65);
        }
        let chars: Vec<char> = token.chars().collect();
        if chars.len() >= 4 && !is_glue(&token) {
            let cap = chars.len().min(14);
            for win in chars[..cap].windows(3) {
                let gram: String = win.iter().collect();
                add_feature(&mut v, &format!("g:{gram}"), 0.28);
            }
        }
        if !is_glue(&token) {
            if let Some(prev) = prev_content.replace(token.clone()) {
                add_feature(&mut v, &format!("b:{prev}_{token}"), 0.5);
            }
        }
    }
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        for x in &mut v {
            *x /= norm;
        }
    }
    v
}

pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similar_notes_rank_above_unrelated() {
        let auth = embed("jwt session token rotation auth refactor");
        let near = embed("rotate the jwt session token");
        let far = embed("sourdough starter hydration bake");
        assert!(cosine(&auth, &near) > cosine(&auth, &far));
    }

    #[test]
    fn stem_short_technical_terms_and_titles_match() {
        let doc = note_text("SQLite WAL db", "Enable local caching on UI boot", &["Tauri".into()]);
        let doc_vec = embed(&doc);
        let query_vec = embed("cache sqlite db ui");
        let far_vec = embed("kubernetes terraform helm");
        assert!(cosine(&doc_vec, &query_vec) > 0.2, "expected stemmed/short token match");
        assert!(cosine(&doc_vec, &query_vec) > cosine(&doc_vec, &far_vec));
        let terms = query_terms("cache sqlite ui");
        assert!(lexical_overlap(&terms, "SQLite WAL db", &["Tauri".into()], "Enable caching on UI") > 0.7);
    }
}
