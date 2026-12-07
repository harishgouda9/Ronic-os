import type { AdvancedAuthConfig, MarketplaceCatalogItem } from "./marketplaceCatalog";
import { isPlaceholderCredential } from "./marketplaceCatalog";
import { atlassianApiHost, datadogApiHost } from "./vendorHosts";

export interface McpVerifyInput {
  identity?: string;
  secret?: string;
  config?: Record<string, string>;
  advanced?: AdvancedAuthConfig;
}

export interface McpVerifyResult {
  identity: string;
  detail: string;
  /** Credential to store when it differs from the pasted value (e.g. a minted token). */
  secret?: string;
  /** Provider-declared expiry, so a stale token stops showing as connected. */
  expiresAt?: number;
}

type Run = (cmd: string, args: Record<string, unknown>) => Promise<unknown>;

// The verify call in progress. Desktop checks go through provider_http so the webview's CORS wall does not refuse them.
let activeRun: Run | undefined;

function inDesktop(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

const GOOGLE_IDS = new Set([
  "mcp-google-docs",
  "mcp-google-sheets",
  "mcp-google-slides",
  "mcp-google-calendar",
  "mcp-gmail",
]);

const MICROSOFT_IDS = new Set(["mcp-outlook", "mcp-onedrive"]);

/**
 * Check a credential with the provider, or a local daemon/path with the desktop app.
 * A typed value, a placeholder, or a catalog URL that does not answer is not a connection.
 */
export async function verifyMcpCredentials(
  item: MarketplaceCatalogItem,
  input: McpVerifyInput,
  run?: Run,
): Promise<McpVerifyResult> {
  const previous = activeRun;
  activeRun = run;
  try {
    return await checkCredential(item, input, run);
  } finally {
    activeRun = previous;
  }
}

async function checkCredential(
  item: MarketplaceCatalogItem,
  input: McpVerifyInput,
  run?: Run,
): Promise<McpVerifyResult> {
  const method = item.authConfig?.method || (item.requiresAuth || item.requiresKey ? "api_key" : "none");
  if (method === "none") {
    return { identity: item.name, detail: "This item does not use a credential." };
  }
  if (method === "local_daemon") {
    return probeLocal(item, run, { kind: "docker" });
  }
  if (method === "local_path") {
    const path = input.config?.rootPath || input.identity || "";
    if (!path.trim() || isPlaceholderCredential(path)) {
      throw new Error("Choose a folder on this computer. An empty path is not a connection.");
    }
    return probeLocal(item, run, { kind: "path", path: path.trim() });
  }

  const secret = (input.secret || "").trim();
  const serviceJson = (input.advanced?.serviceAccountJson || "").trim();
  const config = input.config || {};

  if (GOOGLE_IDS.has(item.id) || item.slug.includes("google") || item.id === "mcp-gmail") {
    return verifyGoogle(item, secret, serviceJson, input.advanced?.customScopes);
  }
  if (item.id === "mcp-supabase") return verifySupabase(config);
  if (item.id === "mcp-github") return verifyBearer("https://api.github.com/user", secret || config.apiKey || "", "GitHub", githubIdentity);
  if (item.id === "mcp-notion") return verifyNotion(secret || config.accessToken || config.apiKey || "");
  if (item.id === "mcp-linear") return verifyLinear(secret || config.apiKey || config.accessToken || "");
  if (item.id === "mcp-slack") return verifySlack(secret || config.accessToken || config.apiKey || "");
  if (item.id === "mcp-sentry") return verifyBearer("https://sentry.io/api/0/auth/", secret || config.apiKey || "", "Sentry", jsonIdentity);
  if (item.id === "mcp-shopify") return verifyShopify(config);
  if (item.id === "mcp-stripe" || item.slug.includes("stripe")) return verifyStripe(secret || config.apiKey || config.secretKey || "");
  if (item.id === "mcp-firecrawl") return verifyBearer("https://api.firecrawl.dev/v2/team/credit-usage", secret || config.apiKey || "", "Firecrawl", jsonIdentity);
  if (item.id === "mcp-posthog") return verifyBearer("https://us.posthog.com/api/users/@me/", secret || config.apiKey || "", "PostHog", jsonIdentity);
  if (item.id === "mcp-datadog") return verifyDatadog(secret || config.apiKey || "", input.advanced?.endpointUrl);
  if (item.id === "mcp-apify") return verifyBearer("https://api.apify.com/v2/users/me", secret || config.apiKey || "", "Apify", jsonIdentity);
  if (item.id === "mcp-razorpay") return verifyRazorpay(secret || config.apiKey || "", config.keySecret || config.password || "");
  if (MICROSOFT_IDS.has(item.id)) return verifyBearer("https://graph.microsoft.com/v1.0/me", secret, "Microsoft", jsonIdentity);
  if (item.id === "mcp-composio" || item.id === "composio-skill") {
    return verifyComposio(secret || config.apiKey || "", run);
  }
  if (item.id === "mcp-exa") return verifyExa(secret || config.apiKey || "");
  if (item.id === "mcp-apollo") return verifyApollo(secret || config.apiKey || "");
  if (item.id === "mcp-perplexity") return verifyPerplexity(secret || config.apiKey || "");
  if (item.id === "mcp-finance") return verifyPolygon(secret || config.apiKey || "");
  if (item.id === "mcp-parallel" || item.id === "mcp-granola" || item.id === "mcp-higgsfield" || item.id === "mcp-ramp" || item.id === "mcp-tavily") {
    const url = item.mcpConfig?.url || "";
    if (!url.startsWith("https://")) {
      throw new Error(`${item.name} has no live credential check in this build, so it stays unauthenticated. A saved form is not a connection.`);
    }
    return verifyMcpSession(url, secret || config.apiKey || "", item.name);
  }
  if (item.id === "mcp-email") return verifyEmail(config);
  if (item.id === "mcp-redis") return verifyRedis(item, config, secret, run);
  if (item.id === "mcp-qdrant") return verifyQdrant(config);
  if (item.id === "mcp-x") return verifyBearer("https://api.x.com/2/users/me", secret || config.apiKey || "", "X", xIdentity);
  if (item.id === "mcp-canva") return verifyBearer("https://api.canva.com/rest/v1/users/me", secret || config.apiKey || "", "Canva", canvaIdentity);
  if (item.id === "mcp-klaviyo") return verifyKlaviyo(secret || config.apiKey || "");
  if (item.id === "mcp-brevo") return verifyHeader("https://api.brevo.com/v3/account", "api-key", secret || config.apiKey || "", "Brevo", jsonIdentity);
  if (item.id === "mcp-mailerlite") return verifyMailerLite(secret || config.apiKey || "");
  if (item.id === "mcp-ahrefs") return verifyBearer("https://api.ahrefs.com/v3/subscription-info/limits-and-usage", secret || config.apiKey || "", "Ahrefs", () => "Ahrefs");
  if (item.id === "mcp-pinecone") return verifyHeader("https://api.pinecone.io/indexes", "Api-Key", secret || config.apiKey || "", "Pinecone", () => "Pinecone");
  if (item.id === "mcp-link") return verifyLink(secret || config.apiKey || "");
  if (item.id === "mcp-atlassian") return verifyAtlassian(secret || config.apiKey || config.accessToken || "", input.identity || "", input.advanced?.endpointUrl);
  if (item.id === "mcp-1password") return probeLocal(item, run, { kind: "op", path: secret || config.apiKey || "" });
  // A connector the user added has no vendor check. The host itself has to accept the token.
  if (item.id.startsWith("mcp-custom-")) {
    const url = item.mcpConfig?.url || "";
    if (!url.startsWith("https://")) {
      throw new Error(`${item.name} needs an https MCP address. It was not marked connected.`);
    }
    return verifyMcpSession(url, secret || config.apiKey || "", item.name);
  }

  throw new Error(
    `${item.name} has no live credential check in this build, so it stays unauthenticated. A saved form is not a connection.`,
  );
}

async function probeLocal(item: MarketplaceCatalogItem, run: Run | undefined, args: Record<string, unknown>): Promise<McpVerifyResult> {
  if (!run) throw new Error("This check runs in the desktop app.");
  const res = await run("probe_local_tool", args);
  if (!res) throw new Error(`${item.name} did not pass the local check.`);
  const toast = typeof res === "object" && res && "toast" in res ? String((res as { toast?: string }).toast || "") : "";
  return { identity: toast || item.name, detail: toast || `${item.name} answered on this computer.` };
}

async function verifyGoogle(
  item: MarketplaceCatalogItem,
  secret: string,
  serviceJson: string,
  customScopes?: string[],
): Promise<McpVerifyResult> {
  const jsonText = serviceJson || (secret.startsWith("{") ? secret : "");
  if (jsonText) {
    const account = parseServiceAccount(jsonText);
    const scopes = (customScopes && customScopes.length > 0 ? customScopes : item.authConfig?.scopes || []).join(" ");
    const assertion = await signServiceAccountJwt(account.clientEmail, account.privateKey, scopes || "https://www.googleapis.com/auth/userinfo.email");
    const body = new URLSearchParams({
      grant_type: "urn:ietf:params:oauth:grant-type:jwt-bearer",
      assertion,
    });
    const exchanged = await requestJson("https://oauth2.googleapis.com/token", {
      method: "POST",
      headers: { "Content-Type": "application/x-www-form-urlencoded" },
      body,
    });
    const access = String(exchanged.access_token || "");
    if (!access) throw new Error("Google did not return an access token for that service account.");
    await googleTokenInfo(access);
    const expiresIn = Number(exchanged.expires_in || 0);
    // Store the minted token: the JSON key itself is not a bearer token.
    return {
      identity: account.clientEmail,
      detail: `Google accepted the service account ${account.clientEmail}.`,
      secret: access,
      expiresAt: expiresIn > 0 ? Date.now() + expiresIn * 1000 : undefined,
    };
  }
  if (!secret || isPlaceholderCredential(secret)) {
    throw new Error("Paste a Google access token or a service-account JSON key. A blank field is not a connection.");
  }
  const info = await googleTokenInfo(secret);
  const expiresIn = Number(info.expires_in || 0);
  const expiresAt = expiresIn > 0 ? Date.now() + expiresIn * 1000 : undefined;
  const required = item.authConfig?.scopes || [];
  const missing = missingGoogleScopes(String(info.scope || ""), required);
  if (String(info.scope || "").trim() && missing.length > 0) {
    throw new Error(`That Google token is missing: ${missing.join(", ")}. Sign in again and approve those scopes.`);
  }
  const email = String(info.email || info.sub || "").trim();
  if (!email || isPlaceholderCredential(email)) {
    const scope = String(info.scope || info.azp || "token");
    return { identity: scope.slice(0, 80), detail: "Google accepted the access token.", expiresAt };
  }
  return { identity: email, detail: `Google accepted the token for ${email}.`, expiresAt };
}

/** Scopes the token must carry. An empty granted list is left to the server. */
export function missingGoogleScopes(grantedScopes: string, required: string[]): string[] {
  const granted = new Set(grantedScopes.split(/\s+/).filter(Boolean));
  return required.filter((scope) => !granted.has(scope));
}

async function googleTokenInfo(token: string): Promise<Record<string, unknown>> {
  const url = new URL("https://www.googleapis.com/oauth2/v3/tokeninfo");
  url.searchParams.set("access_token", token);
  const info = await requestJson(url.toString(), { method: "GET" });
  if (info.error || info.error_description) {
    throw new Error("Google rejected that token. It was not marked connected.");
  }
  return info;
}

function parseServiceAccount(raw: string): { clientEmail: string; privateKey: string } {
  let parsed: Record<string, unknown>;
  try {
    parsed = JSON.parse(raw) as Record<string, unknown>;
  } catch {
    throw new Error("That service-account value is not JSON.");
  }
  if (parsed.type !== "service_account") throw new Error("That JSON is not a Google service-account key.");
  const clientEmail = String(parsed.client_email || "").trim();
  const privateKey = String(parsed.private_key || "");
  if (!clientEmail || !privateKey.includes("BEGIN PRIVATE KEY")) {
    throw new Error("The service-account key needs a client_email and a PKCS#8 private key.");
  }
  return { clientEmail, privateKey };
}

async function signServiceAccountJwt(email: string, pem: string, scopes: string): Promise<string> {
  const enc = (value: object) =>
    btoa(JSON.stringify(value)).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
  const now = Math.floor(Date.now() / 1000);
  const unsigned = `${enc({ alg: "RS256", typ: "JWT" })}.${enc({
    iss: email,
    scope: scopes,
    aud: "https://oauth2.googleapis.com/token",
    iat: now,
    exp: now + 3600,
  })}`;
  const key = await crypto.subtle.importKey(
    "pkcs8",
    pemToBytes(pem),
    { name: "RSASSA-PKCS1-v1_5", hash: "SHA-256" },
    false,
    ["sign"],
  );
  const signature = await crypto.subtle.sign("RSASSA-PKCS1-v1_5", key, new TextEncoder().encode(unsigned));
  const bytes = new Uint8Array(signature);
  let binary = "";
  for (const byte of bytes) binary += String.fromCharCode(byte);
  const tail = btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/g, "");
  return `${unsigned}.${tail}`;
}

