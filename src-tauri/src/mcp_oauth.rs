//! OAuth discovery for the public MCP alias.
//!
//! ChatGPT and Claude fill the rest of a custom connector only after the MCP
//! URL answers with protected-resource metadata and an authorization server
//! that does PKCE. A 405 or a bare 401 leaves the form half empty and the
//! connector never finishes.

use crate::util::{now_ms, product_home, secret_eq};
use crate::peer_tasks::Caller;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

const CODE_TTL_MS: i64 = 300_000;
const TOKEN_TTL_SECS: i64 = 3600;
const REFRESH_TTL_MS: i64 = 90 * 24 * 3600_000;
const CONSENT_MS: i64 = 10 * 60_000;
const CHATGPT_CLIENT: &str = "https://chatgpt.com/oauth/client.json";
const CHATGPT_CALLBACK: &str = "https://chatgpt.com/connector_platform_oauth_redirect";

#[derive(Clone, PartialEq)]
struct Request {
    challenge: String,
    redirect: String,
    client_id: String,
    scope: String,
    issuer: String,
    state: String,
}

struct Held {
    ticket: String,
    request: Request,
    decision: Option<bool>,
    expires: i64,
}

pub struct Store {
    db: Connection,
    codes: HashMap<String, (Request, i64)>,
    held: Vec<Held>,
}

impl Store {
    fn new(db: Connection) -> rusqlite::Result<Self> {
        db.execute_batch(
            "PRAGMA foreign_keys=ON;
        CREATE TABLE IF NOT EXISTS clients (
            id TEXT PRIMARY KEY, issuer TEXT NOT NULL, redirects TEXT NOT NULL,
            method TEXT NOT NULL, secret_hash TEXT NOT NULL, touched INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS grants (
            access_hash TEXT PRIMARY KEY, refresh_hash TEXT NOT NULL UNIQUE, client TEXT NOT NULL,
            issuer TEXT NOT NULL, scope TEXT NOT NULL, access_until INTEGER NOT NULL, refresh_until INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS mesh_principals (
            access_hash TEXT PRIMARY KEY REFERENCES grants(access_hash) ON UPDATE CASCADE ON DELETE CASCADE,
            peer_id TEXT NOT NULL UNIQUE
        );",
        )?;
        Ok(Self {
            db,
            codes: HashMap::new(),
            held: Vec::new(),
        })
    }

    fn prune(&mut self) {
        let now = now_ms();
        self.held.retain(|held| held.expires > now);
        self.codes.retain(|_, (_, expires)| *expires > now);
    }

    fn approved_callback_hosts(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.db.prepare(
            "SELECT DISTINCT callback.value FROM grants
             LEFT JOIN clients ON clients.id=grants.client AND clients.issuer=grants.issuer
             CROSS JOIN json_each(CASE WHEN grants.client=?1 THEN json_array(?2) ELSE clients.redirects END) AS callback
             WHERE grants.refresh_until>?3 ORDER BY callback.value LIMIT 32",
        )?;
        let rows = stmt.query_map(params![CHATGPT_CLIENT, CHATGPT_CALLBACK, now_ms()], |row| {
            row.get::<_, String>(0).map(|uri| redirect_host(&uri))
        })?;
        let mut hosts = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        hosts.sort();
        hosts.dedup();
        Ok(hosts)
    }

    fn peer(&self, access_hash: &str, issuer: &str) -> rusqlite::Result<Option<Caller>> {
        let grant = self.db.query_row(
            "SELECT g.client, c.redirects FROM grants g LEFT JOIN clients c ON c.id=g.client AND c.issuer=g.issuer
             WHERE g.access_hash=?1 AND g.issuer=?2 AND g.access_until>?3",
            params![access_hash, issuer, now_ms()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
        ).optional()?;
        let Some((client, redirects)) = grant else { return Ok(None) };
        self.db.execute(
            "INSERT OR IGNORE INTO mesh_principals VALUES (?1, 'peer_' || lower(hex(randomblob(16))))",
            [access_hash],
        )?;
        let id = self.db.query_row("SELECT peer_id FROM mesh_principals WHERE access_hash=?1", [access_hash], |row| row.get(0))?;
        let app = if client == CHATGPT_CLIENT {
            Some("chatgpt_web".into())
        } else {
            let hosts: std::collections::BTreeSet<_> = redirects
                .and_then(|value| serde_json::from_str::<Vec<String>>(&value).ok())
                .unwrap_or_default().iter().map(|uri| redirect_host(uri)).collect();
            if hosts.len() == 1 {
                hosts.first().and_then(|host| crate::mcp_acp_automesh::external_app_for_host(host)).map(str::to_owned)
            } else {
                None
            }
        };
        Ok(Some(Caller { id, app }))
    }
}

pub fn store() -> Result<&'static Mutex<Store>, String> {
    static STORE: OnceLock<Mutex<Store>> = OnceLock::new();
    if let Some(store) = STORE.get() {
        return Ok(store);
    }
    let db = Connection::open(product_home().join("mcp-oauth.sqlite3"))
        .and_then(Store::new)
        .map_err(|error| format!("Could not open the local MCP authorization database: {error}"))?;
    Ok(STORE.get_or_init(|| Mutex::new(db)))
}

pub(crate) fn approved_callback_hosts() -> Result<Vec<String>, String> {
    store()?.lock().unwrap_or_else(|err| err.into_inner()).approved_callback_hosts().map_err(|error| error.to_string())
}

pub(crate) fn peer_active(id: &str) -> bool {
    if matches!(id, "desktop" | "local_mcp") {
        return true;
    }
    if !id.strip_prefix("peer_").is_some_and(|key| key.len() == 32 && key.bytes().all(|byte| byte.is_ascii_hexdigit())) {
        return false;
    }
    store().ok().is_some_and(|store| {
        let store = store.lock().unwrap_or_else(|err| err.into_inner());
        store.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM mesh_principals p JOIN grants g USING(access_hash)
             WHERE p.peer_id=?1 AND g.refresh_until>?2)",
            params![id, now_ms()], |row| row.get::<_, bool>(0),
        ).unwrap_or(false)
    })
}

#[derive(Serialize)]
pub struct Consent {
    ticket: String,
    host: String,
    redirect: String,
}

