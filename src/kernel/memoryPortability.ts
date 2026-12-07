import type { MemoryItem } from "../types";

export interface MemorySourceHit {
  id: string;
  harness: string;
  harnessLabel: string;
  kind: "file" | "folder" | "sqlite" | string;
  path: string;
  detail: string;
  estimatedItems: number;
}

export interface ImportCandidate {
  key: string;
  title: string;
  content: string;
  harness: string;
  sourcePath: string;
  links: string[];
  botHandle?: string | null;
  kind: "note" | "curated_user" | "curated_memory" | string;
  duplicate: boolean;
  existingTitle: string;
}

export interface ImportPreview {
  candidates: ImportCandidate[];
  totalFilesRead: number;
  skippedFiles: number;
  secretsScrubbed: number;
  warnings: string[];
}

export interface ImportReport {
  added: number;
  updated: number;
  skipped: number;
  curatedAdded: number;
  curatedSkipped: number;
  secretsScrubbed: number;
}

export interface InlineImportFile {
  name: string;
  content: string;
}

const HARNESS_LABELS: Record<string, string> = {
  claude_code: "Claude Code",
  claude_web: "Claude",
  chatgpt: "ChatGPT",
  cursor: "Cursor",
  codex: "Codex",
  gemini: "Gemini",
  antigravity: "Antigravity",
  vscode: "VS Code / Copilot",
  windsurf: "Windsurf",
  cline: "Cline",
  continue: "Continue",
  opencode: "OpenCode",
  aider: "Aider",
  obsidian: "Obsidian",
  ronic_workspace: "Ronic Workspace",
  ronic_backup: "Ronic Backup",
  workspace: "AI Workspace",
  paste: "Pasted Notes",
};

export function harnessLabel(sourceType: string): string {
  const key = sourceType.startsWith("import:") ? sourceType.slice("import:".length) : sourceType;
  if (HARNESS_LABELS[key]) return HARNESS_LABELS[key];
  if (sourceType === "manual") return "Manual";
  if (sourceType === "smart_extract" || sourceType === "model_extract") return "Smart Extract";
  if (sourceType === "obsidian_md") return "Obsidian";
  if (sourceType === "auto_turn") return "Chat Auto-Save";
  if (sourceType === "harness") return "Harness MCP";
  return sourceType || "Workspace";
}

export function summarizeMemorySources(memories: MemoryItem[]): {
  sourceType: string;
  label: string;
  count: number;
  imported: boolean;
}[] {
  const counts = new Map<string, number>();
  for (const item of memories) {
    if (item.invalidAt) continue;
    const key = item.sourceType || "manual";
    counts.set(key, (counts.get(key) ?? 0) + 1);
  }
  return [...counts.entries()]
    .map(([sourceType, count]) => ({
      sourceType,
      label: harnessLabel(sourceType),
      count,
      imported: sourceType.startsWith("import:") || sourceType === "obsidian_md",
    }))
    .sort((a, b) => Number(b.imported) - Number(a.imported) || b.count - a.count);
}

export function textToBase64(text: string): string {
  const bytes = new TextEncoder().encode(text);
  let binary = "";
  const chunk = 0x8000;
  for (let i = 0; i < bytes.length; i += chunk) {
    binary += String.fromCharCode(...bytes.subarray(i, i + chunk));
  }
  return btoa(binary);
}

const SECRET_PATTERNS: RegExp[] = [
  /\bsk-ant-[A-Za-z0-9_-]{8,}/gi,
  /\bsk-(?:proj|live|test)-[A-Za-z0-9_-]{8,}/gi,
  /\bsk-[A-Za-z0-9]{16,}/gi,
  /\bgh[pousr]_[A-Za-z0-9]{20,}/gi,
  /\bbearer\s+[A-Za-z0-9\-_.=]{8,}/gi,
  /(api[_-]?key|secret|token|password|seed)\s*["']?\s*[:=]\s*["']?[^\s"',]{6,}/gi,
];

export function redactText(input: string): { text: string; scrubbed: number } {
  let out = input;
  const before = (out.match(/\*\*\*REDACTED\*\*\*/g) ?? []).length;
  for (const pat of SECRET_PATTERNS) {
    out = out.replace(pat, (match) => {
      if (match.toLowerCase().startsWith("bearer")) return "bearer ***REDACTED***";
      const sep = match.indexOf(":") >= 0 ? match.indexOf(":") : match.indexOf("=");
      if (sep >= 0) return `${match.slice(0, sep + 1)}***REDACTED***`;
      return "***REDACTED***";
    });
  }
  const after = (out.match(/\*\*\*REDACTED\*\*\*/g) ?? []).length;
  return { text: out, scrubbed: Math.max(0, after - before) };
}