function pemToBytes(pem: string): ArrayBuffer {
  const b64 = pem.replace(/-----BEGIN PRIVATE KEY-----/g, "").replace(/-----END PRIVATE KEY-----/g, "").replace(/\s+/g, "");
  const binary = atob(b64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i += 1) bytes[i] = binary.charCodeAt(i);
  return bytes.buffer;
}

async function verifySupabase(config: Record<string, string>): Promise<McpVerifyResult> {
  const projectUrl = (config.projectUrl || "").trim().replace(/\/+$/, "");
  const key = (config.serviceKey || config.apiKey || config.anonKey || "").trim();
  let parsed: URL;
  try {
    parsed = new URL(projectUrl);
  } catch {
    throw new Error("Supabase needs a project URL such as https://your-project.supabase.co.");
  }
  if (parsed.protocol !== "https:") throw new Error("Supabase project URLs must start with https://.");
  if (!key || isPlaceholderCredential(key)) throw new Error("Supabase needs the anon or service-role key. It was not marked connected.");
  await requestJson(`${parsed.origin}/auth/v1/health`, {
    method: "GET",
    headers: { apikey: key, Authorization: `Bearer ${key}` },
  });
  return { identity: parsed.host, detail: `Supabase accepted the key for ${parsed.host}.` };
}

