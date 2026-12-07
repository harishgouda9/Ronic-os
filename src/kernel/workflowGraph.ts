import type { WfNode } from "../types";

export function workflowDependencies(nodes: readonly WfNode[], index: number): readonly string[] {
  return nodes[index].dependsOn ?? (index > 0 ? [nodes[index - 1].id] : []);
}

export function workflowOrder(nodes: readonly WfNode[]): WfNode[] {
  const pending = new Set(nodes.map((node) => node.id));
  if (nodes.length < 1 || nodes.length > 200 || pending.size !== nodes.length || nodes.some((node) => !node.id.trim())) {
    throw new Error("A workflow needs 1–200 steps with unique IDs.");
  }
  const dependencies = nodes.map((node, index) => {
    const inputs = workflowDependencies(nodes, index);
    if (new Set(inputs).size !== inputs.length) throw new Error(`Step '${node.id}' has a duplicate connection.`);
    const missing = inputs.find((input) => !pending.has(input));
    if (missing !== undefined) throw new Error(`Step '${node.id}' depends on missing step '${missing}'.`);
    return inputs;
  });

  const order: WfNode[] = [];
  while (pending.size > 0) {
    const next = nodes.find((node, index) => pending.has(node.id) && dependencies[index].every((input) => !pending.has(input)));
    if (!next) throw new Error("Workflow connections must not form a cycle.");
    pending.delete(next.id);
    order.push(next);
  }
  return order;
}
