//! The 3-pillar computer-use subsystem.
//!
//! Pillar 1 — per-bot separate mini windows: every bot gets its own floating
//! PiP `WebviewWindow` with an isolated on-disk browser profile, a virtual
//! cursor HUD, and synthetic DOM driving inside that window only. The user's
//! physical mouse and keyboard are never touched.
//!
//! Pillar 2 — native OS UIAutomation driver: walks the Windows control-view
//! tree and triggers buttons (`InvokePattern`) / fills inputs
//! (`ValuePattern`) in the background. Nothing here moves the OS cursor;
//! the coordinate fallback posts `WM_LBUTTONDOWN` straight to the target
//! window instead of synthesizing global input.
//!
//! Pillar 3 — Set-of-Marks vision overlay: captures the target window buffer,
//! fuses UIA bounding rectangles onto it, stamps high-contrast numbered badges
//! in Rust, and keeps an exact `mark_id -> pixel center` registry so a vision
//! model can ground a click by number.

use crate::error::{err, Result};
use crate::util::safe_id_component;
use crate::workspace_apps::WebAppBounds;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::Duration;
use tauri::webview::{DownloadEvent, NewWindowResponse, PageLoadEvent};
use tauri::{AppHandle, Emitter, Manager, Webview, WebviewBuilder, WebviewUrl, WebviewWindowBuilder};

// ---------------------------------------------------------------------------
// Shared state — plain statics so both Tauri commands and Code Mode (which
// only receives a DB connection) can reach the same registries.
// ---------------------------------------------------------------------------

static SOM_MARKS: OnceLock<Mutex<DesktopMarks>> = OnceLock::new();
static MINI_WINDOWS: OnceLock<Mutex<HashMap<String, BotMiniWindowInstance>>> = OnceLock::new();
static SHELL_STATES: OnceLock<Mutex<HashMap<String, ShellState>>> = OnceLock::new();
static EXPANDED_MINI_WINDOWS: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
static SPAWNING_MINI_WINDOWS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
static EMERGENCY_HALT: AtomicBool = AtomicBool::new(false);
pub(crate) const BROWSER_CONTROL_IDS: std::ops::RangeInclusive<i64> = 1..=9_007_199_254_740_991;

#[derive(Clone, Default)]
struct DesktopWindow {
    title: String,
    #[cfg(windows)]
    hwnd: isize,
    #[cfg(windows)]
    process_id: u32,
}

#[cfg(windows)]
impl DesktopWindow {
    fn live_hwnd(&self) -> Option<windows::Win32::Foundation::HWND> {
        use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;

        let hwnd = native_hwnd(self.hwnd);
        let mut process_id = 0;
        let thread_id = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut process_id)) };
        (thread_id != 0 && process_id == self.process_id).then_some(hwnd)
    }
}

#[derive(Default)]
struct DesktopMarks {
    window: DesktopWindow,
    nodes: Vec<UIAControlNode>,
    last_id: u32,
}

impl DesktopMarks {
    fn replace(&mut self, window: DesktopWindow, nodes: &mut [UIAControlNode]) -> Result<()> {
        let next = self.last_id.checked_add(nodes.len() as u32).ok_or_else(|| err("desktop mark ids exhausted"))?;
        for (id, node) in (self.last_id..next).zip(nodes.iter_mut()) {
            node.mark_id = id + 1;
        }
        self.last_id = next;
        self.window = window;
        self.nodes = nodes.to_vec();
        Ok(())
    }
}

fn som_marks() -> MutexGuard<'static, DesktopMarks> {
    SOM_MARKS.get_or_init(|| Mutex::new(DesktopMarks::default())).lock().unwrap_or_else(|poison| poison.into_inner())
}

fn mini_windows() -> MutexGuard<'static, HashMap<String, BotMiniWindowInstance>> {
    MINI_WINDOWS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|poison| poison.into_inner())
}

fn shell_states() -> MutexGuard<'static, HashMap<String, ShellState>> {
    SHELL_STATES.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Bots whose window is mid-spawn. Their registry entry is pre-inserted before
/// the window exists (mini_shell_boot reads the handle from it), so the
/// dead-window prune must not eat it — a pruned handle makes the shell boot as
/// "@bot". Cleared by the guard's Drop, so a failed spawn self-cleans.
fn spawning_windows() -> MutexGuard<'static, HashSet<String>> {
    SPAWNING_MINI_WINDOWS.get_or_init(|| Mutex::new(HashSet::new())).lock().unwrap_or_else(|poison| poison.into_inner())
}

struct SpawnGuard(String);

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        spawning_windows().remove(&self.0);
    }
}

pub fn mini_is_expanded(app: &AppHandle, bot_id: &str) -> bool {
    app.get_window(&mini_label(bot_id).unwrap_or_default()).is_some()
        && EXPANDED_MINI_WINDOWS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|poison| poison.into_inner()).get(bot_id.trim()).copied().unwrap_or(false)
}

fn mark_mini_expanded(bot_id: &str, expanded: bool) {
    let changed = {
        let mut expanded_map = EXPANDED_MINI_WINDOWS.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|poison| poison.into_inner());
        let changed = expanded_map.get(bot_id.trim()).copied() != Some(expanded);
        expanded_map.insert(bot_id.trim().to_string(), expanded);
        changed
    };
    if changed {
        // Ownership just switched hosts. The old host's hole is meaningless in
        // the new one — applying it is what painted the page over the wrong
        // window — so park until the new host reports its own rect.
        update_shell_state(bot_id, |state| {
            state.expanded = expanded;
            state.expanded_content = [0.0, 0.0, 0.0, 0.0];
            state.embedded_host_visible = false;
        });
    }
}

#[cfg(windows)]
/// True only while the browser's own HWND is a real window. A browser left
/// parented to a mini computer window that died stays registered in Tauri but
/// its HWND is gone: it never paints again, and reparenting into it fails with
/// E_INVALIDARG (0x80070057).
fn chrome_webview_is_live(webview: &Webview<tauri::Wry>) -> bool {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::IsWindow;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        // with_webview dispatches on the main thread; the runtime has a fast
        // path when the caller already is the main thread, so this is safe to
        // call from a window-event handler or a blocking command thread.
        if webview
            .with_webview(move |view| {
                let mut container = HWND::default();
                let resolved = unsafe { view.controller().ParentWindow(&mut container).is_ok() };
                let live = resolved && unsafe { IsWindow(Some(container)).as_bool() };
                let _ = tx.send(live);
            })
            .is_err()
        {
            return false;
        }
        rx.recv().unwrap_or(false)
    }
    #[cfg(not(windows))]
    {
        let _ = webview;
        true
    }
}

/// Closes a dead-but-registered browser so the next ensure_chrome builds a
/// fresh one instead of reusing a corpse. Returns true when one was dropped.
fn drop_dead_browser(app: &AppHandle, bot_id: &str) -> bool {
    let Ok(label) = chrome_label(bot_id) else { return false };
    let Some(webview) = app.get_webview(&label) else { return false };
    if chrome_webview_is_live(&webview) {
        return false;
    }
    let _ = webview.close();
    true
}

fn reparent_chrome(app: &AppHandle, bot_id: &str, expanded: bool) -> Result<()> {
    // A corpse can't be moved, and trying fails with E_INVALIDARG — drop it so
    // the caller recreates a fresh one inside the new window.
    if drop_dead_browser(app, bot_id) {
        return Ok(());
    }
    let Some(chrome) = app.get_webview(&chrome_label(bot_id)?) else { return Ok(()) };
    let parent_label = if expanded { mini_label(bot_id)? } else { "main".to_string() };
    if chrome.window().label() == parent_label {
        mark_mini_expanded(bot_id, expanded);
        return Ok(());
    }
    let parent = app.get_window(&parent_label).ok_or_else(|| err("parent window not found"))?;
    // Move the child webview via Tauri so wry keeps controller ownership on WRY_WEBVIEW and Tauri updates its parent window.
    chrome.reparent(&parent).map_err(|error| err(error.to_string()))?;
    mark_mini_expanded(bot_id, expanded);
    Ok(())
}

fn clip80(text: &str) -> String {
    text.chars().take(80).collect()
}

fn fold_name(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

/// Exact name, or the clipped 80-character prefix the registry stored.
fn uia_value_matches(actual: &str, requested: &str) -> bool {
    actual.replace("\r\n", "\n") == requested.replace("\r\n", "\n")
}

fn names_match(stored: &str, live: &str) -> bool {
    let stored_folded = fold_name(stored);
    let live_folded = fold_name(live);
    if stored_folded.is_empty() || live_folded.is_empty() {
        return false;
    }
    if stored_folded == live_folded {
        return true;
    }
    // clip80 keeps the first 80 characters, so that stored name is a prefix of the live one.
    stored.chars().count() >= 80 && live_folded.starts_with(&stored_folded)
}

fn pick_mark(nodes: &[UIAControlNode], query: &str) -> std::result::Result<u32, String> {
    let wanted = fold_name(query);
    if wanted.is_empty() {
        return Err("name the desktop control to use".into());
    }
    let mut best: Vec<(u32, String)> = Vec::new();
    let mut top = 0i32;
    for node in nodes {
        if node.origin == "simulated" {
            continue;
        }
        let name = fold_name(&node.name);
        if name.is_empty() {
            continue;
        }
        let score = if name == wanted {
            100
        } else if name.split(' ').any(|word| word == wanted) {
            80
        } else if name.contains(&wanted) {
            50
        } else {
            0
        };
        if score == 0 {
            continue;
        }
        if score > top {
            top = score;
            best.clear();
        }
        if score == top {
            best.push((node.mark_id, node.name.clone()));
        }
    }
    if best.is_empty() {
        return Err(format!("no desktop control matching '{query}'. Inspect the window first."));
    }
    if best.len() > 1 {
        let names = best.iter().map(|(id, name)| format!("#{id} {name}")).collect::<Vec<_>>().join(", ");
        return Err(format!("more than one control matches '{query}': {names}. Pass its mark id."));
    }
    Ok(best[0].0)
}

fn json_u32(value: &serde_json::Value) -> Option<u32> {
    value.as_u64().and_then(|n| u32::try_from(n).ok()).or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// Mark number, or the cached live control named by match / name / query.
/// Never guesses mark 1.
pub fn resolve_desktop_mark(args: &serde_json::Value) -> std::result::Result<u32, String> {
    const ID_KEYS: [&str; 4] = ["mark_id", "markId", "mark", "id"];
    for key in ID_KEYS {
        if let Some(id) = args.get(key).and_then(json_u32) {
            if id == 0 {
                return Err("mark id 0 is not a control. Inspect the window and use the mark number it returned.".into());
            }
            return Ok(id);
        }
    }
    let mut query = String::new();
    for key in ["match", "name", "query"] {
        if let Some(text) = args.get(key).and_then(|value| value.as_str()) {
            let text = text.trim();
            if !text.is_empty() {
                query = text.to_string();
                break;
            }
        }
    }
    if query.is_empty() {
        for key in ID_KEYS {
            if let Some(text) = args.get(key).and_then(|value| value.as_str()) {
                let text = text.trim();
                if !text.is_empty() {
                    query = text.to_string();
                    break;
                }
            }
        }
    }
    if query.is_empty() {
        return Err("pass a mark id from the last inspect, or match the control's name".into());
    }
    pick_mark(&som_marks().nodes, &query)
}

// ---------------------------------------------------------------------------
// Data model
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UIAControlNode {
    pub mark_id: u32,
    /// "Button" | "Edit" | "ComboBox" | "CheckBox" | "MenuItem" | "TabItem" | "Hyperlink" | "CanvasRegion"
    pub control_type: String,
    pub name: String,
    pub automation_id: String,
    pub class_name: String,
    /// [x, y, width, height] in Windows screen coordinates.
    pub bounds: [i32; 4],
    /// Exact pixel center the SoM engine resolves a mark to.
    pub center_xy: [i32; 2],
    pub supports_background_invoke: bool,
    pub supports_background_value: bool,
    /// "uia" for live OS accessibility nodes, "simulated" for the offline fallback set.
    pub origin: String,
    #[cfg(windows)]
    #[serde(skip)]
    runtime_id: Vec<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SoMAnnotatedSnapshot {
    pub window_title: String,
    pub capture_source: String,
    pub capture_ms: u32,
    pub total_marks: usize,
    pub annotated_image_base64: String,
    pub mark_registry: Vec<UIAControlNode>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BotMiniWindowInstance {
    pub bot_id: String,
    pub bot_handle: String,
    pub window_label: String,
    pub current_url_or_app: String,
    /// "pip_isolated" | "human_takeover" | "closed"
    pub mode: String,
    pub virtual_cursor_xy: [i32; 2],
    pub active_driver: String,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MiniWindowNode {
    pub id: i64,
    pub tag: String,
    pub label: String,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct MiniWindowMedia {
    pub playing: bool,
    pub paused: bool,
    pub current_time: f64,
    pub duration: f64,
    pub muted: bool,
    /// "" | "skipped" | "waiting" | "unskippable". An ad is not the video.
    #[serde(default)]
    pub ad: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MiniWindowHit {
    pub window_label: String,
    pub url: String,
    pub title: String,
    pub text: String,
    pub nodes: Vec<MiniWindowNode>,
    #[serde(default, skip_serializing)]
    document_token: i64,
    #[serde(default)]
    pub media: Option<MiniWindowMedia>,
    #[serde(default)]
    pub ready: String,
    /// What a smart action picked, e.g. "clicked [12] button Add to cart".
    #[serde(default)]
    pub note: Option<String>,
    /// "sign-in" | "no-composer" | "composer-ready" | "" — why a prompt cannot be written yet.
    #[serde(default)]
    pub blocker: String,
    pub ms: i64,
    /// Character index this text slice started at. 0 when the page script is old.
    #[serde(default)]
    pub text_from: i64,
    /// Character index just past this slice. Equals `text_len` when nothing remains.
    #[serde(default)]
    pub text_next: i64,
    /// Full page text length before the 1200-character slice.
    #[serde(default)]
    pub text_len: i64,
    /// How many visible controls were skipped before this slice.
    #[serde(default)]
    pub control_from: i64,
    /// Control index just past this slice.
    #[serde(default)]
    pub control_next: i64,
    /// Visible controls on the page, before the 40-control slice.
    #[serde(default)]
    pub control_count: i64,
}

// ---------------------------------------------------------------------------
// Mini computer shell — the per-bot desktop (Files / Chrome / Terminal).
// The shell webview owns the UI; the Rust registry below is the single
// source of truth the agent reads, so both sides always agree.
// ---------------------------------------------------------------------------

/// One Chrome tab in the bot's mini computer.
///
/// Tabs share one webview. wry 0.57 builds a fresh WebView2 environment per
/// webview, and WebView2 forbids two environments on one user-data folder, so
/// a background tab cannot keep a live page. Switching tabs reloads the saved
/// URL. That is a platform limit, not a missing call.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellTab {
    pub id: String,
    pub url: String,
    pub title: String,
}

/// A file Chrome saved into this bot's workspace `downloads` folder.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellDownload {
    pub name: String,
    pub path: String,
    pub bytes: u64,
}

/// Shell desktop state for one bot's mini computer.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShellState {
    /// "desktop" | "chrome" | "files" | "terminal"
    pub app: String,
    pub tabs: Vec<ShellTab>,
    pub active_tab: String,
    pub chrome_visible: bool,
    /// [x, y, w, h] in CSS px — the dock's Chrome hole. Empty until that shell reports it.
    pub content: [f64; 4],
    /// The expanded window's Chrome hole. Never reuse `content` here: those numbers
    /// belong to the main window and paint the page in the wrong place.
    #[serde(default)]
    pub expanded_content: [f64; 4],
    /// The shell's real devicePixelRatio (window.scale_factor() can lie for
    /// freshly created windows on Windows — trust the page's own value).
    pub dpr: f64,
    /// True only while the chat dock reports a visible Chrome content slot.
    pub embedded_host_visible: bool,
    /// True while this computer is expanded to its own window. Flows to the
    /// shells so the dock can say "running in its own window" instead of
    /// showing an empty Chrome hole.
    #[serde(default)]
    pub expanded: bool,
    /// Recent page navigations (newest first, capped) — the Chrome app's
    /// history button reads this.
    pub history: Vec<String>,
    /// Files this Chrome saved into the bot workspace (newest first, capped).
    #[serde(default)]
    pub downloads: Vec<ShellDownload>,
    /// Last ZoomFactor applied to the Chrome webview (runtime-only).
    #[serde(skip)]
    pub applied_zoom: f64,
}

impl Default for ShellState {
    fn default() -> Self {
        Self {
            app: "desktop".into(),
            tabs: Vec::new(),
            active_tab: String::new(),
            chrome_visible: false,
            content: [0.0, 0.0, 0.0, 0.0],
            expanded_content: [0.0, 0.0, 0.0, 0.0],
            dpr: 1.0,
            embedded_host_visible: false,
            expanded: false,
            history: Vec::new(),
            downloads: Vec::new(),
            applied_zoom: 0.0,
        }
    }
}

pub fn shell_state(bot_id: &str) -> ShellState {
    shell_states()
        .get(bot_id.trim())
        .cloned()
        .unwrap_or_default()
}

/// Applies `f` to the bot's shell state (inserting a default when missing).
pub fn update_shell_state<R>(bot_id: &str, f: impl FnOnce(&mut ShellState) -> R) -> R {
    let mut states = shell_states();
    let state = states.entry(bot_id.trim().to_string()).or_default();
    f(state)
}

/// Returns the bot's display handle from the mini window registry,
/// falling back to "@bot" when no entry exists yet.
pub fn bot_handle_of(_app: &AppHandle, bot_id: &str) -> String {
    mini_windows()
        .get(bot_id.trim())
        .map(|entry| entry.bot_handle.clone())
        .unwrap_or_else(|| "@bot".into())
}

/// Keeps the existing Browser tab as a second view of this same live Chrome,
/// without creating the legacy botscreen browser or opening a floating window.
pub fn show_embedded_chrome(app: &AppHandle, bot_id: &str, url: &str, bounds: WebAppBounds, focus: bool) -> Result<()> {
    let id = safe_id_component(bot_id)?.to_string();
    let parsed = agent_url_allowed(url)?;
    let home = crate::util::product_home();
    let handle = bot_handle_of(app, &id);
    open_chrome_tab(app, &home, &id, &handle, parsed, true)?;
    let scale = app.get_window("main").ok_or_else(|| err("main window is not open"))?.scale_factor().unwrap_or(1.0);
    update_shell_state(&id, |s| {
        s.content = [bounds.x, bounds.y, bounds.width, bounds.height];
        s.embedded_host_visible = true;
        s.dpr = scale;
    });
    apply_chrome_visibility(app, &id);
    if focus {
        if let Some(view) = app.get_webview(&chrome_label(&id)?) {
            let _ = view.set_focus();
        }
    }
    broadcast_shell(app, &id, "embedded_browser");
    Ok(())
}

pub fn hide_embedded_chrome(app: &AppHandle, bot_id: &str) {
    update_shell_state(bot_id, |state| state.embedded_host_visible = false);
    if let Some(view) = app.get_webview(&chrome_label(bot_id).unwrap_or_default()) {
        let _ = view.hide();
        let _ = view.set_bounds(tauri::Rect {
            position: tauri::Position::Physical(tauri::PhysicalPosition::new(-10000, -10000)),
            size: tauri::Size::Physical(tauri::PhysicalSize::new(1, 1)),
        });
    }
}

/// Pushes the full shell + instance snapshot to every window listening on
/// `ronic://mini-computer` (the shell webview syncs its UI from this).
pub fn broadcast_shell(app: &AppHandle, bot_id: &str, action: &str) {
    let mut shell = shell_state(bot_id);
    // The shells read expansion from this broadcast — report the real thing
    // (window actually open), so a window that died without an event can't
    // leave the dock stuck on "running in its own window".
    shell.expanded = mini_is_expanded(app, bot_id);
    let instance = mini_windows().get(bot_id.trim()).cloned();
    let _ = app.emit(
        "ronic://mini-computer",
        serde_json::json!({
            "action": action,
            "botId": bot_id.trim(),
            "shell": serde_json::to_value(&shell).unwrap_or_default(),
            "instance": instance,
        }),
    );
    persist_shell(app, bot_id);
}

// ---------------------------------------------------------------------------
// Pillar 1 — per-bot mini windows
// ---------------------------------------------------------------------------

/// Injected into every bot mini/squad window. Renders the green virtual bot
/// cursor (the visual trace of synthetic actions), a status strip, and a
/// best-effort Ctrl+Space halt inside the page. Pure DOM — no Tauri IPC is
/// needed for remote pages, which never receive Tauri internals.
pub const BOT_MINI_WINDOW_HUD_SCRIPT: &str = r#"(function(){
  if (window.__RONIC_MINI_COMPUTER_HUD__) return;
  window.__RONIC_MINI_COMPUTER_HUD__ = true;
  function mount() {
    if (!document.body) return;
    var cursor = document.createElement('div');
    cursor.id = 'ronic-virtual-bot-cursor';
    cursor.style.cssText = 'position:fixed;left:-40px;top:-40px;width:16px;height:16px;border-radius:999px;background:rgba(16,185,129,0.85);border:2px solid #111111;z-index:2147483646;pointer-events:none;display:none;transition:left 140ms cubic-bezier(0.22,1,0.36,1),top 140ms cubic-bezier(0.22,1,0.36,1);box-shadow:0 0 0 4px rgba(16,185,129,0.25);transform:translate(-50%,-50%);';
    document.body.appendChild(cursor);
    var label = document.createElement('div');
    label.style.cssText = 'position:fixed;z-index:2147483646;pointer-events:none;background:#111111;color:#10B981;font:600 9px/1 monospace;padding:3px 5px;border-radius:4px;transform:translate(10px,-4px);display:none;';
    document.body.appendChild(label);
    document.addEventListener('ronic-virtual-cursor', function (e) {
      var d = e.detail || {};
      cursor.style.display = 'block';
      cursor.style.left = d.x + 'px';
      cursor.style.top = d.y + 'px';
      label.style.left = d.x + 'px';
      label.style.top = d.y + 'px';
      label.textContent = d.tag || 'bot';
      label.style.display = 'block';
    });
    var strip = document.createElement('div');
    strip.style.cssText = 'position:fixed;bottom:8px;left:8px;right:8px;z-index:2147483647;background:rgba(17,17,17,0.92);color:#FFFFFF;padding:5px 10px;border-radius:6px;font:500 10px/1.2 monospace;display:flex;align-items:center;justify-content:space-between;backdrop-filter:blur(6px);pointer-events:none;';
    strip.innerHTML = '<span>🤖 Isolated bot viewport — zero OS mouse theft</span><span style="color:#10B981;">[Ctrl+Space = halt]</span>';
    document.body.appendChild(strip);
  }
  if (document.readyState === 'loading') { document.addEventListener('DOMContentLoaded', mount); } else { mount(); }
  window.addEventListener('keydown', function (e) {
    if (e.code === 'Space' && e.ctrlKey) {
      e.preventDefault();
      var overlay = document.getElementById('ronic-mini-halt');
      if (!overlay) {
        overlay = document.createElement('div');
        overlay.id = 'ronic-mini-halt';
        overlay.style.cssText = 'position:fixed;inset:0;z-index:2147483647;background:rgba(17,17,17,0.82);color:#F8FAFC;display:flex;align-items:center;justify-content:center;font:700 14px monospace;';
        overlay.textContent = '🛑 HALT REQUESTED — drivers paused from the studio';
        document.body && document.body.appendChild(overlay);
        try { window.stop(); } catch (_) {}
        // shortcut: a page that replaces location.href swallows this, and the halt never reaches the host. Upgrade when the webview key event is handled outside the page.
        try { location.href = 'ronic-halt:engage'; } catch (_) {}
      } else {
        overlay.remove();
      }
    }
  });
})()"#;

pub fn mini_label(bot_id: &str) -> Result<String> {
    let id = safe_id_component(bot_id)?;
    Ok(format!("ronic_mini_comp_{id}"))
}

/// The mini computer's desktop shell webview — it IS the window's own
/// webview, so its label equals the window label (`ronic_mini_comp_<id>`).
pub fn shell_label(bot_id: &str) -> Result<String> {
    mini_label(bot_id)
}

/// Prefix for the browser webview label. Deliberately NOT `ronic_mini_comp_*`:
/// the mini-shell capability grants that glob to the desktop shell, and the
/// browser child renders arbitrary remote pages — keeping its label outside the
/// glob means those pages get zero Tauri permissions.
pub const BROWSER_LABEL_PREFIX: &str = "ronic_botbrowser_";

/// The mini computer's browser page webview (isolated profile). The agent's
/// browser tools eval into this one.
pub fn chrome_label(bot_id: &str) -> Result<String> {
    let id = safe_id_component(bot_id)?;
    Ok(format!("{BROWSER_LABEL_PREFIX}{id}_chrome"))
}

fn squad_label(bot_id: &str) -> Result<String> {
    let id = safe_id_component(bot_id)?;
    Ok(format!("ronic_squad_comp_{id}"))
}

/// Per-bot browser profile for the mini windows. Separate from the main bot
/// screen's `browser` folder so both can be open at once without fighting
/// over the WebView2 user-data-folder lock.
pub fn mini_browser_dir(home: &std::path::Path, bot_id: &str) -> Result<std::path::PathBuf> {
    let id = safe_id_component(bot_id)?;
    Ok(home.join("bots").join(id).join("browser-mini"))
}

fn cascade_position(app: &AppHandle, idx: usize, width: f64, height: f64) -> (f64, f64) {
    let mut right = 1460.0;
    let mut bottom = 620.0;
    if let Ok(Some(monitor)) = app.primary_monitor() {
        let scale = monitor.scale_factor();
        right = monitor.size().width as f64 / scale - width - 16.0;
        bottom = monitor.size().height as f64 / scale - height - 48.0;
    }
    let offset = (idx as f64) * 36.0;
    ((right - offset).max(8.0), (bottom - offset).max(8.0))
}

#[tauri::command]
pub async fn spawn_bot_mini_computer_window(
    app: AppHandle,
    state: tauri::State<'_, crate::AppState>,
    bot_id: String,
    bot_handle: String,
    initial_url: String,
    always_on_top: bool,
) -> Result<BotMiniWindowInstance> {
    // MUST stay off the main thread: creating windows/webviews from a sync
    // command deadlocks WebView2's async controller init (wry#583) — the
    // webview appears but never loads its URL and the whole UI freezes.
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        spawn_bot_mini_computer_window_inner(&app, &home, bot_id, bot_handle, initial_url, always_on_top)
    })
    .await
    .map_err(|e| err(format!("the spawn did not run: {e}")))?
}

