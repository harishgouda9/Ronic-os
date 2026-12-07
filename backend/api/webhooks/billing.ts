// POST /api/webhooks/billing — dual-gateway fulfillment (Stripe USD + Razorpay INR/UPI).
//
// Rails:
//   A. Stripe:   $10/mo + $120/yr Pro subscriptions, $149 one-time Founder Pass
//   B. Razorpay: ₹11,999 Founder Pass (one-time). Pro is card-only; a UPI order
//      for Pro is refunded and does not grant a lifetime seat.
//
// Every request is signature-verified against the raw body before anything
// mutates. The event is claimed first. A thrown fulfill releases that claim
// so the provider can retry. A returned note stays claimed.

import { createHmac } from "node:crypto";
import {
  PRO_TIERS,
  accountId,
  checkoutChargeOk,
  checkoutPaid,
  orderFulfillment,
  razorpayEventId,
  stripeSignatureParts,
  subscriptionChange,
} from "../_lib/billingRails.js";
import { bad, json, readRawBody, safeEqualHex } from "../_lib/http.js";
import { claimBillingEvent, releaseBillingEvent, rpc, serviceConfigured } from "../_lib/supabase.js";

type StripeEvent = {
  id?: string;
  type?: string;
  data?: {
    object?: {
      id?: string;
      customer?: string;
      subscription?: string;
      status?: string;
      metadata?: Record<string, string>;
      payment_status?: string;
      amount_total?: number;
      currency?: string;
    };
  };
};

type RazorpayEvent = {
  event?: string;
  payload?: {
    payment?: { entity?: { id?: string; order_id?: string; status?: string } };
    subscription?: { entity?: { id?: string; status?: string; notes?: Record<string, string> | unknown[] } };
  };
};

function verifyStripe(raw: string, header: string | null): boolean {
  if (!header) return false;
  const parts = stripeSignatureParts(header);
  if (!parts) return false;
  const age = Math.abs(Date.now() / 1000 - Number(parts.t));
  if (!Number.isFinite(age) || age > 300) return false;
  const secret = process.env.STRIPE_WEBHOOK_SECRET ?? "";
  if (!secret) return false;
  const digest = createHmac("sha256", secret).update(`${parts.t}.${raw}`).digest("hex");
  return parts.v1.some((signature) => safeEqualHex(digest, signature));
}

function verifyRazorpay(raw: string, header: string | null): boolean {
  const secret = process.env.RAZORPAY_WEBHOOK_SECRET ?? "";
  if (!header || !secret) return false;
  const digest = createHmac("sha256", secret).update(raw).digest("hex");
  return safeEqualHex(digest, header);
}

async function claimFounder(userId: string): Promise<string> {
  if (!accountId(userId)) return "user id is not an account id";
  try {
    const badge = await rpc<number>("claim_founder_pass", { p_user_id: userId });
    return `founder pass claimed, badge #${badge}`;
  } catch (error) {
    const message = error instanceof Error ? error.message : "";
    if (/FOUNDER_ALREADY_OWNED/.test(message)) {
      console.error("founder pass already owned — refund this charge", { userId });
      return "founder pass already owned — refund this charge";
    }
    if (/FOUNDER_POOL_EXHAUSTED/.test(message)) {
      console.error("founder pool exhausted — refund this charge", { userId });
      return "FOUNDER_POOL_EXHAUSTED — refund this charge";
    }
    throw error;
  }
}

async function activatePro(userId: string, product: string): Promise<string> {
  if (!accountId(userId) || !PRO_TIERS[product]) return "pro activation missing account or product";
  const plan = PRO_TIERS[product];
  await rpc("activate_subscription", {
    p_user_id: userId,
    p_tier: plan.tier,
    p_max_devices: plan.devices,
    p_status: "active",
  });
  return `${product} activated`;
}

async function fulfillStripe(event: StripeEvent): Promise<string> {
  const object = event.data?.object ?? {};
  const userId = object.metadata?.user_id ?? "";
  const product = object.metadata?.product ?? "";
  const paidSession = event.type === "checkout.session.completed" || event.type === "checkout.session.async_payment_succeeded";
  if (paidSession) {
    if (!userId) return "no user_id in metadata — session created outside Ronic checkout";
    if (event.type === "checkout.session.completed" && !checkoutPaid(object.payment_status)) {
      return "checkout completed before payment";
    }
    if (!checkoutChargeOk(product, object.amount_total, object.currency, "usd")) {
      return "checkout amount does not match the product";
    }
    if (product === "founder_pass") return claimFounder(userId);
    if (PRO_TIERS[product]) return activatePro(userId, product);
    return `ignored product ${product || "none"}`;
  }

  if (event.type === "customer.subscription.updated" || event.type === "customer.subscription.deleted") {
    if (!accountId(userId)) return "subscription without a user id";
    const change = subscriptionChange(event.type, product, object.status);
    if (change.action === "skip") return change.note;
    await rpc("activate_subscription", {
      p_user_id: userId,
      p_tier: change.tier,
      p_max_devices: change.devices,
      p_status: change.status,
    });
    return `subscription ${change.status}`;
  }

  return `ignored ${event.type ?? "unknown"}`;
}

