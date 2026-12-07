import { readLimited } from "./body.mjs";
export { readBody, readLimited } from "./body.mjs";
import { createCipheriv, createDecipheriv, createHash, randomBytes } from "node:crypto";
import { lookup } from "node:dns/promises";
import { request as httpsRequest } from "node:https";
import { isIP } from "node:net";

// Public hosts that may appear as the door. Apex and www both exist; www is
// the Vercel primary, apex 308s to it.
const DOORS = new Set(["www.ronicos.com", "ronicos.com", "ronicos.vercel.app"]);

// Headers a gateway client may not inject into the upstream request.
const HEADER_DENY = new Set([
  "host", "connection", "content-length", "transfer-encoding", "keep-alive",
  "upgrade", "te", "trailer", "expect", "cookie", "proxy-authorization",
  "content-type", "accept", "mcp-session-id", "mcp-protocol-version", "last-event-id",
  "forwarded", "x-forwarded-for", "x-forwarded-host", "x-forwarded-proto", "x-real-ip",
]);

const PASS = ["content-type", "mcp-session-id", "mcp-protocol-version", "retry-after", "last-event-id"];

const RPC_HEAD = new Set(["content-type", "accept", "mcp-session-id", "mcp-protocol-version", "last-event-id"]);

export function gatewayEnv() {
  const url = (process.env.SUPABASE_URL || process.env.VITE_SUPABASE_URL || "").replace(/\/$/, "");
  const key = process.env.SUPABASE_SERVICE_ROLE_KEY || "";
  const secret = process.env.MCP_GATEWAY_KEY || "";
  if (!url) return { ok: false, reason: "SUPABASE_URL (or VITE_SUPABASE_URL) is missing" };
  if (!key) return { ok: false, reason: "SUPABASE_SERVICE_ROLE_KEY is missing" };
  if (secret.length < 16) return { ok: false, reason: "MCP_GATEWAY_KEY is missing or shorter than 16 characters" };
  return { ok: true, url, key, secret };
}

export function siteOrigin(req) {
  const raw = req.headers["x-forwarded-host"] || req.headers.host || "";
  const host = String(raw).split(",")[0].trim().toLowerCase().replace(/:\d+$/, "");
  return DOORS.has(host) ? `https://${host}` : "https://www.ronicos.com";
}

export function gatewayUrl(req, slug) {
  return `${siteOrigin(req)}/gw/${slug}`;
}

export function newGatewayToken() {
  return `rgw_${randomBytes(32).toString("base64url")}`;
}

export function hashToken(token) {
  return createHash("sha256").update(token).digest("hex");
}

function keyOf(secret) {
  return createHash("sha256").update(secret).digest();
}

/** Encrypt an upstream credential so a database read alone does not expose it. */
export function sealSecret(plain, secret) {
  if (!plain) return "";
  const iv = randomBytes(12);
  const cipher = createCipheriv("aes-256-gcm", keyOf(secret), iv);
  const body = Buffer.concat([cipher.update(plain, "utf8"), cipher.final()]);
  return `v1.${iv.toString("base64url")}.${cipher.getAuthTag().toString("base64url")}.${body.toString("base64url")}`;
}

export function openSecret(blob, secret) {
  if (!blob) return "";
  const parts = String(blob).split(".");
  if (parts.length !== 4 || parts[0] !== "v1") throw new Error("The stored upstream credential is not readable.");
  const decipher = createDecipheriv("aes-256-gcm", keyOf(secret), Buffer.from(parts[1], "base64url"));
  decipher.setAuthTag(Buffer.from(parts[2], "base64url"));
  return Buffer.concat([decipher.update(Buffer.from(parts[3], "base64url")), decipher.final()]).toString("utf8");
}

export function safeHeaderName(name) {
  if (typeof name !== "string") return "";
  const clean = name.trim().toLowerCase();
  if (!/^[a-z0-9-]{1,64}$/.test(clean) || HEADER_DENY.has(clean)) return "";
  return clean;
}

/** A public HTTPS MCP endpoint, or null. Private and literal-IP targets are refused. */
export function parseUpstream(raw) {
  if (typeof raw !== "string" || raw.length > 2048) return null;
  let url;
  try {
    url = new URL(raw.trim());
  } catch {
    return null;
  }
  if (url.protocol !== "https:" || url.username || url.password) return null;
  const host = url.hostname.toLowerCase().replace(/\.$/, "");
  if (!host || host.length > 253) return null;
  if (host === "localhost" || host.endsWith(".localhost") || host.endsWith(".local") || host.endsWith(".internal")) return null;
  const literal = host.replace(/^\[|\]$/g, "");
  if (isIP(literal) && isPrivateAddress(literal)) return null;
  // The fragment never reaches a server, so it is not part of the endpoint.
  url.hash = "";
  return url;
}

