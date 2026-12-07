// A chat model belongs to one bot. Picking it for a second bot takes it off the first.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { pathToFileURL } from "node:url";

const root = path.resolve(import.meta.dirname, "..");
const outDir = mkdtempSync(path.join(tmpdir(), "ronic-models-"));

const compile = spawnSync(
  process.execPath,
  [
    path.join(root, "node_modules", "typescript", "bin", "tsc"),
    "--target", "ES2022",
    "--module", "ES2022",
    "--moduleResolution", "bundler",
    "--lib", "ES2022,DOM",
    "--strict",
    "--skipLibCheck",
    path.join(root, "src", "kernel", "modelPrefs.ts"),
    path.join(root, "src", "kernel", "workspaceTools.ts"),
    "--outDir", outDir,
  ],
  { encoding: "utf8" },
);
assert.equal(compile.status, 0, compile.stdout + compile.stderr);

const emitted = path.join(outDir, "kernel", "modelPrefs.js");
writeFileSync(emitted, readFileSync(emitted, "utf8").replace('from "./liveChat"', 'from "./liveChat.js"'));
const wsEmitted = path.join(outDir, "kernel", "workspaceTools.js");
writeFileSync(
  wsEmitted,
  readFileSync(wsEmitted, "utf8")
    .replace('from "./skillIndex"', 'from "./skillIndex.js"')
    .replace('from "./replyContract"', 'from "./replyContract.js"'),
);
const mod = await import(pathToFileURL(emitted).href);
const liveChat = await import(pathToFileURL(path.join(outDir, "kernel", "liveChat.js")).href);
const workspaceTools = await import(pathToFileURL(wsEmitted).href);
process.on("exit", () => rmSync(outDir, { recursive: true, force: true }));

test("multiple bots can share the same model without conflict", () => {
  const first = mod.claimModel({}, "bot_a", "prov_grok:grok-4");
  const second = mod.claimModel(first, "bot_b", "prov_grok:grok-4");
  assert.equal(second.bot_a, "prov_grok:grok-4");
  assert.equal(second.bot_b, "prov_grok:grok-4");
  assert.equal(mod.modelClaimedBy(second, "prov_grok:grok-4", "bot_b"), "");
  assert.equal(mod.modelClaimedBy(second, "prov_grok:grok-4", "bot_a"), "");
});

test("clearing one bot leaves the other bot's model", () => {
  const both = mod.claimModel(mod.claimModel({}, "bot_a", "prov_openai:gpt-4o"), "bot_b", "prov_anthropic:claude");
  const cleared = mod.claimModel(both, "bot_a", "");
  assert.equal(cleared.bot_a, undefined);
  assert.equal(cleared.bot_b, "prov_anthropic:claude");
});

test("two bots can keep two different models", () => {
  const both = mod.claimModel(mod.claimModel({}, "bot_a", "prov_openai:gpt-4o"), "bot_b", "prov_anthropic:claude");
  assert.equal(both.bot_a, "prov_openai:gpt-4o");
  assert.equal(both.bot_b, "prov_anthropic:claude");
});

function fakeStorage(initial = {}) {
  const data = { ...initial };
  globalThis.localStorage = {
    getItem: (key) => data[key] ?? null,
    setItem: (key, value) => {
      data[key] = String(value);
    },
    removeItem: (key) => {
      delete data[key];
    },
  };
  return data;
}

test("catalog lists only models whose provider has a key", () => {
  fakeStorage();
  const live = [
    { id: "prov_nvidia:m", label: "M", providerId: "prov_nvidia", kind: "openai", previewBase: "", upstreamModel: "m", group: "NVIDIA NIM" },
    { id: "prov_groq:q", label: "Q", providerId: "prov_groq", kind: "openai", previewBase: "", upstreamModel: "q", group: "Groq" },
  ];
  const custom = [
    { id: "custom:bedrock", label: "Bedrock id", providerId: "prov_bedrock", kind: "bedrock", previewBase: "", upstreamModel: "model-id", group: "Custom", custom: true },
  ];
  fakeStorage({ "ronic.liveModels.v1": JSON.stringify(live), "ronic.customModels.v1": JSON.stringify(custom) });
  const out = mod.catalog(["prov_nvidia", "prov_bedrock"], false);
  assert.deepEqual(out.map((model) => model.id).sort(), ["custom:bedrock", "prov_nvidia:m"]);
});

