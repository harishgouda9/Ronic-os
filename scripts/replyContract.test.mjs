// Tests for outcome-scoped autonomy, reply contract, and tool circuit breaker.
import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { pathToFileURL } from "node:url";

const root = path.resolve(import.meta.dirname, "..");
const outDir = mkdtempSync(path.join(tmpdir(), "ronic-reply-"));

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
    path.join(root, "src", "kernel", "replyContract.ts"),
    "--outDir", outDir,
  ],
  { encoding: "utf8" },
);
assert.equal(compile.status, 0, compile.stdout + compile.stderr);

const mod = await import(pathToFileURL(path.join(outDir, "replyContract.js")).href);
process.on("exit", () => rmSync(outDir, { recursive: true, force: true }));

// ── Outcome scope ───────────────────────────────────────────────────────────

test("extractOutcomeScope extracts verbs and entities", () => {
  const scope = mod.extractOutcomeScope("Book a table at Tasca tonight at 8", "turn_1");
  assert.ok(scope.verbs.includes("book"));
  assert.ok(scope.entities.some(e => e.toLowerCase().includes("tasca")));
  assert.equal(scope.turnId, "turn_1");
  assert.ok(scope.excluded.includes("payment"));
});

test("outcome scope allows steps within the named outcome", () => {
  const scope = mod.extractOutcomeScope("Book a table at Tasca tonight at 8", "turn_1");
  assert.deepEqual(mod.checkOutcomeScope(scope, "selecting 8pm time slot", "turn_1"), { allowed: true });
  assert.deepEqual(mod.checkOutcomeScope(scope, "entering name for reservation", "turn_1"), { allowed: true });
  assert.deepEqual(mod.checkOutcomeScope(scope, "confirming the booking", "turn_1"), { allowed: true });
});

test("outcome scope blocks payment, subscription, and scope-breaking actions", () => {
  const scope = mod.extractOutcomeScope("Book a table at Tasca tonight at 8", "turn_1");
  const pay = mod.checkOutcomeScope(scope, "entering card deposit of $50", "turn_1");
  assert.equal(pay.allowed, false);
  assert.match(pay.reason, /deposit/);

  const sub = mod.checkOutcomeScope(scope, "starting a subscription plan", "turn_1");
  assert.equal(sub.allowed, false);

  const diff = mod.checkOutcomeScope(scope, "switching to a different restaurant", "turn_1");
  assert.equal(diff.allowed, false);
  assert.match(diff.reason, /different restaurant/);
});

test("outcome scope expires on a new turn", () => {
  const scope = mod.extractOutcomeScope("Book a table at Tasca tonight at 8", "turn_1");
  const expired = mod.checkOutcomeScope(scope, "confirming the booking", "turn_2");
  assert.equal(expired.allowed, false);
  assert.match(expired.reason, /expired/);
});

test("null scope always blocks", () => {
  const result = mod.checkOutcomeScope(null, "anything", "turn_1");
  assert.equal(result.allowed, false);
  assert.match(result.reason, /No active scope/);
});

test("purchase scope covers basket and delivery but not new account", () => {
  const scope = mod.extractOutcomeScope("Buy this edition", "turn_1");
  assert.ok(scope.verbs.includes("buy"));
  assert.deepEqual(mod.checkOutcomeScope(scope, "adding to basket", "turn_1"), { allowed: true });
  assert.deepEqual(mod.checkOutcomeScope(scope, "selecting delivery address", "turn_1"), { allowed: true });
  const account = mod.checkOutcomeScope(scope, "creating a new account to proceed", "turn_1");
  assert.equal(account.allowed, false);
  assert.match(account.reason, /new account/);
});

// ── Tool failure circuit breaker ────────────────────────────────────────────

test("tool failures are tracked and hit the circuit breaker at 5", () => {
  let tracker = {};
  for (let i = 0; i < 4; i++) {
    tracker = mod.recordToolFailure(tracker, "web_search");
    assert.equal(mod.shouldStopTool(tracker, "web_search"), false);
  }
  tracker = mod.recordToolFailure(tracker, "web_search");
  assert.equal(mod.shouldStopTool(tracker, "web_search"), true);
  assert.equal(mod.shouldStopTool(tracker, "read_file"), false);
  assert.match(mod.circuitBreakerSummary(tracker), /web_search: 5 consecutive failures/);
});

