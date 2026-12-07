import assert from "node:assert/strict";
import fs from "node:fs";
import test from "node:test";
import {
  CHECKOUT_PRODUCTS,
  accountId,
  chargeMicroUsd,
  checkoutChargeOk,
  checkoutPaid,
  orderFulfillment,
  ratesFor,
  razorpayEventId,
  razorpayOneTime,
  razorpayReceipt,
  stripeSignatureParts,
  subscriptionChange,
} from "../backend/api/_lib/billingRails.ts";

const USER = "11111111-1111-4111-8111-111111111111";

test("pro monthly checkout charges $10 and the plan card shows that price", () => {
  assert.equal(CHECKOUT_PRODUCTS.pro_monthly.usd_cents, 1000);
  assert.equal(CHECKOUT_PRODUCTS.pro_yearly.usd_cents, 12000);
  assert.equal(CHECKOUT_PRODUCTS.founder_pass.usd_cents, 14900);
  const plan = fs.readFileSync(new URL("../src/screens/plan.tsx", import.meta.url), "utf8");
  assert.match(plan, /\$10\/mo/);
  assert.doesNotMatch(plan, /\$14(?!\d)/);
});

test("checkout grants only a paid session", () => {
  assert.equal(checkoutPaid("paid"), true);
  assert.equal(checkoutPaid("no_payment_required"), true);
  assert.equal(checkoutPaid("unpaid"), false);
  assert.equal(checkoutPaid(undefined), false);
});

test("a subscription event without a product does not downgrade an active plan", () => {
  assert.deepEqual(subscriptionChange("customer.subscription.updated", "", "active"), {
    action: "skip",
    note: "subscription event without product metadata — not applied",
  });
  assert.deepEqual(subscriptionChange("customer.subscription.updated", "pro_monthly", "past_due"), {
    action: "apply",
    tier: "pro",
    devices: 3,
    status: "past_due",
  });
  assert.deepEqual(subscriptionChange("customer.subscription.deleted", "", "active"), {
    action: "apply",
    tier: "free",
    devices: 1,
    status: "canceled",
  });
  assert.deepEqual(subscriptionChange("customer.subscription.updated", "pro_yearly", "canceled"), {
    action: "apply",
    tier: "free",
    devices: 1,
    status: "canceled",
  });
  assert.deepEqual(subscriptionChange("customer.subscription.updated", "pro_monthly", "trialing"), {
    action: "skip",
    note: "subscription status is not applied",
  });
  assert.equal(checkoutChargeOk("pro_monthly", 1000, "usd", "usd"), true);
  assert.equal(checkoutChargeOk("pro_monthly", 100, "usd", "usd"), false);
  assert.equal(checkoutChargeOk("founder_pass", 1199900, "INR", "inr"), true);
});

test("razorpay deliveries for one payment do not share an id", () => {
  const header = razorpayEventId("payment.captured", "pay_123", "evt_header_1");
  assert.equal(header, "evt_header_1");
  const authorized = razorpayEventId("payment.authorized", "pay_123", null);
  const captured = razorpayEventId("payment.captured", "pay_123", null);
  assert.notEqual(authorized, captured);
  assert.equal(razorpayEventId("payment.captured", "pay_123", "bad id"), captured);
});

test("order notes fulfill the payment, and a list of notes falls back to the receipt", () => {
  assert.deepEqual(orderFulfillment({ notes: { user_id: USER, product: "founder_pass" }, receipt: "ignored" }), {
    userId: USER,
    product: "founder_pass",
  });
  assert.deepEqual(orderFulfillment({ notes: [], receipt: `ronic:${USER}:founder_pass` }), {
    userId: USER,
    product: "founder_pass",
  });
  assert.equal(orderFulfillment({ notes: { user_id: "not-a-user", product: "founder_pass" } }), null);
  assert.equal(accountId(USER), true);
});

test("a razorpay receipt fits the 40 character limit and pro is not a one-time order", () => {
  const receipt = razorpayReceipt(USER, "founder_pass");
  assert.ok(receipt.length <= 40, receipt);
  assert.equal(razorpayOneTime("founder_pass"), true);
  assert.equal(razorpayOneTime("pro_monthly"), false);
});

test("every stripe v1 signature is kept so a rotated secret can match", () => {
  assert.deepEqual(stripeSignatureParts("t=100,v1=first,v1=second"), { t: "100", v1: ["first", "second"] });
});

test("burst charge is cost plus 20 percent and unknown models have no rate", () => {
  assert.equal(chargeMicroUsd(1_000_000, 0, 0.14, 0.28), 168_000);
  assert.equal(chargeMicroUsd(-10, -5, 0.14, 0.28), 0);
  assert.deepEqual(ratesFor("deepseek/deepseek-chat"), [0.14, 0.28]);
  assert.equal(ratesFor("unknown/model"), null);
});
