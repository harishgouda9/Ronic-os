import { cloudSession } from "../services/cloud";

/** Canonical site origin. The apex redirects here, so MCP clients get no 308. */
export const GATEWAY_ORIGIN = (import.meta.env.VITE_MCP_GATEWAY_URL || "https://www.ronicos.com").trim().replace(/\/+$/, "");

export type GatewayTool = { name: string; description: string };

export type GatewayServer = {
  id: string;
  slug: string;
  name: string;
  upstream: string;
  url: string;
  tools: GatewayTool[];
  createdAt?: string;
};

export type GatewayRegistration = GatewayServer & { token: string };

export type GatewayAuth = { kind: "none" } | { kind: "bearer"; token: string } | { kind: "header"; header: string; token: string };

export function hasGatewaySession(): boolean {
  return Boolean(cloudSession()?.access_token);
}

async function call<T>(path: string, init: RequestInit = {}): Promise<T> {
  const token = cloudSession()?.access_token || "";
  if (!token) throw new Error("Sign in to your Ronic account before using the gateway.");
  let response: Response;
  try {
    response = await fetch(`${GATEWAY_ORIGIN}${path}`, {
      ...init,
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
        ...(init.headers || {}),
      },
    });
  } catch {
    throw new Error("The Ronic gateway could not be reached.");
  }
  const text = await response.text();
  let payload: unknown = null;
  try {
    payload = text ? JSON.parse(text) : null;
  } catch {
    payload = null;
  }
  if (!response.ok) {
    const detail = payload && typeof payload === "object" && "error" in payload ? String((payload as { error?: unknown }).error || "") : "";
    throw new Error(detail || `The gateway answered HTTP ${response.status}.`);
  }
  return payload as T;
}

export async function listGatewayServers(): Promise<GatewayServer[]> {
  const data = await call<{ servers?: GatewayServer[] }>("/api/mcp-gateway/servers");
  return Array.isArray(data?.servers) ? data.servers : [];
}

export async function registerGatewayServer(input: {
  name?: string;
  url: string;
  auth: GatewayAuth;
}): Promise<GatewayRegistration> {
  return call<GatewayRegistration>("/api/mcp-gateway/servers", {
    method: "POST",
    body: JSON.stringify({ name: input.name || "", url: input.url, auth: input.auth }),
  });
}

export async function removeGatewayServer(id: string): Promise<void> {
  await call<{ ok?: boolean }>(`/api/mcp-gateway/servers?id=${encodeURIComponent(id)}`, { method: "DELETE" });
}
