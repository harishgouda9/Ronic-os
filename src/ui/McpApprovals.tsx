import { useEffect, useState } from "react";
import { invokeRaw, isTauri } from "../api";

type Request = { ticket: string; host: string; redirect: string };

export function McpApprovals({ onMessage }: { onMessage: (message: string) => void }) {
  const [requests, setRequests] = useState<Request[]>([]);
  const [busy, setBusy] = useState("");
  useEffect(() => {
    if (!isTauri()) return;
    let active = true;
    let timer: ReturnType<typeof setTimeout>;
    async function poll() {
      try {
        const next = await invokeRaw<Request[]>("mesh_oauth_pending");
        if (active) setRequests(next);
      } catch (error) {
        if (active) {
          setRequests([]);
          onMessage(String(error));
        }
      } finally {
        if (active) timer = setTimeout(poll, 2000);
      }
    }
    void poll();
    return () => { active = false; clearTimeout(timer); };
  }, [onMessage]);

  async function review(request: Request, approve: boolean) {
    setBusy(request.ticket);
    try {
      await invokeRaw(approve ? "mesh_approve_connector" : "mesh_dismiss_connector", { ticket: request.ticket });
      onMessage(`${approve ? "Approved" : "Declined"} the request for ${request.host}.`);
      setRequests((items) => items.filter((item) => item.ticket !== request.ticket));
    } catch (error) {
      onMessage(String(error));
    } finally {
      setBusy("");
    }
  }

  return requests.map((request) => (
    <div key={request.ticket} className="flex flex-wrap items-center gap-2" title={request.redirect}>
      <span>Match <strong>{request.ticket.slice(0, 8)}</strong> in your browser to allow {request.host} to use workspace tools.</span>
      <button type="button" className="btn small" disabled={!!busy} onClick={() => void review(request, true)}>Approve</button>
      <button type="button" className="btn ghost small" disabled={!!busy} onClick={() => void review(request, false)}>Decline</button>
    </div>
  ));
}