async function verifyNotion(secret: string): Promise<McpVerifyResult> {
  const token = requireSecret(secret, "Notion");
  const body = await requestJson("https://api.notion.com/v1/users/me", {
    method: "GET",
    headers: { Authorization: `Bearer ${token}`, "Notion-Version": "2022-06-28" },
  });
  const name = String(body.name || body.id || "Notion user");
  return { identity: name, detail: `Notion accepted the integration for ${name}.` };
}

async function verifyLinear(secret: string): Promise<McpVerifyResult> {
  const token = requireSecret(secret, "Linear");
  const body = await requestJson("https://api.linear.app/graphql", {
    method: "POST",
    headers: { Authorization: token.startsWith("lin_") ? token : `Bearer ${token}`, "Content-Type": "application/json" },
    body: JSON.stringify({ query: "{ viewer { id email name } }" }),
  });
  const viewer = (body.data as { viewer?: { email?: string; name?: string; id?: string } } | undefined)?.viewer;
  if (!viewer?.id) throw new Error("Linear did not return the signed-in user. It was not marked connected.");
  const identity = viewer.email || viewer.name || viewer.id;
  return { identity, detail: `Linear accepted the key for ${identity}.` };
}

async function verifySlack(secret: string): Promise<McpVerifyResult> {
  const token = requireSecret(secret, "Slack");
  const body = await requestJson("https://slack.com/api/auth.test", {
    method: "POST",
    headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/x-www-form-urlencoded" },
  });
  if (body.ok !== true) throw new Error("Slack rejected that token. It was not marked connected.");
  const identity = String(body.user || body.team || "Slack workspace");
  return { identity, detail: `Slack accepted the token for ${identity}.` };
}

