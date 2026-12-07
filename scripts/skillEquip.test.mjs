import assert from "node:assert/strict";
import test from "node:test";
import { inIndex, skillEquipChange } from "../src/kernel/skillIndex.ts";

function skill(over = {}) {
  return {
    id: "sk-1",
    slug: "audit",
    origin: "profile",
    ownerProfileId: "bot_a",
    pluginId: "",
    title: "Audit",
    description: "Audit",
    slashCommand: "/audit",
    requiresTools: [],
    platforms: [],
    body: "",
    files: [],
    enables: [],
    hiddenReason: "",
    indexLine: "",
    version: "1.0.0",
    updatedAt: 0,
    ...over,
  };
}

function plugin(over = {}) {
  return {
    id: "plug-1",
    slug: "pack",
    name: "Pack",
    version: "1.0.0",
    source: "folder",
    sourcePath: "",
    trust: "trusted",
    hasAgent: true,
    hasDesktop: false,
    tools: [],
    hooks: [],
    bundledSkills: ["audit"],
    desktop: [],
    agentEnables: [{ profileId: "bot_a", enabled: true }],
    desktopEnabled: false,
    ...over,
  };
}

test("a catalog skill with no row is equipped, and a profile skill is not", () => {
  assert.equal(inIndex(skill({ origin: "catalog", enables: [] }), [], "bot_a"), true);
  assert.equal(inIndex(skill(), [], "bot_a"), false);
  assert.equal(inIndex(skill({ enables: [{ profileId: "bot_a", enabled: true }] }), [], "bot_a"), true);
});

test("a bundled skill stays off until its plugin is on, and equipping it turns the plugin on", () => {
  const bundled = skill({
    origin: "plugin",
    pluginId: "plug-1",
    enables: [{ profileId: "bot_a", enabled: true }],
  });
  const off = plugin({ agentEnables: [{ profileId: "bot_a", enabled: false }] });
  assert.equal(inIndex(bundled, [off], "bot_a"), false);
  assert.deepEqual(skillEquipChange(bundled, [off], "bot_a", true), {
    steps: [{ command: "toggle_plugin_agent", id: "plug-1", profileId: "bot_a", enabled: true }],
  });
  assert.equal(inIndex(bundled, [plugin()], "bot_a"), true);
});

test("equipping a skill is refused when it is hidden or its plugin is untrusted", () => {
  assert.deepEqual(skillEquipChange(skill({ hiddenReason: "Missing tool shell" }), [], "bot_a", true), {
    reason: "Missing tool shell",
  });
  const bundled = skill({ origin: "plugin", pluginId: "plug-1", enables: [] });
  assert.deepEqual(skillEquipChange(bundled, [plugin({ trust: "untrusted", agentEnables: [] })], "bot_a", true), {
    reason: "Trust Pack before equipping this skill.",
  });
});

test("turning a skill off only clears that skill", () => {
  const bundled = skill({
    origin: "plugin",
    pluginId: "plug-1",
    enables: [{ profileId: "bot_a", enabled: true }],
  });
  assert.deepEqual(skillEquipChange(bundled, [plugin()], "bot_a", false), {
    steps: [{ command: "toggle_skill", id: "sk-1", profileId: "bot_a", enabled: false }],
  });
});
