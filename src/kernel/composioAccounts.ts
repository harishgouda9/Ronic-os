export type ComposioAccount = {
  id: string;
  name: string;
  status: string;
  description?: string;
};

/** A Composio sign-in link. Anything else, including a key, is dropped. */
export function composioSignInUrl(value: unknown): string {
  const raw = typeof value === "string" ? value.trim() : "";
  if (!raw) return "";
  try {
    const url = new URL(raw);
    const host = url.hostname.toLowerCase();
    if (url.protocol !== "https:") return "";
    if (host !== "composio.dev" && !host.endsWith(".composio.dev")) return "";
    if (url.username || url.password) return "";
    return url.toString();
  } catch {
    return "";
  }
}

function text(value: unknown): string {
  return typeof value === "string" ? value.trim() : "";
}

function accountName(row: Record<string, unknown>): string {
  const toolkit = row.toolkit;
  if (toolkit && typeof toolkit === "object") {
    const kit = toolkit as Record<string, unknown>;
    const name = text(kit.name) || text(kit.slug);
    if (name) return name;
  }
  return text(row.appName) || text(row.app_name) || text(row.name);
}

/** Read a command payload or a Composio list body. Extra fields, including a key, are dropped. */
export function parseComposioAccounts(payload: unknown): ComposioAccount[] {
  if (!payload || typeof payload !== "object" || Array.isArray(payload)) return [];
  const root = payload as Record<string, unknown>;
  const raw = Array.isArray(root.accounts) ? root.accounts : Array.isArray(root.items) ? root.items : null;
  if (!raw) return [];
  const accounts: ComposioAccount[] = [];
  for (const item of raw) {
    if (!item || typeof item !== "object" || Array.isArray(item)) continue;
    const row = item as Record<string, unknown>;
    const id = text(row.id);
    if (!id) continue;
    const name = accountName(row) || id;
    const description = safeDescription(row.description);
    accounts.push(description ? { id, name, status: text(row.status), description } : { id, name, status: text(row.status) });
  }
  return accounts;
}

function safeDescription(value: unknown): string {
  const description = text(value).replace(/\s+/g, " ").trim();
  if (!description || /ck_|uak_/i.test(description)) return "";
  return description.slice(0, 240);
}
