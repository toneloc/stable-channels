use super::{Reply, Request};

pub(super) fn snapshot(req: &Request, topic: &str) -> Reply {
    let btc = req.balance_sats as f64 / 100_000_000.0;
    let mut answer = String::new();
    if !req.online || !req.synced {
        answer.push_str("Last wallet snapshot · reconnect and sync for current amounts.\n");
    }
    if topic == "capacity" {
        let capacity = |sats: u64| {
            if req.price > 0.0 {
                format!(
                    "{sats} sats · ${:.2}",
                    sats as f64 * req.price / 100_000_000.0
                )
            } else {
                format!("{sats} sats")
            }
        };
        answer.push_str(&format!(
            "Lightning · {}\nOn-chain · {}\nBefore fees. Check the quote in Send.",
            capacity(req.spendable_sats),
            capacity(req.onchain_sats)
        ));
    } else if topic == "balance" {
        answer.push_str(&format!("Total · {btc:.8} BTC"));
        if req.price > 0.0 {
            let value = btc * req.price;
            answer.push_str(&format!(" · ${value:.2}"));
            if req.stability_enabled && value > 0.0 {
                answer.push_str(&format!(
                    "\nStable · ${:.2} ({:.1}%)",
                    req.stable_usd,
                    100.0 * req.stable_usd / value
                ));
            }
        } else {
            answer.push_str("\nWaiting for a current BTC/USD rate.");
        }
        answer.push_str(&format!("\nSpendable on-chain · {} sats", req.onchain_sats));
    } else if req.price <= 0.0 {
        answer.push_str(
            "I need a current BTC/USD rate from the wallet. Try again after the next price update.",
        );
    } else if topic == "price" {
        answer.push_str(&format!(
            "1 BTC = ${:.2}\n1 sat = ${:.8}",
            req.price,
            req.price / 100_000_000.0
        ));
    } else {
        let Some(target) = target_price(&req.question, req.price) else {
            return Reply::new(
                "none",
                "Try “What if Bitcoin hits $150,000?” or “What if BTC falls 20%?”",
            );
        };
        let stable = if req.stability_enabled {
            req.stable_usd.max(0.0)
        } else {
            0.0
        };
        let projected = (btc - stable / req.price).max(0.0) * target + stable;
        answer.push_str(&format!(
            "At ${target:.2} per BTC, your balance would be about ${projected:.2} before fees."
        ));
        if stable > 0.0 {
            answer.push_str(&format!("\nAssumes the ${stable:.2} stable portion holds its value. Holding today's BTC without further settlements would give ${:.2}.",btc*target));
        }
    }
    Reply::new("none", answer)
}

fn target_price(question: &str, current: f64) -> Option<f64> {
    let lower = question.to_lowercase();
    if lower.contains("double") {
        return Some(current * 2.0);
    }
    let mut numbers = lower
        .split_whitespace()
        .filter(|w| w.chars().any(|c| c.is_ascii_digit()));
    let token = numbers
        .next()?
        .trim_end_matches(['?', '!', ',', '.'])
        .trim_start_matches('$');
    if numbers.next().is_some() {
        return None;
    }
    let amount: f64 = token
        .trim_end_matches(['k', '%'])
        .replace(',', "")
        .parse()
        .ok()?;
    let target = if token.ends_with('%') || lower.contains("percent") {
        let fall = [
            "down", "drop", "fall", "fell", "crash", "decline", "decreas",
        ]
        .iter()
        .any(|word| lower.contains(word));
        let rise = ["up", "rise", "gain", "rose", "increas", "climb"]
            .iter()
            .any(|word| lower.contains(word));
        if !fall && !rise && !token.starts_with(['+', '-']) {
            return None;
        }
        let change = if fall { -amount.abs() } else { amount };
        current * (1.0 + change / 100.0)
    } else if token.ends_with('k') {
        amount * 1000.0
    } else {
        amount
    };
    (target.is_finite() && (0.0..=1e12).contains(&target)).then_some(target)
}
