//! One-click OAuth for marketplace connectors. The user signs in on the
//! provider's own site; the code comes back to a loopback listener.

use crate::error::{err, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::net::TcpListener;
use std::time::Duration;
use base64::engine::general_purpose::STANDARD;

/// Register this exact URL as the redirect/callback in each provider's OAuth app.
pub const DEFAULT_REDIRECT: &str = "http://127.0.0.1:53682/callback";
const DEFAULT_PORT: u16 = 53682;

#[derive(Serialize)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: i64,
    pub scope: String,
    pub client_id: String,
    pub identity: String,
    pub token_url: String,
    /// MCP resource the token was minted for. Refresh has to send it back.
    pub resource: String,
}

pub fn login(
    provider: &str,
    authorize_url: &str,
    token_url: &str,
    redirect_uri: Option<&str>,
    client_id: &str,
    client_secret: &str,
    scopes: &[String],
    extra: &[(String, String)],
    token_extra: &[(String, String)],
) -> Result<OAuthTokens> {
    let authorize = authorize_url.trim();
    let token = token_url.trim();
    let client = client_id.trim();
    if !authorize.starts_with("https://") || !token.starts_with("https://") {
        return Err(err("The provider's OAuth addresses must use https."));
    }
    if client.is_empty() {
        return Err(err("Add the provider's OAuth Client ID under Advanced Authentication first."));
    }

    // Rust and the provider must agree on the exact callback. A fixed
    // redirect URI (from Advanced) keeps providers that require an exact
    // registration working; otherwise any free loopback port is used.
    let chosen = usable_redirect(redirect_uri);
    let (listener, redirect) = match chosen.as_deref() {
        Some(uri) => {
            let parsed = reqwest::Url::parse(uri).map_err(|_| err("The callback address is not a valid http://127.0.0.1 URL."))?;
            let loopback = matches!(parsed.host_str(), Some("127.0.0.1") | Some("localhost"));
            if parsed.scheme() != "http" || !loopback {
                return Err(err("The callback address must be http on 127.0.0.1 or localhost."));
            }
            let port = parsed.port().ok_or_else(|| err("The callback address needs a port (e.g. http://127.0.0.1:53682/callback)."))?;
            let listener = TcpListener::bind(("127.0.0.1", port))
                .map_err(|error| err(format!("The callback port {port} is busy. Close the other app or choose another port ({error}).")))?;
            (listener, uri.to_string())
        }
        None => {
            // A fixed default callback: GitHub, Slack, Notion, Linear and Microsoft
            // only accept a redirect URI that was registered exactly. A random
            // port changed on every attempt, so those providers refused it.
            match TcpListener::bind(("127.0.0.1", DEFAULT_PORT)) {
                Ok(listener) => (listener, DEFAULT_REDIRECT.to_string()),
                Err(_) => {
                    let listener = TcpListener::bind("127.0.0.1:0").map_err(|error| err(error.to_string()))?;
                    let port = listener.local_addr().map_err(|error| err(error.to_string()))?.port();
                    (listener, format!("http://127.0.0.1:{port}/callback"))
                }
            }
        }
    };

    let state = crate::siwc::random_token(24)?;
    let verifier = crate::siwc::random_token(48)?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    // Slack wants comma-separated scopes; everyone else uses spaces.
    let scope = if authorize.contains("slack.com") { scopes.join(",") } else { scopes.join(" ") };
    let sep = if authorize.contains('?') { '&' } else { '?' };
    let mut url = format!(
        "{authorize}{sep}response_type=code&client_id={}&redirect_uri={}&state={}&code_challenge_method=S256&code_challenge={}",
        crate::siwc::encode(client),
        crate::siwc::encode(&redirect),
        crate::siwc::encode(&state),
        crate::siwc::encode(&challenge),
    );
    // Notion takes no scope parameter; an empty `scope=` makes some providers refuse.
    if !scope.is_empty() {
        url.push_str(&format!("&scope={}", crate::siwc::encode(&scope)));
    }
    for (key, value) in extra {
        url.push_str(&format!("&{}={}", crate::siwc::encode(key), crate::siwc::encode(value)));
    }
    crate::siwc::open_browser(&url)?;

    let request_line = crate::siwc::wait_callback_labeled(&listener, provider)?;
    let query = request_line.split_whitespace().nth(1).unwrap_or("");
    let query = query.split_once('?').map(|(_, query)| query).unwrap_or("");
    let params = crate::siwc::query_map(query);
    if let Some(error) = params.get("error") {
        let detail = params.get("error_description").map(String::as_str).unwrap_or("");
        return Err(err(format!("{provider} sign-in was cancelled or refused ({error}{}{detail}).", if detail.is_empty() { "" } else { ": " })));
    }
    if params.get("state").map(String::as_str) != Some(state.as_str()) {
        return Err(err("The provider returned a sign-in that did not match this attempt."));
    }
    let code = params
        .get("code")
        .filter(|code| !code.is_empty())
        .ok_or_else(|| err("The provider did not return a sign-in code."))?;

    let secret = client_secret.trim();
    let mut fields: Vec<(&str, &str)> = vec![
        ("grant_type", "authorization_code"),
        ("client_id", client),
        ("code", code),
        ("redirect_uri", &redirect),
        ("code_verifier", &verifier),
    ];
    for (key, value) in token_extra {
        if !value.is_empty() {
            fields.push((key.as_str(), value.as_str()));
        }
    }
    let body = exchange(provider, token, &fields, client, secret)?;
    // Slack answers 200 with {"ok":false}; a user-token install nests the token.
    if body.get("ok").and_then(serde_json::Value::as_bool) == Some(false) {
        let reason = body.get("error").and_then(serde_json::Value::as_str).unwrap_or("refused");
        return Err(err(format!("{provider} refused the sign-in ({reason}).")));
    }
    let access = body
        .get("access_token")
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .or_else(|| body.pointer("/authed_user/access_token").and_then(serde_json::Value::as_str))
        .unwrap_or("")
        .to_string();
    if access.is_empty() {
        // GitHub answers 200 with {"error": "bad_verification_code"}.
        if body.get("error").is_some() {
            return Err(err(format!("{provider} did not complete the token exchange. {}", oauth_error_text(200, &body))));
        }
        return Err(err(format!("{provider} did not return an access token.")));
    }
    let expires_in = body.get("expires_in").and_then(serde_json::Value::as_i64).unwrap_or(0);
    let expires_at = if expires_in > 0 { crate::util::now_ms() + expires_in * 1000 } else { 0 };
    let resource = token_extra.iter().find(|(key, _)| key == "resource").map(|(_, value)| value.clone()).unwrap_or_default();
    Ok(OAuthTokens {
        access_token: access,
        refresh_token: body
            .get("refresh_token")
            .and_then(serde_json::Value::as_str)
            .or_else(|| body.pointer("/authed_user/refresh_token").and_then(serde_json::Value::as_str))
            .unwrap_or("")
            .to_string(),
        expires_at,
        scope: body.get("scope").and_then(serde_json::Value::as_str).unwrap_or("").to_string(),
        client_id: client.to_string(),
        identity: token_identity(&body, provider),
        token_url: token.to_string(),
        resource,
    })
}

