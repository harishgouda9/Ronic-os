import { useMemo, useRef, useState } from "react";
import { Download, FolderOpen, Layers, RefreshCw, Search, Sparkles, Trash2, Upload } from "lucide-react";
import { call, isTauri, pickPaths, saveExportedFile } from "../api";
import {
  harnessLabel,
  summarizeMemorySources,
  textToBase64,
  type ImportCandidate,
  type ImportPreview,
  type InlineImportFile,
  type MemorySourceHit,
} from "../kernel/memoryPortability";
import { useRonic } from "../store";
import type { Settings } from "../types";
import { Pill } from "../ui/bits";

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function readSourcesPayload(payload: unknown): MemorySourceHit[] {
  if (!isRecord(payload) || !Array.isArray(payload.sources)) return [];
  return payload.sources.flatMap((row) => {
    if (!isRecord(row) || typeof row.path !== "string") return [];
    return [{
      id: typeof row.id === "string" ? row.id : row.path,
      harness: typeof row.harness === "string" ? row.harness : "workspace",
      harnessLabel: typeof row.harnessLabel === "string" ? row.harnessLabel : "Workspace",
      kind: typeof row.kind === "string" ? row.kind : "file",
      path: row.path,
      detail: typeof row.detail === "string" ? row.detail : "",
      estimatedItems: Number(row.estimatedItems) || 1,
    }];
  });
}

function readPreviewPayload(payload: unknown): ImportPreview | null {
  if (!isRecord(payload) || !Array.isArray(payload.candidates)) return null;
  const candidates: ImportCandidate[] = payload.candidates.flatMap((row) => {
    if (!isRecord(row) || typeof row.title !== "string" || typeof row.content !== "string") return [];
    const links = Array.isArray(row.links) ? row.links.filter((l): l is string => typeof l === "string") : [];
    return [{
      key: typeof row.key === "string" ? row.key : `${row.title}:${row.content.slice(0, 24)}`,
      title: row.title,
      content: row.content,
      harness: typeof row.harness === "string" ? row.harness : "workspace",
      sourcePath: typeof row.sourcePath === "string" ? row.sourcePath : "",
      links,
      botHandle: typeof row.botHandle === "string" ? row.botHandle : null,
      kind: typeof row.kind === "string" ? row.kind : "note",
      duplicate: Boolean(row.duplicate),
      existingTitle: typeof row.existingTitle === "string" ? row.existingTitle : "",
    }];
  });
  const warnings = Array.isArray(payload.warnings)
    ? payload.warnings.filter((w): w is string => typeof w === "string")
    : [];
  return {
    candidates,
    totalFilesRead: Number(payload.totalFilesRead) || 0,
    skippedFiles: Number(payload.skippedFiles) || 0,
    secretsScrubbed: Number(payload.secretsScrubbed) || 0,
    warnings,
  };
}

