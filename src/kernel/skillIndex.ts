import type { McpServer, PluginPackage, ProfileFlag, RegistryTool, Skill } from "../types";

export const BUILTIN_TOOLS: RegistryTool[] = [
  ["list_memory", "List workspace and bot memories as short structured markdown cards."],
  ["search_memory", "Hybrid keyword + semantic search over active memory titles, body text, and graph links."],
  ["read_memory", "Read the full unclipped text and 1-hop graph links of one memory by id or title."],
  ["save_memory", "Save or update a memory. The same title updates that note and keeps its vault, file, scope, and graph links. The save rewrites a structured markdown sheet. Edit with this tool, not by rewriting the file."],
  ["forget_memory", "Invalidate and remove an outdated or incorrect memory by id or title from active recall."],
  ["curate_memory", "Add, replace, or remove one short always-on fact. A write over the cap is refused."],
  ["update_memory_graph", "Add, change, or remove one graph link without rewriting the note."],
  ["read_memory_graph", "Inspect outgoing and incoming knowledge-graph links and excerpts for an entity or memory title."],
  ["list_skills", "List the skill index for this profile."],
  ["list_providers", "List providers and their status."],
  ["list_threads", "List chat tasks."],
  ["load_skill", "Load one SKILL.md playbook for this turn."],
  ["load_skill_file", "Load one supporting reference or script as text."],
  ["skill_manage", "Propose a new or updated SKILL.md. A person approves the write."],
  ["set_task", "Update this bot's live status label and job note in Ronic OS."],
  ["send_message", "Send a short live progress update (mode='update') while working on a multi-step or background task, or your final reply (mode='final')."],
].map(([name, description]) => ({ name, description, source: "builtin", available: true, reason: "" }));

export function hostPlatform(): string {
  if (typeof navigator === "undefined") return "linux";
  const raw = `${navigator.platform} ${navigator.userAgent}`.toLowerCase();
  if (raw.includes("win")) return "windows";
  if (raw.includes("mac")) return "macos";
  return "linux";
}

export function normalizePlatform(raw: string) {
  const value = raw.trim().toLowerCase();
  if (value === "win" || value === "win32" || value === "windows") return "windows";
  if (value === "mac" || value === "osx" || value === "darwin" || value === "macos") return "macos";
  if (value === "linux") return "linux";
  return value;
}

