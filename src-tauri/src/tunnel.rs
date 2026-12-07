//! Public HTTPS tunnel for the local MCP bridge.
//!
//! Cloud clients reach the OAuth alias through the registered Ronic door or
//! this computer's current quick tunnel. Both addresses require desktop consent.

use crate::util::{now_ms, product_home};
use regex::Regex;
use serde::Serialize;
use tauri::Manager;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ALIAS_PORT: u16 = 8765;
const START_TIMEOUT_MS: u64 = 45_000;
const DOOR_ORIGIN: &str = "https://www.ronicos.com";
const DOOR_MCP: &str = "https://www.ronicos.com/mcp";
const DOOR_REGISTER: &str = "https://www.ronicos.com/api/mcp-register";

static LAST_MCP_CALL_MS: AtomicI64 = AtomicI64::new(0);
static LIFECYCLE: Mutex<()> = Mutex::new(());
static KEEP_RUNNING: AtomicBool = AtomicBool::new(false);
static PREINSTALLING: AtomicBool = AtomicBool::new(false);

struct TunnelState {
    child: Option<Child>,
    url: String,
    since_ms: i64,
    /// The door accepted this computer and its discovery answered as the site.
    edge_ok: bool,
    note: String,
}

static TUNNEL: Mutex<TunnelState> = Mutex::new(TunnelState {
    child: None,
    url: String::new(),
    since_ms: 0,
    edge_ok: false,
    note: String::new(),
});

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TunnelStatus {
    pub binary_present: bool,
    pub downloading: bool,
    pub running: bool,
    pub edge_ok: bool,
    pub public_url: String,
    pub public_mcp_url: String,
    pub since_ms: i64,
    pub last_mcp_call_ms: i64,
    pub note: String,
}

/// Called by the alias server whenever an authorized MCP request arrives. A
/// fresh timestamp after the tunnel is up is the only real proof that a web
/// harness connected.
pub fn record_mcp_call() {
    LAST_MCP_CALL_MS.store(now_ms(), Ordering::Relaxed);
}

pub fn binary_path() -> Option<PathBuf> {
    let local = product_home().join("bin").join(cloudflared_name());
    if local.is_file() {
        return Some(local);
    }
    crate::util::which("cloudflared").map(PathBuf::from)
}

fn cloudflared_name() -> &'static str {
    if cfg!(windows) { "cloudflared.exe" } else { "cloudflared" }
}

fn cloudflared_download() -> (&'static str, bool) {
    if cfg!(target_os = "windows") {
        ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-windows-amd64.exe", false)
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-arm64.tgz", true)
        } else {
            ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-darwin-amd64.tgz", true)
        }
    } else if cfg!(target_arch = "aarch64") {
        ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-arm64", false)
    } else {
        ("https://github.com/cloudflare/cloudflared/releases/latest/download/cloudflared-linux-amd64", false)
    }
}

pub fn status() -> TunnelStatus {
    let mut state = TUNNEL.lock().unwrap_or_else(|poison| poison.into_inner());
    check_child(&mut state);
    let running = state.child.is_some() && !state.url.is_empty();
    let public_mcp_url = connector_url(running, state.edge_ok, &state.url);
    TunnelStatus {
        binary_present: binary_path().is_some(),
        downloading: PREINSTALLING.load(Ordering::Relaxed),
        running,
        edge_ok: running && state.edge_ok,
        public_url: state.url.clone(),
        public_mcp_url,
        since_ms: state.since_ms,
        last_mcp_call_ms: LAST_MCP_CALL_MS.load(Ordering::Relaxed),
        note: state.note.clone(),
    }
}

fn check_child(state: &mut TunnelState) {
    if state.child.as_mut().is_some_and(|child| matches!(child.try_wait(), Ok(Some(_)))) {
        state.child = None;
        state.url.clear();
        state.edge_ok = false;
        state.note = "The public tunnel exited. Start it again to reconnect.".into();
    }
}