/** Reject DNS answers that point the gateway at this network or cloud metadata. */
export async function assertPublicHost(hostname) {
  const name = hostname.replace(/^\[|\]$/g, "");
  if (isIP(name)) {
    if (isPrivateAddress(name)) throw new Error("That address is private.");
    return;
  }
  let rows;
  try {
    rows = await lookup(name, { all: true, verbatim: true });
  } catch {
    throw new Error("That host did not resolve.");
  }
  if (!rows.length) throw new Error("That host did not resolve.");
  for (const row of rows) {
    if (isPrivateAddress(row.address)) throw new Error("That host points to a private address.");
  }
}

/** First public answer. A later lookup that is only private is refused. */
export function choosePublicAddress(addresses) {
  const picked = addresses.find((address) => address && !isPrivateAddress(address));
  if (!picked) throw new Error("That host points to a private address.");
  return picked;
}

export async function publicAddress(hostname) {
  const name = String(hostname).replace(/^\[|\]$/g, "");
  if (isIP(name)) return choosePublicAddress([name]);
  let rows;
  try {
    rows = await lookup(name, { all: true, verbatim: true });
  } catch {
    throw new Error("That host did not resolve.");
  }
  return choosePublicAddress(rows.map((row) => row.address));
}

/** HTTPS fetch pinned to one public address from this lookup. Redirects are not followed. */
export async function publicFetch(target, init = {}) {
  const url = target instanceof URL ? target : new URL(String(target));
  if (url.protocol !== "https:") throw new Error("https only");
  const address = await publicAddress(url.hostname);
  const family = isIP(address);
  const hostname = url.hostname.replace(/^\[|\]$/g, "");
  const headers = {};
  const source = init.headers || {};
  if (typeof source.forEach === "function") source.forEach((value, key) => { headers[key] = value; });
  else Object.assign(headers, source);
  const signal = init.signal;
  return new Promise((resolve, reject) => {
    let settled = false;
    const fail = (error) => {
      if (settled) return;
      settled = true;
      reject(error instanceof Error ? error : new Error(String(error)));
    };
    const req = httpsRequest({
      host: hostname,
      servername: hostname,
      port: url.port || 443,
      method: init.method || "GET",
      path: `${url.pathname}${url.search}`,
      headers,
      timeout: 25000,
      lookup: (_host, options, callback) => {
        if (options.all) callback(null, [{ address, family }]);
        else callback(null, address, family);
      },
    }, (res) => {
      const chunks = [];
      let total = 0;
      res.on("data", (chunk) => {
        total += chunk.length;
        if (total > 4_000_000) {
          req.destroy(new Error("upstream answer is too large"));
          return;
        }
        chunks.push(chunk);
      });
      res.on("end", () => {
        if (settled) return;
        settled = true;
        const out = new Headers();
        for (const [key, value] of Object.entries(res.headers)) {
          if (Array.isArray(value)) for (const item of value) out.append(key, item);
          else if (value) out.append(key, value);
        }
        const status = res.statusCode || 502;
        const body = status === 204 || status === 205 || status === 304 ? null : Buffer.concat(chunks);
        resolve(new Response(body, { status, headers: out }));
      });
      res.on("error", fail);
    });
    req.on("error", fail);
    req.on("timeout", () => req.destroy(new Error("upstream timeout")));
    if (signal) {
      const abort = () => req.destroy(signal.reason || new Error("aborted"));
      if (signal.aborted) abort();
      else signal.addEventListener("abort", abort, { once: true });
    }
    const body = init.body;
    if (body == null) req.end();
    else if (typeof body === "string" || Buffer.isBuffer(body)) req.end(body);
    else if (body instanceof Uint8Array) req.end(Buffer.from(body));
    else req.end(String(body));
  });
}

export function isPrivateAddress(address) {
  const raw = String(address).trim().toLowerCase().replace(/^\[|\]$/g, "");
  const version = isIP(raw);
  if (version === 4) return privateV4(raw);
  if (version === 6) return privateV6(raw);
  return true;
}

