mod agent;
mod bot_screen;
mod bots;
mod chief_delegation;
mod coding_acp;
mod coding_agents;
mod capabilities;
mod commands;
mod computer;
mod computer_subsystem;
mod db;
mod embed;
mod error;
mod memory;
mod models;
mod policy;
mod proxy;
mod provider_oauth;
mod redact;
mod repair;
mod research;
mod shopping;
mod remediation_core;
mod scan;
mod site_session;
mod site_window;
mod siwc;
mod snapshot;
mod squad_computer_orchestrator;
mod textutil;
mod updates;
mod util;
mod vault;
mod wallet;
mod wallet_engine;
mod wallet_live;
mod dock_mcp;
mod workspace_apps;
mod workspace_bridge;
mod workspace_git;
mod yaml_flow;
mod terminal_pty;
mod mini_computer;
pub mod bot_fleet;
mod code_mode;
mod context_copy;
mod coworker;
mod job_clock;
pub mod licensing;
mod harness2_engine;
mod kernel_ops;
mod mcp_acp_automesh;
mod peer_tasks;
mod mcp_oauth;
pub mod messaging_gateway;
pub mod bi_directional_push;
pub mod gateway_connections;
pub mod tunnel;

use crate::util::{ipc_push, now_ms, product_home};
use rusqlite::Connection;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{Emitter, Manager};

pub struct AppState {
    pub conn: Mutex<Connection>,
    pub home: PathBuf,
    pub heartbeat: Arc<AtomicU64>,
    pub proxy_port: Arc<AtomicU16>,
    pub ipc: Arc<Mutex<VecDeque<String>>>,
    pub unlocked: Arc<AtomicBool>,
    pub secrets: Mutex<HashMap<String, String>>,
    pub vault_key: Mutex<Option<[u8; 32]>>,
    pub app_handle: Arc<Mutex<Option<tauri::AppHandle>>>,
}