fn connector_url(running: bool, edge_ok: bool, tunnel: &str) -> String {
    if !running { return String::new(); }
    if edge_ok { DOOR_MCP.into() } else { join_mcp(tunnel) }
}

/// Keep the tunnel available and running: download cloudflared once, then
/// start the tunnel as soon as the local MCP alias is listening, so web
/// harnesses have a live public URL without anyone opening the Mesh studio.
/// The Start/Stop buttons there still override this.
pub fn ensure_installed(app: tauri::AppHandle) {
    let have_binary = binary_path().is_some();
    if !have_binary && PREINSTALLING.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(move || {
        let note = |line: String| {
            if let Some(state) = app.try_state::<crate::AppState>() {
                crate::util::ipc_push(&state.ipc, &line);
            }
        };
        if !have_binary {
            let outcome = download_blocking();
            PREINSTALLING.store(false, Ordering::Relaxed);
            match &outcome {
                Ok(done) => note(format!("cloudflared is installed. {done}")),
                Err(error) => {
                    note(format!("cloudflared did not install automatically: {error}. The Mesh studio's Download button retries."));
                    return;
                }
            }
        }
        for _ in 0..40 {
            if crate::mcp_acp_automesh::alias_ready() {
                break;
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        match start() {
            Ok(message) => note(format!("Public MCP tunnel is live. {message}")),
            Err(error) => note(format!("The public tunnel did not start automatically: {error}. Use Start public tunnel in the Mesh studio.")),
        }
    });
}

fn join_mcp(url: &str) -> String {
    let trimmed = url.trim_end_matches('/');
    if trimmed.ends_with("/mcp") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/mcp")
    }
}

/// `https://<tunnel>` with no path. Empty until cloudflared prints a URL.
pub fn public_site_origin() -> Option<String> {
    let state = TUNNEL.lock().unwrap_or_else(|poison| poison.into_inner());
    let parsed = url::Url::parse(state.url.trim()).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    Some(match parsed.port() {
        Some(port) => format!("https://{host}:{port}"),
        None => format!("https://{host}"),
    })
}

/// This PC often cannot open its own `*.trycloudflare.com` host. The browser
/// sign-in step is the local alias; ChatGPT's cloud still uses the public URL.
pub fn browser_authorize_url(url: &str) -> Option<String> {
    local_authorize_url(url, &public_site_origin()?)
}

fn local_authorize_url(raw: &str, site: &str) -> Option<String> {
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.origin().ascii_serialization() != site || parsed.path() != "/authorize"
        || !parsed.username().is_empty() || parsed.password().is_some() { return None; }
    let mut local = url::Url::parse(&format!("http://127.0.0.1:{ALIAS_PORT}/authorize")).ok()?;
    local.set_query(parsed.query());
    if !parsed.query_pairs().any(|(k, _)| k == "resource") {
        local.query_pairs_mut().append_pair("resource", &join_mcp(site));
    }
    Some(local.into())
}

pub fn start() -> Result<String, String> {
    let _lifecycle = LIFECYCLE.lock().unwrap_or_else(|err| err.into_inner());
    KEEP_RUNNING.store(true, Ordering::Release);
    ensure_edge_refresh();
    start_locked()
}

fn start_locked() -> Result<String, String> {
    let binary = binary_path().ok_or_else(|| {
        "cloudflared is not installed. Use Download cloudflared, or install it yourself and try again.".to_string()
    })?;
    if !crate::mcp_acp_automesh::alias_ready() {
        return Err(format!("The local MCP alias on port {ALIAS_PORT} is not up yet. Wait a moment and try again."));
    }
    {
        let mut state = TUNNEL.lock().unwrap_or_else(|poison| poison.into_inner());
        check_child(&mut state);
        if state.child.is_some() && !state.url.is_empty() {
            let url = state.url.clone();
            drop(state);
            publish_edge(&url);
            return Ok("The tunnel is already running.".into());
        }
        state.url = String::new();
        state.edge_ok = false;
        state.note = "Starting the tunnel.".into();
    }
    let mut command = Command::new(&binary);
    command
        .arg("tunnel")
        .arg("--url").arg(format!("http://127.0.0.1:{ALIAS_PORT}"))
        .arg("--no-autoupdate")
        .arg("--protocol").arg("http2")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_console(&mut command);
    let log = Arc::new(Mutex::new(String::new()));
    let mut child = command.spawn().map_err(|error| format!("cloudflared did not start: {error}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    if let Some(stdout) = stdout {
        spawn_log_reader(stdout, log.clone());
    }
    if let Some(stderr) = stderr {
        spawn_log_reader(stderr, log.clone());
    }
    let pattern = tunnel_url_pattern();
    let deadline = std::time::Instant::now() + Duration::from_millis(START_TIMEOUT_MS);
    let url = loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            let log_snapshot = log.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
            TUNNEL.lock().unwrap_or_else(|poison| poison.into_inner()).note = "cloudflared exited.".into();
            return Err(format!("cloudflared exited before the tunnel was ready. Last output: {}", tail(&log_snapshot, 600)));
        }
        let found = {
            let sink = log.lock().unwrap_or_else(|poison| poison.into_inner());
            pattern.find(&sink).map(|hit| hit.as_str().to_string())
        };
        if let Some(url) = found {
            break url;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let log_snapshot = log.lock().unwrap_or_else(|poison| poison.into_inner()).clone();
            TUNNEL.lock().unwrap_or_else(|poison| poison.into_inner()).note = "Tunnel start timed out.".into();
            return Err(format!("cloudflared did not report a URL in time. Last output: {}", tail(&log_snapshot, 600)));
        }
        std::thread::sleep(Duration::from_millis(300));
    };
    let note = {
        let mut state = TUNNEL.lock().unwrap_or_else(|poison| poison.into_inner());
        state.child = Some(child);
        state.url = url.clone();
        state.since_ms = now_ms();
        state.edge_ok = false;
        state.note = "Tunnel is live. Checking the public door.".into();
        state.note.clone()
    };
    publish_edge(&url);
    Ok(note)
}

