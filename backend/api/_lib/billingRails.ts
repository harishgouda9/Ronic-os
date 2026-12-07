// Pure billing decisions. The webhook and checkout call these; tests cover them.

export const PRO_TIERS: Record<string, { tier: string; devices: number }> = {
  pro_monthly: { tier: "pro", devices: 3 },
  pro_yearly: { tier: "pro", devices: 3 },
};

/** What checkout charges. Pro monthly is $10. Yearly stays $120. Razorpay does not sell Pro. */
export const CHECKOUT_PRODUCTS: Record<string, { usd_cents: number; inr_paise: number; name: string }> = {
  founder_pass: { usd_cents: 14900, inr_paise: 1199900, name: "Ronic OS Founder Pass (Lifetime)" },
  pro_monthly: { usd_cents: 1000, inr_paise: 99900, name: "Ronic OS Pro (Monthly)" },
  pro_yearly: { usd_cents: 12000, inr_paise: 999000, name: "Ronic OS Pro (Yearly)" },
};

export const MODEL_RATES_USD_PER_MTOK: Record<string, [number, number]> = {
  "deepseek/deepseek-chat": [0.14, 0.28],
  "deepseek/deepseek-reasoner": [0.55, 2.21],
  "qwen/qwen-2.5-72b-instruct": [0.35, 0.4],
  "amazon/nova-pro-v1": [0.8, 3.2],
  "meta-llama/llama-3.3-70b-instruct": [0.12, 0.3],
};

const MARKUP_NUM = 6;
const MARKUP_DEN = 5;
const ACCOUNT = /^[0-9a-f]{8}-[0-9a-f]{4}-[1-8][0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/i;

export function accountId(value: string): boolean {
  return ACCOUNT.test(value);
}

export function checkoutPaid(status: string | undefined): boolean {
  return status === "paid" || status === "no_payment_required";
}

export type SubscriptionChange =
  | { action: "apply"; tier: string; devices: number; status: string }
  | { action: "skip"; note: string };

/** What a Stripe subscription event may write. A trial, an incomplete checkout, or a pause must not wipe a paid plan. */
export function subscriptionChange(eventType: string, product: string, objectStatus: string | undefined): SubscriptionChange {
  const deleted = eventType === "customer.subscription.deleted";
  const ended = deleted || objectStatus === "canceled" || objectStatus === "unpaid" || objectStatus === "incomplete_expired";
  if (ended) return { action: "apply", tier: "free", devices: 1, status: "canceled" };
  if (objectStatus !== "active" && objectStatus !== "past_due") {
    return { action: "skip", note: "subscription status is not applied" };
  }
  const known = PRO_TIERS[product];
  if (!known) return { action: "skip", note: "subscription event without product metadata — not applied" };
  return { action: "apply", tier: known.tier, devices: known.devices, status: objectStatus };
}

/** Checkout fulfillment must match the price this server charges. */
export function checkoutChargeOk(product: string, amount: unknown, currency: unknown, rail: "usd" | "inr"): boolean {
  const item = CHECKOUT_PRODUCTS[product];
  if (!item || typeof amount !== "number" || !Number.isInteger(amount)) return false;
  const unit = typeof currency === "string" ? currency.toLowerCase() : "";
  if (rail === "usd") return unit === "usd" && amount === item.usd_cents;
  return unit === "inr" && amount === item.inr_paise;
}

/** Prefer Razorpay's per-delivery header so authorized and captured do not share one id. */
export function razorpayEventId(event: string, entityId: string, headerId: string | null): string | null {
  if (headerId && /^[A-Za-z0-9_-]{8,128}$/.test(headerId)) return headerId;
  if (!entityId) return null;
  const id = `${event || "event"}:${entityId}`;
  return /^[A-Za-z0-9_.:-]{1,160}$/.test(id) ? id : null;
}

export function orderFulfillment(order: { receipt?: string; notes?: unknown }): { userId: string; product: string } | null {
  const notes = order.notes;
  if (notes && typeof notes === "object" && !Array.isArray(notes)) {
    const record = notes as Record<string, unknown>;
    const userId = typeof record.user_id === "string" ? record.user_id : "";
    const product = typeof record.product === "string" ? record.product : "";
    if (accountId(userId) && product) return { userId, product };
  }
  const parts = (order.receipt ?? "").split(":");
  if (parts[0] === "ronic" && parts.length >= 3 && accountId(parts[1] ?? "")) {
    return { userId: parts[1], product: parts.slice(2).join(":") };
  }
  return null;
}

/** Razorpay rejects receipts longer than 40 characters. Notes carry the account and product. */
export function razorpayReceipt(userId: string, product: string): string {
  const compact = userId.replace(/-/g, "").slice(0, 16);
  const prefix = product === "founder_pass" ? "fp" : "rn";
  const stamp = Date.now().toString(36);
  return `${prefix}${compact}${stamp}`.slice(0, 40);
}

export function razorpayOneTime(product: string): boolean {
  return product === "founder_pass";
}

/** Every v1 is kept. During a secret rotation Stripe sends one signature per secret, and any one may match. */
export function stripeSignatureParts(header: string): { t: string; v1: string[] } | null {
  let t = "";
  const v1: string[] = [];
  for (const piece of header.split(",")) {
    const eq = piece.indexOf("=");
    if (eq < 0) continue;
    const key = piece.slice(0, eq).trim();
    const value = piece.slice(eq + 1).trim();
    if (key === "t" && value && !t) t = value;
    if (key === "v1" && value) v1.push(value);
  }
  if (!t || v1.length === 0) return null;
  return { t, v1 };
}

export function ratesFor(model: string): [number, number] | null {
  return MODEL_RATES_USD_PER_MTOK[model] ?? null;
}

/** Micro-USD charge at cost + 20%. Tokens and the per-million rate cancel to micro-dollars. */
export function chargeMicroUsd(prompt: number, completion: number, inRate: number, outRate: number): number {
  const promptTokens = Number.isFinite(prompt) && prompt > 0 ? prompt : 0;
  const completionTokens = Number.isFinite(completion) && completion > 0 ? completion : 0;
  const cost = Math.ceil(promptTokens * inRate + completionTokens * outRate);
  return Math.ceil((cost * MARKUP_NUM) / MARKUP_DEN);
}

/** Hold before the upstream call: one token per character, plus the output cap. */
export function reserveMicroUsd(chars: number, maxTokens: number, rates: [number, number]): number {
  const promptTokens = Math.min(Math.max(Math.floor(chars), 1), 200_000);
  const out = Math.min(Math.max(Math.floor(maxTokens), 1), 8192);
  return chargeMicroUsd(promptTokens, out, rates[0], rates[1]);
}