test("a success resets the failure counter", () => {
  let tracker = {};
  for (let i = 0; i < 3; i++) tracker = mod.recordToolFailure(tracker, "api_call");
  tracker = mod.recordToolSuccess(tracker, "api_call");
  assert.equal(mod.shouldStopTool(tracker, "api_call"), false);
  assert.equal(mod.circuitBreakerSummary(tracker), "");
});

test("TOOL_FAILURE_LIMIT is 5", () => {
  assert.equal(mod.TOOL_FAILURE_LIMIT, 5);
});

// ── Reply formatting ────────────────────────────────────────────────────────

test("shouldAttachFile triggers on long text", () => {
  assert.equal(mod.shouldAttachFile("short"), false);
  assert.equal(mod.shouldAttachFile("x".repeat(2001)), true);
});

test("toolStatusLine formats a thin status line", () => {
  assert.equal(mod.toolStatusLine("terminal_command", "npm test"), "terminal_command · npm test");
  assert.ok(mod.toolStatusLine("run", "x".repeat(200)).length <= 140);
});

test("tablesToLists converts simple markdown tables to bullet lists", () => {
  const table = [
    "| Name | Role |",
    "| --- | --- |",
    "| Alice | Dev |",
    "| Bob | PM |",
  ].join("\n");
  const result = mod.tablesToLists(table);
  assert.ok(result.includes("•"));
  assert.ok(result.includes("Alice"));
  assert.ok(result.includes("Dev"));
  assert.equal(result.includes("| --- |"), false);
});

test("tablesToLists preserves non-table content", () => {
  const text = "Hello world\n\nThis is a paragraph.";
  assert.equal(mod.tablesToLists(text), text);
});

// ── Write comparison ────────────────────────────────────────────────────────

test("writeComparison shows before and after", () => {
  assert.equal(mod.writeComparison("title", "Draft", "Published"), "title: Draft → Published");
  assert.equal(mod.writeComparison("title", "Same", "Same"), "title: unchanged (Same)");
});

// ── Partial search guard ────────────────────────────────────────────────────

test("partial search results are detected", () => {
  assert.equal(mod.isPartialSearchResult("test query", 5, 20), true);
  assert.equal(mod.isPartialSearchResult("test query", 0, null), true);
  assert.equal(mod.isPartialSearchResult("test query", 10, 10), false);
  assert.equal(mod.isPartialSearchResult("test query", 10, null), false);
});

test("partial search disclaimer describes the gap", () => {
  assert.match(mod.partialSearchDisclaimer("users", 5, 20), /5 of 20/);
  assert.match(mod.partialSearchDisclaimer("users", 0, null), /no results found/);
  assert.equal(mod.partialSearchDisclaimer("users", 10, 10), "");
});

// ── ask_user choices ────────────────────────────────────────────────────────

test("requiresApproval catches payment, sign-in, and subscription", () => {
  assert.equal(mod.requiresApproval("process payment"), true);
  assert.equal(mod.requiresApproval("sign in to Google"), true);
  assert.equal(mod.requiresApproval("start a subscription"), true);
  assert.equal(mod.requiresApproval("pick a time slot"), false);
});

test("buildChoices creates labels with full meaning", () => {
  const choices = mod.buildChoices([
    { label: "8:00 PM", detail: "Tonight at Tasca, 2 guests" },
    { label: "8:30 PM", detail: "Tonight at Tasca, 2 guests" },
  ]);
  assert.equal(choices.length, 2);
  assert.equal(choices[0], "8:00 PM — Tonight at Tasca, 2 guests");
});

test("buildChoices works without detail", () => {
  const choices = mod.buildChoices([{ label: "Yes" }, { label: "No" }]);
  assert.deepEqual(choices, ["Yes", "No"]);
});

// ── Reply contract prompt ───────────────────────────────────────────────────

test("replyContractPrompt includes core rules", () => {
  const prompt = mod.replyContractPrompt("telegram");
  assert.match(prompt, /Reply contract/);
  assert.match(prompt, /Keep your own voice/);
  assert.match(prompt, /lists instead of tables/);
  assert.match(prompt, /Outcome-scoped autonomy/);
  assert.match(prompt, /Five repeated failures/);
  assert.match(prompt, /partial search/);
});

test("replyContractPrompt omits mobile hint for desktop", () => {
  const prompt = mod.replyContractPrompt("desktop");
  assert.equal(prompt.includes("lists instead of tables"), false);
  assert.match(prompt, /Reply contract/);
});