fn spawn_bot_mini_computer_window_inner(
    app: &AppHandle,
    home: &std::path::Path,
    bot_id: String,
    bot_handle: String,
    initial_url: String,
    always_on_top: bool,
) -> Result<BotMiniWindowInstance> {
    let bot_id = bot_id.trim().to_string();
    if bot_id.is_empty() {
        return Err(err("give the bot an id"));
    }
    // Expanding needs the Chrome child reparented into the new window, which is
    // a Windows-only operation. Fail BEFORE the window is built — the old order
    // left a shell window open and then errored, stranding the user mid-spawn.
    if cfg!(not(windows)) {
        return Err(err("the mini computer window needs Windows to expand; the chat dock panel still works"));
    }
    let parsed = match initial_url.trim() {
        "" => None,
        trimmed => {
            let parsed = url::Url::parse(trimmed).map_err(|_| err("use an http or https URL"))?;
            if parsed.scheme() != "http" && parsed.scheme() != "https" {
                return Err(err("use an http or https URL"));
            }
            Some(parsed)
        }
    };
    let instance = spawn_mini_window(&app, home, &bot_id, &bot_handle, parsed, always_on_top)?;
    if let Some(win) = app.get_window(&instance.window_label) {
        let _ = win.set_focus();
    }
    Ok(instance)
}

/// Creates the bot's mini computer window (a real desktop: shell webview +
/// tabbed Chrome child webview + Files + Terminal) when missing, and upserts
/// the registry entry. Shared by the studio command and the agent driver.
///
/// The SHELL is the window's own webview (built with WebviewWindowBuilder so
/// it gets the full URL + IPC treatment). The Chrome page is a child webview
/// created later and navigated EXPLICITLY — the add_child path drops builder
/// URLs on Windows (webviews stay stranded on about:blank).
fn spawn_mini_window(
    app: &AppHandle,
    home: &std::path::Path,
    bot_id: &str,
    bot_handle: &str,
    parsed: Option<url::Url>,
    always_on_top: bool,
) -> Result<BotMiniWindowInstance> {
    let label = mini_label(bot_id)?;
    let _spawning = SpawnGuard(bot_id.trim().to_string());
    let existing_count = mini_windows().len();
    let had_instance = mini_windows().contains_key(bot_id);
    let created_window = app.get_window(&label).is_none();
    if created_window {
        // Mark expanded before the shell loads so mini_shell_boot never broadcasts
        // expanded=false while the window is coming up.
        mark_mini_expanded(bot_id, true);
        let dir = mini_browser_dir(home, bot_id)?;
        let _ = std::fs::create_dir_all(&dir);
        let saved = window_frames().get(bot_id).cloned();
        let (x, y, width, height) = match saved.filter(|frame| frame_is_usable(app, frame)) {
            Some(frame) => (frame.x, frame.y, frame.width, frame.height),
            None => {
                let (x, y) = cascade_position(app, existing_count, 980.0, 660.0);
                (x, y, 980.0, 660.0)
            }
        };
        // Pre-insert the registry so the shell's mini_shell_boot (which can
        // fire while this function is still opening Chrome) sees the handle.
        mini_windows().insert(
            bot_id.to_string(),
            BotMiniWindowInstance {
                bot_id: bot_id.to_string(),
                bot_handle: bot_handle.to_string(),
                window_label: label.clone(),
                current_url_or_app: String::new(),
                mode: "pip_isolated".into(),
                virtual_cursor_xy: [24, 24],
                active_driver: "Synthetic DOM (<15ms)".into(),
                status: "running_isolated".into(),
            },
        );
        // NOTE: no `.position()` here — on Windows the builder's position
        // leaks into the WEBVIEW's client bounds (webview lands at the
        // window's screen offset, mostly clipped out → white window). The
        // window is moved with set_position after creation instead, exactly
        // how the centered main window avoids it.
        let mut builder = WebviewWindowBuilder::new(app, label.clone(), WebviewUrl::App("mini-shell.html".into()))
            .title(format!("{bot_handle} — Ronic Mini Computer"))
            .inner_size(width, height)
            .min_inner_size(680.0, 500.0)
            .resizable(true);
        if always_on_top {
            builder = builder.always_on_top(true);
        }
        let win = match builder.build() {
            Ok(win) => win,
            Err(e) => {
                if !had_instance {
                    mini_windows().remove(bot_id);
                }
                mark_mini_expanded(bot_id, false);
                broadcast_shell(app, bot_id, "embedded");
                return Err(err(format!("failed to spawn the mini computer window: {e}")));
            }
        };
        let _ = win.set_position(tauri::LogicalPosition::new(x, y));
        let close_app = app.clone();
        let close_id = bot_id.to_string();
        let close_label = label.clone();
        win.on_window_event(move |event| {
            match event {
                // The window is still alive on CloseRequested, so the browser
                // can be moved home while its HWND is valid. Doing this on
                // Destroyed instead — as before — strands it in a dying window.
                tauri::WindowEvent::CloseRequested { .. } => {
                    persist_shell(&close_app, &close_id);
                    park_browser_in_dock(&close_app, &close_id);
                    broadcast_shell(&close_app, &close_id, "embedded");
                }
                tauri::WindowEvent::Destroyed => {
                    if let Ok(chrome_id) = chrome_label(&close_id) {
                        if let Some(chrome) = close_app.get_webview(&chrome_id) {
                            if chrome.window().label() == close_label {
                                drop_dead_browser(&close_app, &close_id);
                            }
                        }
                    }
                    mini_windows().remove(&close_id);
                    mark_mini_expanded(&close_id, false);
                    apply_chrome_visibility(&close_app, &close_id);
                    broadcast_shell(&close_app, &close_id, "embedded");
                }
                _ => {}
            }
        });
        // Observed on this WebView2 build: a freshly created webview can sit
        // on about:blank even when the builder carried an App URL — navigate
        // it explicitly if it hasn't loaded the shell page.
        if let Some(win) = app.get_webview_window(&label) {
            if let Some(shell_url) = shell_page_url(app) {
                let _ = win.navigate(shell_url);
            }
        }
    } else if let Some(win) = app.get_window(&label) {
        let _ = win.unminimize();
        let _ = win.show();
    }
    mark_mini_expanded(bot_id, true);
    if let Err(error) = reparent_chrome(app, bot_id, true) {
        // Don't strand the shell as "expanded" with nothing showing — that is
        // what left the dock stuck on "running in its own window" while the
        // browser was unreachable. Close any newly-created window, hand the
        // browser back to the dock, and let the caller report the failure.
        mark_mini_expanded(bot_id, false);
        if created_window {
            if let Some(win) = app.get_window(&label) {
                let _ = win.destroy();
            }
            if !had_instance {
                mini_windows().remove(bot_id);
            }
        }
        apply_chrome_visibility(app, bot_id);
        broadcast_shell(app, bot_id, "embedded");
        return Err(error);
    }

    if let Some(target) = parsed {
        open_chrome_tab(app, home, bot_id, bot_handle, target, true)?;
    } else if let Err(error) = resume_active_tab(app, home, bot_id) {
        eprintln!("mini chrome did not restore its tab: {error}");
    }
    apply_chrome_visibility(app, bot_id);

    let shell = shell_state(bot_id);
    let current = shell
        .tabs
        .iter()
        .find(|tab| tab.id == shell.active_tab)
        .map(|tab| tab.url.clone())
        .unwrap_or_else(|| match shell.app.as_str() {
            "files" => "files".into(),
            "terminal" => "terminal".into(),
            "desktop" => "desktop".into(),
            _ => String::new(),
        });
    let instance = BotMiniWindowInstance {
        bot_id: bot_id.to_string(),
        bot_handle: bot_handle.to_string(),
        window_label: label,
        current_url_or_app: current,
        mode: "pip_isolated".into(),
        virtual_cursor_xy: [24, 24],
        active_driver: "Synthetic DOM (<15ms)".into(),
        status: "running_isolated".into(),
    };
    mini_windows().insert(bot_id.to_string(), instance.clone());
    sync_window_title(app, bot_id);
    broadcast_shell(app, bot_id, "spawned");
    Ok(instance)
}

/// The mini shell page URL, derived from the main window's LIVE url so it is
/// right in dev (vite) and production (tauri protocol) alike.
fn shell_page_url(app: &AppHandle) -> Option<url::Url> {
    if let Some(w) = app.get_webview_window("main") {
        if let Ok(mut url) = w.url() {
            if url.as_str() != "about:blank" && !url.as_str().is_empty() {
                url.set_path("mini-shell.html");
                url.set_query(None);
                url.set_fragment(None);
                return Some(url);
            }
        }
    }
    if let Some(w) = app.get_webview("main") {
        if let Ok(mut url) = w.url() {
            if url.as_str() != "about:blank" && !url.as_str().is_empty() {
                url.set_path("mini-shell.html");
                url.set_query(None);
                url.set_fragment(None);
                return Some(url);
            }
        }
    }
    url::Url::parse("http://127.0.0.1:1420/mini-shell.html").ok()
}

/// Makes sure the Chrome child webview exists inside the bot's mini computer
/// window (isolated profile, HUD script), navigating to `url` when given.
/// The URL is applied EXPLICITLY after creation — the add_child path drops
/// builder URLs on Windows (webviews stay stranded on about:blank).
pub fn ensure_chrome(app: &AppHandle, home: &std::path::Path, bot_id: &str, url: Option<url::Url>) -> Result<String> {
    let label = chrome_label(bot_id)?;
    let win_label = mini_label(bot_id)?;
    let expanded = mini_is_expanded(app, bot_id);
    // Never reuse a browser whose HWND died with its window — it can never
    // paint again, and reparenting into it fails with E_INVALIDARG.
    drop_dead_browser(app, bot_id);
    if app.get_webview(&label).is_none() {
        let window = app
            .get_window(if expanded { &win_label } else { "main" })
            .ok_or_else(|| err("that bot's computer screen is not open"))?;
        let dir = mini_browser_dir(home, bot_id)?;
        let _ = std::fs::create_dir_all(&dir);
        let blank = url::Url::parse("about:blank").expect("static url");
        let nav_bot = bot_id.trim().to_string();
        let nav_app = app.clone();
        let export_label = label.clone();
        let export_app = app.clone();
        let popup_app = app.clone();
        let popup_bot = bot_id.trim().to_string();
        let dl_app = app.clone();
        let dl_home = home.to_path_buf();
        let dl_bot = bot_id.trim().to_string();
        let load_app = app.clone();
        let load_bot = bot_id.trim().to_string();
        let builder = WebviewBuilder::new(label.clone(), WebviewUrl::External(url.clone().unwrap_or(blank)))
            .initialization_script(BOT_MINI_WINDOW_HUD_SCRIPT)
            .initialization_script(MEDIA_PLAY_GUARD_JS)
            .initialization_script(crate::workspace_bridge::PAGE_SCRIPT)
            .data_directory(dir)
            .on_navigation(move |nav_url| {
                if nav_url.scheme() == "ronic-halt" {
                    EMERGENCY_HALT.store(true, Ordering::Relaxed);
                    return false;
                }
                // The webview IS the active tab's surface — keep the tab strip,
                // the title bar, and the agent's status in step with every
                // navigation the page makes (link clicks, redirects).
                let next = nav_url.to_string();
                let changed = update_shell_state(&nav_bot, |s| {
                    if next != "about:blank" && s.history.first().map(|first| first != &next).unwrap_or(true) {
                        s.history.insert(0, next.clone());
                        s.history.truncate(50);
                    }
                    if let Some(active) = s.tabs.iter_mut().find(|tab| tab.id == s.active_tab) {
                        if active.url != next {
                            active.url = next.clone();
                            active.title = host_of(&next);
                            return true;
                        }
                    }
                    false
                });
                if changed {
                    sync_window_title(&nav_app, &nav_bot);
                    sync_instance_summary(&nav_app, &nav_bot);
                    broadcast_shell(&nav_app, &nav_bot, "chrome");
                }
                if crate::site_session::worth_sharing(nav_url.as_str()) {
                    crate::site_session::schedule_export(&export_app, &export_label);
                }
                true
            })
            .on_page_load(move |view, payload| {
                if chrome_is_showing(&load_app, &load_bot) {
                    if payload.event() == PageLoadEvent::Finished {
                        let state = shell_state(&load_bot);
                        let expanded = mini_is_expanded(&load_app, &load_bot);
                        if let Some(rect) = placed_rect(expanded, state.content, state.expanded_content) {
                            let zoom = chrome_zoom_for(expanded, rect);
                            if view.set_zoom(zoom).is_ok() {
                                update_shell_state(&load_bot, |s| s.applied_zoom = zoom);
                            }
                        }
                    }
                    return;
                }
                if payload.event() == PageLoadEvent::Finished {
                    // Cross-origin loads reset WebView2 zoom to 1.0; force the next layout pass to re-apply dock zoom.
                    update_shell_state(&load_bot, |s| s.applied_zoom = 0.0);
                }
                // Started runs before the page's own scripts, so a hidden player never gets a clean play().
                if matches!(payload.event(), PageLoadEvent::Started | PageLoadEvent::Finished) {
                    let _ = view.eval(QUIET_MEDIA_JS);
                }
            })
            // shortcut: about:blank popups are denied, so a script that opens a blank window and then navigates it gets nothing. Upgrade when a blank tab can be adopted.
            .on_new_window(move |next, _features| {
                match agent_url_allowed(next.as_str()) {
                    Ok(target) => {
                        let app = popup_app.clone();
                        let bot = popup_bot.clone();
                        // WebView2 opens a real window if this callback navigates before it returns Deny.
                        // Queue the tab for after SetHandled.
                        thread::spawn(move || {
                            let handle = app.clone();
                            if let Err(error) = app.run_on_main_thread(move || {
                                if let Err(error) = open_popup_tab(&handle, &bot, target) {
                                    eprintln!("mini chrome popup did not open as a tab: {error}");
                                }
                            }) {
                                eprintln!("mini chrome popup was not queued: {error}");
                            }
                        });
                    }
                    Err(error) => eprintln!("mini chrome blocked a popup to {}: {error}", next.as_str()),
                }
                NewWindowResponse::Deny
            })
            .on_download(move |_webview, event| accept_download(&dl_app, &dl_home, &dl_bot, event));
        let state = shell_state(bot_id);
        let scale = if state.dpr > 0.0 { state.dpr } else { 1.0 };
        let content = placed_rect(expanded, state.content, state.expanded_content).unwrap_or([-10000.0, -10000.0, 1.0, 1.0]);
        let inner = window.inner_size().unwrap_or(tauri::PhysicalSize::new(980, 660));
        let (px, py, pw, ph) = chrome_pixels(content, scale, inner.width, inner.height);
        let webview = window
            .add_child(builder, tauri::PhysicalPosition::new(px, py), tauri::PhysicalSize::new(pw, ph))
            .map_err(|e| err(format!("failed to open the mini computer browser: {e}")))?;
        update_shell_state(bot_id, |s| s.applied_zoom = 0.0);
        let _ = webview.eval(crate::workspace_bridge::PAGE_SCRIPT);
        apply_chrome_visibility(app, bot_id);
        // Sign-in from any other bot is applied before the first request.
        crate::site_session::import_shared(&webview);
        if let Some(target) = url {
            let _ = webview.navigate(target);
        }
    } else if let Some(target) = url {
        let webview = app.get_webview(&label).ok_or_else(|| err("the mini computer browser vanished"))?;
        // The page script no-ops once this document already has bridge v5.
        let _ = webview.eval(crate::workspace_bridge::PAGE_SCRIPT);
        crate::site_session::import_shared(&webview);
        let needs_nav = webview.url().ok().map(|current| current.as_str() != target.as_str()).unwrap_or(false);
        if needs_nav {
            let _ = webview.navigate(target);
        } else if crate::site_session::should_reload_for_session(&label, target.as_str()) {
            let _ = webview.reload();
        }
    }
    Ok(label)
}

/// A `window.open` / target=_blank stays inside this bot's Chrome as a new tab.
/// The native window is always denied — that is the floating YouTube window
/// that used to land on top of the main app.
fn open_popup_tab(app: &AppHandle, bot_id: &str, target: url::Url) -> Result<()> {
    let label = chrome_label(bot_id)?;
    let target_str = target.to_string();
    let id = format!("t{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
    update_shell_state(bot_id, |state| {
        state.tabs.push(ShellTab { id: id.clone(), url: target_str.clone(), title: host_of(&target_str) });
        state.active_tab = id;
        state.app = "chrome".into();
        state.chrome_visible = true;
    });
    // Navigate only after the shell lock is released. The navigation callback
    // takes the same lock, and std::Mutex is not reentrant.
    let Some(view) = app.get_webview(&label) else {
        return Err(err("the mini computer browser vanished"));
    };
    view.navigate(target).map_err(|error| err(error.to_string()))?;
    sync_window_title(app, bot_id);
    sync_instance_summary(app, bot_id);
    broadcast_shell(app, bot_id, "popup");
    Ok(())
}

fn accept_download(app: &AppHandle, home: &std::path::Path, bot_id: &str, event: DownloadEvent<'_>) -> bool {
    match event {
        DownloadEvent::Requested { url, destination } => {
            if !matches!(url.scheme(), "http" | "https" | "blob") {
                eprintln!("mini chrome refused a download from {}", url.scheme());
                return false;
            }
            let dir = match download_dir(home, bot_id) {
                Ok(dir) => dir,
                Err(error) => {
                    eprintln!("mini chrome download folder: {error}");
                    return false;
                }
            };
            if let Err(error) = std::fs::create_dir_all(&dir) {
                eprintln!("mini chrome download folder: {error}");
                return false;
            }
            let name = sanitize_download_name(&suggested_download_name(&url, destination));
            *destination = unique_download(&dir, &name);
            true
        }
        DownloadEvent::Finished { url, path, success } => {
            if success {
                if let Some(path) = path {
                    match note_download(home, bot_id, &url, &path) {
                        Ok(()) => broadcast_shell(app, bot_id, "download"),
                        Err(error) => eprintln!("mini chrome download was not listed: {error}"),
                    }
                }
            } else {
                eprintln!("mini chrome download failed: {url}");
            }
            true
        }
        _ => true,
    }
}

fn download_dir(home: &std::path::Path, bot_id: &str) -> Result<std::path::PathBuf> {
    let id = safe_id_component(bot_id)?;
    Ok(home.join("bots").join(id).join("workspace").join("downloads"))
}

fn suggested_download_name(url: &url::Url, destination: &std::path::Path) -> String {
    let suggested = destination.file_name().and_then(|name| name.to_str()).unwrap_or("");
    if !suggested.is_empty() {
        return suggested.to_string();
    }
    url.path_segments().and_then(|mut parts| parts.next_back()).unwrap_or("download").to_string()
}

/// Keeps a browser-supplied filename inside one path segment.
pub(crate) fn sanitize_download_name(raw: &str) -> String {
    let raw = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let mut out = String::new();
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_' | ' ') {
            out.push(ch);
        } else if !out.ends_with('_') {
            out.push('_');
        }
        if out.len() >= 80 {
            break;
        }
    }
    let out = out.trim_matches(|ch| ch == '.' || ch == ' ' || ch == '_').to_string();
    let stem = std::path::Path::new(&out).file_stem().and_then(|name| name.to_str()).unwrap_or("");
    if out.is_empty() || reserved_windows_name(stem) {
        "download".into()
    } else {
        out
    }
}

fn reserved_windows_name(stem: &str) -> bool {
    matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "COM1" | "COM2" | "COM3" | "LPT1" | "LPT2" | "LPT3"
    )
}

fn unique_download(dir: &std::path::Path, name: &str) -> std::path::PathBuf {
    let candidate = dir.join(name);
    if !candidate.exists() {
        return candidate;
    }
    let path = std::path::Path::new(name);
    let stem = path.file_stem().and_then(|item| item.to_str()).unwrap_or("download");
    let ext = path.extension().and_then(|item| item.to_str()).unwrap_or("");
    for index in 1..50 {
        let next = if ext.is_empty() {
            dir.join(format!("{stem}-{index}"))
        } else {
            dir.join(format!("{stem}-{index}.{ext}"))
        };
        if !next.exists() {
            return next;
        }
    }
    dir.join(format!("{stem}-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis()))
}

fn note_download(home: &std::path::Path, bot_id: &str, url: &url::Url, path: &std::path::Path) -> Result<()> {
    let dir = download_dir(home, bot_id)?;
    if !path.starts_with(&dir) {
        return Err(err("the download landed outside this bot's workspace"));
    }
    let name = path.file_name().and_then(|item| item.to_str()).unwrap_or("download").to_string();
    let rel = format!("downloads/{name}");
    let bytes = std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0);
    let _ = url;
    update_shell_state(bot_id, |state| {
        state.downloads.retain(|row| row.path != rel);
        state.downloads.insert(0, ShellDownload { name, path: rel, bytes });
        state.downloads.truncate(40);
    });
    Ok(())
}

/// Opens the remembered active tab when a window or the dock comes back.
fn resume_active_tab(app: &AppHandle, home: &std::path::Path, bot_id: &str) -> Result<()> {
    let shell = shell_state(bot_id);
    let Some(tab) = shell.tabs.iter().find(|tab| tab.id == shell.active_tab).cloned() else {
        return Ok(());
    };
    let url = url::Url::parse(&tab.url).map_err(|error| err(error.to_string()))?;
    if agent_url_allowed(url.as_str()).is_err() {
        return Ok(());
    }
    ensure_chrome(app, home, bot_id, Some(url))?;
    if shell.app == "chrome" {
        update_shell_state(bot_id, |state| state.chrome_visible = true);
    }
    apply_chrome_visibility(app, bot_id);
    Ok(())
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedFrame {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedShell {
    app: String,
    tabs: Vec<ShellTab>,
    active_tab: String,
    history: Vec<String>,
    #[serde(default)]
    downloads: Vec<ShellDownload>,
    #[serde(default)]
    window: Option<SavedFrame>,
}

fn window_frames() -> MutexGuard<'static, HashMap<String, SavedFrame>> {
    static FRAMES: OnceLock<Mutex<HashMap<String, SavedFrame>>> = OnceLock::new();
    FRAMES.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|poison| poison.into_inner())
}

fn last_persisted() -> MutexGuard<'static, HashMap<String, String>> {
    static LAST: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(HashMap::new())).lock().unwrap_or_else(|poison| poison.into_inner())
}

