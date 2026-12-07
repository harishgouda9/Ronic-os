import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import test from "node:test";
import { pathToFileURL } from "node:url";

const root = path.resolve(import.meta.dirname, "..");
const outDir = mkdtempSync(path.join(tmpdir(), "ronic-composio-"));

const compile = spawnSync(
  process.execPath,
  [
    path.join(root, "node_modules", "typescript", "bin", "tsc"),
    "--target", "ES2022",
    "--module", "ES2022",
    "--moduleResolution", "bundler",
    "--lib", "ES2022",
    "--strict",
    "--skipLibCheck",
    path.join(root, "src", "kernel", "composioAccounts.ts"),
    "--outDir", outDir,
  ],
  { encoding: "utf8" },
);
assert.equal(compile.status, 0, compile.stdout + compile.stderr);

const mod = await import(pathToFileURL(path.join(outDir, "composioAccounts.js")).href);
process.on("exit", () => rmSync(outDir, { recursive: true, force: true }));

test("a Composio list keeps the app name and drops the key", () => {
  const secret = "ck_super_secret_value";
  const accounts = mod.parseComposioAccounts({
    items: [
      { id: "ca_1", status: "ACTIVE", toolkit: { slug: "gmail" }, access_token: secret },
      { id: "ca_2", status: "EXPIRED", toolkit: { name: "Slack" } },
    ],
  });
  assert.deepEqual(accounts, [
    { id: "ca_1", name: "gmail", status: "ACTIVE" },
    { id: "ca_2", name: "Slack", status: "EXPIRED" },
  ]);
  assert.equal(JSON.stringify(accounts).includes(secret), false);
});

test("a command payload is the same list, and a missing list is empty", () => {
  assert.deepEqual(mod.parseComposioAccounts({ accounts: [{ id: "ca_9", name: "Notion", status: "ACTIVE" }] }), [
    { id: "ca_9", name: "Notion", status: "ACTIVE" },
  ]);
  assert.deepEqual(mod.parseComposioAccounts({}), []);
  assert.deepEqual(mod.parseComposioAccounts(null), []);
  assert.deepEqual(mod.parseComposioAccounts({ items: "nope" }), []);
});

test("a browse row keeps a short description and drops a key", () => {
  const accounts = mod.parseComposioAccounts({
    accounts: [
      { id: "gmail", name: "Gmail", status: "", description: "Send and read mail" },
      { id: "slack", name: "Slack", status: "ACTIVE", description: "token ck_super_secret_value" },
    ],
  });
  assert.equal(accounts[0].description, "Send and read mail");
  assert.equal(accounts[1].description, undefined);
  assert.equal(JSON.stringify(accounts).includes("ck_super_secret_value"), false);
  assert.equal(mod.composioSignInUrl("https://connect.composio.dev/link/ln_1"), "https://connect.composio.dev/link/ln_1");
  assert.equal(mod.composioSignInUrl("https://evil.example/link"), "");
  assert.equal(mod.composioSignInUrl("http://connect.composio.dev/link/x"), "");
  assert.equal(mod.composioSignInUrl("ck_super_secret_value"), "");
});