/// The connect form used to send Supabase's port as the OAuth callback.
/// Providers reject that redirect, and on Windows `localhost` often hits ::1
/// while the listener is on 127.0.0.1, so the approval never comes back.
fn usable_redirect(uri: Option<&str>) -> Option<String> {
    let uri = uri.map(str::trim).filter(|value| !value.is_empty())?;
    let lower = uri.to_ascii_lowercase();
    if lower == "http://localhost:54321/callback" || lower == "http://127.0.0.1:54321/callback" {
        return None;
    }
    // Windows resolves localhost to ::1. The listener is IPv4, so the callback
    // has to name 127.0.0.1 or the approval never arrives.
    let mut parsed = reqwest::Url::parse(uri).ok()?;
    if parsed.host_str() == Some("localhost") {
        parsed.set_host(Some("127.0.0.1")).ok()?;
    }
    Some(parsed.to_string())
}

fn token_identity(body: &serde_json::Value, provider: &str) -> String {
    for key in ["workspace_name", "email", "login", "name", "user_id"] {
        if let Some(text) = body.get(key).and_then(serde_json::Value::as_str).map(str::trim).filter(|text| !text.is_empty()) {
            return text.to_string();
        }
    }
    if let Some(text) = body.pointer("/authed_user/id").and_then(serde_json::Value::as_str).map(str::trim).filter(|text| !text.is_empty()) {
        return text.to_string();
    }
    let _ = provider;
    String::new()
}

