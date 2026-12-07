use crate::db;
use crate::error::{err, Result};
use crate::policy::{self, Decision, PolicyInput};
use crate::util::{nid, now_ms};
use rusqlite::{params, Connection};

pub fn settle(
    conn: &Connection,
    bot_id: &str,
    rail: &str,
    amount_usd: f64,
    native_amount: &str,
    counterparty: &str,
    purpose: &str,
    actor: &str,
    kind: &str,
    slippage_bps: Option<i64>,
    effect: &str,
) -> Result<String> {
    settle_ext(conn, bot_id, rail, amount_usd, native_amount, counterparty, purpose, actor, kind, slippage_bps, effect, None)
}

/// Settlement core with an optional quant-order id. When an order id is
/// supplied, its row is transitioned with the settlement outcome in the same
/// transaction, so a held order leaves `WORKING` exactly when its wallet tx
/// is decided — never before, never silently.
pub fn settle_ext(
    conn: &Connection,
    bot_id: &str,
    rail: &str,
    amount_usd: f64,
    native_amount: &str,
    counterparty: &str,
    purpose: &str,
    actor: &str,
    kind: &str,
    slippage_bps: Option<i64>,
    effect: &str,
    order_id: Option<&str>,
) -> Result<String> {
    let bot_id = resolve_bot_id(conn, bot_id)?;
    let bot_id = bot_id.as_str();
    if actor != "user" && effect != "credit" && bot_id.is_empty() {
        return Err(err("a bot is required for this spend"));
    }
    let tx = conn.unchecked_transaction().map_err(|error| err(format!("wallet transaction could not start: {error}")))?;
    let policy_row = db::load_policy(&tx).map_err(|error| err(format!("wallet policy could not load: {error}")))?;
    let spent = db::spent_today(&tx).map_err(|error| err(format!("wallet spending history could not load: {error}")))?;
    let mut decision = policy::evaluate(
        &PolicyInput {
            max_per_tx_usd: policy_row.max_per_tx_usd,
            daily_cap_usd: policy_row.daily_cap_usd,
            require_human_approval_above_usd: policy_row.require_human_approval_above_usd,
            max_slippage_bps: policy_row.max_slippage_bps,
            killswitch_engaged: policy_row.killswitch_engaged,
        },
        amount_usd,
        spent,
        slippage_bps,
        actor,
        kind,
    );
    let agent_spend = actor != "user" && effect != "credit";
    // The advertised ₹400 UPI auto-sign cap: agent spend on the UPI rail above
    // the cap is held for human review even when the USD approval line allows it.
    if agent_spend
        && rail == "razorpay_upi"
        && decision == Decision::AutoSigned
        && amount_usd * 83.0 > crate::wallet_engine::UPI_AUTO_SIGN_CAP_INR + 1e-9
    {
        decision = Decision::Pending;
    }
    if agent_spend && decision != Decision::Rejected && decision != Decision::Kill && crate::wallet_engine::is_bot_frozen(conn, bot_id)? {
        insert_tx(&tx, bot_id, rail, amount_usd, native_amount, counterparty, purpose, "rejected_circuit_breaker", actor, "", effect)?;
        if let Some(order_id) = order_id {
            tx.execute("UPDATE quant_orders SET status = 'REJECTED' WHERE id = ?1", params![order_id])?;
        }
        tx.commit()?;
        return Ok("rejected_circuit_breaker: this bot's wallet is frozen by the operator".into());
    }
    if agent_spend && decision != Decision::Rejected && decision != Decision::Kill {
        match bot_daily_limit(&tx, bot_id) {
            Ok(None) => {}
            Ok(Some(limit)) => {
                let bot_spent = db::spent_today_for_bot(&tx, bot_id).map_err(|error| err(format!("bot spending history could not load: {error}")))?;
                if bot_spent + amount_usd > limit + 1e-9 {
                    decision = Decision::Rejected;
                }
            }
            Err(_) => {
                insert_tx(&tx, bot_id, rail, amount_usd, native_amount, counterparty, purpose, Decision::Rejected.as_str(), actor, "", effect)?;
                if let Some(order_id) = order_id {
                    tx.execute("UPDATE quant_orders SET status = 'REJECTED' WHERE id = ?1", params![order_id])?;
                }
                tx.commit()?;
                return Ok("rejected_by_policy: unknown bot".into());
            }
        }
    }
    if decision == Decision::Rejected || decision == Decision::Kill {
        let label = decision.as_str();
        insert_tx(&tx, bot_id, rail, amount_usd, native_amount, counterparty, purpose, label, actor, "", effect)?;
        if let Some(order_id) = order_id {
            tx.execute("UPDATE quant_orders SET status = 'REJECTED' WHERE id = ?1", params![order_id])?;
        }
        tx.commit()?;
        return Ok(format!("{label}: no funds moved"));
    }
    if effect != "credit" {
        if let Some(block) = rail_cap_block(&tx, rail, amount_usd)? {
            insert_tx(&tx, bot_id, rail, amount_usd, native_amount, counterparty, purpose, "rejected_by_policy", actor, "", effect)?;
            if let Some(order_id) = order_id {
                tx.execute("UPDATE quant_orders SET status = 'REJECTED' WHERE id = ?1", params![order_id])?;
            }
            tx.commit()?;
            return Ok(block);
        }
    }
    if decision == Decision::Pending {
        // A hold that the ledger cannot pay stays pending forever: approve
        // fails and the row never leaves the queue. Reject it now.
        if let Some(block) = spend_shortfall(&tx, rail, amount_usd, effect)? {
            insert_tx(&tx, bot_id, rail, amount_usd, native_amount, counterparty, purpose, "rejected_by_policy", actor, "", effect)?;
            if let Some(order_id) = order_id {
                tx.execute("UPDATE quant_orders SET status = 'REJECTED' WHERE id = ?1", params![order_id])?;
            }
            tx.commit()?;
            return Ok(block.into());
        }
        let tx_id = nid("tx");
        insert_tx_with_id(&tx, &tx_id, bot_id, rail, amount_usd, native_amount, counterparty, purpose, decision.as_str(), actor, "", effect)?;
        if let Some(order_id) = order_id {
            // Record the exact wallet tx on the held order so review can flip
            // exactly this order — never a sibling's.
            tx.execute("UPDATE quant_orders SET wallet_tx_id = ?1, status = 'WORKING' WHERE id = ?2", params![tx_id, order_id])?;
        }
        tx.commit()?;
        return Ok(format!("pending_approval:{tx_id}: waiting for one-click review"));
    }
    apply_effect(&tx, rail, amount_usd, effect)?;
    let reference = nid("sandbox");
    insert_tx(&tx, bot_id, rail, amount_usd, native_amount, counterparty, purpose, decision.as_str(), actor, &reference, effect)?;
    if let Some(order_id) = order_id {
        let mode = crate::wallet_engine::ledger_mode(&tx);
        let status = if mode == "live_signer" { "FILLED" } else { "SIMULATED" };
        tx.execute("UPDATE quant_orders SET status = ?1 WHERE id = ?2", params![status, order_id])?;
    }
    tx.commit()?;
    Ok(format!("auto_signed_by_rust · {reference}"))
}