export function sanitizeSlug(raw: string) {
  return raw.trim().replace(/^\//, "").toLowerCase().replace(/[^a-z0-9_-]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 80);
}

export function hiddenReason(platforms: string[], tools: string[], known: Set<string>) {
  if (platforms.length > 0 && !platforms.some((item) => normalizePlatform(item) === hostPlatform())) {
    return `Requires ${platforms.join(", ")}`;
  }
  const missing = tools.filter((name) => !known.has(name));
  return missing.length ? `Missing tool ${missing.join(", ")}` : "";
}

export function indexLine(slash: string, description: string, tools: string[]) {
  const command = slash.startsWith("/") ? slash : slash ? `/${slash}` : "/skill";
  const text = description.trim() || "No description";
  return tools.length ? `${command} — ${text}. Requires ${tools.join(", ")}.` : `${command} — ${text}`;
}

export function enabledFor(flags: ProfileFlag[], profileId: string) {
  return flags.some((flag) => flag.profileId === profileId && flag.enabled);
}

/**
 * For MCP servers, default to Active (true) unless explicitly turned off by the user.
 */
export function mcpEnabledFor(flags: ProfileFlag[] | undefined, profileId: string): boolean {
  if (!profileId) return true;
  if (!flags || flags.length === 0) return true;
  const flag = flags.find((f) => f.profileId === profileId);
  if (!flag) return true;
  return flag.enabled;
}

export function pluginAgentOn(plugins: PluginPackage[], pluginId: string, profileId: string) {
  return plugins.some((plugin) => plugin.id === pluginId && plugin.trust === "trusted" && enabledFor(plugin.agentEnables, profileId));
}

// A catalog skill with no row is on, matching the desktop index. Every other origin stays off until a row says on.
function skillFlagOn(skill: Skill, profileId: string) {
  const flag = skill.enables.find((item) => item.profileId === profileId);
  if (flag) return flag.enabled;
  return skill.origin === "catalog";
}

export function inIndex(skill: Skill, plugins: PluginPackage[], profileId: string) {
  if (!profileId || skill.hiddenReason) return false;
  if (!skillFlagOn(skill, profileId)) return false;
  if (skill.origin === "plugin" && !pluginAgentOn(plugins, skill.pluginId, profileId)) return false;
  return true;
}

export type SkillEquipStep =
  | { command: "toggle_plugin_agent"; id: string; profileId: string; enabled: true }
  | { command: "toggle_skill"; id: string; profileId: string; enabled: boolean };

// Turning a bundled skill on also turns its plugin on. The skill stays out of the index until both are on.
export function skillEquipChange(skill: Skill, plugins: PluginPackage[], profileId: string, enabled: boolean): { steps: SkillEquipStep[] } | { reason: string } {
  if (!profileId) return { reason: "Create a bot before turning a skill on." };
  if (!enabled) return { steps: [{ command: "toggle_skill", id: skill.id, profileId, enabled: false }] };
  if (skill.hiddenReason) return { reason: skill.hiddenReason };
  const steps: SkillEquipStep[] = [];
  if (skill.origin === "plugin") {
    const plugin = plugins.find((item) => item.id === skill.pluginId);
    if (!plugin) return { reason: "The plugin that ships this skill is not installed." };
    if (!pluginAgentOn(plugins, plugin.id, profileId)) {
      if (plugin.trust !== "trusted") return { reason: `Trust ${plugin.name} before equipping this skill.` };
      if (!plugin.hasAgent) return { reason: `${plugin.name} has no agent part, so this skill stays off.` };
      steps.push({ command: "toggle_plugin_agent", id: plugin.id, profileId, enabled: true });
    }
  }
  if (!skillFlagOn(skill, profileId)) steps.push({ command: "toggle_skill", id: skill.id, profileId, enabled: true });
  return { steps };
}

export function rebuildRegistry(plugins: PluginPackage[], servers: McpServer[], profileId = ""): RegistryTool[] {
  return [
    ...BUILTIN_TOOLS,
    ...plugins.flatMap((plugin) => plugin.tools.map((tool) => ({
      name: tool.name,
      description: tool.description,
      source: `plugin:${plugin.slug}`,
      available: false,
      reason: "No agent worker is running. The tool is declared only.",
    }))),
    ...servers.flatMap((server) => {
      const switchOff = profileId !== "" && server.enables.some((flag) => flag.profileId === profileId && !flag.enabled);
      const http = server.url.startsWith("http://") || server.url.startsWith("https://");
      const hasCommand = server.command.trim().length > 0;
      let available = false;
      let reason = "Profile switch is Active. This server has no URL or command.";
      if (switchOff) {
        reason = "Profile switch is Off.";
      } else if (server.trust !== "trusted") {
        reason = "Profile switch is Active. Trust the server before a bot can call it.";
      } else if (http || hasCommand) {
        available = true;
        reason = "Profile switch is Active. A call uses the stored credential when one is saved.";
      }
      return server.declaredTools.map((tool) => ({
        name: tool.name,
        description: tool.description,
        source: `mcp:${server.id}`,
        available,
        reason,
      }));
    }),
  ];
}

export function knownToolNames(registry: RegistryTool[]) {
  return new Set(registry.map((tool) => tool.name));
}

export function estimateTokens(text: string) {
  return Math.floor(text.length / 4);
}

export function proposedDiff(current: string, next: string) {
  const have = new Set(current.split("\n"));
  return next.split("\n").map((line) => (have.has(line) ? `  ${line}` : `+ ${line}`)).join("\n");
}

export function parseFront(body: string) {
  const text = body.trimStart();
  if (!text.startsWith("---")) return null;
  const end = text.indexOf("\n---", 3);
  if (end < 0) return null;
  const map = new Map<string, string>();
  for (const line of text.slice(3, end).split("\n")) {
    const split = line.indexOf(":");
    if (split <= 0) continue;
    map.set(line.slice(0, split).trim(), line.slice(split + 1).trim());
  }
  const list = (key: string) => (map.get(key) ?? "").replace(/^\[/, "").replace(/\]$/, "").split(",").map((item) => item.trim()).filter(Boolean);
  return {
    name: map.get("name") ?? "",
    description: map.get("description") ?? "",
    slash: map.get("slash_command") ?? "",
    tools: list("requires_tools"),
    platforms: list("platforms"),
  };
}

export function skillTemplate(slug: string) {
  return `---\nname: ${slug}\ndescription: ${slug}\nslash_command: /${slug}\nrequires_tools: []\nplatforms: [windows, macos, linux]\n---\n\n# ${slug}\n\n1. Describe the steps the agent should follow.\n`;
}