function normalizeWs(text: string): string {
  return text.trim().split(/\s+/).join(" ").toLowerCase();
}

function extractWikilinks(text: string): string[] {
  const out: string[] = [];
  for (const match of text.matchAll(/\[\[([^\n\]]+)\]\]/g)) {
    const clean = match[1]?.trim();
    if (clean && !out.some((item) => item.toLowerCase() === clean.toLowerCase())) {
      out.push(clean);
    }
  }
  return out;
}

function inferShortTitle(fact: string, heading?: string): string {
  const colon = fact.indexOf(":");
  if (colon >= 2 && colon <= 48 && !fact.includes("://")) {
    const left = fact.slice(0, colon).trim();
    const right = fact.slice(colon + 1).trim();
    if (left && right) return left;
  }
  const snippet = fact.split(/\s+/).slice(0, 6).join(" ").replace(/[,.;:]+$/, "");
  if (heading && !snippet.toLowerCase().includes(heading.toLowerCase())) {
    return `${heading}: ${snippet}`.slice(0, 64);
  }
  return snippet.slice(0, 58);
}

function inferHarnessFromName(name: string): string {
  const lower = name.replace(/\\/g, "/").toLowerCase();
  if (lower.includes("claude")) return "claude_code";
  if (lower.includes("cursor") || lower.endsWith(".mdc")) return "cursor";
  if (lower.includes("agents")) return "codex";
  if (lower.includes("gemini")) return "gemini";
  if (lower.includes("copilot")) return "vscode";
  if (lower.includes("windsurf")) return "windsurf";
  if (lower.includes("cline")) return "cline";
  if (lower.includes("continue")) return "continue";
  if (lower.includes("opencode")) return "opencode";
  if (lower.includes("conventions")) return "aider";
  if (lower.includes("ronic")) return "ronic_backup";
  return "workspace";
}

