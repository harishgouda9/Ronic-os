const DATADOG_HOSTS = new Set([
  "api.datadoghq.com",
  "api.datadoghq.eu",
  "api.us3.datadoghq.com",
  "api.us5.datadoghq.com",
  "api.ap1.datadoghq.com",
  "api.ddog-gov.com",
]);

/** Known Datadog API host, or null. A pasted site never becomes the request URL. */
export function datadogApiHost(site?: string): string | null {
  const raw = (site || "https://api.datadoghq.com").trim();
  try {
    const url = new URL(raw.includes("://") ? raw : `https://${raw}`);
    const host = url.hostname.toLowerCase().replace(/\.$/, "");
    return DATADOG_HOSTS.has(host) ? host : null;
  } catch {
    return null;
  }
}

/** `*.atlassian.net` only. `api.atlassian.com` is the bearer path, not this host. */
export function atlassianApiHost(raw: string): string | null {
  const trimmed = raw.trim();
  if (!trimmed) return null;
  try {
    const url = new URL(trimmed.includes("://") ? trimmed : `https://${trimmed}`);
    const host = url.hostname.toLowerCase().replace(/\.$/, "");
    if (host === "atlassian.net" || host.endsWith(".atlassian.net")) return host;
  } catch {
    return null;
  }
  return null;
}
