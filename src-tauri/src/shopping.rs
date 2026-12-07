//! A few product cards for a shopping ask. Each card carries the picture, the
//! page, and any coupon that was actually on a public page. Approving a purchase
//! does not charge a card or place the order.

use crate::AppState;
use rusqlite::{params, Connection};
use serde_json::{json, Value};

pub const CONTRACT: &str = "SHOPPING: This is a purchase or a shopping request. Do not answer with a comparison table.\n\
1. Call web_search for the item, the budget, and the sale.\n\
2. Choose 3 different products that fit the budget. Prefer a real product page, a visible price at or under the budget, and a current discount. If they said buy this one, choose that one product.\n\
3. Call shop_pick once with products set to those items. Each item needs title, url (the product page, not a search page), price, and image when the evidence has one. currency, store, why (one sentence), and coupon are optional. coupon only when a source shows the actual code. Never invent a price, an image, a url, or a coupon.\n\
4. The chat shows one card per product, with the picture and a link that opens inside the Ronic browser. Your reply is one short sentence. No table.\n\
5. The user buys from the card they want. Call shop_checkout only after they choose one. Do not say you placed the order or charged a card. This app does not charge a card, send UPI, or place the shop order. If they refuse to add a payment method, call shop_checkout with decision self_pay so the shop page opens and they can pay there.";

pub const EVIDENCE_CONTRACT: &str = "\nSHOPPING CONTRACT — do this now. Do not write the user-facing answer yet.\n\
1. Pick 3 different products that fit the request and the budget. Ignore search-result pages. If they said buy this one, pick that one.\n\
2. Call shop_pick once with products set to those items. url is the product page. price is the number you actually saw. image is an https image from the evidence, or empty. coupon is a code you actually saw, or empty.\n\
3. Do not write a table.\n";

const PICKED_CLOSE: &str = "The product cards are already in the chat. Each has its picture and its link. Reply with one short sentence. Do not add a table or a price list. Do not say an order was placed or a card was charged.";
const NO_TABLE_CLOSE: &str = "Reply in one or two sentences. Do not write a table. Do not say an order was placed or a card was charged.";
const NUDGE: &str = "[SHOPPING] Do not send a product table. Call web_search if you have not searched yet, then call shop_pick once with products set to 3 different product pages at or under the budget. Each needs title, url, price, and image. Do not invent a price, an image, or a coupon.";
const MORE: &str = "[SHOPPING] One card is not enough. Call shop_pick again with products set to the other product pages at or under the budget. Show 3 options, 4 at most. Each card needs its own picture and product link. Do not write a table.";
const OPTION_CAP: usize = 4;

#[derive(Debug, PartialEq)]
pub struct Outcome {
    pub status: &'static str,
    pub note: String,
}

pub fn is_shopping(text: &str) -> bool {
    let folded = text.replace('₹', " rupee ");
    let words = words(&folded);
    let has = |word: &str| words.iter().any(|item| item == word);
    let any = |list: &[&str]| list.iter().any(|word| has(word));
    let buy = any(&["buy", "purchase", "shop", "shopping", "checkout"]);
    let deal = any(&["coupon", "discount", "sale", "deal", "deals", "cheapest"]) || (has("black") && has("friday")) || (has("cyber") && has("monday"));
    let product = any(&[
        "shirt", "tshirt", "shoe", "shoes", "dress", "jeans", "laptop", "phone", "headphone", "headphones", "watch", "bag", "saree", "kurta", "jacket", "hoodie", "pant", "pants", "trouser", "trousers", "product", "products",
    ]);
    let money = any(&["rupee", "rupees", "inr", "rs", "budget"]) || has("under") || has("below");
    let priced = text.contains('₹') || text.contains('$') || any(&["rupee", "rupees", "inr", "rs", "usd", "dollar", "dollars"]);
    let seek = any(&["search", "find", "looking", "recommend", "suggest"]);
    let store = any(&["flipkart", "amazon", "myntra", "ajio", "decathlon", "ebay", "etsy", "walmart", "nykaa", "meesho", "snapdeal"]);
    buy || (product && (money || deal || store)) || (store && (money || deal)) || (deal && money) || (seek && priced)
}

pub fn asks_to_buy(text: &str) -> bool {
    let lower = text.to_lowercase();
    if lower.contains("behalf") || lower.contains("buy it") || lower.contains("buy this") || lower.contains("buy that") {
        return true;
    }
    words(text).iter().any(|word| matches!(word.as_str(), "buy" | "purchase" | "checkout"))
}