function stripFrontmatter(raw: string): { meta: Record<string, string>; body: string } {
  const trimmed = raw.replace(/^\uFEFF/, "").trimStart();
  if (!trimmed.startsWith("---\n") && !trimmed.startsWith("---\r\n")) {
    return { meta: {}, body: raw.replace(/^\uFEFF/, "") };
  }
  const start = trimmed.startsWith("---\r\n") ? 5 : 4;
  const rest = trimmed.slice(start);
  const endIdx = rest.indexOf("\n---\r\n");
  const endIdxLf = rest.indexOf("\n---\n");
  const cut = endIdx >= 0 ? endIdx : endIdxLf;
  const skip = endIdx >= 0 ? 6 : 5;
  if (cut < 0) return { meta: {}, body: raw };
  const meta: Record<string, string> = {};
  for (const line of rest.slice(0, cut).split(/\r?\n/)) {
    const colon = line.indexOf(":");
    if (colon <= 0) continue;
    const key = line.slice(0, colon).trim().toLowerCase();
    const val = line.slice(colon + 1).trim().replace(/^["']|["']$/g, "");
    if (key && val) meta[key] = val;
  }
  return { meta, body: rest.slice(cut + skip) };
}

function isObject(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function asString(value: unknown): string {
  return typeof value === "string" ? value : "";
}

function parseMarkdown(raw: string, harness: string, sourcePath: string, mode: "atomic" | "notes"): Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] {
  const withoutFenced = raw.replace(/<!-- ronic-memory:start -->[\s\S]*?<!-- ronic-memory:end -->/g, "");
  const { meta, body } = stripFrontmatter(withoutFenced);
  const cleanBody = body.trim();
  if (!cleanBody) return [];

  if (meta.kind === "always") {
    const curatedOut: Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] = [];
    let currentKind = "";
    for (const line of cleanBody.split(/\r?\n/)) {
      const t = line.trim();
      if (t.startsWith("## user")) { currentKind = "curated_user"; continue; }
      if (t.startsWith("## memory")) { currentKind = "curated_memory"; continue; }
      if (t.startsWith("## ")) { currentKind = ""; continue; }
      if (currentKind && t.startsWith("- ") && t.slice(2).trim()) {
        curatedOut.push({
          title: currentKind === "curated_user" ? "Always-on User Fact" : "Always-on Environment Fact",
          content: t.slice(2).trim(),
          harness,
          sourcePath,
          links: [],
          botHandle: null,
          kind: currentKind,
        });
      }
    }
    if (curatedOut.length > 0) return curatedOut;
  }

  const headingMatch = cleanBody.match(/^#+\s+(.+)$/m);
  const stem = sourcePath.split(/[\\/]/).pop()?.replace(/\.[^.]+$/, "") || "Imported Memory";
  const docTitle = meta.title || meta.description || headingMatch?.[1]?.trim() || stem;

  if (mode === "atomic") {
    const out: Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] = [];
    let heading = "";
    for (const rawLine of cleanBody.split(/\r?\n/)) {
      const t = rawLine.trim();
      if (!t) continue;
      if (t.startsWith("#")) {
        heading = t.replace(/^#+\s*/, "").replace(/:$/, "").trim();
        continue;
      }
      const line = t.replace(/^[-*•]\s+/, "").replace(/^\d+\.\s+/, "").trim();
      if (line.length < 6 || line.endsWith("?")) continue;
      out.push({
        title: inferShortTitle(line, heading || undefined),
        content: line,
        harness,
        sourcePath,
        links: extractWikilinks(line),
        botHandle: null,
        kind: "note",
      });
      if (out.length >= 40) break;
    }
    if (out.length > 0) return out;
  }

  return [{
    title: docTitle.slice(0, 120),
    content: cleanBody.slice(0, 16000),
    harness,
    sourcePath,
    links: extractWikilinks(cleanBody),
    botHandle: null,
    kind: "note",
  }];
}

function parseJsonImport(raw: string, harness: string, sourcePath: string, mode: "atomic" | "notes"): Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] {
  let parsed: unknown;
  try {
    parsed = JSON.parse(raw);
  } catch {
    return parseMarkdown(raw, harness, sourcePath, mode);
  }

  if (isObject(parsed)) {
    if (typeof parsed.conversations_memory === "string" || isObject(parsed.project_memories)) {
      const out: Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] = [];
      if (typeof parsed.conversations_memory === "string") {
        out.push(...parseMarkdown(parsed.conversations_memory, "claude_web", sourcePath, mode));
      }
      if (isObject(parsed.project_memories)) {
        for (const body of Object.values(parsed.project_memories)) {
          if (typeof body === "string") out.push(...parseMarkdown(body, "claude_web", sourcePath, mode));
        }
      }
      return out;
    }
    const arrayLike = parsed.memories ?? parsed.results ?? parsed.data ?? parsed.facts ?? parsed.items;
    if (Array.isArray(arrayLike)) {
      const out = parseGenericArray(arrayLike, harness === "paste" ? "ronic_backup" : harness, sourcePath);
      if (Array.isArray(parsed.curated)) {
        for (const c of parsed.curated) {
          if (!isObject(c)) continue;
          const store = asString(c.store);
          const content = asString(c.content).trim();
          if (!content || (store !== "user" && store !== "memory")) continue;
          out.push({
            title: store === "user" ? "Always-on User Fact" : "Always-on Environment Fact",
            content,
            harness,
            sourcePath,
            links: [],
            botHandle: null,
            kind: store === "user" ? "curated_user" : "curated_memory",
          });
        }
      }
      return out;
    }
  }

  if (Array.isArray(parsed)) {
    const first = parsed[0];
    if (isObject(first) && "mapping" in first) {
      return parseChatGptArray(parsed, sourcePath);
    }
    if (isObject(first) && "chat_messages" in first) {
      return parseClaudeConversationsArray(parsed, sourcePath);
    }
    return parseGenericArray(parsed, harness, sourcePath);
  }

  return [];
}

function parseGenericArray(items: unknown[], harness: string, sourcePath: string): Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] {
  const out: Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] = [];
  for (const item of items.slice(0, 400)) {
    if (typeof item === "string") {
      const body = item.trim();
      if (body.length < 6) continue;
      out.push({ title: inferShortTitle(body), content: body, harness, sourcePath, links: extractWikilinks(body), botHandle: null, kind: "note" });
      continue;
    }
    if (!isObject(item)) continue;
    const body = (asString(item.content) || asString(item.contentMarkdown) || asString(item.memory) || asString(item.fact) || asString(item.text)).trim();
    if (body.length < 6) continue;
    const title = (asString(item.title) || asString(item.name) || asString(item.key)).trim() || inferShortTitle(body);
    const links: string[] = [];
    for (const k of ["wikilinks", "links", "tags", "categories"]) {
      const arr = item[k];
      if (Array.isArray(arr)) {
        for (const tag of arr) {
          if (typeof tag === "string" && tag.trim() && !links.includes(tag.trim())) links.push(tag.trim());
        }
      }
    }
    const rawSource = asString(item.sourceType);
    const detectedHarness = rawSource.startsWith("import:") ? rawSource.slice("import:".length) : harness;
    out.push({
      title,
      content: body,
      harness: detectedHarness || harness,
      sourcePath: asString(item.filePathOrUri) || sourcePath,
      links: links.slice(0, 6),
      botHandle: null,
      kind: "note",
    });
  }
  return out;
}

