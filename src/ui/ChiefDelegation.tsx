import { useCallback, useEffect, useMemo, useState } from "react";
import {
  Background,
  Controls,
  Handle,
  MarkerType,
  Panel,
  Position,
  ReactFlow,
  type Node,
  type OnConnect,
  type OnNodeDrag,
  type ReactFlowInstance,
} from "@xyflow/react";
import "@xyflow/react/dist/style.css";
import type { BotProfile, DelegationContract } from "../types";
import { assignManager, layoutTeam, viewReports, type TeamReports } from "../kernel/chiefDelegation";
import { useRonic } from "../store";
import { BotFace, botName, botPresence } from "./BotCoworkers";

type BotNodeData = {
  label: string;
  role: string;
  chief: boolean;
  seed: string;
  mark: string;
  color: string;
  presence: "" | "work" | "wait";
  job: string;
};

function BotNode({ data, selected }: { data: BotNodeData; selected?: boolean }) {
  return (
    <div className={`team-node${selected ? " on" : ""}`}>
      <Handle type="target" position={Position.Top} />
      <BotFace seed={data.seed} mark={data.mark} state={data.presence} color={data.color} size={28} />
      <span className="who">
        <strong>{data.label}{data.chief ? " · Chief" : ""}</strong>
        <span className="muted">{data.role}</span>
        {data.job ? <span className="team-goal">{data.job}</span> : null}
      </span>
      <Handle type="source" position={Position.Bottom} />
    </div>
  );
}

const nodeTypes = { bot: BotNode };

function botLabel(id: string, profiles: { id: string; handle: string; displayName: string }[]) {
  const bot = profiles.find((item) => item.id === id);
  if (!bot) return id || "Unknown bot";
  return bot.handle || bot.displayName || bot.id;
}

function providerLabel(id: string, providers: { id: string; name: string }[]) {
  return providers.find((item) => item.id === id)?.name || id || "unassigned";
}

function presenceWord(bot: BotProfile) {
  const presence = botPresence(bot);
  if (presence === "work") return "Working";
  if (presence === "wait") return "Paused";
  return "Idle";
}