pub fn run() {
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--mcp-stdio")) {
        if let Err(error) = workspace_bridge::serve_stdio() {
            eprintln!("MCP stdio: {error}");
            std::process::exit(1);
        }
        return;
    }
    // The bounce page starts a second exe with ronic://auth/callback. Killing
    // the open app from that exe is what replaced the new window.
    if let Some(url) = protocol_launch_url(std::env::args()) {
        if forward_protocol_url(&url) || other_desktop_instance() {
            std::process::exit(0);
        }
    }
    clear_stale_instances();
    let home = product_home();
    let _ = std::fs::create_dir_all(home.join("extensions").join("skills"));
    let _ = std::fs::create_dir_all(home.join("workflows"));
    let _ = std::fs::create_dir_all(home.join("sandbox"));
    let _ = std::fs::create_dir_all(home.join(".shadow-git"));
    let _ = std::fs::create_dir_all(home.join("tickets"));
    // A later ronic:// launch does not start in this folder. Remember it so
    // that launch cannot fall through to another checkout's dev server.
    #[cfg(debug_assertions)]
    if let Some(root) = find_project_root() {
        let _ = std::fs::write(home.join("dev-root"), root.display().to_string());
    }
    let db_path = home.join("state.db");
    let conn = db::open(&db_path).expect("open state.db");
    db::migrate(&conn).expect("migrate");
    db::drop_reference_fixture(&conn, &home).expect("clear reference fixture");
    db::seed_if_empty(&conn, &home).expect("seed");
    wallet_engine::purge_sandbox_faucet(&conn).expect("purge sandbox faucet");
    db::ensure_default_profile(&conn).expect("default profile");
    commands::recover_interrupted_workflows(&conn, &home).expect("recover interrupted workflows");
    let has_pass = db::kv_get(&conn, "vault_verifier").ok().flatten().is_some();
    let secrets = if has_pass { HashMap::new() } else { vault::load_plaintext(&home) };
    if !has_pass {
        let _ = db::reconcile_provider_secrets(&conn, &secrets);
    }
    let heartbeat = Arc::new(AtomicU64::new(now_ms() as u64));
    let proxy_port = Arc::new(AtomicU16::new(0));
    let ipc = Arc::new(Mutex::new(VecDeque::new()));
    proxy::spawn(proxy_port.clone(), ipc.clone());
    spawn_watchdog(db_path.clone(), heartbeat.clone());
    spawn_sentinel_monitor(db_path.clone(), home.clone());
    ipc_push(&ipc, "kernel started");
    let state = AppState {
        conn: Mutex::new(conn),
        home,
        heartbeat,
        proxy_port,
        ipc,
        unlocked: Arc::new(AtomicBool::new(!has_pass)),
        secrets: Mutex::new(secrets),
        vault_key: Mutex::new(None),
        app_handle: Arc::new(Mutex::new(None)),
    };
    let gateway_manager = Arc::new(gateway_connections::GatewayManager::new());
    tauri::Builder::default()
        .plugin(tauri_plugin_deep_link::init())
        .manage(state)
        .manage(gateway_manager)
        .manage(terminal_pty::TerminalManager::new())
        .invoke_handler(tauri::generate_handler![
            commands::bootstrap,
            commands::scan_environment,
            commands::complete_onboarding,
            commands::link_apps,
            commands::switch_profile,
            commands::select_thread,
            commands::create_thread,
            commands::send_message,
            commands::stop_turn,
            commands::set_thread_model,
            commands::set_diff_status,
            commands::shop_decide,
            commands::save_profile,
            commands::create_profile,
            commands::duplicate_profile,
            commands::create_bot_group,
            chief_delegation::appoint_chief_officer,
            chief_delegation::set_team_reports,
            chief_delegation::dispatch_delegation,
            chief_delegation::resolve_delegation_friction,
            chief_delegation::attest_delegation_contract,
            chief_delegation::handle_mobile_chief_command,
            chief_delegation::handle_phone_control,
            commands::open_group,
            commands::set_group_mode,
            commands::set_routine,
            commands::run_routine,
            commands::resolve_gateway,
            commands::teach_task,
            commands::set_takeover,
            commands::update_provider,
            commands::add_provider,
            commands::set_provider_secret,
            commands::sign_in_chatgpt,
            commands::list_provider_models,
            commands::test_provider,
            commands::save_memory,
            commands::delete_memory,
            commands::scan_memory_engines,
            commands::set_memory_route,
            commands::mount_memory_companion,
            commands::unmount_memory_companion,
            commands::sync_memories_to_engine,
            commands::refresh_memory_vault,
            commands::discover_memory_sources,
            commands::preview_memory_import,
            commands::import_memories,
            commands::export_memories_bundle,
            commands::push_memories_to_workspace,
            commands::maintain_memory_vault,
            commands::detect_backup_destinations,
            commands::write_backup_to_path,
            commands::save_skill,
            commands::toggle_skill,
            commands::remove_skill,
            commands::load_skill,
            commands::propose_skill,
            commands::resolve_skill_proposal,
            commands::save_plugin,
            commands::toggle_plugin_agent,
            commands::toggle_plugin_desktop,
            commands::trust_plugin,
            commands::remove_plugin,
            commands::save_mcp,
            commands::toggle_mcp,
            commands::trust_mcp,
            commands::remove_mcp,
            commands::composio_connected_accounts,
            commands::composio_browse,
            commands::composio_connect_app,
            commands::provider_http,
            commands::scan_project_plugins,
            commands::install_market,
            commands::install_skill_from_url,
            commands::install_plugin_from_url,
            commands::connect_mcp_server,
            commands::set_policy,
            commands::wallet_tx,
            commands::review_tx,
            commands::add_sandbox_funds,
            commands::probe_local_tool,
            commands::connect_watched_wallet,
            commands::refresh_wallet_balance,
            commands::disconnect_watched_wallet,
            commands::update_watched_wallet,
            commands::assign_bot_spend,
            commands::set_wallet_pin,
            commands::check_wallet_pin,
            commands::set_ledger_mode,
            commands::bot_circuit_toggle,
            commands::quant_dispatch,
            commands::self_heal_drill,
            commands::sentinel_scan,
            commands::sentinel_scan_all,
            commands::sentinel_remediate,
            commands::acknowledge_sentinel,
            commands::reset_sentinel_ack,
            commands::list_shadow_backups,
            commands::restore_shadow_backup,
            commands::snapshot_poll,
            commands::refresh_workspace,
            commands::run_repair,
            commands::preview_bug,
            commands::submit_bug,
            commands::save_settings,
            updates::read_update_feed,
            commands::set_vault_passphrase,
            commands::unlock_vault,
            commands::lock_vault,
            commands::save_extension,
            commands::toggle_extension,
            commands::generate_extension,
            commands::open_provider_window,
            commands::provider_oauth_login,
            commands::pick_paths,
            commands::save_exported_file,
            commands::open_local_file,
            commands::read_chat_media,
            commands::connect_external_bot,
            commands::set_bot_run,
            commands::set_app_path,
            commands::add_app,
            commands::fleet_action,
            commands::inspect_url,
            commands::run_sandbox,
            commands::memory_vault,
            commands::workspace_git,
            commands::workspace_git_fast,
            commands::install_git_package,
            commands::create_workflow,
            commands::import_workflow,
            commands::update_workflow,
            commands::pause_workflow,
            commands::resume_workflow,
            commands::run_workflow,
            commands::delete_workflow,
            commands::set_ide_agent,
            commands::close_position,
            commands::reset_workspace,
            commands::scan_all_harnesses,
            commands::open_harness_window,
            commands::launch_local_app,
            commands::run_harness_prompt,
            commands::installed_webapps,
            commands::show_workspace_webapp,
            commands::place_workspace_webapp,
            commands::hide_workspace_webapps,
            commands::show_page_browser,
            commands::place_page_browser,
            commands::hide_page_browser,
            commands::page_browser_go,
            commands::show_bot_screen,
            commands::reveal_bot_screen,
            commands::place_bot_screen,
            commands::hide_bot_screens,
            commands::launch_desktop_app,
            commands::workspace_bridge_status,
            terminal_pty::spawn_terminal,
            terminal_pty::write_terminal,
            terminal_pty::resize_terminal,
            terminal_pty::close_terminal,
            bot_fleet::get_fleet_status,
            bot_fleet::start_fleet_daemon,
            bot_fleet::stop_fleet_daemon,
            bot_fleet::restart_fleet_daemon,
            bot_fleet::toggle_fleet_ghost_runner,
            bot_fleet::run_fleet_routine,
            bot_fleet::send_fleet_daemon_input,
            bot_fleet::clear_fleet_logs,
            messaging_gateway::reclaim_gateway_pid_and_connect,
            messaging_gateway::dispatch_remote_messaging_command,
            bi_directional_push::send_interactive_push_alert,
            bi_directional_push::handle_remote_push_button_callback,
            gateway_connections::gateway_connect,
            gateway_connections::gateway_save_credentials,
            gateway_connections::gateway_load_credentials,
            gateway_connections::gateway_restore_saved,
            gateway_connections::gateway_pairing_qr,
            gateway_connections::gateway_remember_owner,
            gateway_connections::gateway_disconnect,
            gateway_connections::gateway_connection_status,
            gateway_connections::gateway_poll_messages,
            gateway_connections::gateway_send_message,
            gateway_connections::gateway_send_push_alert,
            mcp_acp_automesh::mesh_status,
            mcp_acp_automesh::mesh_connect_all,
            mcp_acp_automesh::mesh_set_flags,
            mcp_acp_automesh::mesh_relay,
            dock_mcp::connect_dock_app,
            mcp_acp_automesh::open_mcp_connected_webapp,
            mcp_acp_automesh::open_harness_mcp_setup,
            mcp_acp_automesh::get_webapp_mcp_context_bundle,
            mcp_acp_automesh::ronic_ask_peer_app,
            tunnel::mesh_tunnel_status,
            tunnel::mesh_arm_connector,
            tunnel::mesh_oauth_pending,
            tunnel::mesh_approve_connector,
            tunnel::mesh_dismiss_connector,
            tunnel::mesh_tunnel_start,
            tunnel::mesh_tunnel_stop,
            tunnel::mesh_tunnel_download,
            code_mode::compile_mcp_acp_to_typescript_dts,
            code_mode::execute_code_mode_script,
            code_mode::ronic_search_capabilities,
            licensing::license_status,
            licensing::refresh_license,
            licensing::device_fingerprint,
            licensing::cloud_keychain_store,
            licensing::cloud_keychain_restore,
            licensing::cloud_keychain_clear,
            licensing::take_auth_callback,
            licensing::open_system_url,
            kernel_ops::kernel_diagnostics,
            kernel_ops::db_maintenance,
            kernel_ops::shadow_git_prune,
            kernel_ops::workspace_backup,
            licensing::register_local_machine,
            licensing::unregister_local_machine,
            harness2_engine::harness2_status,
            harness2_engine::harness2_set_flags,
            harness2_engine::harness2_install,
            harness2_engine::harness2_check,
            harness2_engine::harness2_demo,
            harness2_engine::harness2_score,
            harness2_engine::harness2_library,
            harness2_engine::harness2_keep,
            harness2_engine::harness2_promote,
            harness2_engine::harness2_revert,
            computer_subsystem::spawn_bot_mini_computer_window,
            computer_subsystem::list_bot_mini_computer_windows,
            computer_subsystem::close_bot_mini_computer_window,
            computer_subsystem::set_bot_mini_window_takeover,
            computer_subsystem::drive_bot_computer_window,
            computer_subsystem::inspect_native_os_uia_tree,
            mini_computer::mini_shell_boot,
            mini_computer::mini_shell_layout,
            mini_computer::mini_shell_set_app,
            mini_computer::mini_open_tab,
            mini_computer::mini_close_tab,
            mini_computer::mini_focus_tab,
            mini_computer::mini_chrome_nav,
            mini_computer::mini_fs_list,
            mini_computer::mini_fs_read,
            mini_computer::mini_fs_bytes,
            mini_computer::mini_fs_write,
            mini_computer::mini_fs_write_bytes,
            mini_computer::mini_fs_mkdir,
            mini_computer::mini_fs_rename,
            mini_computer::mini_fs_delete,
            mini_computer::mini_history,
            computer_subsystem::generate_som_annotated_snapshot,
            computer_subsystem::execute_som_or_uia_action,
            computer_subsystem::trigger_emergency_computer_halt,
            computer_subsystem::computer_halt_status,
            squad_computer_orchestrator::launch_tiling_squad_mini_windows,
            squad_computer_orchestrator::squad_window_status,
            squad_computer_orchestrator::dismiss_squad_windows,
            squad_computer_orchestrator::publish_squad_blackboard_packet,
            squad_computer_orchestrator::list_squad_blackboard_packets,
            context_copy::context_copy_auto,
            context_copy::list_context_copies,
            context_copy::create_context_copy,
            context_copy::paste_context_copy_to_targets,
        ])
        .setup(|app| {
            let handle = app.handle().clone();
            if let Ok(mut h) = app.state::<AppState>().app_handle.lock() {
                *h = Some(handle.clone());
            }
            if let Ok(conn) = app.state::<AppState>().conn.lock() {
                crate::computer_subsystem::restore_mini_shells(&conn);
            }
            proxy::bind_app(handle.clone());
            // Wire the GatewayManager's app_handle so emit_status can push
            // real-time gateway-connection-changed events to the frontend.
            if let Ok(mut h) = app.state::<Arc<gateway_connections::GatewayManager>>().app_handle.lock() {
                *h = Some(handle.clone());
            }
            // ronic://auth/callback?code=... — the last hop of the PKCE
            // sign-in (system browser -> Vercel bounce -> this deep link).
            // The raw query is re-emitted; the webview completes the token
            // exchange, so no tokens ever pass through this process.
            // A second launch hands its URL to this listener and exits.
            #[cfg(desktop)]
            {
                use tauri_plugin_deep_link::DeepLinkExt;
                serve_protocol_handoff(handle.clone());
                let emitter = handle.clone();
                let _ = app.deep_link().register_all();
                if let Ok(Some(urls)) = app.deep_link().get_current() {
                    for url in urls {
                        deliver_auth_callback(&emitter, url.as_str());
                    }
                }
                app.deep_link().on_open_url(move |event| {
                    for url in event.urls() {
                        deliver_auth_callback(&emitter, url.as_str());
                    }
                });
            }
            crate::workspace_bridge::start(handle.clone());
            crate::mcp_acp_automesh::start(handle.clone());
            crate::tunnel::ensure_installed(handle.clone());
            crate::harness2_engine::ensure_installed(handle.clone());
            crate::job_clock::spawn(handle.clone());
            // Auto-connect desktop MCP clients (Claude Code, Cursor, VS Code,
            // Claude Desktop, ...) at launch. This is the default "connect
            // apps on this computer" behavior; the Mesh studio button re-runs
            // the same idempotent write.
            {
                let auto_handle = handle.clone();
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        if crate::workspace_bridge::status().port != 0 {
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    let Some(state) = auto_handle.try_state::<AppState>() else { return };
                    let Ok(conn) = state.conn.lock() else { return };
                    match crate::mcp_acp_automesh::connect_all(&auto_handle, &conn, &state.home) {
                        Ok(notes) => {
                            let count = notes.len();
                            ipc_push(&state.ipc, &format!("Auto-connected desktop MCP clients ({count} notes)."));
                        }
                        Err(error) => ipc_push(&state.ipc, &format!("Desktop MCP auto-connect did not finish: {error}")),
                    }
                });
            }
            // Only auto-start the Vite dev server in debug builds. In release
            // builds, Tauri already serves frontendDist (dist/) directly, and
            // navigating away from it to the loading page breaks asset paths.
            #[cfg(debug_assertions)]
            ensure_dev_server(handle);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("Ronic OS window failed to start")
        .run(|_, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                let _ = tunnel::stop();
            }
        });
}