async function verifyShopify(config: Record<string, string>): Promise<McpVerifyResult> {
  const store = (config.storeUrl || config.shop || "").trim().replace(/^https?:\/\//, "").replace(/\/.*$/, "");
  const token = (config.accessToken || config.adminToken || config.apiKey || "").trim();
  if (!store || !store.includes(".")) throw new Error("Shopify needs the store domain, such as example.myshopify.com.");
  const key = requireSecret(token, "Shopify");
  const body = await requestJson(`https://${store}/admin/api/2024-10/shop.json`, {
    method: "GET",
    headers: { "X-Shopify-Access-Token": key },
  });
  const shop = (body.shop as { name?: string; domain?: string } | undefined)?.name || store;
  return { identity: String(shop), detail: `Shopify accepted the token for ${shop}.` };
}

async function verifyStripe(secret: string): Promise<McpVerifyResult> {
  const key = requireSecret(secret, "Stripe");
  const body = await requestJson("https://api.stripe.com/v1/balance", {
    method: "GET",
    headers: { Authorization: `Bearer ${key}` },
  });
  if (!body.object && !body.available) throw new Error("Stripe did not return a balance. It was not marked connected.");
  return { identity: "Stripe account", detail: "Stripe accepted the secret key and returned a balance." };
}

async function verifyDatadog(secret: string, site?: string): Promise<McpVerifyResult> {
  const key = requireSecret(secret, "Datadog");
  const host = datadogApiHost(site);
  if (!host) throw new Error("Datadog site is not a known API host. The key was not sent.");
  const body = await requestJson(`https://${host}/api/v1/validate`, {
    method: "GET",
    headers: { "DD-API-KEY": key },
  });
  if (body.valid !== true) throw new Error("Datadog did not accept that API key.");
  return { identity: "Datadog", detail: "Datadog accepted the API key." };
}

async function verifyRazorpay(keyId: string, keySecret: string): Promise<McpVerifyResult> {
  const id = requireSecret(keyId, "Razorpay");
  const secret = keySecret.trim();
  const token = secret ? btoa(`${id}:${secret}`) : "";
  if (!token) throw new Error("Razorpay needs the key id and the key secret.");
  await requestJson("https://api.razorpay.com/v1/payments?count=1", {
    method: "GET",
    headers: { Authorization: `Basic ${token}` },
  });
  return { identity: id.slice(0, 8), detail: "Razorpay accepted the key pair." };
}

async function verifyBearer(
  url: string,
  secret: string,
  provider: string,
  identityOf: (body: Record<string, unknown>) => string,
): Promise<McpVerifyResult> {
  const token = requireSecret(secret, provider);
  const body = await requestJson(url, {
    method: "GET",
    headers: {
      Authorization: `Bearer ${token}`,
      Accept: "application/vnd.github+json, application/json",
      "User-Agent": "Ronic-OS",
    },
  });
  const identity = identityOf(body);
  const named = identity && !isPlaceholderCredential(identity) ? identity : "";
  // A 2xx answer already proved the credential; a missing display name is not
  // a rejection (Apify and Firecrawl nest their account under "data").
  return {
    identity: named || `${provider} account (verified)`,
    detail: named ? `${provider} accepted the credential for ${named}.` : `${provider} accepted the credential.`,
  };
}

async function verifyComposio(secret: string, run?: Run): Promise<McpVerifyResult> {
  const token = requireSecret(secret, "Composio");
  if (!run) throw new Error("This check runs in the desktop app.");
  // The page cannot call Composio: the old session URL is gone (410) and the
  // current API does not allow this webview. The desktop command checks the key.
  const res = await run("composio_connected_accounts", { apiKey: token });
  if (!res || typeof res !== "object") {
    const toast = (await import("../store")).useRonic.getState().toast;
    throw new Error(toast || "Composio did not accept that key. It was not marked connected.");
  }
  const payload = (res as { payload?: { accounts?: unknown } }).payload;
  const count = Array.isArray(payload?.accounts) ? payload.accounts.length : 0;
  const consumer = token.startsWith("ck_") || (res as { payload?: { consumer?: boolean } }).payload?.consumer === true;
  return {
    identity: "Composio",
    detail: consumer
      ? "Composio accepted the consumer key."
      : count === 0
        ? "Composio accepted the key. No apps are connected in that project yet."
        : `Composio accepted the key. ${count} app(s) are connected.`,
  };
}

const MCP_INIT = JSON.stringify({
  jsonrpc: "2.0",
  id: 1,
  method: "initialize",
  params: {
    protocolVersion: "2025-03-26",
    capabilities: {},
    clientInfo: { name: "ronic-os", version: "0" },
  },
});

/** The host returned 401 for a fake bearer and 200 for a real session. */
async function verifyMcpSession(url: string, secret: string, provider: string): Promise<McpVerifyResult> {
  const token = requireSecret(secret, provider);
  const body = await requestJson(url, {
    method: "POST",
    headers: {
      Authorization: token.toLowerCase().startsWith("bearer ") ? token : `Bearer ${token}`,
      Accept: "application/json, text/event-stream",
      "Content-Type": "application/json",
    },
    body: MCP_INIT,
  });
  if (body.error) throw new Error(`${provider} rejected that credential. It was not marked connected.`);
  return { identity: provider, detail: `${provider} accepted the credential.` };
}

async function verifyExa(secret: string): Promise<McpVerifyResult> {
  const key = requireSecret(secret, "Exa");
  await requestJson("https://api.exa.ai/search", {
    method: "POST",
    headers: { "x-api-key": key, Accept: "application/json", "Content-Type": "application/json" },
    body: JSON.stringify({ query: "exa", numResults: 1, type: "keyword" }),
  });
  return { identity: "Exa", detail: "Exa accepted the key." };
}

async function verifyApollo(secret: string): Promise<McpVerifyResult> {
  const key = requireSecret(secret, "Apollo");
  const body = await requestJson("https://api.apollo.io/api/v1/auth/health", {
    method: "GET",
    headers: { "x-api-key": key, Accept: "application/json" },
  });
  if (body.is_logged_in !== true) throw new Error("Apollo rejected that key. It was not marked connected.");
  return { identity: "Apollo", detail: "Apollo accepted the key." };
}

async function verifyPerplexity(secret: string): Promise<McpVerifyResult> {
  const key = requireSecret(secret, "Perplexity");
  await requestJson("https://api.perplexity.ai/chat/completions", {
    method: "POST",
    headers: { Authorization: `Bearer ${key}`, Accept: "application/json", "Content-Type": "application/json" },
    body: JSON.stringify({ model: "sonar", messages: [{ role: "user", content: "ping" }], max_tokens: 1 }),
  });
  return { identity: "Perplexity", detail: "Perplexity accepted the key." };
}

async function verifyPolygon(secret: string): Promise<McpVerifyResult> {
  const key = requireSecret(secret, "Polygon");
  await requestJson(`https://api.polygon.io/v1/marketstatus/now?apiKey=${encodeURIComponent(key)}`, {
    method: "GET",
    headers: { Accept: "application/json" },
  });
  return { identity: "Polygon", detail: "Polygon accepted the key." };
}

async function verifyHeader(
  url: string,
  header: string,
  secret: string,
  provider: string,
  identityOf: (body: Record<string, unknown>) => string,
): Promise<McpVerifyResult> {
  const token = requireSecret(secret, provider);
  const body = await requestJson(url, { method: "GET", headers: { [header]: token, Accept: "application/json" } });
  const identity = identityOf(body) || provider;
  return { identity, detail: `${provider} accepted the credential.` };
}

function githubIdentity(body: Record<string, unknown>): string {
  return String(body.login || body.email || body.id || "");
}

function jsonIdentity(body: Record<string, unknown>): string {
  const record = (value: unknown) =>
    value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : undefined;
  const data = record(body.data) || record(body.user) || record(body.account) || record(body.profile);
  const first = Array.isArray(body.results) ? record(body.results[0]) : undefined;
  const pick = (value: unknown) =>
    typeof value === "string" ? value.trim() : typeof value === "number" ? String(value) : "";
  return (
    pick(body.email) ||
    pick(body.login) ||
    pick(body.username) ||
    pick(body.name) ||
    pick(body.id) ||
    pick(body.team) ||
    pick(data?.email) ||
    pick(data?.login) ||
    pick(data?.username) ||
    pick(data?.name) ||
    pick(data?.id) ||
    pick(first?.email) ||
    pick(first?.username) ||
    pick(first?.name) ||
    ""
  );
}

function requireSecret(secret: string, provider: string): string {
  const token = secret.trim();
  if (!token || isPlaceholderCredential(token)) {
    throw new Error(`${provider} needs a real credential. It was not marked connected.`);
  }
  return token;
}

function headerRecord(headers: HeadersInit | undefined): Record<string, string> {
  const out: Record<string, string> = {};
  if (!headers) return out;
  if (headers instanceof Headers) {
    headers.forEach((value, key) => {
      out[key] = value;
    });
    return out;
  }
  if (Array.isArray(headers)) {
    for (const [key, value] of headers) out[key] = value;
    return out;
  }
  for (const [key, value] of Object.entries(headers)) {
    if (typeof value === "string") out[key] = value;
  }
  return out;
}

function parseJsonObject(text: string): Record<string, unknown> | null {
  try {
    const parsed = JSON.parse(text) as unknown;
    if (parsed && typeof parsed === "object" && !Array.isArray(parsed)) return parsed as Record<string, unknown>;
    if (Array.isArray(parsed)) return { items: parsed.length };
  } catch {
    return null;
  }
  return null;
}

function parseProviderBody(text: string): Record<string, unknown> {
  const trimmed = text.trim();
  if (!trimmed) return {};
  const direct = parseJsonObject(trimmed);
  if (direct) return direct;
  for (const line of trimmed.split(/\r?\n/)) {
    const data = line.startsWith("data:") ? line.slice(5).trim() : "";
    if (!data.startsWith("{")) continue;
    const parsed = parseJsonObject(data);
    if (parsed) return parsed;
  }
  if (trimmed.startsWith("event:") || trimmed.startsWith("data:")) return { sse: true };
  throw new Error("The provider answer was not JSON. It was not marked connected.");
}

function providerStatus(status: number, text: string): Record<string, unknown> {
  if (status === 401 || status === 403) {
    throw new Error("The provider rejected that credential. It was not marked connected.");
  }
  if (status === 404) {
    throw new Error("The provider address was not found. It was not marked connected.");
  }
  if (status < 200 || status >= 300) {
    throw new Error(`The provider returned ${status}. It was not marked connected.`);
  }
  return parseProviderBody(text);
}

async function requestJson(url: string, init: RequestInit): Promise<Record<string, unknown>> {
  if (activeRun && inDesktop()) {
    const headers = headerRecord(init.headers);
    const body = typeof init.body === "string" ? init.body : init.body instanceof URLSearchParams ? init.body.toString() : undefined;
    let res: unknown;
    try {
      res = await activeRun("provider_http", {
        method: (init.method || "GET").toUpperCase(),
        url,
        headers,
        body,
      });
    } catch (error) {
      const message = error instanceof Error ? error.message : "";
      throw new Error(message || "The provider could not be reached. It was not marked connected.");
    }
    const payload = res && typeof res === "object" ? (res as { payload?: { status?: number; body?: string } }).payload : undefined;
    if (!payload || typeof payload.status !== "number") {
      throw new Error("The provider could not be reached. It was not marked connected.");
    }
    return providerStatus(payload.status, String(payload.body || ""));
  }
  let response: Response;
  try {
    response = await fetch(url, { ...init, signal: AbortSignal.timeout(15000) });
  } catch {
    throw new Error("The provider could not be reached. It was not marked connected.");
  }
  return providerStatus(response.status, await response.text());
}

async function verifyEmail(config: Record<string, string>): Promise<McpVerifyResult> {
  const host = (config.smtpHost || "").trim();
  const port = (config.smtpPort || "").trim();
  const email = (config.email || "").trim();
  const password = (config.password || "").trim();
  if (!host || !/^\d+$/.test(port) || !email.includes("@") || isPlaceholderCredential(email) || !password || isPlaceholderCredential(password)) {
    throw new Error("Email needs an SMTP host, a numeric port, an address, and a password. It was not marked connected.");
  }
  // shortcut: browser fetch cannot AUTH over STARTTLS, and this build has no SMTP client. Upgrade when a checked mail probe exists.
  throw new Error("This build does not check SMTP passwords, so Email was not marked connected.");
}

async function verifyRedis(item: MarketplaceCatalogItem, config: Record<string, string>, secret: string, run?: Run): Promise<McpVerifyResult> {
  let url = (config.connectionUrl || secret || "").trim();
  const password = (config.password || "").trim();
  if (!url || isPlaceholderCredential(url)) {
    throw new Error("Redis needs a redis:// URL. It was not marked connected.");
  }
  if (password && !isPlaceholderCredential(password) && !url.includes("@") && url.toLowerCase().startsWith("redis://")) {
    url = `redis://:${encodeURIComponent(password)}@${url.slice("redis://".length)}`;
  }
  return probeLocal(item, run, { kind: "redis", path: url });
}

async function verifyQdrant(config: Record<string, string>): Promise<McpVerifyResult> {
  const raw = (config.clusterUrl || "").trim();
  const key = requireSecret(config.apiKey || "", "Qdrant");
  let parsed: URL;
  try {
    parsed = new URL(raw);
  } catch {
    throw new Error("Qdrant needs a cluster URL such as https://your-cluster.qdrant.tech.");
  }
  const local = parsed.hostname === "127.0.0.1" || parsed.hostname === "localhost" || parsed.hostname === "[::1]";
  if (parsed.protocol !== "https:" && !local) {
    throw new Error("Qdrant needs an https cluster URL.");
  }
  const body = await requestJson(`${parsed.origin}/collections`, {
    method: "GET",
    headers: { "api-key": key, Accept: "application/json" },
  });
  if (!body.result && body.status !== "ok" && body.items === undefined) {
    throw new Error("Qdrant did not list collections. It was not marked connected.");
  }
  return { identity: parsed.host, detail: `Qdrant accepted the key for ${parsed.host}.` };
}

function xIdentity(body: Record<string, unknown>): string {
  const data = body.data as { username?: string; name?: string; id?: string } | undefined;
  return String(data?.username || data?.name || data?.id || "");
}

function canvaIdentity(body: Record<string, unknown>): string {
  const team = body.team_user as { user_id?: string } | undefined;
  return String(body.display_name || body.email || body.id || team?.user_id || "");
}

async function verifyKlaviyo(secret: string): Promise<McpVerifyResult> {
  const key = requireSecret(secret, "Klaviyo");
  const body = await requestJson("https://a.klaviyo.com/api/accounts/", {
    method: "GET",
    headers: {
      Authorization: `Klaviyo-API-Key ${key}`,
      revision: "2024-10-15",
      Accept: "application/json",
    },
  });
  const rows = Array.isArray(body.data) ? body.data : [];
  const first = rows[0] as { attributes?: { contact_information?: { organization_name?: string } } } | undefined;
  const identity = first?.attributes?.contact_information?.organization_name || "Klaviyo";
  return { identity, detail: `Klaviyo accepted the key for ${identity}.` };
}

async function verifyMailerLite(secret: string): Promise<McpVerifyResult> {
  const token = requireSecret(secret, "MailerLite");
  const body = await requestJson("https://connect.mailerlite.com/api/account", {
    method: "GET",
    headers: { Authorization: `Bearer ${token}`, Accept: "application/json" },
  });
  const data = body.data as { email?: string } | undefined;
  const identity = String(data?.email || body.email || "MailerLite");
  if (isPlaceholderCredential(identity)) throw new Error("MailerLite answered without an account. It was not marked connected.");
  return { identity, detail: `MailerLite accepted the token for ${identity}.` };
}

async function verifyLink(secret: string): Promise<McpVerifyResult> {
  const key = requireSecret(secret, "Link");
  if (!key.startsWith("sk_")) {
    throw new Error("Link needs a Stripe secret key (sk_). It was not marked connected.");
  }
  return verifyStripe(key);
}

async function verifyAtlassian(secret: string, identity: string, endpoint?: string): Promise<McpVerifyResult> {
  const token = requireSecret(secret, "Atlassian");
  const host = [endpoint || "", identity].map((value) => atlassianApiHost(value)).find((value) => value) || "";
  const email = [identity, endpoint || ""].find((value) => value.includes("@")) || "";
  if (token.startsWith("ATATT") && (!host || !email)) {
    throw new Error("An Atlassian API token needs the account email and the site (your-site.atlassian.net). It was not marked connected.");
  }
  if (host && email) {
    const body = await requestJson(`https://${host}/rest/api/3/myself`, {
      method: "GET",
      headers: { Authorization: `Basic ${btoa(`${email}:${token}`)}`, Accept: "application/json" },
    });
    const account = String(body.emailAddress || body.displayName || email);
    return { identity: account, detail: `Atlassian accepted the token for ${account}.` };
  }
  return verifyBearer("https://api.atlassian.com/me", token, "Atlassian", (row) => String(row.email || row.name || row.account_id || ""));
}
