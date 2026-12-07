import type {
  BotProfile,
  ChatThread,
  CommandResult,
  MemoryEngine,
  MemoryItem,
  MemoryRoute,
  Policy,
  ProviderType,
  Snapshot,
  Step,
  WalletTx,
  WfNode,
  Workflow,
} from "../types";
import { completeChat, hasStoredSecret, openSite, pingProvider, probeModel, rememberSecret, type ChatMessage, type Effort } from "./liveChat";
import { composerModelFor, modelById } from "./modelPrefs";
import { installCatalog, installMcp, installPlugin, installSkillFromMarket, installSkillFromUrl, connectMcp, proposeSkill, removeMcp, removePlugin, removeSkill, resolveProposal, saveMcp, savePlugin, saveSkill, toggleMcp, togglePluginAgent, togglePluginDesktop, toggleSkill, trustMcp, trustPlugin } from "./capabilityState";
import { ensurePrebuilt } from "./prebuiltSkills";
import { inIndex, rebuildRegistry } from "./skillIndex";
import { findCatalogMcp, MARKETPLACE_CATALOG } from "./marketplaceCatalog";
import { applyCurate, applyWorkspaceTool, parseToolFence, workspaceSystem, type ToolBag } from "./workspaceTools";
import { assignManager, clarifiedDelegationGoal, executionCommitment, frictionReason, normalizeModelLanes, planDelegation, type PlanBot, type PlanGroup } from "./chiefDelegation";
import { dedupMemoryList, exportVaultBundle, parseImportPreview, redactText, type InlineImportFile } from "./memoryPortability";
import { normalizeUpdateSettings } from "../updates/feed";
import { workflowDependencies, workflowOrder } from "./workflowGraph";

function quickQuestion(text: string) {
  const value = text.trim();
  if (!value || value.length > 240 || value.startsWith("/")) return false;
  const lower = value.toLowerCase();
  const taskPattern = /mcp|composio|skill|plugin|file|folder|command|run |check |list |connect|install|open |read |write |remember|search|wallet|browser|page|diff|git |npm|cargo|continue|resume|proceed|finish|complete|fix|debug|solve|implement|refactor|explain|summarize|earlier|previous|context|task|step|code|bug|error|update|edit|patch|build|work|status|test|start|show|look|see|find|help|do it|try|please|again/;
  if (taskPattern.test(lower)) return false;
  return lower.includes("model")
    || lower.includes("who are you")
    || lower.includes("what is your name")
    || /^(hi|hello|hey|howdy|yo|sup|greetings)\b/.test(lower);
}

const DEMO_MEMORY_IDS = new Set(["mem_101", "mem_102", "mem_103", "mem_104"]);
const DEMO_MEMORY_TITLES = new Set([
  "Core Desktop & Database Stack",
  "Supercharge (Harness²) Auto-Trigger Rule",
  "Wallet Policy & Hyperliquid Builder Rebate",
  "UI Design System Preference",
]);

const KEY = "ronicos.browser.v6";
const LEGACY_KEYS = [
  "omniworkspace.browser.v1",
  "omniworkspace.browser.v2",
  "omniworkspace.browser.v3",
  "omniworkspace.browser.v4",
  "omniworkspace.browser.v5",
  "omniworkspace.browser.v6",
];
let skipGate = false;
const FLEET: Array<[string, string, string]> = [
  ["sentry_sentinel", "Sentry-Sentinel", "Local error surfaces (repair log, error threads)"],
  ["supabase_sentinel", "Supabase-Sentinel", "Stuck runs stand in for slow queries"],
  ["vercel_sentinel", "Vercel-Sentinel", "Release channel drift"],
  ["github_sentinel", "GitHub-Sentinel", "Local git checkout (stale lock only)"],
  ["middleware_sentinel", "Middleware / API Sentinel", "MCP server error registry"],
];
let previewPin = "";
let state: Snapshot = load();

function referenceFixture(snap: Snapshot): boolean {
  const balances = JSON.stringify(snap.balances ?? []);
  if (/1,240\.50|1240\.5|18,500|18500|4821|SOL-PERP/.test(balances)) return true;
  const crypto = (snap.balances ?? []).find((row) => row.rail === "crypto_x402");
  const inr = (snap.balances ?? []).find((row) => row.rail === "razorpay_upi");
  if (crypto && Math.abs(Number(crypto.nativeValue) - 1240.5) < 0.02) return true;
  if (inr && Math.abs(Number(inr.nativeValue) - 18500) < 1) return true;
  const ids = new Set([
    ...(snap.profiles ?? []).map((item) => item.id),
    ...(snap.threads ?? []).map((item) => item.id),
    ...(snap.workflows ?? []).map((item) => item.id),
    ...(snap.positions ?? []).map((item) => item.symbol),
  ]);
  for (const id of ["bot_fullstack", "bot_quant", "bot_grok", "bot_muse", "bot_dots", "thread_auth", "wf_market", "SOL-PERP"]) {
    if (ids.has(id)) return true;
  }
  if (snap.settings?.plan === "Pro Workstation") return true;
  return (snap.settings?.ghostRunners ?? []).some((name) => /Quant-Trader|Grokbot-Scout/.test(name));
}

function load(): Snapshot {
  try {
    localStorage.removeItem("ronicos.browser.v1");
    localStorage.removeItem("ronicos.browser.v2");
    localStorage.removeItem("ronicos.browser.v3");
    localStorage.removeItem("ronicos.browser.v4");
    localStorage.removeItem("ronicos.browser.v5");
    let raw = localStorage.getItem(KEY);
    if (!raw) {
      // Pre-rename fallback: adopt the newest legacy omniworkspace snapshot so
      // browser users keep their workspace across the product rename.
      for (const legacyKey of [...LEGACY_KEYS].reverse()) {
        const legacyRaw = localStorage.getItem(legacyKey);
        if (legacyRaw) {
          raw = legacyRaw;
          break;
        }
      }
    }
    if (raw) {
      const parsed = JSON.parse(raw) as Snapshot;
      if (!referenceFixture(parsed)) {
        const repaired = repair(parsed);
        localStorage.setItem(KEY, JSON.stringify(repaired));
        for (const legacyKey of LEGACY_KEYS) localStorage.removeItem(legacyKey);
        return repaired;
      }
      localStorage.removeItem(KEY);
    }
    for (const legacyKey of LEGACY_KEYS) localStorage.removeItem(legacyKey);
  } catch {
    localStorage.removeItem(KEY);
  }
  const snap = seed();
  ensurePrebuilt(snap);
  ensureRepairFleet(snap);
  return snap;
}

function repair(snap: Snapshot): Snapshot {
  const fresh = seed();
  if (!Array.isArray(snap.memoryEngines) || snap.memoryEngines.length === 0) snap.memoryEngines = fresh.memoryEngines;
  if (!snap.memoryRoute) snap.memoryRoute = fresh.memoryRoute;
  if (!Array.isArray(snap.memoryRoutes) || snap.memoryRoutes.length === 0) snap.memoryRoutes = fresh.memoryRoutes;
  if (!Array.isArray(snap.botGroups)) snap.botGroups = [];
  if (typeof snap.chiefBotId !== "string") snap.chiefBotId = "";
  if (snap.teamReports == null || typeof snap.teamReports !== "object" || Array.isArray(snap.teamReports)) snap.teamReports = null;
  if (!Array.isArray(snap.delegationContracts)) snap.delegationContracts = [];
  if (!Array.isArray(snap.delegationReports)) snap.delegationReports = [];
  if (!Array.isArray(snap.gatewayAudits)) snap.gatewayAudits = [];
  if (!Array.isArray(snap.botAllowances)) snap.botAllowances = [];
  if (!Array.isArray(snap.fleetLogs)) snap.fleetLogs = [];
  if (!Array.isArray(snap.quantOrders)) snap.quantOrders = [];
  if (!Array.isArray(snap.workflows)) snap.workflows = [];
  if (!Array.isArray(snap.workflowRuns)) snap.workflowRuns = [];
  snap.workflows = snap.workflows.map((workflow) => ({ ...workflow, scheduleEnabled: workflow.scheduleEnabled !== false, lastFiredAt: workflow.lastFiredAt ?? 0 }));
  if (!Array.isArray(snap.connectedWallets)) snap.connectedWallets = [];
  if (!Array.isArray(snap.sentinels)) snap.sentinels = [];
  if (!Array.isArray(snap.sentinelEvents)) snap.sentinelEvents = [];
  if (!Array.isArray(snap.tierStatus)) snap.tierStatus = [];
  if (!Array.isArray(snap.remediation)) snap.remediation = [];
  if (!Array.isArray(snap.shadowBackups)) snap.shadowBackups = [];
  if (!Array.isArray(snap.processes)) snap.processes = [];
  if (!snap.license) snap.license = fresh.license;
  if (typeof snap.ledgerMode !== "string") snap.ledgerMode = fresh.ledgerMode;
  // The preview PIN lives in memory only. A reloaded page does not still have it.
  snap.walletPinSet = Boolean(previewPin);
  if (!Array.isArray(snap.profiles) || snap.profiles.length === 0) {
    snap.profiles = fresh.profiles;
    snap.activeProfileId = fresh.activeProfileId;
  }
  if (!Array.isArray(snap.threads) || snap.threads.length === 0) {
    snap.threads = fresh.threads;
    snap.activeThreadId = fresh.activeThreadId;
  }
  if (!Array.isArray(snap.memories)) snap.memories = [];
  if (!Array.isArray(snap.curated)) snap.curated = [];
  snap.memories = snap.memories.filter((memory) => !(DEMO_MEMORY_IDS.has(memory.id) && DEMO_MEMORY_TITLES.has(memory.title)));
  for (const memory of snap.memories) {
    if (!Array.isArray(memory.syncedEngines)) memory.syncedEngines = [];
  }
  snap.profiles = snap.profiles.map((profile) => makeProfile(profile));
  if (snap.chiefBotId && !snap.profiles.some((bot) => bot.id === snap.chiefBotId)) snap.chiefBotId = "";
  snap.threads = snap.threads.map((thread) => makeThread(thread));
  if (!Array.isArray(snap.plugins)) snap.plugins = [];
  if (!Array.isArray(snap.mcpServers)) snap.mcpServers = [];
  if (!Array.isArray(snap.skillProposals)) snap.skillProposals = [];
  if (!Array.isArray(snap.skills) || snap.skills.some((skill) => !skill.origin)) snap.skills = [];
  if (!Array.isArray(snap.registry) || snap.registry.length === 0) snap.registry = rebuildRegistry(snap.plugins, snap.mcpServers, snap.activeProfileId);
  if (typeof snap.skillIndexDelta !== "string") snap.skillIndexDelta = "";
  if (!Array.isArray(snap.providers)) snap.providers = [];
  for (const provider of fresh.providers) {
    if (!snap.providers.some((item) => item.id === provider.id)) snap.providers.push(provider);
  }
  for (const provider of snap.providers) {
    const kept = hasStoredSecret(provider.id);
    if (provider.hasSecret && !kept) {
      provider.hasSecret = false;
      provider.healthDetail = "Needs an API key. Paste it again. The previous preview did not keep the key.";
      continue;
    }
    if (!kept && (provider.healthDetail.startsWith("Connected") || provider.healthDetail.startsWith("Web Session"))) {
      provider.healthDetail = provider.providerType === "byok_api"
        ? "Needs an API key."
        : "Not signed in. Open the site from the icon dock, or paste an API key to chat here.";
    }
  }
  const keyedIds = snap.providers.filter((provider) => provider.hasSecret || hasStoredSecret(provider.id)).map((provider) => provider.id);
  snap.profiles = snap.profiles.map((profile) => {
    const lanes = normalizeModelLanes(profile, keyedIds);
    return { ...profile, ...lanes };
  });
  ensurePrebuilt(snap);
  adoptMem0(snap);
  snap.settings = normalizeUpdateSettings({ ...fresh.settings, ...(snap.settings ?? {}) });
  ensureRepairFleet(snap);
  return snap;
}

function save() {
  localStorage.setItem(KEY, JSON.stringify(state));
}

function ok(toast: string | null = null, payload?: unknown): CommandResult {
  ensurePrebuilt(state);
  adoptMem0(state);
  save();
  return payload === undefined ? { snapshot: structuredClone(state), toast } : { snapshot: structuredClone(state), toast, payload };
}

// The chat screen only sees a snapshot when a command returns. Yield once so
// the plan card paints while the model request is still open.
async function showLivePreview() {
  save();
  const { useRonic } = await import("../store");
  if (!useRonic.getState().snap) return;
  useRonic.setState({ snap: structuredClone(state) });
}

let scanShortcutChecked = false;
function isPreviewSecurityScan(prompt: string) {
  const lower = prompt.trim().toLowerCase().replace(/[.!]+$/g, "");
  return lower === "security" || lower === "security scan" || lower === "security audit" || lower === "scan for secrets" || lower === "run a security scan" || lower === "run security audit";
}

function previewSecurityScan(prompt: string) {
  if (!scanShortcutChecked) {
    scanShortcutChecked = true;
    const task = "Reverse engineer the auth module, run a security audit, and refactor the middleware";
    if (isPreviewSecurityScan(task) || !isPreviewSecurityScan("security audit")) {
      throw new Error("preview security shortcut self-check failed");
    }
  }
  return isPreviewSecurityScan(prompt);
}

function nid(prefix: string) {
  return `${prefix}_${Date.now().toString(16)}${Math.floor(Math.random() * 9999).toString(16)}`;
}

function workflowYaml(workflow: Workflow): string {
  const quote = (value: string) => JSON.stringify(value ?? "");
  const lines = [`id: ${quote(workflow.id)}`, `name: ${quote(workflow.name)}`, `status: ${quote(workflow.currentStatus)}`];
  if (workflow.pausedAtNodeId) lines.push(`paused_at: ${quote(workflow.pausedAtNodeId)}`);
  lines.push("triggers:", ...workflow.triggers.map((trigger) => `  - ${quote(trigger)}`), "nodes:");
  for (const node of workflow.nodes) {
    lines.push(
      `  - id: ${quote(node.id)}`,
      `    name: ${quote(node.name)}`,
      `    kind: ${quote(node.kind)}`,
      `    bot: ${quote(node.botProfile)}`,
      `    model: ${quote(node.model)}`,
      `    status: ${quote(node.status)}`,
      `    latency_ms: ${node.latencyMs}`,
      `    prompt: ${quote(node.prompt)}`,
    );
    if (node.dependsOn !== undefined) lines.push(`    depends_on: ${JSON.stringify(node.dependsOn)}`);
    if (node.skillIds?.length) lines.push(`    skills: ${JSON.stringify(node.skillIds)}`);
    if (node.pluginIds?.length) lines.push(`    plugins: ${JSON.stringify(node.pluginIds)}`);
    if (node.mcpServerIds?.length) lines.push(`    mcps: ${JSON.stringify(node.mcpServerIds)}`);
    if (node.subscriptionPlan?.trim()) lines.push(`    subscription_plan: ${quote(node.subscriptionPlan.trim())}`);
    if (node.customModelProvider && (node.customModelProvider.providerId?.trim() || node.customModelProvider.endpoint?.trim() || node.customModelProvider.customModel?.trim())) {
      lines.push(`    custom_provider: ${JSON.stringify({ providerId: node.customModelProvider.providerId || "", endpoint: node.customModelProvider.endpoint || "", apiKey: "", customModel: node.customModelProvider.customModel || "" })}`);
    }
  }
  const checkpoint = Object.entries(workflow.checkpoint ?? {});
  if (checkpoint.length) {
    lines.push("checkpoint:", ...checkpoint.map(([id, output]) => `  ${quote(id)}: ${quote(String(output))}`));
  }
  return `${lines.join("\n")}\n`;
}

function touchWorkflow(workflow: Workflow) {
  workflow.yamlSource = workflowYaml(workflow);
  workflow.updatedAt = Date.now();
}

function parseWorkflowYaml(source: string): Pick<Workflow, "name" | "nodes" | "triggers" | "currentStatus" | "pausedAtNodeId"> {
  if (source.length > 1_000_000) throw new Error("Workflow YAML is too large (1 MB limit).");
  const scalar = (raw: string) => {
    const text = raw.trim();
    if (!text.startsWith('"')) return text;
    try { return JSON.parse(text) as string; } catch { throw new Error("Invalid quoted YAML value."); }
  };
  let name = "Imported workflow";
  let currentStatus = "idle";
  let pausedAtNodeId: string | null = null;
  let section = "";
  const triggers: string[] = [];
  const nodes: WfNode[] = [];
  let current: WfNode | null = null;
  for (const line of source.split(/\r?\n/)) {
    if (!line.trim() || line.trim().startsWith("#")) continue;
    const item = line.match(/^\s*- id:\s*(.*)$/);
    if (item) {
      section = "nodes";
      current = { id: scalar(item[1]), name: "", kind: "bot_action", botProfile: "", model: "", prompt: "", status: "pending", latencyMs: 0 };
      nodes.push(current);
      continue;
    }
    if (section === "triggers" && /^\s+- /.test(line)) {
      triggers.push(scalar(line.trim().slice(2)));
      continue;
    }
    const pair = line.trim().match(/^([^:]+):\s*(.*)$/);
    if (!pair) continue;
    const [, key, raw] = pair;
    if (line.startsWith(" ") || line.startsWith("\t")) {
      if (section !== "nodes" || !current) continue;
      const value = scalar(raw);
      if (key === "name") current.name = value;
      else if (key === "kind") current.kind = value;
      else if (key === "bot") current.botProfile = value;
      else if (key === "model") current.model = value;
      else if (key === "status" && (value === "pending" || value === "running" || value === "paused" || value === "error" || value === "done")) current.status = value;
      else if (key === "prompt") current.prompt = value;
      else if (key === "latency_ms") current.latencyMs = Number(value) || 0;
      else if (key === "depends_on") {
        const dependencies: unknown = JSON.parse(raw.trim());
        if (!Array.isArray(dependencies) || !dependencies.every((item) => typeof item === "string")) {
          throw new Error("depends_on must be a JSON string array.");
        }
        current.dependsOn = dependencies;
      }
      else if (key === "skills" || key === "plugins" || key === "mcps") {
        try {
          const arr = JSON.parse(raw.trim());
          if (Array.isArray(arr)) {
            const list = arr.map(String).filter(Boolean);
            if (list.length) {
              if (key === "skills") current.skillIds = list;
              else if (key === "plugins") current.pluginIds = list;
              else current.mcpServerIds = list;
            }
          }
        } catch {
          throw new Error(`Invalid ${key} JSON array in workflow YAML.`);
        }
      } else if (key === "subscription_plan") {
        if (value.trim()) current.subscriptionPlan = value.trim();
      } else if (key === "custom_provider") {
        try {
          const obj = JSON.parse(raw.trim()) as Record<string, unknown>;
          current.customModelProvider = {
            providerId: String(obj.providerId ?? ""),
            endpoint: String(obj.endpoint ?? ""),
            apiKey: String(obj.apiKey ?? ""),
            customModel: String(obj.customModel ?? ""),
          };
        } catch {
          throw new Error("Invalid custom_provider JSON object in workflow YAML.");
        }
      }
      continue;
    }
    if (key === "name") name = scalar(raw);
    else if (key === "status") currentStatus = scalar(raw);
    else if (key === "paused_at") pausedAtNodeId = scalar(raw);
    else if (key === "triggers" || key === "nodes" || key === "checkpoint") section = key;
  }
  workflowOrder(nodes);
  for (const node of nodes) if (!node.name) node.name = node.id;
  if (pausedAtNodeId && !nodes.some((node) => node.id === pausedAtNodeId)) throw new Error("paused_at must refer to a workflow step.");
  return { name, nodes, triggers, currentStatus, pausedAtNodeId };
}

const STUCK_MS = 120_000;

function ensureRepairFleet(snap: Snapshot) {
  if (!Array.isArray(snap.sentinelEvents)) snap.sentinelEvents = [];
  if (!Array.isArray(snap.remediation)) snap.remediation = [];
  if (!Array.isArray(snap.shadowBackups)) snap.shadowBackups = [];
  if (!Array.isArray(snap.sentinels) || snap.sentinels.length === 0) {
    snap.sentinels = FLEET.map(([id, name, source]) => ({
      id, name, source, status: "healthy", severity: "info", acknowledged: false, lastScan: 0, finding: "", stagedFix: "",
    }));
  } else {
    for (const [id, name, source] of FLEET) {
      const row = snap.sentinels.find((item) => item.id === id);
      if (row) {
        row.name = name;
        row.source = source;
      }
    }
  }
  if (!Array.isArray(snap.tierStatus) || snap.tierStatus.length === 0) {
    const hotpatch = snap.settings?.hotpatchEnabled !== false;
    snap.tierStatus = [
      { tier: 1, name: "Anti-hang watchdog", title: "Anti-Hang & WAL Unlocker", detail: "Releases chat runs that have not moved for 120 seconds. A live reply is left alone.", status: "idle", badge: "preview", repairCount: 0, lastRunAt: 0 },
      { tier: 2, name: "Selector auto-healer", title: "Selector Auto-Recovery", detail: "Re-resolves stale control ids. The preview has no CDP session.", status: "idle", badge: "no CDP session yet", repairCount: 0, lastRunAt: 0 },
      { tier: 3, name: "Shadow-git rollback", title: "1-Click Atomic Rollback", detail: "File checkpoints are written by the desktop shell.", status: "idle", badge: "desktop only", repairCount: 0, lastRunAt: 0 },
      { tier: 4, name: "Script auto-patcher", title: "Recursive Script Patcher", detail: "Repairs trailing-comma JSON on disk. The preview does not rewrite files.", status: hotpatch ? "ok" : "off", badge: hotpatch ? "preview" : "disabled in settings", repairCount: 0, lastRunAt: 0 },
    ];
  }
}

function pushRepair(tier: number, faultType: string, target: string, action: string, status: string) {
  state.remediation.unshift({
    id: nid("rem"), tier, faultType, targetComponent: target, actionTaken: action, recoveryDurationMs: 1, status, createdAt: Date.now(),
  });
  state.remediation = state.remediation.slice(0, 40);
}

function pushSentinelEvent(sentinelId: string, message: string) {
  state.sentinelEvents.unshift({ id: nid("sev"), sentinelId, message, createdAt: Date.now() });
  state.sentinelEvents = state.sentinelEvents.slice(0, 40);
}