const HIGH_SIGNAL_CUES = ["remember ", "always ", "never ", "prefer ", "from now on", "don't forget", "do not forget", "our stack", "we use ", "i use ", "i work ", "i am ", "i'm ", "rule:"];

function parseChatGptArray(convs: unknown[], sourcePath: string): Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] {
  const out: Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] = [];
  for (const conv of convs.slice(0, 120)) {
    if (!isObject(conv) || !isObject(conv.mapping)) continue;
    for (const node of Object.values(conv.mapping)) {
      if (!isObject(node) || !isObject(node.message)) continue;
      const msg = node.message;
      const author = isObject(msg.author) ? asString(msg.author.role) : "";
      const content = isObject(msg.content) ? msg.content : null;
      if (!content) continue;
      if (asString(content.content_type) === "user_editable_context") {
        for (const [field, label] of [["user_profile", "ChatGPT User Profile"], ["user_instructions", "ChatGPT Custom Instructions"]] as const) {
          const text = asString(content[field]).trim();
          if (text.length >= 10) {
            out.push({ title: label, content: text, harness: "chatgpt", sourcePath, links: [], botHandle: null, kind: "note" });
          }
        }
        continue;
      }
      if (author !== "user") continue;
      const parts = Array.isArray(content.parts) ? content.parts.map((p) => (typeof p === "string" ? p : isObject(p) ? asString(p.text) : "")).join("\n") : asString(content.text);
      for (const line of parts.split(/\r?\n/)) {
        const clean = line.trim();
        const lower = clean.toLowerCase();
        if (clean.length >= 14 && !clean.endsWith("?") && HIGH_SIGNAL_CUES.some((cue) => lower.includes(cue))) {
          out.push({ title: inferShortTitle(clean), content: clean, harness: "chatgpt", sourcePath, links: extractWikilinks(clean), botHandle: null, kind: "note" });
        }
      }
    }
  }
  return out;
}

function parseClaudeConversationsArray(convs: unknown[], sourcePath: string): Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] {
  const out: Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">[] = [];
  for (const conv of convs.slice(0, 120)) {
    if (!isObject(conv) || !Array.isArray(conv.chat_messages)) continue;
    for (const msg of conv.chat_messages) {
      if (!isObject(msg)) continue;
      const sender = asString(msg.sender);
      if (sender !== "human" && sender !== "user") continue;
      for (const line of asString(msg.text).split(/\r?\n/)) {
        const clean = line.trim();
        const lower = clean.toLowerCase();
        if (clean.length >= 14 && !clean.endsWith("?") && HIGH_SIGNAL_CUES.some((cue) => lower.includes(cue))) {
          out.push({ title: inferShortTitle(clean), content: clean, harness: "claude_web", sourcePath, links: extractWikilinks(clean), botHandle: null, kind: "note" });
        }
      }
    }
  }
  return out;
}