pub fn strip_product_table(user: &str, _picked: bool, text: &str) -> String {
    if !is_shopping(user) || !text.contains('|') {
        return text.to_string();
    }
    let kept: Vec<&str> = text.lines().filter(|line| line.matches('|').count() < 2).collect();
    let cleaned = kept.join("\n").trim().to_string();
    if cleaned.is_empty() {
        "I could not lock product cards from those listings. Ask again and I will pick a few.".into()
    } else {
        cleaned
    }
}

pub fn shop_close(user: &str, picked: bool) -> Option<&'static str> {
    if !is_shopping(user) {
        return None;
    }
    Some(if picked { PICKED_CLOSE } else { NO_TABLE_CLOSE })
}

pub fn option_goal(text: &str) -> u8 {
    let lower = text.to_lowercase();
    if lower.contains("buy it") || lower.contains("buy this") || lower.contains("buy that") || lower.contains("this one") || lower.contains("that one") { 1 } else { 3 }
}

pub fn nudge(user: &str, picks: u8, nudges: &mut u8) -> Option<String> {
    if *nudges >= 1 || !is_shopping(user) || picks >= option_goal(user) {
        return None;
    }
    *nudges += 1;
    Some(if picks == 0 { NUDGE } else { MORE }.to_string())
}

pub fn budget_cap(text: &str) -> Option<f64> {
    let lower = text.to_lowercase().replace('₹', " rs ");
    const MARKS: &[&str] = &["less than ", "under ", "below ", "within ", "up to ", "upto ", "max ", "budget of ", "budget "];
    let mut found: Option<(usize, f64)> = None;
    for mark in MARKS {
        if let Some(at) = lower.find(mark) {
            if let Some(amount) = leading_amount(&lower[at + mark.len()..]) {
                if found.map(|(pos, _)| at < pos).unwrap_or(true) {
                    found = Some((at, amount));
                }
            }
        }
    }
    found.map(|(_, amount)| amount)
}

pub fn price_amount(text: &str) -> Option<f64> {
    leading_amount(&text.to_lowercase().replace('₹', " rs ").replace('$', " "))
}

pub fn known_decision(decision: &str) -> bool {
    matches!(decision, "ask" | "approve" | "decline" | "card" | "upi" | "stripe" | "paypal" | "self_pay")
}

/// The model may ask for approval, or open the shop page after the user has
/// already approved and then refused to add a payment method. It cannot approve.
pub fn model_checkout(current: &str, raw: &str) -> &'static str {
    let current = if current.is_empty() { "idle" } else { current };
    if raw.trim() == "self_pay" && matches!(current, "needs_payment" | "add_payment") { "self_pay" } else { "ask" }
}

/// `rails` are active payment accounts: `card`, `stripe`, `razorpay`. PayPal is
/// never one of them. A connected rail still does not charge the shop.
pub fn apply_decision(current: &str, decision: &str, rails: &[String]) -> Result<Outcome, String> {
    let current = if current.is_empty() { "idle" } else { current };
    let decision = decision.trim();
    if !known_decision(decision) {
        return Err("That purchase step does not take this choice.".into());
    }
    match (current, decision) {
        ("idle", "decline") => Ok(Outcome { status: "declined", note: "You declined. Nothing was purchased.".into() }),
        ("idle", _) => Ok(Outcome { status: "pending", note: "Approve this purchase before any payment step. Nothing is charged yet.".into() }),
        ("pending", "ask") => Ok(Outcome { status: "pending", note: "Approve this purchase before any payment step. Nothing is charged yet.".into() }),
        ("pending", "approve") if rails.is_empty() => Ok(Outcome {
            status: "needs_payment",
            note: "Approved. No card, UPI, or Stripe account is connected. Choose card, UPI, Stripe, or PayPal, or pay on the shop page. Nothing is charged from here.".into(),
        }),
        ("pending", "approve") => Ok(Outcome {
            status: "approved",
            note: "Approved. No charge was sent and no order was placed. The shop page opens in the Ronic browser so you can pay there.".into(),
        }),
        ("pending", "decline") => Ok(Outcome { status: "declined", note: "You declined. Nothing was purchased.".into() }),
        ("needs_payment", "ask") => Ok(Outcome {
            status: "needs_payment",
            note: "Still waiting on a payment choice: card, UPI, Stripe, PayPal, or pay on the shop page. Nothing is charged from here.".into(),
        }),
        ("needs_payment" | "add_payment", "card" | "upi" | "stripe") => method_choice(decision, rails),
        ("needs_payment" | "add_payment", "paypal" | "self_pay" | "decline") => Ok(Outcome {
            status: "self_pay",
            note: "The shop page opens in the Ronic browser. Pay there yourself. Nothing was charged.".into(),
        }),
        ("add_payment", "approve" | "ask") if rails.is_empty() => Ok(Outcome {
            status: "needs_payment",
            note: "No card, UPI, or Stripe account is connected yet. Choose one, or pay on the shop page.".into(),
        }),
        ("add_payment", "approve" | "ask") => Ok(Outcome {
            status: "approved",
            note: "A payment account is connected. No charge was sent and no order was placed. The shop page opens in the Ronic browser so you can pay there.".into(),
        }),
        ("approved" | "declined" | "self_pay", _) => Err("That purchase step is already settled.".into()),
        _ => Err("That purchase step does not take this choice.".into()),
    }
}