function privateV4(raw) {
  const parts = raw.split(".").map((part) => Number(part));
  if (parts.length !== 4 || parts.some((part) => !Number.isInteger(part) || part < 0 || part > 255)) return true;
  const [a, b, c] = parts;
  if (a === 0 || a === 10 || a === 127 || a >= 224) return true;
  if (a === 100 && b >= 64 && b <= 127) return true; // CGNAT
  if (a === 169 && b === 254) return true; // link local + cloud metadata
  if (a === 172 && b >= 16 && b <= 31) return true;
  if (a === 192 && b === 168) return true;
  if (a === 192 && b === 0 && (c === 0 || c === 2)) return true;
  if (a === 198 && (b === 18 || b === 19)) return true;
  if (a === 198 && b === 51 && c === 100) return true;
  if (a === 203 && b === 0 && c === 113) return true;
  if (a === 255 && b === 255 && c === 255) return true;
  return false;
}

function expandV6(raw) {
  let value = raw.split("%")[0].toLowerCase();
  const dotted = value.match(/^(.*:)(\d{1,3}(?:\.\d{1,3}){3})$/);
  if (dotted) {
    const octets = dotted[2].split(".").map(Number);
    if (octets.length !== 4 || octets.some((part) => !Number.isInteger(part) || part > 255)) return null;
    const hi = ((octets[0] << 8) | octets[1]).toString(16);
    const lo = ((octets[2] << 8) | octets[3]).toString(16);
    value = `${dotted[1]}${hi}:${lo}`;
  }
  const halves = value.split("::");
  if (halves.length > 2) return null;
  const parse = (text) => (text ? text.split(":").map((part) => parseInt(part || "0", 16)) : []);
  const left = parse(halves[0]);
  const right = halves.length === 2 ? parse(halves[1]) : [];
  if (left.some((part) => !Number.isInteger(part) || part < 0 || part > 0xffff)) return null;
  if (right.some((part) => !Number.isInteger(part) || part < 0 || part > 0xffff)) return null;
  const missing = 8 - (left.length + right.length);
  if (missing < 0 || (halves.length === 1 && missing !== 0)) return null;
  if (halves.length === 2 && missing === 0) return null;
  return [...left, ...Array(Math.max(missing, 0)).fill(0), ...right];
}

function privateV6(raw) {
  const parts = expandV6(raw);
  if (!parts || parts.length !== 8) return true;
  const [a, b, c, d, e, f] = parts;
  if (a === 0 && b === 0 && c === 0 && d === 0 && e === 0 && f === 0) return true; // ::/96, including metadata written as ::a9fe:a9fe
  if (a === 0 && b === 0 && c === 0 && d === 0 && e === 0 && f === 0xffff) return true; // ::ffff:0:0/96
  if (a === 0 && b === 0 && c === 0 && d === 0 && e === 0xffff && f === 0) return true; // SIIT ::ffff:0:0:0/96
  if ((a & 0xfe00) === 0xfc00) return true; // unique local
  if ((a & 0xffc0) === 0xfe80) return true; // link local
  if ((a & 0xffc0) === 0xfec0) return true; // site local
  if ((a & 0xff00) === 0xff00) return true; // multicast
  if (a === 0x2001 && b === 0x0db8) return true;
  if (a === 0x2002) return true;
  if (a === 0x0100) return true;
  if (a === 0x0064 && b === 0xff9b && c === 0 && d === 0 && e === 0 && f === 0) return true;
  return false;
}

export function authHeaders(row, secret) {
  if (!row || row.auth_kind === "none" || !secret) return {};
  if (row.auth_kind === "bearer") {
    return { authorization: /^bearer\s+/i.test(secret) ? secret : `Bearer ${secret}` };
  }
  const header = safeHeaderName(row.auth_header);
  return header ? { [header]: secret } : {};
}

/** Only known MCP request headers cross the gateway. */
export function forwardHeaders(req, row, secret) {
  const headers = {};
  for (const name of RPC_HEAD) {
    const value = req.headers[name];
    if (typeof value === "string" && value.length < 8000 && !/[\r\n]/.test(value)) headers[name] = value;
  }
  if (!headers.accept) headers.accept = "application/json, text/event-stream";
  if (!headers["content-type"]) headers["content-type"] = "application/json";
  return { ...headers, ...authHeaders(row, secret) };
}

export function passHeaders(upstream) {
  const headers = {};
  for (const name of PASS) {
    const value = upstream.headers.get(name) || "";
    if (value && value.length < 8000 && !/[\r\n]/.test(value)) headers[name] = value;
  }
  return headers;
}