export function parseImportPreview(
  existingMemories: MemoryItem[],
  existingCurated: { store: string; content: string }[],
  inlineFiles: InlineImportFile[],
  rawText: string,
  sourceHint: string,
  mode: "atomic" | "notes",
): ImportPreview {
  const candidates: ImportCandidate[] = [];
  const seenKeys = new Set<string>();
  let totalFilesRead = 0;
  let skippedFiles = 0;
  let secretsScrubbed = 0;
  const warnings: string[] = [];

  const existingTitles = new Map<string, string>();
  const existingContents = new Set<string>();
  for (const item of existingMemories) {
    if (item.invalidAt) continue;
    existingTitles.set(normalizeWs(item.title), item.title);
    existingContents.add(normalizeWs(item.contentMarkdown));
  }
  const curatedSet = new Set(existingCurated.map((entry) => normalizeWs(entry.content)));

  const pushRaw = (item: Omit<ImportCandidate, "key" | "duplicate" | "existingTitle">) => {
    if (candidates.length >= 400) return;
    const t = redactText(item.title.trim());
    const b = redactText(item.content.trim());
    secretsScrubbed += t.scrubbed + b.scrubbed;
    if (!t.text || b.text.length < 6) return;
    const dedup = `${item.kind}|${normalizeWs(t.text)}|${normalizeWs(b.text)}`;
    if (seenKeys.has(dedup)) return;
    seenKeys.add(dedup);
    let duplicate = false;
    let existingTitle = "";
    if (item.kind.startsWith("curated_")) {
      if (curatedSet.has(normalizeWs(b.text))) {
        duplicate = true;
        existingTitle = "Already in Always-on notes";
      }
    } else if (existingContents.has(normalizeWs(b.text))) {
      duplicate = true;
      existingTitle = existingTitles.get(normalizeWs(t.text)) || "Exact content match";
    } else {
      const prev = existingTitles.get(normalizeWs(t.text));
      if (prev) {
        duplicate = true;
        existingTitle = prev;
      }
    }
    candidates.push({
      ...item,
      key: `imp_${seenKeys.size}`,
      title: t.text.slice(0, 120),
      content: b.text,
      duplicate,
      existingTitle,
    });
  };

  for (const file of inlineFiles) {
    const trimmed = file.content.trim();
    if (!trimmed) {
      skippedFiles += 1;
      continue;
    }
    totalFilesRead += 1;
    const h = sourceHint && sourceHint !== "auto" ? sourceHint : inferHarnessFromName(file.name);
    const items = (trimmed.startsWith("{") || trimmed.startsWith("["))
      ? parseJsonImport(trimmed, h, file.name, mode)
      : parseMarkdown(trimmed, h, file.name, mode);
    items.forEach(pushRaw);
  }

  const pasted = rawText.trim();
  if (pasted) {
    const h = sourceHint && sourceHint !== "auto" ? sourceHint : "paste";
    const items = (pasted.startsWith("{") || pasted.startsWith("["))
      ? parseJsonImport(pasted, h, "pasted-input", mode)
      : parseMarkdown(pasted, h, "pasted-input", mode);
    items.forEach(pushRaw);
  }

  return { candidates, totalFilesRead, skippedFiles, secretsScrubbed, warnings };
}

export function exportVaultBundle(
  memories: MemoryItem[],
  curated: { id: string; store: string; content: string }[],
  format: "json" | "markdown",
  includeCurated = true,
): { filename: string; content: string; count: number } {
  const active = memories.filter((item) => !item.invalidAt);
  const always = includeCurated ? curated : [];
  const count = active.length + always.length;
  if (format === "markdown") {
    const lines = [`# Ronic OS Memory Vault Export\n> Notes: ${active.length}\n`];
    if (always.length > 0) {
      lines.push("## Always-on Notes");
      for (const row of always) {
        lines.push(`- [${row.store}] ${redactText(row.content).text}`);
      }
      lines.push("");
    }
    active.forEach((m, idx) => {
      const links = (m.wikilinks ?? []).map((w) => `[[${w}]]`).join(", ") || "None";
      lines.push(
        `## ${idx + 1}. ${redactText(m.title).text}\n- **ID**: \`${m.id}\`\n- **Origin**: \`${m.engineOrigin || "mem0_builtin"}\` · **Source**: \`${m.sourceType || "manual"}\`\n- **Wikilinks**: ${links}\n\n${redactText(m.contentMarkdown).text}\n\n---\n`,
      );
    });
    return { filename: "ronic-memory-vault.md", content: lines.join("\n"), count };
  }
  const payload = {
    vault_version: "2.2.0",
    export_timestamp: Date.now(),
    system: { app: "Ronic OS", format: "ronic-memory-vault-v2" },
    total_memories: active.length,
    memories: active.map((m) => ({
      id: m.id,
      title: redactText(m.title).text,
      content: redactText(m.contentMarkdown).text,
      sourceType: m.sourceType,
      scopedBotId: m.scopedBotId,
      filePathOrUri: m.filePathOrUri,
      wikilinks: m.wikilinks ?? [],
      updatedAt: m.updatedAt,
      engineOrigin: m.engineOrigin,
    })),
    curated: always,
  };
  return { filename: "ronic-memory-vault.json", content: JSON.stringify(payload, null, 2), count };
}

export function dedupMemoryList(memories: MemoryItem[]): { kept: MemoryItem[]; removed: number } {
  const seen = new Set<string>();
  const kept: MemoryItem[] = [];
  let removed = 0;
  const sorted = [...memories].sort((a, b) => (b.updatedAt || 0) - (a.updatedAt || 0));
  for (const item of sorted) {
    if (item.invalidAt) {
      kept.push(item);
      continue;
    }
    const key = `${item.scopedBotId ?? ""}|${normalizeWs(item.title)}|${normalizeWs(item.contentMarkdown)}`;
    if (seen.has(key)) {
      removed += 1;
      continue;
    }
    seen.add(key);
    kept.push(item);
  }
  return { kept, removed };
}