function releaseStuckThreads() {
  const cutoff = Date.now() - STUCK_MS;
  let released = 0;
  for (const thread of state.threads) {
    if (thread.status !== "running") continue;
    if (thread.updatedAt >= cutoff) continue;
    thread.status = "idle";
    thread.updatedAt = Date.now();
    released += 1;
  }
  return released;
}

function sentinelVerdict(id: string) {
  const day = Date.now() - 86_400_000;
  if (id === "sentry_sentinel") {
    const errored = state.threads.filter((thread) => thread.status === "error").length;
    const backlog = state.remediation.filter((row) => row.createdAt > day && (row.status === "failed" || row.status === "error")).length;
    if (errored + backlog > 0) {
      return { status: "incident_detected", severity: "warn", finding: `${errored} errored thread(s) and ${backlog} failed repair ${backlog === 1 ? "entry" : "entries"} in the last 24h.`, stagedFix: "Reset errored threads to idle, then scan again." };
    }
    return { status: "healthy", severity: "info", finding: "No errored threads or failed repairs in the last 24h.", stagedFix: "" };
  }
  if (id === "supabase_sentinel") {
    const cutoff = Date.now() - STUCK_MS;
    const stuck = state.threads.filter((thread) => thread.status === "running" && thread.updatedAt < cutoff).length;
    if (stuck > 0) {
      return { status: "incident_detected", severity: "error", finding: `${stuck} run(s) stuck longer than 120s.`, stagedFix: "Release stuck runs, then re-scan. A reply updated in the last 120s is left alone." };
    }
    return { status: "healthy", severity: "info", finding: "No stuck runs.", stagedFix: "" };
  }
  if (id === "vercel_sentinel") {
    const available = state.settings.availableVersion?.trim() ?? "";
    if (available && available !== state.settings.version) {
      return { status: "incident_detected", severity: "warn", finding: `Deployment drift: ${available} is available, local build is ${state.settings.version}.`, stagedFix: "Review the release, then update from Settings. No unattended release is attempted." };
    }
    return { status: "healthy", severity: "info", finding: `Build ${state.settings.version} is current on the ${state.settings.updateChannel} channel.`, stagedFix: "" };
  }
  if (id === "github_sentinel") {
    return { status: "watching", severity: "info", finding: "Git drift is checked by the desktop shell. This preview has no checkout.", stagedFix: "" };
  }
  const failing = (state.mcpServers ?? []).filter((server) => server.lastError);
  if (failing.length === 0) {
    return { status: "healthy", severity: "info", finding: "No MCP channels are reporting errors.", stagedFix: "" };
  }
  return { status: "incident_detected", severity: "warn", finding: `${failing.length} channel(s) reporting errors: ${failing.map((server) => server.name).join(", ")}.`, stagedFix: "Inspect the channel on the MCP mesh screen. This preview will not clear the error for you." };
}

function applySentinelScan(id: string) {
  const row = state.sentinels.find((item) => item.id === id);
  if (!row) throw new Error("unknown sentinel");
  const next = sentinelVerdict(id);
  if (next.status !== "incident_detected" || next.finding !== row.finding) row.acknowledged = false;
  row.status = next.status;
  row.severity = next.severity;
  row.finding = next.finding;
  row.stagedFix = next.stagedFix;
  row.lastScan = Date.now();
  pushSentinelEvent(id, `[${row.name}] scan → ${row.status} [${row.severity}]: ${row.finding}`);
  return `${row.name} scan complete: ${row.status}. ${row.finding}`;
}

function remediateSentinel(id: string) {
  applySentinelScan(id);
  const row = state.sentinels.find((item) => item.id === id);
  if (!row) throw new Error("unknown sentinel");
  if (row.status !== "incident_detected") {
    const action = `No action taken: ${row.name} is ${row.status === "watching" ? "in its resting watching state (nothing to fix yet)" : row.status} after a fresh scan.`;
    pushRepair(5, "sentinel_remediation", row.name, action, "skipped");
    return action;
  }
  if (id === "vercel_sentinel" || id === "middleware_sentinel" || id === "github_sentinel") {
    const action = id === "vercel_sentinel"
      ? "Deployment drift needs a reviewed update from Settings; no unattended release was attempted."
      : id === "middleware_sentinel"
        ? "Channel errors require manual review in the MCP mesh screen; no channel state was changed."
        : "Git could not be verified, so no checkpoint was written. Fix the checkout in the desktop app.";
    pushRepair(5, "sentinel_remediation", row.name, action, "manual_required");
    return action;
  }
  let action = "";
  if (id === "sentry_sentinel") {
    let errored = 0;
    for (const thread of state.threads) {
      if (thread.status === "error") {
        thread.status = "idle";
        thread.updatedAt = Date.now();
        errored += 1;
      }
    }
    action = `Reset ${errored} errored thread(s) to idle for retry. The preview did not patch a file.`;
  } else {
    const released = releaseStuckThreads();
    action = `Tier 1 heal applied: ${released} stuck run(s) released.`;
  }
  const verify = applySentinelScan(id);
  const after = state.sentinels.find((item) => item.id === id)!;
  pushRepair(5, "sentinel_remediation", row.name, action, after.status === "incident_detected" ? "unverified" : "repaired");
  return `${row.name}: ${action} Verify: ${verify}`;
}

function runPreviewDrill(tier: number) {
  const notes: string[] = [];
  const one = (n: number) => {
    const row = state.tierStatus.find((item) => item.tier === n);
    const stamp = (counted: boolean) => {
      if (!row) return;
      row.lastRunAt = Date.now();
      if (counted) row.repairCount += 1;
    };
    if (n === 1) {
      const released = releaseStuckThreads();
      if (row) {
        row.status = "ok";
        row.badge = "preview";
      }
      stamp(true);
      pushRepair(1, "watchdog_drill", "watchdog", `Released ${released} stuck run(s). A live reply was left alone.`, "repaired");
      notes.push(`Tier 1: ${released} stuck run(s) released.`);
    } else if (n === 2) {
      if (row) row.badge = "no CDP session in the preview";
      stamp(false);
      pushRepair(2, "selector_drill", "cdp_dom_healer", "Selector healer has no page session in the preview.", "skipped");
      notes.push("Tier 2: no CDP session in the preview.");
    } else if (n === 3) {
      if (row) row.badge = "desktop only";
      stamp(false);
      pushRepair(3, "checkpoint_drill", ".shadow-git", "Shadow checkpoints are written by the desktop shell.", "skipped");
      notes.push("Tier 3: shadow-git is desktop only.");
    } else {
      const off = state.settings.hotpatchEnabled === false;
      if (row) {
        row.status = off ? "off" : "ok";
        row.badge = off ? "disabled in settings" : "preview";
      }
      stamp(false);
      pushRepair(4, "hotpatch_drill", "harness2", off ? "Hotpatch is off, so no file was rewritten." : "The preview does not rewrite extension files.", off ? "skipped" : "skipped");
      notes.push(off ? "Tier 4: hotpatch is off in settings, so no file was rewritten." : "Tier 4: file repair runs in the desktop app.");
    }
  };
  if (tier === 0) for (const n of [1, 2, 3, 4]) one(n);
  else one(tier);
  return `Self-heal drill complete (${tier === 0 ? "all 4 tiers" : "single tier"}): ${notes.join(" ")}`;
}

function makeProfile(partial: Partial<BotProfile> & Pick<BotProfile, "id" | "handle" | "displayName">): BotProfile {
  return {
    avatar: "NW",
    avatarColor: "#8b5a2b",
    soulMarkdown: "",
    primaryAccountId: "",
    longContextAccountId: "",
    fallbackAccountId: "",
    allowComputerUse: true,
    allowBrowserUse: true,
    allowCodeExec: true,
    scopedObsidianFolder: "",
    dailyWalletLimitUsd: 5,
    isPinned: true,
    role: "",
    engine: "",
    commandOrUrl: "",
    runStatus: "stopped",
    activePid: null,
    harnessLaneId: "",
    agUiEndpointUrl: "",
    engineKind: "",
    apiBase: "",
    apiModel: "",
    allowFileWrite: true,
    requireApprovalExternal: true,
    requireApprovalWallet: true,
    approvalMode: "ask" as const,
    takeover: false,
    ...partial,
    browserPartition: partial.browserPartition || `persist:bot_${partial.id}`,
    workspaceDir: partial.workspaceDir || `~/.ronicos/bots/${partial.id}/workspace`,
    statusLine: partial.statusLine || "Ready for tasks",
    stallTimeoutMs: partial.stallTimeoutMs || 45000,
    workspaceFiles: partial.workspaceFiles ?? [],
    screenUrl: partial.screenUrl ?? "",
    screenNodes: partial.screenNodes ?? [],
    screenMs: partial.screenMs ?? 0,
    shellOutput: partial.shellOutput ?? "",
    walletFrozen: partial.walletFrozen ?? false,
  };
}

function makeThread(partial: Partial<ChatThread> & Pick<ChatThread, "id" | "botProfileId" | "title">): ChatThread {
  return {
    activeModelOverrideId: null,
    status: "idle",
    compactedContextCapsule: "",
    isPinned: false,
    updatedAt: Date.now(),
    ...partial,
    targetType: partial.targetType === "bot_group" ? "bot_group" : "direct_bot",
    groupId: partial.groupId || "",
    routineSchedule: partial.routineSchedule || "",
  };
}

function providerHasKey(state: Snapshot, id: string) {
  return state.providers.some((item) => item.id === id && item.hasSecret);
}

function hostOf(url: string) {
  try {
    return new URL(url).host || url;
  } catch {
    return url;
  }
}

function externalAction(prompt: string) {
  return /\b(email|e-mail|slack|merge|submit|charge|publish|tweet)\b/i.test(prompt) || /send to |send an email|send the email|post to |wire transfer/i.test(prompt);
}

function clipTarget(prompt: string) {
  const line = prompt.split("\n")[0]?.trim() ?? "";
  return line.length > 120 ? `${line.slice(0, 120)}…` : line;
}

function pushAudit(botId: string, botHandle: string, conversationId: string, surface: string, target: string, decision: string) {
  state.gatewayAudits.unshift({
    id: nid("aud"),
    botId,
    botHandle,
    conversationId,
    toolOrSurface: surface,
    targetResource: target,
    gatewayDecision: decision,
    ruleMatched: decision === "denied_by_rule" ? "user_deny" : "fail_closed",
    recordedAt: Date.now(),
  });
}

function denied(botId: string, surface: string, target: string) {
  return state.gatewayAudits.some((row) => row.botId === botId && row.toolOrSurface === surface && row.targetResource === target && row.gatewayDecision === "denied_by_rule");
}

function mentionedBot(thread: ChatThread, prompt: string) {
  if (thread.targetType !== "bot_group") return undefined;
  const group = state.botGroups.find((item) => item.id === thread.groupId);
  if (!group) return undefined;
  const lower = prompt.toLowerCase();
  let best: BotProfile | undefined;
  for (const id of group.memberBotIds) {
    const bot = state.profiles.find((item) => item.id === id);
    if (!bot) continue;
    const needle = bot.handle.toLowerCase();
    if (needle.length > 1 && lower.includes(needle) && (!best || needle.length > best.handle.length)) best = bot;
  }
  return best;
}

function applySetup(bot: BotProfile, prompt: string) {
  const trimmed = prompt.trim();
  const lower = trimmed.toLowerCase();
  if (lower.startsWith("rename to ")) {
    const name = trimmed.slice("rename to ".length).trim();
    if (!name) return "Say rename to, then the new name.";
    const handle = name.startsWith("@") ? name : `@${name.replace(/\s+/g, "-")}`;
    if (state.profiles.some((item) => item.handle === handle && item.id !== bot.id)) return `${handle} is already used by another bot.`;
    bot.handle = handle;
    bot.displayName = name.replace(/^@/, "");
    bot.statusLine = "Renamed from chat";
    return `Renamed this bot to ${handle}.`;
  }
  const fresh = bot.statusLine === "Ready for tasks" || bot.statusLine.startsWith("Just created");
  const job = lower.startsWith("you are my ") || lower.startsWith("you're my ") || lower.startsWith("your job is ") || (fresh && (lower.startsWith("you are ") || lower.startsWith("you're ")));
  if (!job) return "";
  bot.soulMarkdown = trimmed;
  bot.statusLine = clipTarget(trimmed) || "Job saved from chat";
  return "Saved that as this bot's job. Send the first task when you want it to start.";
}

function nextMember(thread: ChatThread, currentId: string, already: string[]) {
  if (thread.targetType !== "bot_group") return undefined;
  const group = state.botGroups.find((item) => item.id === thread.groupId);
  if (!group || group.memberBotIds.length < 2) return undefined;
  const members = group.memberBotIds.map((id) => state.profiles.find((item) => item.id === id)).filter((item): item is BotProfile => Boolean(item));
  if (group.coordinationMode === "parallel_swarm") return members.find((item) => item.id !== currentId && !already.includes(item.id));
  if (group.coordinationMode === "lead_delegated") {
    const lead = group.leadBotId || members[0]?.id;
    if (currentId !== lead) return undefined;
    return members.find((item) => item.id !== lead && !already.includes(item.id));
  }
  const index = members.findIndex((item) => item.id === currentId);
  const next = members[index + 1];
  return next && !already.includes(next.id) ? next : undefined;
}

function requirePreviewPro() {
  if (!state.license?.proEntitled) throw new Error("The live wallet is a Ronic Pro feature. Open Plan & setup to upgrade.");
}

function requirePreviewPin(pin: unknown) {
  const value = String(pin ?? "").trim();
  if (!previewPin) throw new Error("Set a wallet PIN on the security tab before this action. There is no default PIN.");
  if (value !== previewPin) throw new Error("Incorrect wallet PIN.");
}

function plainBalance(note: string) {
  return note
    .replace("sandbox Hyperliquid margin is too low", "The policy ledger has no Hyperliquid margin for this size")
    .replace("sandbox USDC balance is too low", "The policy ledger does not have that USDC amount")
    .replace("sandbox card balance is too low", "The policy ledger does not have that card amount")
    .replace("sandbox INR balance is too low", "The policy ledger does not have that INR amount");
}

function quantRecordNote(status: string, side: string, pair: string, sizeUsd: number) {
  if (status === "WORKING") return `${side} ${pair} $${sizeUsd.toFixed(2)} is held for approval. No exchange order was sent.`;
  if (status === "REJECTED") return `${side} ${pair} $${sizeUsd.toFixed(2)} was rejected by policy. No exchange order was sent.`;
  return `${side} ${pair} $${sizeUsd.toFixed(2)} is recorded on the policy ledger. No exchange order was sent.`;
}

function policyOf(amount: number, actor: string, slippage?: number): string {
  const p = state.policy;
  if (p.killswitchEngaged && actor !== "user") return "blocked_killswitch";
  if (!(amount > 0)) return "rejected_by_policy";
  if (actor === "user") return "auto_signed_by_rust";
  if (state.spentTodayUsd + amount > p.dailyCapUsd) return "rejected_by_policy";
  if (slippage != null && slippage > p.maxSlippageBps) return "rejected_by_policy";
  if (amount > p.maxPerTxUsd || amount > p.requireHumanApprovalAboveUsd) return "pending_approval";
  return "auto_signed_by_rust";
}

function ledgerShortfall(rail: string, amount: number, effect: string): string | null {
  if (effect === "credit") return null;
  if (effect !== "spend") return "Unknown ledger effect.";
  const row = state.balances.find((b) => b.rail === rail);
  if (!row) return "That rail is not on this ledger.";
  if (rail === "razorpay_upi") {
    return row.nativeValue + 1e-6 < amount * 83 ? "sandbox INR balance is too low" : null;
  }
  if (rail === "crypto_x402" || rail === "stripe_card" || rail === "hyperliquid_ws") {
    if (row.nativeValue + 1e-9 < amount) {
      return rail === "stripe_card"
        ? "sandbox card balance is too low"
        : rail === "hyperliquid_ws"
          ? "sandbox Hyperliquid margin is too low"
          : "sandbox USDC balance is too low";
    }
    return null;
  }
  return "That rail cannot move funds on this ledger.";
}

function railChains(rail: string): string[] | null {
  if (rail === "hyperliquid_ws") return ["hyperliquid"];
  if (rail === "stripe_card") return ["stripe", "card"];
  if (rail === "razorpay_upi") return ["razorpay"];
  if (rail === "crypto_x402") return ["base", "ethereum", "arbitrum", "polygon", "solana", "optimism", "avalanche", "bsc"];
  return null;
}

/** Same rule as the desktop rail cap: no connected account means no cap. */
function railCapBlock(rail: string, amount: number): string | null {
  const chains = railChains(rail);
  if (!chains) return null;
  const wallets = (state.connectedWallets ?? []).filter((item) => item.status === "active" && chains.includes(item.chain));
  if (wallets.length === 0) return null;
  const cap = wallets.reduce((sum, item) => sum + (Number(item.dailyLimitUsd) || 0), 0);
  const start = Date.now() - 86_400_000;
  const used = state.transactions.reduce((sum, tx) => {
    if (tx.rail !== rail || tx.effect !== "spend") return sum;
    if (tx.policyDecision !== "auto_signed_by_rust" && tx.policyDecision !== "approved_by_user") return sum;
    if (tx.createdAt < start) return sum;
    return sum + tx.amountUsd;
  }, 0);
  return used + amount > cap + 1e-9 ? "rejected_by_policy: wallet daily spend cap" : null;
}

function previewBot(botId: string) {
  if (!botId) return undefined;
  return state.profiles.find((item) => item.id === botId);
}

function previewBotSpent(botId: string) {
  const start = Date.now() - 86_400_000;
  return state.transactions.reduce((sum, tx) => {
    if (tx.botProfileId !== botId || tx.actor !== "agent" || tx.effect !== "spend") return sum;
    if (tx.policyDecision !== "auto_signed_by_rust" && tx.policyDecision !== "approved_by_user") return sum;
    if (tx.createdAt < start) return sum;
    return sum + tx.amountUsd;
  }, 0);
}

function applyMoney(rail: string, amount: number, effect: string, decision: string, actor = "agent"): string | null {
  if (decision !== "auto_signed_by_rust" && decision !== "approved_by_user") return null;
  const shortfall = ledgerShortfall(rail, amount, effect);
  if (shortfall) return shortfall;
  const row = state.balances.find((b) => b.rail === rail);
  if (!row) return "That rail is not on this ledger.";
  if (effect !== "credit" && effect !== "spend") return "Unknown ledger effect.";
  if (effect === "credit" && rail === "razorpay_upi") {
    row.nativeValue += amount * 83;
    row.amountUsd = row.nativeValue / 83;
    row.nativeAmount = `₹${Math.round(row.nativeValue)}`;
    return null;
  }
  if (effect === "credit" && rail !== "burst") {
    row.nativeValue += amount;
    row.amountUsd = row.nativeValue;
    row.nativeAmount = rail === "stripe_card" ? `$${row.nativeValue.toFixed(2)}` : `${row.nativeValue.toFixed(2)} USDC`;
    return null;
  }
  if (effect === "credit") return null;
  const countSpend = actor !== "user";
  if (rail === "razorpay_upi") {
    const cost = amount * 83;
    row.nativeValue -= cost;
    row.amountUsd = row.nativeValue / 83;
    row.nativeAmount = `₹${Math.round(row.nativeValue)}`;
    if (countSpend) state.spentTodayUsd += amount;
    return null;
  }
  if (rail === "crypto_x402" || rail === "stripe_card" || rail === "hyperliquid_ws") {
    row.nativeValue -= amount;
    row.amountUsd = row.nativeValue;
    row.nativeAmount = rail === "stripe_card" ? `$${row.nativeValue.toFixed(2)}` : `${row.nativeValue.toFixed(2)} USDC`;
    if (countSpend) state.spentTodayUsd += amount;
    return null;
  }
  return "That rail cannot move funds on this ledger.";
}

function pushTx(partial: Omit<WalletTx, "id" | "createdAt" | "txHashOrRef" | "botHandle"> & { botHandle?: string }): WalletTx {
  const handle = state.profiles.find((p) => p.id === partial.botProfileId)?.handle ?? "you";
  const tx: WalletTx = {
    id: nid("tx"),
    createdAt: Date.now(),
    txHashOrRef: partial.policyDecision.startsWith("auto") || partial.policyDecision === "approved_by_user" ? nid("sandbox") : "",
    botHandle: handle,
    ...partial,
  };
  state.transactions.unshift(tx);
  return tx;
}

function activeThread() {
  return state.threads.find((t) => t.id === state.activeThreadId) ?? null;
}

function redact(text: string) {
  return text
    .replace(/sk-[a-z0-9_\-]{8,}/gi, "sk-***REDACTED***")
    .replace(/\b(rk_(?:live|test)_|gh[pousr]_|xai-|AIza|whsec_|Bearer\s+eyJ)[A-Za-z0-9_\-\.]{8,}/gi, "***REDACTED***")
    .replace(/(api[_-]?key|secret|token|password)\s*[:=]\s*\S+/gi, "$1=***REDACTED***");
}

const HISTORY_BUDGET = 48_000;

function clipText(text: string, limit: number) {
  const flat = text.replace(/\n/g, " ");
  if (flat.length <= limit) return flat;
  return `${flat.slice(0, limit)}…`;
}

/** Clean, user-visible bubble text: the prompt plus compact attachment chips. */
function browserDisplayText(prompt: string, attachments: string[]) {
  const text = prompt.trim() || "Read the attached files.";
  if (!attachments.length) return text;
  const chips = attachments.map((path) => `📎 \`${path.split(/[\\/]/).pop() || path}\``).join("  ");
  return `${text}\n\n${chips}`;
}

/** Model-facing text: the prompt plus the attachment note the model needs. */
function browserUserText(prompt: string, attachments: string[]) {
  const text = prompt.trim() || "Read the attached files.";
  if (!attachments.length) return text;
  const names = attachments.map((path) => `- ${path.split(/[\\/]/).pop() || path}`).join("\n");
  return `${text}\n\nAttached files:\n${names}\n[ATTACHMENT NOTE] This preview cannot read files on disk, so the file contents were not included. Tell the user in one sentence that the desktop app is needed to read attached file contents, then answer the rest of the request.`;
}

