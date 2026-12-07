import { useEffect, useRef, useState } from "react";
import { safePageUrl } from "../kernel/workspaceChrome";
import { useRonic } from "../store";

type ShopPayload = {
  title?: string;
  url?: string;
  price?: string;
  store?: string;
  why?: string;
  image?: string;
  coupon?: string;
  couponNote?: string;
  checkout?: string;
  note?: string;
};

function text(value: unknown) {
  return typeof value === "string" ? value.trim() : "";
}

function httpsImage(value: string) {
  if (!value.startsWith("https://") || /[\s\u0000-\u001f]/.test(value)) return "";
  return value;
}

export function openShopPage(url: string) {
  const safe = safePageUrl(url);
  if (!safe) return;
  window.dispatchEvent(new CustomEvent("ronic-open-page", { detail: { url: safe } }));
}

export function ShopCard({ stepId, payload }: { stepId: string; payload: Record<string, unknown> }) {
  const run = useRonic((s) => s.run);
  const go = useRonic((s) => s.go);
  const shop = payload as ShopPayload;
  const title = text(shop.title);
  const url = text(shop.url);
  const price = text(shop.price);
  const store = text(shop.store);
  const why = text(shop.why);
  const coupon = text(shop.coupon);
  const couponNote = text(shop.couponNote) || "No public coupon code found.";
  const checkout = text(shop.checkout) || "idle";
  const note = text(shop.note);
  const page = safePageUrl(url) ?? "";
  const [photo, setPhoto] = useState(() => httpsImage(text(shop.image)));
  const [busy, setBusy] = useState(false);
  const seenRef = useRef(checkout);

  useEffect(() => {
    setPhoto(httpsImage(text(shop.image)));
  }, [shop.image]);

  useEffect(() => {
    if (seenRef.current === checkout) return;
    seenRef.current = checkout;
    if ((checkout === "approved" || checkout === "self_pay") && page) openShopPage(page);
    if (checkout === "add_payment") go("wallet");
  }, [checkout, page, go, seenRef]);

  async function choose(decision: string) {
    setBusy(true);
    try {
      await run("shop_decide", { stepId, decision });
    } finally {
      setBusy(false);
    }
  }

  return (
    <div className="stack shop-card">
      <div className="shop-row">
        {photo ? <img className="shop-photo" src={photo} alt="" onError={() => setPhoto("")} /> : null}
        <div className="stack">
          <strong>{title || "Product"}</strong>
          <span className="shop-price">{[price, store].filter(Boolean).join(" · ")}</span>
          {why ? <p>{why}</p> : null}
          {page ? <button type="button" className="shop-link" onClick={() => openShopPage(page)}>{page}</button> : null}
        </div>
      </div>
      {coupon ? (
        <p>Coupon <strong className="mono">{coupon}</strong>. {couponNote}</p>
      ) : (
        <p className="faint">{couponNote}</p>
      )}
      {note ? <p>{note}</p> : null}
      <div className="row-actions">
        {page ? <button type="button" className="btn small" onClick={() => openShopPage(page)}>Open in Ronic browser</button> : null}
        {checkout === "idle" ? <button type="button" className="btn small" disabled={busy} onClick={() => void choose("ask")}>Buy this for me</button> : null}
        {checkout === "pending" ? (
          <>
            <button type="button" className="btn small" disabled={busy} onClick={() => void choose("approve")}>Approve purchase</button>
            <button type="button" className="btn ghost small" disabled={busy} onClick={() => void choose("decline")}>Not now</button>
          </>
        ) : null}
        {checkout === "needs_payment" ? (
          <>
            <button type="button" className="btn small" disabled={busy} onClick={() => void choose("card")}>Card</button>
            <button type="button" className="btn small" disabled={busy} onClick={() => void choose("upi")}>UPI</button>
            <button type="button" className="btn small" disabled={busy} onClick={() => void choose("stripe")}>Stripe</button>
            <button type="button" className="btn small" disabled={busy} onClick={() => void choose("paypal")}>PayPal on the shop page</button>
            <button type="button" className="btn ghost small" disabled={busy} onClick={() => void choose("self_pay")}>I'll pay on the shop page</button>
          </>
        ) : null}
        {checkout === "add_payment" ? (
          <>
            <button type="button" className="btn small" disabled={busy} onClick={() => void choose("approve")}>I connected it</button>
            <button type="button" className="btn ghost small" disabled={busy} onClick={() => void choose("self_pay")}>I'll pay on the shop page</button>
          </>
        ) : null}
      </div>
    </div>
  );
}