pub fn payment_rails(conn: &Connection) -> Vec<String> {
    let mut stmt = match conn.prepare("SELECT chain FROM connected_wallets WHERE status = 'active'") {
        Ok(stmt) => stmt,
        Err(_) => return Vec::new(),
    };
    let rows = stmt.query_map([], |row| row.get::<_, String>(0));
    match rows {
        Ok(rows) => rows.filter_map(|row| row.ok()).filter(|chain| matches!(chain.as_str(), "stripe" | "card" | "razorpay")).collect(),
        Err(_) => Vec::new(),
    }
}

pub fn present(state: &AppState, thread_id: &str, args: &Value) -> (String, Value, String) {
    let user = latest_user(state, thread_id);
    let items = offer_items(args);
    let mut hosts: Vec<(String, String)> = Vec::new();
    match push_offers(&user, &items, |url| page_for(url, &mut hosts)) {
        Ok(cards) => {
            let text = offer_text(&user, cards.len());
            ("shop_pick".into(), json!({ "cards": cards }), text)
        }
        Err(error) => fail(error),
    }
}

fn offer_items(args: &Value) -> Vec<Value> {
    let mut items = Vec::new();
    if let Some(list) = args.get("products").and_then(|value| value.as_array()) {
        for item in list {
            if item.is_object() {
                items.push(item.clone());
            }
        }
    }
    if items.is_empty() {
        items.push(args.clone());
    }
    items
}

pub fn push_offers(user: &str, items: &[Value], mut page_of: impl FnMut(&str) -> (String, String)) -> Result<Vec<Value>, String> {
    let mut cards = Vec::new();
    let mut seen = Vec::new();
    let mut last = String::new();
    for item in items {
        if cards.len() >= OPTION_CAP {
            break;
        }
        let url = match product_url(&arg(item, "url")) {
            Ok(url) => url,
            Err(error) => {
                last = error;
                continue;
            }
        };
        if seen.iter().any(|saved| saved == &url) {
            continue;
        }
        if arg(item, "title").trim().is_empty() || arg(item, "price").trim().is_empty() {
            last = "shop_pick needs a title, a product page, and a price.".into();
            continue;
        }
        if let (Some(cap), Some(amount)) = (budget_cap(user), price_amount(&arg(item, "price"))) {
            if same_money(user, &arg(item, "price")) && amount > cap + 0.009 {
                last = format!("That price is over the budget of {cap:.0}. Keep the items at or under the budget.");
                continue;
            }
        }
        let (page, extra) = page_of(&url);
        match assemble(user, &arg(item, "title"), &url, &arg(item, "price"), &arg(item, "currency"), &arg(item, "image"), &arg(item, "store"), &arg(item, "why"), &page, &extra) {
            Ok(card) => {
                seen.push(url);
                cards.push(card);
            }
            Err(error) => last = error,
        }
    }
    if cards.is_empty() { Err(if last.is_empty() { "shop_pick needs a title, a product page, and a price.".into() } else { last }) } else { Ok(cards) }
}

fn page_for(url: &str, hosts: &mut Vec<(String, String)>) -> (String, String) {
    if let Ok(parsed) = url::Url::parse(url) {
        if crate::computer::inspect_target_blocked(&parsed) {
            return (String::new(), String::new());
        }
    }
    let page = crate::research::fetch_html(url).unwrap_or_default();
    if !coupon_in(&page).is_empty() {
        return (page, String::new());
    }
    let host = store_host(url);
    if let Some((_, text)) = hosts.iter().find(|(name, _)| name == &host) {
        return (page, text.clone());
    }
    let text = crate::research::public_snippets(&format!("{host} coupon code"));
    hosts.push((host, text.clone()));
    (page, text)
}

fn offer_text(user: &str, count: usize) -> String {
    if option_goal(user) == 1 {
        return "The product card is in the chat with the picture and the link. Call shop_checkout so they can approve. Do not say the order was placed.".into();
    }
    let mut text = if count == 1 {
        "Only one product card is in the chat. Call shop_pick again with products set to the other product pages under the budget. Show 3 options.".to_string()
    } else {
        format!("{count} product cards are in the chat. Each has its picture and a link that opens in the Ronic browser. Reply with one short sentence. Do not write a table.")
    };
    if asks_to_buy(user) {
        text.push_str(" Each card has Buy this for me. Do not check out until they choose one. Do not say an order was placed.");
    }
    text
}