export function MemorySettings({
  draft,
  set,
}: {
  draft: Settings;
  set: <K extends keyof Settings>(key: K, value: Settings[K]) => void;
}) {
  const snap = useRonic((s) => s.snap)!;
  const run = useRonic((s) => s.run);
  const recover = useRonic((s) => s.recover);
  const recovering = useRonic((s) => s.recovering);
  const go = useRonic((s) => s.go);
  const busy = useRonic((s) => s.busy);
  const setToast = useRonic((s) => s.setToast);

  const desktop = isTauri();
  const fileInputRef = useRef<HTMLInputElement | null>(null);

  // Import state
  const [working, setWorking] = useState(false);
  const [statusNote, setStatusNote] = useState("");
  const [sources, setSources] = useState<MemorySourceHit[]>([]);
  const [selectedSourceIds, setSelectedSourceIds] = useState<Record<string, boolean>>({});
  const [showPaste, setShowPaste] = useState(false);
  const [pasteText, setPasteText] = useState("");
  const [sourceHint, setSourceHint] = useState("auto");
  const [importMode, setImportMode] = useState<"atomic" | "notes">("atomic");
  const [targetBotId, setTargetBotId] = useState("global");
  const [conflictPolicy, setConflictPolicy] = useState<"skip" | "update" | "keep_both">("skip");
  const [lastPaths, setLastPaths] = useState<string[]>([]);
  const [lastInlineFiles, setLastInlineFiles] = useState<InlineImportFile[]>([]);
  const [preview, setPreview] = useState<ImportPreview | null>(null);
  const [selectedCandidateKeys, setSelectedCandidateKeys] = useState<Record<string, boolean>>({});

  // Sync-out state
  const [pushFolder, setPushFolder] = useState(draft.projectRoot || "");
  const [pushTargets, setPushTargets] = useState<Record<string, boolean>>({
    cursor: true,
    claude: true,
    gemini: false,
    agents: false,
  });

  // Engine routing state
  const [routeScope, setRouteScope] = useState("global");
  const [confirmClearSource, setConfirmClearSource] = useState<string | null>(null);

  const activeMemories = useMemo(() => (snap.memories ?? []).filter((m) => !m.invalidAt), [snap.memories]);
  const sourceSummary = useMemo(() => summarizeMemorySources(activeMemories), [activeMemories]);
  const importedCount = useMemo(
    () => sourceSummary.filter((s) => s.imported).reduce((sum, s) => sum + s.count, 0),
    [sourceSummary],
  );
  const graphLinksCount = useMemo(
    () => activeMemories.reduce((sum, m) => sum + (m.relations?.length ?? 0) + (m.wikilinks?.length ?? 0), 0),
    [activeMemories],
  );
  const activeRoute = useMemo(
    () => snap.memoryRoutes?.find((r) => r.id === routeScope) ?? snap.memoryRoute,
    [snap.memoryRoutes, snap.memoryRoute, routeScope],
  );
  const activeEngine = useMemo(
    () => snap.memoryEngines.find((e) => e.id === (activeRoute?.engineId || snap.memoryRoute.engineId)),
    [snap.memoryEngines, activeRoute, snap.memoryRoute.engineId],
  );
  const companionMounted = snap.memoryRoute.companionEngineId === "obsidian_khoj";

  async function scanSources(folder?: string) {
    setWorking(true);
    setStatusNote(folder ? `Scanning ${folder} for harness & AI workspace memories…` : "Scanning installed harnesses & workspaces…");
    try {
      const res = await call("discover_memory_sources", { folder: folder || null });
      const hits = readSourcesPayload(res.payload);
      setSources(hits);
      const nextSel: Record<string, boolean> = {};
      for (const hit of hits) nextSel[hit.id] = true;
      setSelectedSourceIds(nextSel);
      setStatusNote(res.toast || `Found ${hits.length} source(s).`);
    } catch (error) {
      setStatusNote(error instanceof Error ? error.message : String(error));
    } finally {
      setWorking(false);
    }
  }

  async function runPreview(paths: string[], inlineFiles: InlineImportFile[], rawText: string, modeOverride?: "atomic" | "notes") {
    const useMode = modeOverride ?? importMode;
    if (paths.length === 0 && inlineFiles.length === 0 && !rawText.trim()) {
      setStatusNote("Pick files, select discovered sources, or paste notes first.");
      return;
    }
    setWorking(true);
    setStatusNote("Parsing & checking duplicates…");
    try {
      const res = await call("preview_memory_import", {
        paths,
        rawText: rawText.trim() || null,
        sourceHint,
        mode: useMode,
        inlineFiles,
      });
      const parsed = readPreviewPayload(res.payload);
      if (!parsed) {
        setStatusNote("Could not parse the selected source.");
        return;
      }
      setLastPaths(paths);
      setLastInlineFiles(inlineFiles);
      setPreview(parsed);
      const nextSelected: Record<string, boolean> = {};
      for (const item of parsed.candidates) {
        nextSelected[item.key] = !item.duplicate;
      }
      setSelectedCandidateKeys(nextSelected);
      const newCount = parsed.candidates.filter((c) => !c.duplicate).length;
      setStatusNote(
        parsed.candidates.length === 0
          ? "No durable memories found in that selection. Try switching between Atomic facts and Whole notes."
          : `Ready to import: ${newCount} new, ${parsed.candidates.length - newCount} already in vault.`,
      );
    } catch (error) {
      setStatusNote(error instanceof Error ? error.message : String(error));
    } finally {
      setWorking(false);
    }
  }

  async function handleBrowseWorkspaceFolder() {
    if (!desktop) {
      fileInputRef.current?.click();
      return;
    }
    try {
      const picked = await pickPaths("folder");
      if (picked[0]) await scanSources(picked[0]);
    } catch (error) {
      setStatusNote(error instanceof Error ? error.message : String(error));
    }
  }

  async function handlePickFiles() {
    if (!desktop) {
      fileInputRef.current?.click();
      return;
    }
    try {
      const picked = await pickPaths("files");
      if (picked.length > 0) {
        await runPreview(picked, [], "");
      }
    } catch (error) {
      setStatusNote(error instanceof Error ? error.message : String(error));
    }
  }

  async function handleBrowserUpload(files: FileList | null) {
    if (!files || files.length === 0) return;
    const inlineFiles: InlineImportFile[] = [];
    for (const file of Array.from(files).slice(0, 30)) {
      if (file.size > 24 * 1024 * 1024) continue;
      const content = await file.text();
      inlineFiles.push({ name: file.name, content });
    }
    await runPreview([], inlineFiles, "");
  }

  async function handleCommitImport() {
    if (!preview) return;
    const chosen = preview.candidates.filter((c) => selectedCandidateKeys[c.key]);
    if (chosen.length === 0) {
      setStatusNote("Select at least one memory item to import.");
      return;
    }
    setWorking(true);
    try {
      const res = await run("import_memories", {
        candidates: chosen.map((c) => ({
          title: c.title,
          content: c.content,
          harness: c.harness,
          sourcePath: c.sourcePath,
          links: c.links,
          botHandle: c.botHandle ?? null,
          kind: c.kind,
        })),
        targetBotId: targetBotId === "global" ? null : targetBotId,
        conflictPolicy,
      });
      if (res?.toast) setStatusNote(res.toast);
      setPreview(null);
      setPasteText("");
    } finally {
      setWorking(false);
    }
  }

  async function handleExport(format: "json" | "markdown") {
    setWorking(true);
    try {
      const res = await call("export_memories_bundle", { format, includeCurated: true });
      const payload = isRecord(res.payload) ? res.payload : null;
      const filename = payload && typeof payload.filename === "string" ? payload.filename : `ronic-memory-vault.${format === "json" ? "json" : "md"}`;
      const content = payload && typeof payload.content === "string" ? payload.content : "";
      if (!content) {
        setStatusNote("Nothing to export.");
        return;
      }
      const savedPath = await saveExportedFile(filename, textToBase64(content), false);
      const msg = desktop ? `Exported to ${savedPath}` : `Downloaded ${filename}`;
      setStatusNote(msg);
      setToast(msg);
    } catch (error) {
      setStatusNote(error instanceof Error ? error.message : String(error));
    } finally {
      setWorking(false);
    }
  }

  async function handlePushToWorkspace() {
    const targets = Object.entries(pushTargets)
      .filter(([, on]) => on)
      .map(([key]) => key);
    if (targets.length === 0) {
      setStatusNote("Select at least one harness rule target.");
      return;
    }
    const folder = pushFolder.trim() || draft.projectRoot.trim();
    const res = await run("push_memories_to_workspace", { folder, targets });
    if (res?.toast) setStatusNote(res.toast);
  }

  const selectedSourcePaths = sources.filter((s) => selectedSourceIds[s.id]).map((s) => s.path);
  const selectedCandidatesCount = preview ? preview.candidates.filter((c) => selectedCandidateKeys[c.key]).length : 0;

  return (
    <div className="stack">
      <div className="between">
        <div>
          <h2 className="h2">Memory and portability</h2>
          <p className="muted">Mem0 keeps notes local in state.db. Bring memories from other AI harnesses or workspaces, sync with Obsidian, or export a portable copy.</p>
        </div>
        <button type="button" className="btn ghost small" onClick={() => go("memory")}>Open Memory</button>
      </div>

      <div className="grid-3">
        <article className="card">
          <div className="muted">Active notes</div>
          <div className="kpi">{activeMemories.length}</div>
          <div className="faint">{importedCount} imported · {(snap.curated ?? []).length} always-on</div>
        </article>
        <article className="card">
          <div className="muted">Active engine</div>
          <strong>{activeEngine?.label ?? activeRoute?.engineId ?? "Mem0 (built in)"}</strong>
          <div className="faint">{companionMounted ? "Obsidian companion mounted" : activeEngine?.detail || activeEngine?.availability || "Local SQLite vault"}</div>
        </article>
        <article className="card">
          <div className="muted">Graph & sources</div>
          <div className="kpi">{graphLinksCount}</div>
          <div className="faint">links across {sourceSummary.length} source{sourceSummary.length === 1 ? "" : "s"}</div>
        </article>
      </div>

      {statusNote ? <p className="muted mono" role="status">{statusNote}</p> : null}

      {/* 1. BRING MEMORIES FROM OTHER HARNESSES & AI WORKSPACES */}
      <article className="card stack">
        <div className="between">
          <div>
            <strong>Bring memories from harnesses & AI workspaces</strong>
            <p className="faint">Imports CLAUDE.md, ~/.claude memory, Cursor rules, Codex AGENTS.md, Gemini/Antigravity rules, Windsurf, Continue, Obsidian, ChatGPT/Claude exports, JSON backups, or another Ronic workspace.</p>
          </div>
          <Pill kind="ok">Secrets scrubbed</Pill>
        </div>

        <input
          ref={fileInputRef}
          type="file"
          multiple
          accept=".json,.md,.mdc,.txt"
          style={{ display: "none" }}
          onChange={(event) => {
            void handleBrowserUpload(event.target.files);
            event.target.value = "";
          }}
        />

        <div className="row-actions">
          <button type="button" className="btn" disabled={busy || working} onClick={() => void scanSources()}>
            <Search size={14} style={{ marginRight: 6, verticalAlign: "-2px" }} />
            Scan harnesses & workspaces
          </button>
          <button type="button" className="btn ghost" disabled={busy || working} onClick={() => void handleBrowseWorkspaceFolder()}>
            <FolderOpen size={14} style={{ marginRight: 6, verticalAlign: "-2px" }} />
            {desktop ? "Pick workspace folder" : "Upload workspace files"}
          </button>
          <button type="button" className="btn ghost" disabled={busy || working} onClick={() => void handlePickFiles()}>
            <Upload size={14} style={{ marginRight: 6, verticalAlign: "-2px" }} />
            Import export / files
          </button>
          <button type="button" className="btn ghost" onClick={() => setShowPaste((v) => !v)}>
            <Sparkles size={14} style={{ marginRight: 6, verticalAlign: "-2px" }} />
            {showPaste ? "Hide paste box" : "Paste text / JSON"}
          </button>
        </div>

        {showPaste ? (
          <div className="stack">
            <div className="grid-2">
              <label className="field">
                <span>Source format</span>
                <select className="select" value={sourceHint} onChange={(e) => setSourceHint(e.target.value)}>
                  <option value="auto">Auto-detect format</option>
                  <option value="chatgpt">ChatGPT (Saved memories / conversations.json)</option>
                  <option value="claude_web">Claude.ai (memories.json / projects / text)</option>
                  <option value="claude_code">Claude Code (CLAUDE.md / MEMORY.md)</option>
                  <option value="cursor">Cursor (.cursorrules / .mdc)</option>
                  <option value="codex">Codex / OpenCode (AGENTS.md)</option>
                  <option value="gemini">Gemini / Antigravity (GEMINI.md / rules)</option>
                  <option value="ronic_backup">Ronic / Mem0 JSON</option>
                </select>
              </label>
              <label className="field">
                <span>Extraction mode</span>
                <select className="select" value={importMode} onChange={(e) => setImportMode(e.target.value === "notes" ? "notes" : "atomic")}>
                  <option value="atomic">Atomic facts (split rules & dedup)</option>
                  <option value="notes">Keep whole notes / docs</option>
                </select>
              </label>
            </div>
            <label className="field">
              <span>Paste ChatGPT memories, Claude memory, markdown rules, or JSON</span>
              <textarea
                className="area"
                rows={5}
                value={pasteText}
                onChange={(e) => setPasteText(e.target.value)}
                placeholder="- Prefers TypeScript with strict mode&#10;- Always run tests before finishing"
              />
            </label>
            <div className="row-actions">
              <button
                type="button"
                className="btn small"
                disabled={working || !pasteText.trim()}
                onClick={() => void runPreview([], [], pasteText)}
              >
                Preview pasted memories
              </button>
            </div>
          </div>
        ) : null}

        {sources.length > 0 ? (
          <div className="stack" style={{ borderTop: "1px solid var(--border)", paddingTop: 12 }}>
            <div className="between">
              <span className="muted">Discovered sources ({selectedSourcePaths.length}/{sources.length} selected)</span>
              <div className="row-actions">
                <button
                  type="button"
                  className="btn ghost small"
                  onClick={() => {
                    const all: Record<string, boolean> = {};
                    for (const s of sources) all[s.id] = true;
                    setSelectedSourceIds(all);
                  }}
                >
                  Select all
                </button>
                <button type="button" className="btn ghost small" onClick={() => setSelectedSourceIds({})}>
                  Clear
                </button>
                <button
                  type="button"
                  className="btn small"
                  disabled={working || selectedSourcePaths.length === 0}
                  onClick={() => void runPreview(selectedSourcePaths, [], "")}
                >
                  Preview selected ({selectedSourcePaths.length})
                </button>
              </div>
            </div>
            <div className="stack" style={{ maxHeight: 220, overflowY: "auto" }}>
              {sources.map((src) => (
                <label
                  key={src.id}
                  className="between"
                  style={{
                    padding: "8px 10px",
                    border: "1px solid var(--border)",
                    borderRadius: 10,
                    cursor: "pointer",
                    gap: 10,
                  }}
                >
                  <span style={{ display: "flex", alignItems: "center", gap: 10, minWidth: 0 }}>
                    <input
                      type="checkbox"
                      checked={Boolean(selectedSourceIds[src.id])}
                      onChange={(e) => setSelectedSourceIds((prev) => ({ ...prev, [src.id]: e.target.checked }))}
                    />
                    <span style={{ minWidth: 0 }}>
                      <span style={{ display: "flex", alignItems: "center", gap: 6, flexWrap: "wrap" }}>
                        <strong>{src.harnessLabel}</strong>
                        <span className="faint">{src.detail}</span>
                      </span>
                      <span className="mono faint" style={{ display: "block", overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>
                        {src.path}
                      </span>
                    </span>
                  </span>
                </label>
              ))}
            </div>
          </div>
        ) : null}

        {preview ? (
          <div className="stack" style={{ borderTop: "1px solid var(--border)", paddingTop: 12 }}>
            <div className="between">
              <div style={{ display: "flex", alignItems: "center", gap: 8, flexWrap: "wrap" }}>
                <strong>Import preview</strong>
                <Pill kind="ok">{preview.candidates.filter((c) => !c.duplicate).length} new</Pill>
                {preview.candidates.some((c) => c.duplicate) ? (
                  <Pill kind="warn">{preview.candidates.filter((c) => c.duplicate).length} duplicate</Pill>
                ) : null}
                {preview.secretsScrubbed > 0 ? (
                  <Pill kind="warn">{preview.secretsScrubbed} secret{preview.secretsScrubbed === 1 ? "" : "s"} redacted</Pill>
                ) : null}
              </div>
              <button type="button" className="btn ghost small" onClick={() => setPreview(null)}>Dismiss</button>
            </div>

            {preview.warnings.length > 0 ? (
              <p className="faint">{preview.warnings.slice(0, 3).join(" · ")}</p>
            ) : null}

            <div className="grid-3">
              <label className="field">
                <span>Mode</span>
                <select
                  className="select"
                  value={importMode}
                  onChange={(e) => {
                    const nextMode = e.target.value === "notes" ? "notes" : "atomic";
                    setImportMode(nextMode);
                    void runPreview(lastPaths, lastInlineFiles, pasteText, nextMode);
                  }}
                >
                  <option value="atomic">Atomic facts (extract)</option>
                  <option value="notes">Whole notes</option>
                </select>
              </label>
              <label className="field">
                <span>Destination scope</span>
                <select className="select" value={targetBotId} onChange={(e) => setTargetBotId(e.target.value)}>
                  <option value="global">Workspace default (all bots)</option>
                  {snap.profiles.map((p) => (
                    <option key={p.id} value={p.id}>{p.handle} ({p.role || "Scoped bot"})</option>
                  ))}
                </select>
              </label>
              <label className="field">
                <span>If title already exists</span>
                <select
                  className="select"
                  value={conflictPolicy}
                  onChange={(e) => {
                    const v = e.target.value;
                    setConflictPolicy(v === "update" || v === "keep_both" ? v : "skip");
                  }}
                >
                  <option value="skip">Skip duplicates</option>
                  <option value="update">Update existing note</option>
                  <option value="keep_both">Keep both</option>
                </select>
              </label>
            </div>

            <div className="row-actions">
              <button
                type="button"
                className="btn ghost small"
                onClick={() => {
                  const onlyNew: Record<string, boolean> = {};
                  for (const c of preview.candidates) onlyNew[c.key] = !c.duplicate;
                  setSelectedCandidateKeys(onlyNew);
                }}
              >
                Select new only
              </button>
              <button
                type="button"
                className="btn ghost small"
                onClick={() => {
                  const all: Record<string, boolean> = {};
                  for (const c of preview.candidates) all[c.key] = true;
                  setSelectedCandidateKeys(all);
                }}
              >
                Select all
              </button>
              <button type="button" className="btn ghost small" onClick={() => setSelectedCandidateKeys({})}>
                Select none
              </button>
            </div>

            <div className="stack" style={{ maxHeight: 260, overflowY: "auto" }}>
              {preview.candidates.map((cand) => (
                <label
                  key={cand.key}
                  style={{
                    display: "flex",
                    alignItems: "flex-start",
                    gap: 10,
                    padding: "9px 11px",
                    border: "1px solid var(--border)",
                    borderRadius: 10,
                    cursor: "pointer",
                  }}
                >
                  <input
                    type="checkbox"
                    style={{ marginTop: 3 }}
                    checked={Boolean(selectedCandidateKeys[cand.key])}
                    onChange={(e) => setSelectedCandidateKeys((prev) => ({ ...prev, [cand.key]: e.target.checked }))}
                  />
                  <div style={{ flex: 1, minWidth: 0 }}>
                    <div className="between" style={{ gap: 8 }}>
                      <strong style={{ overflow: "hidden", textOverflow: "ellipsis", whiteSpace: "nowrap" }}>{cand.title}</strong>
                      <span className="row-actions" style={{ flexWrap: "nowrap" }}>
                        <Pill>{harnessLabel(cand.harness)}</Pill>
                        {cand.kind.startsWith("curated_") ? <Pill kind="ok">always-on</Pill> : null}
                        {cand.duplicate ? <Pill kind="warn">exists</Pill> : null}
                      </span>
                    </div>
                    <p className="muted" style={{ margin: "3px 0 0", fontSize: 12, lineHeight: 1.4, wordBreak: "break-word" }}>
                      {cand.content.length > 200 ? `${cand.content.slice(0, 200)}…` : cand.content}
                    </p>
                  </div>
                </label>
              ))}
            </div>

            <div className="between">
              <span className="faint">{selectedCandidatesCount} of {preview.candidates.length} selected</span>
              <button
                type="button"
                className="btn"
                disabled={busy || working || selectedCandidatesCount === 0}
                onClick={() => void handleCommitImport()}
              >
                Import {selectedCandidatesCount} selected
              </button>
            </div>
          </div>
        ) : null}
      </article>

      {/* 2. EXPORT & SYNC OUT TO HARNESSES / WORKSPACES */}
      <article className="card stack">
        <div>
          <strong>Export & share memories with other workspaces</strong>
          <p className="faint">Export a portable vault backup or write Ronic memories cleanly into a project&apos;s harness rule files (non-destructive).</p>
        </div>

        <div className="row-actions">
          <button type="button" className="btn ghost" disabled={working} onClick={() => void handleExport("json")}>
            <Download size={14} style={{ marginRight: 6, verticalAlign: "-2px" }} />
            Export vault JSON
          </button>
          <button type="button" className="btn ghost" disabled={working} onClick={() => void handleExport("markdown")}>
            <Download size={14} style={{ marginRight: 6, verticalAlign: "-2px" }} />
            Export Markdown
          </button>
        </div>

        <div className="stack" style={{ borderTop: "1px solid var(--border)", paddingTop: 12 }}>
          <label className="field">
            <span>Target project / workspace folder</span>
            <span className="row-actions" style={{ width: "100%" }}>
              <input
                className="input"
                style={{ flex: 1, minWidth: 0 }}
                value={pushFolder}
                onChange={(e) => setPushFolder(e.target.value)}
                placeholder={draft.projectRoot || "Select a project folder"}
              />
              <button
                type="button"
                className="btn ghost"
                disabled={!desktop || working}
                onClick={async () => {
                  const picked = await pickPaths("folder");
                  if (picked[0]) setPushFolder(picked[0]);
                }}
              >
                Browse
              </button>
            </span>
          </label>
          <div className="row-actions">
            {[
              ["cursor", "Cursor (.cursor/rules/ronic-memories.mdc)"],
              ["claude", "Claude Code (.claude/rules/ronic-memories.md)"],
              ["gemini", "Gemini (.gemini/rules/ronic-memories.md)"],
              ["agents", "AGENTS.md (fenced block)"],
            ].map(([id, label]) => (
              <label key={id} className="pill" style={{ cursor: "pointer", height: 28 }}>
                <input
                  type="checkbox"
                  checked={Boolean(pushTargets[id])}
                  onChange={(e) => setPushTargets((prev) => ({ ...prev, [id]: e.target.checked }))}
                />
                <span>{label}</span>
              </label>
            ))}
          </div>
          <div className="row-actions">
            <button
              type="button"
              className="btn ghost small"
              disabled={busy || working || !(pushFolder.trim() || draft.projectRoot.trim())}
              onClick={() => void handlePushToWorkspace()}
            >
              <Layers size={13} style={{ marginRight: 6, verticalAlign: "-2px" }} />
              Sync memories to selected harnesses
            </button>
          </div>
        </div>
      </article>

      {/* 3. ENGINES, OBSIDIAN & ROUTING */}
      <article className="card stack">
        <div className="between">
          <div>
            <strong>Engines, routing & Obsidian companion</strong>
            <p className="faint">Pick the active engine per scope or mount Obsidian alongside Mem0.</p>
          </div>
          <div className="row-actions">
            <button type="button" className="btn ghost small" disabled={busy} onClick={() => void run("scan_memory_engines")}>
              Scan engines
            </button>
            <button type="button" className="btn ghost small" disabled={recovering} onClick={() => void recover()}>
              <RefreshCw size={12} style={{ marginRight: 5, verticalAlign: "-2px" }} />
              {recovering ? "Refreshing…" : "Refresh"}
            </button>
          </div>
        </div>

        <div className="grid-2">
          <label className="field">
            <span>Route scope</span>
            <select className="select" value={routeScope} onChange={(e) => setRouteScope(e.target.value)}>
              <option value="global">Workspace default</option>
              {snap.profiles.map((p) => (
                <option key={p.id} value={p.id}>{p.handle}</option>
              ))}
            </select>
          </label>
          <label className="field">
            <span>Engine for this scope</span>
            <select
              className="select"
              value={activeRoute?.engineId || snap.memoryRoute.engineId}
              disabled={busy}
              onChange={(e) => void run("set_memory_route", { scope: routeScope, engineId: e.target.value })}
            >
              {snap.memoryEngines.map((item) => (
                <option
                  key={item.id}
                  value={item.id}
                  disabled={item.availability === "missing" || (item.id !== "mem0_builtin" && item.id !== "obsidian_khoj")}
                >
                  {item.label} ({item.availability})
                </option>
              ))}
            </select>
          </label>
        </div>

        <div className="stack">
          {snap.memoryEngines.map((item) => (
            <div key={item.id} className="between">
              <span>{item.label}</span>
              <Pill kind={item.availability === "builtin" || item.availability === "ready" || item.availability === "detected" ? "ok" : ""}>
                {item.availability}
              </Pill>
            </div>
          ))}
        </div>

        <label className="field">
          <span>Obsidian vault folder</span>
          <span className="row-actions" style={{ width: "100%" }}>
            <input
              className="input"
              style={{ flex: 1, minWidth: 0 }}
              value={draft.obsidianVault}
              onChange={(event) => set("obsidianVault", event.target.value)}
              placeholder="Folder the desktop scan can see"
            />
            <button
              type="button"
              className="btn ghost"
              disabled={!desktop || busy}
              onClick={async () => {
                const picked = await pickPaths("folder");
                if (picked[0]) set("obsidianVault", picked[0]);
              }}
            >
              Browse
            </button>
          </span>
        </label>
        {draft.obsidianVault.trim() !== snap.settings.obsidianVault.trim() ? (
          <p className="faint">Click Save changes above to apply the new Obsidian vault folder before syncing or mounting.</p>
        ) : null}

        <button
          type="button"
          className="toggle"
          disabled={busy || (!companionMounted && !snap.settings.obsidianVault.trim())}
          aria-pressed={companionMounted}
          onClick={() => void run(companionMounted ? "unmount_memory_companion" : "mount_memory_companion", companionMounted ? {} : { engineId: "obsidian_khoj" })}
        >
          <span>Mount Obsidian as companion vault (mirror Mem0 notes as Markdown)</span>
          <span className={companionMounted ? "switch on" : "switch"} aria-hidden="true" />
        </button>

        <div className="row-actions">
          <button
            type="button"
            className="btn ghost small"
            disabled={busy || !snap.settings.obsidianVault.trim()}
            onClick={() => void run("sync_memories_to_engine", { targetEngineId: "obsidian_khoj" })}
          >
            Copy Mem0 to Obsidian
          </button>
          <button
            type="button"
            className="btn ghost small"
            disabled={busy || !snap.settings.obsidianVault.trim()}
            onClick={() => void run("refresh_memory_vault", { engineId: "obsidian_khoj" })}
          >
            Refresh from Obsidian
          </button>
        </div>
      </article>

      {/* 4. VAULT SOURCES & HYGIENE */}
      <article className="card stack">
        <div className="between">
          <div>
            <strong>Sources & vault hygiene</strong>
            <p className="faint">Deduplicate identical notes or clear a specific imported harness batch.</p>
          </div>
          <div className="row-actions">
            <button
              type="button"
              className="btn ghost small"
              disabled={busy}
              onClick={() => void run("maintain_memory_vault", { action: "dedup" })}
            >
              Deduplicate notes
            </button>
            <button
              type="button"
              className="btn ghost small"
              disabled={busy}
              onClick={() => void run("maintain_memory_vault", { action: "purge_invalid" })}
            >
              Purge archived
            </button>
          </div>
        </div>

        {sourceSummary.length === 0 ? (
          <p className="muted">No active notes saved yet.</p>
        ) : (
          <div className="stack">
            {sourceSummary.map((row) => (
              <div key={row.sourceType} className="between">
                <span style={{ display: "flex", alignItems: "center", gap: 8 }}>
                  <span>{row.label}</span>
                  <span className="mono faint">{row.sourceType}</span>
                </span>
                <span className="row-actions" style={{ alignItems: "center" }}>
                  <Pill kind={row.imported ? "info" : ""}>{row.count}</Pill>
                  {row.imported ? (
                    confirmClearSource === row.sourceType ? (
                      <>
                        <button
                          type="button"
                          className="btn danger small"
                          disabled={busy}
                          onClick={() => {
                            setConfirmClearSource(null);
                            void run("maintain_memory_vault", { action: "clear_source", sourceType: row.sourceType });
                          }}
                        >
                          Confirm clear
                        </button>
                        <button type="button" className="btn ghost small" onClick={() => setConfirmClearSource(null)}>
                          Cancel
                        </button>
                      </>
                    ) : (
                      <button
                        type="button"
                        className="btn ghost small"
                        title={`Clear notes from ${row.label}`}
                        onClick={() => setConfirmClearSource(row.sourceType)}
                      >
                        <Trash2 size={12} />
                      </button>
                    )
                  ) : null}
                </span>
              </div>
            ))}
          </div>
        )}
      </article>
    </div>
  );
}