pub fn review(conn: &Connection, tx_id: &str, approve: bool) -> Result<String> {
    let tx = conn.unchecked_transaction()?;
    let row: (String, f64, String, String, String) = tx
        .query_row(
            "SELECT policy_decision, amount_usd, rail, COALESCE(effect, 'spend'), COALESCE(bot_profile_id, '') FROM wallet_transactions WHERE id = ?1",
            params![tx_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .map_err(|_| err("transaction not found"))?;
    if row.0 != "pending_approval" {
        return Err(err("only a pending transaction can be reviewed"));
    }
    if !approve {
        let n = tx.execute(
            "UPDATE wallet_transactions SET policy_decision = 'rejected_by_user' WHERE id = ?1 AND policy_decision = 'pending_approval'",
            params![tx_id],
        )?;
        if n == 0 {
            return Err(err("only a pending transaction can be reviewed"));
        }
        tx.execute("UPDATE quant_orders SET status = 'REJECTED' WHERE wallet_tx_id = ?1", params![tx_id])?;
        tx.commit()?;
        return Ok("rejected_by_user".into());
    }
    let policy_row = db::load_policy(&tx)?;
    if policy_row.killswitch_engaged {
        return Err(err("kill switch is on"));
    }
    let effect = if row.3 == "credit" { "credit" } else { "spend" };
    // A frozen bot's already-pending transactions must die with the breaker:
    // approving one would execute agent spend the freeze was meant to stop.
    if effect == "spend" && !row.4.trim().is_empty() && crate::wallet_engine::is_bot_frozen(&tx, &row.4)? {
        return Err(err("this bot's wallet is frozen by the operator; unfreeze it before approving"));
    }
    if effect == "spend" {
        if let Some(block) = rail_cap_block(&tx, &row.2, row.1)? {
            return Err(err(block));
        }
        let spent = db::spent_today(&tx)?;
        if spent + row.1 > policy_row.daily_cap_usd + 1e-9 {
            return Err(err("this approval would exceed the daily cap"));
        }
        if !row.4.trim().is_empty() {
            match bot_daily_limit(&tx, &row.4) {
                Ok(None) => {}
                Ok(Some(limit)) => {
                    let bot_spent = db::spent_today_for_bot(&tx, &row.4)?;
                    if bot_spent + row.1 > limit + 1e-9 {
                        return Err(err("this approval would exceed the bot daily wallet limit"));
                    }
                }
                Err(_) => return Err(err("this approval would exceed the bot daily wallet limit")),
            }
        }
    }
    apply_effect(&tx, &row.2, row.1, effect)?;
    let reference = nid("sandbox");
    let n = tx.execute(
        "UPDATE wallet_transactions SET policy_decision = 'approved_by_user', tx_hash_or_ref = ?1 WHERE id = ?2 AND policy_decision = 'pending_approval'",
        params![reference, tx_id],
    )?;
    if n == 0 {
        return Err(err("only a pending transaction can be reviewed"));
    }
    let order_status = if crate::wallet_engine::ledger_mode(&tx) == "live_signer" { "FILLED" } else { "SIMULATED" };
    tx.execute("UPDATE quant_orders SET status = ?1 WHERE wallet_tx_id = ?2", params![order_status, tx_id])?;
    tx.commit()?;
    Ok(format!("approved_by_user · {reference}"))
}

fn resolve_bot_id(conn: &Connection, raw: &str) -> Result<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(String::new());
    }
    let handle = raw.trim_start_matches('@');
    conn.query_row(
        "SELECT id FROM bot_profiles WHERE id = ?1 OR handle = ?1 OR handle = ?2 LIMIT 1",
        params![raw, handle],
        |row| row.get(0),
    )
    .map_err(|_| err("unknown bot"))
}