/// Tell the Vercel door which quick-tunnel origin is this computer, then check
/// that the door really reaches the alias with the site issuer. A failed
/// register or an unhealthy door leaves the tunnel up; `status` then hands the
/// harness the tunnel's direct OAuth URL instead of a stable URL that cannot work.
fn publish_edge(upstream: &str) {
    let Ok(upstream) = tunnel_origin(upstream) else { return };
    let (healthy, note) = edge_health(&upstream);
    apply_edge_state(&upstream, healthy, note);
}

fn edge_health(upstream: &str) -> (bool, String) {
    match register_edge(upstream) {
        Err(error) => (
            false,
            format!(
                "The public door is not usable ({error}). The connector URL is this tunnel's direct address; it changes when the tunnel restarts."
            ),
        ),
        Ok(()) => match door_answer() {
            Err(reason) => (
                false,
                format!(
                    "The public door accepted this computer but is not serving it ({reason}). The connector URL is this tunnel's direct address; it changes when the tunnel restarts."
                ),
            ),
            Ok(()) => (true, format!("Tunnel is live. ChatGPT's server URL is {DOOR_MCP}.")),
        },
    }
}

fn apply_edge_state(upstream: &str, healthy: bool, note: String) {
    let mut state = TUNNEL.lock().unwrap_or_else(|poison| poison.into_inner());
    if tunnel_origin(&state.url).ok().as_deref() != Some(upstream) {
        return;
    }
    state.edge_ok = healthy;
    state.note = note;
}

