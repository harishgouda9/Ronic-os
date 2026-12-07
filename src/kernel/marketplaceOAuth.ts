import { invokeRaw } from "../api";
import {
  oauthCallbackOverride,
  remoteMcpUrl,
  saveOAuthClientId,
  type MarketplaceCatalogItem,
} from "./marketplaceCatalog";
import { verifyMcpCredentials, type McpVerifyResult } from "./mcpAuthVerify";

type Run = (cmd: string, args: Record<string, unknown>) => Promise<unknown>;

interface ProviderTokens {
  access_token: string;
  refresh_token?: string;
  expires_at?: number;
  client_id?: string;
  identity?: string;
  token_url?: string;
  resource?: string;
}

export interface MarketplaceOAuthSession {
  bundle: string;
  identity: string;
  detail: string;
  expiresAt?: number;
  clientId: string;
}

/**
 * One browser consent for a marketplace app. Remote MCP hosts may register
 * their own client. A token that only the MCP host accepts is kept when the
 * provider named the account, instead of being thrown away by a REST check.
 */
export async function runMarketplaceOAuth(args: {
  item: MarketplaceCatalogItem;
  clientId: string;
  clientSecret: string;
  scopes: string[];
  redirectUri: string;
  extra?: Record<string, string>;
  run?: Run;
}): Promise<MarketplaceOAuthSession> {
  const mcpUrl = remoteMcpUrl(args.item);
  const clientId = args.clientId.trim();
  const clientSecret = args.clientSecret.trim();
  const tokens = await invokeRaw<ProviderTokens>("provider_oauth_login", {
    provider: args.item.authConfig?.providerName || args.item.name,
    authorizeUrl: args.item.authConfig?.oauthUrl || "",
    tokenUrl: args.item.authConfig?.tokenUrl || "",
    redirectUri: oauthCallbackOverride(args.redirectUri),
    clientId,
    clientSecret,
    scopes: args.scopes,
    extra: args.extra && Object.keys(args.extra).length ? args.extra : undefined,
    mcpUrl: mcpUrl || undefined,
  });
  if (!tokens?.access_token) throw new Error(`${args.item.name} did not return an access token.`);
  let checked: McpVerifyResult | undefined;
  try {
    checked = await verifyMcpCredentials(args.item, { secret: tokens.access_token }, args.run);
  } catch (error) {
    const fallback = (tokens.identity || "").trim();
    if (!fallback) throw error;
    checked = { identity: fallback, detail: `${args.item.name} signed in.` };
  }
  const savedClient = (tokens.client_id || clientId).trim();
  if (savedClient) saveOAuthClientId(args.item.id, savedClient);
  const resource = (tokens.resource || mcpUrl).trim();
  const bundle = JSON.stringify({
    access_token: tokens.access_token,
    refresh_token: tokens.refresh_token || "",
    expires_at: tokens.expires_at || 0,
    token_url: tokens.token_url || args.item.authConfig?.tokenUrl || "",
    client_id: savedClient,
    client_secret: clientSecret,
    ...(resource ? { resource } : {}),
  });
  const refresh = (tokens.refresh_token || "").trim();
  return {
    bundle,
    identity: checked.identity,
    detail: checked.detail,
    expiresAt: refresh ? undefined : tokens.expires_at && tokens.expires_at > 0 ? tokens.expires_at : checked.expiresAt,
    clientId: savedClient,
  };
}
