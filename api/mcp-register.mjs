import { allowedUpstream, doorEnv, doorRejectError, sameSecret } from "./_lib/edge.mjs";
import { readBody } from "./_lib/body.mjs";

export default async function handler(req, res) {
  try {
    await register(req, res);
  } catch {
    if (!res.headersSent) send(res, 500, { error: "door failed" });
  }
}

async function register(req, res) {
  if (req.method !== "POST") return send(res, 405, { error: "use POST" });
  let body;
  try {
    const raw = await readBody(req, 64 * 1024);
    if (raw === null) return send(res, 413, { error: "rejected" });
    body = raw.length ? JSON.parse(raw.toString("utf8")) : {};
  } catch {
    return send(res, 400, { error: "rejected" });
  }
  const env = doorEnv();
  if (!env) return send(res, 503, { error: "door is not configured" });
  if (env.secret.length < 16) return send(res, 503, { error: "door is not configured" });
  const upstream = typeof body?.upstream === "string" ? body.upstream.replace(/\/$/, "") : "";
  const token = typeof body?.token === "string" ? body.token.trim() : "";
  const secret = typeof body?.secret === "string" ? body.secret : "";
  if (!sameSecret(env.secret, secret)) return send(res, 401, { error: "rejected" });
  if (!allowedUpstream(upstream) || !/^[0-9a-fA-F]{64}$/.test(token)) return send(res, 400, { error: "rejected" });
  const looked = await fetch(`${env.url}/rest/v1/rpc/set_mcp_edge`, {
    method: "POST",
    headers: { apikey: env.key, authorization: `Bearer ${env.key}`, "content-type": "application/json" },
    body: JSON.stringify({ p_upstream: upstream, p_token: token }),
    signal: AbortSignal.timeout(8000),
  });
  if (!looked.ok) {
    const reason = await looked.json().catch(() => null);
    if (reason?.code === "42501" && reason.message === "token mismatch") {
      return send(res, 409, { error: "Another desktop currently holds the stable MCP address." });
    }
    return send(res, 503, { error: doorRejectError(looked.status) });
  }
  return send(res, 200, { ok: true });
}

function send(res, status, body) {
  res.statusCode = status;
  res.setHeader("content-type", "application/json");
  res.setHeader("cache-control", "no-store");
  res.end(JSON.stringify(body));
}