fn push_unique(pairs: &mut Vec<(String, String)>, key: &str, value: &str) {
    if value.is_empty() || pairs.iter().any(|(existing, _)| existing == key) {
        return;
    }
    pairs.push((key.to_string(), value.to_string()));
}

fn auth_param(header: &str, name: &str) -> Option<String> {
    let needle = format!("{}=", name.to_ascii_lowercase());
    let lower = header.to_ascii_lowercase();
    let index = lower.find(&needle)?;
    let rest = &header[index + needle.len()..];
    if let Some(rest) = rest.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(rest[..end].to_string());
    }
    Some(rest.split([',', ' ', ';']).next().unwrap_or("").trim().to_string()).filter(|value| !value.is_empty())
}

fn header_value(headers: &[(String, String)], name: &str) -> String {
    headers.iter().filter(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.as_str()).collect::<Vec<_>>().join(", ")
}

fn metadata_urls(issuer: &str) -> Vec<String> {
    let Ok(url) = reqwest::Url::parse(issuer) else {
        return Vec::new();
    };
    if url.scheme() != "https" {
        return Vec::new();
    }
    let host = url.host_str().unwrap_or("");
    if host.is_empty() {
        return Vec::new();
    }
    let origin = match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    };
    let path = url.path().trim_matches('/');
    if path.is_empty() {
        vec![format!("{origin}/.well-known/oauth-authorization-server")]
    } else {
        vec![
            format!("{origin}/.well-known/oauth-authorization-server/{path}"),
            format!("{origin}/.well-known/oauth-authorization-server"),
        ]
    }
}

fn resource_metadata_urls(mcp_url: &str) -> Vec<String> {
    let Ok(url) = reqwest::Url::parse(mcp_url) else {
        return Vec::new();
    };
    if url.scheme() != "https" {
        return Vec::new();
    }
    let host = url.host_str().unwrap_or("");
    if host.is_empty() {
        return Vec::new();
    }
    let origin = match url.port() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    };
    let path = url.path().trim_end_matches('/');
    let mut urls = Vec::new();
    if !path.is_empty() && path != "/" {
        urls.push(format!("{origin}/.well-known/oauth-protected-resource{path}"));
    }
    urls.push(format!("{origin}/.well-known/oauth-protected-resource"));
    urls
}

fn https_exchange(method: &str, url: &str, headers: &[(&str, &str)], body: &[u8]) -> Result<(u16, Vec<(String, String)>, String)> {
    let parsed = reqwest::Url::parse(url).map_err(|_| err("The app address is not a valid URL."))?;
    if parsed.scheme() != "https" {
        return Err(err("The app address must use https."));
    }
    let client = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|error| err(error.to_string()))?;
    let mut request = if method.eq_ignore_ascii_case("POST") { client.post(parsed) } else { client.get(parsed) };
    for (key, value) in headers {
        request = request.header(*key, *value);
    }
    if method.eq_ignore_ascii_case("POST") {
        request = request.body(body.to_vec());
    }
    let response = request.send().map_err(|_| err("The app could not be reached."))?;
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .filter_map(|(key, value)| value.to_str().ok().map(|text| (key.as_str().to_string(), text.to_string())))
        .collect();
    let text: String = response.text().unwrap_or_default().chars().take(64_000).collect();
    Ok((status, headers, text))
}

