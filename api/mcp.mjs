import { allowedUpstream, doorEnv, doorRejectError, targetUrl } from "./_lib/edge.mjs";
import { readBody, readLimited } from "./_lib/body.mjs";

const DOORS = new Set(["www.ronicos.com", "ronicos.com", "ronicos.vercel.app"]);
const TUNNEL_OFFLINE = "The computer tunnel is offline. Open Ronic OS and copy the current MCP URL from the Dock.";
const FALLBACK_DOOR = "www.ronicos.com";
const REQUEST_HEADERS = ["accept", "authorization", "content-type", "origin", "mcp-session-id", "mcp-protocol-version", "last-event-id"];
const PASS = ["content-type", "www-authenticate", "location", "referrer-policy", "mcp-session-id", "mcp-protocol-version", "allow", "retry-after"];

export default async function handler(req, res) {
  try {
    await proxy(req, res);
  } catch {
    if (!res.headersSent) send(res, 500, { error: "door failed" });
  }
}

async function proxy(req, res) {
  res.setHeader("access-control-allow-origin", "*");
  res.setHeader("access-control-expose-headers", "WWW-Authenticate, mcp-session-id, mcp-protocol-version");
  if (req.method === "OPTIONS") {
    res.setHeader("access-control-allow-methods", "GET, HEAD, POST, DELETE, OPTIONS");
    res.setHeader("access-control-allow-headers", REQUEST_HEADERS.join(", "));
    res.statusCode = 204;
    return res.end();
  }
  const env = doorEnv();
  if (!env) return send(res, 503, { error: "door is not configured" });
  const looked = await fetch(`${env.url}/rest/v1/rpc/mcp_edge_upstream`, {
    method: "POST",
    headers: { apikey: env.key, authorization: `Bearer ${env.key}`, "content-type": "application/json" },
    body: "{}",
    signal: AbortSignal.timeout(8000),
  }).catch(() => null);
  if (!looked) return send(res, 503, { error: "The MCP tunnel registry did not answer." });
  if (!looked.ok) return send(res, 503, { error: doorRejectError(looked.status) });
  const upstream = await looked.json();
  if (!allowedUpstream(upstream)) return send(res, 503, { error: "this computer is not connected" });
  const door = doorHost(req);
  const target = targetUrl(upstream, absoluteUrl(req, door));
  if (!target) return send(res, 400, { error: "bad path" });
  const method = req.method || "GET";
  const headers = {};
  for (const name of REQUEST_HEADERS) {
    if (typeof req.headers[name] === "string") headers[name] = req.headers[name];
  }
  headers["x-forwarded-host"] = door;
  headers["x-forwarded-proto"] = "https";
  headers["x-ronic-door"] = door;
  let body;
  if (method !== "GET" && method !== "HEAD") {
    body = await readBody(req, 1_000_000);
    if (body === null) return send(res, 413, { error: "body too large" });
  }
  let upstreamRes;
  try {
    upstreamRes = await fetch(target, { method, headers, body, redirect: "manual", signal: AbortSignal.timeout(45000) });
  } catch {
    return send(res, 502, { error: TUNNEL_OFFLINE });
  }
  if (upstreamRes.status >= 500 && !upstreamRes.headers.get("content-type")?.includes("application/json")) {
    await upstreamRes.body?.cancel();
    return send(res, 502, { error: TUNNEL_OFFLINE });
  }
  const raw = await readLimited(upstreamRes, 4_000_000).catch(() => null);
  if (raw === null) return send(res, 502, { error: "The MCP reply was too large or did not finish." });
  res.statusCode = upstreamRes.status;
  for (const name of PASS) {
    const value = upstreamRes.headers.get(name) || "";
    if (value && value.length < 8000 && !/[\r\n]/.test(value)) res.setHeader(name, value);
  }
  res.setHeader("cache-control", "no-store");
  res.end(raw);
}

function absoluteUrl(req, door) {
  const url = new URL(req.url || "/", `https://${door}`);
  if (url.pathname === "/api/mcp" && req.query) {
    for (const [name, value] of Object.entries(req.query)) {
      if (url.searchParams.has(name)) continue;
      for (const item of Array.isArray(value) ? value : [value]) {
        if (typeof item === "string") url.searchParams.append(name, item);
      }
    }
  }
  return url;
}

function doorHost(req) {
  const raw = header(req, "x-forwarded-host") || header(req, "host");
  const host = raw.split(",")[0].trim().toLowerCase().replace(/:\d+$/, "");
  return DOORS.has(host) ? host : FALLBACK_DOOR;
}

function header(req, name) {
  const value = req.headers[name];
  return typeof value === "string" ? value : "";
}

function send(res, status, body) {
  res.statusCode = status;
  res.setHeader("content-type", "application/json");
  res.setHeader("cache-control", "no-store");
  res.end(JSON.stringify(body));
}
