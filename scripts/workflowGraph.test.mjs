import assert from "node:assert/strict";
import { test } from "node:test";
import { workflowDependencies, workflowOrder } from "../src/kernel/workflowGraph.ts";

test("legacy workflows follow their saved list and explicit roots can change the order", () => {
  const nodes = [{ id: "join" }, { id: "second" }, { id: "first" }];
  assert.deepEqual(workflowDependencies(nodes, 1), ["join"]);
  assert.deepEqual(workflowOrder(nodes).map((node) => node.id), ["join", "second", "first"]);
  nodes[0].dependsOn = ["first", "second"];
  nodes[1].dependsOn = [];
  nodes[2].dependsOn = [];
  assert.deepEqual(workflowOrder(nodes).map((node) => node.id), ["second", "first", "join"]);
});

test("a cycle, a duplicate edge, and a missing dependency are rejected", () => {
  const nodes = [{ id: "first", dependsOn: ["second"] }, { id: "second", dependsOn: ["first"] }];
  assert.throws(() => workflowOrder(nodes), /cycle/);
  nodes[0].dependsOn = ["second", "second"];
  assert.throws(() => workflowOrder(nodes), /duplicate/);
  nodes[0].dependsOn = ["missing"];
  assert.throws(() => workflowOrder(nodes), /missing step/);
});