fn rail_cap_block(conn: &Connection, rail: &str, amount_usd: f64) -> Result<Option<String>> {
    let chains: &[&str] = match rail {
        "hyperliquid_ws" => &["hyperliquid"],
        "stripe_card" => &["stripe", "card"],
        "razorpay_upi" => &["razorpay"],
        "crypto_x402" => &["base", "ethereum", "arbitrum", "polygon", "solana", "optimism", "avalanche", "bsc"],
        _ => return Ok(None),
    };
    let mut cap = 0.0;
    let mut wallets = 0i64;
    for chain in chains {
        let row: (f64, i64) = conn.query_row(
            "SELECT COALESCE(SUM(CASE WHEN status = 'active' THEN daily_limit_usd ELSE 0 END), 0), COUNT(*) FROM connected_wallets WHERE chain = ?1",
            params![chain],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        cap += row.0;
        wallets += row.1;
    }
    if wallets == 0 {
        return Ok(None);
    }
    let start = crate::util::now_ms() - 86_400_000;
    let used: f64 = conn.query_row(
        "SELECT COALESCE(SUM(amount_usd),0) FROM wallet_transactions WHERE effect = 'spend' AND rail = ?1 AND policy_decision IN ('auto_signed_by_rust','approved_by_user') AND created_at >= ?2",
        params![rail, start],
        |row| row.get(0),
    )?;
    if used + amount_usd > cap + 1e-9 {
        Ok(Some("rejected_by_policy: wallet daily spend cap".into()))
    } else {
        Ok(None)
    }
}

fn bot_daily_limit(conn: &Connection, bot_id: &str) -> Result<Option<f64>> {
    let bot_id = bot_id.trim();
    if bot_id.is_empty() {
        return Ok(None);
    }
    let limit: f64 = conn
        .query_row("SELECT daily_wallet_limit_usd FROM bot_profiles WHERE id = ?1", params![bot_id], |r| r.get(0))
        .map_err(|_| err("unknown bot"))?;
    Ok(Some(limit))
}

fn spend_shortfall(conn: &Connection, rail: &str, amount_usd: f64, effect: &str) -> Result<Option<&'static str>> {
    if effect == "credit" {
        return Ok(None);
    }
    if effect != "spend" {
        return Err(err("Unknown ledger effect."));
    }
    if rail == "razorpay_upi" {
        let have: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail = ?1", params![rail], |r| r.get(0))?;
        let cost = amount_usd * 83.0;
        return Ok(if have + 1e-6 < cost { Some("sandbox INR balance is too low") } else { None });
    }
    if rail == "crypto_x402" || rail == "stripe_card" || rail == "hyperliquid_ws" {
        let have: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail = ?1", params![rail], |r| r.get(0))?;
        if have + 1e-9 < amount_usd {
            return Ok(Some(match rail {
                "stripe_card" => "sandbox card balance is too low",
                "hyperliquid_ws" => "sandbox Hyperliquid margin is too low",
                _ => "sandbox USDC balance is too low",
            }));
        }
        return Ok(None);
    }
    Err(err("That rail cannot move funds on this ledger."))
}

