import {
  assertPublicHost,
  forwardHeaders,
  gatewayEnv,
  hashToken,
  openSecret,
  passHeaders,
  publicFetch,
  readBody,
  readLimited,
} from "../_lib/gateway.mjs";

export default async function handler(req, res) {
  try {
    await proxy(req, res);
  } catch {
    if (!res.headersSent) send(res, 502, { error: "The gateway could not complete the MCP call." });
  }
}

async function proxy(req, res) {
  const env = gatewayEnv();
  if (!env.ok) return send(res, 503, { error: `The MCP gateway is not configured on this deployment: ${env.reason}.` });
  res.setHeader("access-control-allow-origin", "*");
  res.setHeader("access-control-allow-methods", "POST, OPTIONS");
  res.setHeader("access-control-allow-headers", "Content-Type, Authorization, mcp-session-id, mcp-protocol-version, Last-Event-ID");
  res.setHeader("access-control-expose-headers", "mcp-session-id, mcp-protocol-version");
  if (req.method === "OPTIONS") return send(res, 204, null);
  if (req.method !== "POST") {
    // shortcut: buffered POST only, no server-initiated SSE; upgrade to a streaming runtime when a connector requires GET streams.
    res.setHeader("allow", "POST, OPTIONS");
    return send(res, 405, { error: "The gateway accepts MCP JSON-RPC over POST. Server-initiated streams are not proxied." });
  }

  const header = req.headers.authorization;
  const token = typeof header === "string" && header.startsWith("Bearer ") ? header.slice(7).trim() : "";
  if (!token.startsWith("rgw_") || token.length > 200) return send(res, 401, { error: "A Ronic gateway token is required." });

  const found = await lookup(env, hashToken(token));
  if (found.down) return send(res, 503, { error: "The gateway could not read its registry." });
  const row = found.row;
  if (!row) return send(res, 401, { error: "That gateway token is unknown or was removed." });
  const slug = typeof req.query?.slug === "string" ? req.query.slug : "";
  if (slug && row.slug && slug !== row.slug) return send(res, 401, { error: "That gateway token is unknown or was removed." });

  let upstream;
  try {
    upstream = new URL(String(row.upstream));
    await assertPublicHost(upstream.hostname);
  } catch {
    return send(res, 502, { error: "The registered upstream address is not reachable." });
  }

  let secret;
  try {
    secret = openSecret(String(row.auth_secret || ""), env.secret);
  } catch {
    return send(res, 500, { error: "The gateway key changed. Re-register this server." });
  }

  const body = await readBody(req, 1_000_000);
  if (!body) return send(res, 413, { error: "The MCP request is too large." });

  let reply;
  try {
    reply = await publicFetch(upstream, {
      method: "POST",
      headers: forwardHeaders(req, row, secret),
      body,
      redirect: "manual",
      signal: AbortSignal.timeout(25000),
    });
  } catch {
    return send(res, 502, { error: "The upstream MCP server did not answer." });
  }

  const raw = await readLimited(reply, 4_000_000).catch(() => null);
  if (!raw) return send(res, 502, { error: "The upstream answer was too large or did not finish." });
  res.statusCode = reply.status;
  for (const [name, value] of Object.entries(passHeaders(reply))) res.setHeader(name, value);
  res.setHeader("cache-control", "no-store");
  res.end(raw);
}

async function lookup(env, hash) {
  const response = await fetch(
    `${env.url}/rest/v1/mcp_gateway_servers?token_hash=eq.${hash}&select=id,slug,upstream,auth_kind,auth_header,auth_secret&limit=1`,
    {
      headers: { apikey: env.key, authorization: `Bearer ${env.key}` },
      signal: AbortSignal.timeout(10000),
    },
  ).catch(() => null);
  if (!response || !response.ok) return { down: true, row: null };
  const rows = await response.json().catch(() => null);
  if (!Array.isArray(rows)) return { down: true, row: null };
  return { down: false, row: rows[0] || null };
}

function send(res, status, body) {
  res.statusCode = status;
  res.setHeader("content-type", "application/json");
  res.setHeader("cache-control", "no-store");
  res.setHeader("access-control-allow-origin", "*");
  res.end(body === null ? "" : JSON.stringify(body));
}