/// One `ronic://` argument, the way Windows starts a protocol handler.
/// Any other command line is a normal launch and may replace a stale exe.
fn protocol_launch_url<I, S>(args: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut args = args.into_iter();
    args.next()?;
    let arg = args.next()?;
    if args.next().is_some() {
        return None;
    }
    let raw = arg.as_ref().trim();
    if raw.is_empty() || raw.len() > 8000 {
        return None;
    }
    let url = url::Url::parse(raw).ok()?;
    if url.scheme() != "ronic" {
        return None;
    }
    Some(raw.to_string())
}

/// Query (and hash, for the implicit fallback) of `ronic://auth/callback`.
fn auth_callback_query(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw.trim()).ok()?;
    if url.scheme() != "ronic" || url.host_str() != Some("auth") || url.path() != "/callback" {
        return None;
    }
    let mut delivered = url.query().unwrap_or_default().to_string();
    if let Some(fragment) = url.fragment() {
        if !fragment.is_empty() {
            if !delivered.is_empty() {
                delivered.push('&');
            }
            delivered.push_str(fragment);
        }
    }
    if delivered.is_empty() { None } else { Some(delivered) }
}

fn deliver_auth_callback(app: &tauri::AppHandle, raw: &str) {
    let Some(delivered) = auth_callback_query(raw) else { return };
    if let Some(state) = app.try_state::<AppState>() {
        ipc_push(&state.ipc, "auth/deep_link received");
    }
    licensing::note_auth_callback(&delivered);
    let _ = app.emit("ronic://auth-code", delivered);
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn instance_port_path() -> PathBuf {
    product_home().join("instance.port")
}

/// Ask the already-open app to take this sign-in URL. Localhost only.
fn forward_protocol_url(url: &str) -> bool {
    use std::io::{Read, Write};
    let Ok(text) = std::fs::read_to_string(instance_port_path()) else { return false };
    let Ok(port) = text.trim().parse::<u16>() else { return false };
    if port == 0 {
        return false;
    }
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, port));
    let mut stream = match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(400)) {
        Ok(stream) => stream,
        Err(_) => {
            let _ = std::fs::remove_file(instance_port_path());
            return false;
        }
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(800)));
    if stream.write_all(format!("{url}\n").as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 8];
    let Ok(n) = stream.read(&mut buf) else { return false };
    n >= 2 && &buf[..2] == b"ok"
}