fn apply_effect(conn: &Connection, rail: &str, amount_usd: f64, effect: &str) -> Result<()> {
    if let Some(message) = spend_shortfall(conn, rail, amount_usd, effect)? {
        return Err(err(message));
    }
    if effect == "credit" {
        if rail == "razorpay_upi" {
            let have: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail = 'razorpay_upi'", [], |r| r.get(0))?;
            let next = have + amount_usd * 83.0;
            conn.execute(
                "UPDATE wallet_balances SET native_value = ?1, amount_usd = ?2, native_amount = ?3 WHERE rail = 'razorpay_upi'",
                params![next, next / 83.0, format!("₹{next:.0}")],
            )?;
        } else if rail != "burst" {
            let have: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail = ?1", params![rail], |r| r.get(0))?;
            let next = have + amount_usd;
            let label = if rail == "stripe_card" { format!("${next:.2}") } else { format!("{next:.2} USDC") };
            conn.execute(
                "UPDATE wallet_balances SET native_value = ?1, amount_usd = ?1, native_amount = ?2 WHERE rail = ?3",
                params![next, label, rail],
            )?;
        }
        return Ok(());
    }
    if effect != "spend" {
        return Err(err("Unknown ledger effect."));
    }
    if rail == "razorpay_upi" {
        let have: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail = ?1", params![rail], |r| r.get(0))?;
        let cost = amount_usd * 83.0;
        let next = have - cost;
        conn.execute(
            "UPDATE wallet_balances SET native_value = ?1, amount_usd = ?2, native_amount = ?3 WHERE rail = ?4",
            params![next, next / 83.0, format!("₹{next:.0}"), rail],
        )?;
        return Ok(());
    }
    if rail == "crypto_x402" || rail == "stripe_card" || rail == "hyperliquid_ws" {
        let have: f64 = conn.query_row("SELECT native_value FROM wallet_balances WHERE rail = ?1", params![rail], |r| r.get(0))?;
        let next = have - amount_usd;
        let label = if rail == "stripe_card" { format!("${next:.2}") } else { format!("{next:.2} USDC") };
        conn.execute(
            "UPDATE wallet_balances SET native_value = ?1, amount_usd = ?1, native_amount = ?2 WHERE rail = ?3",
            params![next, label, rail],
        )?;
        return Ok(());
    }
    Err(err("That rail cannot move funds on this ledger."))
}