pub fn pending_consent() -> Result<Vec<Consent>, String> {
    let mut guard = store()?.lock().unwrap_or_else(|err| err.into_inner());
    guard.prune();
    Ok(guard
        .held
        .iter()
        .filter(|held| held.decision.is_none())
        .map(|held| Consent {
            ticket: held.ticket.clone(),
            host: redirect_host(&held.request.redirect),
            redirect: held.request.redirect.clone(),
        })
        .collect())
}

pub fn decide_consent(ticket: &str, approved: bool) -> Result<String, String> {
    decide(store()?, ticket, approved)
}

fn decide(store: &Mutex<Store>, ticket: &str, approved: bool) -> Result<String, String> {
    let mut guard = store.lock().unwrap_or_else(|err| err.into_inner());
    guard.prune();
    let held = guard
        .held
        .iter_mut()
        .find(|held| held.ticket == ticket && held.decision.is_none())
        .ok_or("This request has expired or was already reviewed. Start the connector again.")?;
    held.decision = Some(approved);
    Ok(redirect_host(&held.request.redirect))
}

pub struct Reply {
    pub status: u16,
    pub content_type: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Authorized POST /mcp. The caller runs the JSON-RPC handler.
    pub rpc: bool,
    caller: Option<Caller>,
}

pub(crate) fn serve_http(
    stream: &mut std::net::TcpStream,
    store: &Mutex<Store>,
    call: impl Fn(&Caller, &str, &Value) -> Result<Value, String>,
) -> bool {
    use crate::workspace_bridge::{mcp_response, read_mcp_request, write_response_extra};
    let Some((head, headers, body)) = read_mcp_request(stream) else {
        return false;
    };
    let mut parts = head.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("/");
    let mut reply = dispatch(store, method, target, &headers, &body);
    if let Some(caller) = &reply.caller {
        (reply.status, reply.body) = mcp_response(&headers, &body, |name, args| call(caller, name, args));
        reply.content_type = "application/json";
    }
    let sent = write_response_extra(
        stream,
        reply.status,
        reply.content_type,
        if method == "HEAD" { &[] } else { &reply.body },
        &reply.headers,
    );
    sent.is_ok() && reply.rpc && reply.status == 200
}

pub fn dispatch(store: &Mutex<Store>, method: &str, target: &str, headers: &[(String, String)], body: &[u8]) -> Reply {
    let origin = public_origin(headers, crate::tunnel::public_site_origin().as_deref());
    let path = path_only(target);
    if method == "OPTIONS" {
        return empty(204);
    }
    match (method, path) {
        ("GET" | "HEAD", "/.well-known/oauth-protected-resource" | "/.well-known/oauth-protected-resource/mcp") => protected(&origin),
        (
            "GET" | "HEAD",
            "/.well-known/oauth-authorization-server" | "/.well-known/oauth-authorization-server/mcp" | "/.well-known/openid-configuration",
        ) => metadata(&origin),
        ("POST", "/register") => register(store, body, &origin),
        ("GET", "/authorize") => authorize(store, target, &origin),
        ("GET", "/oauth/pending") => pending_poll(store, target, &origin),
        ("POST", "/token" | "/revoke") => token_endpoint(store, headers, body, &origin, path),
        (_, "/mcp") => {
            let bearer = header(headers, "authorization")
                .and_then(|value| value.split_once(' '))
                .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
                .map(|(_, token)| token.trim())
                .unwrap_or("");
            if !crate::workspace_bridge::mcp_origin_allowed(headers, &origin) {
                return oauth_error(403, "invalid_origin");
            }
            if bearer.is_empty() {
                return unauthorized(&origin, false);
            }
            let caller = {
                let guard = store.lock().unwrap_or_else(|err| err.into_inner());
                match guard.peer(&hash(bearer), &origin) {
                    Ok(Some(caller)) => caller,
                    Ok(None) => return unauthorized(&origin, true),
                    Err(_) => return oauth_error(503, "temporarily_unavailable"),
                }
            };
            if method != "POST" {
                return json_reply(405, json!({"error":"use POST"}), vec![("Allow".into(), "POST, OPTIONS".into())]);
            }
            Reply { rpc: true, caller: Some(caller), ..empty(200) }
        }
        _ => json_reply(404, json!({"error": "not found"}), Vec::new()),
    }
}

fn protected(origin: &str) -> Reply {
    json_reply(
        200,
        json!({
            "resource": format!("{origin}/mcp"),
            "authorization_servers": [origin],
            "bearer_methods_supported": ["header"],
            "scopes_supported": ["ronic", "offline_access"]
        }),
        Vec::new(),
    )
}

fn metadata(origin: &str) -> Reply {
    json_reply(
        200,
        json!({
            "issuer": origin,
            "authorization_endpoint": format!("{origin}/authorize"),
            "token_endpoint": format!("{origin}/token"),
            "registration_endpoint": format!("{origin}/register"),
            "revocation_endpoint": format!("{origin}/revoke"),
            "response_types_supported": ["code"],
            "grant_types_supported": ["authorization_code", "refresh_token"],
            "code_challenge_methods_supported": ["S256"],
            "token_endpoint_auth_methods_supported": ["none", "client_secret_basic", "client_secret_post"],
            "authorization_response_iss_parameter_supported": true,
            "scopes_supported": ["ronic", "offline_access"]
        }),
        Vec::new(),
    )
}