pub fn raise_checkout(state: &AppState, thread_id: &str, args: &Value) -> (String, Value, String) {
    let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
    let row = conn.query_row(
        "SELECT id, action_payload_json FROM execution_steps WHERE thread_id=?1 AND action_type='shop_pick' ORDER BY created_at DESC LIMIT 1",
        params![thread_id],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
    );
    let (id, raw) = match row {
        Ok(row) => row,
        Err(_) => return fail("Call shop_pick first with the one item. Then shop_checkout."),
    };
    let current = serde_json::from_str::<Value>(&raw).ok().and_then(|value| value.get("checkout").and_then(|item| item.as_str()).map(str::to_string)).unwrap_or_else(|| "idle".into());
    let decision = model_checkout(&current, &arg(args, "decision"));
    match write_decision(&conn, &id, &raw, decision) {
        Ok(note) => ("message".into(), json!({ "stepId": id }), format!("{note} Do not say an order was placed or a card was charged.")),
        Err(error) => fail(error),
    }
}

pub fn write_decision(conn: &Connection, step_id: &str, raw: &str, decision: &str) -> Result<String, String> {
    let mut payload: Value = serde_json::from_str(raw).unwrap_or_else(|_| json!({}));
    let current = payload.get("checkout").and_then(|value| value.as_str()).unwrap_or("idle");
    let rails = payment_rails(conn);
    let outcome = apply_decision(current, decision, &rails)?;
    payload["checkout"] = json!(outcome.status);
    payload["note"] = json!(outcome.note);
    payload["rails"] = json!(rails);
    conn.execute("UPDATE execution_steps SET action_payload_json=?1 WHERE id=?2", params![payload.to_string(), step_id]).map_err(|error| error.to_string())?;
    Ok(outcome.note)
}

pub fn assemble(user: &str, title: &str, url: &str, price: &str, currency: &str, image: &str, store: &str, why: &str, page_html: &str, extra_text: &str) -> Result<Value, String> {
    let title = clip(title.trim(), 160);
    if title.is_empty() {
        return Err("shop_pick needs a title and a product page.".into());
    }
    let url = product_url(url)?;
    let price = clip(price.trim(), 40);
    if price.is_empty() {
        return Err("shop_pick needs the price you actually saw.".into());
    }
    if let (Some(cap), Some(amount)) = (budget_cap(user), price_amount(&price)) {
        if same_money(user, &price) && amount > cap + 0.009 {
            return Err(format!("That price is over the budget of {cap:.0}. Call shop_pick again with one item at or under the budget."));
        }
    }
    let currency = currency_label(currency, &price, user);
    let shown = price_label(&price, &currency);
    let from_page = og_image(page_html, &url);
    let image = if !from_page.is_empty() {
        from_page
    } else if page_html.is_empty() {
        https_image(image)
    } else if page_html.contains(image.trim()) {
        https_image(image)
    } else {
        String::new()
    };
    let coupon = {
        let on_page = coupon_in(page_html);
        if !on_page.is_empty() { on_page } else { coupon_in(extra_text) }
    };
    let coupon_note = if coupon.is_empty() {
        "No public coupon code found."
    } else if page_html.to_ascii_uppercase().contains(&coupon) {
        "Public code seen on the product page. The shop may still reject it."
    } else {
        "Public code seen in a listing. The shop may still reject it."
    };
    let store = {
        let given = clip(store.trim(), 60);
        if given.is_empty() { store_host(&url) } else { given }
    };
    let why = {
        let given = clip(why.trim(), 240);
        if given.is_empty() { "Best fit for the budget.".into() } else { given }
    };
    Ok(json!({
        "title": title,
        "url": url,
        "price": shown,
        "currency": currency,
        "image": image,
        "store": store,
        "why": why,
        "coupon": coupon,
        "couponNote": coupon_note,
        "checkout": "idle",
        "note": "",
        "rails": [],
    }))
}

pub fn product_url(raw: &str) -> Result<String, String> {
    let parsed = url::Url::parse(raw.trim()).map_err(|_| "shop_pick needs an https product page.".to_string())?;
    if parsed.scheme() != "https" || parsed.host_str().is_none() || !parsed.username().is_empty() || blocked_shop_host(&parsed) {
        return Err("shop_pick needs an https product page.".into());
    }
    let path = parsed.path().trim_end_matches('/');
    if path.is_empty() {
        return Err("That is a store home page. Call shop_pick with the product page.".into());
    }
    if listing_page(&parsed) {
        return Err("That is a search page. Call shop_pick with the product page itself.".into());
    }
    Ok(parsed.to_string())
}