fn insert_tx(
    conn: &Connection,
    bot_id: &str,
    rail: &str,
    amount_usd: f64,
    native_amount: &str,
    counterparty: &str,
    purpose: &str,
    decision: &str,
    actor: &str,
    reference: &str,
    effect: &str,
) -> Result<()> {
    let tx_id = nid("tx");
    insert_tx_with_id(conn, &tx_id, bot_id, rail, amount_usd, native_amount, counterparty, purpose, decision, actor, reference, effect)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_wallet_cap_stops_the_next_spend() {
        let home = std::env::temp_dir().join(format!("ronic-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let conn = db::open(&home.join("state.db")).unwrap();
        db::migrate(&conn).unwrap();
        db::drop_reference_fixture(&conn, &home).unwrap();
        db::seed_if_empty(&conn, &home).unwrap();
        set_policy(&conn, 250.0, 5000.0, 250.0, 35, false).unwrap();
        settle(&conn, "", "hyperliquid_ws", 100.0, "100", "faucet", "margin", "user", "topup", None, "credit").unwrap();
        conn.execute(
            "INSERT INTO connected_wallets (id, chain, label, address, connection_type, status, daily_limit_usd, added_at) VALUES ('w1','hyperliquid','HL','0xabc','read','active',10,1)",
            [],
        )
        .unwrap();
        let first = settle(&conn, "", "hyperliquid_ws", 6.0, "6", "desk", "one", "user", "transfer", None, "spend").unwrap();
        assert!(first.contains("auto_signed_by_rust"), "{first}");
        let second = settle(&conn, "", "hyperliquid_ws", 6.0, "6", "desk", "two", "user", "transfer", None, "spend").unwrap();
        assert!(second.contains("wallet daily spend cap"), "{second}");
        let missing = settle(&conn, "@missing", "hyperliquid_ws", 1.0, "1", "desk", "who", "user", "transfer", None, "spend").unwrap_err();
        assert!(missing.to_string().contains("unknown bot"), "{missing}");
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn an_unfunded_over_cap_spend_is_rejected_not_queued() {
        let home = std::env::temp_dir().join(format!("ronic-unfunded-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let conn = db::open(&home.join("state.db")).unwrap();
        db::migrate(&conn).unwrap();
        db::drop_reference_fixture(&conn, &home).unwrap();
        db::seed_if_empty(&conn, &home).unwrap();
        set_policy(&conn, 250.0, 5000.0, 5.0, 35, false).unwrap();
        db::ensure_default_profile(&conn).unwrap();
        conn.execute("UPDATE bot_profiles SET daily_wallet_limit_usd = 10000 WHERE id = 'bot_default'", []).unwrap();
        let missing_bot = settle(&conn, "", "hyperliquid_ws", 25.0, "$25", "BTC-USD", "signal", "agent", "trade", None, "spend").unwrap_err();
        assert!(missing_bot.to_string().contains("a bot is required"), "{missing_bot}");
        let note = settle(&conn, "bot_default", "hyperliquid_ws", 25.0, "$25", "BTC-USD", "signal", "agent", "trade", None, "spend").unwrap();
        assert!(note.contains("margin is too low"), "{note}");
        let pending: i64 = conn.query_row("SELECT COUNT(*) FROM wallet_transactions WHERE policy_decision = 'pending_approval'", [], |row| row.get(0)).unwrap();
        assert_eq!(pending, 0);
        let rejected: i64 = conn.query_row("SELECT COUNT(*) FROM wallet_transactions WHERE policy_decision = 'rejected_by_policy'", [], |row| row.get(0)).unwrap();
        assert_eq!(rejected, 1);
        let missing_pin = crate::wallet_live::check_pin(&conn, "1234").unwrap_err();
        assert!(missing_pin.to_string().contains("Set a wallet PIN"), "{missing_pin}");
        crate::wallet_live::set_pin(&conn, "1234", "").unwrap();
        assert!(crate::wallet_live::check_pin(&conn, "0000").unwrap_err().to_string().contains("Incorrect"));
        crate::wallet_live::check_pin(&conn, "1234").unwrap();
        let _ = std::fs::remove_dir_all(&home);
    }
}

fn insert_tx_with_id(
    conn: &Connection,
    tx_id: &str,
    bot_id: &str,
    rail: &str,
    amount_usd: f64,
    native_amount: &str,
    counterparty: &str,
    purpose: &str,
    decision: &str,
    actor: &str,
    reference: &str,
    effect: &str,
) -> Result<()> {
    let handle: String = conn
        .query_row("SELECT handle FROM bot_profiles WHERE id = ?1", params![bot_id], |r| r.get(0))
        .unwrap_or_else(|_| "you".into());
    let stored = if effect == "credit" { "credit" } else { "spend" };
    conn.execute(
        "INSERT INTO wallet_transactions (id, bot_profile_id, bot_handle, rail, amount_usd, native_amount, counterparty, purpose, policy_decision, tx_hash_or_ref, actor, effect, created_at) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
        params![tx_id, bot_id, handle, rail, amount_usd, native_amount, counterparty, purpose, decision, reference, actor, stored, now_ms()],
    )?;
    Ok(())
}

pub fn set_policy(conn: &Connection, max_tx: f64, daily: f64, approval: f64, slippage: i64, kill: bool) -> Result<()> {
    if !max_tx.is_finite() || !daily.is_finite() || !approval.is_finite() || max_tx < 0.0 || daily < 0.0 || approval < 0.0 || slippage < 0 {
        return Err(err("policy numbers cannot be negative"));
    }
    conn.execute(
        "UPDATE wallet_policies SET max_per_tx_usd=?1, daily_cap_usd=?2, require_human_approval_above_usd=?3, max_slippage_bps=?4, killswitch_engaged=?5 WHERE id=1",
        params![max_tx, daily, approval, slippage, if kill { 1 } else { 0 }],
    )?;
    Ok(())
}

