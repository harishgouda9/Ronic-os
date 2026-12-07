// Ghost runner orchestration surface (blueprint §6.3).
//
// GET  — list this user's cloud runners (Supabase rows).
// POST — queue a runner. The Firecracker/Hetzner worker cluster is a separate
//        deployment; until GHOST_CLUSTER_URL is configured this answers 501
//        honestly instead of queueing work nothing will execute.

import { bad, json } from "../_lib/http.js";
import { rpc, serviceConfigured, userIdFromToken } from "../_lib/supabase.js";

export function GET(request: Request): Promise<Response> {
  return handle(request);
}

export function POST(request: Request): Promise<Response> {
  return handle(request);
}

async function handle(request: Request): Promise<Response> {
  if (!serviceConfigured()) return bad("supabase service role not configured", 503);

  const token = (request.headers.get("authorization") ?? "").replace(/^Bearer\s+/i, "").trim();
  const userId = token ? await userIdFromToken(token) : null;
  if (!userId) return bad("sign in first", 401);

  if (request.method === "GET") {
    const url = `${process.env.SUPABASE_URL ?? process.env.VITE_SUPABASE_URL}/rest/v1/ghost_runners?user_id=eq.${userId}&select=*`;
    const res = await fetch(url, {
      headers: {
        apikey: process.env.SUPABASE_SERVICE_ROLE_KEY ?? "",
        authorization: `Bearer ${process.env.SUPABASE_SERVICE_ROLE_KEY ?? ""}`,
        accept: "application/json",
      },
    });
    const rows = res.ok ? await res.json() : [];
    return json(200, { runners: rows });
  }

  if (request.method === "POST") {
    const cluster = process.env.GHOST_CLUSTER_URL ?? "";
    if (!cluster) {
      return json(501, {
        error: "GHOST_CLUSTER_NOT_CONFIGURED",
        message: "The 24/7 cloud runner cluster is not deployed yet. Billing tables and this API are ready; the Firecracker worker deployment is a launch step.",
      });
    }
    const body = (await request.json().catch(() => ({}))) as { botHandle?: string; region?: string };
    if (!body.botHandle?.trim()) return bad("botHandle is required");
    // One hour at ghost_runners.hourly_rate_micro_usd's default ($0.008).
    // The row does not exist until the worker accepts the job.
    const hourMicro = 8000;
    try {
      await rpc("debit_wallet", { p_user_id: userId, p_micro_usd: hourMicro, p_min_balance: 0 });
    } catch (error) {
      console.error("ghost runner debit failed:", error);
      return json(402, { error: "WALLET_INSUFFICIENT" });
    }
    const res = await fetch(`${cluster.replace(/\/$/, "")}/runners`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-cluster-secret": process.env.GHOST_CLUSTER_SECRET ?? "",
      },
      body: JSON.stringify({ userId, botHandle: body.botHandle.trim(), region: body.region ?? "eu-central" }),
    }).catch(() => null);
    if (!res || !res.ok) {
      try {
        await rpc("credit_wallet", { p_user_id: userId, p_micro_usd: hourMicro });
      } catch (error) {
        console.error("ghost runner refund failed:", error, { userId, hourMicro });
      }
      return bad(`cluster refused the job (${res?.status ?? 0})`, 502);
    }
    const created = (await res.json()) as Record<string, unknown>;
    return json(200, created);
  }

  return bad("GET or POST only", 405);
}