pub fn og_image(html: &str, page: &str) -> String {
    let lower = html.to_ascii_lowercase();
    let needle = "og:image";
    let mut start = 0;
    while let Some(rel) = lower[start..].find(needle) {
        let at = start + rel;
        let from = at.saturating_sub(120);
        let to = (at + needle.len() + 500).min(html.len());
        if let Some(value) = attr_value(&html[from..to], "content") {
            let image = page_image(page, value);
            if !image.is_empty() {
                return image;
            }
        }
        start = at + needle.len();
    }
    String::new()
}

fn page_image(page: &str, raw: &str) -> String {
    let raw = decode_basic(raw.trim());
    let direct = https_image(&raw);
    if !direct.is_empty() {
        return direct;
    }
    let promoted = raw.strip_prefix("//").map(|rest| format!("https://{rest}")).unwrap_or_else(|| raw.clone());
    let direct = https_image(&promoted);
    if !direct.is_empty() {
        return direct;
    }
    let Ok(base) = url::Url::parse(page) else { return String::new() };
    base.join(&raw).ok().map(|joined| https_image(joined.as_str())).unwrap_or_default()
}

fn decode_basic(text: &str) -> String {
    text.replace("&amp;", "&").replace("&#38;", "&").replace("&quot;", "\"").replace("&#39;", "'")
}

pub fn coupon_in(text: &str) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lower = text.to_ascii_lowercase();
    const LEADS: &[&str] = &["coupon code", "promo code", "promocode", "discount code", "voucher code", "use code", "apply code", "code:"];
    let mut best_at = usize::MAX;
    let mut found = String::new();
    for lead in LEADS {
        let mut from = 0;
        while let Some(rel) = lower[from..].find(lead) {
            let lead_at = from + rel;
            let bounded = lead_at == 0 || !lower.as_bytes()[lead_at - 1].is_ascii_alphabetic();
            let at = lead_at + lead.len();
            if bounded {
                if let Some(token) = token_after(&text[at.min(text.len())..]) {
                    if at < best_at {
                        best_at = at;
                        found = token;
                    }
                }
            }
            from = from + rel + lead.len();
            if from >= lower.len() {
                break;
            }
        }
    }
    found
}

fn method_choice(decision: &str, rails: &[String]) -> Result<Outcome, String> {
    let name = match decision {
        "card" => "Card",
        "upi" => "UPI",
        "stripe" => "Stripe",
        _ => "Payment",
    };
    if method_connected(decision, rails) {
        return Ok(Outcome {
            status: "approved",
            note: format!("{name} is connected. No charge was sent and no order was placed. The shop page opens in the Ronic browser so you can pay there."),
        });
    }
    let where_to = match decision {
        "upi" => "UPI is Razorpay on the wallet screen.",
        "stripe" => "Stripe is on the wallet screen.",
        _ => "A card is added on the wallet screen.",
    };
    Ok(Outcome {
        status: "add_payment",
        note: format!("{where_to} This app does not charge it. After it is connected, confirm here, or pay on the shop page yourself."),
    })
}

fn method_connected(decision: &str, rails: &[String]) -> bool {
    let chain = match decision {
        "card" => "card",
        "stripe" => "stripe",
        "upi" => "razorpay",
        _ => return false,
    };
    rails.iter().any(|rail| rail == chain)
}

fn listing_page(url: &url::Url) -> bool {
    let host = url.host_str().unwrap_or("").trim_start_matches("www.").to_ascii_lowercase();
    const HOSTS: &[&str] = &["google.com", "bing.com", "duckduckgo.com", "news.google.com", "search.yahoo.com"];
    if HOSTS.iter().any(|item| host == *item || host.ends_with(&format!(".{item}"))) {
        return true;
    }
    let path = url.path().to_ascii_lowercase();
    path == "/search" || path.starts_with("/search/") || path == "/s" || path.starts_with("/s/")
}

fn store_host(url: &str) -> String {
    url::Url::parse(url).ok().and_then(|parsed| parsed.host_str().map(|host| host.trim_start_matches("www.").to_string())).unwrap_or_default()
}

fn currency_label(given: &str, price: &str, user: &str) -> String {
    let given = given.trim();
    if !given.is_empty() {
        return clip(given, 12);
    }
    if is_usd(price) {
        "USD".into()
    } else if is_inr(price) || is_inr(user) {
        "INR".into()
    } else {
        String::new()
    }
}

fn price_label(price: &str, currency: &str) -> String {
    if currency == "INR" && !price.contains('₹') && !is_inr(price) {
        format!("₹{price}")
    } else {
        price.to_string()
    }
}

