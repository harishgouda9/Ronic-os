import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createRequire } from "node:module";
import test from "node:test";
import { runInNewContext } from "node:vm";
import ts from "typescript";

const source = readFileSync(new URL("../src/store.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.CommonJS } });
const require = createRequire(import.meta.url);
const flush = () => new Promise((resolve) => setImmediate(resolve));
const snapshot = (threadId) => ({ activeThreadId: threadId, vaultUnlocked: true, onboardingComplete: true, steps: [] });

function loadStore(call) {
  const timers = [];
  const exports = {};
  runInNewContext(outputText, {
    exports,
    require(name) {
      if (name === "./api") return { call, isTauri: () => true };
      if (name === "./types") return { RAIL: [] };
      return require(name);
    },
    sessionStorage: { getItem: () => null },
    setTimeout: (fn) => timers.push(fn),
  });
  return { ...exports, timers };
}

test("an in-flight poll neither stacks nor overwrites a completed chat snapshot", async () => {
  const pending = Promise.withResolvers();
  const fresh = snapshot("complete");
  const { useRonic, startSnapshotPolling, timers } = loadStore((cmd) => {
    if (cmd === "snapshot_poll") return pending.promise;
    assert.equal(cmd, "send_message");
    return { snapshot: fresh };
  });
  useRonic.setState({ snap: snapshot("active"), loading: false });
  startSnapshotPolling();
  void timers.shift()();
  const queuedPolls = timers.length;
  await useRonic.getState().run("send_message");
  pending.resolve({ snapshot: snapshot("stale") });
  await flush();
  assert.equal(useRonic.getState().snap, fresh);
  assert.equal(queuedPolls, 0);
  assert.equal(timers.length, 1);
});

test("a startup scan reloads a changed snapshot without stopping a reply", async () => {
  const pending = Promise.withResolvers();
  const commands = [];
  const { useRonic } = loadStore((cmd) => {
    commands.push(cmd);
    if (cmd === "scan_environment") return pending.promise;
    return { snapshot: snapshot("current") };
  });
  await useRonic.getState().boot();
  useRonic.setState({ snap: snapshot("new reply") });
  pending.resolve({ snapshot: snapshot("from scan") });
  await flush();
  assert.deepEqual(commands, ["bootstrap", "scan_environment", "snapshot_poll"]);
});
