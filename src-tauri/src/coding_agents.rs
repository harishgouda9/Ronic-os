use crate::db::{self, kv_get, kv_set};
use crate::error::{err, Result};
use crate::models::Settings;
use crate::util::{nid, user_home, windows_bin_candidates};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

const LAUNCHERS_KEY: &str = "coding_agent_launchers";

struct Preset {
    id: &'static str,
    label: &'static str,
    commands: &'static [&'static str],
    acp_args: Option<&'static [&'static str]>,
}

const PRESETS: &[Preset] = &[
    Preset {
        id: "claude",
        label: "Claude Code CLI",
        commands: &["claude"],
        acp_args: None,
    },
    Preset {
        id: "codex",
        label: "Codex CLI",
        commands: &["codex"],
        acp_args: None,
    },
    Preset {
        id: "opencode",
        label: "OpenCode CLI",
        commands: &["opencode"],
        acp_args: None,
    },
    Preset {
        id: "gemini",
        label: "Gemini CLI",
        commands: &["agy", "gemini"],
        acp_args: None,
    },
    Preset {
        id: "aider",
        label: "Aider",
        commands: &["aider"],
        acp_args: None,
    },
    Preset {
        id: "cursor",
        label: "Cursor Agent",
        commands: &["cursor-agent"],
        acp_args: Some(&["acp"]),
    },
    Preset {
        id: "vscode",
        label: "VS Code / GitHub Copilot",
        commands: &["copilot"],
        acp_args: Some(&["--acp", "--stdio"]),
    },
    Preset {
        id: "qwen",
        label: "Qwen Code",
        commands: &["qwen"],
        acp_args: Some(&["--acp"]),
    },
    Preset {
        id: "kilo",
        label: "Kilo Code",
        commands: &["kilo"],
        acp_args: Some(&["acp"]),
    },
    Preset {
        id: "vibe",
        label: "Mistral Vibe",
        commands: &["vibe-acp"],
        acp_args: Some(&[]),
    },
];

#[derive(Deserialize, Serialize)]
struct Launcher {
    #[serde(default)]
    id: String,
    #[serde(default)]
    label: String,
    executable: String,
    #[serde(default)]
    args: Vec<String>,
}

pub(crate) struct Agent {
    pub id: String,
    pub label: String,
    pub program: String,
    pub acp: bool,
    pub args: Vec<String>,
    custom: bool,
    configured: bool,
    command: String,
}

impl Agent {
    pub fn syncs_context(&self) -> bool {
        !self.acp || matches!(self.id.as_str(), "cursor" | "vscode")
    }

    pub fn ready(&self) -> bool {
        is_program(Path::new(&self.program))
    }

    pub fn require_ready(&self) -> Result<()> {
        if self.ready() {
            return Ok(());
        }
        let hint = if self.custom {
            "Update its executable in Coding Agents settings.".to_string()
        } else {
            format!(
                "Install `{}` and sign in, or set its executable in Coding Agents settings.",
                self.command
            )
        };
        Err(err(format!("{} is unavailable. {hint}", self.label)))
    }

    pub fn info(&self, desktop: bool) -> Value {
        let mut info = json!({
            "id": self.id, "label": self.label, "protocol": if self.acp { "acp" } else { "cli" },
            "ready": self.ready(), "custom": self.custom, "command": self.command,
        });
        if desktop {
            info["executable"] = json!(self.program);
            info["args"] = json!(self.args);
            info["configured"] = json!(self.configured);
            info["syncsContext"] = json!(self.syncs_context());
        }
        info
    }
}

fn launchers(conn: &Connection) -> Result<Vec<Launcher>> {
    kv_get(conn, LAUNCHERS_KEY)?
        .map(|saved| serde_json::from_str(&saved).map_err(Into::into))
        .unwrap_or_else(|| Ok(Vec::new()))
}

pub(crate) fn catalog(conn: &Connection) -> Result<Vec<Agent>> {
    let settings = db::settings_of(conn)?;
    let mut saved = launchers(conn)?;
    let mut agents = Vec::new();
    for preset in PRESETS {
        let configured = saved
            .iter()
            .position(|item| item.id == preset.id)
            .map(|index| saved.remove(index));
        let program = configured
            .as_ref()
            .map(|item| item.executable.clone())
            .unwrap_or_else(|| detect(preset, &settings));
        agents.push(Agent {
            id: preset.id.into(),
            label: preset.label.into(),
            program,
            acp: preset.acp_args.is_some(),
            args: preset
                .acp_args
                .unwrap_or_default()
                .iter()
                .map(|arg| (*arg).into())
                .collect(),
            custom: false,
            configured: configured.is_some(),
            command: preset.commands[0].into(),
        });
    }
    agents.extend(saved.into_iter().map(|item| Agent {
        id: item.id,
        label: item.label,
        program: item.executable,
        acp: true,
        args: item.args,
        custom: true,
        configured: true,
        command: String::new(),
    }));
    Ok(agents)
}

pub(crate) fn selected<'a>(agents: &'a [Agent], saved: &str) -> Option<&'a Agent> {
    agents
        .iter()
        .find(|item| item.id == saved)
        .or_else(|| agents.iter().find(|item| item.ready()))
        .or_else(|| agents.first())
}

pub(crate) fn lookup<'a>(agents: &'a [Agent], id: &str) -> Result<&'a Agent> {
    agents
        .iter()
        .find(|item| item.id.eq_ignore_ascii_case(id))
        .ok_or_else(|| {
            err(format!(
                "Unknown coding agent `{id}`. Choose an ID from the coding agent list."
            ))
        })
}