struct Discovered {
    issuer: String,
    authorize: String,
    token: String,
    register: String,
    pkce: bool,
    /// `none` when the server allows a public client. Supabase only lists secret methods.
    auth_method: String,
    scopes: Vec<String>,
}

fn discover(mcp_url: &str) -> Result<Discovered> {
    let mcp = mcp_url.trim();
    if !mcp.starts_with("https://") {
        return Err(err("The app address must use https."));
    }
    let probe = b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\",\"capabilities\":{},\"clientInfo\":{\"name\":\"ronic-os\",\"version\":\"0\"}}}";
    let mut metas = Vec::new();
    let mut reached = false;
    if let Ok((_, headers, _)) = https_exchange("POST", mcp, &[("Accept", "application/json"), ("Content-Type", "application/json")], probe) {
        reached = true;
        if let Some(url) = auth_param(&header_value(&headers, "www-authenticate"), "resource_metadata") {
            metas.push(url);
        }
    }
    metas.extend(resource_metadata_urls(mcp));
    let mut seen = std::collections::HashSet::new();
    let mut protected = None;
    for url in metas {
        if !url.starts_with("https://") || !seen.insert(url.clone()) {
            continue;
        }
        let Ok((status, _, body)) = https_exchange("GET", &url, &[("Accept", "application/json")], b"") else {
            continue;
        };
        reached = true;
        if !(200..300).contains(&status) {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
            if value.get("authorization_servers").and_then(serde_json::Value::as_array).is_some() {
                protected = Some(value);
                break;
            }
        }
    }
    if protected.is_none() && !reached {
        return Err(err("The app could not be reached."));
    }
    let protected = protected.ok_or_else(|| err("This app does not publish a sign-in address. Paste an OAuth Client ID under Advanced Authentication, then try again."))?;
    let issuer = protected
        .get("authorization_servers")
        .and_then(serde_json::Value::as_array)
        .and_then(|list| list.iter().find_map(|item| item.as_str()))
        .unwrap_or("")
        .trim()
        .to_string();
    if !issuer.starts_with("https://") {
        return Err(err("This app does not publish a sign-in address. Paste an OAuth Client ID under Advanced Authentication, then try again."));
    }
    let mut metadata = None;
    for url in metadata_urls(&issuer) {
        let Ok((status, _, body)) = https_exchange("GET", &url, &[("Accept", "application/json")], b"") else {
            continue;
        };
        if !(200..300).contains(&status) {
            continue;
        }
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) {
            if value.get("authorization_endpoint").and_then(serde_json::Value::as_str).is_some() {
                metadata = Some(value);
                break;
            }
        }
    }
    let metadata = metadata.ok_or_else(|| err("This app does not publish a sign-in address. Paste an OAuth Client ID under Advanced Authentication, then try again."))?;
    let authorize = metadata.get("authorization_endpoint").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
    let token = metadata.get("token_endpoint").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
    if !authorize.starts_with("https://") || !token.starts_with("https://") {
        return Err(err("This app does not publish a sign-in address. Paste an OAuth Client ID under Advanced Authentication, then try again."));
    }
    let methods = metadata.get("code_challenge_methods_supported").and_then(serde_json::Value::as_array);
    let pkce = methods.is_none_or(|list| list.iter().any(|item| item.as_str() == Some("S256")));
    let token_methods = string_list(metadata.get("token_endpoint_auth_methods_supported"));
    Ok(Discovered {
        issuer,
        authorize,
        token,
        register: metadata.get("registration_endpoint").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string(),
        pkce,
        auth_method: registration_auth_method(&token_methods).to_string(),
        scopes: string_list(protected.get("scopes_supported")),
    })
}

fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|item| !item.is_empty() && item.len() <= 80 && item.chars().all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, ':' | '_' | '-' | '.' | '/')))
        .take(24)
        .map(str::to_string)
        .collect()
}

/// Public client when the server allows it. Otherwise the secret method our token exchange already tries.
fn registration_auth_method(methods: &[String]) -> &'static str {
    if methods.is_empty() || methods.iter().any(|method| method == "none") {
        "none"
    } else if methods.iter().any(|method| method == "client_secret_post") {
        "client_secret_post"
    } else if methods.iter().any(|method| method == "client_secret_basic") {
        "client_secret_basic"
    } else {
        "none"
    }
}

fn client_file() -> std::path::PathBuf {
    crate::util::product_home().join("oauth-clients.json")
}

fn load_client(issuer: &str) -> Option<(String, String)> {
    let raw = std::fs::read_to_string(client_file()).ok()?;
    let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let row = value.get(issuer)?;
    let id = row.get("client_id").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
    if id.is_empty() {
        return None;
    }
    let secret = row.get("client_secret").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
    Some((id, secret))
}

fn store_client(issuer: &str, id: &str, secret: &str) {
    if issuer.is_empty() || id.is_empty() {
        return;
    }
    let path = client_file();
    let mut map = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    map.insert(issuer.to_string(), serde_json::json!({ "client_id": id, "client_secret": secret }));
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(&map) {
        let _ = std::fs::write(path, text);
    }
}

fn register_client(endpoint: &str, redirect: &str, auth_method: &str) -> Result<(String, String)> {
    let method = if matches!(auth_method, "none" | "client_secret_post" | "client_secret_basic") { auth_method } else { "none" };
    let body = serde_json::to_vec(&serde_json::json!({
        "client_name": "Ronic OS",
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": method
    }))
    .map_err(|error| err(error.to_string()))?;
    let (status, _, text) = https_exchange(
        "POST",
        endpoint,
        &[("Accept", "application/json"), ("Content-Type", "application/json")],
        &body,
    )?;
    if !(200..300).contains(&status) {
        return Err(err(format!("The app did not accept sign-in registration (HTTP {status}). Paste an OAuth Client ID under Advanced Authentication, then try again.")));
    }
    let value: serde_json::Value = serde_json::from_str(&text).unwrap_or(serde_json::json!({}));
    let id = value.get("client_id").and_then(serde_json::Value::as_str).unwrap_or("").trim().to_string();
    if id.is_empty() {
        return Err(err("The app did not return a sign-in client. Paste an OAuth Client ID under Advanced Authentication, then try again."));
    }
    let secret = value.get("client_secret").and_then(serde_json::Value::as_str).unwrap_or("").to_string();
    Ok((id, secret))
}