fn frame_is_usable(app: &AppHandle, frame: &SavedFrame) -> bool {
    if ![frame.x, frame.y, frame.width, frame.height].iter().all(|value| value.is_finite()) {
        return false;
    }
    if !(680.0..=4000.0).contains(&frame.width) || !(500.0..=3000.0).contains(&frame.height) {
        return false;
    }
    let Ok(monitors) = app.available_monitors() else {
        return true;
    };
    if monitors.is_empty() {
        return true;
    }
    monitors.iter().any(|monitor| {
        let scale = monitor.scale_factor().max(1.0);
        let left = monitor.position().x as f64 / scale;
        let top = monitor.position().y as f64 / scale;
        let right = left + monitor.size().width as f64 / scale;
        let bottom = top + monitor.size().height as f64 / scale;
        frame.x >= left - 8.0 && frame.x + 120.0 < right && frame.y >= top - 8.0 && frame.y + 40.0 < bottom
    })
}

fn remembered_page(raw: &str) -> bool {
    let Ok(url) = url::Url::parse(raw) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
}

fn remembered_download(item: &ShellDownload) -> bool {
    let path = item.path.replace('\\', "/");
    !item.name.is_empty() && path.starts_with("downloads/") && !path.contains("..") && !path.contains(':')
}

impl SavedShell {
    fn from_state(shell: &ShellState, window: Option<SavedFrame>) -> Self {
        let mut tabs = shell.tabs.iter().filter(|tab| remembered_page(&tab.url)).cloned().collect::<Vec<_>>();
        if tabs.len() > 30 {
            tabs = tabs.split_off(tabs.len() - 30);
        }
        let active_tab = if tabs.iter().any(|tab| tab.id == shell.active_tab) {
            shell.active_tab.clone()
        } else {
            tabs.last().map(|tab| tab.id.clone()).unwrap_or_default()
        };
        let mut history = shell.history.iter().filter(|url| remembered_page(url)).cloned().collect::<Vec<_>>();
        history.truncate(50);
        let mut downloads = shell.downloads.iter().filter(|item| remembered_download(item)).cloned().collect::<Vec<_>>();
        downloads.truncate(40);
        let app = match shell.app.as_str() {
            "chrome" | "files" | "terminal" | "desktop" => shell.app.clone(),
            _ => "desktop".into(),
        };
        Self { app, tabs, active_tab, history, downloads, window }
    }
}

fn decode_saved(raw: &str) -> Option<(ShellState, Option<SavedFrame>)> {
    let saved: SavedShell = serde_json::from_str(raw).ok()?;
    let built = SavedShell::from_state(
        &ShellState {
            app: saved.app,
            tabs: saved.tabs,
            active_tab: saved.active_tab,
            history: saved.history,
            downloads: saved.downloads,
            ..ShellState::default()
        },
        saved.window,
    );
    let mut state = ShellState::default();
    state.app = built.app;
    state.tabs = built.tabs;
    state.active_tab = built.active_tab;
    state.history = built.history;
    state.downloads = built.downloads;
    state.chrome_visible = state.app == "chrome" && !state.tabs.is_empty();
    Some((state, built.window))
}

fn live_frame(app: &AppHandle, bot_id: &str) -> Option<SavedFrame> {
    let label = mini_label(bot_id).ok()?;
    let window = app.get_window(&label)?;
    let pos = window.outer_position().ok()?;
    let size = window.inner_size().ok()?;
    let scale = window.scale_factor().unwrap_or(1.0).max(1.0);
    Some(SavedFrame {
        x: pos.x as f64 / scale,
        y: pos.y as f64 / scale,
        width: size.width as f64 / scale,
        height: size.height as f64 / scale,
    })
}

fn persist_shell(app: &AppHandle, bot_id: &str) {
    let Ok(bot_id) = safe_id_component(bot_id) else {
        return;
    };
    let bot_id = bot_id.to_string();
    if let Some(frame) = live_frame(app, &bot_id) {
        window_frames().insert(bot_id.clone(), frame);
    }
    let shell = shell_state(&bot_id);
    let saved = SavedShell::from_state(&shell, window_frames().get(&bot_id).cloned());
    let Ok(json) = serde_json::to_string(&saved) else {
        return;
    };
    {
        let mut last = last_persisted();
        if last.get(&bot_id).is_some_and(|prev| prev == &json) {
            return;
        }
        last.insert(bot_id.clone(), json.clone());
    }
    let Some(state) = app.try_state::<crate::AppState>() else {
        return;
    };
    let Ok(conn) = state.conn.lock() else {
        return;
    };
    if let Err(error) = crate::db::kv_set(&conn, &format!("mini_shell:{bot_id}"), &json) {
        eprintln!("mini computer save failed for {bot_id}: {error}");
    }
}

/// Loads every bot's last Chrome tabs, history, downloads, and window frame.
/// Called once at startup, before a shell or an agent reads the registry.
pub fn restore_mini_shells(conn: &rusqlite::Connection) {
    let Ok(rows) = crate::db::kv_prefix(conn, "mini_shell:") else {
        return;
    };
    for (key, value) in rows {
        let Some(bot_id) = key.strip_prefix("mini_shell:") else {
            continue;
        };
        if safe_id_component(bot_id).is_err() {
            continue;
        }
        let Some((state, frame)) = decode_saved(&value) else {
            eprintln!("mini computer save for {bot_id} could not be read");
            continue;
        };
        if let Some(frame) = frame {
            window_frames().insert(bot_id.to_string(), frame);
        }
        shell_states().insert(bot_id.to_string(), state);
        last_persisted().insert(bot_id.to_string(), value);
    }
}

/// Installed before the page's scripts. play() becomes a no-op while
/// `window.__ronicQuiet` is set, even if the page saved this function.
const MEDIA_PLAY_GUARD_JS: &str = r#"(function(){
  var proto = window.HTMLMediaElement && HTMLMediaElement.prototype;
  if (!proto || proto.__ronicPlay) return;
  var play = proto.play;
  proto.__ronicPlay = play;
  proto.play = function() {
    if (window.__ronicQuiet) {
      try {
        this.__ronicWasPlaying = true;
        if (!this.__ronicHeld) this.__ronicHeld = this.muted ? "was" : "we";
        this.pause();
        this.muted = true;
      } catch (e) {}
      return Promise.resolve();
    }
    return play.apply(this, arguments);
  };
})()"#;

/// Pause and keep pausing. WebView2 hide does not stop audio, and YouTube
/// calls play() again if all we do is pause once.
/// shortcut: a player inside a cross-origin frame is not this document's media
/// element. about:blank is the hard stop when the tab is gone. Upgrade when wry exposes WebView2 IsMuted.
pub(crate) const QUIET_MEDIA_JS: &str = r#"(function(){
  var stop = function(){
    var nodes = document.querySelectorAll("video,audio");
    for (var i = 0; i < nodes.length; i++) {
      var el = nodes[i];
      try {
        if (!el.paused) el.__ronicWasPlaying = true;
        if (!el.__ronicHeld) el.__ronicHeld = el.muted ? "was" : "we";
        el.pause();
        el.muted = true;
      } catch (e) {}
    }
    try {
      if (document.pictureInPictureElement && document.exitPictureInPicture) {
        document.exitPictureInPicture().catch(function(){});
      }
    } catch (e) {}
  };
  stop();
  if (!window.__ronicQuiet) window.__ronicQuiet = setInterval(stop, 400);
  var proto = window.HTMLMediaElement && HTMLMediaElement.prototype;
  if (proto && !proto.__ronicPlay) {
    var play = proto.play;
    proto.__ronicPlay = play;
    proto.play = function() {
      if (window.__ronicQuiet) {
        try {
          this.__ronicWasPlaying = true;
          if (!this.__ronicHeld) this.__ronicHeld = this.muted ? "was" : "we";
          this.pause();
          this.muted = true;
        } catch (e) {}
        return Promise.resolve();
      }
      return play.apply(this, arguments);
    };
  }
})()"#;

pub(crate) const RELEASE_MEDIA_JS: &str = r#"(function(){
  if (window.__ronicQuiet) { clearInterval(window.__ronicQuiet); window.__ronicQuiet = 0; }
  var nodes = document.querySelectorAll("video,audio");
  for (var i = 0; i < nodes.length; i++) {
    var el = nodes[i];
    try {
      var resume = el.__ronicWasPlaying === true;
      if (el.__ronicHeld === "we") el.muted = false;
      el.__ronicHeld = "";
      el.__ronicWasPlaying = false;
      if (resume) {
        var pending = el.play();
        if (pending && pending.catch) pending.catch(function(){});
      }
    } catch (e) {}
  }
})()"#;

pub(crate) fn hush_webview(view: &Webview<tauri::Wry>, blank: bool) {
    let _ = view.eval(QUIET_MEDIA_JS);
    if blank {
        if let Ok(next) = url::Url::parse("about:blank") {
            let _ = view.navigate(next);
        }
    }
}

fn release_webview(view: &Webview<tauri::Wry>) {
    let _ = view.eval(RELEASE_MEDIA_JS);
}

/// The hole for the surface that is actually showing. The dock's rect and the
/// expanded window's rect are not interchangeable.
pub(crate) fn placed_rect(expanded: bool, content: [f64; 4], expanded_content: [f64; 4]) -> Option<[f64; 4]> {
    let rect = if expanded { expanded_content } else { content };
    if rect[2] > 1.0 && rect[3] > 1.0 { Some(rect) } else { None }
}

fn chrome_pixels(content: [f64; 4], scale: f64, inner_w: u32, inner_h: u32) -> (i32, i32, u32, u32) {
    let px = (content[0] * scale).round() as i32;
    let py = (content[1] * scale).round() as i32;
    let pw = ((content[2] * scale).round() as u32).clamp(1, inner_w.saturating_sub(px.max(0) as u32).max(1));
    let ph = ((content[3] * scale).round() as u32).clamp(1, inner_h.saturating_sub(py.max(0) as u32).max(1));
    (px, py, pw, ph)
}

const DOCK_VIRTUAL_W: f64 = 1024.0;
const DOCK_VIRTUAL_H: f64 = 580.0;

/// Fits a full desktop webpage inside the compact dock computer shell so pages
/// look like a scaled-down computer monitor instead of a cropped corner.
fn chrome_zoom_for(expanded: bool, content: [f64; 4]) -> f64 {
    if expanded {
        return 1.0;
    }
    let (w, h) = (content[2], content[3]);
    if !w.is_finite() || !h.is_finite() || w <= 1.0 || h <= 1.0 {
        return 1.0;
    }
    (w / DOCK_VIRTUAL_W).min(h / DOCK_VIRTUAL_H).clamp(0.25, 1.0)
}

/// Controller bounds inside WRY_WEBVIEW always originate at (0, 0); only the
/// WRY_WEBVIEW container HWND is placed at (x, y) within the parent window.
fn chrome_controller_bounds(w: i32, h: i32) -> (i32, i32, i32, i32) {
    (0, 0, w.max(1), h.max(1))
}

/// Move the WebView2 child container HWND and ensure it stays above the shell
/// webview in child Z-order. Never offset `controller.SetBounds` by (x, y):
/// `controller` lives inside `WRY_WEBVIEW` from (0, 0).
#[cfg(windows)]
fn place_chrome_hwnd(webview: &Webview<tauri::Wry>, x: i32, y: i32, w: i32, h: i32) {
    let _ = webview.with_webview(move |view: tauri::webview::PlatformWebview| {
        use windows::Win32::Foundation::{HWND, RECT};
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongW, SetWindowPos, GWL_STYLE, HWND_TOP, SWP_NOACTIVATE, WS_CHILD,
        };
        unsafe {
            let mut container = HWND::default();
            if view.controller().ParentWindow(&mut container).is_err() {
                return;
            }
            if (GetWindowLongW(container, GWL_STYLE) as u32 & WS_CHILD.0) == 0 {
                return;
            }
            let (cx, cy, cw, ch) = chrome_controller_bounds(w, h);
            let rect = RECT { left: cx, top: cy, right: cw, bottom: ch };
            let _ = view.controller().SetBounds(rect);
            let _ = SetWindowPos(container, Some(HWND_TOP), x, y, cw, ch, SWP_NOACTIVATE);
            let _ = view.controller().NotifyParentWindowPositionChanged();
        }
    });
}

#[cfg(not(windows))]
fn place_chrome_hwnd(_webview: &Webview<tauri::Wry>, _x: i32, _y: i32, _w: i32, _h: i32) {}

fn chrome_is_showing(app: &AppHandle, bot_id: &str) -> bool {
    let state = shell_state(bot_id);
    let expanded = mini_is_expanded(app, bot_id);
    state.chrome_visible
        && (expanded || state.embedded_host_visible)
        // Only a hole reported by the host that is showing right now counts —
        // the other host's numbers paint the page in the wrong window.
        && placed_rect(expanded, state.content, state.expanded_content).is_some()
}

/// Unload Chrome once no http(s) tab is left. Hide alone leaves the player running.
pub(crate) fn stop_chrome_if_idle(app: &AppHandle, bot_id: &str) {
    if shell_state(bot_id).tabs.iter().any(|tab| tab.url.starts_with("http")) {
        return;
    }
    update_shell_state(bot_id, |state| {
        state.chrome_visible = false;
        if state.app == "chrome" {
            state.app = "desktop".into();
        }
    });
    if let Ok(label) = chrome_label(bot_id) {
        if let Some(view) = app.get_webview(&label) {
            hush_webview(&view, true);
        }
    }
    apply_chrome_visibility(app, bot_id);
}

/// Sends the bot's Chrome back to the chat dock: reparent it into the main
/// window (only possible while its HWND is still alive), then park it off-screen
/// and invisible until the dock or the next expand asks for it again.
///
/// A browser left parented to a dying window paints as a frame-less pane parked
/// wherever it was — no title bar, nothing to drag, nothing to close — and its
/// Tauri handle stays registered, so the next expand silently reuses a dead
/// webview instead of creating one.
fn park_browser_in_dock(app: &AppHandle, bot_id: &str) {
    let label = match chrome_label(bot_id) {
        Ok(label) => label,
        Err(_) => return,
    };
    if app.get_webview(&label).is_none() {
        return;
    }
    // The window that owned the browser is going away. If its HWND died with
    // it there is nothing to move home — reap the browser and let the dock
    // build a fresh one instead of failing to reparent a corpse.
    if drop_dead_browser(app, bot_id) {
        mark_mini_expanded(bot_id, false);
        return;
    }
    let _ = reparent_chrome(app, bot_id, false);
    // Ownership just moved to the dock, and mark_mini_expanded invalidated the
    // old hole — so this parks the browser until the dock shell reports its own
    // rect. Re-applying the expanded window's numbers here is what painted the
    // ghost pane over the chat.
    mark_mini_expanded(bot_id, false);
    apply_chrome_visibility(app, bot_id);
}

/// Hands a bot's browser back to the chat dock whenever its own window is gone
/// or not actually on screen (minimized, or left on a monitor that went away).
/// Without this the browser stays parented to a window the user cannot see —
/// the video keeps playing audibly while nothing renders anywhere.
pub(crate) fn reconcile_mini_expansion(app: &AppHandle) {
    let flags: Vec<(String, bool)> = {
        EXPANDED_MINI_WINDOWS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .iter()
            .map(|(bot, expanded)| (bot.clone(), *expanded))
            .collect()
    };
    for (bot, expanded) in flags {
        if !expanded || spawning_windows().contains(&bot) {
            continue;
        }
        let invisible = match app.get_window(&mini_label(&bot).unwrap_or_default()) {
            Some(window) => !window.is_visible().unwrap_or(true) || window.is_minimized().unwrap_or(false),
            None => true, // the window died without firing our events
        };
        if invisible {
            // Park the browser and broadcast, so the dock takes it back on its
            // next report instead of fighting the window for it.
            park_browser_in_dock(app, &bot);
            broadcast_shell(app, &bot, "embedded");
        }
    }
}

/// Shows/hides and repositions the Chrome child webview from the shell state.
pub fn apply_chrome_visibility(app: &AppHandle, bot_id: &str) {
    let label = match chrome_label(bot_id) {
        Ok(label) => label,
        Err(_) => return,
    };
    let Some(webview) = app.get_webview(&label) else { return };
    if chrome_is_showing(app, bot_id) {
        release_webview(&webview);
        let _ = webview.show();
        reposition_chrome(app, bot_id);
    } else {
        hush_webview(&webview, false);
        let _ = webview.hide();
        // Move child webview HWND off-screen on Windows WebView2 so it never paints over or intercepts clicks from the desktop shell
        let _ = webview.set_bounds(tauri::Rect {
            position: tauri::Position::Physical(tauri::PhysicalPosition::new(-10000, -10000)),
            size: tauri::Size::Physical(tauri::PhysicalSize::new(1, 1)),
        });
    }
}

pub fn reposition_chrome(app: &AppHandle, bot_id: &str) {
    let state = shell_state(bot_id);
    let expanded = mini_is_expanded(app, bot_id);
    let label = match chrome_label(bot_id) {
        Ok(label) => label,
        Err(_) => return,
    };
    let Some(webview) = app.get_webview(&label) else { return };
    // Child webview HWND must stay parked off-screen when Chrome tab is not
    // active, so it never renders over or occludes the desktop view on Windows.
    // Only a hole reported by the host that is showing right now counts.
    let showing = state.chrome_visible && (expanded || state.embedded_host_visible);
    let content = if showing { placed_rect(expanded, state.content, state.expanded_content) } else { None };
    let Some(content) = content else {
        hush_webview(&webview, false);
        let _ = webview.hide();
        let _ = webview.set_bounds(tauri::Rect {
            position: tauri::Position::Physical(tauri::PhysicalPosition::new(-10000, -10000)),
            size: tauri::Size::Physical(tauri::PhysicalSize::new(1, 1)),
        });
        return;
    };
    let Some(window) = (if expanded { app.get_window(&mini_label(bot_id).unwrap_or_default()) } else { app.get_window("main") }) else { return };
    // The shell reports its content rect in CSS px; the page's real
    // devicePixelRatio (stored by mini_shell_layout — window.scale_factor()
    // can report 1.0 for freshly created windows) converts it to physical.
    let scale = if state.dpr > 0.0 { state.dpr } else { 1.0 };
    let inner = window.inner_size().unwrap_or(tauri::PhysicalSize::new(980, 660));
    let (px, py, pw, ph) = chrome_pixels(content, scale, inner.width, inner.height);
    let _ = webview.set_bounds(tauri::Rect {
        position: tauri::Position::Physical(tauri::PhysicalPosition::new(px, py)),
        size: tauri::Size::Physical(tauri::PhysicalSize::new(pw, ph)),
    });
    let zoom = chrome_zoom_for(expanded, content);
    if (state.applied_zoom - zoom).abs() > 0.005 && webview.set_zoom(zoom).is_ok() {
        update_shell_state(bot_id, |s| s.applied_zoom = zoom);
    }
    // After SetParent, Tauri's set_bounds can leave the container at 0,0 —
    // the page then floats over the desktop instead of the Chrome hole.
    place_chrome_hwnd(&webview, px, py, pw as i32, ph as i32);
}

fn host_of(raw: &str) -> String {
    url::Url::parse(raw)
        .ok()
        .and_then(|parsed| parsed.host_str().map(str::to_string))
        .unwrap_or_else(|| raw.chars().take(40).collect())
}

/// Brings the bot's mini computer to the front for the user: unminimizes/shows
/// the expanded window when popped out, or asks the main window to open and focus
/// this bot's docked Computer panel.
fn notify_dock_computer(app: &AppHandle, bot_id: &str, bot_handle: &str, url: &str) {
    if mini_is_expanded(app, bot_id) {
        if let Some(window) = app.get_window(&mini_label(bot_id).unwrap_or_default()) {
            let _ = window.show();
            let _ = window.unminimize();
        }
        return;
    }
    if let Some(main) = app.get_webview_window("main") {
        let detail = serde_json::json!({ "botId": bot_id.trim(), "botHandle": bot_handle, "url": url });
        let _ = main.eval(format!("window.dispatchEvent(new CustomEvent('ronic-mini-computer-open', {{ detail: {detail} }}))"));
    }
}