fn serve_protocol_handoff(app: tauri::AppHandle) {
    let Ok(listener) = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)) else { return };
    let Ok(addr) = listener.local_addr() else { return };
    if std::fs::write(instance_port_path(), format!("{}\n", addr.port())).is_err() {
        return;
    }
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            if let Ok(stream) = conn {
                accept_protocol_handoff(&app, stream);
            }
        }
    });
}

fn accept_protocol_handoff(app: &tauri::AppHandle, mut stream: std::net::TcpStream) {
    use std::io::{Read, Write};
    let loopback = stream.peer_addr().map(|peer| peer.ip().is_loopback()).unwrap_or(false);
    if !loopback {
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let mut buf = [0u8; 8001];
    let mut used = 0usize;
    while used < buf.len() {
        match stream.read(&mut buf[used..]) {
            Ok(0) => break,
            Ok(n) => {
                used += n;
                if buf[..used].contains(&b'\n') {
                    break;
                }
            }
            Err(_) => return,
        }
    }
    let end = buf[..used].iter().position(|byte| *byte == b'\n').unwrap_or(used);
    let line = std::str::from_utf8(&buf[..end]).unwrap_or("").trim();
    if line.len() > 8000 || auth_callback_query(line).is_none() {
        let _ = stream.write_all(b"no\n");
        return;
    }
    deliver_auth_callback(app, line);
    let _ = stream.write_all(b"ok\n");
}

fn other_desktop_instance() -> bool {
    !other_desktop_pids().is_empty()
}

fn other_desktop_pids() -> Vec<u32> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let self_pid = std::process::id();
        // Stdio MCP hosts are independent clients and must survive a desktop restart.
        let query = r#"Get-CimInstance Win32_Process -Filter "Name='ronicos.exe'" | Where-Object { $_.CommandLine -and $_.CommandLine -notmatch '(?:^|\s)"?--mcp-stdio"?(?:\s|$)' } | Select-Object -ExpandProperty ProcessId"#;
        let Ok(output) = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", query]).creation_flags(CREATE_NO_WINDOW).output()
        else { return Vec::new(); };
        String::from_utf8_lossy(&output.stdout).lines().filter_map(|line| line.trim().parse::<u32>().ok())
            .filter(|pid| *pid != self_pid).collect()
    }
    #[cfg(not(windows))]
    {
        Vec::new()
    }
}

/// The dev watcher restarts the exe while the previous instance can still
/// hold the WebView2 profile, which fails startup with "resource is in use"
/// (0x800700AA). A fresh instance clears any other running copy first.
/// Do not call this for a ronic:// launch. That kill closed the open app.
fn clear_stale_instances() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        for pid in other_desktop_pids() {
            let _ = std::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/F"])
                .creation_flags(CREATE_NO_WINDOW)
                .status();
        }
        // WebView2 runs out of process: the profile lock lives with
        // msedgewebview2.exe children that survive the parent. A restart also
        // leaves the previous instance's tunnel behind. Clear both, or the
        // new window still hits "resource is in use" and tunnels pile up.
        let sweep = "Get-CimInstance Win32_Process -Filter \"Name = 'msedgewebview2.exe' OR Name = 'cloudflared.exe'\" | Where-Object { $_.CommandLine -like '*ronicos*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }";
        let _ = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", sweep])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        std::thread::sleep(Duration::from_millis(800));
    }
    #[cfg(not(windows))]
    {}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum DevPage {
    Ours,
    Foreign,
    Other,
}

