// POST /api/v1/burst-llm — wallet-gated wholesale model routing.
//
// When every personal subscription is at its 5-hour cap, the desktop falls
// back to Burst Compute: this proxy calls OpenRouter with the wholesale key
// and debits compute_wallets at cost + 20%. The hold is taken before the
// upstream call. A failed call is credited back. A missing usage block keeps
// the hold so a reply is never free.

import { chargeMicroUsd, ratesFor, reserveMicroUsd } from "../_lib/billingRails.js";
import { bad, json } from "../_lib/http.js";
import { rpc, selectRow, serviceConfigured, userIdFromToken } from "../_lib/supabase.js";

type Body = {
  model?: string;
  messages?: { role?: string; content?: unknown }[];
  maxTokens?: unknown;
};

function messageText(content: unknown): string | null {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return null;
  let text = "";
  for (const part of content) {
    if (!part || typeof part !== "object") return null;
    const record = part as { type?: unknown; text?: unknown };
    if (record.type === "text" && typeof record.text === "string") text += record.text;
    else return null;
  }
  return text;
}

function cappedTokens(value: unknown): number {
  const parsed = typeof value === "number" ? value : 1024;
  if (!Number.isFinite(parsed)) return 1024;
  return Math.min(Math.max(Math.floor(parsed), 1), 8192);
}

const MIN_BALANCE_MICRO_USD = 100_000; // refuse calls that would start below $0.10
const PROMPT_CHAR_CAP = 200_000;

export async function POST(request: Request): Promise<Response> {
  if (request.method !== "POST") return bad("POST only", 405);
  if (!serviceConfigured()) return bad("supabase service role not configured", 503);

  const key = process.env.OPENROUTER_WHOLESALE_KEY ?? "";
  if (!key) return bad("burst compute is not configured on this deployment.", 503);

  const token = (request.headers.get("authorization") ?? "").replace(/^Bearer\s+/i, "").trim();
  const userId = token ? await userIdFromToken(token) : null;
  if (!userId) return bad("sign in first", 401);

  const body = (await request.json().catch(() => ({}))) as Body;
  const model = (body.model ?? "").trim();
  const messages = Array.isArray(body.messages) ? body.messages : [];
  if (!model || messages.length === 0) return bad("model and messages are required");
  const rates = ratesFor(model);
  if (!rates) return bad("unknown model", 400);

  const parts: string[] = [];
  for (const message of messages) {
    const text = messageText(message.content);
    if (text === null) return bad("messages must be text", 400);
    parts.push(text);
  }
  const prompt = parts.join("");
  if (prompt.length > PROMPT_CHAR_CAP) return bad("prompt is too large", 413);
  const maxTokens = cappedTokens(body.maxTokens);
  const reserve = reserveMicroUsd(prompt.length, maxTokens, rates);

  let balance: number;
  try {
    const wallet = await selectRow<{ balance_micro_usd: number }>(
      "compute_wallets",
      `user_id=eq.${encodeURIComponent(userId)}&select=balance_micro_usd`,
    );
    balance = wallet?.balance_micro_usd ?? 0;
  } catch (error) {
    console.error("burst balance read failed:", error);
    return bad("wallet balance could not be read", 503);
  }
  if (balance < MIN_BALANCE_MICRO_USD || balance < reserve) {
    return json(402, { error: "BURST_WALLET_LOW", balanceMicroUsd: balance, minMicroUsd: Math.max(MIN_BALANCE_MICRO_USD, reserve) });
  }

  let remaining: number;
  try {
    remaining = await rpc<number>("debit_wallet", {
      p_user_id: userId,
      p_micro_usd: reserve,
      p_min_balance: 0,
    });
  } catch (error) {
    console.error("burst reserve failed:", error);
    return json(402, { error: "BURST_WALLET_LOW", balanceMicroUsd: balance, minMicroUsd: reserve });
  }

  let upstream: Response;
  try {
    upstream = await fetch("https://openrouter.ai/api/v1/chat/completions", {
      method: "POST",
      headers: {
        authorization: `Bearer ${key}`,
        "content-type": "application/json",
        "http-referer": process.env.APP_ORIGIN || "https://www.ronicos.com",
        "x-title": "Ronic OS Burst Compute",
      },
      body: JSON.stringify({ model, messages, max_tokens: maxTokens }),
    });
  } catch (error) {
    await refundReserve(userId, reserve, error);
    return bad("upstream model call failed", 502);
  }

  const payload = (await upstream.json().catch(() => ({}))) as {
    choices?: { message?: { content?: string } }[];
    usage?: { prompt_tokens?: number; completion_tokens?: number };
    error?: { message?: string };
  };
  const reply = payload.choices?.[0]?.message?.content ?? "";
  const usage = payload.usage;
  const hasUsage = Boolean(usage && (Number.isFinite(usage.prompt_tokens) || Number.isFinite(usage.completion_tokens)));
  if (!upstream.ok || payload.error || (!reply && !hasUsage)) {
    await refundReserve(userId, reserve, payload.error?.message ?? upstream.status);
    return bad(payload.error?.message ?? `upstream model call failed (${upstream.status})`, 502);
  }

  if (!hasUsage) {
    return json(200, {
      reply,
      chargedMicroUsd: reserve,
      balanceMicroUsd: remaining,
    });
  }

  const actual = chargeMicroUsd(usage?.prompt_tokens ?? 0, usage?.completion_tokens ?? 0, rates[0], rates[1]);
  const settled = await settleHold(userId, reserve, remaining, actual);
  if (settled.unpaid) {
    return json(402, {
      error: "BURST_WALLET_LOW",
      chargedMicroUsd: settled.charged,
      balanceMicroUsd: settled.balance,
    });
  }
  return json(200, {
    reply,
    usage: {
      promptTokens: Math.max(0, usage?.prompt_tokens ?? 0),
      completionTokens: Math.max(0, usage?.completion_tokens ?? 0),
    },
    chargedMicroUsd: settled.charged,
    balanceMicroUsd: settled.balance,
  });
}

async function refundReserve(userId: string, reserve: number, reason: unknown): Promise<void> {
  try {
    await rpc("credit_wallet", { p_user_id: userId, p_micro_usd: reserve });
  } catch (error) {
    console.error("burst reserve credit failed:", error, { userId, reserve, reason });
  }
}

async function settleHold(
  userId: string,
  reserve: number,
  remaining: number,
  actual: number,
): Promise<{ charged: number; balance: number; unpaid?: boolean }> {
  if (actual === reserve) return { charged: reserve, balance: remaining };
  if (actual < reserve) {
    try {
      const balance = await rpc<number>("credit_wallet", { p_user_id: userId, p_micro_usd: reserve - actual });
      return { charged: actual, balance };
    } catch (error) {
      console.error("burst refund failed:", error, { userId, reserve, actual });
      return { charged: reserve, balance: remaining };
    }
  }
  try {
    const balance = await rpc<number>("debit_wallet", {
      p_user_id: userId,
      p_micro_usd: actual - reserve,
      p_min_balance: 0,
    });
    return { charged: actual, balance };
  } catch (error) {
    console.error("burst extra debit failed:", error, { userId, reserve, actual });
    return { charged: reserve, balance: remaining, unpaid: true };
  }
}