/// Opens `target` as a Chrome tab in the bot's mini computer: ensures the
/// window + browser webview, adds (or refocuses) the tab, shows Chrome, and
/// broadcasts. `focus_matching` reuses a tab already on that site.
pub fn open_chrome_tab(
    app: &AppHandle,
    home: &std::path::Path,
    bot_id: &str,
    bot_handle: &str,
    target: url::Url,
    focus_matching: bool,
) -> Result<ShellTab> {
    // Bot navigation stays in the chat's Computer panel; only the user's
    // expand action creates a separate native window.
    ensure_chrome(app, home, bot_id, Some(target.clone()))?;
    let target_str = target.to_string();
    let tab = update_shell_state(bot_id, |state| {
        if focus_matching {
            if let Some(existing) = state
                .tabs
                .iter_mut()
                .find(|tab| tab.url == target_str || same_host_path(&tab.url, &target_str))
            {
                existing.url = target_str.clone();
                state.active_tab = existing.id.clone();
                return existing.clone();
            }
        }
        let id = format!("t{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
        let fresh = ShellTab { id: id.clone(), url: target_str.clone(), title: host_of(&target_str) };
        state.tabs.push(fresh.clone());
        state.active_tab = id;
        fresh
    });
    update_shell_state(bot_id, |state| {
        state.app = "chrome".into();
        state.chrome_visible = true;
    });
    notify_dock_computer(app, bot_id, bot_handle, &target_str);
    apply_chrome_visibility(app, bot_id);
    sync_window_title(app, bot_id);
    sync_instance_summary(app, bot_id);
    broadcast_shell(app, bot_id, "chrome");
    Ok(tab)
}

/// Keeps the studio panel's summary (url or app name) in step with the shell.
pub fn sync_instance_summary(app: &AppHandle, bot_id: &str) {
    let shell = shell_state(bot_id);
    let current = shell
        .tabs
        .iter()
        .find(|tab| tab.id == shell.active_tab)
        .map(|tab| tab.url.clone())
        .unwrap_or_else(|| shell.app.clone());
    if let Some(entry) = mini_windows().get_mut(bot_id.trim()) {
        entry.current_url_or_app = current;
    }
    let _ = app;
}

/// Native title bar mirrors the active Chrome tab so the user always sees
/// where the bot is.
pub fn sync_window_title(app: &AppHandle, bot_id: &str) {
    let Some(window) = app.get_window(&mini_label(bot_id).unwrap_or_default()) else { return };
    let handle = mini_windows().get(bot_id.trim()).map(|entry| entry.bot_handle.clone()).unwrap_or_default();
    let shell = shell_state(bot_id);
    let title = match shell.tabs.iter().find(|tab| tab.id == shell.active_tab) {
        Some(tab) if !tab.title.is_empty() => format!("{handle} — {} — Ronic Mini Computer", tab.title),
        _ => format!("{handle} — Ronic Mini Computer"),
    };
    let _ = window.set_title(&title);
}

/// Drops registry entries whose window is gone (killed without an event, or a
/// stale entry from a crash), so the studio grid never shows dead cards.
/// Entries for a mid-spawn window are kept — see `spawning_windows`.
fn prune_dead_windows(map: &mut HashMap<String, BotMiniWindowInstance>, exists: impl Fn(&str) -> bool) {
    map.retain(|bot, entry| exists(&entry.window_label) || spawning_windows().contains(bot));
}

#[tauri::command]
pub fn list_bot_mini_computer_windows(app: AppHandle) -> Vec<BotMiniWindowInstance> {
    let mut map = mini_windows();
    prune_dead_windows(&mut map, |label| app.get_window(label).is_some());
    map.values().cloned().collect()
}

#[tauri::command]
pub async fn close_bot_mini_computer_window(app: AppHandle, bot_id: String) -> Result<String> {
    let label = mini_label(&bot_id)?;
    tauri::async_runtime::spawn_blocking(move || {
        if let Some(win) = app.get_window(&label) {
            park_browser_in_dock(&app, &bot_id);
            let _ = win.close();
        }
        mini_windows().remove(bot_id.trim());
        mark_mini_expanded(&bot_id, false);
        broadcast_shell(&app, &bot_id, "closed");
        Ok(format!("Closed {label}."))
    })
    .await
    .map_err(|e| err(format!("the window did not close: {e}")))?
}

/// Human takeover: focus the real window so the user can drive it with their
/// own mouse/keyboard; the bot driver refuses actions until resumed.
#[tauri::command]
pub fn set_bot_mini_window_takeover(app: AppHandle, bot_id: String, take_over: bool) -> Result<BotMiniWindowInstance> {
    let label = mini_label(&bot_id)?;
    if take_over {
        if let Some(win) = app.get_window(&label) {
            let _ = win.set_focus();
        }
    }
    let mut map = mini_windows();
    let instance = map
        .get_mut(&bot_id.trim().to_string())
        .ok_or_else(|| err("no mini window for that bot"))?;
    instance.mode = if take_over { "human_takeover".into() } else { "pip_isolated".into() };
    instance.status = if take_over { "human_controlling".into() } else { "running_isolated".into() };
    let snapshot = instance.clone();
    drop(map);
    let _ = app.emit("ronic://mini-computer", serde_json::json!({ "action": if take_over { "takeover" } else { "resumed" }, "botId": bot_id.trim(), "instance": snapshot }));
    Ok(snapshot)
}

/// Pillar 1 driver — synthetic DOM actions strictly inside a bot's own
/// window. `kind` is "read" | "click" | "type". Click/type target the
/// `control_index`-th interactive control and move the window's virtual
/// cursor; nothing is sent to the OS input stack.
#[tauri::command]
pub async fn drive_bot_computer_window(
    app: AppHandle,
    bot_id: String,
    kind: String,
    control_index: Option<i64>,
    text: Option<String>,
    squad: bool,
    extra: Option<String>,
) -> Result<MiniWindowHit> {
    // Async + blocking pool: the eval waits on the WebView2 completion
    // handler, which the MAIN thread's message pump must deliver — a sync
    // command would block that pump and deadlock every drive for 8s.
    tauri::async_runtime::spawn_blocking(move || {
        if EMERGENCY_HALT.load(Ordering::Relaxed) {
            return Err(err("emergency halt is engaged — resume the computer drivers first"));
        }
        {
            let map = mini_windows();
            if let Some(instance) = map.get(&bot_id.trim().to_string()) {
                if instance.mode == "human_takeover" {
                    return Err(err("the human has taken this window over"));
                }
            }
        }
        let label = if squad { squad_label(&bot_id)? } else { chrome_label(&bot_id)? };
        let hit = drive_labeled_window(&app, &label, &kind, control_index, text.as_deref(), None, extra.as_deref())?;
        let _ = app.emit("ronic://mini-computer", serde_json::json!({ "action": "driven", "botId": bot_id, "kind": kind }));
        Ok(hit)
    })
    .await
    .map_err(|e| err(format!("the drive did not run: {e}")))?
}

/// What a drive script evals into: the mini computer's Chrome child webview,
/// or a squad's whole webview window (squads keep their single-page window).
enum DriveSurface {
    Chrome(Webview<tauri::Wry>),
    Squad(tauri::WebviewWindow<tauri::Wry>),
}

impl DriveSurface {
    fn eval_with_callback(&self, script: String, cb: impl Fn(String) + Send + 'static) -> Result<()> {
        match self {
            DriveSurface::Chrome(webview) => webview.eval_with_callback(script, cb),
            DriveSurface::Squad(window) => window.eval_with_callback(script, cb),
        }
        .map_err(|e| err(e.to_string()))
    }

    fn url(&self) -> Option<url::Url> {
        match self {
            DriveSurface::Chrome(webview) => webview.url().ok(),
            DriveSurface::Squad(window) => window.url().ok(),
        }
    }

    fn navigate(&self, url: url::Url) {
        let _ = match self {
            DriveSurface::Chrome(webview) => webview.navigate(url),
            DriveSurface::Squad(window) => window.navigate(url),
        };
    }
}

fn get_drive_surface(app: &AppHandle, label: &str) -> Result<DriveSurface> {
    if label.starts_with(BROWSER_LABEL_PREFIX) || label.starts_with("webapp_") {
        let webview = app.get_webview(label).ok_or_else(|| err("that bot's computer window or workspace webapp is not open"))?;
        Ok(DriveSurface::Chrome(webview))
    } else {
        let window = app.get_webview_window(label).ok_or_else(|| err("that bot's computer window is not open"))?;
        Ok(DriveSurface::Squad(window))
    }
}

fn drive_labeled_window(
    app: &AppHandle,
    label: &str,
    kind: &str,
    control_index: Option<i64>,
    text: Option<&str>,
    expected_url: Option<&str>,
    extra: Option<&str>,
) -> Result<MiniWindowHit> {
    // Only our own computer-use windows and workspace webapps may be driven — never the main shell.
    if !label.starts_with("ronic_mini_comp_")
        && !label.starts_with("ronic_squad_comp_")
        && !label.starts_with(BROWSER_LABEL_PREFIX)
        && !label.starts_with("webapp_")
    {
        return Err(err("that window is not a bot computer window or workspace webapp"));
    }
    let win = get_drive_surface(app, label)?;
    let started = std::time::Instant::now();
    // Actions run exactly once (no retry — a repeat click would double-fire);
    // reads poll until the page answers. A wedged read gets one reload.
    match kind {
        "read" => {
            let (text_from, control_from) = read_offsets(extra);
            if text_from > 0 || control_from > 0 {
                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                return collect_once_at(&win, label, started, None, deadline, text_from, control_from)
                    .ok_or_else(|| err("the page did not answer"));
            }
            let attempts = 2;
            let mut last = err("the page did not answer");
            for attempt in 0..attempts {
                match poll_read_hit(&win, label, started, expected_url, Duration::from_millis(2400)) {
                    Ok(hit) => return Ok(hit),
                    Err(error) => {
                        last = error;
                        if attempt + 1 < attempts {
                            if let Some(current) = win.url() {
                                win.navigate(current);
                            }
                            thread::sleep(Duration::from_millis(250));
                        }
                    }
                }
            }
            if expected_url.is_none() {
                collect_once(&win, label, started, None, std::time::Instant::now() + Duration::from_secs(3)).ok_or(last)
            } else {
                Err(last)
            }
        }
        "click" | "type" => {
            let script = match kind {
                "click" => {
                    let id = control_index.ok_or_else(|| err("pick a control to click"))?;
                    mini_click_js(id)
                }
                _ => {
                    let id = control_index.ok_or_else(|| err("pick an input to type into"))?;
                    let text = text.unwrap_or_default();
                    if text.is_empty() {
                        return Err(err("Stuck: there is no prompt text to write. This chat turn is still running. It is not a background job."));
                    }
                    let host = win.url().and_then(|page| page.host_str().map(|item| item.to_string())).unwrap_or_default();
                    let pack = if crate::workspace_bridge::composer_injection_host(&host) {
                        crate::workspace_bridge::live_context_pack(app)
                    } else {
                        String::new()
                    };
                    let injected = crate::workspace_bridge::inject_composer_text(&host, &pack, text);
                    // A normal keystroke stays short. A context pack is appended for a
                    // real prompt on any composer that is not a team-message site.
                    let limit = if injected.contains("[Ronic OS connection]") { 12_000 } else { 2000 };
                    mini_type_js(id, &crate::util::prefix_utf8(&injected, limit))
                }
            };
            let acted = act_eval(&win, &script)?;
            let goto = acted.get("goto").and_then(|value| value.as_str()).filter(|url| !url.is_empty());
            follow_link(&win, goto);
            let mut hit = poll_read_hit(&win, label, started, goto, Duration::from_millis(if goto.is_some() { 2400 } else { 1200 }))?;
            if let Some(note) = acted.get("note").and_then(|value| value.as_str()).filter(|note| !note.is_empty()) {
                hit.note = Some(note.to_string());
            }
            Ok(hit)
        }
        "scroll" => {
            act_eval(&win, &mini_scroll_js(extra.unwrap_or("down")))?;
            poll_read_hit(&win, label, started, None, Duration::from_millis(1500))
        }
        "find" => {
            let query = extra.unwrap_or_default();
            if query.trim().is_empty() {
                return Err(err("say what to look for, like find \"add to cart\""));
            }
            let script = mini_find_js(&crate::util::prefix_utf8(query, 120));
            let raw = eval_window_json(&win, &script, Duration::from_secs(3))?;
            hit_from_json(&raw, label, started)
        }
        "submit" => {
            let id = control_index.ok_or_else(|| err("pick the input to submit; read the page again for a fresh id"))?;
            let acted = act_eval(&win, &mini_submit_js(id))?;
            let mut hit = poll_read_hit(&win, label, started, None, Duration::from_millis(1800))?;
            if let Some(note) = acted.get("note").and_then(|value| value.as_str()).filter(|note| !note.is_empty()) {
                hit.note = Some(note.to_string());
            }
            Ok(hit)
        }
        _ => Err(err("kind must be read, click, type, submit, scroll, or find")),
    }
}

/// A synthetic click does not follow `<a href>`. Open the address the page
/// returned, under the same http/https rule as inspect_page.
fn follow_link(win: &DriveSurface, goto: Option<&str>) {
    let Some(raw) = goto else { return };
    if let Ok(url) = agent_url_allowed(raw) {
        win.navigate(url);
    }
}

/// One action eval: surface the in-page error message, never retry.
/// The returned object carries a `note` when the action has something to say.
fn act_eval(win: &DriveSurface, script: &str) -> Result<serde_json::Value> {
    let raw = eval_window_json(win, script, Duration::from_secs(3)).map_err(|error| explain_stuck(&error.0))?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|_| explain_stuck("the page did not answer with usable JSON"))?;
    if value.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return Err(err(explain_from_value(&value)));
    }
    Ok(value)
}

/// Wraps a successful drive JSON (already carrying url/title/text/nodes) into
/// a MiniWindowHit with the window label and latency attached.
fn hit_from_json(raw: &str, label: &str, started: std::time::Instant) -> Result<MiniWindowHit> {
    let mut value: serde_json::Value = serde_json::from_str(raw).map_err(|_| explain_stuck("the page did not answer with usable JSON"))?;
    if value.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return Err(err(explain_from_value(&value)));
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("windowLabel".into(), serde_json::json!(label));
        object.insert("ms".into(), serde_json::json!(started.elapsed().as_millis() as i64));
    }
    serde_json::from_value(value).map_err(|e| err(e.to_string()))
}

/// ExecuteScript with callback, normalizing the WebView2 string-wrapping.
/// The completed handler drops the HRESULT (wry limitation), so any script
/// error arrives as an empty string — the caller retries rather than stalling.
fn eval_window_json(win: &DriveSurface, script: &str, timeout: std::time::Duration) -> Result<String> {
    static NEXT_CONTROL_BLOCK: AtomicU64 = AtomicU64::new(0);
    // shortcut: a script scans up to 401 controls, increase the block if that cap grows.
    let base = NEXT_CONTROL_BLOCK.fetch_add(512, Ordering::Relaxed);
    let script = format!("(function(__ronicIdBase) {{ return {script}; }})({base})");
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    win.eval_with_callback(script, move |result| {
        let _ = tx.send(result);
    })?;
    let raw = rx.recv_timeout(timeout).map_err(|_| err("the page did not answer"))?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return Err(err("the page did not answer"));
    }
    let mut value = trimmed.to_string();
    // WebView2 may hand back a JSON string containing JSON; unwrap one layer.
    if let Ok(inner) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if let serde_json::Value::String(nested) = &inner {
            if nested.trim_start().starts_with('{') {
                value = nested.clone();
            }
        }
    }
    Ok(value)
}

/// Shared page intelligence for the mini-window drive scripts: a visibility
/// filter over interactive controls (drops hidden, disabled, file inputs and
/// zero-size elements — the junk that once made the bot type into YouTube's
/// hidden file input), a rich label extractor, a relevance score, and the
/// page collector (text, numbered controls, readyState, media state).
const MINI_COLLECT_FN: &str = r#"function __ronicIsEditor(el){
  if (!el) return false;
  var tag = String(el.tagName || "").toLowerCase();
  if (tag === "textarea" || el.id === "PINHOLE_TEXT_AREA_ELEMENT_ID") return true;
  if (el.getAttribute("data-slate-editor") === "true") return true;
  if (el.isContentEditable || el.getAttribute("contenteditable") === "true") return true;
  if (String(el.getAttribute("role") || "") === "textbox") return true;
  if (tag === "input") {
    var type = String(el.getAttribute("type") || "text").toLowerCase();
    return type === "text" || type === "search" || type === "email" || type === "url" || type === "tel" || type === "password" || type === "";
  }
  return false;
}
function __ronicLabel(el){
  var editor = __ronicIsEditor(el);
  var label = el.getAttribute("aria-label") || el.getAttribute("placeholder") || el.getAttribute("aria-placeholder") || el.getAttribute("data-placeholder") || (!editor && el.innerText) || el.getAttribute("title") || el.getAttribute("name") || (!editor && el.value) || "";
  label = String(label).replace(/\s+/g, " ").trim().slice(0, 80);
  if (!label && editor) label = "prompt";
  return label;
}
function __ronicPushControl(out, el, ids){
  if (!el || out.length > 400) return;
  var tag = String(el.tagName || "").toLowerCase();
  var type = String(el.getAttribute("type") || "").toLowerCase();
  if (tag === "input" && (type === "hidden" || type === "file")) return;
  if (el.disabled || el.getAttribute("aria-disabled") === "true") return;
  if (!el.getClientRects().length) return;
  var r = el.getBoundingClientRect();
  if (r.width < 2 || r.height < 2) return;
  if (__ronicIsEditor(el)) tag = "input";
  var label = __ronicLabel(el), href = el.href || "", previous = ids.get(el);
  if (!previous || previous.label !== label || previous.tag !== tag || previous.href !== href) {
    previous = { id: ++__ronicIdBase, label: label, tag: tag, href: href };
    ids.set(el, previous);
  }
  out.push({ i: previous.id, el: el, tag: tag, label: label, x: Math.round(r.left + r.width / 2), y: Math.round(r.top + r.height / 2) });
}
function __ronicWalk(root, out, depth, ids){
  if (!root || depth > 6 || out.length > 400) return;
  var list;
  try { list = root.querySelectorAll("a,button,input,select,textarea,[role=button],[role=textbox],[role=searchbox],[role=combobox],[role=tab],[contenteditable=true],[data-slate-editor=true]"); }
  catch (e) { return; }
  for (var i = 0; i < list.length; i++) __ronicPushControl(out, list[i], ids);
  var hosts;
  try { hosts = root.querySelectorAll("*"); } catch (e2) { return; }
  var cap = hosts.length < 1500 ? hosts.length : 1500;
  for (var j = 0; j < cap; j++) {
    if (hosts[j].shadowRoot) __ronicWalk(hosts[j].shadowRoot, out, depth + 1, ids);
  }
}
function __ronicControls(){
  var url = String(location.href || "");
  var registry = document.__ronicControlRegistry;
  if (!registry || registry.url !== url) {
    registry = document.__ronicControlRegistry = { url: url, token: ++__ronicIdBase, ids: new WeakMap() };
  }
  var out = [];
  __ronicWalk(document, out, 0, registry.ids);
  return out;
}
function __ronicIsFlow(){
  var href = String(location.href || "");
  return href.indexOf("labs.google") !== -1 && href.indexOf("/flow") !== -1;
}
function __ronicComposerScore(el){
  if (!__ronicIsEditor(el)) return 0;
  if (el.id === "PINHOLE_TEXT_AREA_ELEMENT_ID") return 100;
  if (el.getAttribute("data-slate-editor") === "true") return 90;
  var hint = String((el.getAttribute("placeholder") || "") + " " + (el.getAttribute("aria-label") || "") + " " + (el.getAttribute("aria-placeholder") || "")).toLowerCase();
  if (hint.indexOf("video") !== -1 || hint.indexOf("generate") !== -1 || hint.indexOf("prompt") !== -1 || hint.indexOf("describe") !== -1) return 80;
  if (String(el.getAttribute("role") || "") === "textbox") return 50;
  if (String(el.tagName || "").toLowerCase() === "textarea") return 40;
  return 10;
}
function __ronicBestComposer(list){
  var best = null, score = 0;
  for (var i = 0; i < list.length; i++) {
    var s = __ronicComposerScore(list[i].el);
    if (s > score) { score = s; best = list[i].el; }
  }
  return best ? { el: best, score: score } : null;
}
function __ronicBlocker(list){
  var host = String(location.hostname || "");
  if (host === "accounts.google.com" || host.indexOf(".accounts.google.com") !== -1) return "sign-in";
  var best = __ronicBestComposer(list);
  var score = best ? best.score : 0;
  if (__ronicIsFlow() && score < 40) return "no-composer";
  if (score >= 40) return "composer-ready";
  for (var i = 0; i < list.length; i++) {
    var label = String(list[i].label || "").toLowerCase();
    if (label === "sign in" || label === "sign in with google") return "sign-in";
  }
  return "";
}
function __ronicFailCode(code){
  return { ok: false, error: String(code), url: String(location.href || ""), title: String(document.title || "") };
}
function __ronicTypeTarget(list, id){
  var direct = list.find(function (control) { return control.i === id; });
  return direct && __ronicIsEditor(direct.el) ? direct.el : null;
}
function __ronicHolds(got, wanted){
  var have = String(got || "").replace(/\s+/g, " ").trim();
  var need = String(wanted || "").replace(/\s+/g, " ").trim();
  if (!need) return false;
  var slice = need.slice(0, need.length < 48 ? need.length : 48);
  return have.indexOf(slice) !== -1;
}
function __ronicWrite(el, value){
  try { el.scrollIntoView({ block: "nearest", inline: "nearest" }); } catch (_) {}
  var rect = el.getBoundingClientRect();
  document.dispatchEvent(new CustomEvent("ronic-virtual-cursor", { detail: { x: Math.round(rect.left + rect.width / 2), y: Math.round(rect.top + rect.height / 2), tag: "input" } }));
  el.focus();
  var tag = String(el.tagName || "").toLowerCase();
  var editable = el.isContentEditable || el.getAttribute("contenteditable") === "true" || el.getAttribute("data-slate-editor") === "true";
  if ((tag === "textarea" || tag === "input") && !editable) {
    try {
      var tracker = el._valueTracker;
      if (tracker) tracker.setValue("");
    } catch (_) {}
    var proto = tag === "textarea" ? window.HTMLTextAreaElement.prototype : window.HTMLInputElement.prototype;
    var desc = Object.getOwnPropertyDescriptor(proto, "value");
    if (desc && desc.set) desc.set.call(el, value); else el.value = value;
    try { el.dispatchEvent(new InputEvent("input", { bubbles: true, composed: true, inputType: "insertText", data: value })); }
    catch (e) { el.dispatchEvent(new Event("input", { bubbles: true, composed: true })); }
    el.dispatchEvent(new Event("change", { bubbles: true, composed: true }));
    return String(el.value || "");
  }
  var sel = window.getSelection();
  if (sel) {
    var range = document.createRange();
    range.selectNodeContents(el);
    sel.removeAllRanges();
    sel.addRange(range);
  }
  try { document.execCommand("insertText", false, value); } catch (e2) {}
  var live = String(el.innerText || el.textContent || "");
  if (!__ronicHolds(live, value)) {
    try { el.dispatchEvent(new InputEvent("beforeinput", { bubbles: true, cancelable: true, composed: true, inputType: "insertText", data: value })); } catch (e3) {}
    try { document.execCommand("insertText", false, value); } catch (e4) {}
    live = String(el.innerText || el.textContent || "");
  }
  return live;
}
function __ronicScore(q, label, tag){
  var l = String(label).toLowerCase(), t = String(tag).toLowerCase();
  if (!q) return 0;
  if (l === q) return 100;
  if (l.split(" ").indexOf(q) !== -1) return 80;
  if (l.indexOf(q) === 0) return 70;
  if (l.indexOf(q) !== -1) return 50;
  if ((t + " " + l).indexOf(q) !== -1) return 30;
  return 0;
}
function __ronicAdDecision(inAd, label, disabled) {
  if (!inAd) return "";
  var text = String(label || "").toLowerCase().replace(/\s+/g, " ").trim();
  if (!text || disabled || text.indexOf("skip in") !== -1) return "waiting";
  if (text === "skip" || text === "skip ad" || text === "skip ads" || text.indexOf("skip ad") === 0) return "skip";
  return "waiting";
}
function __ronicFindSkip() {
  var direct = document.querySelector(".ytp-ad-skip-button-modern, .ytp-ad-skip-button, .ytp-skip-ad-button, .videoAdUiSkipButton");
  if (direct) return direct;
  var root = document.querySelector(".html5-video-player.ad-showing, .ad-showing, .ima-ad-container, .videoAdUi, .ytp-ad-player-overlay");
  if (!root) return null;
  var list = root.querySelectorAll("button, [role=button]");
  for (var i = 0; i < list.length; i++) {
    var label = __ronicLabel(list[i]).toLowerCase();
    if (label === "skip" || label === "skip ad" || label === "skip ads" || label.indexOf("skip ad") === 0 || label.indexOf("skip in") === 0) return list[i];
  }
  return null;
}
function __ronicFire(el, x, y) {
  if (!el) return;
  var rect = el.getBoundingClientRect();
  if (x == null) {
    x = Math.round(rect.left + rect.width / 2);
    y = Math.round(rect.top + rect.height / 2);
  }
  document.dispatchEvent(new CustomEvent("ronic-virtual-cursor", { detail: { x: x, y: y, tag: String(el.tagName || "bot").toLowerCase() } }));
  var common = { bubbles: true, cancelable: true, view: window, clientX: x, clientY: y, button: 0 };
  var types = ["pointerover", "pointerdown", "mousedown", "pointerup", "mouseup"];
  for (var i = 0; i < types.length; i++) {
    var type = types[i];
    try { el.dispatchEvent(type.indexOf("pointer") === 0 ? new PointerEvent(type, common) : new MouseEvent(type, common)); } catch (e) {}
  }
  try { el.click(); } catch (e2) {}
}
function __ronicShown(el) {
  if (!el || !el.getClientRects().length) return false;
  var r = el.getBoundingClientRect();
  return r.width > 2 && r.height > 2;
}
function __ronicInAd() {
  if (document.querySelector(".html5-video-player.ad-showing")) return true;
  var overlay = document.querySelector(".ytp-ad-player-overlay, .videoAdUi");
  if (overlay && __ronicShown(overlay)) return true;
  var skip = document.querySelector(".ytp-ad-skip-button-modern, .ytp-ad-skip-button, .ytp-skip-ad-button, .videoAdUiSkipButton");
  return !!(skip && __ronicShown(skip));
}
function __ronicAdState() {
  if (!__ronicInAd()) { window.__ronicAdSeen = 0; return ""; }
  if (!window.__ronicAdSeen) window.__ronicAdSeen = Date.now();
  var skip = __ronicFindSkip();
  var disabled = !!(skip && (skip.disabled || skip.getAttribute("aria-disabled") === "true" || !skip.getClientRects().length));
  if (__ronicAdDecision(true, skip ? __ronicLabel(skip) : "", disabled) === "skip" && skip) {
    __ronicFire(skip);
    window.__ronicAdSeen = 0;
    return "skipped";
  }
  if (!skip && (Date.now() - window.__ronicAdSeen) > 5000) return "unskippable";
  return "waiting";
}
function __ronicArmAdWatch() {
  if (window.__ronicAdWatch) return;
  window.__ronicAdWatch = setInterval(function () { try { __ronicAdState(); } catch (e) {} }, 400);
}
function __ronicCanScroll(el) {
  if (!el || el === document.body || el === document.documentElement) return false;
  var style;
  try { style = getComputedStyle(el); } catch (e) { return false; }
  var oy = style.overflowY;
  if (oy !== "auto" && oy !== "scroll" && oy !== "overlay") return false;
  return el.scrollHeight > el.clientHeight + 8;
}
function __ronicScroll(sign) {
  var dy = sign * Math.max(320, Math.round((window.innerHeight || 800) * 0.75));
  var x = Math.round((window.innerWidth || 800) / 2);
  var y = Math.round((window.innerHeight || 600) / 2);
  var el = document.elementFromPoint(x, y);
  var guard = 0;
  while (el && guard < 25) {
    if (__ronicCanScroll(el)) {
      var before = el.scrollTop;
      el.scrollTop = before + dy;
      if (el.scrollTop !== before) return;
    }
    el = el.parentElement;
    guard++;
  }
  var root = document.scrollingElement || document.documentElement;
  if (root) root.scrollTop = (root.scrollTop || 0) + dy;
}
function __ronicPageMoves() {
  var root = document.scrollingElement || document.documentElement;
  if (root && root.scrollHeight > (window.innerHeight || 800) + 160) return true;
  var x = Math.round((window.innerWidth || 800) / 2);
  var y = Math.round((window.innerHeight || 600) / 2);
  var el = document.elementFromPoint(x, y);
  var guard = 0;
  while (el && guard < 25) {
    if (__ronicCanScroll(el)) return true;
    el = el.parentElement;
    guard++;
  }
  return false;
}
function __ronicPlace(el) {
  try { el.scrollIntoView({ block: "nearest", inline: "nearest" }); } catch (_) {}
  var r = el.getBoundingClientRect();
  var x = Math.round(r.left + r.width / 2);
  var y = Math.round(r.top + Math.min(r.height / 2, 20));
  var maxX = Math.max(1, (window.innerWidth || 1) - 2);
  var maxY = Math.max(1, (window.innerHeight || 1) - 2);
  if (x < 1) x = 1;
  if (y < 1) y = 1;
  if (x > maxX) x = maxX;
  if (y > maxY) y = maxY;
  var skip = __ronicFindSkip();
  for (var step = 0; step < 5; step++) {
    var top = document.elementFromPoint(x, y);
    if (!top || top === el || (el.contains && el.contains(top)) || (top.contains && top.contains(el))) break;
    if (skip && (skip === top || (skip.contains && skip.contains(top)))) break;
    y = Math.min(maxY, y + 24);
  }
  return { x: x, y: y };
}
function __ronicSameTabLink(el) {
  if (!el || !el.closest) return null;
  var tag = String(el.tagName || "").toLowerCase();
  if (tag === "button" || tag === "input" || tag === "textarea" || tag === "select") return null;
  if (el.closest("button, input, textarea, select")) return null;
  var anchor = el.closest("a[href]");
  if (!anchor) return null;
  if (String(anchor.getAttribute("target") || "").toLowerCase() === "_blank") return null;
  var href = String(anchor.href || "");
  if (!/^https?:/i.test(href) || href === String(location.href)) return null;
  return anchor;
}
function __ronicPress(el) {
  var ad = __ronicAdState();
  if (ad === "skipped") return { note: "skipped the ad", goto: "" };
  var place = __ronicPlace(el);
  var top = document.elementFromPoint(place.x, place.y);
  var skip = __ronicFindSkip();
  if (top && skip && el !== top && !(el.contains && el.contains(top)) && (skip === top || (skip.contains && skip.contains(top)))) {
    __ronicFire(top, place.x, place.y);
    return { note: "skipped the ad covering that control", goto: "" };
  }
  var anchor = __ronicSameTabLink(el);
  if (anchor) {
    var href = String(anchor.href || "");
    document.dispatchEvent(new CustomEvent("ronic-virtual-cursor", { detail: { x: place.x, y: place.y, tag: "a" } }));
    // shortcut: a synthetic click does not follow the link. Rust opens `goto`. Upgrade when element.click() navigates on its own.
    return { note: "opened " + href.slice(0, 180), goto: href };
  }
  __ronicFire(el, place.x, place.y);
  return { note: "", goto: "" };
}
function __ronicCollect(textFrom, controlFrom, knownControls){
  try {
    __ronicArmAdWatch();
    var ad = __ronicAdState();
    var nodes = [];
    var controls = knownControls || __ronicControls();
    var editors = [];
    var rest = [];
    for (var i = 0; i < controls.length; i++) {
      if (__ronicIsEditor(controls[i].el)) editors.push(controls[i]); else rest.push(controls[i]);
    }
    var picked = editors.concat(rest);
    textFrom = textFrom | 0;
    controlFrom = controlFrom | 0;
    if (textFrom < 0) textFrom = 0;
    if (controlFrom < 0) controlFrom = 0;
    var totalControls = picked.length;
    if (controlFrom > totalControls) controlFrom = totalControls;
    for (var n = controlFrom; n < picked.length && nodes.length < 40; n++) {
      nodes.push({ id: picked[n].i, tag: picked[n].tag, label: picked[n].label, x: picked[n].x, y: picked[n].y });
    }
    var text = document.body && document.body.innerText ? String(document.body.innerText) : "";
    text = text.replace(/\s+/g, " ").trim();
    var totalText = text.length;
    if (textFrom > totalText) textFrom = totalText;
    var slice = text.slice(textFrom, textFrom + 1200);
    var media = null;
    var video = document.querySelector("video");
    if (video || ad) {
      media = { playing: !ad && !!video && video.paused === false && video.currentTime > 0, paused: !!video && video.paused === true && !ad, currentTime: video ? Math.round((video.currentTime || 0) * 10) / 10 : 0, duration: video ? Math.round((video.duration || 0) * 10) / 10 : 0, muted: !!(video && video.muted === true), ad: ad };
    }
    return { url: String(location.href || ""), title: String(document.title || ""), documentToken: document.__ronicControlRegistry.token, text: slice, textFrom: textFrom, textNext: textFrom + slice.length, textLen: totalText, controlFrom: controlFrom, controlNext: controlFrom + nodes.length, controlCount: totalControls, nodes: nodes, ready: String(document.readyState || ""), media: media, blocker: __ronicBlocker(controls) };
  } catch (error) {
    return { url: "", title: "", text: "", nodes: [], ready: "error", media: null, error: String(error) };
  }
}"#;