pub(crate) fn save(conn: &Connection, id: &str, raw: &str) -> Result<String> {
    let mut launcher: Launcher = serde_json::from_str(raw)
        .map_err(|_| err("Enter a coding agent executable and its arguments."))?;
    let mut saved = launchers(conn)?;
    let existing = saved.iter().position(|item| item.id == id);
    let preset = PRESETS.iter().find(|item| item.id == id);
    if !id.is_empty() && existing.is_none() && preset.is_none() {
        return Err(err("This coding agent no longer exists."));
    }
    launcher.executable = launcher.executable.trim().into();
    if !is_program(Path::new(&launcher.executable)) {
        return Err(err(
            "Executable must be an absolute path to a local executable file.",
        ));
    }
    if preset.is_some() {
        launcher.label.clear();
        launcher.args.clear();
    } else {
        launcher.label = launcher.label.trim().into();
        if launcher.label.is_empty()
            || launcher.label.chars().count() > 60
            || launcher.label.chars().any(char::is_control)
        {
            return Err(err("Enter an agent name of up to 60 characters."));
        }
        if launcher.args.len() > 32
            || launcher
                .args
                .iter()
                .any(|arg| arg.len() > 1024 || arg.contains(['\0', '\r', '\n']))
        {
            return Err(err(
                "Use up to 32 arguments with at most 1024 bytes each, one argument per line.",
            ));
        }
    }
    launcher.id = if id.is_empty() {
        nid("custom")
    } else {
        id.into()
    };
    let id = launcher.id.clone();
    if let Some(index) = existing {
        saved[index] = launcher;
    } else {
        saved.push(launcher);
    }
    kv_set(conn, LAUNCHERS_KEY, &serde_json::to_string(&saved)?)?;
    Ok(id)
}

pub(crate) fn remove(conn: &Connection, id: &str) -> Result<()> {
    let mut saved = launchers(conn)?;
    saved.retain(|item| item.id != id);
    kv_set(conn, LAUNCHERS_KEY, &serde_json::to_string(&saved)?)
}

fn is_program(path: &Path) -> bool {
    if !path.is_absolute() || !path.is_file() {
        return false;
    }
    #[cfg(windows)]
    return path
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            matches!(
                ext.to_ascii_lowercase().as_str(),
                "exe" | "com" | "cmd" | "bat"
            )
        });
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        path.metadata()
            .is_ok_and(|meta| meta.permissions().mode() & 0o111 != 0)
    }
}

fn detect(preset: &Preset, settings: &Settings) -> String {
    let configured = match preset.id {
        "claude" => &settings.claude_path,
        "codex" => &settings.codex_path,
        "opencode" => &settings.opencode_path,
        "gemini" => &settings.gemini_path,
        "aider" => &settings.aider_path,
        _ => "",
    }
    .trim();
    if is_program(Path::new(configured)) {
        return configured.into();
    }
    preset
        .commands
        .iter()
        .find_map(|name| {
            let mut dirs = Vec::new();
            if preset.id == "cursor" {
                let home = user_home();
                dirs.extend([home.join(".cursor/bin"), home.join(".local/bin")]);
                if let Some(local) = std::env::var_os("LOCALAPPDATA") {
                    let local = PathBuf::from(local);
                    dirs.extend([
                        local.join("cursor-agent"),
                        local.join("Programs/cursor-agent"),
                    ]);
                }
            }
            if let Some(path) = std::env::var_os("PATH") {
                dirs.extend(std::env::split_paths(&path).filter(|dir| dir.is_absolute()));
            }
            let names = if cfg!(windows) {
                vec![
                    format!("{name}.exe"),
                    format!("{name}.cmd"),
                    format!("{name}.bat"),
                ]
            } else {
                vec![name.to_string()]
            };
            dirs.iter()
                .flat_map(|dir| names.iter().map(move |name| dir.join(name)))
                .chain(windows_bin_candidates(name))
                .find(|path| is_program(path))
                .map(|path| path.to_string_lossy().into_owned())
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_and_resolves_custom_agents_and_preset_overrides() {
        let conn = Connection::open_in_memory().unwrap();
        db::migrate(&conn).unwrap();
        let executable = std::env::current_exe().unwrap();
        let raw = json!({"label": "My adapter", "executable": executable, "args": ["--acp", "argument with spaces"]}).to_string();
        let id = save(&conn, "", &raw).unwrap();
        save(&conn, "cursor", &raw).unwrap();
        let agents = catalog(&conn).unwrap();
        let custom = lookup(&agents, &id).unwrap();
        assert!(custom.ready() && custom.acp);
        assert_eq!(selected(&agents, &id).unwrap().label, "My adapter");
        assert_eq!(custom.args, ["--acp", "argument with spaces"]);
        assert!(custom.info(false).get("executable").is_none());
        assert_eq!(lookup(&agents, "cursor").unwrap().args, ["acp"]);
        assert_eq!(
            lookup(&agents, "vscode").unwrap().args,
            ["--acp", "--stdio"]
        );
        assert!(save(
            &conn,
            "",
            r#"{"label":"Untrusted path","executable":"relative.cmd"}"#
        )
        .is_err());
        assert!(save(&conn, "unknown", &raw).is_err());
        remove(&conn, &id).unwrap();
        assert!(lookup(&catalog(&conn).unwrap(), &id).is_err());
    }
}