async function fulfillRazorpay(event: RazorpayEvent): Promise<string> {
  const kind = event.event ?? "";

  if (kind === "payment.captured") {
    const payment = event.payload?.payment?.entity;
    if (!payment?.order_id) return "payment without order id";
    const res = await fetch(`https://api.razorpay.com/v1/orders/${encodeURIComponent(payment.order_id)}`, {
      headers: {
        authorization: `Basic ${Buffer.from(`${process.env.RAZORPAY_KEY_ID}:${process.env.RAZORPAY_KEY_SECRET}`).toString("base64")}`,
      },
    });
    if (!res.ok) throw new Error(`order lookup failed (${res.status})`);
    const order = (await res.json()) as { receipt?: string; notes?: unknown; status?: string; amount?: number; currency?: string };
    const fulfilled = orderFulfillment(order);
    if (!fulfilled) return "order is not a Ronic order";
    const { userId, product } = fulfilled;
    if (order.status !== "paid") return "order is not paid";
    if (!checkoutChargeOk(product, order.amount, order.currency, "inr")) return "order amount does not match the product";

    if (product === "founder_pass") return claimFounder(userId);
    if (PRO_TIERS[product]) {
      console.error("razorpay one-time captured a pro product — refund, do not grant lifetime", { userId, product });
      return "razorpay pro order is not a subscription — refund this charge";
    }
    return `unknown product ${product}`;
  }

  if (kind === "subscription.charged") {
    const sub = event.payload?.subscription?.entity;
    const notes = sub?.notes;
    const userId = notes && !Array.isArray(notes) ? notes.user_id ?? "" : "";
    const product = notes && !Array.isArray(notes) && typeof notes.product === "string" ? notes.product : "";
    if (!accountId(userId)) return "subscription without user_id note";
    if (!PRO_TIERS[product]) return "subscription product is not pro";
    return activatePro(userId, product);
  }

  if (kind === "subscription.cancelled" || kind === "subscription.canceled" || kind === "subscription.completed" || kind === "subscription.halted") {
    const sub = event.payload?.subscription?.entity;
    const notes = sub?.notes;
    const userId = notes && !Array.isArray(notes) ? notes.user_id ?? "" : "";
    if (!accountId(userId)) return "subscription without user_id note";
    await rpc("activate_subscription", { p_user_id: userId, p_tier: "free", p_max_devices: 1, p_status: "canceled" });
    return "subscription canceled";
  }

  return `ignored ${kind}`;
}

export async function POST(request: Request): Promise<Response> {
  if (request.method !== "POST") return bad("POST only", 405);
  if (!serviceConfigured()) return bad("supabase service role not configured", 503);

  const raw = await readRawBody(request);

  let stripeSignature = null;
  let razorpaySignature = null;
  try {
    stripeSignature = request.headers.get("stripe-signature");
    razorpaySignature = request.headers.get("x-razorpay-signature");
  } catch {
    return bad("unreadable headers");
  }

  let claimed: { provider: string; eventId: string } | null = null;
  try {
    if (stripeSignature !== null && stripeSignature) {
      if (!verifyStripe(raw, stripeSignature)) return bad("invalid stripe signature", 400);
      const event = JSON.parse(raw) as StripeEvent;
      if (!event.id || !/^[A-Za-z0-9_.:-]{1,200}$/.test(event.id)) return bad("stripe event without id");
      if (!(await claimBillingEvent("stripe", event.id))) return json(200, { replayed: true });
      claimed = { provider: "stripe", eventId: event.id };
      const note = await fulfillStripe(event);
      return json(200, { handled: true, note });
    }

    if (razorpaySignature !== null && razorpaySignature) {
      if (!verifyRazorpay(raw, razorpaySignature)) return bad("invalid razorpay signature", 400);
      const event = JSON.parse(raw) as RazorpayEvent;
      const entityId = event.payload?.payment?.entity?.id ?? event.payload?.subscription?.entity?.id ?? "";
      const eventId = razorpayEventId(event.event ?? "", entityId, request.headers.get("x-razorpay-event-id"));
      if (!eventId) return bad("razorpay event without id");
      if (!(await claimBillingEvent("razorpay", eventId))) return json(200, { replayed: true });
      claimed = { provider: "razorpay", eventId };
      const note = await fulfillRazorpay(event);
      return json(200, { handled: true, note });
    }

    return bad("no recognized gateway signature header", 400);
  } catch (error) {
    if (claimed) await releaseBillingEvent(claimed.provider, claimed.eventId);
    console.error("billing webhook failed:", error);
    return bad(error instanceof Error ? error.message : "webhook failed", 500);
  }
}