/// Plain sync collect. ExecuteScript in this WebView2 runtime does NOT await
/// returned promises (it hands back `{}`), so every drive script must return
/// a plain object; waiting happens in Rust (poll_read_hit).
fn mini_collect_js() -> String {
    mini_collect_at(0, 0)
}

fn mini_collect_at(text_from: i64, control_from: i64) -> String {
    let text_from = text_from.max(0);
    let control_from = control_from.max(0);
    format!(
        r#"(function(){{
  {MINI_COLLECT_FN}
  return __ronicCollect({text_from}, {control_from});
}})()"#
    )
}

/// `extra` is `offset:N,controls:M` from read_page. Anything else is a fresh read.
fn read_offsets(extra: Option<&str>) -> (i64, i64) {
    let Some(extra) = extra else {
        return (0, 0);
    };
    let mut text_from = 0i64;
    let mut control_from = 0i64;
    for part in extra.split(',') {
        let part = part.trim();
        if let Some(rest) = part.strip_prefix("offset:") {
            text_from = rest.trim().parse().unwrap_or(0);
        } else if let Some(rest) = part.strip_prefix("controls:") {
            control_from = rest.trim().parse().unwrap_or(0);
        }
    }
    (text_from.clamp(0, 500_000), control_from.clamp(0, 5_000))
}

/// Tells the agent the next read_page offset when this slice is not the whole page.
pub fn read_more_note(text_next: i64, text_len: i64, control_next: i64, control_count: i64) -> Option<String> {
    let more_text = text_len > text_next && text_next >= 0;
    let more_controls = control_count > control_next && control_next >= 0;
    if !more_text && !more_controls {
        return None;
    }
    let mut parts = Vec::new();
    if more_text {
        parts.push(format!("text continues at offset {text_next} of {text_len}"));
    }
    if more_controls {
        parts.push(format!("controls continue at controlOffset {control_next} of {control_count}"));
    }
    Some(format!("more: {}. Call read_page with that offset.", parts.join("; ")))
}

/// `id` identifies a visible element from the current page.
/// Clicks run synchronously and return plain objects; the control is scrolled
/// into view first so an off-screen id still lands, and the fresh page state
/// is gathered by poll_read_hit right after.
fn mini_click_js(id: i64) -> String {
    format!(
        r#"(function(){{
  {MINI_COLLECT_FN}
  try {{
    var list = __ronicControls();
    var c = list.find(function (control) {{ return control.i === {id}; }});
    if (!c) return {{ ok: false, error: "stale control id — read the page again for fresh ids" }};
    var pressed = __ronicPress(c.el);
    return {{ ok: true, note: (pressed && pressed.note) || "", goto: (pressed && pressed.goto) || "" }};
  }} catch (error) {{
    return {{ ok: false, error: String(error) }};
  }}
}})()"#
    )
}

fn mini_type_js(id: i64, text: &str) -> String {
    let encoded = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(function(){{
  {MINI_COLLECT_FN}
  try {{
    var list = __ronicControls();
    var chosen = __ronicTypeTarget(list, {id});
    if (!chosen) {{
      var blocker = __ronicBlocker(list);
      if (blocker === "sign-in" || blocker === "no-composer") return __ronicFailCode(blocker);
      if (!list.some(function (control) {{ return control.i === {id}; }})) return __ronicFailCode("stale control id — read the page again for fresh ids");
      return __ronicFailCode("not a text field");
    }}
    var value = {encoded};
    var wrote = __ronicWrite(chosen, value);
    if (!__ronicHolds(wrote, value)) return __ronicFailCode("prompt-rejected");
    var note = "Wrote the prompt into the text field.";
    if (__ronicIsFlow()) note += " Click Create to start generation.";
    return {{ ok: true, note: note }};
  }} catch (error) {{
    return __ronicFailCode(String(error));
  }}
}})()"#
    )
}

/// Smart click: scores every visible control against the query, picks the
/// best match itself, scrolls it into view, and clicks — one tool call
/// instead of read → find → click. Falls back with a helpful error.
fn mini_smart_click_js(query: &str) -> String {
    let encoded = serde_json::to_string(&query.to_lowercase()).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(function(){{
  {MINI_COLLECT_FN}
  var q = {encoded};
  try {{
    var best = null, bestScore = 0;
    var controls = __ronicControls();
    for (var i = 0; i < controls.length; i++) {{
      var s = __ronicScore(q, controls[i].label, controls[i].tag);
      if (s > bestScore || (s === bestScore && best && controls[i].y < best.y)) {{ best = controls[i]; bestScore = s; }}
    }}
    if (!best || bestScore < 30) return {{ ok: false, error: "no visible control matching \"" + q + "\" — read the page and click by id instead" }};
    var pressed = __ronicPress(best.el);
    return {{ ok: true, note: (pressed && pressed.note) || "", goto: (pressed && pressed.goto) || "", chosen: {{ id: best.i, tag: best.tag, label: best.label }} }};
  }} catch (error) {{
    return {{ ok: false, error: String(error) }};
  }}
}})()"#
    )
}

/// Scrolls the page by a viewport step. direction is "down" or "up".
fn mini_scroll_js(direction: &str) -> String {
    let sign = if direction == "up" { -1 } else { 1 };
    format!(
        r#"(function(){{
  {MINI_COLLECT_FN}
  try {{
    __ronicScroll({sign});
    return {{ ok: true }};
  }} catch (error) {{
    return {{ ok: false, error: String(error) }};
  }}
}})()"#
    )
}

/// Finds visible controls whose label or tag matches the query, ranked by
/// relevance (exact > whole word > prefix > substring) — lets the agent reach
/// controls beyond the 40 the read caps at (forms, shops).
fn mini_find_js(query: &str) -> String {
    let encoded = serde_json::to_string(&query.to_lowercase()).unwrap_or_else(|_| "\"\"".into());
    format!(
        r#"(function(){{
  {MINI_COLLECT_FN}
  var q = {encoded};
  try {{
    var scored = [];
    var controls = __ronicControls();
    for (var i = 0; i < controls.length; i++) {{
      var s = __ronicScore(q, controls[i].label, controls[i].tag);
      if (s >= 30) scored.push({{ s: s, c: controls[i] }});
    }}
    scored.sort(function (a, b) {{ return b.s - a.s || a.c.y - b.c.y; }});
    var hits = [];
    for (var j = 0; j < scored.length && hits.length < 15; j++) {{
      hits.push({{ id: scored[j].c.i, tag: scored[j].c.tag, label: scored[j].c.label, x: scored[j].c.x, y: scored[j].c.y }});
    }}
    if (hits.length === 0) {{
      var scrollable = __ronicPageMoves();
      return {{ ok: false, error: "no visible control matching \"" + q + "\"" + (scrollable ? " — the page scrolls; try scroll_page then find_control again, or click_control with match" : " — try a shorter word") }};
    }}
    var page = __ronicCollect(0, 0, controls);
    return {{ ok: true, url: page.url, title: page.title, documentToken: page.documentToken, text: page.text, nodes: hits, media: page.media }};
  }} catch (error) {{
    return {{ ok: false, error: String(error) }};
  }}
}})()"#
    )
}

/// Same host + path (query ignored) — a navigation to the wanted page counts
/// as committed once this matches.
fn same_host_path(live: &str, expected: &str) -> bool {
    let Ok(live) = url::Url::parse(live) else { return false };
    let Ok(expected) = url::Url::parse(expected) else { return false };
    live.host_str() == expected.host_str()
        && live.path().trim_end_matches('/') == expected.path().trim_end_matches('/')
}

/// True when both addresses are http(s) documents on the same host and path.
/// shortcut: the query is ignored, so two YouTube `/watch` videos count as one
/// page. Upgrade when the dock browser should play a different video beside a paused computer.
pub(crate) fn pages_share_document(live: &str, expected: &str) -> bool {
    live.starts_with("http") && expected.starts_with("http") && same_host_path(live, expected)
}

/// The mini computer's visible Chrome tab is already this page. The other
/// browser must not open a second copy.
pub(crate) fn chrome_has_page(bot_id: &str, url: &str) -> bool {
    let shell = shell_state(bot_id);
    shell
        .tabs
        .iter()
        .any(|tab| tab.id == shell.active_tab && pages_share_document(&tab.url, url))
}

/// One collect eval turned into a hit, or None while the page is not usable
/// yet (loading, blank, or still on the previous document).
fn collect_once(win: &DriveSurface, label: &str, started: std::time::Instant, expected: Option<&str>, deadline: std::time::Instant) -> Option<MiniWindowHit> {
    collect_once_at(win, label, started, expected, deadline, 0, 0)
}

fn collect_once_at(
    win: &DriveSurface,
    label: &str,
    started: std::time::Instant,
    expected: Option<&str>,
    deadline: std::time::Instant,
    text_from: i64,
    control_from: i64,
) -> Option<MiniWindowHit> {
    let remaining = deadline.saturating_duration_since(std::time::Instant::now()).min(std::time::Duration::from_secs(3));
    let raw = eval_window_json(win, &mini_collect_at(text_from, control_from), remaining).ok()?;
    let mut value: serde_json::Value = serde_json::from_str(&raw).ok()?;
    if value.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return None;
    }
    if let Some(object) = value.as_object_mut() {
        object.insert("windowLabel".into(), serde_json::json!(label));
        object.insert("ms".into(), serde_json::json!(started.elapsed().as_millis() as i64));
    }
    let hit: MiniWindowHit = serde_json::from_value(value).ok()?;
    let usable = hit.ready == "complete" || hit.ready == "interactive" || !hit.text.is_empty() || !hit.nodes.is_empty();
    let on_page = expected.map(|want| same_host_path(&hit.url, want)).unwrap_or(true);
    if usable && on_page {
        Some(hit)
    } else {
        None
    }
}

/// Polls sync collect evals (each a fast round trip) until the page is usable
/// and — when an expected url is given — that page has committed.
fn mini_submit_js(id: i64) -> String {
    format!(r#"(function(){{
  {MINI_COLLECT_FN}
  try {{
    var list = __ronicControls();
    var chosen = __ronicTypeTarget(list, {id});
    if (!chosen) return {{ ok: false, error: "that control is not an available editor — read the page again" }};
    chosen.focus();
    var root = chosen.getRootNode ? chosen.getRootNode() : document;
    var active = root.activeElement || document.activeElement;
    if (active && active !== chosen && chosen.contains(active) && __ronicIsEditor(active)) chosen = active;
    var useDefault = chosen.dispatchEvent(new KeyboardEvent("keydown", {{ key: "Enter", code: "Enter", bubbles: true, cancelable: true }}));
    if (useDefault && chosen.form) chosen.form.requestSubmit();
    return {{ ok: true, note: "Submitted from the same editor that received the prompt." }};
  }} catch (error) {{ return {{ ok: false, error: String(error) }}; }}
}})()"#)
}

fn poll_read_hit(win: &DriveSurface, label: &str, started: std::time::Instant, expected: Option<&str>, cap: std::time::Duration) -> Result<MiniWindowHit> {
    let deadline = std::time::Instant::now() + cap;
    loop {
        if EMERGENCY_HALT.load(Ordering::Relaxed) {
            return Err(err("emergency halt is engaged — the human paused all bot computers"));
        }
        if let Some(hit) = collect_once(win, label, started, expected, deadline) {
            return Ok(hit);
        }
        if std::time::Instant::now() >= deadline {
            let live = win.url().map(|url| url.to_string()).unwrap_or_default();
            let where_now = if live.is_empty() { String::new() } else { format!(" ({live})") };
            return Err(err(format!(
                "Stuck: the page did not answer{where_now}. {STILL_IN_CHAT}"
            )));
        }
        thread::sleep(Duration::from_millis(70));
    }
}

// ---------------------------------------------------------------------------
// Agent driver — the chat tools (inspect_page / read_page / click_control /
// type_text) land here so a bot's computer work visibly opens in its own mini
// window instead of a hidden helper webview.
// ---------------------------------------------------------------------------

/// Refuses when the human halted the drivers or took the window over.
fn agent_gate(bot_id: &str) -> Result<()> {
    if EMERGENCY_HALT.load(Ordering::Relaxed) {
        return Err(err("emergency halt is engaged — the human paused all bot computers"));
    }
    let map = mini_windows();
    if let Some(instance) = map.get(bot_id.trim()) {
        if instance.mode == "human_takeover" {
            return Err(err("the human has taken this bot's window over"));
        }
    }
    Ok(())
}

/// Agent URL policy: https anywhere, http only for local servers — the same
/// rule the bot screen always applied.
pub fn agent_url_allowed(raw: &str) -> Result<url::Url> {
    let parsed = crate::workspace_apps::page_url(raw)?;
    if parsed.scheme() == "http" && !crate::workspace_apps::local_port_open(&parsed) {
        return Err(err("that local server is not running"));
    }
    Ok(parsed)
}

/// Makes sure the bot's mini computer (shell window + Chrome webview) is open
/// and, when a url is given, on that page in a Chrome tab. Never steals focus
/// from the user's foreground app — the window simply appears.
pub fn agent_ensure_mini_window(
    app: &AppHandle,
    home: &std::path::Path,
    bot_id: &str,
    bot_handle: &str,
    url: Option<&str>,
) -> Result<String> {
    let bot_id = bot_id.trim().to_string();
    if bot_id.is_empty() {
        return Err(err("that bot has no computer of its own"));
    }
    let parsed = match url.map(str::trim).filter(|value| !value.is_empty()) {
        Some(target) => Some(agent_url_allowed(target)?),
        None => None,
    };
    if let Some(target) = parsed {
        open_chrome_tab(app, home, &bot_id, bot_handle, target, true)?;
    }
    Ok(mini_label(&bot_id)?)
}

/// Last control snapshot per bot — the raw material for Tier-2 stale-control
/// healing. `note_agent_drive` refreshes it on every successful drive action.
fn last_controls() -> &'static Mutex<HashMap<String, (i64, Vec<MiniWindowNode>)>> {
    static LAST: OnceLock<Mutex<HashMap<String, (i64, Vec<MiniWindowNode>)>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(HashMap::new()))
}

fn describe_node(node: Option<&MiniWindowNode>) -> String {
    match node {
        Some(n) if n.label.trim().is_empty() => format!("{} control", n.tag),
        Some(n) => format!("{} \"{}\"", n.tag, clip80(&n.label)),
        None => "unknown control".into(),
    }
}

/// A replacement needs the same tag and label, uniquely, in the same document.
fn rematch_control(fresh: &[MiniWindowNode], old: &MiniWindowNode) -> Option<i64> {
    let label = fold_name(&old.label);
    if label.is_empty() {
        return None;
    }
    let mut matches = fresh.iter().filter(|node| node.tag == old.tag && fold_name(&node.label) == label);
    let matched = matches.next()?;
    matches.next().is_none().then_some(matched.id)
}

/// Tier-2 selector auto-heal: a control id from a previous read goes stale
/// when the page re-renders under the agent. Re-snapshot the
/// page, re-resolve the same control from the last snapshot, and act on the
/// fresh id. Returns the hit plus the id actually acted on.
fn heal_stale_control(app: &AppHandle, label: &str, bot_id: &str, kind: &str, id: i64, text: Option<&str>) -> Result<(MiniWindowHit, i64)> {
    let stale = last_controls()
        .lock()
        .ok()
        .and_then(|map| {
            let (token, nodes) = map.get(bot_id.trim())?;
            let old = nodes.iter().find(|node| node.id == id)?;
            (rematch_control(nodes, old) == Some(id)).then(|| (*token, old.clone()))
        });
    let Some((document_token, old)) = stale else {
        return Err(err("stale control id — read the page again for fresh ids"));
    };
    for attempt in 0..3 {
        let fresh = drive_labeled_window(app, label, "read", None, None, None, None)?;
        if fresh.document_token != document_token {
            return Err(err("the page changed — read it again for fresh control ids"));
        }
        // A partial snapshot can't rule out a duplicate label farther down the page.
        match (fresh.control_next == fresh.control_count).then(|| rematch_control(&fresh.nodes, &old)).flatten() {
            Some(new_id) => {
                agent_gate(bot_id)?;
                let hit = drive_labeled_window(app, label, kind, Some(new_id), text, None, None)?;
                let to_desc = describe_node(fresh.nodes.iter().find(|node| node.id == new_id));
                let from_desc = describe_node(Some(&old));
                crate::remediation_core::record_selector_heal(bot_id, &format!("[{id}] {from_desc}"), &format!("[{new_id}] {to_desc}"));
                let mut hit = hit;
                hit.note = Some(format!(
                    "auto-healed: [{}] {} → [{}] {} — the page changed under us, so the control was remapped from the last snapshot",
                    id, from_desc, new_id, to_desc
                ));
                return Ok((hit, new_id));
            }
            None if attempt < 2 => thread::sleep(Duration::from_millis(450)),
            None => {
                return Err(err(format!(
                    "control [{}] {} is gone from the fresh page snapshot — read the page and pick a new control",
                    id, describe_node(Some(&old))
                )))
            }
        }
    }
    unreachable!("heal loop returns on every branch")
}