/// This checkout's index carries the marker. The older app uses the same title.
fn dev_page_kind(html: &str) -> DevPage {
    if html.contains("name=\"ronic-app\" content=\"ronicos\"") {
        DevPage::Ours
    } else if html.contains("<title>Ronic OS</title>") || html.contains("RonicWorkspace") {
        DevPage::Foreign
    } else {
        DevPage::Other
    }
}

fn checkout_is_ronicos(dir: &std::path::Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(dir.join("package.json")) else { return false };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else { return false };
    value.get("name").and_then(|name| name.as_str()) == Some("ronicos")
}

fn saved_dev_root() -> Option<PathBuf> {
    let text = std::fs::read_to_string(product_home().join("dev-root")).ok()?;
    let dir = PathBuf::from(text.trim());
    if checkout_is_ronicos(&dir) { Some(dir) } else { None }
}

fn find_project_root() -> Option<PathBuf> {
    if let Ok(dir) = std::env::current_dir() {
        if checkout_is_ronicos(&dir) {
            return Some(dir);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        for _ in 0..10 {
            if let Some(p) = cur {
                if checkout_is_ronicos(p) {
                    return Some(p.to_path_buf());
                }
                cur = p.parent();
            } else {
                break;
            }
        }
    }
    // Last launch of this checkout. Never a hardcoded path to another app.
    saved_dev_root()
}

fn probe_dev_page() -> DevPage {
    use std::io::{Read, Write};
    let addr = std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 1420));
    let Ok(mut stream) = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(400)) else {
        return DevPage::Other;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(800)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    if stream.write_all(b"GET / HTTP/1.0\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n").is_err() {
        return DevPage::Other;
    }
    let mut buf = [0u8; 16384];
    let Ok(n) = stream.read(&mut buf) else { return DevPage::Other };
    dev_page_kind(&String::from_utf8_lossy(&buf[..n]))
}

fn dev_port_open() -> bool {
    std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 1420)),
        Duration::from_millis(200),
    )
    .is_ok()
}

/// The listener on 1420 was already shown to be the older checkout.
fn stop_foreign_vite() {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let sweep = "Get-NetTCPConnection -LocalPort 1420 -State Listen -ErrorAction SilentlyContinue | ForEach-Object { Get-CimInstance Win32_Process -Filter \"ProcessId = $($_.OwningProcess)\" } | Where-Object { $_.Name -eq 'node.exe' -and $_.CommandLine -like '*vite*' } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }";
        let _ = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-Command", sweep])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        std::thread::sleep(Duration::from_millis(400));
    }
}

pub(crate) fn find_node_executable() -> PathBuf {
    if let Some(found) = crate::util::which("node") {
        return PathBuf::from(found);
    }
    let mut candidates = vec![
        PathBuf::from(r"C:\Program Files\nodejs\node.exe"),
        PathBuf::from(r"C:\Program Files (x86)\nodejs\node.exe"),
    ];
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        candidates.push(PathBuf::from(local).join("hermes").join("node").join("node.exe"));
    }
    for p in candidates {
        if p.exists() {
            return p;
        }
    }
    PathBuf::from("node")
}

fn ensure_dev_server(handle: tauri::AppHandle) {
    std::thread::spawn(move || {
        // An open port is not enough. The older checkout serves the same title on 1420.
        match probe_dev_page() {
            DevPage::Ours => return,
            DevPage::Foreign => {
                stop_foreign_vite();
            }
            DevPage::Other if dev_port_open() => return,
            DevPage::Other => {}
        }

        // 1420 is not this checkout yet. Show a connecting screen so WebView2 doesn't display the older app or an Edge error page.
        if let Some(window) = handle.get_webview_window("main") {
            let loading_html = r#"data:text/html,<!DOCTYPE html><html><head><meta charset='utf-8'><title>Ronic OS</title><style>body{margin:0;height:100vh;display:flex;flex-direction:column;align-items:center;justify-content:center;background:#0F172A;color:#F8FAFC;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif;user-select:none}.loader{width:40px;height:40px;border:3px solid rgba(255,255,255,0.08);border-top-color:#38BDF8;border-radius:50%;animation:spin .8s linear infinite}@keyframes spin{to{transform:rotate(360deg)}}h2{margin:22px 0 8px 0;font-size:16px;font-weight:600;letter-spacing:-0.02em}p{margin:0;font-size:12px;color:#94A3B8}#btn{margin-top:22px;padding:6px 16px;background:#1E293B;color:#E2E8F0;border:1px solid #334155;border-radius:6px;font-size:12px;cursor:pointer;transition:all .15s}#btn:hover{background:#334155}</style></head><body><div class='loader'></div><h2>Connecting to Ronic OS...</h2><p id='msg'>Starting workspace dev server on port 1420</p><button id='btn' onclick='window.location.href="http://127.0.0.1:1420/"'>Reload</button><script>let count=0;function check(){fetch('http://127.0.0.1:1420/',{mode:'no-cors',cache:'no-store'}).then(()=>{document.getElementById('msg').innerText='Connected! Loading workspace...';window.location.href='http://127.0.0.1:1420/'}).catch(()=>{count++;if(count>10){document.getElementById('msg').innerText='Waiting for Vite dev server (127.0.0.1:1420)...'}setTimeout(check,350)})}setTimeout(check,200)</script></body></html>"#;
            if let Ok(parsed) = url::Url::parse(loading_html) {
                let _ = window.navigate(parsed);
            }
        }

        // Try to start Vite dev server
        if let Some(root) = find_project_root() {
            let vite_bin = root.join("node_modules").join("vite").join("bin").join("vite.js");
            if vite_bin.exists() {
                let node_exe = find_node_executable();
                let mut cmd = std::process::Command::new(node_exe);
                cmd.arg(&vite_bin).current_dir(&root);
                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::process::CommandExt;
                    const CREATE_NO_WINDOW: u32 = 0x08000000;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }
                let _ = cmd.spawn();
            }
        }

        // Poll up to 60 times (approx 15 seconds)
        for _ in 0..60 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            if probe_dev_page() == DevPage::Ours {
                std::thread::sleep(std::time::Duration::from_millis(150));
                if let Some(window) = handle.get_webview_window("main") {
                    if let Ok(target) = url::Url::parse("http://127.0.0.1:1420/") {
                        let _ = window.navigate(target);
                    } else {
                        let _ = window.eval("window.location.href = 'http://127.0.0.1:1420/'");
                    }
                }
                return;
            }
        }

        // If Vite still didn't respond after 15s, update the loading page with a clear error.
        if let Some(window) = handle.get_webview_window("main") {
            let _ = window.eval("document.getElementById('msg').innerText='Dev server did not start. Run npm run dev in a terminal first, or build a release binary.'");
        }
    });
}