/** Select the JSON-RPC reply with the requested id. */
export function rpcMessage(text, id) {
  if (typeof text !== "string" || !text.trim()) return null;
  const match = (raw) => {
    try {
      const value = JSON.parse(raw);
      return (Array.isArray(value) ? value : [value]).find((item) =>
        item?.jsonrpc === "2.0" && item.id === id && ("result" in item || "error" in item)) || null;
    } catch { return null; }
  };
  const direct = match(text);
  if (direct) return direct;
  for (const event of text.split(/\r?\n\r?\n/)) {
    const data = event.split(/\r?\n/).filter((line) => line.startsWith("data:"))
      .map((line) => line.slice(5).replace(/^ /, "")).join("\n");
    const reply = match(data);
    if (reply) return reply;
  }
  return null;
}

export function toolsFromRpc(message) {
  const result = message && typeof message === "object" ? message.result : undefined;
  const tools = result && Array.isArray(result.tools) ? result.tools : [];
  return tools
    .slice(0, 200)
    .map((tool) => ({
      name: String(tool && tool.name ? tool.name : "").slice(0, 120),
      description: String(tool && tool.description ? tool.description : "").slice(0, 400),
    }))
    .filter((tool) => tool.name);
}

export function cleanName(value) {
  return typeof value === "string" ? value.replace(/[\r\n\t]/g, " ").trim().slice(0, 120) : "";
}

export function slugFor(name) {
  const base = name.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "").slice(0, 32) || "mcp";
  return `${base}-${randomBytes(4).toString("hex")}`;
}

async function postUpstream(upstream, auth, body, session, version) {
  const headers = { "content-type": "application/json", accept: "application/json, text/event-stream", ...auth };
  if (session) headers["mcp-session-id"] = session;
  if (version) headers["mcp-protocol-version"] = version;
  const response = await publicFetch(upstream, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
    redirect: "manual",
    signal: AbortSignal.timeout(20000),
  });
  const raw = await readLimited(response, 1_000_000);
  return { response, text: raw ? raw.toString("utf8") : "" };
}

function problem(text, message) {
  if (message) return String(message);
  const clip = String(text || "").trim().slice(0, 180);
  return clip || "The upstream server did not answer with an MCP message.";
}

/** initialize + tools/list, so a saved server is one that actually answers. */
export async function probeUpstream(upstream, auth) {
  const init = {
    jsonrpc: "2.0",
    id: 1,
    method: "initialize",
    params: {
      protocolVersion: "2025-06-18",
      capabilities: {},
      clientInfo: { name: "ronic-gateway", version: "1.0" },
    },
  };
  let first = await postUpstream(upstream, auth, init);
  if (first.response.status === 400) {
    const older = { ...init, params: { ...init.params, protocolVersion: "2025-03-26" } };
    first = await postUpstream(upstream, auth, older);
  }
  if (first.response.status === 401 || first.response.status === 403) {
    throw new Error("The upstream server rejected that credential.");
  }
  if (!first.response.ok) {
    throw new Error(`The upstream server returned HTTP ${first.response.status}.`);
  }
  const hello = rpcMessage(first.text, 1);
  if (!hello) throw new Error("The upstream server did not answer with an MCP initialize message.");
  if (hello.error) throw new Error(problem(first.text, hello.error.message));
  const session = first.response.headers.get("mcp-session-id") || "";
  const version = hello.result && typeof hello.result.protocolVersion === "string" ? hello.result.protocolVersion : "2025-06-18";
  try {
    await postUpstream(upstream, auth, { jsonrpc: "2.0", method: "notifications/initialized" }, session, version);
  } catch {
    // Notifications are best effort; tools/list still proves the server works.
  }
  const listed = await postUpstream(upstream, auth, { jsonrpc: "2.0", id: 2, method: "tools/list", params: {} }, session, version);
  if (listed.response.status === 401 || listed.response.status === 403) {
    throw new Error("The upstream server rejected that credential.");
  }
  if (!listed.response.ok) {
    throw new Error(`The upstream server returned HTTP ${listed.response.status} while listing tools.`);
  }
  const message = rpcMessage(listed.text, 2);
  if (!message) throw new Error("The upstream server did not list any tools.");
  if (message.error) throw new Error(problem(listed.text, message.error.message));
  // shortcut: first tools/list page only; paginate when a server exposes more than one page.
  const tools = toolsFromRpc(message);
  if (tools.length === 0) throw new Error("The upstream server answered, but it listed no tools.");
  const info = hello.result && hello.result.serverInfo;
  return { name: cleanName(info && info.name) || cleanName(upstream.hostname), tools };
}