fn note_agent_drive(app: &AppHandle, bot_id: &str, hit: &MiniWindowHit, cursor_at: Option<[i32; 2]>) {
    if let Ok(mut map) = last_controls().lock() {
        if hit.document_token != 0 && hit.control_from == 0 && hit.control_count == hit.nodes.len() as i64 {
            map.insert(bot_id.trim().to_string(), (hit.document_token, hit.nodes.clone()));
        } else if map.get(bot_id.trim()).is_some_and(|(token, _)| *token != hit.document_token) {
            map.remove(bot_id.trim());
        }
    }
    {
        let mut map = mini_windows();
        if let Some(entry) = map.get_mut(bot_id.trim()) {
            entry.current_url_or_app = hit.url.clone();
            entry.status = "bot_driving".into();
            if let Some(at) = cursor_at {
                entry.virtual_cursor_xy = at;
            }
        }
    }
    // The page the agent just read IS the active tab — keep its title/url in
    // the tab strip and the native title bar in sync.
    if !hit.title.is_empty() {
        update_shell_state(bot_id, |state| {
            let target_id = state.active_tab.clone();
            if let Some(tab) = state.tabs.iter_mut().find(|tab| tab.id == target_id) {
                tab.title = clip80(&hit.title);
                tab.url = hit.url.clone();
            }
        });
        sync_window_title(app, bot_id);
    }
    broadcast_shell(app, bot_id, "driven");
    if let Ok(label) = chrome_label(bot_id) {
        if app.get_webview(&label).is_some() {
            crate::site_session::schedule_export(app, &label);
        }
    }
}

const STILL_IN_CHAT: &str = "This chat turn is still running. It is not a background job.";

fn explain_stuck(message: &str) -> crate::error::RonicError {
    if message.starts_with("Stuck:") {
        err(message)
    } else {
        let message: String = message.chars().take(240).collect();
        err(format!("Stuck: {message}. {STILL_IN_CHAT}"))
    }
}

/// Plain status for the chat pill while a browser tool is in flight.
pub fn live_browser_status(tool: &str, detail: &str) -> String {
    let what = match tool {
        "inspect_page" => "Opening the page",
        "read_page" => "Reading the page",
        "type_text" => "Writing the prompt into the page",
        "click_control" => "Clicking a control",
        "wait_for" => "Waiting for the page",
        "scroll_page" => "Scrolling the page",
        "find_control" => "Looking for a control",
        "computer_shell" => "Driving the mini computer",
        _ => "Working in the browser",
    };
    let detail: String = detail.trim().chars().take(80).collect();
    if detail.is_empty() {
        format!("{what}. {STILL_IN_CHAT}")
    } else {
        format!("{what} ({detail}). {STILL_IN_CHAT}")
    }
}

/// The first line that tells the user why the browser step is stuck.
pub fn stuck_line(output: &str) -> Option<String> {
    output.lines().map(str::trim).find(|line| line.starts_with("Stuck:")).map(|line| line.chars().take(280).collect())
}

/// User-facing reason for a page that cannot take a prompt yet.
pub fn page_status_line(url: &str, blocker: &str, title: &str) -> Option<String> {
    let url = url.trim();
    let title = title.trim();
    let titled = if title.is_empty() { String::new() } else { format!(" ({title})") };
    let located = if url.is_empty() { String::new() } else { format!(" at {url}") };
    match blocker {
        "sign-in" => Some(format!(
            "Stuck: Google sign-in is on screen{titled}{located}. The prompt was not written because the composer is not available until sign-in finishes. Finish signing in in this bot's browser. {STILL_IN_CHAT}"
        )),
        "no-composer" => Some(format!(
            "Stuck: the page is open{titled}{located}, but the prompt box is not on this screen. On Google Flow the composer is inside a project, not on the project gallery. Open a project, then the prompt can be written. {STILL_IN_CHAT}"
        )),
        "prompt-rejected" => Some(format!(
            "Stuck: the prompt was sent to the composer and the page did not keep it{titled}{located}. {STILL_IN_CHAT}"
        )),
        _ => None,
    }
}

pub fn explain_from_value(value: &serde_json::Value) -> String {
    let code = value.get("error").and_then(|item| item.as_str()).unwrap_or("the action failed");
    let url = value.get("url").and_then(|item| item.as_str()).unwrap_or("");
    let title = value.get("title").and_then(|item| item.as_str()).unwrap_or("");
    page_status_line(url, code, title).unwrap_or_else(|| {
        if code.starts_with("Stuck:") {
            code.to_string()
        } else {
            let code: String = code.chars().take(240).collect();
            format!("Stuck: {code}. {STILL_IN_CHAT}")
        }
    })
}

pub fn agent_drive_open(app: &AppHandle, state: &crate::AppState, bot_id: &str, bot_handle: &str, url: &str) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let target = agent_url_allowed(url)?;
    agent_ensure_mini_window(app, &state.home, bot_id, bot_handle, Some(target.as_str()))?;
    // The bot just opened a page on purpose — bring its Chrome to the front of
    // the mini computer so the human sees the work happen.
    {
        let shell = shell_state(bot_id);
        if !shell.tabs.is_empty() && (shell.app != "chrome" || !shell.chrome_visible) {
            update_shell_state(bot_id, |s| {
                s.app = "chrome".into();
                s.chrome_visible = true;
            });
            if let Some(window) = app.get_window(&mini_label(bot_id).unwrap_or_default()) {
                let _ = window.show();
                let _ = window.unminimize();
            }
            apply_chrome_visibility(app, bot_id);
            sync_instance_summary(app, bot_id);
            broadcast_shell(app, bot_id, "chrome");
        }
    }
    // The read script waits in-page for this exact page to commit and become
    // usable, so no fixed sleep is needed here.
    let label = chrome_label(bot_id)?;
    let hit = drive_labeled_window(app, &label, "read", None, None, Some(target.as_str()), None)?;
    let cursor = hit.nodes.first().map(|node| [node.x, node.y]);
    note_agent_drive(app, bot_id, &hit, cursor);
    Ok(hit)
}

/// Resolves the bot's Chrome webview for a drive call, opening the browser
/// (about:blank) when the shell is up but Chrome was never used.
/// If an in-workspace webapp is open beside the chat and no mini computer is active,
/// drive that in-workspace webapp so the bot can seamlessly access and control it.
fn agent_chrome_surface(app: &AppHandle, bot_id: &str) -> Result<String> {
    let label = chrome_label(bot_id)?;
    if app.get_webview(&label).is_some() {
        return Ok(label);
    }
    if let Some(active) = crate::workspace_apps::active_webapp() {
        let web_label = format!("webapp_{active}");
        if app.get_webview(&web_label).is_some() {
            return Ok(web_label);
        }
    }
    let home = crate::util::product_home();
    ensure_chrome(app, &home, bot_id, None)?;
    Ok(label)
}

pub fn agent_drive_workspace_webapp(
    app: &AppHandle,
    bot_id: &str,
    app_id_opt: Option<&str>,
    action: &str,
    control_id: Option<i64>,
    text: Option<&str>,
    query: Option<&str>,
) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let target_id = if let Some(id) = app_id_opt.filter(|s| !s.trim().is_empty()) {
        id.trim().trim_start_matches("webapp_").to_string()
    } else if let Some(active) = crate::workspace_apps::active_webapp() {
        active
    } else {
        return Err(err("No workspace webapp is currently open on the right side. Open one first with workspace_webapp (action: 'open', app: 'chatgpt')."));
    };
    let label = format!("webapp_{target_id}");
    if app.get_webview(&label).is_none() {
        let _ = crate::workspace_apps::open_workspace_webapp_by_bot(app, &target_id, None, None);
    }
    if app.get_webview(&label).is_none() {
        return Err(err(format!("Workspace webapp '{target_id}' is not open.")));
    }
    let hit = drive_labeled_window(app, &label, action, control_id, text, None, query)?;
    note_agent_drive(app, bot_id, &hit, None);
    Ok(hit)
}

pub fn agent_drive_read(app: &AppHandle, bot_id: &str, text_from: i64, control_from: i64) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let label = agent_chrome_surface(app, bot_id)?;
    let extra = format!("offset:{text_from},controls:{control_from}");
    let hit = drive_labeled_window(app, &label, "read", None, None, None, Some(&extra))?;
    note_agent_drive(app, bot_id, &hit, None);
    Ok(hit)
}

pub fn agent_drive_click(app: &AppHandle, bot_id: &str, id: i64) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let label = agent_chrome_surface(app, bot_id)?;
    let (hit, used) = match drive_labeled_window(app, &label, "click", Some(id), None, None, None) {
        Ok(hit) => (hit, id),
        // Tier 2: the id went stale (page navigated/re-rendered) — re-resolve.
        Err(error) if error.0.contains("stale control id") => heal_stale_control(app, &label, bot_id, "click", id, None)?,
        Err(error) => return Err(error),
    };
    let cursor = hit.nodes.iter().find(|node| node.id == used).map(|node| [node.x, node.y]);
    note_agent_drive(app, bot_id, &hit, cursor);
    Ok(hit)
}

pub fn agent_drive_type(app: &AppHandle, bot_id: &str, id: i64, text: &str) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let label = agent_chrome_surface(app, bot_id)?;
    let (hit, used) = match drive_labeled_window(app, &label, "type", Some(id), Some(text), None, None) {
        Ok(hit) => (hit, id),
        Err(error) if error.0.contains("stale control id") => heal_stale_control(app, &label, bot_id, "type", id, Some(text))?,
        Err(error) => return Err(error),
    };
    let cursor = hit.nodes.iter().find(|node| node.id == used).map(|node| [node.x, node.y]);
    note_agent_drive(app, bot_id, &hit, cursor);
    Ok(hit)
}

pub fn agent_drive_scroll(app: &AppHandle, bot_id: &str, direction: &str) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let label = agent_chrome_surface(app, bot_id)?;
    let hit = drive_labeled_window(app, &label, "scroll", None, None, None, Some(direction))?;
    note_agent_drive(app, bot_id, &hit, None);
    Ok(hit)
}

pub fn agent_drive_find(app: &AppHandle, bot_id: &str, query: &str) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let label = agent_chrome_surface(app, bot_id)?;
    let hit = drive_labeled_window(app, &label, "find", None, None, None, Some(query))?;
    note_agent_drive(app, bot_id, &hit, None);
    Ok(hit)
}

/// Smart click: the page picks the best visible match for the query itself,
/// scrolls it into view, clicks, and the fresh state is read back — one tool
/// call instead of read → find → click. The chosen control rides back in the
/// hit's note so the agent can confirm what it clicked.
pub fn agent_drive_smart_click(app: &AppHandle, bot_id: &str, query: &str) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let label = agent_chrome_surface(app, bot_id)?;
    let win = get_drive_surface(app, &label)?;
    let started = std::time::Instant::now();
    let raw = eval_window_json(&win, &mini_smart_click_js(&crate::util::prefix_utf8(query, 120)), Duration::from_secs(3)).map_err(|error| explain_stuck(&error.0))?;
    let value: serde_json::Value = serde_json::from_str(&raw).map_err(|_| explain_stuck("the page did not answer with usable JSON"))?;
    if value.get("ok").and_then(|v| v.as_bool()) == Some(false) {
        return Err(err(explain_from_value(&value)));
    }
    let chosen = value
        .get("chosen")
        .map(|c| {
            let id = c.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
            let tag = c.get("tag").and_then(|v| v.as_str()).unwrap_or("control");
            let text = c.get("label").and_then(|v| v.as_str()).unwrap_or("");
            format!("clicked [{id}] {tag} {text}")
        })
        .unwrap_or_else(|| format!("clicked best match for \"{query}\""));
    let press_note = value.get("note").and_then(|item| item.as_str()).unwrap_or("").trim().to_string();
    let goto = value.get("goto").and_then(|item| item.as_str()).filter(|url| !url.is_empty());
    follow_link(&win, goto);
    let mut hit = poll_read_hit(&win, &label, started, goto, Duration::from_millis(if goto.is_some() { 2400 } else { 1200 }))?;
    hit.note = Some(if press_note.is_empty() { chosen } else { format!("{press_note} ({chosen})") });
    note_agent_drive(app, bot_id, &hit, None);
    Ok(hit)
}

/// Waits until a matching control appears (`query`) or the video is actually
/// playing (`media: "playing"`) — either condition satisfies. Polls fast evals
/// under a caller cap. This is the readiness prediction primitive: after a
/// click that loads a page, wait_for once instead of re-reading in a loop.
pub fn agent_drive_wait(app: &AppHandle, bot_id: &str, query: Option<&str>, media: Option<&str>, cap_ms: u64) -> Result<MiniWindowHit> {
    agent_gate(bot_id)?;
    let label = agent_chrome_surface(app, bot_id)?;
    let started = std::time::Instant::now();
    let want_playing = media.map(|m| m.eq_ignore_ascii_case("playing")).unwrap_or(false);
    let wanted = query.map(str::trim).filter(|q| !q.is_empty());
    // A skippable ad shows its button a few seconds in. Give that button time,
    // then press it, instead of treating the ad as the video.
    let cap_ms = if want_playing { cap_ms.max(8_000) } else { cap_ms };
    let deadline = started + Duration::from_millis(cap_ms.clamp(500, 12_000));
    if !want_playing && wanted.is_none() {
        return Err(err("wait_for needs a query like \"add to cart\", or media: \"playing\"."));
    }
    loop {
        agent_gate(bot_id)?;
        if let Some(win) = app.get_webview(&label) {
            let win = DriveSurface::Chrome(win);
            if let Some(hit) = collect_once(&win, &label, started, None, deadline) {
                let ad = hit.media.as_ref().map(|item| item.ad.clone()).unwrap_or_default();
                let playing = hit.media.as_ref().is_some_and(|item| item.playing);
                if want_playing && playing && ad.is_empty() {
                    note_agent_drive(app, bot_id, &hit, None);
                    return Ok(hit);
                }
                if want_playing && ad == "unskippable" {
                    let mut hit = hit;
                    hit.note = Some("an ad is playing and it has no Skip button. Leave this page instead of watching it.".into());
                    note_agent_drive(app, bot_id, &hit, None);
                    return Ok(hit);
                }
            }
        }
        if let Some(q) = wanted {
            if let Ok(hit) = drive_labeled_window(app, &label, "find", None, None, None, Some(q)) {
                note_agent_drive(app, bot_id, &hit, None);
                return Ok(hit);
            }
        }
        if std::time::Instant::now() >= deadline {
            let seen = app.get_webview(&label).and_then(|win| {
                let win = DriveSurface::Chrome(win);
                collect_once(&win, &label, started, None, deadline)
            });
            let where_now = match &seen {
                Some(hit) => format!(" — the page is \"{}\" at {}", hit.title, hit.url),
                None => String::new(),
            };
            let what = match (want_playing, wanted.is_some()) {
                (true, true) => "the video to play or that control to appear",
                (true, false) => "the video to start playing",
                _ => "that control to appear",
            };
            let flow = seen.as_ref().is_some_and(|hit| hit.url.contains("labs.google") && hit.url.contains("/flow"));
            let extra = if flow && want_playing {
                " Video generation keeps running on the page and can take several minutes, so wait again if a clip is rendering."
            } else {
                ""
            };
            return Err(err(format!("Stuck: timed out waiting for {what}{where_now}.{extra} {STILL_IN_CHAT}")));
        }
        thread::sleep(Duration::from_millis(120));
    }
}

fn shell_summary_value(
    shell: &ShellState,
    expanded_open: bool,
    main_open: bool,
    chrome_ready: bool,
    chrome_showing: bool,
) -> serde_json::Value {
    let window_open = expanded_open || main_open;
    let surface = if expanded_open {
        "expanded_window"
    } else if main_open {
        "chat_dock"
    } else {
        "closed"
    };
    serde_json::json!({
        "windowOpen": window_open,
        "expanded": expanded_open,
        "dockVisible": shell.embedded_host_visible,
        "chromeShowing": chrome_showing,
        "chromeReady": chrome_ready,
        "surface": surface,
        "app": shell.app,
        "tabs": shell.tabs,
        "activeTab": shell.active_tab,
        "chromeVisible": shell.chrome_visible,
        "downloads": shell.downloads,
    })
}

/// One-shot snapshot for the agent: which app is open, which Chrome tabs
/// exist, where the active page is.
pub fn shell_summary(app: &AppHandle, bot_id: &str) -> serde_json::Value {
    let shell = shell_state(bot_id);
    let expanded_open = mini_windows()
        .get(bot_id.trim())
        .is_some_and(|entry| app.get_window(&entry.window_label).is_some());
    let main_open = app.get_window("main").is_some();
    let chrome_ready = chrome_label(bot_id)
        .ok()
        .and_then(|label| app.get_webview(&label))
        .is_some();
    let chrome_showing = chrome_is_showing(app, bot_id);
    shell_summary_value(&shell, expanded_open, main_open, chrome_ready, chrome_showing)
}