fn spawn_watchdog(db_path: PathBuf, beat: Arc<AtomicU64>) {
    std::thread::spawn(move || {
        let Ok(conn) = Connection::open(&db_path) else { return };
        let _ = conn.pragma_update(None, "busy_timeout", "5000");
        let mut tick = 0u32;
        loop {
            beat.store(now_ms() as u64, Ordering::Relaxed);
            let _ = db::kv_set(&conn, "heartbeat_ms", &now_ms().to_string());
            if tick % 40 == 0 {
                if let Some(price) = fetch_btc() {
                    let _ = db::kv_set(&conn, "quote_btc", &price);
                }
            }
            // Once a minute, not every 500ms: PASSIVE checkpoints readers
            // without the stall of a TRUNCATE on the heartbeat thread.
            if tick % 120 == 0 {
                let enabled = db::settings_of(&conn).map(|s| s.watchdog_enabled).unwrap_or(true);
                if enabled {
                    let _ = conn.pragma_update(None, "wal_checkpoint", "PASSIVE");
                }
            }
            tick = tick.wrapping_add(1);
            std::thread::sleep(Duration::from_millis(500));
        }
    });
}

/// Keep the sentinel fleet genuinely autonomous while the desktop app is
/// running. Monitoring is read/checkpoint work only; destructive remediation
/// remains an explicit user action behind the incident gate.
fn spawn_sentinel_monitor(db_path: PathBuf, home: PathBuf) {
    std::thread::spawn(move || {
        let Ok(conn) = Connection::open(&db_path) else { return };
        let _ = conn.pragma_update(None, "busy_timeout", "5000");
        std::thread::sleep(Duration::from_secs(3));
        // Cheap DB checks every 30s; the git-drift probe forks two subprocesses
        // with a 15s ceiling, so it runs on a 10-minute cadence instead.
        let mut tick = 0u32;
        loop {
            if tick.is_multiple_of(20) {
                let _ = crate::remediation_core::sentinel_scan_all(&conn, &home);
                let _ = crate::remediation_core::auto_hotpatch(&conn, &home);
            } else {
                let _ = crate::remediation_core::scan_fleet_except(&conn, &home, &["github_sentinel"]);
            }
            tick = tick.wrapping_add(1);
            std::thread::sleep(Duration::from_secs(30));
        }
    });
}

#[cfg(test)]
mod protocol_handoff {
    use super::{auth_callback_query, protocol_launch_url};

    #[test]
    fn protocol_launch_keeps_the_open_app() {
        assert_eq!(
            protocol_launch_url(["ronicos.exe", "ronic://auth/callback?code=abc&state=s"]).as_deref(),
            Some("ronic://auth/callback?code=abc&state=s")
        );
        assert!(protocol_launch_url(["ronicos.exe"]).is_none());
        assert!(protocol_launch_url(["ronicos.exe", "ronic://auth/callback?code=abc", "--extra"]).is_none());
        assert!(protocol_launch_url(["ronicos.exe", "https://example.com/auth/callback?code=abc"]).is_none());
        assert_eq!(auth_callback_query("ronic://auth/callback?code=abc&state=s").as_deref(), Some("code=abc&state=s"));
        assert_eq!(auth_callback_query("ronic://auth/callback#access_token=t").as_deref(), Some("access_token=t"));
        assert!(auth_callback_query("ronic://other/callback?code=abc").is_none());
        assert!(auth_callback_query("https://example.com/auth/callback?code=abc").is_none());
        assert!(auth_callback_query("ronic://auth/callback").is_none());
    }