/// A 2xx discovery whose resource is this site proves the door read the
/// registered upstream and proxied to an alias that advertises the right issuer.
fn door_answer() -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
        .map_err(|_| "no door client".to_string())?;
    let response = client
        .get(format!("{DOOR_ORIGIN}/.well-known/oauth-protected-resource/mcp"))
        .send()
        .map_err(|_| "the door did not answer".to_string())?;
    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().unwrap_or_default();
        // The public route names the failing side; keep that wording.
        let detail = if body.contains("door database key is not authorized") || body.contains("door rejected the tunnel") {
            "the door cannot read its database; check the Vercel Supabase keys"
        } else if body.contains("door database schema is not deployed") {
            "the door schema is not deployed in Supabase"
        } else if body.contains("door is not configured") {
            "the door is not configured on Vercel"
        } else if body.contains("this computer is not connected") {
            "the door has no live registration"
        } else {
            "the door refused the request"
        };
        return Err(format!("HTTP {status}: {detail}"));
    }
    let doc = response
        .json::<serde_json::Value>()
        .map_err(|_| "the door returned no discovery document".to_string())?;
    let resource = doc.get("resource").and_then(|value| value.as_str()).unwrap_or("");
    if resource != DOOR_MCP {
        return Err("the door advertises a different issuer".into());
    }
    // Older door deployments serve discovery but lose the browser after the user approves.
    let poll = client.get(format!("{DOOR_ORIGIN}/oauth/pending")).send()
        .map_err(|_| "the consent route did not answer".to_string())?;
    if poll.status().as_u16() != 410 {
        return Err("the hosted consent route needs the MCP web update".into());
    }
    Ok(())
}

fn ensure_edge_refresh() {
    static STARTED: AtomicBool = AtomicBool::new(false);
    if STARTED.swap(true, Ordering::Relaxed) {
        return;
    }
    std::thread::spawn(|| loop {
        let healthy = TUNNEL.lock().unwrap_or_else(|err| err.into_inner()).edge_ok;
        std::thread::sleep(Duration::from_secs(if healthy { 300 } else { 30 }));
        let _lifecycle = LIFECYCLE.lock().unwrap_or_else(|err| err.into_inner());
        if !KEEP_RUNNING.load(Ordering::Acquire) { continue; }
        let upstream = {
            let mut state = TUNNEL.lock().unwrap_or_else(|err| err.into_inner());
            check_child(&mut state);
            state.url.clone()
        };
        if upstream.is_empty() {
            if let Err(error) = start_locked() {
                TUNNEL.lock().unwrap_or_else(|err| err.into_inner()).note = error;
            }
        } else {
            publish_edge(&upstream);
        }
    });
}

fn register_edge(upstream: &str) -> Result<(), String> {
    let upstream = tunnel_origin(upstream)?;
    let home = product_home();
    let token = bridge_token(&home);
    if token.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err("missing bridge token".into());
    }
    let secret = door_secret(&home);
    if secret.len() < 16 {
        return Err("missing door secret".into());
    }
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(8))
        .build()
        .map_err(|_| "could not be reached".to_string())?;
    let response = client
        .post(DOOR_REGISTER)
        .json(&serde_json::json!({ "upstream": upstream, "token": token, "secret": secret }))
        .send()
        .map_err(|_| "could not be reached".to_string())?;
    if response.status().is_success() {
        return Ok(());
    }
    let code = response.status();
    let body = response.text().unwrap_or_default();
    let error = serde_json::from_str::<serde_json::Value>(&body).ok();
    let detail = error.as_ref().and_then(|value| value["error"].as_str()).unwrap_or("registration failed");
    Err(format!("{detail} ({code})"))
}