/// The agent's `computer_shell` tool — drive the mini computer DESKTOP itself:
/// switch apps, manage Chrome tabs, browser history, or ask for status. This
/// is how the bot makes whole-computer decisions (run a terminal build, check
/// its files, come back to the browser) instead of living in one page.
pub fn shell_control(app: &AppHandle, state: &crate::AppState, bot_id: &str, args: &serde_json::Value) -> (String, serde_json::Value, String) {
    // Models fuse arguments ("open_app terminal") or put the target in app/url —
    // normalize every reasonable shape before matching.
    let mut action = args.get("action").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    let mut target_arg = args
        .get("app")
        .or_else(|| args.get("url"))
        .or_else(|| args.get("tab_id"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if let Some(space) = action.find(' ') {
        let (head, rest) = action.split_at(space);
        let rest = rest.trim();
        if matches!(head, "open_app" | "open_tab" | "focus_tab" | "close_tab") && !rest.is_empty() && target_arg.is_empty() {
            target_arg = rest.to_string();
            action = head.to_string();
        }
    }
    if action == "open_app" && target_arg.is_empty() {
        // "terminal" passed as the action itself
        if matches!(args.get("action").and_then(|v| v.as_str()).unwrap_or(""), "chrome" | "files" | "terminal" | "desktop") {
            target_arg = action.clone();
            action = "open_app".into();
        }
    }
    let action = action.as_str();
    let app_for_open = target_arg.as_str();
    let ensure_open = |app: &AppHandle| -> Result<()> {
        ensure_chrome(app, &state.home, bot_id, None).map(|_| ())
    };
    let summary = || shell_summary(app, bot_id);
    let result: Result<String> = (|| {
        match action {
            "status" | "list_tabs" => Ok(serde_json::to_string_pretty(&summary()).unwrap_or_default()),
            "open_app" => {
                let target = app_for_open;
                match target {
                    "chrome" | "browser" => {
                        let url_arg = args.get("url").and_then(|v| v.as_str()).unwrap_or("").trim();
                        if !url_arg.is_empty() {
                            let parsed = agent_url_allowed(url_arg)?;
                            let tab = open_chrome_tab(app, &state.home, bot_id.trim(), &bot_handle_of(app, bot_id), parsed, true)?;
                            return Ok(format!("Opened tab \"{}\" in the mini computer's Chrome.", tab.url));
                        }
                        ensure_open(app)?;
                        let active_url = {
                            let s = shell_state(bot_id);
                            if s.tabs.is_empty() {
                                return Err(err("chrome has no tabs yet — call computer_shell with action \"open_tab\" and a url"));
                            }
                            s.tabs.iter().find(|t| t.id == s.active_tab).or_else(|| s.tabs.first()).map(|t| t.url.clone()).unwrap_or_default()
                        };
                        update_shell_state(bot_id, |s| {
                            s.app = "chrome".into();
                            s.chrome_visible = true;
                        });
                        notify_dock_computer(app, bot_id, &bot_handle_of(app, bot_id), &active_url);
                        apply_chrome_visibility(app, bot_id);
                    }
                    "files" | "explorer" => {
                        ensure_open(app)?;
                        update_shell_state(bot_id, |s| {
                            s.app = "files".into();
                            s.chrome_visible = false;
                        });
                        apply_chrome_visibility(app, bot_id);
                    }
                    "terminal" | "shell" => {
                        ensure_open(app)?;
                        update_shell_state(bot_id, |s| {
                            s.app = "terminal".into();
                            s.chrome_visible = false;
                        });
                        apply_chrome_visibility(app, bot_id);
                    }
                    "desktop" | "home" => {
                        ensure_open(app)?;
                        update_shell_state(bot_id, |s| {
                            s.app = "desktop".into();
                            s.chrome_visible = false;
                        });
                        apply_chrome_visibility(app, bot_id);
                    }
                    other => return Err(err(format!("unknown app \"{other}\" — call computer_shell with action \"open_app\" and app \"terminal\" (or \"chrome\" / \"files\" / \"desktop\")"))),
                }
                sync_instance_summary(app, bot_id);
                broadcast_shell(app, bot_id, "shell");
                Ok(format!("Mini computer app switched to {target}."))
            }
            "open_tab" => {
                let raw = if target_arg.is_empty() { args.get("url").and_then(|v| v.as_str()).unwrap_or("").trim() } else { target_arg.as_str() };
                if raw.is_empty() {
                    return Err(err("open_tab needs a url"));
                }
                let target = agent_url_allowed(raw)?;
                let tab = open_chrome_tab(app, &state.home, bot_id.trim(), &bot_handle_of(app, bot_id), target, false)?;
                Ok(format!("Opened tab \"{}\" in the mini computer's Chrome.", tab.url))
            }
            "focus_tab" => {
                let id = if target_arg.is_empty() { args.get("tab_id").and_then(|v| v.as_str()).unwrap_or("").trim() } else { target_arg.as_str() };
                let target_url = update_shell_state(bot_id, |s| {
                    s.tabs.iter().find(|tab| tab.id == id).map(|tab| tab.url.clone())
                });
                let Some(target_url) = target_url else {
                    return Err(err(format!("no tab with id \"{id}\" — call list_tabs first")));
                };
                ensure_open(app)?;
                update_shell_state(bot_id, |s| {
                    s.active_tab = id.to_string();
                    s.app = "chrome".into();
                    s.chrome_visible = true;
                });
                ensure_chrome(app, &state.home, bot_id, Some(url::Url::parse(&target_url).map_err(|e| err(e.to_string()))?))?;
                notify_dock_computer(app, bot_id, &bot_handle_of(app, bot_id), &target_url);
                apply_chrome_visibility(app, bot_id);
                broadcast_shell(app, bot_id, "chrome");
                Ok(format!("Focused tab {id} → {target_url}"))
            }
            "close_tab" => {
                let id = if target_arg.is_empty() { args.get("tab_id").and_then(|v| v.as_str()).unwrap_or("").trim() } else { target_arg.as_str() };
                let closed = update_shell_state(bot_id, |s| {
                    let before = s.tabs.len();
                    s.tabs.retain(|tab| tab.id != id);
                    if s.tabs.len() != before {
                        if s.active_tab == id {
                            s.active_tab = s.tabs.last().map(|tab| tab.id.clone()).unwrap_or_default();
                        }
                        true
                    } else {
                        false
                    }
                });
                if !closed {
                    return Err(err(format!("no tab with id \"{id}\"")));
                }
                let shell = shell_state(bot_id);
                if let Some(active) = shell.tabs.iter().find(|tab| tab.id == shell.active_tab) {
                    ensure_chrome(app, &state.home, bot_id, Some(url::Url::parse(&active.url).map_err(|e| err(e.to_string()))?))?;
                } else {
                    stop_chrome_if_idle(app, bot_id);
                }
                broadcast_shell(app, bot_id, "shell");
                Ok(format!("Closed tab {id}. {} tab(s) remain.", shell_state(bot_id).tabs.len()))
            }
            "back" | "forward" | "reload" => {
                ensure_open(app)?;
                let label = ensure_chrome(app, &state.home, bot_id, None)?;
                let webview = app.get_webview(&label).ok_or_else(|| err("the mini computer browser vanished"))?;
                match action {
                    "back" => {
                        let _ = webview.eval("history.back()");
                    }
                    "forward" => {
                        let _ = webview.eval("history.forward()");
                    }
                    _ => {
                        let current = webview.url().ok();
                        if let Some(current) = current {
                            let _ = webview.navigate(current);
                        }
                    }
                }
                Ok(format!("Browser {} done.", action))
            }
            _other => Err(err("action must be one of: status, list_tabs, open_app, open_tab, focus_tab, close_tab, back, forward, reload")),
        }
    })();
    match result {
        Ok(text) => ("message".into(), summary(), text),
        Err(error) => ("message".into(), summary(), error.0),
    }
}

// ---------------------------------------------------------------------------
// Pillar 2 — native OS UIAutomation driver
// ---------------------------------------------------------------------------

const INTERACTIVE_TYPES: [&str; 8] = ["Button", "Edit", "ComboBox", "CheckBox", "MenuItem", "TabItem", "Hyperlink", "RadioButton"];
const MAX_UIA_NODES: usize = 45;

#[tauri::command]
pub async fn inspect_native_os_uia_tree(window_title_filter: String) -> Result<Vec<UIAControlNode>> {
    tauri::async_runtime::spawn_blocking(move || inspect_and_cache(&window_title_filter))
        .await.map_err(|error| err(error.to_string()))?
}

/// Shared walk-and-cache used by the Tauri command and by Code Mode.
pub fn inspect_and_cache(window_title_filter: &str) -> Result<Vec<UIAControlNode>> {
    load_desktop_nodes(window_title_filter).map(|(_, nodes)| nodes)
}

pub fn last_desktop_window() -> String {
    som_marks().window.title.clone()
}

fn load_desktop_nodes(window_title_filter: &str) -> Result<(DesktopWindow, Vec<UIAControlNode>)> {
    match inspect_uia_nodes(window_title_filter) {
        Ok((window, mut nodes)) => {
            som_marks().replace(window.clone(), &mut nodes)?;
            Ok((window, nodes))
        }
        Err(error) => {
            som_marks().replace(DesktopWindow::default(), &mut [])?;
            Err(error)
        }
    }
}

fn inspect_uia_nodes(window_title_filter: &str) -> Result<(DesktopWindow, Vec<UIAControlNode>)> {
    #[cfg(windows)]
    {
        let (window, nodes) = uia_walk(window_title_filter.trim()).map_err(err)?;
        if nodes.is_empty() {
            return Err(err(format!("no buttons or text fields in '{}'", window.title)));
        }
        Ok((window, nodes))
    }
    #[cfg(not(windows))]
    {
        let _ = window_title_filter;
        Err(err("desktop inspect needs Windows — there is no live accessibility tree here"))
    }
}

#[cfg(windows)]
fn uia_walk(window_title_filter: &str) -> std::result::Result<(DesktopWindow, Vec<UIAControlNode>), String> {
    use uiautomation::controls::ControlType;
    use uiautomation::patterns::{UIInvokePattern, UIValuePattern};
    use uiautomation::UIAutomation;

    let automation = UIAutomation::new().map_err(|e| e.to_string())?;
    let walker = automation.get_control_view_walker().map_err(|e| e.to_string())?;
    let window = if window_title_filter.is_empty() {
        let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
        automation.element_from_handle((foreground.0 as isize).into()).map_err(|_| "no window is in front — name the window to inspect".to_string())?
    } else {
        let root = automation.get_root_element().map_err(|e| e.to_string())?;
        matching_top_window(&walker, &root, window_title_filter)
            .ok_or_else(|| format!("no window matching '{window_title_filter}'"))?
    };
    let handle = window.get_native_window_handle().map_err(|e| e.to_string())?;
    let hwnd: isize = handle.into();
    let mut process_id = 0;
    if unsafe { windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId(native_hwnd(hwnd), Some(&mut process_id)) } == 0 {
        return Err("the inspected window is no longer available".into());
    }
    let target = DesktopWindow { title: window.get_name().unwrap_or_default(), hwnd, process_id };
    // Depth-limited BFS from that top-level window. The window itself is not a control.
    let mut frontier = vec![window];

    let mut nodes: Vec<UIAControlNode> = Vec::new();
    let mut depth = 0usize;
    'walk: while depth < 6 {
        let mut next_frontier: Vec<uiautomation::UIElement> = Vec::new();
        for element in &frontier {
            let mut child = match walker.get_first_child(element) {
                Ok(child) => child,
                Err(_) => continue,
            };
            loop {
                let control_type = child.get_control_type().unwrap_or(ControlType::Custom);
                let type_name = format!("{control_type:?}");
                if INTERACTIVE_TYPES.contains(&type_name.as_str()) && nodes.len() < MAX_UIA_NODES {
                    let name = child.get_name().unwrap_or_default();
                    if let Some(runtime_id) = child.get_runtime_id().ok().filter(|id| !id.is_empty() && !name.trim().is_empty()) {
                        let rect = child.get_bounding_rectangle().ok();
                        let (x, y, w, h) = rect
                            .map(|r| {
                                let left = r.get_left() as i32;
                                let top = r.get_top() as i32;
                                (left, top, (r.get_right() as i32).saturating_sub(left).max(0), (r.get_bottom() as i32).saturating_sub(top).max(0))
                            })
                            .unwrap_or_default();
                        let supports_invoke = child.get_pattern::<UIInvokePattern>().is_ok();
                        let supports_value = child.get_pattern::<UIValuePattern>().is_ok();
                        nodes.push(UIAControlNode {
                            mark_id: 0,
                            control_type: type_name,
                            name: clip80(&name),
                            automation_id: child.get_automation_id().unwrap_or_default(),
                            class_name: child.get_classname().unwrap_or_default(),
                            bounds: [x, y, w, h],
                            center_xy: [x.saturating_add(w / 2), y.saturating_add(h / 2)],
                            supports_background_invoke: supports_invoke,
                            supports_background_value: supports_value,
                            origin: "uia".into(),
                            runtime_id,
                        });
                    }
                }
                if nodes.len() >= MAX_UIA_NODES {
                    break 'walk;
                }
                if next_frontier.len() < 200 {
                    next_frontier.push(child.clone());
                }
                match walker.get_next_sibling(&child) {
                    Ok(next) => child = next,
                    Err(_) => break,
                }
            }
            if nodes.len() >= MAX_UIA_NODES {
                break 'walk;
            }
        }
        if next_frontier.is_empty() {
            break;
        }
        frontier = next_frontier;
        depth += 1;
    }
    Ok((target, nodes))
}

/// Deterministic offline set for unit tests. Live inspect and clicks on a
/// non-Windows host return an error instead of this set, so an agent is not
/// told a click worked when nothing happened.
fn fallback_nodes() -> Vec<UIAControlNode> {
    vec![
        UIAControlNode {
            mark_id: 1,
            control_type: "Button".into(),
            name: "Run Build Task".into(),
            automation_id: "workbench.action.tasks.build".into(),
            class_name: "monaco-button".into(),
            bounds: [84, 112, 132, 32],
            center_xy: [150, 128],
            supports_background_invoke: true,
            supports_background_value: false,
            origin: "simulated".into(),
            #[cfg(windows)]
            runtime_id: Vec::new(),
        },
        UIAControlNode {
            mark_id: 2,
            control_type: "Edit".into(),
            name: "Search or Command Input".into(),
            automation_id: "quickInputBox".into(),
            class_name: "input".into(),
            bounds: [260, 48, 420, 34],
            center_xy: [470, 65],
            supports_background_invoke: false,
            supports_background_value: true,
            origin: "simulated".into(),
            #[cfg(windows)]
            runtime_id: Vec::new(),
        },
        UIAControlNode {
            mark_id: 3,
            control_type: "CanvasRegion".into(),
            name: "Unlabelled Chart / WebGL Export Button".into(),
            automation_id: "som_contour_region_3".into(),
            class_name: "canvas-widget".into(),
            bounds: [610, 210, 96, 36],
            center_xy: [658, 228],
            supports_background_invoke: false,
            supports_background_value: false,
            origin: "simulated".into(),
            #[cfg(windows)]
            runtime_id: Vec::new(),
        },
    ]
}

// ---------------------------------------------------------------------------
// Mark execution — background UIA patterns first, WM click fallback second.
// ---------------------------------------------------------------------------

#[tauri::command]
pub async fn execute_som_or_uia_action(mark_id: u32, action: String, text_payload: Option<String>) -> Result<String> {
    tauri::async_runtime::spawn_blocking(move || execute_mark(mark_id, &action, text_payload.as_deref()))
        .await.map_err(|error| err(error.to_string()))?
}

/// Code Mode entry point (sync — runs on a blocking worker thread).
pub fn som_click_sync(mark_id: u32) -> std::result::Result<String, String> {
    execute_mark(mark_id, "invoke_click", None).map_err(|e| e.0)
}

/// Code Mode entry point (sync).
pub fn som_type_sync(mark_id: u32, text: &str) -> std::result::Result<String, String> {
    execute_mark(mark_id, "set_value", Some(text)).map_err(|e| e.0)
}

fn execute_mark(mark_id: u32, action: &str, text_payload: Option<&str>) -> Result<String> {
    if EMERGENCY_HALT.load(Ordering::Relaxed) {
        return Err(err("emergency halt is engaged — resume the computer drivers first"));
    }
    if !matches!(action, "invoke_click" | "set_value") {
        return Err(err("desktop action must be invoke_click or set_value"));
    }
    if action == "set_value" && text_payload.unwrap_or("").is_empty() {
        return Err(err("type needs the text to write"));
    }
    let (window, node) = {
        let marks = som_marks();
        let node = marks.nodes.iter().find(|node| node.mark_id == mark_id).cloned()
            .ok_or_else(|| err(format!("mark #{mark_id} is no longer available — inspect the window for fresh marks")))?;
        (marks.window.clone(), node)
    };

    #[cfg(windows)]
    return drive_uia_control(&window, &node, action, text_payload.unwrap_or_default());
    #[cfg(not(windows))]
    {
        let _ = (window, node, action, text_payload);
        Err(err("desktop clicks need Windows — this host has no live accessibility tree, so nothing was clicked"))
    }
}

#[cfg(windows)]
fn drive_uia_control(window: &DesktopWindow, node: &UIAControlNode, action: &str, text: &str) -> Result<String> {
    use uiautomation::patterns::{UIInvokePattern, UIValuePattern};
    use uiautomation::UIAutomation;
    use windows::Win32::UI::WindowsAndMessaging::IsChild;

    let started = std::time::Instant::now();
    let stale = || err(format!("mark #{} ({}) changed — inspect the window for fresh marks", node.mark_id, node.name));
    let hwnd = window.live_hwnd().ok_or_else(stale)?;
    let automation = UIAutomation::new().map_err(|error| err(error.to_string()))?;
    let root = automation.element_from_handle(window.hwnd.into()).map_err(|_| stale())?;
    let walker = automation.get_control_view_walker().map_err(|error| err(error.to_string()))?;

    let mut stack = vec![root];
    let mut visited = 0usize;
    while let Some(element) = stack.pop() {
        visited += 1;
        if visited > 400 {
            break;
        }
        if element.get_runtime_id().is_ok_and(|id| id == node.runtime_id) {
            if !names_match(&node.name, &element.get_name().unwrap_or_default())
                || element.get_automation_id().unwrap_or_default() != node.automation_id
                || !element.is_enabled().unwrap_or(false)
            {
                return Err(stale());
            }
            if halt_engaged() {
                return Err(err("emergency halt is engaged — resume the computer drivers first"));
            }
            let ms = started.elapsed().as_millis();
            if action == "set_value" {
                let failed = || err(format!("mark #{} ({}) did not confirm the text", node.mark_id, node.name));
                let pattern = element.get_pattern::<UIValuePattern>().map_err(|_| failed())?;
                pattern.set_value(text).map_err(|_| failed())?;
                if !pattern.get_value().is_ok_and(|actual| uia_value_matches(&actual, text)) {
                    return Err(failed());
                }
                return Ok(format!("✓ [OS UIAutomation ValuePattern] verified text on #{} {} in {ms}ms.", node.mark_id, node.name));
            }
            if let Ok(pattern) = element.get_pattern::<UIInvokePattern>() {
                pattern.invoke().map_err(|error| err(format!("Couldn't confirm the click on #{} ({}): {error}", node.mark_id, node.name)))?;
                return Ok(format!("✓ [OS UIAutomation InvokePattern] triggered #{} {} in {ms}ms.", node.mark_id, node.name));
            }
            if element.is_offscreen().unwrap_or(true) {
                return Err(stale());
            }
            let rect = element.get_bounding_rectangle().map_err(|_| stale())?;
            if rect.get_left() >= rect.get_right() || rect.get_top() >= rect.get_bottom() {
                return Err(stale());
            }
            let center = [
                ((i64::from(rect.get_left()) + i64::from(rect.get_right())) >> 1) as i32,
                ((i64::from(rect.get_top()) + i64::from(rect.get_bottom())) >> 1) as i32,
            ];
            let target = element.get_native_window_handle().ok().map(|handle| native_hwnd(handle.into()))
                .filter(|child| unsafe { IsChild(hwnd, *child) }.as_bool()).unwrap_or(hwnd);
            return try_posted_click(target, node, center, &started).ok_or_else(stale);
        }
        if let Ok(child) = walker.get_first_child(&element) {
            let mut current = child;
            loop {
                stack.push(current.clone());
                match walker.get_next_sibling(&current) {
                    Ok(next) => current = next,
                    Err(_) => break,
                }
            }
        }
    }
    Err(stale())
}

#[cfg(windows)]
fn try_posted_click(hwnd: windows::Win32::Foundation::HWND, node: &UIAControlNode, center: [i32; 2], started: &std::time::Instant) -> Option<String> {
    use windows::Win32::Foundation::{LPARAM, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, PostMessageW, WM_LBUTTONDOWN, WM_LBUTTONUP};

    let mut point = windows::Win32::Foundation::POINT { x: center[0], y: center[1] };
    unsafe {
        if !ScreenToClient(hwnd, &mut point).as_bool() {
            return None;
        }
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client).ok()?;
        if !(client.left..client.right).contains(&point.x) || !(client.top..client.bottom).contains(&point.y) || halt_engaged() {
            return None;
        }
        let x = i16::try_from(point.x).ok()? as u16;
        let y = i16::try_from(point.y).ok()? as u16;
        let lparam = LPARAM(((u32::from(y) << 16) | u32::from(x)) as isize);
        // MK_LBUTTON is 0x0001; posting straight to the window leaves the
        // physical cursor exactly where the human left it.
        if PostMessageW(Some(hwnd), WM_LBUTTONDOWN, WPARAM(1usize), lparam).is_err() {
            return None;
        }
        if PostMessageW(Some(hwnd), WM_LBUTTONUP, WPARAM(0usize), lparam).is_err() {
            return None;
        }
    }
    let ms = started.elapsed().as_millis();
    Some(format!(
        "✓ [SoM posted click] Mark #{} ({}) delivered WM_LBUTTONDOWN/UP at client ({}, {}) in {ms}ms — cursor never moved.",
        node.mark_id, node.name, point.x, point.y
    ))
}

// ---------------------------------------------------------------------------
// Pillar 3 — Set-of-Marks annotated snapshot
// ---------------------------------------------------------------------------

const SOM_WIDTH: u32 = 960;
const SOM_HEIGHT: u32 = 540;

#[tauri::command]
pub async fn generate_som_annotated_snapshot(window_title: String) -> Result<SoMAnnotatedSnapshot> {
    tauri::async_runtime::spawn_blocking(move || capture_desktop_marks(&window_title))
        .await.map_err(|error| err(error.to_string()))?
}

fn capture_desktop_marks(window_title: &str) -> Result<SoMAnnotatedSnapshot> {
    let started = std::time::Instant::now();
    let (window, nodes) = load_desktop_nodes(window_title)?;

    #[cfg(windows)]
    {
        if let Some((hwnd, captured)) = window.live_hwnd().and_then(|hwnd| capture_window_buffer(hwnd).map(|image| (hwnd, image))) {
            let mut canvas = image::imageops::resize(&captured, SOM_WIDTH, SOM_HEIGHT, image::imageops::FilterType::Triangle);
            for node in &nodes {
                let [x, y, w, h] = node.bounds;
                let mut point = windows::Win32::Foundation::POINT { x, y };
                if !unsafe { windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut point) }.as_bool() {
                    continue;
                }
                if let Some([sx, sy, sw, sh]) = snapshot_rect([point.x, point.y, w, h], captured.dimensions()) {
                    draw_mark(&mut canvas, sx as i32, sy as i32, sw, sh, node.mark_id, mark_is_background_capable(node));
                }
            }
            return Ok(finish_snapshot(canvas, &window.title, format!("printwindow:{}", window.title), started, nodes));
        }
    }

    let mut canvas = image::RgbaImage::from_pixel(SOM_WIDTH, SOM_HEIGHT, image::Rgba([248, 250, 252, 255]));
    for node in &nodes {
        let [x, y, w, h] = node.bounds;
        let cx = x.clamp(4, 900);
        let cy = y.clamp(24, 490);
        let cw = (w as u32).clamp(24, (SOM_WIDTH - 10).saturating_sub(cx as u32)).max(24);
        let ch = (h as u32).clamp(20, (SOM_HEIGHT - 10).saturating_sub(cy as u32)).max(20);
        draw_mark(&mut canvas, cx, cy, cw, ch, node.mark_id, mark_is_background_capable(node));
    }
    Ok(finish_snapshot(canvas, &window.title, "simulated_canvas".into(), started, nodes))
}

#[cfg(any(windows, test))]
fn snapshot_rect([x, y, w, h]: [i32; 4], (width, height): (u32, u32)) -> Option<[u32; 4]> {
    let scale = |start: i32, span: i32, source: u32, dest: u32| {
        let lo = start.clamp(0, source as i32) as u32;
        let hi = start.saturating_add(span).clamp(0, source as i32) as u32;
        (lo < hi).then(|| {
            let origin = lo * dest / source;
            (origin, (hi * dest / source).saturating_sub(origin).max(1))
        })
    };
    let (x, w) = scale(x, w, width, SOM_WIDTH)?;
    let (y, h) = scale(y, h, height, SOM_HEIGHT)?;
    Some([x, y, w, h])
}

fn mark_is_background_capable(node: &UIAControlNode) -> bool {
    node.supports_background_invoke || node.supports_background_value
}

fn finish_snapshot(
    canvas: image::RgbaImage,
    window_title: &str,
    capture_source: String,
    started: std::time::Instant,
    nodes: Vec<UIAControlNode>,
) -> SoMAnnotatedSnapshot {
    let mut png: Vec<u8> = Vec::new();
    canvas
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("encoding an in-memory PNG cannot fail");
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &png);
    SoMAnnotatedSnapshot {
        window_title: window_title.to_string(),
        capture_source,
        capture_ms: started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32,
        total_marks: nodes.len(),
        annotated_image_base64: format!("data:image/png;base64,{b64}"),
        mark_registry: nodes,
    }
}

const EMERALD: image::Rgba<u8> = image::Rgba([16, 185, 129, 255]);
const AMBER: image::Rgba<u8> = image::Rgba([245, 158, 11, 255]);
const INK: image::Rgba<u8> = image::Rgba([17, 17, 17, 255]);
const PAPER: image::Rgba<u8> = image::Rgba([255, 255, 255, 255]);

/// Draws the bounding box plus the solid `#111111` badge with the mark number
/// in a 3x5 bitmap digit font — no font files, fully deterministic.
fn draw_mark(canvas: &mut image::RgbaImage, x: i32, y: i32, w: u32, h: u32, mark_id: u32, background_capable: bool) {
    use imageproc::drawing::{draw_filled_rect_mut, draw_hollow_rect_mut};
    use imageproc::rect::Rect;

    let box_color = if background_capable { EMERALD } else { AMBER };
    let width = w.min(canvas.width().saturating_sub(x.max(0) as u32));
    let height = h.min(canvas.height().saturating_sub(y.max(0) as u32));
    if width == 0 || height == 0 {
        return;
    }
    draw_hollow_rect_mut(canvas, Rect::at(x, y).of_size(width, height), box_color);

    let digits = format!("#{mark_id}");
    let glyph_w = 4i32; // 3px glyph + 1px spacing
    let badge_w = digits.len() as i32 * glyph_w + 4;
    let badge_h = 9;
    let badge_x = x.min((canvas.width() as i32 - badge_w).max(0));
    let badge_y = (y - badge_h).max(0);
    draw_filled_rect_mut(
        canvas,
        Rect::at(badge_x, badge_y).of_size(badge_w.max(10) as u32, badge_h as u32),
        INK,
    );
    let mut pen_x = badge_x + 2;
    for ch in digits.chars() {
        if let Some(glyph) = glyph_pixels(ch) {
            for (gx, gy) in glyph {
                let px = pen_x + gx;
                let py = badge_y + 2 + gy;
                if px >= 0 && py >= 0 && (px as u32) < canvas.width() && (py as u32) < canvas.height() {
                    canvas.put_pixel(px as u32, py as u32, PAPER);
                }
            }
        }
        pen_x += glyph_w;
    }
}