function threadCapsule(steps: Step[]) {
  const real = steps.filter((step) => step.actionType !== "turn_activity" && step.actionType !== "thinking" && step.actionType !== "harness2_pipeline" && step.actionPayload?.progressUpdate !== true);
  const users = real.filter((step) => step.role === "user").map((step) => step.contentMarkdown);
  const goal = users[0] ?? "";
  const followUps = users.slice(1).slice(-3).map((text) => clipText(text, 240));
  const done = real.filter((step) => step.role === "assistant" || step.role === "tool").slice(-6);
  const actions = done.map((step) => clipText(step.contentMarkdown, 320)).filter(Boolean).join(" | ");
  const parts = [`original_goal: ${clipText(goal, 500)}`];
  if (followUps.length) parts.push(`user_follow_ups: ${clipText(followUps.join(" | "), 700)}`);
  if (actions) parts.push(`completed_actions: ${clipText(actions, 1800)}`);
  return parts.join("\n");
}

function compactHeadTail(text: string, maxLen: number) {
  if (text.length <= maxLen) return text;
  const headLen = Math.max(200, Math.floor(maxLen / 3));
  const tailLen = Math.max(200, maxLen - headLen - 32);
  return `${text.slice(0, headLen)}\n…[trimmed older tool output]…\n${text.slice(-tailLen)}`;
}

function sanitizeLegacyCapsule(capsule: string) {
  return capsule
    .split("\n")
    .filter((line) => line.trim() !== "pending_next_steps: continue from the last accepted card")
    .join("\n");
}

function foldThread(steps: Step[], system: string, capsule: string): ChatMessage[] {
  const folded: ChatMessage[] = [];
  let tools: string[] = [];
  const flushTools = () => {
    if (!tools.length) return;
    folded.push({ role: "assistant", content: tools.join("\n\n") });
    tools = [];
  };
  for (const step of steps) {
    if (step.actionType === "thinking" || step.actionType === "turn_activity" || step.actionType === "harness2_pipeline" || step.actionPayload?.progressUpdate === true) continue;
    if (step.role === "user") {
      flushTools();
      folded.push({ role: "user", content: step.contentMarkdown });
    } else if (step.role === "tool") {
      tools.push(`Tool ${step.modelUsed}:\n${clipText(step.contentMarkdown, 1500)}`);
    } else if (step.role === "assistant" && step.contentMarkdown.trim()) {
      const prefix = tools.join("\n\n");
      tools = [];
      folded.push({ role: "assistant", content: prefix ? `${prefix}\n\n${step.contentMarkdown}` : step.contentMarkdown });
    }
  }
  flushTools();
  let total = folded.reduce((sum, message) => sum + message.content.length, 0);
  if (total > HISTORY_BUDGET && folded.length > 2) {
    const lastAssistant = folded.map((m) => m.role).lastIndexOf("assistant");
    for (let i = 0; i < folded.length && total > HISTORY_BUDGET; i += 1) {
      if (folded[i].role === "assistant" && i !== lastAssistant && folded[i].content.length > 1200) {
        const before = folded[i].content.length;
        folded[i].content = compactHeadTail(folded[i].content, 1200);
        total -= before - folded[i].content.length;
      }
    }
  }
  let dropped = false;
  const droppedNotes: string[] = [];
  while (folded.length > 2 && total > HISTORY_BUDGET) {
    const removed = folded.shift();
    if (removed) {
      total -= removed.content.length;
      dropped = true;
      droppedNotes.push(`- ${removed.role === "user" ? "User" : "Assistant"}: ${clipText(removed.content, 260)}`);
    }
  }
  if (folded.length === 2 && total > HISTORY_BUDGET && folded[0].role === "assistant") {
    const keep = Math.max(800, HISTORY_BUDGET - folded[1].content.length);
    if (folded[0].content.length > keep) {
      droppedNotes.push(`- Assistant: ${clipText(folded[0].content, 260)}`);
      folded[0].content = compactHeadTail(folded[0].content, keep);
      dropped = true;
    }
  }
  let systemText = system;
  const cleanCapsule = sanitizeLegacyCapsule(capsule).trim();
  if (dropped) {
    if (cleanCapsule) systemText += `\n\nEarlier in this thread:\n${cleanCapsule}`;
    if (droppedNotes.length) {
      const recentDropped = droppedNotes.slice(-8).join("\n");
      systemText += cleanCapsule ? `\nDropped earlier turns:\n${recentDropped}` : `\n\nEarlier in this thread:\n${recentDropped}`;
    }
  }
  return [{ role: "system", content: systemText }, ...folded];
}

function delegationBots(): PlanBot[] {
  return state.profiles.map((bot) => ({
    id: bot.id,
    handle: bot.handle,
    role: bot.role,
    soul: bot.soulMarkdown,
    engineKind: bot.engineKind,
    allowComputerUse: bot.allowComputerUse,
    allowBrowserUse: bot.allowBrowserUse,
    allowCodeExec: bot.allowCodeExec,
    allowFileWrite: bot.allowFileWrite,
    primaryAccountId: bot.primaryAccountId,
    longContextAccountId: bot.longContextAccountId,
    fallbackAccountId: bot.fallbackAccountId,
  }));
}

// shortcut: this scorer mirrors harness2_engine::score_prompt, upgrade when those rules change.
const H2_KEY = "ronicos.browser.harness2.v1";
const H2_COMPONENTS = ["system_prompt", "guardrails", "memory", "tool_guidance", "subagents", "skills", "scripts", "plugins"];
const H2_KEYWORDS = ["reverse engineer", "security audit", "end-to-end", "architect", "migrate", "refactor", "backtest", "optimize", "concurrency"];
const H2_PLAN = "Harness² local plan for this turn. Follow it as a checklist. It is a plan, not a finished edit.";
const H2_PROBE = "Contrastive probes were not executed. The sandbox holds the plan only. The live project was not copied and no git worktree was created.";

type H2Flags = {
  mode: string;
  recursion: string;
  budgetK: number;
  threshold: number;
  escalate: boolean;
  editorLabel: string;
  substrate: string;
  components: string[];
};

type H2Score = { value: number; reasons: string[]; armed: boolean; threshold: number };

type H2Run = {
  runId: string;
  botId: string;
  trigger: string;
  score: number;
  reasons: string[];
  recursion: string;
  budgetK: number;
  editor: string;
  executor: string;
  components: string[];
  probesExecuted: boolean;
  probeNote: string;
  proposal: string;
  adopted: boolean;
  promoted: boolean;
  soulUntouched: boolean;
  backupPath: string;
  log: string;
  outputFiles: string[];
  backupSoul: string;
};

type H2Library = {
  id: string;
  botId: string;
  domainTag: string;
  componentType: string;
  title: string;
  whenToApplyRule: string;
  behavioralEvidence: string;
  artifactPathOrContent: string;
  sourceRunId: string;
  createdAt: number;
};

type H2Store = { flags: H2Flags; runs: H2Run[]; library: H2Library[] };

function h2Flags(): H2Flags {
  return {
    mode: "auto",
    recursion: "parallel",
    budgetK: 1,
    threshold: 65,
    escalate: true,
    editorLabel: "Local plan only",
    substrate: "opencode",
    components: [...H2_COMPONENTS],
  };
}

function loadH2(): H2Store {
  const fresh = (): H2Store => ({ flags: h2Flags(), runs: [], library: [] });
  try {
    const raw = localStorage.getItem(H2_KEY);
    if (!raw) return fresh();
    const parsed = JSON.parse(raw) as Partial<H2Store>;
    const flags = { ...h2Flags(), ...(parsed.flags ?? {}) };
    if (!Array.isArray(flags.components) || flags.components.length === 0) flags.components = [...H2_COMPONENTS];
    return { flags, runs: Array.isArray(parsed.runs) ? parsed.runs : [], library: Array.isArray(parsed.library) ? parsed.library : [] };
  } catch {
    return fresh();
  }
}

function saveH2(store: H2Store) {
  localStorage.setItem(H2_KEY, JSON.stringify(store));
}

function h2Status(store: H2Store) {
  return {
    flags: store.flags,
    uvPath: "",
    repoDir: "desktop app",
    repoPresent: false,
    venvPresent: false,
    demoPresent: false,
    version: "",
    note: "This preview scores each message as you type and attaches a local plan to the same turn. Install, the uv demo, and sandbox files run in the desktop app.",
    lastCheck: "",
    runCount: store.runs.length,
    libraryCount: store.library.length,
  };
}

function stripScoreDirectives(text: string) {
  return text.replace(/\[APPROVAL MODE:[^\]]*\]/g, "").replace(/\[FORMATTING DIRECTIVE:[^\]]*\]/g, "").trim();
}

function h2Greeting(lower: string) {
  const trimmed = lower.trim().replace(/[!?.,\s]+$/g, "");
  const greetings = ["hi", "hello", "hey", "howdy", "sup", "what's up", "whats up", "good morning", "good afternoon", "good evening", "good night", "yo", "greetings"];
  return greetings.some((item) => trimmed === item || trimmed.startsWith(`${item} `) || trimmed.startsWith(`${item},`) || trimmed.startsWith(`${item}!`));
}

function h2QuestionOnly(lower: string) {
  const trimmed = lower.trimStart();
  const starters = ["what ", "why ", "who ", "when ", "where ", "how ", "explain ", "describe ", "tell me ", "define "];
  if (!starters.some((item) => trimmed.startsWith(item))) return false;
  return !["please", "go ahead", "i need you", "i want you", "for me"].some((mark) => lower.includes(mark));
}

function h2SimpleQuestion(lower: string) {
  const trimmed = lower.trimStart();
  return ["what ", "what's ", "whats ", "why ", "who ", "when ", "where ", "how ", "can you explain ", "explain ", "describe ", "tell me "].some((item) => trimmed.startsWith(item));
}

function h2AsksForWork(lower: string) {
  return ["please", "can you", "could you", "would you", "i need you", "i want you", "go ahead", "run ", "fix ", "create ", "set up", "setup ", "schedule", "automate", "click ", "open ", "build ", "install ", "write ", "update ", "edit ", "patch ", "implement", "verify ", "scrape", "save this", "save it", "make a", "make the", "add a ", "add the ", "change the", "change this", "check the", "check that", "rerun", "re-run"].some((mark) => lower.includes(mark));
}