fn tunnel_origin(raw: &str) -> Result<String, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|_| "bad tunnel url".to_string())?;
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    let path_ok = parsed.path() == "/" || parsed.path().is_empty();
    let name_ok = host
        .strip_suffix(".trycloudflare.com")
        .is_some_and(|name| !name.is_empty() && !name.contains('.') && name.bytes().all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-'));
    if parsed.scheme() != "https" || parsed.port().is_some() || !parsed.username().is_empty() || !path_ok || !name_ok {
        return Err("bad tunnel url".into());
    }
    Ok(format!("https://{host}"))
}

pub fn stop() -> Result<String, String> {
    let _lifecycle = LIFECYCLE.lock().unwrap_or_else(|err| err.into_inner());
    KEEP_RUNNING.store(false, Ordering::Release);
    let mut state = TUNNEL.lock().unwrap_or_else(|poison| poison.into_inner());
    match state.child.as_mut() {
        Some(child) => {
            let pid = child.id();
            kill_tree(pid);
            let _ = child.kill();
            let _ = child.wait();
            state.child = None;
            state.url = String::new();
            state.since_ms = 0;
            state.edge_ok = false;
            state.note = "Tunnel stopped.".into();
            Ok("Tunnel stopped.".into())
        }
        None => {
            state.url = String::new();
            state.edge_ok = false;
            state.note = String::new();
            Ok("No tunnel was running.".into())
        }
    }
}

fn tunnel_url_pattern() -> Regex {
    Regex::new(r"https://[a-zA-Z0-9-]+\.trycloudflare\.com").expect("tunnel url pattern")
}

fn spawn_log_reader<R: std::io::Read + Send + 'static>(stream: R, log: Arc<Mutex<String>>) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let mut sink = log.lock().unwrap_or_else(|poison| poison.into_inner());
            sink.push_str(&line);
            sink.push('\n');
            if sink.len() > 32_768 {
                let mut from = sink.len() - 32_768;
                while !sink.is_char_boundary(from) { from += 1; }
                sink.drain(..from);
            }
        }
    });
}

fn hide_console(command: &mut Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // CREATE_NO_WINDOW: no console window next to the desktop app.
        command.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    {
        let _ = command;
    }
}

/// cloudflared spawns helper processes; take the whole tree down.
fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let mut command = Command::new("taskkill");
        command.args(["/PID", &pid.to_string(), "/T", "/F"]);
        hide_console(&mut command);
        let _ = command.status();
    }
    #[cfg(not(windows))]
    {
        let pid = pid.to_string();
        let _ = Command::new("kill").args(["-TERM", &pid]).status();
        std::thread::sleep(Duration::from_millis(250));
        let _ = Command::new("kill").args(["-KILL", &pid]).status();
    }
}

