use crate::models::{McpServer, PluginPackage, RegistryTool};

pub const BUILTINS: &[(&str, &str)] = &[
    ("list_memory", "List workspace and bot memories as short structured markdown cards."),
    ("search_memory", "Hybrid keyword + semantic search over active memory titles, body text, and graph links."),
    ("read_memory", "Read the full unclipped text and 1-hop graph links of one memory by id or title."),
    ("save_memory", "Save or update a memory. The same title updates that note and keeps its vault, file, scope, and graph links. The save rewrites a structured markdown sheet. Edit with this tool, not by rewriting the file."),
    ("forget_memory", "Invalidate and remove an outdated or incorrect memory by id or title from active recall."),
    ("curate_memory", "Add, replace, or remove one short always-on fact. A write over the cap is refused."),
    ("update_memory_graph", "Add, change, or remove one graph link without rewriting the note."),
    ("read_memory_graph", "Inspect outgoing and incoming knowledge-graph links and excerpts for an entity or memory title."),
    ("list_skills", "List the skill index for this profile."),
    ("list_providers", "List providers and their status."),
    ("list_threads", "List chat tasks."),
    ("set_task", "Record this chat's open task status (doing, blocked, waiting, done) and next step."),
    ("send_message", "Post a short progress update while working (mode='update') or finish cleanly with a final answer (mode='final')."),
    ("load_skill", "Load one SKILL.md playbook for this turn."),
    ("load_skill_file", "Load one supporting reference or script as text."),
    ("skill_manage", "Propose a new or updated SKILL.md. A person approves the write."),
];

pub fn builtin_names() -> std::collections::HashSet<String> {
    BUILTINS.iter().map(|(name, _)| (*name).to_string()).collect()
}

pub fn known_names(plugins: &[PluginPackage], servers: &[McpServer]) -> std::collections::HashSet<String> {
    let mut names = builtin_names();
    for plugin in plugins {
        for tool in &plugin.tools {
            names.insert(tool.name.clone());
        }
    }
    for server in servers {
        for tool in &server.declared_tools {
            names.insert(tool.name.clone());
        }
    }
    names
}

pub fn assemble(plugins: &[PluginPackage], servers: &[McpServer], profile_id: &str) -> Vec<RegistryTool> {
    let mut tools = Vec::new();
    for (name, description) in BUILTINS {
        tools.push(RegistryTool {
            name: (*name).into(),
            description: (*description).into(),
            source: "builtin".into(),
            available: true,
            reason: String::new(),
        });
    }
    for plugin in plugins {
        for tool in &plugin.tools {
            tools.push(RegistryTool {
                name: tool.name.clone(),
                description: tool.description.clone(),
                source: format!("plugin:{}", plugin.slug),
                available: false,
                reason: "No agent worker is running. The tool is declared only.".into(),
            });
        }
    }
    for server in servers {
        let switch_off = !profile_id.is_empty() && server.enables.iter().any(|flag| flag.profile_id == profile_id && !flag.enabled);
        let (available, reason) = if switch_off {
            (false, "Profile switch is Off.")
        } else if server.trust != "trusted" {
            (false, "Profile switch is Active. Trust the server before a bot can call it.")
        } else if server.url.starts_with("http") || !server.command.trim().is_empty() {
            (true, "Profile switch is Active. A call uses the stored credential when one is saved.")
        } else {
            (false, "Profile switch is Active. This server has no URL or command.")
        };
        for tool in &server.declared_tools {
            tools.push(RegistryTool {
                name: tool.name.clone(),
                description: tool.description.clone(),
                source: format!("mcp:{}", server.id),
                available,
                reason: reason.into(),
            });
        }
    }
    tools
}