    #[test]
    fn dev_server_root_must_be_this_checkout() {
        use super::{checkout_is_ronicos, dev_page_kind, DevPage};
        assert_eq!(dev_page_kind("<meta name=\"ronic-app\" content=\"ronicos\">"), DevPage::Ours);
        assert_eq!(dev_page_kind("<title>Ronic OS</title>"), DevPage::Foreign);
        assert_eq!(dev_page_kind("RonicWorkspace / Bots"), DevPage::Foreign);
        assert_eq!(dev_page_kind("<meta name=\"ronic-app\" content=\"ronicos\"><title>Ronic OS</title>"), DevPage::Ours);
        assert_eq!(dev_page_kind("<title>Other</title>"), DevPage::Other);
        let root = std::env::temp_dir().join(format!("ronic-root-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("package.json"), r#"{"name":"ronicworkspace"}"#).unwrap();
        assert!(!checkout_is_ronicos(&root));
        std::fs::write(root.join("package.json"), r#"{"name":"ronicos"}"#).unwrap();
        assert!(checkout_is_ronicos(&root));
        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod kernel_flow {
    use crate::snapshot::Meta;
    use crate::util::now_ms;

    #[test]
    fn seed_loads_and_the_policy_gate_moves_only_approved_funds() {
        let home = std::env::temp_dir().join(format!("ronic-kernel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let conn = crate::db::open(&home.join("state.db")).unwrap();
        crate::db::migrate(&conn).unwrap();
        crate::db::drop_reference_fixture(&conn, &home).unwrap();
        crate::db::seed_if_empty(&conn, &home).unwrap();
        let snap = crate::snapshot::load(
            &conn,
            &Meta { home: home.display().to_string(), heartbeat_ms: now_ms() as u64, proxy_port: 4141, ipc: vec![], unlocked: true },
        )
        .unwrap();
        assert!(snap.sandbox);
        assert_eq!(snap.kernel, "rust");
        assert!(snap.profiles.is_empty());
        assert!(snap.workflows.is_empty());
        assert!(snap.threads.is_empty());
        assert!(!snap.onboarding_complete);
        let before: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail='crypto_x402'", [], |r| r.get(0)).unwrap();
        assert!(before.abs() < 0.0001);
        let missing_bot = crate::wallet::settle(&conn, "", "crypto_x402", 0.02, "$0.02", "test", "tiny", "agent", "x402", Some(10), "spend").unwrap_err();
        assert!(missing_bot.0.contains("a bot is required"));
        let credit = crate::wallet::settle(&conn, "", "crypto_x402", 20.0, "$20.00", "self", "top-up", "user", "x402", None, "credit").unwrap();
        assert!(credit.contains("auto_signed_by_rust"), "{credit}");
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, daily_wallet_limit_usd, created_at) VALUES ('bot_cap','@cap','Cap','NW','soul','prov_ollama','prov_gemini','prov_openrouter',20,1)",
            [],
        ).unwrap();
        let tiny = crate::wallet::settle(&conn, "bot_cap", "crypto_x402", 0.02, "$0.02", "test", "tiny", "agent", "x402", Some(10), "spend").unwrap();
        assert!(tiny.contains("auto_signed_by_rust"), "{tiny}");
        let after: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail='crypto_x402'", [], |r| r.get(0)).unwrap();
        assert!((after - 19.98).abs() < 0.0001);
        let held = crate::wallet::settle(&conn, "bot_cap", "crypto_x402", 12.0, "$12", "test", "big", "agent", "x402", Some(10), "spend").unwrap();
        assert!(held.contains("pending_approval"), "{held}");
        let still: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail='crypto_x402'", [], |r| r.get(0)).unwrap();
        assert!((still - after).abs() < 0.0001);
        conn.execute("UPDATE bot_profiles SET daily_wallet_limit_usd = 0.07 WHERE id = 'bot_cap'", []).unwrap();
        let under = crate::wallet::settle(&conn, "bot_cap", "crypto_x402", 0.04, "$0.04", "test", "under bot cap", "agent", "x402", Some(10), "spend").unwrap();
        assert!(under.contains("auto_signed_by_rust"), "{under}");
        let over = crate::wallet::settle(&conn, "bot_cap", "crypto_x402", 0.02, "$0.02", "test", "over bot cap", "agent", "x402", Some(10), "spend").unwrap();
        assert!(over.contains("rejected_by_policy"), "{over}");
        conn.execute("DELETE FROM bot_profiles WHERE id = 'bot_cap'", []).unwrap();
        let note = crate::repair::doctor(&conn, &home).unwrap();
        assert!(!home.join("extensions").join("skills").join("scraper.js").exists(), "{note}");
        crate::db::seed_if_empty(&conn, &home).unwrap();
        let bots: i64 = conn.query_row("SELECT COUNT(*) FROM bot_profiles", [], |r| r.get(0)).unwrap();
        assert_eq!(bots, 0);
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn quant_engine_routes_orders_and_the_circuit_breaker_freezes_spend() {
        let home = std::env::temp_dir().join(format!("ronic-quant-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let conn = crate::db::open(&home.join("state.db")).unwrap();
        crate::db::migrate(&conn).unwrap();
        crate::db::drop_reference_fixture(&conn, &home).unwrap();
        crate::db::seed_if_empty(&conn, &home).unwrap();

        assert_eq!(crate::wallet_engine::ledger_mode(&conn), "sandbox");
        crate::wallet::set_policy(&conn, 250.0, 5000.0, 250.0, 35, false).unwrap();
        crate::wallet::settle(&conn, "", "hyperliquid_ws", 1000.0, "1000.00 USDC", "faucet", "margin", "user", "topup", None, "credit").unwrap();
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, daily_wallet_limit_usd, created_at) VALUES ('bot_q','@Quant-Trader','Quant','NW','soul','prov_deepseek','prov_gemini','prov_openrouter',500,1)",
            [],
        )
        .unwrap();

        let order = crate::wallet_engine::dispatch_quant_order(&conn, "bot_q", "BTC-USD-PERP", "DeepSeek-V4", "funding divergence", "LONG", 100.0).unwrap();
        assert_eq!(order.status, "SIMULATED", "{}", order.reference);
        assert!((order.rebate_usd - 0.05).abs() < 1e-9, "5 bps rebate on $100 must be $0.05");
        assert!(order.ws_latency_ms < 1000.0, "policy-signer latency should be far under a second");

        let held = crate::wallet_engine::dispatch_quant_order(&conn, "bot_q", "SOL-USD-PERP", "Grok Pro", "breakout", "LONG", 400.0).unwrap();
        assert_eq!(held.status, "WORKING", "{}", held.reference);

        crate::wallet_engine::toggle_circuit(&conn, "bot_q").unwrap();
        let frozen = crate::wallet_engine::dispatch_quant_order(&conn, "bot_q", "ETH-USD-PERP", "Claude", "mean reversion", "SHORT", 1.0).unwrap();
        assert_eq!(frozen.status, "REJECTED", "{}", frozen.reference);
        assert!(frozen.reference.contains("circuit_breaker"), "{}", frozen.reference);

        crate::wallet_engine::toggle_circuit(&conn, "bot_q").unwrap();
        crate::wallet_engine::set_ledger_mode(&conn, "live_signer").unwrap();
        let live = crate::wallet_engine::dispatch_quant_order(&conn, "bot_q", "ETH-USD-PERP", "Claude", "mean reversion", "SHORT", 1.0).unwrap();
        assert_eq!(live.status, "FILLED", "{}", live.reference);

        let drained: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail='hyperliquid_ws'", [], |r| r.get(0)).unwrap();
        assert!((drained - 899.0).abs() < 1e-6, "signed notional leaves the ledger: {drained}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn sentinels_seed_scan_and_remediate() {
        let home = std::env::temp_dir().join(format!("ronic-sentinel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let conn = crate::db::open(&home.join("state.db")).unwrap();
        crate::db::migrate(&conn).unwrap();
        crate::db::drop_reference_fixture(&conn, &home).unwrap();
        crate::db::seed_if_empty(&conn, &home).unwrap();

        crate::remediation_core::sentinels_ensure(&conn).unwrap();
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM sentinels", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 5);

        let note = crate::remediation_core::sentinel_scan(&conn, &home, "supabase_sentinel").unwrap();
        assert!(note.contains("healthy") || note.contains("incident_detected"), "{note}");
        let all = crate::remediation_core::sentinel_scan_all(&conn, &home).unwrap();
        assert!(all.contains("Fleet scan complete"), "{all}");
        let invalid = crate::remediation_core::run_drill(&conn, &home, 9);
        assert!(invalid.is_err(), "invalid tier must be rejected");
        let safe_remediation = crate::remediation_core::sentinel_remediate(&conn, &home, "supabase_sentinel").unwrap();
        assert!(safe_remediation.contains("No action taken") || safe_remediation.contains("Verify:"), "{safe_remediation}");
        let tiers = crate::remediation_core::tier_status(&conn, &home, crate::util::now_ms() as u64).unwrap();
        assert_eq!(tiers.len(), 4);
        let drill = crate::remediation_core::run_drill(&conn, &home, 0).unwrap();
        assert!(drill.contains("Tier 4"), "{drill}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn turn_id_survives_migrate_and_snapshot() {
        let home = std::env::temp_dir().join(format!("ronic-turn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let conn = crate::db::open(&home.join("state.db")).unwrap();
        conn.execute_batch(
            "CREATE TABLE execution_steps (
                id TEXT PRIMARY KEY,
                thread_id TEXT NOT NULL,
                role TEXT NOT NULL,
                model_used TEXT NOT NULL DEFAULT '',
                content_markdown TEXT NOT NULL DEFAULT '',
                action_type TEXT NOT NULL,
                action_payload_json TEXT NOT NULL DEFAULT '{}',
                execution_latency_ms INTEGER NOT NULL DEFAULT 0,
                created_at INTEGER NOT NULL
            );
            INSERT INTO execution_steps (id, thread_id, role, model_used, content_markdown, action_type, action_payload_json, execution_latency_ms, created_at)
            VALUES ('step_old', 'thread_turn', 'user', '', 'before the column', 'message', '{}', 0, 1);",
        )
        .unwrap();
        crate::db::migrate(&conn).unwrap();
        let stored: String = conn.query_row("SELECT turn_id FROM execution_steps WHERE id = 'step_old'", [], |row| row.get(0)).unwrap();
        assert_eq!(stored, "");
        crate::db::seed_if_empty(&conn, &home).unwrap();
        conn.execute(
            "INSERT INTO bot_profiles (id, handle, display_name, avatar, soul_markdown, primary_account_id, long_context_account_id, fallback_account_id, created_at) VALUES ('bot_turn','@turn','Turn','NW','soul','prov_ollama','prov_gemini','prov_openrouter',1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO chat_threads (id, bot_profile_id, title, status, compacted_context_capsule, is_pinned, updated_at) VALUES ('thread_turn','bot_turn','Turn','idle','',0,1)",
            [],
        )
        .unwrap();
        crate::db::kv_set(&conn, "active_thread", "thread_turn").unwrap();
        let meta = crate::snapshot::Meta { home: home.display().to_string(), heartbeat_ms: now_ms() as u64, proxy_port: 4141, ipc: vec![], unlocked: true };
        let before = crate::snapshot::load(&conn, &meta).unwrap();
        let old = before.steps.iter().find(|step| step.id == "step_old").unwrap();
        assert_eq!(old.turn_id, "");
        crate::db::insert_step_in(&conn, "thread_turn", "turn_live", "assistant", "Grok", "after", "message", &serde_json::json!({}), 1).unwrap();
        let after = crate::snapshot::load(&conn, &meta).unwrap();
        let live = after.steps.iter().find(|step| step.turn_id == "turn_live").unwrap();
        assert_eq!(live.content_markdown, "after");
        assert_eq!(after.steps.iter().filter(|step| step.thread_id == "thread_turn").count(), 2);
        let _ = std::fs::remove_dir_all(&home);
    }
}

fn fetch_btc() -> Option<String> {
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(4)).build().ok()?;
    let value: serde_json::Value = client.get("https://api.coinbase.com/v2/prices/BTC-USD/spot").send().ok()?.json().ok()?;
    let amount = value.get("data")?.get("amount")?.as_str()?;
    let number: f64 = amount.parse().ok()?;
    Some(format!("${number:.0}"))
}