function h2SkillCovered(prompt: string) {
  const lower = prompt.toLowerCase();
  for (const skill of state.skills) {
    for (const token of [skill.slug, skill.slashCommand.replace(/^\//, "")]) {
      const clean = token.toLowerCase();
      if (clean.length >= 4 && lower.includes(clean)) return true;
    }
  }
  return false;
}

function scoreHarness(prompt: string, attachmentCount: number, squad: boolean, skillCovered: boolean): H2Score {
  const clean = stripScoreDirectives(prompt);
  const lower = clean.trim().toLowerCase();
  if (h2Greeting(lower) || !lower) {
    return { value: 0, reasons: ["greeting or brief conversational query"], armed: false, threshold: 65 };
  }
  if ((h2QuestionOnly(lower) || h2SimpleQuestion(lower)) && !h2AsksForWork(lower)) {
    return { value: 0, reasons: ["informational question (no complex engineering work requested)"], armed: false, threshold: 65 };
  }
  let value = 0;
  const reasons: string[] = [];
  let hits = 0;
  for (const keyword of H2_KEYWORDS) {
    if (!lower.includes(keyword) || hits >= 3) continue;
    const weight = hits === 0 ? 40 : hits === 1 ? 25 : 15;
    value += weight;
    reasons.push(`keyword "${keyword}" (+${weight})`);
    hits += 1;
  }
  if (hits > 0 || h2AsksForWork(lower)) {
    if ([...clean].length > 180) {
      value += 15;
      reasons.push("prompt longer than 180 characters (+15)");
    }
    if (attachmentCount >= 2) {
      value += 15;
      reasons.push(`${attachmentCount} attachments (+15)`);
    }
    if (squad) {
      value += 20;
      reasons.push("squad target (+20)");
    }
    if (!skillCovered && hits > 0) {
      value += 12;
      reasons.push("no skill slug from this workspace matched the prompt (+12)");
    }
  }
  return { value: Math.max(0, Math.min(100, value)), reasons, armed: false, threshold: 65 };
}

let harnessScoreChecked = false;
function assertHarnessScore() {
  if (harnessScoreChecked) return;
  const simple = scoreHarness("What time is it?", 0, false, false);
  const hard = scoreHarness("Reverse engineer the auth module, refactor our Rust middleware, and verify with tests", 0, false, false);
  if (simple.value !== 0 || hard.value < 65) throw new Error(`harness score self-check failed (${simple.value}, ${hard.value})`);
  harnessScoreChecked = true;
}

function h2ApplyPatch(flags: H2Flags, patch: Record<string, unknown>) {
  if (patch.mode !== undefined) {
    const mode = String(patch.mode);
    if (mode !== "off" && mode !== "auto" && mode !== "force") throw new Error("mode must be off, auto, or force");
    flags.mode = mode;
  }
  if (patch.recursion !== undefined) {
    const recursion = String(patch.recursion);
    if (recursion !== "parallel" && recursion !== "sequential") throw new Error("recursion must be parallel or sequential");
    flags.recursion = recursion;
  }
  if (patch.budgetK !== undefined) {
    const budget = Number(patch.budgetK);
    if (budget !== 1 && budget !== 2) throw new Error("budget k must be 1 or 2");
    flags.budgetK = budget;
  }
  if (patch.threshold !== undefined) {
    const threshold = Number(patch.threshold);
    if (!Number.isInteger(threshold) || threshold < 0 || threshold > 100) throw new Error("threshold must be 0 to 100");
    flags.threshold = threshold;
  }
  if (patch.escalate !== undefined) flags.escalate = Boolean(patch.escalate);
  if (patch.editorLabel !== undefined) {
    const label = String(patch.editorLabel).replace(/[\n\r]/g, " ");
    if (!label.trim() || [...label].length > 80) throw new Error("editor label must be 1 to 80 characters");
    flags.editorLabel = label;
  }
  if (patch.substrate !== undefined) {
    const substrate = String(patch.substrate);
    if (substrate !== "opencode" && substrate !== "codex_cx" && substrate !== "claude_acp") throw new Error("substrate must be opencode, codex_cx, or claude_acp");
    flags.substrate = substrate;
  }
  if (patch.components !== undefined) {
    const components = Array.isArray(patch.components) ? patch.components.map((item) => String(item)) : [];
    if (!components.length || components.some((item) => !H2_COMPONENTS.includes(item))) throw new Error("components must be a non-empty subset of the 8 harness fields");
    flags.components = components;
  }
}

function h2Proposal(prompt: string, score: H2Score, flags: H2Flags) {
  const reasons = score.reasons.length ? score.reasons.join("; ") : "none";
  return [
    "Harness² plan. This file is not an executed edit.",
    "",
    "Task:",
    prompt.slice(0, 500),
    "",
    `Local score: ${score.value}/100 (threshold ${score.threshold}). Reasons: ${reasons}.`,
    `Mode: ${flags.mode}. Recursion setting: ${flags.recursion}. Budget k: ${flags.budgetK}. Substrate label: ${flags.substrate} (process not started).`,
    `Editor: ${flags.editorLabel} (not called).`,
    "",
    "Components in scope:",
    flags.components.join("\n"),
    "",
    "Soft guardrails may be drafted later under this sandbox. Wallet caps, the fail-closed gateway, and OS keychain access are not editable here.",
    "Sandbox: browser preview (no files written).",
    "The base soul was not modified.",
  ].join("\n");
}

function h2Domain(prompt: string) {
  const lower = prompt.toLowerCase();
  if (lower.includes("rust") || lower.includes("cargo")) return "rust";
  if (lower.includes("react") || lower.includes("typescript")) return "ui";
  return "general";
}

function h2ScoreNow(prompt: string, attachmentCount: number) {
  assertHarnessScore();
  const store = loadH2();
  const squad = prompt.toLowerCase().includes("#squad") || prompt.toLowerCase().includes("squad");
  const score = scoreHarness(prompt, attachmentCount, squad, h2SkillCovered(prompt));
  score.threshold = store.flags.threshold;
  score.armed = store.flags.mode === "force" || (store.flags.mode === "auto" && score.value >= store.flags.threshold);
  return score;
}

function h2Run(botId: string, prompt: string, trigger: string, score: H2Score, flags: H2Flags): H2Run {
  return {
    runId: nid("h2"),
    botId,
    trigger,
    score: score.value,
    reasons: score.reasons,
    recursion: flags.recursion,
    budgetK: flags.budgetK,
    editor: flags.editorLabel,
    executor: "not started",
    components: [...flags.components],
    probesExecuted: false,
    probeNote: H2_PROBE,
    proposal: h2Proposal(prompt, score, flags),
    adopted: false,
    promoted: false,
    soulUntouched: true,
    backupPath: "",
    log: "",
    outputFiles: [],
    backupSoul: "",
  };
}

function h2Find(store: H2Store, runId: string) {
  const run = store.runs.find((item) => item.runId === runId);
  if (!run) throw new Error("run not found");
  return run;
}

function h2SyncStep(run: H2Run) {
  const step = [...state.steps].reverse().find((item) => item.actionType === "harness2_pipeline" && String(item.actionPayload.runId ?? "") === run.runId);
  if (step) step.actionPayload = { ...run };
}

function attachPreviewPlan(botId: string, prompt: string, attachmentCount: number, messages: ChatMessage[]) {
  const store = loadH2();
  if (store.flags.mode === "off" || !botId) return null;
  const score = h2ScoreNow(prompt, attachmentCount);
  if (!score.armed) return null;
  const trigger = store.flags.mode === "force" ? "manual_force_on" : "auto_pre_flight";
  const card = h2Run(botId, prompt, trigger, score, store.flags);
  store.runs.unshift(card);
  saveH2(store);
  const user = [...messages].reverse().find((item) => item.role === "user");
  if (user) user.content += `\n\n---\n${H2_PLAN}\n${card.proposal}`;
  return card;
}

export async function browserCall(cmd: string, args: Record<string, unknown>): Promise<CommandResult> {
  const a = args as Record<string, any>;
  switch (cmd) {
    case "bootstrap":
      return ok(null);
    case "scan_environment":
      state.scan = { durationMs: 0, found: [], missing: [] };
      return ok("Browser preview cannot see PATH. The desktop shell scans this machine.");
    case "complete_onboarding":
      state.onboardingComplete = true;
      return ok("Workspace is local. Nothing was uploaded.");
    case "link_apps":
      return ok("Linking runs in the desktop shell after a real scan.");
    case "switch_profile": {
      state.activeProfileId = a.profileId;
      const thread = state.threads.find((item) => item.botProfileId === a.profileId && item.targetType !== "bot_group");
      state.activeThreadId = thread ? thread.id : null;
      return ok(null);
    }
    case "select_thread": {
      const thread = state.threads.find((t) => t.id === a.threadId);
      if (!thread) return ok("Thread not found.");
      state.activeThreadId = thread.id;
      state.activeProfileId = thread.botProfileId;
      return ok(null);
    }
    case "create_thread": {
      if (!state.profiles.length) {
        const botId = nid("bot");
        state.profiles.push(makeProfile({
          id: botId,
          handle: "@local",
          displayName: "Local operator",
          soulMarkdown: "Local operator.",
          role: "Local operator",
        }));
        state.activeProfileId = botId;
      }
      if (!state.profiles.some((p) => p.id === state.activeProfileId)) state.activeProfileId = state.profiles[0].id;
      const id = nid("thread");
      const current = activeThread();
      const grouped = current?.targetType === "bot_group" && current.groupId;
      state.threads.unshift(makeThread({
        id,
        botProfileId: grouped ? current.botProfileId : state.activeProfileId,
        title: a.title || "New task",
        targetType: grouped ? "bot_group" : "direct_bot",
        groupId: grouped ? current.groupId : "",
      }));
      state.activeThreadId = id;
      return ok("New task opened.");
    }
    case "send_message": {
      const attachments = Array.isArray(a.attachments) ? a.attachments.map((item: unknown) => String(item)).filter(Boolean) : [];
      const prompt = String(a.prompt ?? "").trim();
      if (!prompt && attachments.length === 0) return ok("Write a message first.");
      if (!state.profiles.length) {
        const id = nid("bot");
        state.profiles.push(makeProfile({
          id,
          handle: "@local",
          displayName: "Local operator",
          soulMarkdown: "Local operator. Created when a message was sent with no bot selected.",
          role: "Local operator",
        }));
        state.activeProfileId = id;
      }
      if (!state.profiles.some((p) => p.id === state.activeProfileId)) state.activeProfileId = state.profiles[0].id;
      let thread = activeThread();
      if (!thread) {
        const id = nid("thread");
        const title = (prompt || "Read the attached files.").split("\n")[0].slice(0, 36) || "New task";
        state.threads.unshift(makeThread({
          id,
          botProfileId: state.activeProfileId,
          title,
          activeModelOverrideId: a.providerId || null,
        }));
        state.activeThreadId = id;
        thread = state.threads[0];
      } else if (a.providerId) {
        thread.activeModelOverrideId = a.providerId;
      }
      if (!thread) return ok("Could not open a task.");
      const turnId = nid("turn");
      const composed = browserUserText(prompt, attachments);
      const step = (partial: Partial<Step> & Pick<Step, "role" | "contentMarkdown" | "actionType">) => {
        state.steps.push({
          id: nid("step"),
          threadId: thread.id,
          turnId,
          modelUsed: "",
          actionPayload: {},
          executionLatencyMs: 1,
          createdAt: Date.now(),
          ...partial,
        });
      };
      // Live-activity marker: one tiny turn_activity step per thread that the
      // chat pill reads while the model turn is still running.
      const noteActivity = (detail: string) => {
        state.steps = state.steps.filter((s) => !(s.actionType === "turn_activity" && s.threadId === thread.id));
        step({ role: "tool", contentMarkdown: detail, actionType: "turn_activity", executionLatencyMs: 0 });
      };
      const finishThread = () => {
        state.steps = state.steps.filter((s) => !(s.actionType === "turn_activity" && s.threadId === thread.id));
        thread.compactedContextCapsule = threadCapsule(state.steps.filter((item) => item.threadId === thread.id));
        thread.updatedAt = Date.now();
        thread.status = "completed";
      };
      const owner = state.profiles.find((item) => item.id === thread.botProfileId) ?? state.profiles[0];
      const addressed = mentionedBot(thread, prompt) ?? owner;
      const replay = skipGate && state.steps.some((item) => item.threadId === thread.id && item.role === "user" && item.contentMarkdown.trim() === composed.trim());
      skipGate = false;
      if (!replay) step({ role: "user", contentMarkdown: browserDisplayText(prompt, attachments), actionType: "message" });
      if (!addressed) return ok("Pick a bot first.");
      if (!replay) {
        const setup = applySetup(addressed, prompt);
        if (setup) {
          step({ role: "assistant", modelUsed: addressed.handle, contentMarkdown: setup, actionType: "message" });
          finishThread();
          return ok(setup);
        }
      }
      if (addressed.takeover) {
        step({ role: "assistant", modelUsed: addressed.handle, contentMarkdown: `${addressed.handle} is paused while you have control of its computer. Hand it back in the dock to continue.`, actionType: "message" });
        finishThread();
        return ok("Bot is paused while you have control.");
      }
      if (!replay && /pay|x402|send \$/i.test(prompt)) {
        const match = prompt.match(/\$([0-9]+(?:\.[0-9]+)?)/);
        if (!match) {
          step({ role: "assistant", modelUsed: "policy-gate", contentMarkdown: "No amount was in that message, so no funds moved.", actionType: "message" });
          finishThread();
          return ok("Message recorded.");
        }
        const amount = Number(match[1]);
        const target = `$${amount.toFixed(2)}`;
        if (denied(addressed.id, "wallet.x402", target)) {
          pushAudit(addressed.id, addressed.handle, thread.id, "wallet.x402", target, "denied_by_rule");
          step({ role: "assistant", modelUsed: addressed.handle, contentMarkdown: `Denied. ${addressed.handle} already has a deny rule for ${target}.`, actionType: "message" });
          finishThread();
          return ok("Denied by a saved rule.");
        }
        if (addressed.requireApprovalWallet) {
          step({
            role: "system",
            modelUsed: addressed.handle,
            contentMarkdown: `${addressed.handle} wants to spend ${target} on the sandbox wallet. Nothing moves until you approve.`,
            actionType: "gateway_approval",
            actionPayload: { approvalState: "pending", botId: addressed.id, botHandle: addressed.handle, kind: "wallet", prompt, amountUsd: amount, surface: "wallet.x402", target },
          });
          pushAudit(addressed.id, addressed.handle, thread.id, "wallet.x402", target, "held_for_approval");
          finishThread();
          return ok("Held for your approval.");
        }
        const decision = policyOf(amount, "agent");
        const blocked = applyMoney("crypto_x402", amount, "spend", decision);
        const note = blocked ?? decision;
        if (!blocked) {
          pushTx({
            botProfileId: addressed.id,
            rail: "crypto_x402",
            amountUsd: amount,
            nativeAmount: `$${amount}`,
            counterparty: "agent-request",
            purpose: prompt || composed,
            policyDecision: decision,
            actor: "agent",
          });
        }
        pushAudit(addressed.id, addressed.handle, thread.id, "wallet.x402", target, note.includes("pending") ? "held_for_approval" : blocked ? "denied_by_rule" : "allowed");
        step({ role: "tool", modelUsed: "policy-gate", contentMarkdown: note, actionType: "wallet_tx", actionPayload: { note, amountUsd: amount } });
        finishThread();
        return ok("Message recorded.");
      }
      if (!replay && addressed.requireApprovalExternal && externalAction(prompt)) {
        const target = clipTarget(prompt);
        if (denied(addressed.id, "external.send", target)) {
          pushAudit(addressed.id, addressed.handle, thread.id, "external.send", target, "denied_by_rule");
          step({ role: "assistant", modelUsed: addressed.handle, contentMarkdown: `Denied. ${addressed.handle} already has a deny rule for this action.`, actionType: "message" });
          finishThread();
          return ok("Denied by a saved rule.");
        }
        step({
          role: "system",
          modelUsed: addressed.handle,
          contentMarkdown: `${addressed.handle} wants to take an external action. Nothing is sent until you approve.`,
          actionType: "gateway_approval",
          actionPayload: { approvalState: "pending", botId: addressed.id, botHandle: addressed.handle, kind: "external", prompt, surface: "external.send", target },
        });
        pushAudit(addressed.id, addressed.handle, thread.id, "external.send", target, "held_for_approval");
        finishThread();
        return ok("Held for your approval.");
      }
      if (previewSecurityScan(prompt)) {
        step({
          role: "tool",
          modelUsed: "local-operator",
          contentMarkdown: "Browser preview cannot walk the disk. Open the desktop shell for a real scan.",
          actionType: "pty_terminal",
          actionPayload: { command: "security-audit", exitCode: 0, output: "Desktop shell required for a filesystem scan." },
        });
        finishThread();
        return ok("Message recorded.");
      }
      const boundEngine = addressed.engineKind === "openai_api" || addressed.engineKind === "subscription";
      const picked = modelById(String(a.modelId ?? "")) ?? modelById(String(a.model ?? ""));
      const fallback = !picked && !boundEngine ? composerModelFor(addressed.id) : null;
      const model = picked ?? (fallback ? modelById(fallback.id) : null);
      if (!model) {
        step({
          role: "assistant",
          modelUsed: "",
          contentMarkdown: "No connected model. Add an API key on a provider card, or start Ollama.",
          actionType: "message",
        });
        finishThread();
        return ok("No connected model.");
      }
      const rawEffort = String(a.effort ?? "default");
      const effort: Effort = rawEffort === "high" || rawEffort === "max" || rawEffort === "xhigh" ? rawEffort : "default";
      const bag = bagFromState();
      const messages = foldThread(
        state.steps.filter((item) => item.threadId === thread.id),
        workspaceSystem(bag, prompt),
        thread.compactedContextCapsule,
      );
      state.skillIndexDelta = "";
      let armedPlan = false;
      if (!replay) {
        const card = attachPreviewPlan(addressed.id, prompt, attachments.length, messages);
        if (card) {
          armedPlan = true;
          step({
            role: "tool",
            modelUsed: "harness2",
            contentMarkdown: `Supercharge plan only. Score ${card.score}/${loadH2().flags.threshold}. Probes were not started.`,
            actionType: "harness2_pipeline",
            actionPayload: { ...card },
          });
          noteActivity("Supercharge checklist is on this turn.");
        }
      }
      const quick = armedPlan ? false : quickQuestion(composed);
      if (quick) {
        const system = messages.find((item) => item.role === "system");
        if (system) system.content += "\n\nThis is a simple greeting or identity question. Answer concisely in a few sentences without calling a tool.";
      }
      const selected = model.upstreamModel || model.label;
      const system = messages.find((item) => item.role === "system");
      if (system) system.content += `\n\nThis turn is answered by model id \`${selected}\`. Earlier assistant messages in this thread are part of this session's prior work (they may have been generated by a previously selected model). Continue seamlessly from all prior context and tool outputs without repeating already completed steps, and if asked which model you are, answer with \`${selected}\`.`;
      if (armedPlan) await showLivePreview();
      try {
        let result = await completeChat(model, messages, quick ? "default" : effort, !quick);
        let lastText = "";
        let toolsRan = false;
        let unfinishedThoughts = 0;
        for (let round = 0; round < (quick ? 1 : 16); round += 1) {
          if (result.thinking.trim()) {
            step({ role: "assistant", modelUsed: model.label, contentMarkdown: result.thinking.trim(), actionType: "thinking" });
            noteActivity("thinking through the next step…");
          }
          if (quick) {
            lastText = result.text.trim();
            break;
          }
          const fence = result.toolCalls.length ? null : parseToolFence(result.text);
          const calls = result.toolCalls.length
            ? result.toolCalls
            : fence
              ? [{ id: nid("tool"), name: fence.name, arguments: JSON.stringify(fence.arguments) }]
              : [];
          if (!calls.length) {
            let text = result.text.trim();
            if (!text && result.thinking.trim() && !toolsRan && unfinishedThoughts < 2) {
              unfinishedThoughts += 1;
              messages.push({ role: "assistant", content: result.thinking.trim() });
              messages.push({ role: "user", content: "That reply was only a private thought. Call the tool now, or write the complete answer to the user. Do not stop after another thought." });
              result = await completeChat(model, messages, effort, true);
              continue;
            }
            if (!text && toolsRan) {
              messages.push({ role: "user", content: "Please provide your complete, final response to the user based on the tool results above. Explain clearly what you did, what was found, and any next steps." });
              try {
                const syn = await completeChat(model, messages, effort, false);
                if (syn.text.trim()) text = syn.text.trim();
              } catch {
                /* ignore error on fallback synthesis */
              }
            }
            if (text) {
              lastText = text;
            } else if (toolsRan && lastText) {
              lastText = `${lastText}\n\n(Finished executing tools. See details above.)`;
            } else if (toolsRan) {
              lastText = "Finished executing the requested tools. Please check the steps above.";
            } else if (result.thinking.trim()) {
              lastText = result.thinking.trim();
            }
            break;
          }
          toolsRan = true;
          if (result.text.trim()) lastText = result.text.trim();
          const assistantContent = result.text.trim() || `Calling tools: ${calls.map((c) => c.name).join(", ")}`;
          messages.push({ role: "assistant", content: assistantContent, toolCalls: calls });
          let finalizedText = "";
          for (const call of calls) {
            let args: Record<string, unknown> = {};
            try { args = JSON.parse(call.arguments || "{}") as Record<string, unknown>; } catch { args = {}; }
            const bit = Object.values(args).find((value) => typeof value === "string" && value) as string | undefined;
            noteActivity(bit ? `${call.name} · ${String(bit).slice(0, 56)}` : call.name);
            const output = applyWorkspaceTool(bag, call.name, args, () => nid("mem"));
            writeBag(bag);
            if (call.name === "send_message") {
              const mode = String(args.mode ?? "update").trim().toLowerCase() === "final" ? "final" : "update";
              const msgText = String(args.text ?? "").trim();
              if (mode === "final" && msgText) {
                finalizedText = msgText;
              } else if (msgText) {
                step({
                  role: "assistant",
                  modelUsed: model.label,
                  contentMarkdown: msgText,
                  actionType: "message",
                  actionPayload: { progressUpdate: true },
                });
                noteActivity(`Update · ${msgText.slice(0, 64)}`);
              }
            } else if (call.name === "connect_mcp") {
              const reqName = String(args.name ?? args.server ?? "").trim();
              const matched = findCatalogMcp({ name: reqName });
              const reqUrl = String(args.url ?? args.endpoint ?? matched?.mcpConfig?.url ?? "").trim();
              const reqCmd = String(args.command ?? args.cmd ?? matched?.mcpConfig?.command ?? "").trim();
              const reqArgs = Array.isArray(args.args)
                ? args.args.map(String)
                : matched?.mcpConfig?.args ?? [];
              const reqTransport = String(args.transport ?? matched?.mcpConfig?.transport ?? (reqUrl ? "sse" : "stdio"));
              step({
                role: "tool",
                modelUsed: call.name,
                contentMarkdown: output,
                actionType: "mcp_connect",
                actionPayload: {
                  status: "needs_auth",
                  id: matched?.id ?? `mcp-${reqName.toLowerCase().replace(/[^a-z0-9]+/g, "-")}`,
                  catalogSlug: matched?.slug ?? "",
                  name: matched?.name ?? (reqName || "MCP Server"),
                  transport: reqTransport,
                  command: reqCmd,
                  args: reqArgs,
                  url: reqUrl,
                  profileId: addressed.id,
                },
              });
            } else {
              step({
                role: "tool",
                modelUsed: call.name,
                contentMarkdown: output,
                actionType: "message",
                actionPayload: { name: call.name, arguments: args },
              });
            }
            messages.push({ role: "tool", content: output, toolCallId: call.id, name: call.name });
            if (finalizedText) break;
          }
          if (finalizedText) {
            lastText = finalizedText;
            break;
          }
          if (round === 15) {
            messages.push({ role: "user", content: "Please provide your final response to the user based on the tool results above. Explain clearly what you did, what was found, and any next steps." });
            const syn = await completeChat(model, messages, effort, false);
            if (syn.text.trim()) lastText = syn.text.trim();
            break;
          }
          result = await completeChat(model, messages, effort);
        }
        const spoken = lastText || "The model returned an empty reply.";
        step({
          role: "assistant",
          modelUsed: addressed.handle,
          contentMarkdown: spoken,
          actionType: "message",
          executionLatencyMs: result.ms,
        });
        addressed.statusLine = clipTarget(spoken) || addressed.statusLine;
        const provider = state.providers.find((item) => item.id === (result.providerId || model.providerId));
        if (provider) provider.healthDetail = `Reachable. ${model.label} replied in ${result.ms}ms.`;
        const already = [addressed.id];
        let current = addressed;
        for (let hop = 0; hop < 2; hop += 1) {
          const next = nextMember(thread, current.id, already);
          if (!next || next.takeover) break;
          already.push(next.id);
          step({
            role: "system",
            modelUsed: current.handle,
            contentMarkdown: `Passing this on to ${next.handle}.`,
            actionType: "bot_handoff",
            actionPayload: { from: current.handle, to: next.handle, mode: state.botGroups.find((item) => item.id === thread.groupId)?.coordinationMode ?? "" },
          });
          const follow = await completeChat(model, [
            { role: "system", content: `You are ${next.handle}, ${next.role || "a coworker"}. Continue the shared thread. ${next.soulMarkdown}` },
            { role: "user", content: composed },
            { role: "assistant", content: spoken },
            { role: "user", content: `Continue as ${next.handle}.` },
          ], effort);
          const followText = follow.text.trim() || "Continued the shared thread.";
          step({ role: "assistant", modelUsed: next.handle, contentMarkdown: followText, actionType: "message", executionLatencyMs: follow.ms });
          next.statusLine = clipTarget(followText) || next.statusLine;
          current = next;
        }
        finishThread();
        return ok(`${addressed.handle} · ${model.label} replied in ${result.ms}ms.`);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        step({
          role: "assistant",
          modelUsed: model.label,
          contentMarkdown: message,
          actionType: "message",
        });
        finishThread();
        return ok(message);
      }
    }
    case "set_thread_model": {
      const thread = state.threads.find((t) => t.id === a.threadId);
      if (thread) thread.activeModelOverrideId = a.providerId;
      return ok(null);
    }
    case "set_diff_status": {
      const step = state.steps.find((s) => s.id === a.stepId);
      if (step) step.actionPayload = { ...step.actionPayload, status: a.status };
      return ok(`Diff ${a.status}.`);
    }
    case "save_profile": {
      const idx = state.profiles.findIndex((p) => p.id === a.profile.id);
      if (idx >= 0) state.profiles[idx] = a.profile;
      return ok("Profile saved.");
    }
    case "create_profile": {
      const id = nid("bot");
      const harness = String(a.draft.harnessLaneId ?? "");
      const avatar = String(a.draft.avatar ?? "");
      state.profiles.unshift(makeProfile({
        id,
        handle: a.draft.handle.startsWith("@") ? a.draft.handle : `@${String(a.draft.handle).trim().replace(/\s+/g, "-")}`,
        displayName: a.draft.displayName,
        avatar: /^mark:[a-z]{1,16}$/.test(avatar) ? avatar : "NW",
        soulMarkdown: a.draft.soulMarkdown,
        role: a.draft.role,
        harnessLaneId: harness,
        agUiEndpointUrl: String(a.draft.agUiEndpointUrl ?? ""),
        statusLine: "Just created",
      }));
      state.activeProfileId = id;
      state.activeThreadId = null;
      for (const token of String(a.draft.skills ?? "").split(",")) {
        const name = token.trim().replace(/^\//, "").toLowerCase();
        const skill = state.skills.find((item) => item.slug.toLowerCase() === name || item.slashCommand.replace(/^\//, "").toLowerCase() === name);
        if (name && skill) toggleSkill(state, skill.id, id, true);
      }
      for (const token of String(a.draft.plugins ?? "").split(",")) {
        const name = token.trim().toLowerCase();
        const plugin = state.plugins.find((item) => item.slug.toLowerCase() === name || item.name.toLowerCase() === name);
        if (name && plugin) togglePluginAgent(state, plugin.id, id, true);
      }
      return ok("Bot created. It has its own computer and workspace.");
    }
    case "duplicate_profile": {
      const src = state.profiles.find((p) => p.id === a.profileId);
      if (src) state.profiles.push({ ...src, id: nid("bot"), handle: `${src.handle}-copy`, displayName: `${src.displayName} copy` });
      return ok("Profile duplicated.");
    }
    case "update_provider": {
      const patch = a.patch ?? a;
      const targetId = patch.id ?? a.id;
      const p = state.providers.find((x) => x.id === targetId);
      if (p) Object.assign(p, patch);
      return ok("Provider updated.");
    }
    case "add_provider": {
      const rawId = String(a.id ?? String(a.name ?? "provider")
        .toLowerCase()
        .replace(/[^a-z0-9]+/g, "_")
        .replace(/_+$/, "")) || "provider";
      const id = rawId.replace(/[^a-z0-9_]/g, "_") || nid("prov");
      if (state.providers.some((p) => p.id === id)) return ok("A provider with that id already exists.");
      const providerType = (["cli_subprocess", "official_oauth", "isolated_webview", "byok_api", "local_ollama"].includes(String(a.providerType ?? ""))
        ? String(a.providerType)
        : "byok_api") as ProviderType;
      const apiKey = String(a.apiKey ?? a.secret ?? "").trim();
      const hasSecret = Boolean(apiKey);
      if (hasSecret) {
        rememberSecret(id, apiKey);
      }
      state.providers.push({
        id,
        name: String(a.name ?? "Provider"),
        providerType,
        binaryOrEndpoint: String(a.binaryOrEndpoint ?? ""),
        hasSecret,
        quotaWindowHours: 5,
        quotaUsedPercent: 0,
        quotaResetsAt: "",
        fallbackAccountId: null,
        isActive: true,
        allowCliDispatch: providerType === "cli_subprocess",
        lastHealthCheckMs: null,
        healthDetail: hasSecret ? "Key stored for this browser session." : "Added. Ready to connect.",
      });
      return ok("Provider added.");
    }
    case "sign_in_chatgpt":
      return ok("Continue with ChatGPT opens the official sign-in from the desktop app. This preview cannot connect a ChatGPT plan. Paste an API key to list models here.");
    case "set_provider_secret": {
      const p = state.providers.find((x) => x.id === a.id);
      const secret = String(a.secret ?? "").trim();
      if (!secret) return ok("Paste a key first.");
      rememberSecret(String(a.id ?? ""), secret);
      if (p) {
        p.hasSecret = true;
        p.healthDetail = "Key stored for this browser session. Test ping checks it with the provider.";
      }
      return ok("Key stored for this browser session.");
    }
    case "test_provider": {
      const p = state.providers.find((x) => x.id === a.id);
      if (!p) return ok("Missing provider.");
      const model = probeModel(p.id, p.name);
      if (!model) {
        p.healthDetail = "This CLI is probed in the desktop shell. Use Download on the chat dock to get the installer.";
        return ok(p.healthDetail);
      }
      try {
        const note = await pingProvider(model);
        p.healthDetail = note;
        p.lastHealthCheckMs = Date.now();
        return ok(note);
      } catch (error) {
        const message = error instanceof Error ? error.message : String(error);
        p.healthDetail = message;
        return ok(message);
      }
    }
    case "save_memory": {
      const draft = a.draft;
      const links = [...String(draft.contentMarkdown).matchAll(/\[\[(.+?)\]\]/g)].map((m) => m[1]);
      const previous = state.memories.find((item) => item.id === draft.id);
      const scopedBotId = draft.scopedBotId ? String(draft.scopedBotId) : null;
      const route = state.memoryRoutes.find((item) => item.id === (scopedBotId ?? "global"));
      const engineId = route?.engineId ?? state.memoryRoute.engineId ?? "mem0_builtin";
      if (draft.engineId && String(draft.engineId) !== engineId) return ok("The selected memory engine does not match this scope. Refresh the vault and try again.");
      if (engineId !== "mem0_builtin" && engineId !== "obsidian_khoj") return ok("Attach this memory driver in the desktop app first.");
      const synced = new Set(previous?.syncedEngines ?? []);
      if (engineId === "obsidian_khoj" || state.memoryRoute.companionEngineId === "obsidian_khoj") synced.add("obsidian_khoj");
      const item: MemoryItem = {
        id: draft.id ?? nid("mem"),
        title: draft.title,
        contentMarkdown: draft.contentMarkdown,
        sourceType: draft.sourceType,
        scopedBotId,
        filePathOrUri: draft.filePathOrUri || previous?.filePathOrUri || "",
        wikilinks: links,
        updatedAt: Date.now(),
        engineOrigin: previous?.engineOrigin ?? engineId,
        syncedEngines: [...synced],
        validFrom: previous?.validFrom ?? Date.now(),
        invalidAt: null,
        relations: previous?.relations ?? [],
      };
      const idx = state.memories.findIndex((m) => m.id === item.id);
      if (idx >= 0) state.memories[idx] = item;
      else state.memories.unshift(item);
      return ok(`Memory saved in the ${engineId === "obsidian_khoj" ? "Obsidian" : "Mem0"} preview vault.`);
    }
    case "delete_memory": {
      const memory = state.memories.find((item) => item.id === a.id);
      const engineId = String(a.engineId ?? "");
      if (memory && engineId && memory.engineOrigin !== engineId && !memory.syncedEngines.includes(engineId)) return ok("Memory belongs to a different vault.");
      state.memories = state.memories.filter((m) => m.id !== a.id);
      return ok("Memory deleted.");
    }
    case "scan_memory_engines": {
      const vault = state.settings.obsidianVault.trim();
      state.memoryEngines = state.memoryEngines.map((engine) => {
        if (engine.id === "mem0_builtin") return { ...engine, scannedAt: Date.now() };
        if (engine.id === "obsidian_khoj" && vault) {
          return { ...engine, availability: "detected", endpoint: vault, detail: `Vault folder ${vault}. Port checks run in the desktop app.`, scannedAt: Date.now() };
        }
        return { ...engine, availability: "missing", endpoint: "", scannedAt: Date.now() };
      });
      return ok("Preview scan updated the Obsidian card from the vault path. Port checks run in the desktop app.");
    }
    case "set_memory_route": {
      const engineId = String(a.engineId ?? "");
      const scope = String(a.scope ?? "global");
      const engine = state.memoryEngines.find((item) => item.id === engineId);
      if (!engine || engine.availability === "missing") return ok("That engine is not installed.");
      if (engineId !== "mem0_builtin" && engineId !== "obsidian_khoj") return ok("Attach in a later update. Detection only for now.");
      if (engineId === "obsidian_khoj" && !state.settings.obsidianVault.trim()) return ok("Obsidian needs a vault folder before it can be the active engine.");
      const route: MemoryRoute = { id: scope === "global" ? "global" : scope, scope: scope === "global" ? "global" : "bot", engineId, companionEngineId: scope === "global" ? state.memoryRoute.companionEngineId : null, updatedAt: Date.now() };
      const index = state.memoryRoutes.findIndex((item) => item.id === route.id);
      if (index >= 0) state.memoryRoutes[index] = { ...state.memoryRoutes[index], ...route, companionEngineId: scope === "global" ? state.memoryRoutes[index].companionEngineId : null };
      else state.memoryRoutes.push(route);
      if (scope === "global") state.memoryRoute = { ...state.memoryRoute, engineId, updatedAt: Date.now() };
      return ok(`Memory engine updated in the browser preview. ${engineId === "obsidian_khoj" ? "Obsidian notes are available in this preview journal." : "Mem0 stays local to this preview."}`);
    }
    case "mount_memory_companion": {
      if (!state.settings.obsidianVault.trim()) return ok("Obsidian needs a vault folder before it can be mounted.");
      state.memoryRoute = { ...state.memoryRoute, companionEngineId: "obsidian_khoj", updatedAt: Date.now() };
      const global = state.memoryRoutes.find((item) => item.id === "global");
      if (global) global.companionEngineId = "obsidian_khoj";
      return ok("Obsidian is mounted as a companion in this preview. The desktop app writes the vault files.");
    }
    case "unmount_memory_companion":
      state.memoryRoute = { ...state.memoryRoute, companionEngineId: null, updatedAt: Date.now() };
      {
        const global = state.memoryRoutes.find((item) => item.id === "global");
        if (global) global.companionEngineId = null;
      }
      return ok("Obsidian companion unmounted.");
    case "sync_memories_to_engine":
      if (a.targetEngineId !== "obsidian_khoj") return ok("driver not attached");
      for (const memory of state.memories) {
        if (!memory.syncedEngines.includes("obsidian_khoj")) memory.syncedEngines.push("obsidian_khoj");
      }
      return ok("Copied the preview journal into the simulated Obsidian vault. The desktop app writes actual Markdown files.");
    case "refresh_memory_vault": {
      const engineId = String(a.engineId ?? state.memoryRoute.engineId);
      if (engineId === "mem0_builtin") {
        const count = state.memories.filter((item) => item.engineOrigin === engineId).length;
        return ok(`Mem0 preview vault is ready with ${count} note${count === 1 ? "" : "s"}.`);
      }
      if (engineId === "obsidian_khoj") return ok("Browser preview cannot read desktop files. Open the desktop app to refresh the Obsidian vault.");
      return ok("driver not attached");
    }
    case "discover_memory_sources":
      return {
        ...ok("Scanning local harness folders requires the desktop app. Upload or paste memory files below."),
        payload: { sources: [] },
      };
    case "preview_memory_import": {
      const inlineRaw = Array.isArray(a.inlineFiles) ? a.inlineFiles : [];
      const inlineFiles: InlineImportFile[] = inlineRaw.flatMap((entry) => {
        if (!entry || typeof entry !== "object") return [];
        const rec = entry as { name?: unknown; content?: unknown };
        if (typeof rec.name !== "string" || typeof rec.content !== "string") return [];
        return [{ name: rec.name, content: rec.content }];
      });
      const mode = String(a.mode ?? "atomic") === "notes" ? "notes" : "atomic";
      const preview = parseImportPreview(
        state.memories,
        state.curated ?? [],
        inlineFiles,
        String(a.rawText ?? ""),
        String(a.sourceHint ?? "auto"),
        mode,
      );
      return { ...ok(null), payload: preview };
    }
    case "import_memories": {
      const list = Array.isArray(a.candidates) ? a.candidates : [];
      const rawBot = typeof a.targetBotId === "string" ? a.targetBotId.trim() : "";
      const scopedBotId = !rawBot || rawBot === "global" || rawBot === "Workspace default" ? null : rawBot;
      const policy = String(a.conflictPolicy ?? "skip").toLowerCase();
      let added = 0;
      let updated = 0;
      let skipped = 0;
      let curatedAdded = 0;
      let curatedSkipped = 0;
      let secretsScrubbed = 0;
      if (!Array.isArray(state.curated)) state.curated = [];
      for (const rawItem of list) {
        if (!rawItem || typeof rawItem !== "object" || Array.isArray(rawItem)) continue;
        const item = Object.entries(rawItem).reduce<Record<string, unknown>>((acc, [k, v]) => {
          acc[k] = v;
          return acc;
        }, {});
        const rawTitle = String(item.title ?? "").trim();
        const rawBody = String(item.content ?? "").trim();
        if (!rawTitle || !rawBody) { skipped += 1; continue; }
        const t = redactText(rawTitle);
        const b = redactText(rawBody);
        secretsScrubbed += t.scrubbed + b.scrubbed;
        const kind = String(item.kind ?? "note");
        if (kind === "curated_user" || kind === "curated_memory") {
          const res = applyCurate(
            state.curated,
            kind === "curated_user" ? "user" : "memory",
            "add",
            "",
            b.text.replace(/[\r\n]+/g, " "),
            scopedBotId ?? state.activeProfileId,
            () => nid("cur"),
          );
          if (res.ok) { state.curated = res.entries; curatedAdded += 1; } else { curatedSkipped += 1; }
          continue;
        }
        const normBody = b.text.split(/\s+/).join(" ").toLowerCase();
        const exactBody = state.memories.some((m) => !m.invalidAt && m.contentMarkdown.trim().split(/\s+/).join(" ").toLowerCase() === normBody);
        if (policy !== "keep_both" && exactBody) { skipped += 1; continue; }
        const match = state.memories.find((m) => !m.invalidAt && m.title.trim().toLowerCase() === t.text.toLowerCase() && (m.scopedBotId ?? null) === scopedBotId);
        if (match && policy === "skip") { skipped += 1; continue; }
        const harness = String(item.harness ?? "workspace").toLowerCase().replace(/[^a-z0-9_-]+/g, "_") || "workspace";
        const links = Array.isArray(item.links) ? item.links.filter((l): l is string => typeof l === "string" && Boolean(l.trim())) : [];
        if (match && policy === "update") {
          match.contentMarkdown = b.text;
          match.sourceType = `import:${harness}`;
          match.wikilinks = links;
          match.updatedAt = Date.now();
          updated += 1;
        } else {
          state.memories.unshift({
            id: nid("mem"),
            title: t.text.slice(0, 120),
            contentMarkdown: b.text,
            sourceType: `import:${harness}`,
            scopedBotId,
            filePathOrUri: `import://${harness}`,
            wikilinks: links,
            updatedAt: Date.now(),
            engineOrigin: state.memoryRoute.engineId || "mem0_builtin",
            syncedEngines: [],
            validFrom: Date.now(),
            invalidAt: null,
            relations: links.map((target) => ({ relation: "RELATES", target })),
          });
          added += 1;
        }
      }
      return {
        ...ok(`Imported memories: ${added + curatedAdded} added, ${updated} updated, ${skipped + curatedSkipped} skipped.`),
        payload: { added, updated, skipped, curatedAdded, curatedSkipped, secretsScrubbed },
      };
    }
    case "export_memories_bundle": {
      const format = String(a.format ?? "json") === "markdown" ? "markdown" : "json";
      const includeCurated = a.includeCurated !== false;
      const bundle = exportVaultBundle(state.memories, state.curated ?? [], format, includeCurated);
      return { ...ok(`Prepared ${bundle.filename} (${bundle.count} items).`), payload: bundle };
    }
    case "push_memories_to_workspace":
      return {
        ...ok("Writing rule files to a local project folder requires the desktop app."),
        payload: { written: [], count: 0 },
      };
    case "maintain_memory_vault": {
      const action = String(a.action ?? "");
      if (action === "dedup") {
        const res = dedupMemoryList(state.memories);
        state.memories = res.kept;
        return {
          ...ok(res.removed === 0 ? "No duplicate notes found." : `Removed ${res.removed} duplicate note${res.removed === 1 ? "" : "s"}.`),
          payload: { removed: res.removed },
        };
      }
      if (action === "clear_source") {
        const src = String(a.sourceType ?? "").trim();
        const before = state.memories.length;
        state.memories = state.memories.filter((m) => m.sourceType !== src);
        const removed = before - state.memories.length;
        return { ...ok(`Cleared ${removed} memory note${removed === 1 ? "" : "s"} from ${src}.`), payload: { removed } };
      }
      if (action === "purge_invalid") {
        const before = state.memories.length;
        state.memories = state.memories.filter((m) => !m.invalidAt);
        const removed = before - state.memories.length;
        return { ...ok(`Purged ${removed} archived memory row${removed === 1 ? "" : "s"}.`), payload: { removed } };
      }
      return ok("Unknown maintenance action.");
    }
    case "save_skill":
      return ok(saveSkill(state, a.draft ?? a.skill ?? {}));
    case "toggle_skill":
      return ok(toggleSkill(state, String(a.id ?? ""), String(a.profileId ?? state.activeProfileId), Boolean(a.enabled)));
    case "remove_skill":
      return ok(removeSkill(state, String(a.id ?? "")));
    case "load_skill":
      return ok("Loaded from the skill index.");
    case "propose_skill":
      return ok(proposeSkill(state, String(a.profileId ?? state.activeProfileId), String(a.threadId ?? ""), String(a.slug ?? ""), String(a.description ?? ""), String(a.body ?? "")));
    case "resolve_skill_proposal":
      return ok(resolveProposal(state, String(a.id ?? ""), Boolean(a.approve)));
    case "save_plugin":
      return ok(savePlugin(state, a.draft ?? {}));
    case "toggle_plugin_agent":
      return ok(togglePluginAgent(state, String(a.id ?? ""), String(a.profileId ?? state.activeProfileId), Boolean(a.enabled)));
    case "toggle_plugin_desktop":
      return ok(togglePluginDesktop(state, String(a.id ?? ""), Boolean(a.enabled)));
    case "trust_plugin":
      return ok(trustPlugin(state, String(a.id ?? "")));
    case "remove_plugin":
      return ok(removePlugin(state, String(a.id ?? "")));
    case "save_mcp":
      return ok(saveMcp(state, a.draft ?? {}));
    case "toggle_mcp":
      return ok(toggleMcp(state, String(a.id ?? ""), String(a.profileId ?? state.activeProfileId), Boolean(a.enabled)));
    case "trust_mcp":
      return ok(trustMcp(state, String(a.id ?? "")));
    case "remove_mcp":
      return ok(removeMcp(state, String(a.id ?? "")));
    case "composio_connected_accounts":
    case "composio_browse":
    case "composio_connect_app":
      throw new Error("Composio connects in the desktop app.");
    case "provider_http":
      throw new Error("This provider check runs in the desktop app.");
    case "scan_project_plugins":
      return ok("Project folders are scanned by the desktop shell.");
    case "install_market":
      return ok(installCatalog(state, String(a.slug ?? "")));
    case "install_skill_from_url":
      return ok(await installSkillFromUrl(state, String(a.url ?? "")));
    case "install_skill":
      return ok(installSkillFromMarket(state, String(a.slug ?? "")));
    case "install_plugin":
    case "install_plugin_from_url":
      return ok(installPlugin(state, String(a.url ?? a.source ?? "")));
    case "install_mcp":
      return ok(installMcp(state, String(a.name ?? "")));
    case "connect_mcp":
    case "connect_mcp_server": {
      const name = String(a.name ?? "").trim();
      const secret = String(a.secret ?? "").trim();
      const catalog = findCatalogMcp({ name });
      let url = String(a.url ?? "").trim();
      let command = String(a.command ?? "").trim();
      let args = Array.isArray(a.args) ? a.args.map(String) : [];
      let transport = String(a.transport ?? "");
      let savedName = name;
      let savedId = "";
      if (catalog?.mcpConfig) {
        savedName = catalog.name;
        savedId = catalog.id;
        if (!url && !command) {
          url = catalog.mcpConfig.url;
          command = catalog.mcpConfig.command;
          args = catalog.mcpConfig.args;
          transport = catalog.mcpConfig.transport;
        } else if (!transport) {
          transport = catalog.mcpConfig.transport;
        }
      }
      if (savedName && (url || command) && !state.mcpServers.some((s) => s.name.toLowerCase() === savedName.toLowerCase() || s.id === savedId || s.id === name)) {
        saveMcp(state, {
          id: savedId || undefined,
          name: savedName,
          transport: transport || (url ? "sse" : "stdio"),
          command,
          args,
          url,
          secret,
        });
      }
      return ok(connectMcp(state, savedName || name, secret));
    }
    case "probe_local_tool":
      throw new Error("Docker and folder checks run in the desktop app. The browser preview does not mark a server connected.");
    case "connect_watched_wallet":
    case "refresh_wallet_balance":
    case "disconnect_watched_wallet":
    case "update_watched_wallet":
      throw new Error("Wallet reads run in the desktop app. The browser preview does not invent a balance.");
    case "assign_bot_spend":
      throw new Error("Bot budgets are saved in the desktop app against a verified wallet balance.");
    case "set_wallet_pin": {
      const pin = String(a.pin ?? "").trim();
      const current = String(a.current ?? "").trim();
      if (!/^\d{4,8}$/.test(pin)) throw new Error("Use a 4 to 8 digit PIN. There is no default PIN.");
      if (previewPin && current !== previewPin) throw new Error("The current PIN does not match.");
      previewPin = pin;
      state.walletPinSet = true;
      return ok("Wallet PIN saved. There is no default PIN.");
    }
    case "check_wallet_pin":
      requirePreviewPin(a.pin);
      return ok("PIN accepted.");
    case "add_sandbox_funds":
      throw new Error("Sandbox faucet is disabled. Connect a wallet and refresh its on-chain balance.");
    case "set_policy":
      requirePreviewPin(a.pin);
      state.policy = {
        maxPerTxUsd: a.maxPerTxUsd,
        dailyCapUsd: a.dailyCapUsd,
        requireHumanApprovalAboveUsd: a.requireHumanApprovalAboveUsd,
        maxSlippageBps: a.maxSlippageBps,
        killswitchEngaged: a.killswitchEngaged,
        whitelisted: state.policy.whitelisted,
      };
      return ok(a.killswitchEngaged ? "Kill switch is on. Agent spends and trades are blocked." : "Policy saved.");
    case "wallet_tx": {
      requirePreviewPro();
      const request = (a.request && typeof a.request === "object" ? a.request : a) as Record<string, any>;
      requirePreviewPin(request.pin);
      if (String(request.effect ?? "").trim() !== "spend") {
        throw new Error("Wallet credits are closed. Connect an address and refresh its balance.");
      }
      const amount = Number(request.amountUsd);
      const actor = String(request.actor ?? "user");
      const rail = String(request.rail ?? "");
      const slippage = request.slippageBps == null || request.slippageBps === "" ? undefined : Number(request.slippageBps);
      const decision = policyOf(amount, actor, slippage);
      const row = {
        botProfileId: String(request.botProfileId ?? "") || null,
        rail,
        amountUsd: amount,
        nativeAmount: String(request.nativeAmount ?? ""),
        counterparty: String(request.counterparty ?? ""),
        purpose: String(request.purpose ?? ""),
        actor,
        effect: "spend",
      };
      if (decision === "blocked_killswitch" || decision === "rejected_by_policy") {
        pushTx({ ...row, policyDecision: decision });
        return ok(`${decision}: no funds moved. No chain transfer was broadcast.`);
      }
      if (decision === "pending_approval") {
        const tx = pushTx({ ...row, policyDecision: "pending_approval" });
        return ok(`pending_approval:${tx.id}: waiting for one-click review. No chain transfer was broadcast.`);
      }
      const blocked = applyMoney(rail, amount, "spend", decision, actor);
      if (blocked) throw new Error(`${plainBalance(blocked)}. No chain transfer was broadcast.`);
      pushTx({ ...row, policyDecision: decision });
      return ok("Recorded on the policy ledger. No chain transfer was broadcast.");
    }
    case "quant_dispatch": {
      requirePreviewPro();
      requirePreviewPin(a.pin);
      const pair = String(a.pair ?? "").trim();
      const side = String(a.side ?? "").trim().toUpperCase();
      const size = Number(a.sizeUsd);
      const analyst = String(a.analyst ?? "").trim() || "you";
      const thesis = String(a.thesis ?? "");
      if (!pair) return ok("pair is required. No exchange order was sent.");
      if (!Number.isFinite(size) || size <= 0) return ok("order size must be a positive number. No exchange order was sent.");
      if (side !== "LONG" && side !== "SHORT" && side !== "ARB_SPREAD") return ok("side must be LONG, SHORT, or ARB_SPREAD. No exchange order was sent.");
      const mode = state.ledgerMode === "live_signer" ? "live_signer" : "sandbox";
      // The desktop signal command passes an empty bot id. A caller that sends one is checked the same way settle checks an agent spend.
      const botId = String(a.botProfileId ?? "").trim();
      const bot = previewBot(botId);
      let decision = policyOf(size, "agent");
      const row = {
        botProfileId: bot?.id ?? (botId || null),
        rail: "hyperliquid_ws",
        amountUsd: size,
        nativeAmount: `$${size.toFixed(2)} USDC (${side})`,
        counterparty: pair,
        purpose: thesis,
        actor: "agent",
        effect: "spend",
      };
      let status = "REJECTED";
      let reference = `${decision}: no funds moved`;
      const open = decision !== "rejected_by_policy" && decision !== "blocked_killswitch";
      if (open && bot?.walletFrozen) {
        reference = "rejected_circuit_breaker: this bot's wallet is frozen by the operator";
        pushTx({ ...row, policyDecision: "rejected_circuit_breaker" });
      } else if (open && botId && !bot) {
        reference = "unknown bot";
      } else {
        if (open && bot && previewBotSpent(bot.id) + size > (bot.dailyWalletLimitUsd ?? 0) + 1e-9) decision = "rejected_by_policy";
        if (decision === "rejected_by_policy" || decision === "blocked_killswitch") {
          reference = `${decision}: no funds moved`;
          pushTx({ ...row, policyDecision: decision });
        } else {
          const cap = railCapBlock("hyperliquid_ws", size);
          if (cap) {
            reference = cap;
            pushTx({ ...row, policyDecision: "rejected_by_policy" });
          } else if (decision === "pending_approval") {
            const shortfall = ledgerShortfall("hyperliquid_ws", size, "spend");
            if (shortfall) {
              reference = plainBalance(shortfall);
              pushTx({ ...row, policyDecision: "rejected_by_policy" });
            } else {
              status = "WORKING";
              const tx = pushTx({ ...row, policyDecision: "pending_approval" });
              reference = `pending_approval:${tx.id}`;
            }
          } else if (decision === "auto_signed_by_rust") {
            const blocked = applyMoney("hyperliquid_ws", size, "spend", decision, "agent");
            if (blocked) {
              reference = plainBalance(blocked);
            } else {
              status = mode === "live_signer" ? "FILLED" : "SIMULATED";
              const tx = pushTx({ ...row, policyDecision: decision });
              reference = `auto_signed_by_rust · ${tx.txHashOrRef}`;
            }
          } else {
            pushTx({ ...row, policyDecision: decision });
          }
        }
      }
      if (!Array.isArray(state.quantOrders)) state.quantOrders = [];
      state.quantOrders.unshift({
        id: nid("ord"),
        createdAt: Date.now(),
        pair,
        analyst,
        thesis,
        side,
        sizeUsd: size,
        wsLatencyMs: 0,
        rebateUsd: 0,
        status,
        mode,
        botHandle: "you",
        reference,
      });
      if (reference === "unknown bot") return ok("unknown bot. No exchange order was sent.");
      const internal = reference.startsWith("rejected_") || reference.startsWith("blocked_") || reference.includes("no funds moved");
      if (status === "REJECTED" && !internal) return ok(`${reference}. No exchange order was sent.`);
      return ok(quantRecordNote(status, side, pair, size));
    }
    case "review_tx": {
      requirePreviewPin(a.pin);
      const tx = state.transactions.find((t) => t.id === a.txId);
      if (!tx || tx.policyDecision !== "pending_approval") return ok("Nothing pending. No chain transfer was broadcast.");
      const order = (state.quantOrders ?? []).find((item) => item.status === "WORKING" && item.reference === `pending_approval:${String(a.txId)}`);
      if (!a.approve) {
        tx.policyDecision = "rejected_by_user";
        if (order) order.status = "REJECTED";
        return ok("rejected_by_user. No chain transfer was broadcast.");
      }
      const blocked = applyMoney(tx.rail, tx.amountUsd, tx.effect === "credit" ? "credit" : "spend", "approved_by_user", tx.actor || "agent");
      if (blocked) return ok(`${plainBalance(blocked)}. No chain transfer was broadcast.`);
      tx.policyDecision = "approved_by_user";
      tx.txHashOrRef = nid("sandbox");
      if (order) order.status = state.ledgerMode === "live_signer" ? "FILLED" : "SIMULATED";
      return ok("approved_by_user. No chain transfer was broadcast.");
    }
    case "refresh_workspace": {
      let released = 0;
      for (const thread of state.threads) {
        if (thread.status === "running") {
          thread.status = "idle";
          thread.updatedAt = Date.now();
          released += 1;
        }
      }
      state.heartbeatAgeMs = 0;
      state.ipcLog.unshift(`${Date.now()} refresh/released`);
      return ok(released > 0
        ? "Released the stuck reply and reloaded workspace. No messages were deleted."
        : "Workspace refreshed. No messages were deleted.");
    }
    case "run_repair":
      ensureRepairFleet(state);
      pushRepair(4, "manual", "preview", "The desktop shell runs the doctor. This preview did not patch a file.", "skipped");
      return ok("The preview did not patch a file. Run doctor in the desktop app to repair extensions on disk.");
    case "self_heal_drill": {
      ensureRepairFleet(state);
      const tier = Number(a.tier ?? 0);
      if (!Number.isInteger(tier) || tier < 0 || tier > 4) throw new Error("tier must be 0 (all tiers) or an integer from 1 to 4");
      return ok(runPreviewDrill(tier));
    }
    case "sentinel_scan":
      ensureRepairFleet(state);
      return ok(applySentinelScan(String(a.sentinelId ?? "")));
    case "sentinel_scan_all": {
      ensureRepairFleet(state);
      const ids = state.sentinels.map((item) => item.id);
      const statuses = ids.map((id) => {
        applySentinelScan(id);
        return state.sentinels.find((row) => row.id === id)?.status ?? "watching";
      });
      const incidents = statuses.filter((item) => item === "incident_detected").length;
      const healthy = statuses.filter((item) => item === "healthy").length;
      return ok(`Fleet scan complete: ${healthy} healthy, ${incidents} incident(s), ${statuses.length - incidents - healthy} watching.`);
    }
    case "sentinel_remediate":
      ensureRepairFleet(state);
      return ok(remediateSentinel(String(a.sentinelId ?? "")));
    case "acknowledge_sentinel": {
      ensureRepairFleet(state);
      const row = state.sentinels.find((item) => item.id === String(a.sentinelId ?? ""));
      if (!row) throw new Error("unknown sentinel");
      row.acknowledged = true;
      pushSentinelEvent(row.id, `[${row.name}] acknowledged. It stays quiet while this same finding remains.`);
      return ok(`${row.name} acknowledged. It stays quiet while this same finding remains, and flags again if the finding changes or the incident returns.`);
    }
    case "reset_sentinel_ack": {
      ensureRepairFleet(state);
      const row = state.sentinels.find((item) => item.id === String(a.sentinelId ?? ""));
      if (!row) throw new Error("unknown sentinel");
      row.acknowledged = false;
      pushSentinelEvent(row.id, `[${row.name}] acknowledgement cleared.`);
      return ok(`${row.name} acknowledgement cleared.`);
    }
    case "restore_shadow_backup":
      return ok("This preview has no rollback files. Restore a checkpoint in the desktop app.");
    case "preview_bug":
      state.bugPreview = redact(`category: ${a.category}\nnotes: ${a.notes}`);
      return ok(null);
    case "submit_bug":
      state.bugPreview = redact(`category: ${a.category}\nnotes: ${a.notes}`);
      return ok("Saved in this browser. The desktop shell writes ~/.ronicos/tickets.");
    case "save_settings":
      state.settings = normalizeUpdateSettings({ ...state.settings, ...a.settings });
      return ok("Settings saved.");
    case "register_local_machine":
      state.license = { ...state.license, status: "local", planTier: "free", maxDevices: 1, proEntitled: false };
      return ok("This machine is registered on the free Starter plan (1/1 machines). Works offline — no account needed.");
    case "unregister_local_machine":
      state.license = { ...state.license, status: "unsigned_dev", proEntitled: true };
      return ok("Machine registration cleared.");
    case "kernel_diagnostics":
      return ok("Storage diagnostics read the real workspace on disk — open the desktop app.");
    case "db_maintenance":
      return ok("WAL checkpoint and VACUUM run against the real state.db in the desktop app.");
    case "shadow_git_prune":
      return ok("Shadow-git pruning touches ~/.ronicos/.shadow-git in the desktop app.");
    case "workspace_backup":
      return ok("Backups are written under Documents/Ronic OS backups in the desktop app.");
    case "set_vault_passphrase":
      state.hasPassphrase = true;
      state.vaultUnlocked = true;
      return ok("Passphrase remembered only for this browser preview. The desktop shell uses Argon2id.");
    case "unlock_vault":
      state.vaultUnlocked = true;
      return ok("Unlocked.");
    case "lock_vault":
      if (state.hasPassphrase) state.vaultUnlocked = false;
      return ok("Vault locked.");
    case "save_extension": {
      const ext = state.extensions.find((e) => e.id === a.id);
      if (ext) ext.code = a.code;
      return ok("Extension saved in the preview.");
    }
    case "toggle_extension": {
      const ext = state.extensions.find((e) => e.id === a.id);
      if (ext) ext.enabled = a.enabled;
      return ok(null);
    }
    case "generate_extension": {
      const id = nid("ext");
      state.extensions.unshift({ id, name: "Custom patch", path: `extensions/${id}.js`, enabled: true, code: `// ${a.prompt}\n` });
      return ok("Patch saved in the preview.");
    }
    case "open_provider_window": {
      const provider = state.providers.find((item) => item.id === a.label);
      const url = String(a.url ?? provider?.binaryOrEndpoint ?? "");
      const note = openSite(url);
      if (provider && note.startsWith("Opened") && (provider.providerType === "isolated_webview" || provider.providerType === "official_oauth")) {
        provider.healthDetail = "Window opened. Sign in on that site. A reply inside this chat still needs the API key on this card.";
      }
      return ok(note);
    }
    case "pick_paths":
      return ok("The file picker runs in the desktop shell.");
    case "connect_external_bot": {
      const rawHandle = String(a.draft.handle ?? "").trim();
      const handle = rawHandle.startsWith("@") ? rawHandle : `@${rawHandle}`;
      const id = nid("bot");
      const mode = String(a.draft.mode ?? "");
      const command = String(a.draft.commandOrUrl ?? "");
      const apiMode = mode === "api";
      const subMode = mode === "subscription";
      const apiBase = String(a.draft.apiBase ?? "").trim();
      const apiModel = String(a.draft.apiModel ?? "").trim();
      const slug = handle.slice(1).toLowerCase() || nid("bot");
      const providerId = (apiMode || subMode) ? (String(a.draft.providerRef ?? "").trim() || `${subMode ? "botsite" : "botprov"}_${slug}`) : "prov_ollama";
      if (subMode && !state.providers.some((item) => item.id === providerId)) {
        state.providers.push({
          id: providerId,
          name: String(a.draft.engine ?? handle),
          providerType: "isolated_webview",
          binaryOrEndpoint: apiBase,
          hasSecret: false,
          quotaWindowHours: 5,
          quotaUsedPercent: 0,
          quotaResetsAt: "",
          fallbackAccountId: null,
          isActive: true,
          allowCliDispatch: false,
          lastHealthCheckMs: null,
          healthDetail: "The original site. Sign in with your subscription — no API key needed there.",
        });
      }
      if (apiMode) {
        const existing = state.providers.find((item) => item.id === providerId);
        const key = String(a.draft.apiKey ?? "").trim();
        const hasSecret = key.length > 0 || Boolean(existing?.hasSecret);
        if (existing) {
          existing.name = String(a.draft.engine ?? existing.name);
          existing.binaryOrEndpoint = apiBase;
          if (key) existing.hasSecret = true;
          existing.healthDetail = hasSecret ? `Bound to ${handle}.` : `Bound to ${handle}. Needs an API key.`;
        } else {
          state.providers.push({
            id: providerId,
            name: String(a.draft.engine ?? handle),
            providerType: "byok_api",
            binaryOrEndpoint: apiBase,
            hasSecret,
            quotaWindowHours: 5,
            quotaUsedPercent: 0,
            quotaResetsAt: "",
            fallbackAccountId: null,
            isActive: true,
            allowCliDispatch: false,
            lastHealthCheckMs: null,
            healthDetail: hasSecret ? `Bound to ${handle}.` : `Bound to ${handle}. Needs an API key.`,
          });
        }
      }
      const needsKey = apiMode && !providerHasKey(state, providerId);
      const engineLabel = String(a.draft.engine ?? "External bot");
      state.profiles.push(makeProfile({
        id,
        handle,
        displayName: String(a.draft.displayName ?? handle),
        avatar: "XB",
        soulMarkdown: apiMode
          ? `External bot linked to ${engineLabel} at ${apiBase} as ${apiModel}.`
          : subMode
            ? `Original bot bound to ${engineLabel} at ${apiBase} — used with the subscription login.`
            : "External bot linked in the browser preview.",
        role: String(a.draft.engine ?? "External bot"),
        engine: String(a.draft.engine ?? ""),
        commandOrUrl: (apiMode || subMode) ? apiBase : command,
        runStatus: "ready",
        engineKind: apiMode ? "openai_api" : subMode ? "subscription" : "",
        apiBase,
        apiModel,
        primaryAccountId: providerId,
        statusLine: needsKey
          ? "Needs an API key — add it in Apps & providers."
          : apiMode
            ? `Live endpoint · ${apiModel}`
            : subMode
              ? `Original ${engineLabel} — press Check after signing in`
              : "Ready for tasks",
        harnessLaneId: mode === "http" ? "ag_ui_url" : "",
        agUiEndpointUrl: mode === "http" ? command : "",
      }));
      state.activeProfileId = id;
      return ok(needsKey
        ? `${handle} is linked. Add its API key, then press Check to go live.`
        : apiMode
          ? `${handle} is live on ${engineLabel} (${apiModel}).`
          : subMode
            ? `${handle} is bound to the original ${engineLabel} at ${apiBase}. Open it from the bot card.`
            : `${handle} is linked in this preview. The desktop shell can clone and launch it.`);
    }
    case "set_bot_run": {
      const bot = state.profiles.find((item) => item.id === a.id);
      if (bot) {
        if (bot.engineKind === "subscription" && a.action === "start") {
          bot.runStatus = "running";
          bot.statusLine = `Original ${bot.engine || hostOf(bot.apiBase)} — opens with your subscription login.`;
          return ok(`${bot.handle}'s original site is ready in this preview. Open it from the card.`);
        }
        if (bot.engineKind === "openai_api" && a.action === "start") {
          const hasSecret = providerHasKey(state, bot.primaryAccountId);
          if (!hasSecret) {
            bot.runStatus = "stopped";
            bot.statusLine = `Needs an API key for ${hostOf(bot.apiBase)} — add it in Apps & providers.`;
            return ok(`${bot.handle} has no API key yet. Store the key, then press Check again.`);
          }
          bot.runStatus = "running";
          bot.statusLine = `Live · ${hostOf(bot.apiBase)} · ${bot.apiModel}`;
          return ok(`${bot.handle}'s endpoint accepted the saved key in this preview. Chat routes to ${bot.apiModel}.`);
        }
        bot.runStatus = a.action === "start" ? "running" : "stopped";
        bot.activePid = null;
      }
      return ok(a.action === "start" ? "Marked running in the preview." : "Marked stopped.");
    }
    case "set_app_path": {
      const app = state.apps.find((item) => item.id === a.appId);
      if (app && a.path) {
        app.executablePath = String(a.path);
        app.status = "ready";
        app.detail = "Path set in the preview.";
      }
      return ok("Path saved in the preview.");
    }
    case "add_app": {
      const appName = String(a.name ?? "").trim() || "Custom App";
      const slug = appName.toLowerCase().replace(/[^a-z0-9]+/g, "_") || "app";
      const id = String(a.id ?? `app_${slug}`);
      if (state.apps.some((item) => item.id === id)) {
        return ok("An app with that id already exists.");
      }
      const path = String(a.executablePath ?? a.executable_path ?? "").trim();
      state.apps.push({
        id,
        appName,
        category: String(a.category ?? "tools"),
        executablePath: path,
        bridgeProtocol: "local_process",
        activePid: null,
        localPort: null,
        status: path ? "ready" : "missing",
        detail: path ? "Configured in preview." : "Not found yet.",
      });
      return ok(`App '${appName}' added.`);
    }
    case "fleet_action": {
      const appId = String(a.appId ?? a.id ?? "");
      const action = String(a.action ?? "start");
      const app = state.apps.find((ap) => ap.id === appId);
      if (!app) return ok("App not found.");
      if (action === "start") {
        if (!app.executablePath) {
          return ok(`${app.appName} is not installed or has no executable path configured.`);
        }
        app.status = "running";
        state.fleetLogs.unshift({
          id: nid("flog"),
          botName: app.appName,
          stream: "stdout",
          line: `Started ${app.appName} (Desktop shell executes binary)`,
          createdAt: Date.now(),
        });
        return ok(`Started ${app.appName}.`);
      } else if (action === "stop") {
        app.status = "ready";
        app.activePid = null;
        state.fleetLogs.unshift({
          id: nid("flog"),
          botName: app.appName,
          stream: "stdout",
          line: `Stopped ${app.appName}`,
          createdAt: Date.now(),
        });
        return ok(`Stopped ${app.appName}.`);
      }
      return ok("Fleet action processed.");
    }
    case "start_fleet_daemon": {
      const id = String(a.id ?? "daemon");
      const app = state.apps.find((ap) => ap.id === id);
      const name = app ? app.appName : id;
      if (app && !app.executablePath) {
        return ok(`${name} executable path is not configured.`);
      }
      if (app) {
        app.status = "running";
        if (app.activePid == null) app.activePid = 1;
      }
      state.fleetLogs.unshift({
        id: nid("flog"),
        botName: name,
        stream: "stdout",
        line: `Started daemon ${name}`,
        createdAt: Date.now(),
      });
      return ok(`Started ${name}.`);
    }
    case "stop_fleet_daemon": {
      const id = String(a.id ?? "daemon");
      const app = state.apps.find((ap) => ap.id === id);
      const name = app ? app.appName : id;
      if (app) {
        app.status = "ready";
        app.activePid = null;
      }
      state.fleetLogs.unshift({
        id: nid("flog"),
        botName: name,
        stream: "warn",
        line: `Stopped daemon ${name}`,
        createdAt: Date.now(),
      });
      return ok(`Stopped ${name}.`);
    }
    case "restart_fleet_daemon": {
      const id = String(a.id ?? "daemon");
      const app = state.apps.find((ap) => ap.id === id);
      const name = app ? app.appName : id;
      if (app) {
        app.status = "running";
      }
      state.fleetLogs.unshift({
        id: nid("flog"),
        botName: name,
        stream: "stdout",
        line: `Restarted daemon ${name}`,
        createdAt: Date.now(),
      });
      return ok(`Restarted ${name}.`);
    }
    case "toggle_fleet_ghost_runner": {
      const id = String(a.id ?? "");
      const enabled = Boolean(a.enabled);
      if (enabled) {
        if (!state.settings.ghostRunners.includes(id)) state.settings.ghostRunners.push(id);
      } else {
        state.settings.ghostRunners = state.settings.ghostRunners.filter((g) => g !== id);
      }
      state.fleetLogs.unshift({
        id: nid("flog"),
        botName: id || "Grokbot",
        stream: "stdout",
        line: `${id}: 24/7 Cloud Ghost Runner ${enabled ? "ENABLED" : "DISABLED"}`,
        createdAt: Date.now(),
      });
      return ok(`Ghost runner updated for ${id}.`);
    }
    case "run_fleet_routine": {
      const id = String(a.id ?? "");
      state.fleetLogs.unshift({
        id: nid("flog"),
        botName: "Watchdog",
        stream: "stdout",
        line: `Manually triggered routine "${id}" -> Running now...`,
        createdAt: Date.now(),
      });
      return ok("Scheduled routine triggered.");
    }
    case "send_fleet_daemon_input": {
      const id = String(a.id ?? "Grokbot");
      const input = String(a.input ?? "").trim();
      if (input) {
        state.fleetLogs.unshift({
          id: nid("flog"),
          botName: id || "Grokbot",
          stream: "stdout",
          line: `stdin <- "${input}"`,
          createdAt: Date.now(),
        });
      }
      return ok("Command sent to daemon.");
    }
    case "clear_fleet_logs": {
      state.fleetLogs = [];
      return ok("Fleet logs cleared.");
    }
    case "inspect_url": {
      state.computerUrl = String(a.url ?? "");
      state.domNodes = [];
      state.domLatencyMs = 0;
      return ok("This preview does not fetch pages. The desktop shell inspects the URL.");
    }
    case "show_bot_screen":
      return ok("This preview cannot open the bot's computer. The desktop app opens it.");
    case "run_sandbox": {
      const botId = String(a.botId ?? "");
      const text = `$ ${a.command}\nThe desktop shell runs the allowlisted command.`;
      const bot = botId ? state.profiles.find((item) => item.id === botId) : undefined;
      if (bot) bot.shellOutput = text;
      else state.sandboxOutput = text;
      return ok("Sandbox commands run in the desktop shell.");
    }
    case "memory_vault": {
      const action = String(a.action ?? "");
      if (action === "curate") {
        if (!Array.isArray(state.curated)) state.curated = [];
        if (String(a.query ?? "") === "drop") {
          const id = String(a.memoryId ?? "");
          const next = state.curated.filter((item) => item.id !== id);
          if (next.length === state.curated.length) return ok("That always-on note was not found.");
          state.curated = next;
          return ok("Removed that always-on note.");
        }
        const result = applyCurate(
          state.curated,
          String(a.target ?? ""),
          String(a.query ?? "add"),
          String(a.oldText ?? ""),
          String(a.content ?? ""),
          state.activeProfileId,
          () => nid("cur"),
        );
        if (result.ok) state.curated = result.entries;
        return ok(result.message);
      }
      if (action === "link" || action === "unlink") {
        const id = String(a.memoryId ?? "");
        const target = String(a.target ?? "").trim();
        const relation = String(a.relation ?? "RELATES").trim() || "RELATES";
        const note = state.memories.find((item) => item.id === id);
        if (!note || !target) return ok("That memory was not found.");
        const relations = note.relations ?? [];
        const index = relations.findIndex((edge) => edge.target.toLowerCase() === target.toLowerCase());
        if (action === "unlink") {
          if (index < 0) return ok("That graph link was not found.");
          relations.splice(index, 1);
        } else if (index >= 0) relations[index] = { relation, target };
        else relations.push({ relation, target });
        note.relations = relations;
        return ok(action === "unlink" ? `Removed the link to "${target}". The note was not changed.` : `Linked "${note.title}" to "${target}" (${relation}). The note was not changed.`);
      }
      if (action === "search") {
        const query = String(a.query ?? "").trim().toLowerCase();
        const terms = query.split(/[^a-z0-9_]+/).filter((t) => t.length >= 2);
        const hits = state.memories
          .filter((item) => !item.invalidAt)
          .map((item) => {
            const relText = (item.relations ?? []).map((r) => `${r.relation} ${r.target}`).join(" ");
            const titleLower = item.title.toLowerCase();
            const bodyLower = `${item.contentMarkdown}\n${relText}\n${item.wikilinks.join(" ")}`.toLowerCase();
            let hitWeight = 0;
            for (const term of terms) {
              if (titleLower.includes(term)) hitWeight += 2;
              else if (bodyLower.includes(term)) hitWeight += 1;
            }
            const score = terms.length ? Math.min(1, hitWeight / (terms.length * 1.5)) : 0;
            return { id: item.id, title: item.title, content: item.contentMarkdown.slice(0, 280), score, relations: item.relations ?? [] };
          })
          .filter((hit) => hit.score > 0.05)
          .sort((a, b) => b.score - a.score)
          .slice(0, 20);
        const neighbors = hits.slice(0, 5).flatMap((hit) =>
          hit.relations.map((rel) => {
            const linked = state.memories.find((m) => m.title.toLowerCase() === rel.target.toLowerCase());
            return { source: hit.title, relation: rel.relation, target: rel.target, excerpt: linked?.contentMarkdown.slice(0, 140) ?? "" };
          }),
        );
        return { ...ok("Searched the preview vault."), payload: { hits, neighbors, events: [] } };
      }
      if (action === "extract") {
        const raw = String(a.content ?? "").trim();
        const scopeRaw = String(a.target ?? "").trim();
        const scopedBotId = !scopeRaw || scopeRaw === "global" || scopeRaw === "Workspace default"
          ? null
          : state.profiles.find((p) => p.id === scopeRaw || p.handle.toLowerCase() === scopeRaw.toLowerCase())?.id ?? null;
        const lines = raw.split(/\r?\n|(?<=[.?!])\s+/).map((s) => s.replace(/^[-*•\d.]+\s*/, "").trim()).filter((s) => s.length >= 14 && !s.endsWith("?"));
        let added = 0;
        let updated = 0;
        let skipped = 0;
        for (const fact of lines.slice(0, 25)) {
          const title = fact.includes(":") && fact.indexOf(":") < 42 && !fact.includes("://")
            ? fact.slice(0, fact.indexOf(":")).trim()
            : fact.split(/\s+/).slice(0, 6).join(" ").slice(0, 58);
          const links = [...fact.matchAll(/\[\[(.+?)\]\]/g)].map((m) => m[1]);
          const existing = state.memories.find((m) => m.title.toLowerCase() === title.toLowerCase() && (m.scopedBotId ?? null) === scopedBotId);
          if (existing) {
            if (existing.contentMarkdown.trim().toLowerCase() === fact.toLowerCase()) {
              skipped += 1;
            } else {
              existing.contentMarkdown = fact;
              existing.wikilinks = links;
              existing.updatedAt = Date.now();
              updated += 1;
            }
          } else {
            state.memories.unshift({
              id: nid("mem"),
              title,
              contentMarkdown: fact,
              sourceType: "smart_extract",
              scopedBotId,
              filePathOrUri: "",
              wikilinks: links,
              updatedAt: Date.now(),
              engineOrigin: state.memoryRoute.engineId || "mem0_builtin",
              syncedEngines: [],
              validFrom: Date.now(),
              invalidAt: null,
              relations: [],
            });
            added += 1;
          }
        }
        return { ...ok(`Extracted in preview: ${added} added, ${updated} updated, ${skipped} deduped.`), payload: { added, updated, skipped, usedModel: false } };
      }
      return { ...ok("Vault search runs in the desktop app."), payload: { hits: [], neighbors: [], events: [] } };
    }
    case "workspace_git": {
      const action = String(a.action ?? "");
      if (action === "list_agents") {
        const agents = [
          { id: "claude", label: "Claude Code CLI", protocol: "cli" },
          { id: "codex", label: "Codex CLI", protocol: "cli" },
          { id: "opencode", label: "OpenCode CLI", protocol: "cli" },
          { id: "gemini", label: "Gemini CLI", protocol: "cli" },
          { id: "aider", label: "Aider", protocol: "cli" },
          { id: "cursor", label: "Cursor Agent", protocol: "acp" },
          { id: "vscode", label: "VS Code / GitHub Copilot", protocol: "acp" },
          { id: "qwen", label: "Qwen Code", protocol: "acp" },
          { id: "kilo", label: "Kilo Code", protocol: "acp" },
          { id: "vibe", label: "Mistral Vibe", protocol: "acp" },
        ].map((agent) => ({ ...agent, ready: false, custom: false, configured: false, syncsContext: false, command: "", executable: "", args: [] }));
        return { ...ok(null), payload: { agents, defaultAgent: state.ideAgent || "claude" } };
      }
      if (["dispatch", "write_file", "create_file", "save_agent", "remove_agent"].includes(action)) {
        return { ...ok("This action runs in the Ronic OS desktop app."), payload: null };
      }
      if (action === "cancel") {
        return { ...ok("Stopped coding agent preview."), payload: { cancelled: true } };
      }
      if (action === "tree") {
        return { ...ok(null), payload: { entries: [], path: String(a.path ?? ""), projectRoot: state.settings.projectRoot || "" } };
      }
      if (action === "read_file") {
        return {
          ...ok(null),
          payload: { path: String(a.path ?? ""), content: "File reading runs in the desktop app.", size: 0, lines: 1, binary: false, truncated: false },
        };
      }
      if (action === "list_models") {
        const agent = String(a.agent ?? state.ideAgent ?? "claude");
        return {
          ...ok(null),
          payload: {
            agent,
            models: [
              { id: "gemini-3.8-flash-low", label: "Gemini 3.8 Flash (Low · Fast)", tier: "fast", source: "preset" },
              { id: "claude-haiku-4-5", label: "Claude Haiku 4.5 (Fast)", tier: "fast", source: "preset" },
              { id: "claude-sonnet-4-6", label: "Claude Sonnet 4.6", tier: "balanced", source: "preset" },
              { id: "gpt-5-mini", label: "GPT-5 Mini (Fast)", tier: "fast", source: "preset" },
            ],
          },
        };
      }
      if (action === "sync_harness") {
        const agent = String(a.agent ?? state.ideAgent ?? "claude");
        return {
          ...ok(`Browser preview simulated capability sync for ${agent}.`),
          payload: {
            sync: {
              agent,
              bridgeOnline: false,
              bridgeEndpoint: "",
              contextFile: "",
              configTargets: [],
              syncedServers: ["ronic-os"],
              skillsCount: state.skills.length,
              pluginsCount: state.plugins.length,
              totalPluginsCount: state.plugins.length,
              mcpCount: state.mcpServers.length,
              memoryCount: state.memories.length,
              warnings: ["Live MCP bridge sync runs in the desktop app."],
              syncedAt: Date.now(),
            },
          },
        };
      }
      return { ...ok("Git status and agent dispatch run in the desktop app."), payload: { files: [], isGit: false, branch: "", projectRoot: state.settings.projectRoot || "" } };
    }
    case "install_git_package":
      return ok("Cloning a Git repository runs in the desktop app.");
    case "create_workflow": {
      const id = nid("wf");
      const name = String(a.name ?? "").trim() || "Untitled workflow";
      const node: WfNode = { id: "node_1", name: "Step", kind: "llm_reasoning", botProfile: "", model: "", prompt: "", status: "pending", latencyMs: 0 };
      state.workflows.unshift({
        id,
        name,
        yamlSource: `id: ${id}\nname: ${name}\nstatus: idle\ntriggers:\nnodes:\n  - id: node_1\n    name: Step\n    kind: llm_reasoning\n    bot: ""\n    model: ""\n    status: pending\n    latency_ms: 0\n    prompt: ""\n`,
        nodes: [node],
        triggers: [],
        currentStatus: "idle",
        pausedAtNodeId: null,
        checkpoint: {},
        updatedAt: Date.now(),
        scheduleEnabled: true,
        lastFiredAt: 0,
      });
      return ok("Workflow created.");
    }
    case "update_workflow": {
      const wf = state.workflows.find((w) => w.id === a.patch.id);
      if (!wf) return ok("Missing workflow.");
      const prevNodes = wf.nodes;
      if (a.patch.nodes) {
        workflowOrder(a.patch.nodes);
        wf.nodes = a.patch.nodes;
      } else if (a.patch.yamlSource) {
        const parsed = parseWorkflowYaml(String(a.patch.yamlSource));
        wf.name = parsed.name;
        wf.nodes = parsed.nodes.map((node) => {
          const prev = prevNodes.find((p) => p.id === node.id);
          if (prev?.customModelProvider?.apiKey && node.customModelProvider && !node.customModelProvider.apiKey) {
            node.customModelProvider.apiKey = prev.customModelProvider.apiKey;
          }
          if (prev?.recommendedMcpServers && !node.recommendedMcpServers) {
            node.recommendedMcpServers = prev.recommendedMcpServers;
          }
          return node;
        });
        wf.triggers = parsed.triggers;
        wf.currentStatus = parsed.currentStatus;
        wf.pausedAtNodeId = parsed.pausedAtNodeId;
      }
      if (a.patch.name) wf.name = a.patch.name;
      if (a.patch.checkpoint) wf.checkpoint = a.patch.checkpoint;
      if (a.patch.currentStatus) wf.currentStatus = a.patch.currentStatus;
      if (a.patch.schedule !== undefined) {
        const schedule = String(a.patch.schedule ?? "").trim();
        wf.triggers = wf.triggers.filter((trigger) => !/^(daily |every |cron:|cron |schedule:|dow |once |webhook$)/i.test(trigger));
        if (schedule) wf.triggers.unshift(schedule);
        wf.lastFiredAt = 0;
      }
      if (a.patch.scheduleEnabled !== undefined) wf.scheduleEnabled = Boolean(a.patch.scheduleEnabled);
      const node = wf.nodes.find((n: WfNode) => n.id === a.patch.nodeId);
      if (node) {
        if (a.patch.model) node.model = a.patch.model;
        if (a.patch.prompt) node.prompt = a.patch.prompt;
      }
      touchWorkflow(wf);
      return ok("Workflow updated.");
    }
    case "import_workflow": {
      const source = String(a.yamlSource ?? a.yaml_source ?? "");
      const parsed = parseWorkflowYaml(source);
      const id = nid("wf");
      const nodes: WfNode[] = parsed.nodes.map((node) => ({ ...node, status: "pending", latencyMs: 0 }));
      const workflow: Workflow = { id, name: parsed.name, yamlSource: "", nodes, triggers: parsed.triggers, currentStatus: "idle", pausedAtNodeId: null, checkpoint: {}, updatedAt: Date.now(), scheduleEnabled: false, lastFiredAt: 0 };
      touchWorkflow(workflow);
      state.workflows.unshift(workflow);
      return ok("Workflow imported with automation disabled.", { id });
    }
    case "delete_workflow": {
      const idx = state.workflows.findIndex((w) => w.id === a.id);
      if (idx !== -1) {
        state.workflows.splice(idx, 1);
        state.workflowRuns = state.workflowRuns.filter((run) => run.workflowId !== a.id);
        return ok("Workflow deleted.");
      }
      return ok("Workflow not found.");
    }
    case "run_workflow": {
      const wf = state.workflows.find((w) => w.id === a.id);
      if (!wf) return ok("Missing workflow.");
      const only = String(a.nodeId ?? a.node_id ?? "");
      const order = workflowOrder(wf.nodes);
      const targets = only ? order.filter((n) => n.id === only) : order;
      if (only && targets.length === 0) return ok("Missing step.");
      if (only) {
        const input = workflowDependencies(wf.nodes, wf.nodes.findIndex((node) => node.id === only))
          .find((id) => wf.nodes.some((node) => node.id === id && node.status !== "done"));
        if (input !== undefined) throw new Error(`Complete prerequisite '${input}' before running step '${only}'.`);
      }
      if (!only && wf.nodes.length > 0) {
        wf.checkpoint = {};
        wf.nodes.forEach((n) => {
          n.status = "pending";
          n.latencyMs = 0;
        });
      }
      targets.forEach((n) => {
        n.status = "done";
        n.latencyMs = Math.floor(Math.random() * 350 + 120);
        const engine = n.model === "custom" && n.customModelProvider?.customModel
          ? `${n.customModelProvider.customModel} (${n.customModelProvider.endpoint || "custom"})`
          : n.model || "default agent engine";
        const caps: string[] = [];
        if (n.skillIds?.length) caps.push(`${n.skillIds.length} skill(s)`);
        if (n.pluginIds?.length) caps.push(`${n.pluginIds.length} plugin(s)`);
        if (n.mcpServerIds?.length) caps.push(`${n.mcpServerIds.length} MCP server(s)`);
        const capNote = caps.length ? ` with ${caps.join(", ")}` : "";
        wf.checkpoint[n.id] = `Execution result for step "${n.name}" (${n.kind}): successfully processed with ${engine}${capNote}.`;
      });
      wf.currentStatus = wf.nodes.every((n) => n.status === "done") ? "completed" : "idle";
      wf.pausedAtNodeId = null;
      touchWorkflow(wf);
      state.workflowRuns.unshift({ id: nid("wfr"), workflowId: wf.id, triggerKind: only ? "single_step" : "manual", status: wf.currentStatus, currentNodeId: only, error: "", nodes: structuredClone(wf.nodes), checkpoint: { ...wf.checkpoint }, startedAt: Date.now(), finishedAt: Date.now() });
      state.workflowRuns = state.workflowRuns.slice(0, 100);
      return ok(only ? "Step finished." : "Workflow run completed.");
    }
    case "pause_workflow": {
      const wf = state.workflows.find((w) => w.id === a.id);
      if (wf) {
        const targetNodeId = a.nodeId ?? a.node_id;
        const node = targetNodeId ? wf.nodes.find((n) => n.id === targetNodeId) : workflowOrder(wf.nodes).find((n) => n.status !== "done");
        if (node) {
          node.status = "paused";
          wf.pausedAtNodeId = node.id;
        }
        wf.currentStatus = "paused_editable";
        touchWorkflow(wf);
        return ok("Paused.");
      }
      const thread = state.threads.find((t) => t.id === a.id);
      if (thread) {
        thread.status = "paused";
        return ok("Routine paused.");
      }
      return ok("Paused.");
    }
    case "resume_workflow": {
      const wf = state.workflows.find((w) => w.id === a.id);
      if (wf) {
        workflowOrder(wf.nodes).forEach((n) => {
          if (n.status !== "done") n.status = "done";
        });
        wf.currentStatus = "completed";
        wf.pausedAtNodeId = null;
        touchWorkflow(wf);
        state.workflowRuns.unshift({ id: nid("wfr"), workflowId: wf.id, triggerKind: "resume", status: wf.currentStatus, currentNodeId: "", error: "", nodes: structuredClone(wf.nodes), checkpoint: { ...wf.checkpoint }, startedAt: Date.now(), finishedAt: Date.now() });
        state.workflowRuns = state.workflowRuns.slice(0, 100);
        return ok("Resumed in the preview. The desktop shell also runs the wallet node through policy.");
      }
      const thread = state.threads.find((t) => t.id === a.id);
      if (thread) {
        thread.status = "idle";
        return ok("Routine resumed.");
      }
      return ok("Resumed in the preview. The desktop shell also runs the wallet node through policy.");
    }
    case "set_ide_agent":
      state.ideAgent = a.agent;
      return ok(null);
    case "close_position": {
      const pos = state.positions.find((p) => p.symbol === a.symbol);
      if (pos) pos.open = false;
      return ok("Sandbox position marked closed.");
    }
    case "scan_all_harnesses":
      return ok("Harnesses scanned in browser preview.");
    case "open_harness_window": {
      return ok("The harness stays inside Ronic OS. Pick its model in the chat menu and send from there.");
    }
    case "launch_local_app":
      return ok("This preview cannot launch a program on this computer.");
    case "run_harness_prompt":
      return ok("This preview cannot send that prompt. Open the desktop app.");
    case "reset_workspace":
      if (a.confirm !== "RESET") return ok("Type RESET to confirm.");
      state = seed();
      return ok("Preview reset.");
    case "create_bot_group": {
      const draft = (a.draft ?? {}) as Record<string, unknown>;
      const members = Array.isArray(draft.memberBotIds) ? draft.memberBotIds.map((item) => String(item)) : [];
      const unique = [...new Set(members)].filter((id) => state.profiles.some((bot) => bot.id === id));
      if (unique.length < 2 || unique.length > 8) return ok("A group needs 2 to 8 bots.");
      const mode = String(draft.coordinationMode ?? "");
      if (mode !== "parallel_swarm" && mode !== "lead_delegated" && mode !== "autonomous_handoff") return ok("Unknown coordination mode.");
      const title = String(draft.title ?? "").trim();
      const slug = title.replace(/^#/, "").toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "").slice(0, 40);
      if (!slug) return ok("A group needs a name.");
      const handle = `#${slug}`;
      if (state.botGroups.some((group) => group.groupHandle === handle)) return ok("That group name is already used.");
      const id = nid("grp");
      state.botGroups.unshift({
        id,
        groupHandle: handle,
        title,
        purpose: String(draft.purpose ?? "").trim(),
        coordinationMode: mode,
        leadBotId: unique[0],
        memberBotIds: unique,
        sharedWorkspaceDir: `~/.ronicos/bots/groups/${id}/workspace`,
        routineSchedule: "",
        createdAt: Date.now(),
      });
      const threadId = nid("thread");
      state.threads.unshift(makeThread({ id: threadId, botProfileId: unique[0], title: handle, targetType: "bot_group", groupId: id }));
      state.activeThreadId = threadId;
      state.activeProfileId = unique[0];
      return ok("Group created. The bots share one thread.");
    }
    case "open_group": {
      const group = state.botGroups.find((item) => item.id === a.groupId);
      if (!group) return ok("Group not found.");
      let thread = state.threads.find((item) => item.groupId === group.id);
      if (!thread) {
        const threadId = nid("thread");
        thread = makeThread({ id: threadId, botProfileId: group.leadBotId || group.memberBotIds[0], title: group.groupHandle, targetType: "bot_group", groupId: group.id, routineSchedule: group.routineSchedule });
        state.threads.unshift(thread);
      }
      state.activeThreadId = thread.id;
      state.activeProfileId = thread.botProfileId;
      return ok(null);
    }
    case "set_group_mode": {
      const group = state.botGroups.find((item) => item.id === a.groupId);
      const mode = String(a.mode ?? "");
      if (!group || (mode !== "parallel_swarm" && mode !== "lead_delegated" && mode !== "autonomous_handoff")) return ok("Could not save that mode.");
      group.coordinationMode = mode;
      return ok("Coordination mode saved.");
    }
    case "set_routine": {
      const thread = state.threads.find((item) => item.id === a.threadId);
      const schedule = String(a.schedule ?? "").trim();
      if (!thread) return ok("Open a chat before scheduling it.");
      thread.routineSchedule = schedule;
      const group = state.botGroups.find((item) => item.id === thread.groupId);
      if (group) group.routineSchedule = schedule;
      return ok(schedule ? "Routine saved on this thread." : "Routine removed.");
    }
    case "run_routine": {
      const thread = state.threads.find((item) => item.id === a.threadId) ?? activeThread();
      if (!thread) return ok("Open a bot or a group first.");
      state.activeThreadId = thread.id;
      const last = [...state.steps].reverse().find((item) => item.threadId === thread.id && item.role === "user");
      const group = state.botGroups.find((item) => item.id === thread.groupId);
      const prompt = last?.contentMarkdown || group?.purpose || thread.title;
      return browserCall("send_message", { prompt, providerId: a.providerId, model: a.model, modelId: a.modelId, effort: a.effort, attachments: [] });
    }
    case "resolve_gateway": {
      const step = state.steps.find((item) => item.id === a.stepId && item.actionType === "gateway_approval");
      if (!step || step.actionPayload.approvalState !== "pending") return ok("That approval is already decided.");
      const surface = String(step.actionPayload.surface ?? "gateway");
      const target = String(step.actionPayload.target ?? "");
      const botId = String(step.actionPayload.botId ?? "");
      const bot = state.profiles.find((item) => item.id === botId);
      if (!a.approve) {
        step.actionPayload = { ...step.actionPayload, approvalState: "declined" };
        pushAudit(botId, bot?.handle ?? "", step.threadId, surface, target, "denied_by_rule");
        state.steps.push({ id: nid("step"), threadId: step.threadId, turnId: nid("turn"), role: "assistant", modelUsed: "gateway", contentMarkdown: "Declined. A deny rule was saved for this action.", actionType: "message", actionPayload: {}, executionLatencyMs: 0, createdAt: Date.now() });
        return ok("Declined. A deny rule was saved.");
      }
      step.actionPayload = { ...step.actionPayload, approvalState: "approved" };
      pushAudit(botId, bot?.handle ?? "", step.threadId, surface, target, "allowed");
      if (step.actionPayload.kind === "wallet") {
        const amount = Number(step.actionPayload.amountUsd ?? 0);
        const blocked = applyMoney("crypto_x402", amount, "spend", "approved_by_user");
        const note = blocked ?? "approved_by_user";
        if (!blocked) {
          pushTx({ botProfileId: botId, rail: "crypto_x402", amountUsd: amount, nativeAmount: `$${amount}`, counterparty: "agent-request", purpose: String(step.actionPayload.prompt ?? ""), policyDecision: "approved_by_user", actor: "agent" });
        }
        state.steps.push({ id: nid("step"), threadId: step.threadId, turnId: nid("turn"), role: "tool", modelUsed: "policy-gate", contentMarkdown: note, actionType: "wallet_tx", actionPayload: { note, amountUsd: amount }, executionLatencyMs: 1, createdAt: Date.now() });
        return ok(note);
      }
      skipGate = true;
      state.activeThreadId = step.threadId;
      return browserCall("send_message", { prompt: String(step.actionPayload.prompt ?? ""), providerId: a.providerId, model: a.model, modelId: a.modelId, effort: a.effort, attachments: [] });
    }
    case "teach_task": {
      const draft = (a.draft ?? a) as Record<string, unknown>;
      const bot = state.profiles.find((item) => item.id === String(draft.botId ?? state.activeProfileId));
      if (!bot) return ok("Pick a bot first.");
      const title = String(draft.title ?? "Taught workflow").trim() || "Taught workflow";
      const notes = String(draft.notes ?? "").trim();
      const url = String(draft.url ?? state.computerUrl ?? "");
      const slug = title.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "").slice(0, 40) || "taught-workflow";
      const body = `---\nname: ${slug}\ndescription: Taught from a demonstration on this bot's computer.\n---\n\n# ${title}\n\nURL: ${url}\n\n${notes || "The person demonstrated this workflow and asked to save it."}\n`;
      const note = saveSkill(state, { profileId: bot.id, slug, title, description: notes || title, slashCommand: `/${slug}`, body });
      const thread = activeThread();
      if (thread) {
        state.steps.push({ id: nid("step"), threadId: thread.id, turnId: nid("turn"), role: "assistant", modelUsed: bot.handle, contentMarkdown: `Saved this demonstration as /${slug}. It is on this bot's skill list.`, actionType: "message", actionPayload: { kind: "taught_skill", slug: `/${slug}`, url }, executionLatencyMs: 0, createdAt: Date.now() });
      }
      return ok(note);
    }
    case "set_team_reports": {
      const incoming = a.reports && typeof a.reports === "object" ? a.reports as Record<string, string> : {};
      const ids = new Set(state.profiles.map((bot) => bot.id));
      let next: Record<string, string> = {};
      for (const [botId, managerId] of Object.entries(incoming)) {
        if (!ids.has(botId) || !ids.has(String(managerId))) return ok("That bot does not exist.");
        const placed = assignManager(next, botId, String(managerId));
        if (!placed.ok) return ok(placed.error);
        next = placed.reports;
      }
      state.teamReports = next;
      return ok("Team updated.");
    }
    case "appoint_chief_officer": {
      const botId = String(a.botId ?? "").trim();
      if (!botId) {
        state.chiefBotId = "";
        return ok("Chief officer cleared.");
      }
      if (!state.profiles.some((bot) => bot.id === botId)) return ok("That bot does not exist.");
      state.chiefBotId = botId;
      return ok("Chief officer saved.");
    }
    case "dispatch_delegation": {
      const issuerBotId = String(a.issuerBotId ?? "");
      const groupId = String(a.groupId ?? "");
      const objective = String(a.objective ?? "");
      const assigneeBotId = String(a.assigneeBotId ?? "");
      const group = groupId ? state.botGroups.find((item) => item.id === groupId) : undefined;
      if (groupId && !group) return ok("Group not found.");
      const planGroup: PlanGroup | null = group
        ? { id: group.id, handle: group.groupHandle, name: group.title, managerId: group.leadBotId, memberIds: group.memberBotIds }
        : null;
      if (!state.delegationContracts) state.delegationContracts = [];
      if (!state.delegationReports) state.delegationReports = [];
      const planned = planDelegation(objective, issuerBotId, state.chiefBotId || "", planGroup, delegationBots(), assigneeBotId);
      if (!planned.ok) return ok(planned.error);
      const now = Date.now();
      const issuer = issuerBotId;
      const contractIds: string[] = [];
      for (const plan of planned.plans) {
        const id = nid("ctr");
        contractIds.push(id);
        const commitment = executionCommitment(id, plan.subGoal, plan.scopes);
        state.delegationContracts.unshift({
          id,
          issuerBotId: issuer,
          assigneeBotId: plan.assigneeId,
          groupId: planGroup?.id ?? "",
          scopeLabel: planned.scopeLabel,
          subGoal: plan.subGoal,
          complexityScore: plan.complexity,
          routedEndpoint: plan.routedEndpoint,
          costTier: plan.costTier,
          scopes: plan.scopes,
          verifierRule: plan.verifierRule,
          requiresHuman: plan.requiresHuman,
          status: plan.status,
          commitment,
          frictionReason: plan.frictionReason,
          createdAt: now,
          updatedAt: now,
        });
        const challenged = plan.status === "friction_challenged";
        state.delegationReports.unshift({
          id: nid("rep"),
          contractId: id,
          fromBotId: challenged ? plan.assigneeId : issuer,
          toBotId: challenged ? issuer : plan.assigneeId,
          reportType: challenged ? "cognitive_friction_challenge" : "delegated",
          summary: challenged ? plan.frictionReason : `Assigned. Status: in progress. Route: ${plan.costTier} via ${plan.routedEndpoint}.`,
          commitment,
          createdAt: now,
        });
      }
      state.delegationContracts = [
        ...state.delegationContracts.filter((contract) => contract.status !== "verified_complete"),
        ...state.delegationContracts.filter((contract) => contract.status === "verified_complete").slice(0, 40),
      ];
      state.delegationReports = state.delegationReports.slice(0, 40);
      return ok(planned.toast, { contractIds });
    }
    case "resolve_delegation_friction": {
      const id = String(a.contractId ?? "");
      const note = String(a.note ?? "").trim();
      if ([...note].length < 8) return ok("Add a clarification of at least 8 characters.");
      if ([...note].length > 4000) return ok("That clarification is too long.");
      if (!state.delegationContracts) state.delegationContracts = [];
      if (!state.delegationReports) state.delegationReports = [];
      const contract = state.delegationContracts.find((item) => item.id === id);
      if (!contract) return ok("Contract not found.");
      if (contract.status !== "friction_challenged") return ok("That contract is not waiting on a decision.");
      const now = Date.now();
      const reason = frictionReason(note);
      if (reason) {
        contract.frictionReason = reason;
        contract.updatedAt = now;
        state.delegationReports.unshift({ id: nid("rep"), contractId: id, fromBotId: contract.assigneeBotId, toBotId: contract.issuerBotId, reportType: "cognitive_friction_challenge", summary: reason, commitment: contract.commitment, createdAt: now });
        return ok(`Still waiting on a decision: ${reason}`);
      }
      if (!state.profiles.some((bot) => bot.id === contract.assigneeBotId)) return ok("The assignee no longer exists.");
      contract.subGoal = clarifiedDelegationGoal(contract.subGoal, note);
      contract.status = "in_progress";
      contract.frictionReason = "";
      contract.commitment = executionCommitment(contract.id, contract.subGoal, contract.scopes);
      contract.requiresHuman = ["which ", "prefer", "should we", "looks better"].some((word) => note.toLowerCase().includes(word));
      contract.updatedAt = now;
      state.delegationReports.unshift({ id: nid("rep"), contractId: id, fromBotId: contract.issuerBotId, toBotId: contract.assigneeBotId, reportType: "friction_resolved", summary: note, commitment: contract.commitment, createdAt: now });
      return ok("Clarification saved. The contract is in progress.");
    }
    case "attest_delegation_contract": {
      const id = String(a.contractId ?? "");
      const note = String(a.note ?? "").trim();
      if ([...note].length < 8) return ok("Add a note of at least 8 characters.");
      if (!state.delegationContracts) state.delegationContracts = [];
      if (!state.delegationReports) state.delegationReports = [];
      const contract = state.delegationContracts.find((item) => item.id === id);
      if (!contract) return ok("Contract not found.");
      if (contract.status !== "in_progress") return ok("Attest a contract only after it is in progress.");
      const now = Date.now();
      contract.status = "verified_complete";
      contract.updatedAt = now;
      state.delegationReports.unshift({ id: nid("rep"), contractId: id, fromBotId: contract.issuerBotId, toBotId: contract.assigneeBotId, reportType: "owner_attestation", summary: note, commitment: contract.commitment, createdAt: now });
      return ok("Attested. The contract is marked done by you.");
    }
    case "handle_mobile_chief_command":
      return ok("Phone commands run in the desktop app, and only after that channel is connected.");
    case "handle_phone_control":
      return ok("Halt, resume, and wallet review run in the desktop app after the channel owner is saved.");
    case "snapshot_poll":
      return ok(null);
    case "license_status":
      return ok(`License ${state.license?.status ?? "unsigned_dev"}.`);
    case "bot_circuit_toggle": {
      requirePreviewPro();
      requirePreviewPin(a.pin);
      const bot = state.profiles.find((item) => item.id === String(a.botId ?? ""));
      if (!bot) return ok("Unknown bot.");
      if (!Array.isArray(state.botAllowances)) state.botAllowances = [];
      bot.walletFrozen = !bot.walletFrozen;
      const row = state.botAllowances.find((item) => item.botId === bot.id);
      if (row) {
        row.frozen = bot.walletFrozen;
        row.dailyLimitUsd = bot.dailyWalletLimitUsd ?? row.dailyLimitUsd;
      } else {
        state.botAllowances.push({
          botId: bot.id,
          handle: bot.handle,
          role: bot.role,
          railsAllowed: "",
          perTxCap: "",
          spentTodayUsd: 0,
          dailyLimitUsd: bot.dailyWalletLimitUsd ?? 0,
          frozen: bot.walletFrozen,
        });
      }
      return ok(bot.walletFrozen ? `${bot.handle} wallet frozen. Agent spends are rejected.` : `${bot.handle} wallet re-armed.`);
    }
    case "set_ledger_mode": {
      requirePreviewPin(a.pin);
      const mode = String(a.mode ?? "");
      if (mode !== "sandbox" && mode !== "live_signer") throw new Error("ledger mode must be sandbox or live_signer");
      state.ledgerMode = mode;
      return ok(mode === "live_signer"
        ? "Policy signer armed for ledger spends. External rails stay locked. No exchange order or chain transfer is sent."
        : "Policy ledger spends stay on this computer. No exchange order or chain transfer is sent.");
    }
    case "set_takeover": {
      const bot = state.profiles.find((item) => item.id === a.botId);
      if (!bot) return ok("Bot not found.");
      bot.takeover = Boolean(a.on);
      bot.statusLine = bot.takeover ? "You have control of this computer" : "Ready for tasks";
      return ok(bot.takeover ? "You have control of this bot's computer." : "The bot can work again.");
    }
    case "harness2_status":
      return ok(null, h2Status(loadH2()));
    case "harness2_set_flags": {
      const store = loadH2();
      h2ApplyPatch(store.flags, (a.patch ?? {}) as Record<string, unknown>);
      saveH2(store);
      return ok("Supercharge updated.", h2Status(store));
    }
    case "harness2_score":
      return { snapshot: state, toast: null, payload: h2ScoreNow(String(a.prompt ?? ""), Number(a.attachmentCount ?? 0)) };
    case "harness2_library": {
      const needle = String(a.query ?? "").trim().toLowerCase();
      const entries = loadH2().library.filter((entry) => {
        if (!needle) return true;
        return `${entry.title} ${entry.domainTag} ${entry.componentType}`.toLowerCase().includes(needle);
      });
      return ok(null, entries.slice(0, 80));
    }
    case "harness2_keep": {
      const store = loadH2();
      const run = h2Find(store, String(a.runId ?? ""));
      if (!run.adopted) {
        const title = `Plan ${run.runId}`;
        store.library.unshift({
          id: nid("h2lib"),
          botId: run.botId,
          domainTag: h2Domain(run.proposal),
          componentType: run.components[0] ?? "system_prompt",
          title,
          whenToApplyRule: "When a similar complex task is scored again.",
          behavioralEvidence: run.probeNote,
          artifactPathOrContent: run.proposal.slice(0, 500),
          sourceRunId: run.runId,
          createdAt: Date.now(),
        });
        run.adopted = true;
        saveH2(store);
      }
      h2SyncStep(run);
      return ok("Kept in the preview library.", run);
    }
    case "harness2_promote": {
      const store = loadH2();
      const run = h2Find(store, String(a.runId ?? ""));
      if (run.promoted) return ok("Already on the base soul.", run);
      const bot = state.profiles.find((item) => item.id === run.botId);
      if (!bot) throw new Error("bot not found");
      run.backupSoul = bot.soulMarkdown;
      bot.soulMarkdown = `${bot.soulMarkdown}\n\nHarness² plan ${run.runId} (preview, not a file edit):\n${run.proposal.slice(0, 1200)}`;
      run.promoted = true;
      run.soulUntouched = false;
      run.backupPath = "preview-soul";
      h2SyncStep(run);
      saveH2(store);
      return ok("Plan appended to this bot's soul in the preview.", run);
    }
    case "harness2_revert": {
      const store = loadH2();
      const run = h2Find(store, String(a.runId ?? ""));
      if (!run.promoted || !run.backupSoul) throw new Error("the base soul was not changed by this run");
      const bot = state.profiles.find((item) => item.id === run.botId);
      if (!bot) throw new Error("bot not found");
      bot.soulMarkdown = run.backupSoul;
      run.promoted = false;
      run.soulUntouched = true;
      run.backupPath = "";
      h2SyncStep(run);
      saveH2(store);
      return ok("Preview soul restored.", run);
    }
    case "harness2_install":
    case "harness2_check":
    case "harness2_demo":
      throw new Error("Install, the uv demo, and sandbox files run in the desktop app. This preview left those files unchanged.");
    default:
      throw new Error(`${cmd} runs in the desktop app. This preview left the workspace unchanged.`);
  }
}

function memoryEngines(): MemoryEngine[] {
  return [
    { id: "mem0_builtin", label: "Mem0 (built in)", kind: "builtin", availability: "builtin", endpoint: "state.db", detail: "Local Mem0 vault in this workspace. No extra process.", latencyMs: null, scannedAt: 0 },
    { id: "zep_graphiti", label: "Zep (Graphiti)", kind: "external_mcp", availability: "missing", endpoint: "", detail: "Looks for a server on 127.0.0.1:8000.", latencyMs: null, scannedAt: 0 },
    { id: "cognee", label: "Cognee", kind: "external_mcp", availability: "missing", endpoint: "", detail: "Looks for Cognee on 127.0.0.1:8000.", latencyMs: null, scannedAt: 0 },
    { id: "letta", label: "Letta", kind: "external_mcp", availability: "missing", endpoint: "", detail: "Looks for a server on 127.0.0.1:8283.", latencyMs: null, scannedAt: 0 },
    { id: "obsidian_khoj", label: "Obsidian", kind: "vault", availability: "missing", endpoint: "", detail: "Markdown vault and wikilinks.", latencyMs: null, scannedAt: 0 },
  ];
}

function memoryRoute(): MemoryRoute {
  return { id: "global", scope: "global", engineId: "mem0_builtin", companionEngineId: null, updatedAt: 0 };
}

function adoptMem0(snap: Snapshot) {
  const builtin = memoryEngines()[0];
  const rewrite = (id: string) => (id === "openmemory_builtin" || id === "mem0_sdk" ? "mem0_builtin" : id);
  snap.memoryEngines = (snap.memoryEngines ?? []).filter((engine) => engine.id !== "openmemory_builtin" && engine.id !== "mem0_sdk");
  const current = snap.memoryEngines.find((engine) => engine.id === "mem0_builtin");
  if (!current) snap.memoryEngines.unshift(builtin);
  else {
    current.label = builtin.label;
    current.kind = "builtin";
    current.availability = "builtin";
    current.endpoint = builtin.endpoint;
    current.detail = builtin.detail;
  }
  if (snap.memoryRoute) snap.memoryRoute.engineId = rewrite(snap.memoryRoute.engineId);
  for (const route of snap.memoryRoutes ?? []) route.engineId = rewrite(route.engineId);
  for (const item of snap.memories ?? []) {
    if (!item.engineOrigin || item.engineOrigin === "openmemory_builtin" || item.engineOrigin === "mem0_sdk") item.engineOrigin = "mem0_builtin";
    if (!Array.isArray(item.syncedEngines)) item.syncedEngines = [];
    if (!Array.isArray(item.relations)) item.relations = [];
  }
}

function initialMemories(): MemoryItem[] {
  return [];
}

function seed(): Snapshot {
  const policy: Policy = {
    maxPerTxUsd: 5,
    dailyCapUsd: 50,
    requireHumanApprovalAboveUsd: 10,
    maxSlippageBps: 35,
    killswitchEngaged: false,
    whitelisted: [],
  };
  const defaultBot: BotProfile = makeProfile({
    id: "bot_raj",
    handle: "@raj",
    displayName: "raj",
    avatar: "NW",
    avatarColor: "#6366f1",
    role: "Assistant & Operator",
    statusLine: "Ready for tasks",
    soulMarkdown: "You are @raj, an intelligent and reliable assistant and coworker in Ronic OS.",
    primaryAccountId: "",
    longContextAccountId: "",
    fallbackAccountId: "",
    isPinned: true,
    allowComputerUse: true,
    allowBrowserUse: true,
    allowCodeExec: true,
  });
  const defaultThread: ChatThread = makeThread({
    id: "thread_raj_1",
    botProfileId: "bot_raj",
    title: "Chat with @raj",
    updatedAt: Date.now(),
  });
  return {
    homeDir: "~/.ronicos",
    onboardingComplete: false,
    vaultUnlocked: true,
    hasPassphrase: false,
    sandbox: true,
    kernel: "browser",
    activeProfileId: "bot_raj",
    activeThreadId: "thread_raj_1",
    profiles: [defaultBot],
    threads: [defaultThread],
    steps: [],
    botGroups: [],
    chiefBotId: "",
    teamReports: null,
    delegationContracts: [],
    delegationReports: [],
    gatewayAudits: [],
    providers: [
      provider("prov_claude", "Claude Code", "cli_subprocess", "", 0, "", "prov_anthropic", "Not installed. Download Claude Code from the chat dock, or use an Anthropic key."),
      provider("prov_chatgpt", "ChatGPT", "official_oauth", "https://chatgpt.com", 0, "", "prov_openrouter", "Not signed in. Open the site, or paste an OpenAI API key to chat here."),
      provider("prov_anthropic", "Anthropic", "byok_api", "https://api.anthropic.com", 0, "", "prov_openrouter", "Needs an API key. Claude.ai opens from the icon dock."),
      provider("prov_gemini", "Gemini", "cli_subprocess", "", 0, "", "prov_openrouter", "Not signed in. Open Gemini, or paste a Google AI key."),
      provider("prov_grok", "Grok", "isolated_webview", "https://grok.com", 0, "", "prov_openrouter", "Not signed in. Open grok.com, or paste an xAI API key."),
      provider("prov_openrouter", "OpenRouter", "byok_api", "https://openrouter.ai/api/v1", 0, "", "prov_ollama", "Needs an API key."),
      provider("prov_deepseek", "DeepSeek", "byok_api", "https://api.deepseek.com/v1", 0, "", "prov_ollama", "Needs an API key."),
      provider("prov_qwen", "Qwen", "byok_api", "https://dashscope.aliyuncs.com/compatible-mode/v1", 0, "", null, "Needs an API key."),
      provider("prov_tokenrouter", "TokenRouter", "byok_api", "https://api.tokenrouter.io/v1", 0, "", "prov_openrouter", "Needs an API key."),
      provider("prov_bedrock", "Bedrock", "byok_api", "https://bedrock-runtime.us-east-1.amazonaws.com", 0, "", "prov_anthropic", "Needs a Bedrock API key."),
      provider("prov_nvidia", "NVIDIA NIM", "byok_api", "https://integrate.api.nvidia.com/v1", 0, "", "prov_openrouter", "Needs an NVIDIA API key."),
      provider("prov_mistral", "Mistral", "byok_api", "https://api.mistral.ai/v1", 0, "", null, "Needs a Mistral API key. Le Chat opens from the model menu."),
      provider("prov_groq", "Groq", "byok_api", "https://api.groq.com/openai/v1", 0, "", null, "Needs a Groq API key."),
      provider("prov_perplexity", "Perplexity", "byok_api", "https://api.perplexity.ai", 0, "", null, "Needs a Perplexity API key. The site sign-in stays on perplexity.ai."),
      provider("prov_together", "Together", "byok_api", "https://api.together.xyz/v1", 0, "", null, "Needs a Together API key."),
      provider("prov_cohere", "Cohere", "byok_api", "https://api.cohere.com/compatibility/v1", 0, "", null, "Needs a Cohere API key."),
      provider("prov_ollama", "Ollama", "local_ollama", "http://127.0.0.1:11434", 0, "", null, "Not running. Download Ollama, then Test ping."),
    ],
    apps: [
      app("app_cursor", "Cursor", "ide_bridge", "ws_companion"),
      app("app_vscode", "VS Code", "ide_bridge", "ws_companion"),
      app("app_obsidian", "Obsidian", "memory_vault", "fs_watcher"),
      app("app_aider", "Aider", "acp_agent", "acp_stdio"),
      app("app_opencode", "OpenCode", "acp_agent", "acp_stdio"),
      app("app_claude", "Claude Code", "acp_agent", "acp_stdio"),
      app("app_codex", "Codex CLI", "acp_agent", "acp_stdio"),
      app("app_gemini", "Gemini CLI", "acp_agent", "acp_stdio"),
      app("app_grokbot", "Grokbot", "bot_daemon", "uv_daemon"),
      app("app_muse", "Muse", "bot_daemon", "uv_daemon"),
      app("app_dots", "Dots", "bot_daemon", "uv_daemon"),
      app("app_hermes", "Hermes", "bot_daemon", "local_command"),
      app("app_openclaw", "OpenClaw", "bot_daemon", "local_command"),
    ],
    memories: initialMemories(),
    curated: [],
    memoryEngines: memoryEngines(),
    memoryRoute: memoryRoute(),
    memoryRoutes: [memoryRoute()],
    skills: [],
    plugins: [],
    mcpServers: [],
    skillProposals: [],
    registry: rebuildRegistry([], []),
    skillIndexDelta: "",
    workflows: [],
    workflowRuns: [],
    policy,
    balances: [
      { rail: "crypto_x402", label: "Crypto & x402", amountUsd: 0, nativeAmount: "0.00 USDC", nativeValue: 0, detail: "Not a live balance. Connect a wallet to read one." },
      { rail: "razorpay_upi", label: "Razorpay India", amountUsd: 0, nativeAmount: "₹0", nativeValue: 0, detail: "Not a live balance. Connect a wallet to read one." },
      { rail: "stripe_card", label: "Stripe virtual card", amountUsd: 0, nativeAmount: "No card", nativeValue: 0, detail: "Not a live balance. Connect a wallet to read one." },
      { rail: "hyperliquid_ws", label: "Hyperliquid L1 margin", amountUsd: 0, nativeAmount: "0.00 USDC", nativeValue: 0, detail: "Not a live balance. Connect a wallet to read one." },
    ],
    transactions: [],
    positions: [],
    quantOrders: [],
    botAllowances: [],
    ledgerMode: "sandbox",
    sentinels: [],
    sentinelEvents: [],
    tierStatus: [],
    remediation: [],
    shadowBackups: [],
    processes: [],
    fleetLogs: [],
    extensions: [],
    marketplace: MARKETPLACE_CATALOG.map((m) => ({
      slug: m.slug,
      title: m.name,
      author: m.authorOrRepo,
      category: m.category,
      blurb: m.description,
      installed: false,
      verified: m.verified,
      price: "Free",
    })),
    settings: {
      theme: "light",
      density: "standard",
      projectRoot: "",
      obsidianVault: "",
      watchdogEnabled: true,
      hotpatchEnabled: true,
      shadowGit: true,
      autoFailover: true,
      autoActUnderUsd: 0.5,
      updateChannel: "stable",
      updateMode: "auto",
      updateNoticeVersion: "",
      updateFeedUrl: "",
      version: "2.2.0",
      availableVersion: "2.2.0",
      plan: "Local",
      burstCreditsUsd: 0,
      ghostRunners: [],
      liveRails: false,
      triageUrl: "",
      claudePath: "",
      codexPath: "",
      geminiPath: "",
      aiderPath: "",
      opencodePath: "",
      uvPath: "",
      bunPath: "",
      showRailLabels: false,
    },
    scan: null,
    proxyUrl: "http://127.0.0.1:4141/v1",
    heartbeatAgeMs: 0,
    ipcLog: ["kernel preview"],
    quoteBtc: "—",
    quoteNifty: "—",
    spentTodayUsd: 0,
    ideAgent: "",
    computerUrl: "",
    domNodes: [],
    domLatencyMs: 0,
    sandboxOutput: "",
    bugPreview: "",
    license: {
      planTier: "free",
      status: "unsigned_dev",
      founderBadge: null,
      maxDevices: 1,
      walletMicroUsd: 0,
      leaseExpUnix: 0,
      hardwareHash: "",
      proEntitled: true,
    },
  };
}

function bagFromState(): ToolBag {
  const profileId = state.activeProfileId;
  return {
    memories: state.memories.map((item) => ({ id: item.id, title: item.title, content: item.contentMarkdown, relations: item.relations ?? [] })),
    curated: state.curated ?? [],
    skills: state.skills.map((item) => ({
      slug: item.slug,
      slash: item.slashCommand,
      description: item.description,
      body: item.body,
      indexLine: item.indexLine,
      inIndex: inIndex(item, state.plugins, profileId),
      files: item.files.map((file) => ({ path: file.path, content: file.content })),
    })),
    providers: state.providers.map((item) => ({ name: item.name, health: item.healthDetail })),
    threads: state.threads.map((item) => ({ title: item.title })),
    proposals: [],
    profileId,
    delta: state.skillIndexDelta,
  };
}

function writeBag(bag: ToolBag) {
  state.curated = bag.curated;
  const seen = new Set(bag.memories.map((item) => item.id));
  for (const row of bag.memories) {
    const index = state.memories.findIndex((item) => item.id === row.id);
    if (index >= 0) {
      state.memories[index].title = row.title;
      state.memories[index].contentMarkdown = row.content;
      if (row.relations) state.memories[index].relations = row.relations;
      continue;
    }
    state.memories.unshift({
      id: row.id,
      title: row.title,
      contentMarkdown: row.content,
      sourceType: "manual",
      scopedBotId: state.activeProfileId || null,
      filePathOrUri: "",
      wikilinks: [...row.content.matchAll(/\[\[(.+?)\]\]/g)].map((match) => match[1]),
      updatedAt: Date.now(),
      engineOrigin: state.memoryRoutes.find((route) => route.id === state.activeProfileId)?.engineId ?? state.memoryRoute.engineId ?? "mem0_builtin",
      syncedEngines: [],
      relations: row.relations ?? [],
    });
  }
  state.memories = state.memories.filter((item) => seen.has(item.id));
  for (const proposal of bag.proposals) {
    if (!state.skillProposals.some((item) => item.id === proposal.id)) state.skillProposals.unshift(proposal);
  }
}

function provider(id: string, name: string, providerType: Snapshot["providers"][number]["providerType"], endpoint: string, quota: number, resets: string, fallback: string | null, detail: string) {
  return {
    id, name, providerType, binaryOrEndpoint: endpoint, hasSecret: false, quotaWindowHours: 5, quotaUsedPercent: quota, quotaResetsAt: resets, fallbackAccountId: fallback, isActive: true, allowCliDispatch: false, lastHealthCheckMs: null, healthDetail: detail,
  };
}

function app(id: string, appName: string, category: string, bridgeProtocol: string) {
  return { id, appName, category, executablePath: "", bridgeProtocol, activePid: null, localPort: null, status: "missing", detail: "Not found yet. Scan this computer." };
}
