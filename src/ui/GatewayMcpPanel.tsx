import { useCallback, useEffect, useState, type FormEvent } from "react";
import { Copy, Globe2, KeyRound, Loader2, Plus, RefreshCw, ShieldCheck, Trash2 } from "lucide-react";
import { isTauri } from "../api";
import {
  hasGatewaySession,
  listGatewayServers,
  registerGatewayServer,
  removeGatewayServer,
  type GatewayAuth,
  type GatewayRegistration,
  type GatewayServer,
} from "../kernel/mcpGateway";
import { subscribeCloud } from "../services/cloud";
import { useRonic } from "../store";

function messageOf(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

export function GatewayMcpPanel() {
  const run = useRonic((s) => s.run);
  const snap = useRonic((s) => s.snap);
  const [signedIn, setSignedIn] = useState(hasGatewaySession);
  const [servers, setServers] = useState<GatewayServer[]>([]);
  const [loading, setLoading] = useState(false);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [last, setLast] = useState<GatewayRegistration | null>(null);
  const [name, setName] = useState("");
  const [url, setUrl] = useState("");
  const [authKind, setAuthKind] = useState<GatewayAuth["kind"]>("bearer");
  const [headerName, setHeaderName] = useState("x-api-key");
  const [secret, setSecret] = useState("");

  useEffect(() => {
    const unsubscribe = subscribeCloud(() => setSignedIn(hasGatewaySession()));
    return () => {
      unsubscribe();
    };
  }, []);

  const refresh = useCallback(async () => {
    if (!hasGatewaySession()) {
      setServers([]);
      return;
    }
    setLoading(true);
    setError("");
    try {
      setServers(await listGatewayServers());
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setLoading(false);
    }
  }, []);

  useEffect(() => {
    if (signedIn) void refresh();
  }, [signedIn, refresh]);

  const handleAdd = async (event: FormEvent) => {
    event.preventDefault();
    setError("");
    setNotice("");
    setLast(null);
    const endpoint = url.trim();
    if (!/^https:\/\//i.test(endpoint)) {
      setError("Enter a public https:// MCP endpoint.");
      return;
    }
    const credential = secret.trim();
    if (authKind !== "none" && !credential) {
      setError("Paste the credential the upstream server accepts.");
      return;
    }
    setBusy(true);
    try {
      const auth: GatewayAuth =
        authKind === "none"
          ? { kind: "none" }
          : authKind === "bearer"
            ? { kind: "bearer", token: credential }
            : { kind: "header", header: headerName.trim() || "x-api-key", token: credential };
      const registered = await registerGatewayServer({ name: name.trim(), url: endpoint, auth });
      setLast(registered);
      setUrl("");
      setName("");
      setSecret("");
      if (isTauri()) {
        const saved = await run("connect_mcp_server", {
          name: registered.name,
          transport: "sse",
          url: registered.url,
          secret: registered.token,
        });
        if (!saved) {
          await removeGatewayServer(registered.id).catch(() => {});
          throw new Error("The desktop could not save the server, so the gateway entry was removed.");
        }
        const local = useRonic.getState().snap?.mcpServers.find(
          (item) => item.url === registered.url || item.url.endsWith(`/gw/${registered.slug}`),
        );
        if (local && registered.tools.length > 0) {
          await run("save_mcp", {
            draft: {
              id: local.id,
              name: local.name,
              transport: "sse",
              command: "",
              args: [],
              url: local.url,
              tools: registered.tools,
            },
          });
        }
        setNotice(`${registered.name} is connected through the gateway with ${registered.tools.length} tool(s).`);
      } else {
        setNotice(`${registered.name} is registered. Copy the URL and token into your MCP client.`);
      }
      await refresh();
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setBusy(false);
    }
  };

  const handleRemove = async (server: GatewayServer) => {
    setError("");
    setNotice("");
    setBusy(true);
    try {
      if (isTauri()) {
        const local = snap?.mcpServers.find((item) => item.url === server.url || item.url.endsWith(`/gw/${server.slug}`));
        if (local) {
          const removed = await run("remove_mcp", { id: local.id });
          if (!removed) throw new Error("The gateway entry was kept because the local server could not be removed.");
        }
      }
      await removeGatewayServer(server.id);
      if (last?.id === server.id) setLast(null);
      setNotice(`${server.name} was removed from the gateway.`);
      await refresh();
    } catch (err) {
      setError(messageOf(err));
    } finally {
      setBusy(false);
    }
  };

  const copy = async (value: string) => {
    try {
      await navigator.clipboard.writeText(value);
      setNotice("Copied.");
    } catch {
      setError("The clipboard was not available.");
    }
  };

  return (
    <section className="bg-white border border-[#E5E5E5] rounded-[10px] p-5 space-y-4 shadow-sm">
      <div className="flex items-start justify-between gap-3">
        <div className="flex items-start gap-2.5">
          <div className="mt-0.5 p-2 rounded-lg bg-indigo-50 border border-indigo-200 text-indigo-600">
            <Globe2 size={15} />
          </div>
          <div>
            <h3 className="text-xs font-bold text-slate-900">Ronic MCP Gateway</h3>
            <p className="text-[11px] text-slate-500 leading-relaxed">
              Add any public MCP server by URL. The gateway keeps the upstream credential and gives this desktop a private URL and token.
            </p>
          </div>
        </div>
        <button
          type="button"
          disabled={loading || !signedIn}
          onClick={() => void refresh()}
          className="p-1.5 text-slate-400 hover:text-slate-700 rounded transition disabled:opacity-40"
          title="Refresh gateway servers"
        >
          {loading ? <Loader2 size={13} className="animate-spin" /> : <RefreshCw size={13} />}
        </button>
      </div>

      {!signedIn ? (
        <p className="text-xs text-slate-600 bg-slate-50 border border-slate-200 rounded-lg px-3 py-2">
          Sign in to your Ronic account in Settings to use the gateway.
        </p>
      ) : (
        <>
          <form onSubmit={(event) => void handleAdd(event)} className="space-y-3">
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <div className="space-y-1">
                <label className="text-[11px] font-semibold text-slate-600">Server URL</label>
                <input
                  type="url"
                  value={url}
                  onChange={(event) => setUrl(event.target.value)}
                  placeholder="https://mcp.example.com/mcp"
                  className="w-full px-3 py-2 text-xs bg-white border border-[#E5E5E5] rounded-[6px] outline-none focus:border-slate-400 font-mono"
                />
              </div>
              <div className="space-y-1">
                <label className="text-[11px] font-semibold text-slate-600">Display name (optional)</label>
                <input
                  type="text"
                  value={name}
                  onChange={(event) => setName(event.target.value)}
                  placeholder="Acme CRM"
                  className="w-full px-3 py-2 text-xs bg-white border border-[#E5E5E5] rounded-[6px] outline-none focus:border-slate-400"
                />
              </div>
            </div>
            <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
              <div className="space-y-1">
                <label className="text-[11px] font-semibold text-slate-600">Upstream auth</label>
                <select
                  value={authKind}
                  onChange={(event) => setAuthKind(event.target.value as GatewayAuth["kind"])}
                  className="w-full px-3 py-2 text-xs bg-white border border-[#E5E5E5] rounded-[6px] outline-none focus:border-slate-400"
                >
                  <option value="none">No auth (public server)</option>
                  <option value="bearer">Bearer token</option>
                  <option value="header">Custom API key header</option>
                </select>
              </div>
              {authKind === "header" ? (
                <div className="space-y-1">
                  <label className="text-[11px] font-semibold text-slate-600">Header name</label>
                  <input
                    type="text"
                    value={headerName}
                    onChange={(event) => setHeaderName(event.target.value)}
                    placeholder="x-api-key"
                    className="w-full px-3 py-2 text-xs bg-white border border-[#E5E5E5] rounded-[6px] outline-none focus:border-slate-400 font-mono"
                  />
                </div>
              ) : null}
              {authKind !== "none" ? (
                <div className="space-y-1 sm:col-span-2">
                  <label className="text-[11px] font-semibold text-slate-600">Upstream credential</label>
                  <input
                    type="password"
                    value={secret}
                    onChange={(event) => setSecret(event.target.value)}
                    placeholder="Stored sealed on the gateway, never sent to the model"
                    className="w-full px-3 py-2 text-xs bg-white border border-[#E5E5E5] rounded-[6px] outline-none focus:border-slate-400 font-mono"
                  />
                </div>
              ) : null}
            </div>
            <button
              type="submit"
              disabled={busy}
              className="px-4 py-2 text-xs font-semibold bg-zinc-800 hover:bg-zinc-700 text-white rounded-[6px] transition flex items-center gap-1.5 disabled:opacity-50"
            >
              {busy ? <Loader2 size={13} className="animate-spin" /> : <Plus size={13} />}
              <span>{busy ? "Checking the server..." : isTauri() ? "Add & Connect" : "Add to gateway"}</span>
            </button>
          </form>

          {error ? (
            <p className="text-xs text-rose-700 bg-rose-50 border border-rose-200 rounded-lg px-3 py-2">{error}</p>
          ) : null}
          {notice ? (
            <p className="text-xs text-emerald-700 bg-emerald-50 border border-emerald-200 rounded-lg px-3 py-2 flex items-center gap-1.5">
              <ShieldCheck size={12} />
              {notice}
            </p>
          ) : null}

          {last ? (
            <div className="rounded-lg border border-indigo-200 bg-indigo-50/60 p-3 space-y-2">
              <div className="flex items-center justify-between gap-2">
                <span className="text-[11px] font-semibold text-indigo-900">Gateway endpoint</span>
                <button type="button" onClick={() => void copy(last.url)} className="text-indigo-600 hover:text-indigo-800" title="Copy endpoint">
                  <Copy size={12} />
                </button>
              </div>
              <code className="block text-[11px] font-mono text-slate-700 break-all">{last.url}</code>
              <div className="flex items-center justify-between gap-2">
                <span className="text-[11px] font-semibold text-indigo-900 flex items-center gap-1">
                  <KeyRound size={11} /> Token (shown once)
                </span>
                <button type="button" onClick={() => void copy(last.token)} className="text-indigo-600 hover:text-indigo-800" title="Copy token">
                  <Copy size={12} />
                </button>
              </div>
              <code className="block text-[11px] font-mono text-slate-700 break-all">{last.token}</code>
              {last.tools.length ? (
                <p className="text-[11px] text-slate-600">Tools: {last.tools.slice(0, 6).map((tool) => tool.name).join(", ")}{last.tools.length > 6 ? " and more" : ""}</p>
              ) : null}
            </div>
          ) : null}

          <div className="space-y-2">
            {servers.length === 0 ? (
              <p className="text-[11px] text-slate-500">{loading ? "Loading gateway servers..." : "No servers registered on this account yet."}</p>
            ) : (
              servers.map((server) => (
                <div key={server.id} className="flex items-center justify-between gap-3 rounded-lg border border-slate-200 px-3 py-2">
                  <div className="min-w-0">
                    <div className="text-xs font-semibold text-slate-800">{server.name}</div>
                    <div className="text-[11px] text-slate-500 font-mono truncate">{server.url}</div>
                    <div className="text-[10px] text-slate-400">{server.tools.length} tool(s) · upstream {server.upstream}</div>
                  </div>
                  <button
                    type="button"
                    disabled={busy}
                    onClick={() => void handleRemove(server)}
                    className="p-1.5 text-slate-400 hover:text-rose-600 rounded transition disabled:opacity-40"
                    title="Remove from gateway"
                  >
                    <Trash2 size={13} />
                  </button>
                </div>
              ))
            )}
          </div>
        </>
      )}
    </section>
  );
}