fn register(store: &Mutex<Store>, body: &[u8], origin: &str) -> Reply {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return oauth_error(400, "invalid_client_metadata");
    };
    let Some(uris) = value.get("redirect_uris").and_then(Value::as_array) else {
        return oauth_error(400, "invalid_redirect_uri");
    };
    if uris.is_empty() || uris.len() > 16 || !uris.iter().all(|uri| uri.as_str().is_some_and(redirect_allowed)) {
        return json_reply(
            400,
            json!({"error":"invalid_redirect_uri","error_description":"Register an approved HTTPS callback or a native loopback URI. For another web client, the desktop owner can add its exact callback to RONIC_MCP_REDIRECT_URIS."}),
            Vec::new(),
        );
    }
    let method = value
        .get("token_endpoint_auth_method")
        .and_then(Value::as_str)
        .unwrap_or("client_secret_basic");
    if !matches!(method, "none" | "client_secret_basic" | "client_secret_post") {
        return oauth_error(400, "invalid_client_metadata");
    }
    let id = random_hex(16);
    let secret = random_hex(32);
    if id.is_empty() || secret.is_empty() {
        return oauth_error(500, "server_error");
    }
    let guard = store.lock().unwrap_or_else(|err| err.into_inner());
    let now = now_ms();
    let saved = (|| -> rusqlite::Result<usize> {
        guard.db.execute("DELETE FROM grants WHERE refresh_until<=?1", [now])?;
        guard.db.execute(
            "DELETE FROM clients WHERE touched<?1 AND id NOT IN (SELECT client FROM grants)",
            [now - REFRESH_TTL_MS],
        )?;
        guard.db.execute(
            "INSERT INTO clients SELECT ?1,?2,?3,?4,?5,?6 WHERE (SELECT COUNT(*) FROM clients)<4096",
            params![
                id,
                origin,
                value["redirect_uris"].to_string(),
                method,
                if method == "none" { String::new() } else { hash(&secret) },
                now
            ],
        )
    })();
    if !matches!(saved, Ok(1)) {
        return oauth_error(503, "temporarily_unavailable");
    }
    let mut result = json!({
        "client_id":id, "client_id_issued_at":now / 1000, "token_endpoint_auth_method":method,
        "grant_types":["authorization_code","refresh_token"], "response_types":["code"], "redirect_uris":uris
    });
    if method != "none" {
        result["client_secret"] = json!(secret);
        result["client_secret_expires_at"] = json!(0);
    }
    json_reply(201, result, Vec::new())
}

fn authorize(store: &Mutex<Store>, target: &str, origin: &str) -> Reply {
    let query = form_map(target.split_once('?').map(|(_, query)| query).unwrap_or(""));
    let get = |key| query.get(key).map(String::as_str).unwrap_or("");
    let redirect = get("redirect_uri");
    let client_id = get("client_id");
    let challenge = get("code_challenge");
    if get("response_type") != "code"
        || get("code_challenge_method") != "S256"
        || challenge.len() != 43
        || !challenge.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        || get("state").len() > 2048
    {
        return oauth_error(400, "invalid_request");
    }
    if !redirect_allowed(redirect) {
        return oauth_error(400, "invalid_redirect_uri");
    }
    let issuer = if local_origin(origin) && crate::tunnel::public_site_origin().is_some_and(|site| get("resource") == format!("{site}/mcp"))
    {
        get("resource").trim_end_matches("/mcp")
    } else {
        origin
    };
    if !get("resource").is_empty() && get("resource") != format!("{issuer}/mcp") {
        return oauth_error(400, "invalid_target");
    }
    let scope = if get("scope").is_empty() { "ronic" } else { get("scope") };
    if !scope.split_whitespace().any(|s| s == "ronic") || !scope.split_whitespace().all(|s| matches!(s, "ronic" | "offline_access")) {
        return oauth_error(400, "invalid_scope");
    }
    let mut guard = store.lock().unwrap_or_else(|err| err.into_inner());
    // Pin ChatGPT's published public-client identity and callback without fetching user-supplied URLs.
    let registered = if client_id == CHATGPT_CLIENT {
        Ok(Some(json!([CHATGPT_CALLBACK]).to_string()))
    } else {
        guard.db.query_row(
            "SELECT redirects FROM clients WHERE id=?1 AND issuer=?2",
            params![client_id, issuer],
            |row| row.get::<_, String>(0),
        ).optional()
    };
    let uris = match registered {
        Ok(Some(uris)) => uris,
        Ok(None) => {
            return json_reply(
                400,
                json!({"error":"invalid_client","error_description":"Reconnect this app using automatic client registration."}),
                Vec::new(),
            )
        }
        Err(_) => return oauth_error(503, "temporarily_unavailable"),
    };
    if !serde_json::from_str::<Vec<String>>(&uris).is_ok_and(|uris| uris.iter().any(|uri| redirect_matches(uri, redirect))) {
        return oauth_error(400, "invalid_redirect_uri");
    }
    let request = Request {
        challenge: challenge.into(),
        redirect: redirect.into(),
        client_id: client_id.into(),
        scope: scope.into(),
        issuer: issuer.into(),
        state: get("state").into(),
    };
    guard.prune();
    if let Some(held) = guard.held.iter().find(|held| held.request == request) {
        return pending_page(held);
    }
    if guard.held.len() >= 32 {
        return oauth_error(429, "temporarily_unavailable");
    }
    let ticket = random_hex(16);
    if ticket.is_empty() {
        return oauth_error(500, "server_error");
    }
    let held = Held {
        ticket,
        request,
        decision: None,
        expires: now_ms() + CONSENT_MS,
    };
    let reply = pending_page(&held);
    guard.held.push(held);
    reply
}

fn pending_poll(store: &Mutex<Store>, target: &str, origin: &str) -> Reply {
    let query = form_map(target.split_once('?').map(|(_, query)| query).unwrap_or(""));
    let ticket = query.get("ticket").map(String::as_str).unwrap_or("");
    let mut guard = store.lock().unwrap_or_else(|err| err.into_inner());
    guard.prune();
    let Some(pos) = guard.held.iter().position(|h| {
        secret_eq(&h.ticket, ticket)
            && (h.request.issuer == origin
                || local_origin(origin) && crate::tunnel::public_site_origin().as_deref() == Some(&h.request.issuer))
    }) else {
        return Reply {
            body: b"This connector request expired or has finished. Return to the app and connect again.".to_vec(),
            content_type: "text/plain; charset=utf-8",
            ..empty(410)
        };
    };
    let Some(approved) = guard.held[pos].decision else {
        return pending_page(&guard.held[pos]);
    };
    let request = guard.held.swap_remove(pos).request;
    let mut location = url::Url::parse(&request.redirect).expect("validated registered callback");
    let mut pairs = location.query_pairs_mut();
    if approved {
        let code = random_hex(32);
        if code.is_empty() {
            return oauth_error(500, "server_error");
        }
        pairs.append_pair("code", &code);
        guard.codes.insert(code, (request.clone(), now_ms() + CODE_TTL_MS));
    } else {
        pairs.append_pair("error", "access_denied");
    }
    if !request.state.is_empty() {
        pairs.append_pair("state", &request.state);
    }
    pairs.append_pair("iss", &request.issuer);
    drop(pairs);
    Reply {
        headers: vec![
            ("Location".into(), location.into()),
            ("Referrer-Policy".into(), "no-referrer".into()),
        ],
        ..empty(302)
    }
}