/// Sign in to a remote MCP app. The server publishes its OAuth endpoints and,
/// when it allows it, a public client, so the user does not create an OAuth app.
pub fn login_remote_mcp(
    provider: &str,
    mcp_url: &str,
    redirect_uri: Option<&str>,
    client_id: &str,
    client_secret: &str,
    scopes: &[String],
    extra: &[(String, String)],
) -> Result<OAuthTokens> {
    let found = discover(mcp_url)?;
    if !found.pkce {
        return Err(err(format!("{provider} sign-in does not accept PKCE.")));
    }
    let redirect = usable_redirect(redirect_uri).unwrap_or_else(|| DEFAULT_REDIRECT.to_string());
    let (id, secret) = if !client_id.trim().is_empty() {
        (client_id.trim().to_string(), client_secret.trim().to_string())
    } else if let Some(saved) = load_client(&found.issuer) {
        saved
    } else if !found.register.starts_with("https://") {
        return Err(err(format!("{provider} does not publish one-click sign-in. Paste an OAuth Client ID under Advanced Authentication, then try again.")));
    } else {
        let created = register_client(&found.register, &redirect, &found.auth_method)?;
        store_client(&found.issuer, &created.0, &created.1);
        created
    };
    let mut authorize_extra = extra.to_vec();
    push_unique(&mut authorize_extra, "resource", mcp_url.trim());
    let token_extra = vec![("resource".to_string(), mcp_url.trim().to_string())];
    // The catalog often has no scope list. The authorize page needs the scopes the server published.
    let published;
    let use_scopes: &[String] = if scopes.iter().any(|scope| !scope.trim().is_empty()) {
        scopes
    } else {
        published = found.scopes.clone();
        &published
    };
    let mut tokens = login(provider, &found.authorize, &found.token, Some(redirect.as_str()), &id, &secret, use_scopes, &authorize_extra, &token_extra)?;
    if tokens.identity.trim().is_empty() {
        tokens.identity = provider.trim().to_string();
    }
    tokens.client_id = id;
    tokens.token_url = found.token;
    tokens.resource = mcp_url.trim().to_string();
    Ok(tokens)
}

/// Token exchange. Providers differ on how a confidential client proves itself:
/// Google/GitHub/Microsoft read client_secret from the form, Notion/Canva/X
/// only accept HTTP Basic. Try the form first, then Basic on a client error,
/// and report the provider's own error text instead of a bare status.
fn exchange(provider: &str, token_url: &str, fields: &[(&str, &str)], client: &str, secret: &str) -> Result<serde_json::Value> {
    let post = |form: &[(&str, &str)], basic: bool| -> Result<(u16, serde_json::Value)> {
        let mut headers = vec![("Accept".to_string(), "application/json".to_string())];
        if basic {
            headers.push(("Authorization".to_string(), format!("Basic {}", STANDARD.encode(format!("{client}:{secret}")))));
        }
        let (status, raw) = crate::agent::http_call(crate::agent::HttpJob {
            method: "POST",
            url: token_url.to_string(),
            bearer: None,
            headers,
            json_body: None,
            form: Some(form.iter().map(|(key, value)| ((*key).to_string(), (*value).to_string())).collect()),
            limit: Duration::from_secs(30),
            cancel_on_refresh: false,
        })
        .map_err(|error| err(format!("{provider} did not complete the token exchange. {error}")))?;
        Ok((status, parse_body(&raw)))
    };
    let with_secret: Vec<(&str, &str)> = if secret.is_empty() {
        fields.to_vec()
    } else {
        let mut form = fields.to_vec();
        form.push(("client_secret", secret));
        form
    };
    let (mut status, mut body) = post(&with_secret, false)?;
    if !(200..300).contains(&status) && !secret.is_empty() && client_rejected(status, &body) {
        (status, body) = post(fields, true)?;
    }
    if !(200..300).contains(&status) {
        return Err(err(format!("{provider} did not complete the token exchange. {}", oauth_error_text(status, &body))));
    }
    Ok(body)
}

fn parse_body(raw: &str) -> serde_json::Value {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) {
        return value;
    }
    // A few token endpoints still answer form-encoded.
    let map: serde_json::Map<String, serde_json::Value> = crate::siwc::query_map(raw.trim())
        .into_iter()
        .map(|(key, value)| (key, serde_json::Value::String(value)))
        .collect();
    serde_json::Value::Object(map)
}

fn client_rejected(status: u16, body: &serde_json::Value) -> bool {
    let code = body.get("error").and_then(serde_json::Value::as_str).unwrap_or("");
    status == 401 || matches!(code, "invalid_client" | "unauthorized_client" | "invalid_request")
}