export function TeamScreen() {
  const snap = useRonic((s) => s.snap)!;
  const run = useRonic((s) => s.run);
  const go = useRonic((s) => s.go);
  const busy = useRonic((s) => s.busy);
  const contracts = snap.delegationContracts ?? [];
  const reports = snap.delegationReports ?? [];
  const [chiefId, setChiefId] = useState(snap.chiefBotId || "");
  useEffect(() => { setChiefId(snap.chiefBotId || ""); }, [snap.chiefBotId]);
  const chiefFirst = [...snap.profiles].sort((a, b) => Number(b.id === snap.chiefBotId) - Number(a.id === snap.chiefBotId));
  const [scope, setScope] = useState("");
  const [objective, setObjective] = useState("");
  const [selectedId, setSelectedId] = useState("");
  const [flow, setFlow] = useState<ReactFlowInstance<Node<BotNodeData>> | null>(null);
  const [note, setNote] = useState("");
  const [clarifications, setClarifications] = useState<Record<string, string>>({});
  const [attestNotes, setAttestNotes] = useState<Record<string, string>>({});

  const selectedGroup = snap.botGroups.find((group) => group.id === scope);
  const issuerId = selectedGroup ? selectedGroup.leadBotId : snap.chiefBotId || "";
  const candidates = snap.profiles.filter((bot) => selectedGroup ? selectedGroup.memberBotIds.includes(bot.id) : bot.id !== issuerId);
  const assigneeId = candidates.some((bot) => bot.id === selectedId) ? selectedId : "";
  const blocked = !snap.profiles.some((bot) => bot.id === issuerId)
    ? selectedGroup ? "Choose a group with a lead bot." : "Appoint a chief to delegate across the workspace."
    : candidates.length === 0 ? "Add a bot to this scope before delegating." : "";
  const canDelegate = !blocked && objective.trim().length > 0;
  const openCount = contracts.filter((contract) => contract.status === "in_progress" || contract.status === "friction_challenged").length;
  const chief = snap.profiles.find((bot) => bot.id === (snap.chiefBotId || ""));

  const botIds = snap.profiles.map((bot) => bot.id);
  const chart = useMemo(
    () => viewReports(snap.teamReports, snap.botGroups, botIds),
    [snap.teamReports, snap.botGroups, botIds.join("|")],
  );
  const placed = useMemo(() => layoutTeam(botIds, chart, snap.chiefBotId || ""), [botIds.join("|"), chart, snap.chiefBotId]);
  const flowNodes = useMemo<Node<BotNodeData>[]>(() => snap.profiles.map((bot) => ({
    id: bot.id,
    type: "bot",
    position: placed[bot.id] || { x: 0, y: 0 },
    deletable: false,
    selected: bot.id === selectedId,
    data: {
      label: bot.handle || botName(bot),
      role: `${bot.role || "Coworker"} · ${presenceWord(bot)}`,
      chief: bot.id === (snap.chiefBotId || ""),
      seed: bot.id,
      mark: bot.avatar,
      color: bot.avatarColor,
      presence: botPresence(bot),
      job: lineFor(jobFor(bot.id)),
    },
  })), [snap.profiles, placed, selectedId, snap.chiefBotId, contracts]);
  const flowEdges = useMemo(() => Object.entries(chart).map(([bot, manager]) => ({
    id: `${manager}->${bot}`,
    source: manager,
    target: bot,
    markerEnd: { type: MarkerType.ArrowClosed, width: 16, height: 16 },
  })), [chart]);
  const flowKey = `${botIds.join("|")}|${JSON.stringify(chart)}|${snap.chiefBotId || ""}`;
  useEffect(() => {
    const latest = new Map(flowNodes.map((node) => [node.id, node]));
    flow?.setNodes((nodes) => nodes.map((node) => {
      const fresh = latest.get(node.id);
      return fresh ? { ...node, data: fresh.data, selected: fresh.selected } : node;
    }));
  }, [flow, flowNodes]);

  function jobFor(id: string) {
    return contracts.find((contract) => contract.assigneeBotId === id && (contract.status === "in_progress" || contract.status === "friction_challenged"));
  }

  function lineFor(job?: DelegationContract) {
    if (!job) return "";
    return job.status === "friction_challenged" ? job.frictionReason || job.subGoal : job.subGoal;
  }

  async function commit(next: TeamReports) {
    if (useRonic.getState().busy) return;
    const res = await run("set_team_reports", { reports: next });
    setNote(res?.toast || useRonic.getState().toast || "Could not update the team.");
    if (res?.toast !== "Team updated.") flow?.setEdges(flowEdges);
  }

  function baseChart(): TeamReports {
    return { ...chart };
  }

  function setManager(botId: string, managerId: string) {
    if ((chart[botId] || "") === managerId) return;
    const placedReport = assignManager(baseChart(), botId, managerId);
    if (!placedReport.ok) {
      setNote(placedReport.error);
      return;
    }
    void commit(placedReport.reports);
  }

  const onConnect: OnConnect = (connection) => {
    if (connection.source && connection.target) setManager(connection.target, connection.source);
  };

  const onNodeDragStop: OnNodeDrag<Node<BotNodeData>> = (_event, node) => {
    const hit = flow?.getIntersectingNodes(node)[0];
    if (hit) setManager(node.id, hit.id);
  };

  function pick(id: string) {
    setSelectedId(id);
  }
  const onSelectionChange = useCallback(({ nodes }: { nodes: Node<BotNodeData>[] }) => {
    if (nodes.length === 1) setSelectedId(nodes[0].id);
  }, []);

  async function saveChief() {
    const res = await run("appoint_chief_officer", { botId: chiefId });
    setNote(res?.toast || useRonic.getState().toast || "Could not save the chief officer.");
  }

  async function delegate() {
    const res = await run("dispatch_delegation", {
      issuerBotId: issuerId,
      groupId: selectedGroup?.id ?? "",
      objective: objective.trim(),
      assigneeBotId: assigneeId,
    });
    setNote(res?.toast || useRonic.getState().toast || "Could not delegate.");
    if (Array.isArray((res?.payload as { contractIds?: unknown } | undefined)?.contractIds)) setObjective("");
  }

  async function openChat() {
    if (!selectedId) return;
    await run("switch_profile", { profileId: selectedId });
    go("chat");
  }

  async function viewProfile() {
    if (!selectedId) return;
    await run("switch_profile", { profileId: selectedId });
    go("profiles", "team");
  }

  function detach() {
    if (!selectedId || !chart[selectedId]) return;
    setManager(selectedId, "");
  }

  function releaseReports() {
    if (!selectedId) return;
    const next = baseChart();
    let changed = false;
    for (const [bot, manager] of Object.entries(next)) {
      if (manager === selectedId) {
        delete next[bot];
        changed = true;
      }
    }
    if (!changed) return;
    void commit(next);
  }

  async function makeChief() {
    if (!selectedId || selectedId === (snap.chiefBotId || "")) return;
    const res = await run("appoint_chief_officer", { botId: selectedId });
    setNote(res?.toast || useRonic.getState().toast || "Could not save the chief officer.");
    if (res) setChiefId(selectedId);
  }

  async function resolve(contract: DelegationContract) {
    const clarification = (clarifications[contract.id] || "").trim();
    const res = await run("resolve_delegation_friction", { contractId: contract.id, note: clarification });
    setNote(res?.toast || useRonic.getState().toast || "Could not save that clarification.");
  }

  async function attest(contract: DelegationContract) {
    const attestation = (attestNotes[contract.id] || "").trim();
    const res = await run("attest_delegation_contract", { contractId: contract.id, note: attestation });
    setNote(res?.toast || useRonic.getState().toast || "Could not attest that contract.");
  }

  const assignLabel = assigneeId ? `Assign to ${botLabel(assigneeId, snap.profiles)}` : selectedGroup ? "Assign inside the group" : "Split across the team";
  const selectedBot = snap.profiles.find((bot) => bot.id === selectedId);
  const managerId = selectedId ? chart[selectedId] || "" : "";
  const directReports = Object.entries(chart).filter(([, manager]) => manager === selectedId).map(([bot]) => bot);

  return (
    <div className="screen team-screen">
      <div className="pane-h">Team</div>
      {snap.profiles.length === 0 ? null : (
        <div className="team-canvas">
          <ReactFlow
            key={flowKey}
            defaultNodes={flowNodes}
            defaultEdges={flowEdges}
            nodeTypes={nodeTypes}
            onInit={setFlow}
            onNodeClick={(_event, node) => pick(node.id)}
            onSelectionChange={onSelectionChange}
            onPaneClick={() => setSelectedId("")}
            onConnect={onConnect}
            onNodeDragStop={onNodeDragStop}
            onEdgesDelete={(deleted) => {
              const next = baseChart();
              for (const edge of deleted) delete next[edge.target];
              void commit(next);
            }}
            fitView
            fitViewOptions={{ padding: 0.2 }}
            nodesDraggable={!busy}
            nodesConnectable={!busy}
            deleteKeyCode={busy ? null : ["Backspace", "Delete"]}
          >
            <Background />
            <Controls />
            <Panel position="top-left">Drag a bot onto the person they report to, or drag the lower dot to draw the line.</Panel>
            <Panel position="bottom-center">
              {selectedBot ? (
                <div className="team-actions">
                  <strong>{botLabel(selectedBot.id, snap.profiles)}</strong>
                  <span className="muted">{managerId ? `reports to ${botLabel(managerId, snap.profiles)}` : "no manager"}{directReports.length ? ` · ${directReports.length} under them` : ""}</span>
                  <button type="button" className="btn small" disabled={busy} title="Open this bot's profile" onClick={() => void viewProfile()}>View profile</button>
                  <button type="button" className="btn small ghost" disabled={busy} title="Open this bot's chat" onClick={() => void openChat()}>Open chat</button>
                  <button type="button" className="btn small ghost" disabled={busy || !managerId} title="Remove this bot's manager. People under them stay put." onClick={detach}>Detach</button>
                  <button type="button" className="btn small ghost" disabled={busy || directReports.length === 0} title="The people under this bot no longer report to them" onClick={releaseReports}>Release reports</button>
                  <button type="button" className="btn small ghost" disabled={busy || selectedBot.id === (snap.chiefBotId || "")} title="Appoint this bot as chief officer" onClick={() => void makeChief()}>Make chief</button>
                  <label>
                    <span>Manager </span>
                    <select className="select" value={managerId} disabled={busy} onChange={(event) => setManager(selectedBot.id, event.target.value)}>
                      <option value="">No manager</option>
                      {snap.profiles.filter((bot) => bot.id !== selectedBot.id).map((bot) => (
                        <option key={bot.id} value={bot.id}>{botLabel(bot.id, snap.profiles)}</option>
                      ))}
                    </select>
                  </label>
                </div>
              ) : (
                <div className="team-actions"><span className="muted">Select a bot to view their profile, open chat, detach them, or make them chief.</span></div>
              )}
            </Panel>
          </ReactFlow>
        </div>
      )}
      <div className="pane-b team-body">
        <p className="muted">{snap.profiles.length} bots · {chief ? `${botLabel(chief.id, snap.profiles)} is chief` : "No chief yet"} · {openCount} open</p>
        {snap.profiles.length === 0 ? <p className="muted">Add a bot from Bots & groups.</p> : null}
        <label className="field">
          <span>Chief officer</span>
          <select className="select" value={chiefId} onChange={(event) => setChiefId(event.target.value)}>
            <option value="">No chief</option>
            {chiefFirst.map((bot) => (
              <option key={bot.id} value={bot.id}>{botLabel(bot.id, snap.profiles)}{bot.id === snap.chiefBotId ? " · Chief" : ""}</option>
            ))}
          </select>
        </label>
        <button type="button" className="btn" disabled={busy || chiefId === (snap.chiefBotId || "")} onClick={() => void saveChief()}>
          {chiefId ? "Save chief" : "Clear chief"}
        </button>

        <label className="field">
          <span>Delegation scope</span>
          <select className="select" value={selectedGroup?.id ?? ""} onChange={(event) => setScope(event.target.value)}>
            <option value="">Workspace — the chief</option>
            {snap.botGroups.map((group) => (
              <option key={group.id} value={group.id}>{group.title || group.groupHandle} — {botLabel(group.leadBotId, snap.profiles)}</option>
            ))}
          </select>
        </label>
        <label className="field">
          <span>Assignee</span>
          <select className="select" value={assigneeId} onChange={(event) => pick(event.target.value)}>
            <option value="">Choose automatically</option>
            {candidates.map((bot) => <option key={bot.id} value={bot.id}>{botLabel(bot.id, snap.profiles)}</option>)}
          </select>
        </label>
        <label className="field">
          <span>Objective</span>
          <textarea className="area" rows={3} value={objective} placeholder="What should be finished" onChange={(event) => setObjective(event.target.value)} />
        </label>
        <div className="row">
          <button type="button" className="btn" disabled={busy || !canDelegate} onClick={() => void delegate()}>{assignLabel}</button>
        </div>
        {blocked ? <p className="muted">{blocked}</p> : null}
        {snap.kernel === "browser" ? <p className="muted">Open the desktop app to run assignments.</p> : null}
        {note ? <p className="muted" role="status">{note}</p> : null}

        {contracts.length === 0 ? <p className="muted">No contracts yet.</p> : null}
        {contracts.map((contract) => {
          const related = reports.filter((report) => report.contractId === contract.id).slice(0, 2);
          const chat = snap.threads.find((thread) => thread.id === `assignment_${contract.id}`);
          const running = chat?.status === "queued" || chat?.status === "running";
          const status = contract.status !== "in_progress" ? contract.status.replaceAll("_", " ")
            : !snap.profiles.some((bot) => bot.id === contract.assigneeBotId) ? "assignee removed"
            : chat?.status === "queued" ? "queued" : chat?.status === "running" ? "running"
            : chat?.status === "error" ? "blocked" : chat?.status === "completed" ? "ready for review" : "in progress";
          return (
            <section key={contract.id} className="stack team-contract">
              <strong>{contract.subGoal}</strong>
              <span className="mono">{botLabel(contract.issuerBotId, snap.profiles)} → {botLabel(contract.assigneeBotId, snap.profiles)}</span>
              <span className="muted">{contract.scopeLabel} · {status} · {contract.costTier} via {providerLabel(contract.routedEndpoint, snap.providers)} · complexity {contract.complexityScore}</span>
              <span className="muted">{contract.verifierRule}</span>
              {contract.frictionReason ? <p className="muted" role="status">{contract.frictionReason}</p> : null}
              {related.map((report) => <p key={report.id} className="muted">{report.reportType.replaceAll("_", " ")}: {report.summary}</p>)}
              {contract.status === "friction_challenged" ? (
                <div className="stack">
                  <input className="input" aria-label="Clarification" value={clarifications[contract.id] || ""} placeholder="Name the one action to take" onChange={(event) => setClarifications((prev) => ({ ...prev, [contract.id]: event.target.value }))} />
                  <button type="button" className="btn small" disabled={busy || [...(clarifications[contract.id] || "").trim()].length < 8} onClick={() => void resolve(contract)}>Save clarification</button>
                </div>
              ) : null}
              {chat && chat.status !== "queued" ? <button type="button" className="btn small" disabled={busy} onClick={async () => {
                if (await run("select_thread", { threadId: chat.id })) go("chat");
              }}>Open assignment</button> : null}
              {contract.status === "in_progress" && !running ? (
                <div className="stack">
                  <input className="input" aria-label="Attestation" value={attestNotes[contract.id] || ""} placeholder="What you checked before marking this done" onChange={(event) => setAttestNotes((prev) => ({ ...prev, [contract.id]: event.target.value }))} />
                  <button type="button" className="btn small" disabled={busy || [...(attestNotes[contract.id] || "").trim()].length < 8} onClick={() => void attest(contract)}>Attest done</button>
                </div>
              ) : null}
            </section>
          );
        })}
      </div>
    </div>
  );
}