fn pending_page(held: &Held) -> Reply {
    let host = html_escape(&redirect_host(&held.request.redirect));
    let ticket = &held.ticket;
    let code = &ticket[..8];
    let html = format!(
        r#"<!doctype html><meta charset="utf-8"><meta name="referrer" content="no-referrer"><meta http-equiv="refresh" content="2;url=/oauth/pending?ticket={ticket}"><title>Approve the MCP connector</title><h1>Approve the connector in Ronic OS</h1><p>Open the Dock or MCP Mesh on your computer. Approve <strong>{host}</strong> with code <strong>{code}</strong> to give this connector access to workspace tools. Keep this page open until it returns to the app.</p>"#
    );
    Reply {
        status: 200,
        content_type: "text/html; charset=utf-8",
        headers: vec![("Referrer-Policy".into(), "no-referrer".into())],
        body: html.into_bytes(),
        rpc: false,
        caller: None,
    }
}

fn redirect_host(uri: &str) -> String {
    url::Url::parse(uri)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string))
        .unwrap_or_else(|| "unknown host".into())
}

fn html_escape(value: &str) -> String {
    let mut out = String::new();
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn token_endpoint(store: &Mutex<Store>, headers: &[(String, String)], body: &[u8], issuer: &str, path: &str) -> Reply {
    let form = body_map(headers, body);
    let get = |key| form.get(key).map(String::as_str).unwrap_or("");
    let basic = header(headers, "authorization")
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("basic"))
        .and_then(|(_, value)| STANDARD.decode(value).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok());
    let (client, secret) = match basic.as_deref() {
        Some(credentials) => match credentials.split_once(':') {
            Some(pair) if get("client_secret").is_empty() && (get("client_id").is_empty() || get("client_id") == pair.0) => pair,
            _ => return oauth_error(401, "invalid_client"),
        },
        None => (get("client_id"), get("client_secret")),
    };
    let mut guard = store.lock().unwrap_or_else(|err| err.into_inner());
    if form.contains_key("client_assertion") || form.contains_key("client_assertion_type") {
        return oauth_error(401, "invalid_client");
    }
    let client_auth = if client == CHATGPT_CLIENT {
        Ok(Some(("none".into(), String::new())))
    } else {
        guard.db.query_row(
            "SELECT method, secret_hash FROM clients WHERE id=?1 AND issuer=?2",
            params![client, issuer],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        ).optional()
    };
    match client_auth {
        Ok(Some((method, stored)))
            if match method.as_str() {
                "none" => basic.is_none() && secret.is_empty(),
                "client_secret_basic" => basic.is_some() && secret_eq(&stored, &hash(secret)),
                "client_secret_post" => basic.is_none() && secret_eq(&stored, &hash(secret)),
                _ => false,
            } => {}
        Err(_) => return oauth_error(503, "temporarily_unavailable"),
        _ => return oauth_error(401, "invalid_client"),
    }
    if path == "/revoke" {
        if get("token").is_empty() {
            return oauth_error(400, "invalid_request");
        }
        let deleted = guard.db.execute(
            "DELETE FROM grants WHERE client=?1 AND issuer=?2 AND (access_hash=?3 OR refresh_hash=?3)",
            params![client, issuer, hash(get("token"))],
        );
        return if deleted.is_ok() {
            empty(200)
        } else {
            oauth_error(503, "temporarily_unavailable")
        };
    }
    if !get("resource").is_empty() && get("resource") != format!("{issuer}/mcp") {
        return oauth_error(400, "invalid_target");
    }
    let access = random_hex(32);
    let refresh = random_hex(32);
    if access.is_empty() || refresh.is_empty() {
        return oauth_error(500, "server_error");
    }
    let now = now_ms();
    let until = now + TOKEN_TTL_SECS * 1000;
    let lifetime = now + REFRESH_TTL_MS;
    let scope = match get("grant_type") {
        "authorization_code" => {
            guard.prune();
            let Some((pending, _)) = guard.codes.get(get("code")) else {
                return oauth_error(400, "invalid_grant");
            };
            let verifier = get("code_verifier");
            if !(43..=128).contains(&verifier.len())
                || !verifier.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
                || pending.client_id != client
                || pending.issuer != issuer
                || pending.redirect != get("redirect_uri")
                || !secret_eq(&pending.challenge, &s256(verifier))
            {
                return oauth_error(400, "invalid_grant");
            }
            let scope = pending.scope.clone();
            if guard
                .db
                .execute(
                    "INSERT INTO grants VALUES (?1,?2,?3,?4,?5,?6,?7)",
                    params![hash(&access), hash(&refresh), client, issuer, scope, until, lifetime],
                )
                .is_err()
            {
                return oauth_error(503, "temporarily_unavailable");
            }
            guard.codes.remove(get("code"));
            scope
        }
        "refresh_token" => {
            let updated = guard
                .db
                .query_row(
                    "UPDATE grants SET access_hash=?1, refresh_hash=?2, access_until=?3, refresh_until=?4
                WHERE refresh_hash=?5 AND client=?6 AND issuer=?7 AND refresh_until>?8 RETURNING scope",
                    params![
                        hash(&access),
                        hash(&refresh),
                        until,
                        lifetime,
                        hash(get("refresh_token")),
                        client,
                        issuer,
                        now
                    ],
                    |row| row.get::<_, String>(0),
                )
                .optional();
            match updated {
                Ok(Some(scope)) => scope,
                Ok(None) => return oauth_error(400, "invalid_grant"),
                Err(_) => return oauth_error(503, "temporarily_unavailable"),
            }
        }
        _ => return oauth_error(400, "unsupported_grant_type"),
    };
    json_reply(
        200,
        json!({"access_token":access,"token_type":"Bearer","expires_in":TOKEN_TTL_SECS,"refresh_token":refresh,"scope":scope}),
        Vec::new(),
    )
}