fn oauth_error_text(status: u16, body: &serde_json::Value) -> String {
    let code = body
        .get("error")
        .and_then(|value| value.as_str().map(str::to_string).or_else(|| value.get("code").and_then(serde_json::Value::as_str).map(str::to_string)))
        .unwrap_or_default();
    let detail = body
        .get("error_description")
        .or_else(|| body.get("message"))
        .or_else(|| body.pointer("/error/message"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let detail: String = detail.chars().take(240).collect();
    let mut text = format!("HTTP {status}");
    if !code.is_empty() {
        text.push_str(&format!(": {code}"));
    }
    if !detail.is_empty() {
        text.push_str(&format!(" ({detail})"));
    }
    if code == "invalid_grant" || detail.to_ascii_lowercase().contains("redirect") {
        text.push_str(". Check that the callback URL registered in the provider's app matches exactly.");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn oauth_errors_keep_the_provider_text() {
        let body = json!({"error": "invalid_grant", "error_description": "redirect_uri mismatch"});
        let text = oauth_error_text(400, &body);
        assert!(text.contains("invalid_grant") && text.contains("redirect_uri mismatch") && text.contains("callback URL"), "{text}");
        assert!(client_rejected(401, &json!({})));
        assert!(client_rejected(400, &json!({"error": "invalid_client"})));
        assert!(!client_rejected(400, &json!({"error": "invalid_grant"})));
    }

    #[test]
    fn form_encoded_token_bodies_parse() {
        let body = parse_body("access_token=gho_abc&scope=repo&token_type=bearer");
        assert_eq!(body["access_token"], "gho_abc");
        assert_eq!(parse_body("{\"access_token\":\"x\"}")["access_token"], "x");
    }

    #[test]
    fn the_supabase_callback_is_not_sent_to_providers() {
        assert_eq!(usable_redirect(Some("http://localhost:54321/callback")), None);
        assert_eq!(usable_redirect(Some("http://127.0.0.1:54321/callback")), None);
        assert_eq!(usable_redirect(None), None);
        assert_eq!(usable_redirect(Some("  ")), None);
        assert_eq!(usable_redirect(Some("http://127.0.0.1:53682/callback")).as_deref(), Some("http://127.0.0.1:53682/callback"));
        assert_eq!(usable_redirect(Some("http://localhost:53682/callback")).as_deref(), Some("http://127.0.0.1:53682/callback"));
    }

    #[test]
    fn protected_resource_metadata_is_read_from_the_header() {
        let header = "Bearer realm=\"OAuth\", resource_metadata=\"https://mcp.notion.com/.well-known/oauth-protected-resource/mcp\"";
        assert_eq!(
            auth_param(header, "resource_metadata").as_deref(),
            Some("https://mcp.notion.com/.well-known/oauth-protected-resource/mcp")
        );
        let urls = metadata_urls("https://mcp.notion.com");
        assert_eq!(urls, vec!["https://mcp.notion.com/.well-known/oauth-authorization-server"]);
        let tenant = metadata_urls("https://auth.example.com/tenant");
        assert_eq!(tenant[0], "https://auth.example.com/.well-known/oauth-authorization-server/tenant");
        let resources = resource_metadata_urls("https://mcp.notion.com/mcp");
        assert_eq!(resources[0], "https://mcp.notion.com/.well-known/oauth-protected-resource/mcp");
        assert_eq!(token_identity(&json!({"workspace_name": "Acme"}), "Notion"), "Acme");
        assert_eq!(token_identity(&json!({}), "Notion"), "");
        assert_eq!(registration_auth_method(&[]), "none");
        assert_eq!(registration_auth_method(&["none".into(), "client_secret_basic".into()]), "none");
        assert_eq!(registration_auth_method(&["client_secret_basic".into(), "client_secret_post".into()]), "client_secret_post");
        let scopes = string_list(Some(&json!(["org:read", "bad scope", "alerts:write"])));
        assert_eq!(scopes, vec!["org:read".to_string(), "alerts:write".to_string()]);
    }
}