test("a blocked storage write never breaks the model menu", () => {
  globalThis.localStorage = {
    getItem: () => null,
    setItem: () => {
      throw new Error("quota exceeded");
    },
    removeItem: () => {},
  };
  assert.doesNotThrow(() => mod.toggleStar("prov_nvidia:m"));
  assert.doesNotThrow(() => mod.setEffort("prov_nvidia:m", "high"));
});

test("toAnthropic and toGemini preserve cross-model history starting after compaction", () => {
  const anthropic = liveChat.toAnthropic([
    { role: "system", content: "sys" },
    { role: "assistant", content: "Earlier analysis" },
    { role: "user", content: "First follow-up" },
    { role: "user", content: "Second follow-up" },
  ]);
  assert.equal(anthropic.messages[0].role, "user");
  assert.equal(anthropic.messages[1].role, "assistant");
  assert.equal(anthropic.messages[2].role, "user");
  assert.match(anthropic.messages[2].content, /First follow-up[\s\S]*Second follow-up/);

  const gemini = liveChat.toGemini([
    { role: "system", content: "sys" },
    { role: "assistant", content: "Earlier analysis" },
    { role: "user", content: "continue" },
  ]);
  assert.equal(gemini.contents[0].role, "user");
  assert.notEqual(gemini.contents[0].parts[0].text, ".");
});

test("applyWorkspaceTool handles multi-term search, full read, graph lookup, and forget", () => {
  let seq = 0;
  const nextId = () => `id_${++seq}`;
  const bag = {
    memories: [],
    curated: [],
    skills: [],
    providers: [],
    threads: [],
    proposals: [],
    profileId: "bot_a",
    delta: "",
  };
  const saved = workspaceTools.applyWorkspaceTool(
    bag,
    "save_memory",
    { title: "Postgres Pool Config", content: `${"A".repeat(250)} secret-end-marker` },
    nextId,
  );
  assert.match(saved, /Saved memory/);
  workspaceTools.applyWorkspaceTool(bag, "update_memory_graph", { title: "Postgres Pool Config", target: "PgBouncer", relation: "USES" }, nextId);

  const hit = workspaceTools.applyWorkspaceTool(bag, "search_memory", { query: "postgres PgBouncer" }, nextId);
  assert.match(hit, /Postgres Pool Config/);

  const full = workspaceTools.applyWorkspaceTool(bag, "read_memory", { title: "Postgres Pool Config" }, nextId);
  assert.match(full, /secret-end-marker/);
  assert.match(full, /USES PgBouncer/);

  const graph = workspaceTools.applyWorkspaceTool(bag, "read_memory_graph", { entity: "PgBouncer" }, nextId);
  assert.match(graph, /Postgres Pool Config.*USES.*PgBouncer/);

  const forgot = workspaceTools.applyWorkspaceTool(bag, "forget_memory", { title: "Postgres Pool Config" }, nextId);
  assert.match(forgot, /Forgot memory/);
  assert.equal(bag.memories.length, 0);

  const updateMsg = workspaceTools.applyWorkspaceTool(bag, "send_message", { mode: "update", text: "Auditing Stripe webhook route" }, nextId);
  assert.match(updateMsg, /Progress update/);
  const finalMsg = workspaceTools.applyWorkspaceTool(bag, "send_message", { mode: "final", text: "Done and verified." }, nextId);
  assert.match(finalMsg, /Final answer/);
  const emptyMsg = workspaceTools.applyWorkspaceTool(bag, "send_message", { mode: "update", text: "   " }, nextId);
  assert.match(emptyMsg, /needs text/);
});