/// Download the platform-native cloudflared binary into the product home.
/// Runs on a blocking thread; reqwest::blocking panics inside the async runtime.
pub fn download_blocking() -> Result<String, String> {
    let dir = product_home().join("bin");
    std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let final_path = dir.join(cloudflared_name());
    let part_path = dir.join(format!("{}.part", cloudflared_name()));
    let (download_url, archive) = cloudflared_download();
    let response = reqwest::blocking::Client::builder()
        .connect_timeout(Duration::from_secs(20))
        .build()
        .map_err(|error| error.to_string())?
        .get(download_url)
        .send()
        .map_err(|error| format!("The download did not start: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("The download server answered {}.", response.status()));
    }
    let bytes = response.bytes().map_err(|error| format!("The download did not finish: {error}"))?;
    if bytes.len() < 5_000_000 {
        return Err("The download was smaller than cloudflared should be, so it was discarded.".into());
    }
    if archive {
        if !bytes.starts_with(&[0x1f, 0x8b]) {
            return Err("The download was not a gzip archive, so it was discarded.".into());
        }
        let archive_path = dir.join("cloudflared.download.tgz");
        let extract_dir = dir.join(format!("cloudflared-extract-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&extract_dir);
        std::fs::create_dir_all(&extract_dir).map_err(|error| error.to_string())?;
        std::fs::write(&archive_path, &bytes).map_err(|error| error.to_string())?;
        let archive_arg = archive_path.display().to_string();
        let extract_arg = extract_dir.display().to_string();
        let status = Command::new("tar")
            .args(["-xzf", &archive_arg, "-C", &extract_arg])
            .status()
            .map_err(|error| format!("could not extract cloudflared: {error}"))?;
        let _ = std::fs::remove_file(&archive_path);
        if !status.success() {
            let _ = std::fs::remove_dir_all(&extract_dir);
            return Err("could not extract the cloudflared archive".into());
        }
        let extracted = find_binary(&extract_dir).ok_or_else(|| "the cloudflared archive had no executable".to_string())?;
        if final_path.exists() {
            let _ = std::fs::remove_file(&final_path);
        }
        std::fs::rename(&extracted, &final_path).map_err(|error| error.to_string())?;
        let _ = std::fs::remove_dir_all(&extract_dir);
    } else {
        let valid = if cfg!(windows) {
            bytes.starts_with(b"MZ")
        } else {
            bytes.starts_with(&[0x7f, b'E', b'L', b'F'])
        };
        if !valid {
            return Err("the download was not a native cloudflared executable, so it was discarded.".into());
        }
        std::fs::write(&part_path, &bytes).map_err(|error| error.to_string())?;
        std::fs::rename(&part_path, &final_path).map_err(|error| error.to_string())?;
    }
    make_executable(&final_path);
    Ok(format!("cloudflared is ready at {}.", final_path.display()))
}

fn find_binary(root: &std::path::Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().and_then(|name| name.to_str()) == Some("cloudflared") {
            return Some(path);
        }
        if path.is_dir() {
            if let Some(found) = find_binary(&path) {
                return Some(found);
            }
        }
    }
    None
}

fn make_executable(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(path) {
            let mut permissions = metadata.permissions();
            permissions.set_mode(0o755);
            let _ = std::fs::set_permissions(path, permissions);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}

fn tail(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.trim().to_string();
    }
    let clipped: String = text.chars().skip(count - max_chars).collect();
    clipped.trim().to_string()
}

fn bridge_token(home: &std::path::Path) -> String {
    std::fs::read_to_string(home.join("bridge-token")).unwrap_or_default().trim().to_string()
}

/// `MCP_DOOR_SECRET` when it is at least 16 characters, otherwise the `door-secret` file.
fn door_secret(home: &std::path::Path) -> String {
    let from_env = std::env::var("MCP_DOOR_SECRET").unwrap_or_default();
    let from_env = from_env.trim();
    if from_env.len() >= 16 {
        return from_env.to_string();
    }
    std::fs::read_to_string(home.join("door-secret")).unwrap_or_default().trim().to_string()
}

#[tauri::command]
pub async fn mesh_tunnel_status() -> Result<TunnelStatus, String> {
    Ok(status())
}

// Older Dock builds call this when copying the URL. Approval always belongs to a specific request.
#[tauri::command]
pub async fn mesh_arm_connector() -> Result<(), String> {
    crate::mcp_oauth::store().map(|_| ())
}

#[tauri::command]
pub async fn mesh_oauth_pending() -> Result<Vec<crate::mcp_oauth::Consent>, String> {
    crate::mcp_oauth::pending_consent()
}

#[tauri::command]
pub async fn mesh_approve_connector(ticket: String) -> Result<String, String> {
    crate::mcp_oauth::decide_consent(&ticket, true)
}

#[tauri::command]
pub async fn mesh_dismiss_connector(ticket: String) -> Result<String, String> {
    crate::mcp_oauth::decide_consent(&ticket, false)
}

#[tauri::command]
pub async fn mesh_tunnel_start() -> Result<TunnelStatus, String> {
    tauri::async_runtime::spawn_blocking(start).await.map_err(|error| error.to_string())??;
    Ok(status())
}

#[tauri::command]
pub async fn mesh_tunnel_stop() -> Result<TunnelStatus, String> {
    tauri::async_runtime::spawn_blocking(stop).await.map_err(|error| error.to_string())??;
    Ok(status())
}

#[tauri::command]
pub async fn mesh_tunnel_download() -> Result<TunnelStatus, String> {
    tauri::async_runtime::spawn_blocking(download_blocking).await.map_err(|error| error.to_string())??;
    let mut view = status();
    view.note = "cloudflared downloaded. Start the tunnel when you want web harnesses on MCP.".into();
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tunnel_url_pattern_reads_quick_tunnel_output() {
        let pattern = tunnel_url_pattern();
        let log = "2026-10-25T00:00:00Z INF |  https://example-random-words.trycloudflare.com  |\nnoise";
        assert_eq!(pattern.find(log).unwrap().as_str(), "https://example-random-words.trycloudflare.com");
        assert!(pattern.find("no url here").is_none());
    }

    #[test]
    fn mcp_url_joins_path() {
        assert_eq!(join_mcp("https://x.trycloudflare.com"), "https://x.trycloudflare.com/mcp");
        assert_eq!(join_mcp("https://x.trycloudflare.com/"), "https://x.trycloudflare.com/mcp");
    }

    #[test]
    fn idle_tunnel_reports_no_evidence() {
        let view = status();
        assert!(!view.running);
        assert!(!view.edge_ok);
        assert_eq!(view.public_mcp_url, "");
        assert_eq!(view.public_mcp_url, "");
    }

    #[test]
    fn unhealthy_door_falls_back_to_direct_oauth() {
        let tunnel = "https://example-words.trycloudflare.com";
        assert_eq!(connector_url(false, false, tunnel), "");
        assert_eq!(connector_url(true, true, tunnel), "https://www.ronicos.com/mcp");
        assert_eq!(connector_url(true, false, tunnel), "https://example-words.trycloudflare.com/mcp");
    }

    #[test]
    fn public_connector_url_is_the_site_origin() {
        assert_eq!(tunnel_origin("https://Example-Words.trycloudflare.com").as_deref(), Ok("https://example-words.trycloudflare.com"));
        assert!(tunnel_origin("https://evil.example").is_err());
        assert!(tunnel_origin("http://example-words.trycloudflare.com").is_err());
        assert!(tunnel_origin("https://example-words.trycloudflare.com/mcp").is_err());
        assert!(tunnel_origin("https://user@example-words.trycloudflare.com").is_err());
    }

    #[test]
    fn local_authorize_keeps_the_encoded_query() {
        let raw = "https://identifying-epa-sussex-forgotten.trycloudflare.com/authorize?response_type=code&redirect_uri=https%3A%2F%2Fchatgpt.com%2Fconnector_platform_oauth_redirect&scope=offline_access+ronic&code_challenge=PaACdgVzTXtqMHNOQAymQsZtZ7McoJkT_eaMQcED-Y0";
        let site = "https://identifying-epa-sussex-forgotten.trycloudflare.com";
        let local = local_authorize_url(raw, site).unwrap();
        assert_eq!(
            local,
            format!("http://127.0.0.1:{ALIAS_PORT}/authorize?response_type=code&redirect_uri=https%3A%2F%2Fchatgpt.com%2Fconnector_platform_oauth_redirect&scope=offline_access+ronic&code_challenge=PaACdgVzTXtqMHNOQAymQsZtZ7McoJkT_eaMQcED-Y0&resource=https%3A%2F%2Fidentifying-epa-sussex-forgotten.trycloudflare.com%2Fmcp")
        );
        assert!(browser_authorize_url("https://identifying-epa-sussex-forgotten.trycloudflare.com/mcp").is_none());
        assert!(browser_authorize_url("https://chatgpt.com/authorize?code=1").is_none());
        assert!(browser_authorize_url("http://evil.trycloudflare.com/authorize").is_none());
    }
}