fn same_money(user: &str, price: &str) -> bool {
    let user_inr = is_inr(user);
    let user_usd = is_usd(user);
    let price_inr = is_inr(price);
    let price_usd = is_usd(price);
    if user_inr && !user_usd && price_usd && !price_inr {
        return false;
    }
    if user_usd && !user_inr && price_inr && !price_usd {
        return false;
    }
    true
}

fn is_inr(text: &str) -> bool {
    text.contains('₹') || words(text).iter().any(|word| matches!(word.as_str(), "rupee" | "rupees" | "inr" | "rs"))
}

fn blocked_shop_host(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => private_shop_ip(std::net::IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => private_shop_ip(std::net::IpAddr::V6(ip)),
        Some(url::Host::Domain(domain)) => {
            let host = domain.trim_end_matches('.').to_ascii_lowercase();
            host.is_empty()
                || host == "localhost"
                || host.ends_with(".local")
                || host.ends_with(".internal")
                || host == "metadata.google.internal"
                || host.ends_with(".metadata.google.internal")
        }
        None => true,
    }
}

fn private_shop_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => ip.is_private() || ip.is_loopback() || ip.is_link_local() || ip.is_unspecified() || ip.is_multicast() || ip.is_broadcast(),
        std::net::IpAddr::V6(ip) => ip.is_loopback() || ip.is_unspecified() || ip.is_multicast(),
    }
}

fn is_usd(text: &str) -> bool {
    let lower = text.to_lowercase();
    text.contains('$') || lower.contains("usd")
}

fn leading_amount(text: &str) -> Option<f64> {
    let skipped = strip_currency_word(text.trim_start().trim_start_matches(['₹', '$', ' ']));
    parse_number(skipped)
}

fn strip_currency_word(text: &str) -> &str {
    let trimmed = text.trim_start();
    for word in ["rupees", "rupee", "inr", "usd", "rs.", "rs"] {
        if let Some(rest) = trimmed.strip_prefix(word) {
            let rest = rest.trim_start_matches(['.', ' ']);
            if rest.starts_with(|ch: char| ch.is_ascii_digit()) {
                return rest;
            }
        }
    }
    trimmed
}

fn parse_number(text: &str) -> Option<f64> {
    let mut raw = String::new();
    let mut started = false;
    for ch in text.chars() {
        if ch.is_ascii_digit() || (ch == '.' && started) {
            started = true;
            raw.push(ch);
        } else if ch == ',' && started {
            continue;
        } else if !started && ch.is_whitespace() {
            continue;
        } else if started {
            break;
        } else {
            return None;
        }
    }
    if raw.is_empty() { None } else { raw.parse().ok() }
}

fn https_image(raw: &str) -> String {
    let raw = raw.trim();
    if raw.len() > 2000 || raw.contains(char::is_whitespace) || !raw.starts_with("https://") {
        return String::new();
    }
    match url::Url::parse(raw) {
        Ok(parsed) if parsed.username().is_empty() && parsed.host_str().is_some() => parsed.to_string(),
        _ => String::new(),
    }
}

fn attr_value<'a>(window: &'a str, name: &str) -> Option<&'a str> {
    let lower = window.to_ascii_lowercase();
    let key = format!("{name}=");
    let at = lower.find(&key)?;
    let rest = window.get(at + key.len()..)?;
    let quote = rest.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let body = rest.get(1..)?;
    let end = body.find(quote)?;
    Some(&body[..end])
}

fn token_after(text: &str) -> Option<String> {
    let rest = text.trim_start_matches(|ch: char| matches!(ch, ' ' | ':' | '-' | '\t' | '"' | '\'' | '=' | '(' | ')' | '[' | ']'));
    let mut token = String::new();
    for ch in rest.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            token.push(ch);
            if token.len() == 20 {
                break;
            }
        } else {
            break;
        }
    }
    accept_coupon(&token)
}

fn accept_coupon(token: &str) -> Option<String> {
    if token.len() < 4 || token.len() > 20 {
        return None;
    }
    if !token.chars().all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-') {
        return None;
    }
    if !token.chars().any(|ch| ch.is_ascii_alphabetic()) {
        return None;
    }
    let has_digit = token.chars().any(|ch| ch.is_ascii_digit());
    let has_upper = token.chars().any(|ch| ch.is_ascii_uppercase());
    if !has_digit && !has_upper {
        return None;
    }
    let upper = token.to_ascii_uppercase();
    const STOP: &[&str] = &[
        "HTTP", "HTTPS", "HTML", "CODE", "COUPON", "DISCOUNT", "FRIDAY", "BLACK", "SHIRT", "SALE", "FREE", "OFF", "CLICK", "HERE", "APPLY", "USING", "WITH", "YOUR", "THIS", "THAT", "FROM", "PAGE", "SHOP", "STORE", "NULL", "TRUE", "FALSE", "NONE", "OFFER", "DEALS", "DEAL", "SAVE", "EXTRA", "FLAT", "ONLY", "TODAY", "LIMITED", "TERMS", "INDIA", "RUPEE", "PRICE", "PROMO", "VOUCHER",
    ];
    if STOP.contains(&upper.as_str()) {
        return None;
    }
    if !has_digit && upper.len() < 6 {
        return None;
    }
    Some(upper)
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase().split(|ch: char| !ch.is_ascii_alphanumeric()).filter(|word| !word.is_empty()).map(|word| word.to_string()).collect()
}