/// 3x5 glyphs as (x, y) pixel offsets, drawn top-down.
fn glyph_pixels(ch: char) -> Option<Vec<(i32, i32)>> {
    const D0: &[(i32, i32)] = &[(0,0),(1,0),(2,0),(0,1),(2,1),(0,2),(2,2),(0,3),(2,3),(0,4),(1,4),(2,4)];
    const D1: &[(i32, i32)] = &[(1,0),(1,1),(1,2),(1,3),(1,4)];
    const D2: &[(i32, i32)] = &[(0,0),(1,0),(2,0),(2,1),(0,2),(1,2),(2,2),(0,3),(0,4),(1,4),(2,4)];
    const D3: &[(i32, i32)] = &[(0,0),(1,0),(2,0),(2,1),(0,2),(1,2),(2,2),(2,3),(0,4),(1,4),(2,4)];
    const D4: &[(i32, i32)] = &[(0,0),(2,0),(0,1),(2,1),(0,2),(1,2),(2,2),(2,3),(2,4)];
    const D5: &[(i32, i32)] = &[(0,0),(1,0),(2,0),(0,1),(0,2),(1,2),(2,2),(2,3),(0,4),(1,4),(2,4)];
    const D6: &[(i32, i32)] = &[(0,0),(1,0),(2,0),(0,1),(0,2),(1,2),(2,2),(0,3),(2,3),(0,4),(1,4),(2,4)];
    const D7: &[(i32, i32)] = &[(0,0),(1,0),(2,0),(2,1),(2,2),(2,3),(2,4)];
    const D8: &[(i32, i32)] = &[(0,0),(1,0),(2,0),(0,1),(2,1),(0,2),(1,2),(2,2),(0,3),(2,3),(0,4),(1,4),(2,4)];
    const D9: &[(i32, i32)] = &[(0,0),(1,0),(2,0),(0,1),(2,1),(0,2),(1,2),(2,2),(2,3),(0,4),(1,4),(2,4)];
    const HASH: &[(i32, i32)] = &[(1,0),(1,1),(1,2),(1,3),(1,4),(0,1),(2,1),(0,3),(2,3)];
    match ch {
        '#' => Some(HASH.to_vec()),
        '0' => Some(D0.to_vec()),
        '1' => Some(D1.to_vec()),
        '2' => Some(D2.to_vec()),
        '3' => Some(D3.to_vec()),
        '4' => Some(D4.to_vec()),
        '5' => Some(D5.to_vec()),
        '6' => Some(D6.to_vec()),
        '7' => Some(D7.to_vec()),
        '8' => Some(D8.to_vec()),
        '9' => Some(D9.to_vec()),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Emergency halt — flips a process-wide gate every driver checks.
// ---------------------------------------------------------------------------

pub fn halt_sentence(engaged: bool) -> &'static str {
    if engaged {
        "🛑 EMERGENCY HALT ENGAGED. All bot computer drivers are paused (<10ms)."
    } else {
        "▶ Resumed autonomous bot computer drivers."
    }
}

/// Sets the gate. A phone `/halt` must not toggle, or the second tap would resume.
pub fn set_emergency_halt(engaged: bool) {
    EMERGENCY_HALT.store(engaged, Ordering::SeqCst);
}

#[tauri::command]
pub fn trigger_emergency_computer_halt(app: AppHandle) -> Result<String> {
    let previous = EMERGENCY_HALT.fetch_xor(true, Ordering::SeqCst);
    let engaged = !previous;
    let message = halt_sentence(engaged);
    let _ = app.emit("ronic://computer-halt", serde_json::json!({ "engaged": engaged, "message": message }));
    Ok(message.to_string())
}

#[tauri::command]
pub fn computer_halt_status() -> bool {
    EMERGENCY_HALT.load(Ordering::Relaxed)
}

/// Plain sync accessor for Code Mode.
pub fn halt_engaged() -> bool {
    EMERGENCY_HALT.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Windows helpers
// ---------------------------------------------------------------------------

/// shortcut: equal matches keep tree order, upgrade when the walker exposes z-order.
#[cfg(windows)]
fn matching_top_window(
    walker: &uiautomation::UITreeWalker,
    root: &uiautomation::UIElement,
    needle: &str,
) -> Option<uiautomation::UIElement> {
    let needle = fold_name(needle);
    if needle.is_empty() {
        return None;
    }
    let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as isize;
    let mut cursor = walker.get_first_child(root).ok()?;
    let mut best = None;
    let mut best_score = 0;
    loop {
        let name = fold_name(&cursor.get_name().unwrap_or_default());
        let class = cursor.get_classname().unwrap_or_default().to_lowercase();
        if name.contains(&needle) || class.contains(&needle) {
            let front = cursor.get_native_window_handle().is_ok_and(|handle| Into::<isize>::into(handle) == foreground);
            let score = 1 + 2 * i32::from(name == needle) + i32::from(front);
            if score > best_score {
                best = Some(cursor.clone());
                best_score = score;
            }
        }
        match walker.get_next_sibling(&cursor) {
            Ok(next) => cursor = next,
            Err(_) => break,
        }
    }
    best
}

#[cfg(windows)]
fn native_hwnd(raw: isize) -> windows::Win32::Foundation::HWND {
    windows::Win32::Foundation::HWND(raw as *mut _)
}

/// Captures the inspected window's client buffer via PrintWindow at native resolution.
#[cfg(windows)]
fn capture_window_buffer(hwnd: windows::Win32::Foundation::HWND) -> Option<image::RgbaImage> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{
        CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetWindowDC, ReleaseDC, SelectObject,
        BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS,
    };
    use windows::Win32::Storage::Xps::PrintWindow;
    use windows::Win32::UI::WindowsAndMessaging::GetClientRect;

    let mut rect = RECT::default();
    unsafe {
        GetClientRect(hwnd, &mut rect).ok()?;
    }
    let width = (rect.right - rect.left).max(1) as u32;
    let height = (rect.bottom - rect.top).max(1) as u32;
    if width > 4000 || height > 4000 {
        return None;
    }

    unsafe {
        let window_dc = GetWindowDC(Some(hwnd));
        if window_dc.is_invalid() {
            return None;
        }
        let memory_dc = CreateCompatibleDC(Some(window_dc));
        if memory_dc.is_invalid() {
            let _ = ReleaseDC(Some(hwnd), window_dc);
            return None;
        }
        let bitmap = CreateCompatibleBitmap(window_dc, width as i32, height as i32);
        if bitmap.is_invalid() {
            let _ = DeleteDC(memory_dc);
            let _ = ReleaseDC(Some(hwnd), window_dc);
            return None;
        }
        let old = SelectObject(memory_dc, bitmap.into());

        let mut info = BITMAPINFO::default();
        info.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
        info.bmiHeader.biWidth = width as i32;
        info.bmiHeader.biHeight = -(height as i32); // top-down rows
        info.bmiHeader.biPlanes = 1;
        info.bmiHeader.biBitCount = 32;
        info.bmiHeader.biCompression = windows::Win32::Graphics::Gdi::BI_RGB.0;

        let mut buffer = vec![0u8; (width * height * 4) as usize];

        // PW_CLIENTONLY | PW_RENDERFULLCONTENT: render the live client content
        // (DWM-composited, works for hardware-accelerated windows) into our bitmap.
        let rendered = PrintWindow(hwnd, memory_dc, windows::Win32::Storage::Xps::PRINT_WINDOW_FLAGS(3));
        SelectObject(memory_dc, old);
        let copied = GetDIBits(
            window_dc,
            bitmap,
            0,
            height,
            Some(buffer.as_mut_ptr() as *mut std::ffi::c_void),
            &mut info,
            DIB_RGB_COLORS,
        );

        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory_dc);
        let _ = ReleaseDC(Some(hwnd), window_dc);

        if copied != height as i32 || !rendered.as_bool() {
            return None;
        }
        // GDI hands back BGRA; flip into RGBA.
        for px in buffer.chunks_exact_mut(4) {
            px.swap(0, 2);
            px[3] = 255;
        }
        image::RgbaImage::from_raw(width, height, buffer)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_page_is_not_a_second_copy_and_silence_blocks_play() {
        assert!(pages_share_document(
            "https://www.youtube.com/watch?v=abc",
            "https://www.youtube.com/watch?v=abc&t=12"
        ));
        assert!(!pages_share_document("https://www.youtube.com/watch?v=abc", "https://example.com/watch"));
        assert!(!pages_share_document("about:blank", "https://www.youtube.com/watch?v=abc"));
        assert!(!pages_share_document("", "https://www.youtube.com/watch?v=abc"));
        assert!(QUIET_MEDIA_JS.contains("el.pause()"));
        assert!(QUIET_MEDIA_JS.contains("pictureInPictureElement"));
        assert!(QUIET_MEDIA_JS.contains("if (window.__ronicQuiet)"));
        assert!(QUIET_MEDIA_JS.contains("__ronicWasPlaying"));
        assert!(RELEASE_MEDIA_JS.contains("clearInterval(window.__ronicQuiet)"));
        assert!(RELEASE_MEDIA_JS.contains("el.__ronicWasPlaying === true"));
        assert!(RELEASE_MEDIA_JS.contains("el.play()"));
    }

    #[test]
    fn windows_text_must_be_retained_and_halt_is_real() {
        assert!(uia_value_matches("line 1\r\nline 2", "line 1\nline 2"));
        assert!(!uia_value_matches("truncated", "the full prompt"));
        assert!(BOT_MINI_WINDOW_HUD_SCRIPT.contains("ronic-halt:engage"));
        assert!(mini_submit_js(2).contains("__ronicTypeTarget(list, 2)"));
        assert!(!mini_submit_js(2).contains("var list = document.querySelectorAll"));
    }

    #[test]
    fn fallback_registry_roundtrips_through_marks() {
        let nodes = fallback_nodes();
        assert_eq!(nodes.len(), 3);
        let mut map = HashMap::new();
        for node in &nodes {
            map.insert(node.mark_id, node.clone());
        }
        assert_eq!(map.get(&2).unwrap().control_type, "Edit");
        assert!(mark_is_background_capable(&nodes[0]));
        assert!(!mark_is_background_capable(&nodes[2]));
    }

    fn sample(id: u32, name: &str, origin: &str) -> UIAControlNode {
        UIAControlNode {
            mark_id: id,
            control_type: "Button".into(),
            name: name.into(),
            automation_id: String::new(),
            class_name: String::new(),
            bounds: [0, 0, 10, 10],
            center_xy: [5, 5],
            supports_background_invoke: true,
            supports_background_value: false,
            origin: origin.into(),
            #[cfg(windows)]
            runtime_id: Vec::new(),
        }
    }

    #[test]
    fn desktop_refresh_does_not_reassign_an_old_mark() {
        let mut marks = DesktopMarks::default();
        let mut first = [sample(0, "Save", "uia")];
        marks.replace(DesktopWindow::default(), &mut first).unwrap();
        marks.replace(DesktopWindow::default(), &mut []).unwrap();
        let mut second = [sample(0, "Delete", "uia")];
        marks.replace(DesktopWindow { title: "Other window".into(), ..Default::default() }, &mut second).unwrap();
        assert_eq!((first[0].mark_id, second[0].mark_id), (1, 2));
        assert_eq!(marks.window.title, "Other window");
        assert!(marks.nodes.iter().all(|node| node.mark_id != first[0].mark_id));
        assert!(execute_mark(1, "invalid", None).unwrap_err().0.contains("invoke_click or set_value"));
    }

    #[test]
    fn snapshot_clips_edge_controls_and_omits_offscreen_rects() {
        let size = (960, 540);
        assert_eq!(snapshot_rect([955, 537, 10, 12], size), Some([955, 537, 5, 3]));
        assert_eq!(snapshot_rect([-20, 10, 25, 15], size), Some([0, 10, 5, 15]));
        assert_eq!(snapshot_rect([960, 10, 10, 10], size), None);
        assert_eq!(snapshot_rect([10, -50, 10, 15], size), None);
    }

    #[test]
    fn pick_mark_prefers_the_live_exact_name_and_refuses_ties() {
        let nodes = vec![
            sample(1, "Run Build Task", "simulated"),
            sample(2, "Save", "uia"),
            sample(3, "Save as", "uia"),
            sample(4, "Open file", "uia"),
        ];
        assert_eq!(pick_mark(&nodes, "Save").unwrap(), 2);
        assert_eq!(pick_mark(&nodes, "file").unwrap(), 4);
        assert_eq!(pick_mark(&nodes, "open").unwrap(), 4);
        assert!(pick_mark(&nodes, "Run Build Task").unwrap_err().contains("no desktop control"));
        let tied = vec![sample(1, "Close tab", "uia"), sample(2, "Close window", "uia")];
        let err = pick_mark(&tied, "Close").unwrap_err();
        assert!(err.contains("more than one"), "{err}");
        assert!(names_match("Save", "save"));
        assert!(names_match("Save   file", "save file"));
        assert!(!names_match("Save", "Save as"));
        let clipped = "a".repeat(80);
        assert!(names_match(&clipped, &format!("{clipped} and more")));
        assert_eq!(resolve_desktop_mark(&serde_json::json!({"mark_id": "4"})).unwrap(), 4);
        assert_eq!(resolve_desktop_mark(&serde_json::json!({"id": 7})).unwrap(), 7);
        assert!(resolve_desktop_mark(&serde_json::json!({"mark_id": 0})).is_err());
        assert!(resolve_desktop_mark(&serde_json::json!({})).unwrap_err().contains("mark id"));
    }

    #[test]
    fn dead_mini_windows_are_pruned_from_the_registry() {
        let instance = |bot: &str| BotMiniWindowInstance {
            bot_id: bot.into(),
            bot_handle: format!("@{bot}"),
            window_label: mini_label(bot).unwrap(),
            current_url_or_app: String::new(),
            mode: "pip_isolated".into(),
            virtual_cursor_xy: [0, 0],
            active_driver: "Synthetic DOM (<15ms)".into(),
            status: "running_isolated".into(),
        };
        let mut map = HashMap::new();
        map.insert("alive".into(), instance("alive"));
        map.insert("dead".into(), instance("dead"));
        map.insert("spawning".into(), instance("spawning"));
        // A mid-spawn bot has a pre-inserted entry and no window yet: mini_shell_boot
        // reads the handle from that entry, so the prune must not eat it.
        spawning_windows().insert("spawning".into());
        prune_dead_windows(&mut map, |label| label == mini_label("alive").unwrap());
        spawning_windows().remove("spawning");
        assert_eq!(map.len(), 2);
        assert!(map.contains_key("alive"));
        assert!(map.contains_key("spawning"));
        prune_dead_windows(&mut map, |_| true);
        assert_eq!(map.len(), 2, "the spawned guard alone must not retain entries");
    }

    #[test]
    fn labels_reject_path_components() {
        assert_eq!(mini_label("dots").unwrap(), "ronic_mini_comp_dots");
        assert!(mini_label("../evil").is_err());
        assert!(mini_label("bot/evil").is_err());
        assert!(squad_label("grok-bot").unwrap().starts_with("ronic_squad_comp_"));
        assert!(mini_browser_dir(std::path::Path::new("/tmp"), "dots").is_ok());
        assert!(mini_browser_dir(std::path::Path::new("/tmp"), "..").is_err());
    }

    #[test]
    fn glyphs_cover_all_ten_digits_and_hash() {
        for ch in "0123456789#".chars() {
            let glyph = glyph_pixels(ch).unwrap_or_else(|| panic!("missing glyph {ch}"));
            assert!(!glyph.is_empty());
            for (x, y) in glyph {
                assert!((0..3).contains(&x));
                assert!((0..5).contains(&y));
            }
        }
        assert!(glyph_pixels('z').is_none());
    }

    #[test]
    fn badges_render_on_canvas_without_panicking() {
        let mut canvas = image::RgbaImage::from_pixel(SOM_WIDTH, SOM_HEIGHT, image::Rgba([255, 255, 255, 255]));
        draw_mark(&mut canvas, 10, 40, 120, 40, 7, true);
        draw_mark(&mut canvas, 400, 300, 90, 30, 12, false);
        // Badge ink is present somewhere near the box origin.
        let pixel = canvas.get_pixel(11, 33);
        assert_eq!(*pixel, INK);
    }

    #[test]
    fn driver_scripts_embed_control_ids_and_payload() {
        let click = mini_click_js(3);
        assert!(click.contains("control.i === 3"));
        let typed = mini_type_js(5, "ronic-release");
        assert!(typed.contains("__ronicTypeTarget(list, 5)"));
        assert!(typed.contains("ronic-release"));
        let collect = mini_collect_js();
        assert!(collect.contains("[role=button]"));
        // The smart layer: visibility filter, scoring, scroll-into-view.
        let smart = mini_smart_click_js("add to cart");
        assert!(smart.contains("__ronicScore"));
        assert!(smart.contains("__ronicPress"));
        assert!(click.contains("__ronicPress"));
        assert!(typed.contains("nearest"));
        assert!(!click.contains("block: \"center\""));
        assert!(collect.contains("__ronicAdDecision"));
        assert!(collect.contains("__ronicArmAdWatch"));
        assert!(collect.contains("__ronicScroll"));
        assert!(collect.contains("text.slice"));
        assert!(collect.contains("__ronicCollect(0, 0)"));
        assert!(!BOT_MINI_WINDOW_HUD_SCRIPT.contains("left:50%"));
        assert!(mini_find_js("cart").contains("__ronicScore"));
        // Google Flow's composer is a React textarea or a Slate editor. Setting
        // .value / textContent does not reach either, so the writer must use
        // the native value setter and execCommand('insertText'), then check
        // that the text actually stayed.
        assert!(typed.contains("HTMLTextAreaElement"));
        assert!(typed.contains("execCommand"));
        assert!(typed.contains("insertText"));
        assert!(typed.contains("PINHOLE_TEXT_AREA_ELEMENT_ID"));
        assert!(typed.contains("data-slate-editor"));
        assert!(typed.contains("shadowRoot"));
        assert!(typed.contains("prompt-rejected"));
        assert!(!typed.contains("textContent = value"));
        // ExecuteScript in this WebView2 does not await promises — a returned
        // Promise serialized as {} and every read died with "missing field
        // url". Drive scripts must stay plain sync objects, never promises.
        for script in [&click, &typed, &smart, &mini_scroll_js("down"), &mini_find_js("cart"), &collect] {
            assert!(!script.contains("new Promise"), "drive script must not return a promise");
            assert!(script.trim_end().ends_with("})()"), "drive script must close its IIFE");
        }
    }

    #[test]
    fn halt_gate_defaults_open() {
        assert!(!EMERGENCY_HALT.load(Ordering::Relaxed));
        assert!(!computer_halt_status());
    }

    fn node(id: i64, tag: &str, label: &str, y: i32) -> MiniWindowNode {
        MiniWindowNode { id, tag: tag.into(), label: label.into(), x: 10, y }
    }

    #[test]
    fn tier2_rematch_finds_the_same_control_after_a_reshuffle() {
        // The page re-rendered: ids shifted, but the same button exists.
        let old = node(4, "button", "Add to cart", 300);
        let fresh = vec![
            node(1, "input", "Search products", 60),
            node(2, "a", "Home", 120),
            node(3, "button", "Add to cart", 310),
            node(4, "button", "Buy now", 380),
        ];
        assert_eq!(rematch_control(&fresh, &old), Some(3));
    }

    #[test]
    fn tier2_rematch_survives_label_whitespace_and_case_changes() {
        let old = node(2, "button", "  Sign   In ", 200);
        let fresh = vec![node(7, "button", "sign in", 205)];
        assert_eq!(rematch_control(&fresh, &old), Some(7));
    }

    #[test]
    fn tier2_rematch_refuses_ambiguous_pages() {
        // Two equally plausible matches must not be guessed between.
        let old = node(5, "button", "Remove", 400);
        let fresh = vec![
            node(1, "button", "Remove", 410),
            node(2, "button", "Remove", 430),
        ];
        assert_eq!(rematch_control(&fresh, &old), None);
    }

    #[test]
    fn tier2_rematch_rejects_unrelated_controls() {
        let old = node(3, "button", "Checkout", 500);
        let fresh = vec![node(1, "input", "Search", 80), node(2, "a", "Docs", 140)];
        assert_eq!(rematch_control(&fresh, &old), None);
    }

    #[test]
    fn flow_status_says_why_it_is_stuck_and_that_the_turn_is_live() {
        let sign_in = page_status_line("https://accounts.google.com/signin", "sign-in", "Sign in").unwrap();
        assert!(sign_in.starts_with("Stuck:"));
        assert!(sign_in.contains("Finish signing in"));
        assert!(sign_in.contains("not a background job"));
        let gallery = page_status_line("https://labs.google/fx/tools/flow", "no-composer", "Flow").unwrap();
        assert!(gallery.contains("project"));
        assert!(page_status_line("https://labs.google/fx/tools/flow", "composer-ready", "Flow").is_none());
        let rejected = explain_from_value(&serde_json::json!({"error": "prompt-rejected", "url": "https://labs.google/fx/tools/flow", "title": "Flow"}));
        assert!(rejected.contains("did not keep it"));
        let stale = explain_from_value(&serde_json::json!({"error": "stale control id — read the page again for fresh ids"}));
        assert!(stale.contains("stale control id"));
        assert!(stale.starts_with("Stuck:"));
        assert!(stale.contains("not a background job"));
        let live = live_browser_status("type_text", "a cat walking through rain");
        assert!(live.contains("Writing the prompt"));
        assert!(live.contains("not a background job"));
        assert_eq!(
            stuck_line("Wrote nothing\nStuck: the prompt was sent to the composer and the page did not keep it."),
            Some("Stuck: the prompt was sent to the composer and the page did not keep it.".into())
        );
    }

    #[test]
    fn tier2_rematch_refuses_another_control_type_with_the_same_label() {
        let old = node(6, "a", "Open settings", 220);
        let fresh = vec![node(9, "button", "Open settings", 225)];
        assert_eq!(rematch_control(&fresh, &old), None);
    }

    #[test]
    fn download_names_stay_in_one_path_segment() {
        assert_eq!(sanitize_download_name("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_download_name(".."), "download");
        assert_eq!(sanitize_download_name("report.pdf"), "report.pdf");
        assert_eq!(sanitize_download_name("CON.txt"), "download");
        assert_eq!(sanitize_download_name("a:b*c?.mp4"), "a_b_c_.mp4");
        let dir = std::env::temp_dir().join(format!("ronic-dl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let first = unique_download(&dir, "clip.mp4");
        std::fs::write(&first, b"a").unwrap();
        let second = unique_download(&dir, "clip.mp4");
        assert_eq!(second.file_name().unwrap(), "clip-1.mp4");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saved_shell_roundtrips_tabs_and_drops_junk() {
        let mut shell = ShellState::default();
        shell.app = "chrome".into();
        shell.tabs = vec![
            ShellTab { id: "t1".into(), url: "https://www.youtube.com/watch?v=abc".into(), title: "yt".into() },
            ShellTab { id: "bad".into(), url: "javascript:alert(1)".into(), title: "no".into() },
        ];
        shell.active_tab = "t1".into();
        shell.history = vec!["javascript:alert(1)".into(), "https://example.com".into()];
        shell.downloads = vec![
            ShellDownload { name: "a.pdf".into(), path: "downloads/a.pdf".into(), bytes: 12 },
            ShellDownload { name: "x".into(), path: "../secret".into(), bytes: 1 },
        ];
        let raw = serde_json::to_string(&SavedShell::from_state(&shell, Some(SavedFrame { x: 10.0, y: 20.0, width: 900.0, height: 600.0 }))).unwrap();
        let (restored, frame) = decode_saved(&raw).unwrap();
        assert_eq!(restored.tabs.len(), 1);
        assert_eq!(restored.tabs[0].id, "t1");
        assert_eq!(restored.active_tab, "t1");
        assert_eq!(restored.history, vec!["https://example.com".to_string()]);
        assert_eq!(restored.downloads.len(), 1);
        assert_eq!(restored.downloads[0].name, "a.pdf");
        assert!(restored.chrome_visible);
        assert_eq!(frame.unwrap().x, 10.0);
        assert!(decode_saved("not json").is_none());
    }

    #[test]
    fn read_more_names_the_next_offset() {
        assert_eq!(
            read_more_note(1200, 5000, 40, 40).unwrap(),
            "more: text continues at offset 1200 of 5000. Call read_page with that offset."
        );
        assert_eq!(
            read_more_note(1200, 5000, 40, 90).unwrap(),
            "more: text continues at offset 1200 of 5000; controls continue at controlOffset 40 of 90. Call read_page with that offset."
        );
        assert!(read_more_note(5000, 5000, 40, 40).is_none());
        assert_eq!(read_offsets(Some("offset:1200,controls:40")), (1200, 40));
        assert_eq!(read_offsets(Some("nope")), (0, 0));
        assert_eq!(read_offsets(None), (0, 0));
    }

    #[test]
    fn chrome_controller_stays_origin_aligned_inside_container() {
        // WRY_WEBVIEW is moved to (x, y); the WebView2 controller inside it must stay at (0, 0).
        assert_eq!(chrome_controller_bounds(640, 480), (0, 0, 640, 480));
        assert_eq!(chrome_controller_bounds(0, -5), (0, 0, 1, 1));
    }

    #[test]
    fn dock_zoom_scales_desktop_page_into_compact_shell() {
        let dock_zoom = chrome_zoom_for(false, [900.0, 200.0, 310.0, 190.0]);
        assert!(dock_zoom > 0.25 && dock_zoom < 0.35, "got {dock_zoom}");
        assert_eq!(chrome_zoom_for(false, [0.0, 0.0, 120.0, 90.0]), 0.25);
        assert_eq!(chrome_zoom_for(false, [0.0, 0.0, 1200.0, 720.0]), 1.0);
        assert_eq!(chrome_zoom_for(true, [0.0, 0.0, 310.0, 190.0]), 1.0);
    }

    #[test]
    fn docked_shell_summary_reports_window_open_in_chat_dock() {
        let mut shell = ShellState::default();
        shell.app = "chrome".into();
        shell.chrome_visible = true;
        shell.tabs.push(ShellTab { id: "t1".into(), url: "https://skills.sh/".into(), title: "skills.sh".into() });
        let docked = shell_summary_value(&shell, false, true, true, false);
        assert_eq!(docked["windowOpen"], true);
        assert_eq!(docked["expanded"], false);
        assert_eq!(docked["surface"], "chat_dock");
        assert_eq!(docked["chromeVisible"], true);

        let expanded = shell_summary_value(&shell, true, true, true, true);
        assert_eq!(expanded["windowOpen"], true);
        assert_eq!(expanded["expanded"], true);
        assert_eq!(expanded["surface"], "expanded_window");

        let closed = shell_summary_value(&shell, false, false, false, false);
        assert_eq!(closed["windowOpen"], false);
        assert_eq!(closed["surface"], "closed");
    }
}
