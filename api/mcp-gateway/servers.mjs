import {
  assertPublicHost,
  authHeaders,
  cleanName,
  gatewayEnv,
  gatewayUrl,
  hashToken,
  newGatewayToken,
  parseUpstream,
  probeUpstream,
  readBody,
  safeHeaderName,
  sealSecret,
  siteOrigin,
  slugFor,
} from "../_lib/gateway.mjs";

const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export default async function handler(req, res) {
  try {
    await route(req, res);
  } catch {
    if (!res.headersSent) send(res, 500, { error: "The gateway failed." });
  }
}

async function route(req, res) {
  const env = gatewayEnv();
  if (!env.ok) return send(res, 503, { error: `The MCP gateway is not configured on this deployment: ${env.reason}.` });
  if (req.method === "OPTIONS") return send(res, 204, null);
  const userId = await userOf(req, env);
  if (!userId) return send(res, 401, { error: "Sign in to your Ronic account before using the gateway." });
  if (req.method === "GET") return list(req, res, env, userId);
  if (req.method === "POST") return register(req, res, env, userId);
  if (req.method === "DELETE") return remove(req, res, env, userId);
  return send(res, 405, { error: "Use GET, POST, or DELETE." });
}

async function userOf(req, env) {
  const header = req.headers.authorization;
  const token = typeof header === "string" && header.startsWith("Bearer ") ? header.slice(7).trim() : "";
  if (!token || token.length > 4000) return "";
  const response = await fetch(`${env.url}/auth/v1/user`, {
    headers: { apikey: env.key, authorization: `Bearer ${token}` },
    signal: AbortSignal.timeout(10000),
  }).catch(() => null);
  if (!response || !response.ok) return "";
  const row = await response.json().catch(() => null);
  return row && typeof row.id === "string" ? row.id : "";
}

async function list(req, res, env, userId) {
  const response = await fetch(
    `${env.url}/rest/v1/mcp_gateway_servers?user_id=eq.${encodeURIComponent(userId)}&select=id,slug,name,upstream,tools,created_at&order=created_at.desc`,
    { headers: rest(env), signal: AbortSignal.timeout(10000) },
  ).catch(() => null);
  if (!response || !response.ok) return send(res, 502, { error: "The gateway registry could not be read." });
  const rows = await response.json().catch(() => []);
  return send(res, 200, {
    servers: (Array.isArray(rows) ? rows : []).map((row) => ({
      id: String(row.id || ""),
      slug: String(row.slug || ""),
      name: String(row.name || ""),
      upstream: String(row.upstream || ""),
      url: gatewayUrl(req, String(row.slug || "")),
      tools: Array.isArray(row.tools) ? row.tools : [],
      createdAt: String(row.created_at || ""),
    })),
  });
}

async function register(req, res, env, userId) {
  const raw = await readBody(req, 64 * 1024);
  if (!raw) return send(res, 413, { error: "The registration body is too large." });
  let body;
  try {
    body = raw.length ? JSON.parse(raw.toString("utf8")) : {};
  } catch {
    return send(res, 400, { error: "The registration body is not JSON." });
  }

  const upstream = parseUpstream(body.url);
  if (!upstream) return send(res, 400, { error: "Use a public https:// MCP endpoint. Private, local, and plain-HTTP addresses are refused." });
  try {
    await assertPublicHost(upstream.hostname);
  } catch (error) {
    return send(res, 400, { error: error instanceof Error ? error.message : "That host is not reachable." });
  }

  const auth = readAuth(body.auth);
  if (auth.error) return send(res, 400, { error: auth.error });

  let probe;
  try {
    probe = await probeUpstream(upstream, authHeaders({ auth_kind: auth.kind, auth_header: auth.header }, auth.secret));
  } catch (error) {
    const message = error instanceof Error ? error.message : "The upstream MCP server did not answer.";
    const detail = auth.kind === "none" && /credential|401|403/i.test(message)
      ? "That server requires a credential. Choose a bearer token or a custom header and paste it."
      : message;
    return send(res, 502, { error: detail });
  }

  const name = cleanName(body.name) || probe.name || "MCP Server";
  const slug = slugFor(name);
  const token = newGatewayToken();
  const row = {
    user_id: userId,
    slug,
    name,
    upstream: upstream.toString(),
    auth_kind: auth.kind,
    auth_header: auth.header,
    auth_secret: sealSecret(auth.secret, env.secret),
    token_hash: hashToken(token),
    tools: probe.tools,
  };
  const response = await fetch(`${env.url}/rest/v1/mcp_gateway_servers`, {
    method: "POST",
    headers: { ...rest(env), "content-type": "application/json", prefer: "return=representation" },
    body: JSON.stringify(row),
    signal: AbortSignal.timeout(10000),
  }).catch(() => null);
  if (!response || !response.ok) {
    return send(res, 502, { error: "The gateway could not save this server. Run supabase/schema.sql, then try again." });
  }
  const saved = await response.json().catch(() => []);
  const id = Array.isArray(saved) && saved[0] && saved[0].id ? String(saved[0].id) : "";
  return send(res, 200, {
    id,
    slug,
    name,
    upstream: row.upstream,
    url: `${siteOrigin(req)}/gw/${slug}`,
    token,
    tools: probe.tools,
  });
}

async function remove(req, res, env, userId) {
  const raw = queryId(req);
  const id = UUID.test(raw) ? raw : "";
  if (!id) return send(res, 400, { error: "A server id is required." });
  const response = await fetch(
    `${env.url}/rest/v1/mcp_gateway_servers?id=eq.${id}&user_id=eq.${encodeURIComponent(userId)}`,
    { method: "DELETE", headers: { ...rest(env), prefer: "return=representation" }, signal: AbortSignal.timeout(10000) },
  ).catch(() => null);
  if (!response || !response.ok) return send(res, 502, { error: "The gateway registry could not be reached." });
  const rows = await response.json().catch(() => []);
  if (!Array.isArray(rows) || rows.length === 0) return send(res, 404, { error: "That gateway server was not found." });
  return send(res, 200, { ok: true });
}

function readAuth(value) {
  const kind = value && typeof value === "object" ? String(value.kind || "none") : "none";
  if (kind === "none") return { kind: "none", header: "", secret: "" };
  const secret = value && typeof value.token === "string" ? value.token.trim() : "";
  if (!secret || secret.length > 8192) return { error: "This server needs the upstream credential it accepts." };
  if (kind === "bearer") return { kind: "bearer", header: "authorization", secret };
  if (kind === "header") {
    const header = safeHeaderName(value.header);
    if (!header) return { error: "Choose a valid upstream header name, such as x-api-key." };
    return { kind: "header", header, secret };
  }
  return { error: "The auth kind must be none, bearer, or header." };
}

function rest(env) {
  return { apikey: env.key, authorization: `Bearer ${env.key}` };
}

function queryId(req) {
  if (req.query && typeof req.query.id === "string") return req.query.id;
  try {
    return new URL(req.url || "", "https://gateway.local").searchParams.get("id") || "";
  } catch {
    return "";
  }
}

function send(res, status, body) {
  res.statusCode = status;
  res.setHeader("content-type", "application/json");
  res.setHeader("cache-control", "no-store");
  res.end(body === null ? "" : JSON.stringify(body));
}