fn clip(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

fn arg(args: &Value, key: &str) -> String {
    args.get(key).and_then(|value| value.as_str()).unwrap_or("").trim().to_string()
}

fn latest_user(state: &AppState, thread_id: &str) -> String {
    let conn = state.conn.lock().unwrap_or_else(|poison| poison.into_inner());
    conn.query_row(
        "SELECT content_markdown FROM execution_steps WHERE thread_id=?1 AND role='user' AND action_type != 'turn_activity' ORDER BY created_at DESC LIMIT 1",
        params![thread_id],
        |row| row.get(0),
    )
    .unwrap_or_default()
}

fn fail(text: impl Into<String>) -> (String, Value, String) {
    ("message".into(), json!({ "failed": true }), text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_shirt_search_is_shopping_and_a_bugfix_is_not() {
        assert!(is_shopping("Search the T shirt and shirt on black friday special under 500 rupees"));
        assert!(is_shopping("buy milk"));
        assert!(is_shopping("can you buy a shirt under 500 rupees"));
        assert!(is_shopping("find a backpack under 2000 rupees"));
        assert!(is_shopping("search for a monitor under $200"));
        assert!(!is_shopping("fix the login bug"));
        assert!(!is_shopping("order the functions by name"));
        assert!(!is_shopping("open photoshop"));
        assert!(!is_shopping("find the coupon code in auth.ts"));
        assert!(!is_shopping("search the codebase for the phone handler"));
        assert!(!crate::coworker::direct_question("can you buy a shirt under 500 rupees"));
    }

    #[test]
    fn budget_and_price_keep_a_rupee_shirt_and_reject_a_costly_one() {
        let user = "black friday t shirt under 500 rupees";
        assert_eq!(budget_cap(user), Some(500.0));
        assert_eq!(price_amount("₹1,999"), Some(1999.0));
        assert_eq!(price_amount("Rs. 369"), Some(369.0));
        let page = r#"<meta property="og:image" content="https://cdn.example/shirt.jpg"><p>use code SAVE20 today</p>"#;
        let ok = assemble(user, "Crew neck pack", "https://www.flipkart.com/crew-neck/p/itm123", "369", "", "", "", "Under the budget with a large discount.", page, "").unwrap();
        assert_eq!(ok["price"], "₹369");
        assert_eq!(ok["image"], "https://cdn.example/shirt.jpg");
        assert_eq!(ok["coupon"], "SAVE20");
        assert_eq!(ok["checkout"], "idle");
        assert!(ok["store"].as_str().unwrap().contains("flipkart.com"));
        let relative = r#"<meta property="og:image" content="/img/tee.jpg?a=1&amp;b=2">"#;
        assert_eq!(og_image(relative, "https://www.flipkart.com/crew-neck/p/itm123"), "https://www.flipkart.com/img/tee.jpg?a=1&b=2");
        let err = assemble(user, "Costly", "https://www.flipkart.com/polo/p/itm9", "₹1,999", "", "", "", "", "", "").unwrap_err();
        assert!(err.contains("over the budget"));
    }

    #[test]
    fn search_pages_and_invented_coupons_do_not_become_the_pick() {
        assert!(product_url("https://www.google.com/search?q=shirt").is_err());
        assert!(product_url("https://www.flipkart.com/search?q=shirt").is_err());
        assert!(product_url("https://www.flipkart.com/").is_err());
        assert!(product_url("javascript:alert(1)").is_err());
        assert!(product_url("https://user:pass@flipkart.com/p/itm1").is_err());
        assert!(product_url("https://www.flipkart.com/crew-neck/p/itm123").is_ok());
        let page = "<p>cotton shirt</p>";
        let pick = assemble("shirts under 500 rupees", "Crew", "https://www.flipkart.com/crew-neck/p/itm123", "369", "INR", "https://evil.example/x.jpg", "", "", page, "no code here").unwrap();
        assert_eq!(pick["image"], "");
        assert_eq!(pick["coupon"], "");
        assert_eq!(pick["couponNote"], "No public coupon code found.");
        assert_eq!(coupon_in("coupon code FRIDAY"), "");
        assert_eq!(coupon_in("coupon code 500"), "");
        assert_eq!(coupon_in("the promo code WELCOME10 ends friday"), "WELCOME10");
    }

    #[test]
    fn a_dollar_price_is_not_judged_against_a_rupee_budget() {
        let pick = assemble("under 500 rupees", "Tee", "https://www.amazon.com/dp/B000TEST12", "$12", "", "", "", "", "", "").unwrap();
        assert_eq!(pick["price"], "$12");
    }

    #[test]
    fn approval_never_skips_the_ask_and_never_claims_a_charge() {
        let none: Vec<String> = Vec::new();
        let card = vec!["card".to_string()];
        assert_eq!(model_checkout("idle", "approve"), "ask");
        assert_eq!(model_checkout("pending", "approve"), "ask");
        assert_eq!(model_checkout("pending", "self_pay"), "ask");
        assert_eq!(model_checkout("needs_payment", "self_pay"), "self_pay");
        assert_eq!(apply_decision("needs_payment", "ask", &none).unwrap().status, "needs_payment");
        assert_eq!(apply_decision("idle", "approve", &none).unwrap().status, "pending");
        assert_eq!(apply_decision("pending", "decline", &none).unwrap().status, "declined");
        let ask = apply_decision("pending", "approve", &none).unwrap();
        assert_eq!(ask.status, "needs_payment");
        assert!(ask.note.contains("Nothing is charged"));
        let pay = apply_decision("needs_payment", "decline", &none).unwrap();
        assert_eq!(pay.status, "self_pay");
        assert!(pay.note.contains("Nothing was charged"));
        assert_eq!(apply_decision("needs_payment", "paypal", &none).unwrap().status, "self_pay");
        let add = apply_decision("needs_payment", "card", &none).unwrap();
        assert_eq!(add.status, "add_payment");
        assert!(add.note.contains("does not charge"));
        let ready = apply_decision("needs_payment", "card", &card).unwrap();
        assert_eq!(ready.status, "approved");
        assert!(ready.note.contains("No charge was sent"));
        let opened = apply_decision("pending", "approve", &card).unwrap();
        assert_eq!(opened.status, "approved");
        assert!(opened.note.contains("No charge was sent"));
        assert!(apply_decision("approved", "approve", &card).is_err());
    }

    #[test]
    fn a_search_keeps_several_cards_and_drops_duplicates_and_the_costly_one() {
        let user = "t shirt under 500 rupees";
        let items = vec![
            json!({"title": "Pack", "url": "https://www.flipkart.com/pack/p/itm1", "price": "369"}),
            json!({"title": "Same", "url": "https://www.flipkart.com/pack/p/itm1", "price": "400"}),
            json!({"title": "Costly", "url": "https://www.flipkart.com/polo/p/itm2", "price": "₹1,999"}),
            json!({"title": "Search", "url": "https://www.flipkart.com/search?q=shirt", "price": "300"}),
            json!({"title": "Polo", "url": "https://www.flipkart.com/polo/p/itm3", "price": "410"}),
            json!({"title": "Crew", "url": "https://www.flipkart.com/crew/p/itm4", "price": "420"}),
            json!({"title": "Henley", "url": "https://www.flipkart.com/henley/p/itm5", "price": "430"}),
            json!({"title": "Extra", "url": "https://www.flipkart.com/extra/p/itm6", "price": "440"}),
        ];
        let cards = push_offers(user, &items, |_| (String::new(), String::new())).unwrap();
        let titles: Vec<&str> = cards.iter().filter_map(|card| card["title"].as_str()).collect();
        assert_eq!(titles, vec!["Pack", "Polo", "Crew", "Henley"]);
        assert_eq!(option_goal(user), 3);
        assert_eq!(option_goal("buy this one"), 1);
    }

    #[test]
    fn the_shopping_nudge_fires_once_and_stops_after_a_pick() {
        let mut nudges = 0;
        assert!(nudge("t shirt under 500", 0, &mut nudges).is_some());
        assert!(nudge("t shirt under 500", 0, &mut nudges).is_none());
        let mut again = 0;
        assert!(nudge("t shirt under 500", 3, &mut again).is_none());
        assert!(nudge("buy this shirt", 1, &mut again).is_none());
        let mut more = 0;
        assert!(nudge("t shirt under 500", 1, &mut more).unwrap().contains("One card is not enough"));
        assert!(shop_close("t shirt under 500", true).unwrap().contains("one short sentence"));
        assert!(shop_close("fix the bug", true).is_none());
        let table = "Best value\n\n| Item | Price |\n| --- | --- |\n| Tee | 369 |\n";
        assert!(!strip_product_table("t shirt under 500", false, table).contains('|'));
        assert!(!strip_product_table("t shirt under 500", true, table).contains('|'));
        assert_eq!(coupon_in("please use code review"), "");
    }
}