fn hash(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

fn unauthorized(origin: &str, invalid_token: bool) -> Reply {
    let error = if invalid_token { ", error=\"invalid_token\"" } else { "" };
    let metadata = format!("{origin}/.well-known/oauth-protected-resource/mcp");
    json_reply(
        401,
        json!({"error": "unauthorized"}),
        vec![
            (
                "WWW-Authenticate".into(),
                format!("Bearer resource_metadata=\"{metadata}\", scope=\"ronic\"{error}"),
            ),
            ("Access-Control-Expose-Headers".into(), "WWW-Authenticate".into()),
        ],
    )
}

fn oauth_error(status: u16, code: &str) -> Reply {
    let headers = if status == 401 && code == "invalid_client" {
        vec![("WWW-Authenticate".into(), "Basic realm=\"Ronic OS MCP\"".into())]
    } else {
        Vec::new()
    };
    json_reply(status, json!({"error": code}), headers)
}

fn json_reply(status: u16, value: Value, headers: Vec<(String, String)>) -> Reply {
    Reply {
        status,
        content_type: "application/json",
        headers,
        body: serde_json::to_vec(&value).unwrap_or_else(|_| b"{}".to_vec()),
        rpc: false,
        caller: None,
    }
}

fn empty(status: u16) -> Reply {
    Reply {
        status,
        content_type: "text/plain",
        headers: Vec::new(),
        body: Vec::new(),
        rpc: false,
        caller: None,
    }
}

fn path_only(target: &str) -> &str {
    let path = target.split('?').next().unwrap_or(target).trim_end_matches('/');
    if path.is_empty() {
        "/"
    } else {
        path
    }
}

fn origin_host(origin: &str) -> String {
    let host = origin.split("://").nth(1).unwrap_or(origin);
    let host = host.split('/').next().unwrap_or(host);
    let host = if let Some(inner) = host.strip_prefix('[') {
        inner.split(']').next().unwrap_or(inner)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    host.to_ascii_lowercase()
}

fn local_origin(origin: &str) -> bool {
    matches!(origin_host(origin).as_str(), "localhost" | "127.0.0.1" | "::1")
}

fn public_origin(headers: &[(String, String)], tunnel_origin: Option<&str>) -> String {
    // The Vercel door sets this. A spoofed Host or X-Forwarded-Host is not an issuer.
    if let Some(door) = header(headers, "x-ronic-door") {
        let door = door.split(',').next().unwrap_or("").trim().to_ascii_lowercase();
        if matches!(door.as_str(), "ronicos.com" | "www.ronicos.com" | "ronicos.vercel.app") {
            return format!("https://{door}");
        }
    }
    let raw = header(headers, "x-forwarded-host")
        .or_else(|| header(headers, "host"))
        .unwrap_or("127.0.0.1:8765");
    let host = raw.split(',').next().unwrap_or(raw).trim();
    if !forwarded_host_allowed(host) {
        return "https://www.ronicos.com".to_string();
    }
    let name = origin_host(&format!("http://{host}"));
    let loopback = matches!(name.as_str(), "localhost" | "127.0.0.1" | "::1");
    if loopback && header(headers, "cf-ray").is_some() && header(headers, "x-forwarded-proto") == Some("https") {
        if let Some(site) = tunnel_origin {
            return site.into();
        }
    }
    let proto = if loopback {
        let forwarded = header(headers, "x-forwarded-proto").unwrap_or("");
        let proto = forwarded.split(',').next().unwrap_or("").trim();
        if proto == "https" {
            "https"
        } else {
            "http"
        }
    } else {
        "https"
    };
    format!("{proto}://{host}")
}

fn forwarded_host_allowed(raw: &str) -> bool {
    if raw.is_empty()
        || raw.len() > 253
        || raw
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || matches!(byte, b'/' | b'\\' | b'@' | b'?' | b'#'))
    {
        return false;
    }
    let host = origin_host(&format!("http://{raw}"));
    if host.is_empty() || host.split('.').any(|part| part.is_empty()) {
        return false;
    }
    matches!(
        host.as_str(),
        "localhost" | "127.0.0.1" | "::1" | "www.ronicos.com" | "ronicos.com" | "ronicos.vercel.app"
    ) || host.ends_with(".trycloudflare.com")
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn redirect_allowed(uri: &str) -> bool {
    if uri.len() > 2000 || uri.bytes().any(|byte| byte.is_ascii_whitespace() || byte == b'\r' || byte == b'\n') {
        return false;
    }
    let Ok(url) = url::Url::parse(uri) else {
        return false;
    };
    if url.fragment().is_some() || !url.username().is_empty() || url.password().is_some() {
        return false;
    }
    let host = url.host_str().unwrap_or("");
    if url.scheme() == "http" {
        return matches!(host, "localhost" | "127.0.0.1" | "[::1]");
    }
    if url.scheme() != "https" || url.port().is_some() {
        return false;
    }
    if matches!(
        host,
        "oauth-redirect.googleusercontent.com"
            | "oauth-redirect-sandbox.googleusercontent.com"
            | "oauth-redirect-test.googleusercontent.com"
    ) {
        return ["/r/", "/a/"]
            .iter()
            .any(|prefix| url.path().strip_prefix(prefix).is_some_and(|suffix| !suffix.is_empty()));
    }
    const ROOTS: &[&str] = &[
        "chatgpt.com",
        "openai.com",
        "claude.ai",
        "claude.com",
        "anthropic.com",
        "grok.com",
        "x.ai",
    ];
    ROOTS.iter().any(|root| host == *root || host.ends_with(&format!(".{root}")))
        || std::env::var("RONIC_MCP_REDIRECT_URIS")
            .unwrap_or_default()
            .split_whitespace()
            .any(|allowed| allowed == uri)
}

fn redirect_matches(registered: &str, requested: &str) -> bool {
    if registered == requested {
        return true;
    }
    // Native clients may choose an ephemeral port on a loopback IP (RFC 8252).
    let (Ok(mut a), Ok(b)) = (url::Url::parse(registered), url::Url::parse(requested)) else {
        return false;
    };
    a.scheme() == "http" && matches!(a.host_str(), Some("127.0.0.1" | "[::1]")) && a.set_port(b.port()).is_ok() && a == b
}

fn s256(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if getrandom::getrandom(&mut buf).is_err() {
        return String::new();
    }
    buf.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn body_map(headers: &[(String, String)], body: &[u8]) -> HashMap<String, String> {
    let ctype = header(headers, "content-type").unwrap_or("");
    if ctype.contains("json") || body.first() == Some(&b'{') {
        if let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(body) {
            return map
                .into_iter()
                .filter_map(|(key, value)| value.as_str().map(|text| (key, text.to_string())))
                .collect();
        }
    }
    form_map(&String::from_utf8_lossy(body))
}

fn form_map(raw: &str) -> HashMap<String, String> {
    url::form_urlencoded::parse(raw.as_bytes()).into_owned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const ORIGIN: &str = "https://www.ronicos.com";
    const VERIFIER: &str = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
    const CHALLENGE: &str = "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM";

    fn db() -> Mutex<Store> {
        Mutex::new(Store::new(Connection::open_in_memory().unwrap()).unwrap())
    }
    fn headers() -> Vec<(String, String)> {
        vec![("x-ronic-door".into(), "www.ronicos.com".into())]
    }
    fn head<'a>(reply: &'a Reply, name: &str) -> &'a str {
        header(&reply.headers, name).unwrap_or("")
    }
    fn body(reply: &Reply) -> Value {
        serde_json::from_slice(&reply.body).unwrap()
    }

    fn client(store: &Mutex<Store>, callback: &str, method: &str) -> Value {
        let req = json!({"redirect_uris":[callback],"token_endpoint_auth_method":method});
        let reply = dispatch(store, "POST", "/register", &headers(), req.to_string().as_bytes());
        assert_eq!(reply.status, 201, "{}", body(&reply));
        body(&reply)
    }

    fn park(store: &Mutex<Store>, client: &str, redirect: &str, state: &str) -> Reply {
        let params = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("response_type", "code"),
                ("client_id", client),
                ("redirect_uri", redirect),
                ("state", state),
                ("code_challenge_method", "S256"),
                ("code_challenge", CHALLENGE),
                ("resource", "https://www.ronicos.com/mcp"),
            ])
            .finish();
        dispatch(store, "GET", &format!("/authorize?{params}"), &headers(), b"")
    }

    fn ticket(reply: &Reply) -> &str {
        assert_eq!(reply.status, 200, "{}", String::from_utf8_lossy(&reply.body));
        std::str::from_utf8(&reply.body)
            .unwrap()
            .split("/oauth/pending?ticket=")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap()
    }

    #[test]
    fn chatgpt_published_client_uses_its_exact_callback_and_pkce() {
        let store = db();
        assert_eq!(park(&store, CHATGPT_CLIENT, "https://chatgpt.com/other", "state").status, 400);
        let pending = park(&store, CHATGPT_CLIENT, CHATGPT_CALLBACK, "state");
        let held = ticket(&pending);
        decide(&store, held, true).unwrap();
        let reply = pending_poll(&store, &format!("/oauth/pending?ticket={held}"), ORIGIN);
        let location = url::Url::parse(head(&reply, "location")).unwrap();
        let params = form_map(location.query().unwrap());
        assert_eq!(params["iss"], ORIGIN);
        let mut grant = json!({
            "grant_type": "authorization_code", "client_id": CHATGPT_CLIENT,
            "code": params["code"], "redirect_uri": CHATGPT_CALLBACK, "code_verifier": VERIFIER
        });
        grant["client_assertion"] = json!("unsupported");
        assert_eq!(token_endpoint(&store, &[], grant.to_string().as_bytes(), ORIGIN, "/token").status, 401);
        grant.as_object_mut().unwrap().remove("client_assertion");
        assert_eq!(token_endpoint(&store, &[], grant.to_string().as_bytes(), ORIGIN, "/token").status, 200);
        assert_eq!(store.lock().unwrap().approved_callback_hosts().unwrap(), ["chatgpt.com"]);
    }

    #[test]
    fn peer_identity_separates_grants_from_the_same_client_and_survives_refresh() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE grants (
            access_hash TEXT PRIMARY KEY, refresh_hash TEXT NOT NULL UNIQUE, client TEXT NOT NULL,
            issuer TEXT NOT NULL, scope TEXT NOT NULL, access_until INTEGER NOT NULL, refresh_until INTEGER NOT NULL
        )").unwrap();
        for (access, refresh) in [("old-access-a", "refresh-a"), ("old-access-b", "refresh-b")] {
            conn.execute(
                "INSERT INTO grants VALUES (?1,?2,?3,?4,'ronic',?5,?5)",
                params![hash(access), hash(refresh), CHATGPT_CLIENT, ORIGIN, now_ms()+60_000],
            ).unwrap();
        }
        let store = Mutex::new(Store::new(conn).unwrap());
        let identify = |token: &str| {
            let mut headers = headers();
            headers.push(("authorization".into(), format!("Bearer {token}")));
            dispatch(&store, "POST", "/mcp", &headers, b"{}").caller
        };
        let first = identify("old-access-a").unwrap();
        let second = identify("old-access-b").unwrap();
        assert_eq!(first.app.as_deref(), Some("chatgpt_web"));
        assert_ne!(first.id, second.id);
        let refresh = json!({"grant_type":"refresh_token","client_id":CHATGPT_CLIENT,"refresh_token":"refresh-a"});
        let rotated = token_endpoint(&store, &[], refresh.to_string().as_bytes(), ORIGIN, "/token");
        assert_eq!(rotated.status, 200);
        let rotated = body(&rotated);
        let access = rotated["access_token"].as_str().unwrap();
        assert!(identify("old-access-a").is_none());
        assert_eq!(identify(access).unwrap().id, first.id);
        let revoke = json!({"client_id":CHATGPT_CLIENT,"token":access});
        assert_eq!(token_endpoint(&store, &[], revoke.to_string().as_bytes(), ORIGIN, "/revoke").status, 200);
        assert!(identify(access).is_none());
        assert_eq!(identify("old-access-b").unwrap().id, second.id);
    }

    #[test]
    fn browser_to_desktop_approval_and_token_lifecycle() {
        let store = db();
        let callback = "https://oauth-redirect.googleusercontent.com/r/gemini";
        let h = headers();
        for method in ["GET", "POST", "HEAD"] {
            let challenge = dispatch(&store, method, "/mcp", &h, b"");
            assert_eq!(challenge.status, 401);
            assert!(head(&challenge, "www-authenticate").contains("https://www.ronicos.com/.well-known/oauth-protected-resource/mcp"));
        }
        let resource = body(&dispatch(&store, "GET", "/.well-known/oauth-protected-resource/mcp", &h, b""));
        assert_eq!(resource["resource"], format!("{ORIGIN}/mcp"));
        assert_eq!(resource["authorization_servers"][0], ORIGIN);
        let meta = body(&dispatch(&store, "GET", "/.well-known/oauth-authorization-server", &h, b""));
        assert_eq!(meta["issuer"], ORIGIN);
        assert_eq!(meta["registration_endpoint"], format!("{ORIGIN}/register"));
        assert_ne!(meta["client_id_metadata_document_supported"], true);
        assert_eq!(s256(VERIFIER), CHALLENGE);
        let dcr = client(&store, callback, "none");
        let id = dcr["client_id"].as_str().unwrap();
        let first = park(&store, id, callback, "one");
        let second = park(&store, id, callback, "two");
        assert!(head(&first, "Location").is_empty());
        assert_eq!(ticket(&first), ticket(&park(&store, id, callback, "one")));
        assert_ne!(ticket(&first), ticket(&second));
        let poll = |t: &str| dispatch(&store, "GET", &format!("/oauth/pending?ticket={t}"), &h, b"");
        assert_eq!(poll(ticket(&first)).status, 200);
        decide(&store, ticket(&second), false).unwrap();
        assert!(head(&poll(ticket(&second)), "Location").contains("error=access_denied&state=two"));
        assert!(decide(&store, ticket(&second), true).is_err());
        assert_eq!(poll(ticket(&first)).status, 200);
        decide(&store, ticket(&first), true).unwrap();
        let done = poll(ticket(&first));
        assert_eq!(done.status, 302);
        let returned = url::Url::parse(head(&done, "location")).unwrap();
        let query = form_map(returned.query().unwrap());
        assert_eq!(query["state"], "one");
        assert_eq!(query["iss"], ORIGIN);
        assert_eq!(poll(ticket(&first)).status, 410);
        let mut grant = json!({"grant_type":"authorization_code","code":query["code"],"client_id":id,
            "redirect_uri":callback,"code_verifier":VERIFIER,"resource":format!("{ORIGIN}/mcp")});
        let token = |g: &Value| dispatch(&store, "POST", "/token", &h, g.to_string().as_bytes());
        grant["code_verifier"] = json!("wrong");
        assert_eq!(body(&token(&grant))["error"], "invalid_grant");
        grant["code_verifier"] = json!(VERIFIER);
        let issued = token(&grant);
        assert_eq!(issued.status, 200);
        assert_eq!(token(&grant).status, 400);
        let issued = body(&issued);
        let mut auth = h.clone();
        auth.push((
            "Authorization".into(),
            format!("Bearer {}", issued["access_token"].as_str().unwrap()),
        ));
        assert!(dispatch(&store, "POST", "/mcp", &auth, b"{}").rpc);
        assert_eq!(dispatch(&store, "GET", "/mcp", &auth, b"").status, 405);
        let foreign = [("Host".into(), "another.trycloudflare.com".into()), auth[1].clone()];
        assert_eq!(dispatch(&store, "POST", "/mcp", &foreign, b"").status, 401);
        let refresh = json!({"grant_type":"refresh_token","refresh_token":issued["refresh_token"],"client_id":id});
        let rotated = token(&refresh);
        assert_eq!(rotated.status, 200);
        assert_ne!(issued["refresh_token"], body(&rotated)["refresh_token"]);
        assert_eq!(body(&token(&refresh))["error"], "invalid_grant");
        assert_eq!(dispatch(&store, "POST", "/mcp", &auth, b"").status, 401);
    }

    #[test]
    fn http_client_connects_lists_tools_and_refreshes_after_restart() {
        use reqwest::blocking::{Client, RequestBuilder};
        let file = std::env::temp_dir().join(format!("ronic-mcp-{}.sqlite3", random_hex(12)));
        let store = Mutex::new(Store::new(Connection::open(&file).unwrap()).unwrap());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(5))
            .build()
            .unwrap();
        let send = |req: RequestBuilder| {
            std::thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let (mut stream, _) = listener.accept().unwrap();
                    serve_http(&mut stream, &store, |_, name, _| {
                        assert_eq!(name, "list_memory");
                        Ok(json!({"content":[{"type":"text","text":"Test workspace"}]}))
                    });
                });
                let response = req.send().unwrap();
                server.join().unwrap();
                response
            })
        };
        let url = format!("{origin}/mcp");
        let challenge = send(client.post(&url).header("Origin", "https://gemini.google.com").json(&json!({})));
        assert_eq!(challenge.status(), 401);
        assert!(challenge.headers()["access-control-expose-headers"].to_str().unwrap().contains("WWW-Authenticate"));
        let discovery = challenge.headers()["www-authenticate"].to_str().unwrap().split('"').nth(1).unwrap();
        let resource: Value = send(client.get(discovery)).json().unwrap();
        assert_eq!(resource["resource"], url);
        let discovery = format!(
            "{}/.well-known/oauth-authorization-server",
            resource["authorization_servers"][0].as_str().unwrap()
        );
        let meta: Value = send(client.get(discovery)).json().unwrap();
        let cb = "https://oauth-redirect.googleusercontent.com/a/test";
        let reg: Value = send(
            client
                .post(meta["registration_endpoint"].as_str().unwrap())
                .json(&json!({"redirect_uris":[cb],"token_endpoint_auth_method":"none"})),
        )
        .json()
        .unwrap();
        let id = reg["client_id"].as_str().unwrap();
        assert!(store.lock().unwrap().approved_callback_hosts().unwrap().is_empty());
        let page = send(client.get(meta["authorization_endpoint"].as_str().unwrap()).query(&[
            ("client_id", id),
            ("redirect_uri", cb),
            ("response_type", "code"),
            ("resource", &url),
            ("state", "browser-state"),
            ("code_challenge", CHALLENGE),
            ("code_challenge_method", "S256"),
        ]))
        .text()
        .unwrap();
        let ticket = page.split("/oauth/pending?ticket=").nth(1).unwrap().split('"').next().unwrap();
        decide(&store, ticket, true).unwrap();
        let response = send(client.get(format!("{origin}/oauth/pending?ticket={ticket}")));
        assert_eq!(response.status(), 302);
        let redirect = url::Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
        let params = form_map(redirect.query().unwrap());
        assert_eq!(params["state"], "browser-state");
        assert_eq!(params["iss"], origin);
        let token_url = meta["token_endpoint"].as_str().unwrap();
        let grant: Value = send(client.post(token_url).form(&[
            ("grant_type", "authorization_code"),
            ("client_id", id),
            ("redirect_uri", cb),
            ("code_verifier", VERIFIER),
            ("code", &params["code"]),
            ("resource", &url),
        ]))
        .json()
        .unwrap();
        let access = grant["access_token"].as_str().unwrap();
        let post = |msg: Value| {
            send(
                client
                    .post(&url)
                    .bearer_auth(access)
                    .header("MCP-Protocol-Version", "2025-11-25")
                    .header("Accept", "application/json, text/event-stream")
                    .json(&msg),
            )
        };
        let hello: Value = post(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-11-25","clientInfo":{"name":"test","version":"1"},"capabilities":{}}}))
        .json()
        .unwrap();
        assert_eq!(hello["result"]["protocolVersion"], "2025-11-25");
        assert_eq!(hello["result"]["serverInfo"]["name"], "ronic-os");
        let notified = post(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        assert_eq!(notified.status(), 202);
        assert!(notified.bytes().unwrap().is_empty());
        let list: Value = post(json!({"jsonrpc":"2.0","id":"list","method":"tools/list"})).json().unwrap();
        assert!(list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "list_memory"));
        let read: Value = post(json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_memory","arguments":{}}}))
            .json()
            .unwrap();
        assert_eq!(read["result"]["content"][0]["text"], "Test workspace");
        assert_eq!(store.lock().unwrap().approved_callback_hosts().unwrap(), ["oauth-redirect.googleusercontent.com"]);
        drop(store);
        let reopened = Mutex::new(Store::new(Connection::open(&file).unwrap()).unwrap());
        let refresh = json!({"grant_type":"refresh_token","client_id":id,"refresh_token":grant["refresh_token"]});
        let next = token_endpoint(&reopened, &[], refresh.to_string().as_bytes(), &origin, "/token");
        assert_eq!(next.status, 200);
        let next = body(&next);
        let revoke = json!({"client_id":id,"token":next["access_token"]});
        assert_eq!(
            token_endpoint(&reopened, &[], revoke.to_string().as_bytes(), &origin, "/revoke").status,
            200
        );
        let retired = json!({"grant_type":"refresh_token","client_id":id,"refresh_token":next["refresh_token"]});
        assert_eq!(
            token_endpoint(&reopened, &[], retired.to_string().as_bytes(), &origin, "/token").status,
            400
        );
        assert!(reopened.lock().unwrap().approved_callback_hosts().unwrap().is_empty());
        drop(reopened);
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn registrations_bind_callback_and_auth_method() {
        let store = db();
        for callback in [
            "https://chatgpt.com/connector/oauth/123",
            "https://claude.ai/api/mcp/auth_callback",
            "https://grok.com/callback",
            "https://oauth-redirect-test.googleusercontent.com/a/test",
            "http://[::1]:9988/cb",
        ] {
            let registered = client(&store, callback, "none");
            let id = registered["client_id"].as_str().unwrap();
            assert_eq!(park(&store, id, callback, "s").status, 200);
            assert_eq!(park(&store, id, "https://claude.ai/wrong", "s").status, 400);
        }
        assert!(redirect_matches("http://127.0.0.1:1000/cb", "http://127.0.0.1:2000/cb"));
        for uri in [
            "https://unrelated.example/cb",
            "https://oauth-redirect.googleusercontent.com/unrelated",
            "https://user@chatgpt.com/cb",
            "https://claude.ai/cb#fragment",
        ] {
            assert!(!redirect_allowed(uri));
        }
        for method in ["client_secret_basic", "client_secret_post"] {
            let callback = "https://claude.ai/api/mcp/auth_callback";
            let reg = client(&store, callback, method);
            let id = reg["client_id"].as_str().unwrap();
            let parked = park(&store, id, callback, "s");
            decide(&store, ticket(&parked), true).unwrap();
            let done = pending_poll(&store, &format!("/oauth/pending?ticket={}", ticket(&parked)), ORIGIN);
            let redirect = url::Url::parse(head(&done, "location")).unwrap();
            let code = &form_map(redirect.query().unwrap())["code"];
            let mut grant =
                json!({"client_id":id,"grant_type":"authorization_code","code":code,"code_verifier":VERIFIER,"redirect_uri":callback});
            let mut h = headers();
            assert_eq!(
                token_endpoint(&store, &h, grant.to_string().as_bytes(), ORIGIN, "/token").status,
                401
            );
            if method == "client_secret_basic" {
                let basic = STANDARD.encode(format!("{id}:{}", reg["client_secret"].as_str().unwrap()));
                h.push(("Authorization".into(), format!("Basic {basic}")));
                grant.as_object_mut().unwrap().remove("client_id");
            } else {
                grant["client_secret"] = reg["client_secret"].clone();
            }
            assert_eq!(
                token_endpoint(&store, &h, grant.to_string().as_bytes(), ORIGIN, "/token").status,
                200
            );
        }
    }

    #[test]
    fn spoofed_forwarded_host_is_not_the_issuer() {
        let forwarded = vec![
            ("host".into(), "127.0.0.1:8765".into()),
            ("cf-ray".into(), "test".into()),
            ("x-forwarded-proto".into(), "https".into()),
        ];
        assert_eq!(
            public_origin(&forwarded, Some("https://workspace.trycloudflare.com")),
            "https://workspace.trycloudflare.com"
        );
        let store = db();
        let headers = vec![
            ("Host".into(), "evil.example".into()),
            ("X-Forwarded-Host".into(), "evil.example".into()),
            ("X-Forwarded-Proto".into(), "http".into()),
        ];
        let resource = dispatch(&store, "GET", "/.well-known/oauth-protected-resource/mcp", &headers, b"");
        let doc: Value = serde_json::from_slice(&resource.body).unwrap();
        assert_eq!(doc["resource"], "https://www.ronicos.com/mcp");
        assert!(!String::from_utf8_lossy(&resource.body).contains("evil.example"));
    }
}
