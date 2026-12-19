//! Local wallet reporting. Process all prior activity to carry lots across year boundaries.
use super::*;
use chrono::{Datelike, Months};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt::Write;

const MSAT_PER_BTC: f64 = 100_000_000_000.0;

fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

fn historical_usd(msat: u64, usd: Option<f64>, price: Option<f64>) -> Option<f64> {
    if msat == 0 {
        return Some(usd.filter(|x| positive(*x)).unwrap_or(0.0));
    }
    usd.filter(|x| positive(*x)).or_else(|| {
        price
            .filter(|x| positive(*x))
            .map(|x| msat as f64 / MSAT_PER_BTC * x)
    })
}

/// A trade changes the stable allocation. Only the non-refundable fee moves BTC.
/// Prioritize the trade record over a duplicate Lightning fee with the same ID.
pub(super) fn settled(req: &Request) -> Vec<Payment> {
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut row_ids = HashSet::new();
    for t in req.trades.as_deref().unwrap_or_default() {
        if !matches!(
            t.status.as_str(),
            "accepted" | "completed" | "fee_paid" | "rejected"
        ) || (t.fee_msat == 0 && !positive(t.fee_usd))
            || !row_ids.insert(t.id)
        {
            continue;
        }
        if let Some(id) = t.payment_id.as_deref().filter(|id| !id.is_empty()) {
            if !seen.insert(("sent", id)) {
                continue;
            }
        }
        let mut fee_msat = t.fee_msat;
        if fee_msat == 0 && positive(t.btc_price) {
            fee_msat = (t.fee_usd / t.btc_price * MSAT_PER_BTC).round() as u64;
        }
        rows.push(Payment {
            id: t.id,
            date: t.date,
            created_at: t.created_at,
            payment_type: "trade".into(),
            direction: "sent".into(),
            status: "completed".into(),
            payment_id: t.payment_id.clone(),
            amount_usd: Some(0.0),
            btc_price: Some(t.btc_price).filter(|x| positive(*x)),
            fee_msat,
            fee_usd: historical_usd(fee_msat, Some(t.fee_usd), Some(t.btc_price)),
            ..Payment::default()
        });
    }
    row_ids.clear();
    for p in req.payments.as_deref().unwrap_or_default() {
        if p.status != "completed"
            || !matches!(p.direction.as_str(), "received" | "sent")
            || (p.amount_msat == 0 && p.fee_msat == 0)
            || (p.payment_type == "lightning" && p.amount_msat < 1000)
            || !row_ids.insert(p.id)
        {
            continue;
        }
        if let Some(id) = p.payment_id.as_deref().filter(|id| !id.is_empty()) {
            if !seen.insert((p.direction.as_str(), id)) {
                continue;
            }
        }
        let mut row = p.clone();
        row.self_send |= matches!(
            p.payment_type.as_str(),
            "splice_in" | "channel_open" | "channel_close"
        );
        row.amount_usd = historical_usd(p.amount_msat, p.amount_usd, p.btc_price);
        row.fee_usd = historical_usd(p.fee_msat, p.fee_usd, p.btc_price).or_else(|| {
            let amount = row.amount_usd?;
            (p.amount_msat > 0).then(|| amount * p.fee_msat as f64 / p.amount_msat as f64)
        });
        rows.push(row);
    }
    rows.sort_by_key(|r| (r.date, r.created_at, r.id));
    rows
}

// Keep amounts in msats and USD in millionths until display. Allocate partial lots
// against the remaining balance so the final slice always consumes the residual.
const SCALE: f64 = 1_000_000.0;

fn micros(usd: f64) -> Option<i64> {
    let scaled = (usd * SCALE).round();
    (usd >= 0.0 && scaled < i64::MAX as f64).then_some(scaled as i64)
}

fn split_usd(balance: &mut Option<i64>, taken: u64, remaining: u64) -> Option<i64> {
    let value = balance.as_mut()?;
    let portion =
        ((*value as i128 * taken as i128 + remaining as i128 / 2) / remaining as i128) as i64;
    *value -= portion;
    Some(portion)
}

fn decimal(value: Option<i64>) -> String {
    value
        .map(|v| format!("{:.6}", v as f64 / SCALE))
        .unwrap_or_default()
}

struct Lot {
    msat: u64,
    basis: Option<i64>,
    source: &'static str,
}

#[derive(Default)]
struct Report {
    // An incoming transfer can have an original acquisition date before its arrival.
    // Insert it only when it actually becomes available in this wallet.
    lots: BTreeMap<(NaiveDate, i64, i64), Lot>,
    short: i128,
    long: i128,
    unresolved: usize,
    missing_basis: usize,
    has_stability: bool,
    stability_in: u128,
    stability_out: u128,
    csv: String,
    review: Vec<Review>,
}

fn category(p: &Payment, stability: bool) -> &'static str {
    // Export only known labels, never a user-controlled memo, address or identifier.
    match p.payment_type.as_str() {
        "stability" if stability => "Stability",
        "stability" | "lightning" | "bolt12" | "lnurl" => "Lightning",
        "onchain" => "On-chain",
        "splice_out" => "Splice out",
        "splice_in" => "Splice in",
        "channel_close" => "Channel close",
        "channel_open" => "Channel open",
        "trade" => "Trade",
        _ => "Other",
    }
}

impl Report {
    fn receipt(&mut self, p: &Payment, saved: Option<&Basis>, label: &str, in_year: bool) {
        let saved = saved.filter(|b| b.date <= p.date && micros(b.usd).is_some());
        let acquired = saved.map_or(p.date, |b| b.date);
        let (basis, source) = match saved {
            Some(b) => (micros(b.usd), "User basis"),
            None if p.payment_type == "stability" && p.amount_usd.and_then(micros).is_some() => {
                (p.amount_usd.and_then(micros), "Assumed receipt value")
            }
            None => {
                self.missing_basis += 1;
                (None, "Missing basis")
            }
        };
        self.review.push(Review {
            id: p.id,
            date: acquired,
            received: p.date,
            label: format!(
                "{label} · {} · {:.3} sats · {source}",
                p.date,
                p.amount_msat as f64 / 1000.0
            ),
            usd: saved.map(|b| b.usd),
        });
        self.lots.insert(
            (acquired, p.created_at, p.id),
            Lot {
                msat: p.amount_msat,
                basis,
                source,
            },
        );
        if in_year {
            writeln!(
                self.csv,
                "{},{},receipt,{label},{},{},{acquired},{},{},,,{source}",
                p.date,
                p.id,
                p.amount_msat,
                decimal(p.amount_usd.and_then(micros)),
                p.id,
                decimal(basis)
            )
            .unwrap();
        }
    }

    fn dispose(&mut self, p: &Payment, label: &str, fee: bool, in_year: bool) {
        let (event, mut remaining, usd) = if fee {
            ("fee", p.fee_msat, p.fee_usd)
        } else {
            ("send", p.amount_msat, p.amount_usd)
        };
        let mut proceeds = usd.and_then(micros);
        // Missing acquisition data still consumes units. Never substitute a newer
        // lot for an unknown one or the current spot price for historical proceeds.
        while remaining > 0 {
            let Some(mut entry) = self.lots.first_entry() else {
                break;
            };
            let (acquired, _, id) = *entry.key();
            let lot = entry.get_mut();
            let take = remaining.min(lot.msat);
            let basis = split_usd(&mut lot.basis, take, lot.msat);
            let value = split_usd(&mut proceeds, take, remaining);
            if in_year {
                let gain = value.zip(basis).map(|(v, b)| v - b);
                let term = if let Some(gain) = gain {
                    if acquired
                        .checked_add_months(Months::new(12))
                        .is_some_and(|anniversary| p.date > anniversary)
                    {
                        self.long += gain as i128;
                        "long"
                    } else {
                        self.short += gain as i128;
                        "short"
                    }
                } else {
                    self.unresolved += 1;
                    ""
                };
                let note = if value.is_none() {
                    "Missing historical price"
                } else {
                    lot.source
                };
                writeln!(
                    self.csv,
                    "{},{},{event},{label},{take},{},{acquired},{id},{},{},{term},{note}",
                    p.date,
                    p.id,
                    decimal(value),
                    decimal(basis),
                    decimal(gain)
                )
                .unwrap();
            }
            lot.msat -= take;
            remaining -= take;
            if lot.msat == 0 {
                entry.remove();
            }
        }
        if in_year && (remaining > 0 || (fee && p.fee_msat == 0)) {
            self.unresolved += 1;
            let note = if remaining > 0 {
                "Missing earlier receipt"
            } else {
                "Missing fee quantity"
            };
            writeln!(
                self.csv,
                "{},{},{event},{label},{remaining},{},,,,,,{note}",
                p.date,
                p.id,
                decimal(proceeds)
            )
            .unwrap();
        }
    }
}

pub(super) fn tax(req: &Request, year: i32) -> Reply {
    if req.payments.is_none() || req.trades.is_none() {
        return Reply::new("ledger", "");
    }
    let saved: HashMap<_, _> = req.basis.iter().map(|b| (b.id, b)).collect();
    let mut report = Report::default();
    report.csv.push_str("event_date,row_id,event,category,amount_msat,value_usd,acquired,receipt_id,basis_usd,gain_loss_usd,term,note\n");
    for p in settled(req) {
        if p.date.year() > year {
            break;
        }
        let in_year = p.date.year() == year;
        let label = category(&p, req.stability_enabled);
        if p.self_send {
            if in_year {
                writeln!(
                    report.csv,
                    "{},{},transfer,{label},{},{},,,,,,Internal principal excluded",
                    p.date,
                    p.id,
                    p.amount_msat,
                    decimal(p.amount_usd.and_then(micros))
                )
                .unwrap();
            }
        } else if p.amount_msat > 0 {
            report.has_stability |= p.payment_type == "stability";
            if in_year && p.payment_type == "stability" {
                if p.direction == "sent" {
                    report.stability_out += p.amount_msat as u128;
                } else {
                    report.stability_in += p.amount_msat as u128;
                }
            }
            if p.direction == "received" {
                report.receipt(&p, saved.get(&p.id).copied(), label, in_year);
            } else {
                report.dispose(&p, label, false, in_year);
            }
        }
        if p.fee_msat > 0 || p.fee_usd.is_some_and(positive) {
            report.dispose(&p, label, true, in_year);
        }
    }
    let dollars = |value: i128| {
        let sign = if value < 0 { "-" } else { "" };
        format!("{sign}${:.2}", value.unsigned_abs() as f64 / SCALE)
    };
    let mut text = format!(
        "{year} · FIFO estimate for this wallet\nNet gain/loss on matched lots {}\nShort-term {} · Long-term {}",
        dollars(report.short + report.long), dollars(report.short), dollars(report.long)
    );
    if report.unresolved > 0 {
        write!(
            text,
            "\nIncomplete · {} disposal portions excluded for missing quantity, basis or value.",
            report.unresolved
        )
        .unwrap();
    }
    if report.missing_basis > 0 {
        write!(
            text,
            "\nMissing basis through {year} · {} receipts. FIFO uses receipt dates until edited.",
            report.missing_basis
        )
        .unwrap();
    }
    if req.stability_enabled && report.has_stability {
        write!(text, "\nStability · {:.3} sats received · {:.3} sats sent. Receipt value is assumed basis unless edited. Review settlement treatment.",
            report.stability_in as f64 / 1000.0, report.stability_out as f64 / 1000.0).unwrap();
    }
    text.push_str("\nAssumes outgoing payments and recorded fees are disposals at historical USD value. Known internal moves are excluded. Check self-transfers and missing history before filing.");
    let mut reply = Reply::new("tax", text);
    reply.csv = report.csv;
    reply.review = report.review;
    reply
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payment(id: i64, date: &str, direction: &str, msat: u64, usd: Option<f64>) -> Payment {
        Payment {
            id,
            date: date.parse().unwrap(),
            direction: direction.into(),
            payment_type: "onchain".into(),
            status: "completed".into(),
            amount_msat: msat,
            amount_usd: usd,
            ..Payment::default()
        }
    }

    fn wallet(rows: Vec<Payment>) -> Request {
        Request {
            stability_enabled: true,
            payments: Some(rows),
            trades: Some(Vec::new()),
            ..Request::default()
        }
    }

    #[test]
    fn settled_excludes_replays_and_failed_rows_and_counts_paid_trade_fee_once() {
        let mut fee = payment(1, "2026-01-02", "sent", 1_000_000, Some(1.0));
        fee.payment_id = Some("fee".into());
        let mut failed = fee.clone();
        failed.id = 2;
        failed.status = "failed".into();
        failed.payment_id = None;
        let mut sent = payment(3, "2026-01-01", "sent", 500_000, None);
        sent.btc_price = Some(100_000.0);
        sent.payment_id = Some("paid".into());
        let mut replay = sent.clone();
        replay.id = 4;
        let mut req = wallet(vec![fee, failed, sent, replay]);
        let t = Trade {
            id: 1,
            amount_usd: 100.0,
            date: "2026-01-02".parse().unwrap(),
            payment_id: Some("fee".into()),
            status: "accepted".into(),
            fee_usd: 1.0,
            btc_price: 100_000.0,
            ..Trade::default()
        };
        req.trades = Some(vec![t.clone(), t]);
        let rows = settled(&req);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].amount_usd, Some(0.5));
        assert_eq!(rows[1].amount_msat, 0);
        assert_eq!(rows[1].fee_msat, 1_000_000);
        assert_eq!(rows[1].fee_usd, Some(1.0));
    }

    #[test]
    fn prior_activity_consumes_lots_and_partial_sale_splits_across_terms() {
        let mut req = wallet(vec![
            payment(4, "2026-01-03", "sent", 4000, Some(12.0)),
            payment(1, "2024-01-02", "received", 3000, None),
            payment(3, "2025-01-03", "received", 4000, None),
            payment(2, "2024-12-31", "sent", 1000, Some(3.0)),
        ]);
        req.basis = vec![
            Basis {
                id: 1,
                date: "2024-01-02".parse().unwrap(),
                usd: 3.0,
            },
            Basis {
                id: 3,
                date: "2025-01-03".parse().unwrap(),
                usd: 16.0,
            },
        ];
        let r = tax(&req, 2026);
        assert!(r.text.contains("Short-term -$2.00 · Long-term $4.00"));
        assert!(!r.csv.contains("2024-12-31"));
        assert_eq!(r.csv.lines().count(), 3);
        assert!(r.csv.lines().all(|row| row.split(',').count() == 12));
        assert_eq!(r.review[0].usd, Some(3.0));
    }

    #[test]
    fn stability_in_and_out_include_fees_exclude_internal_principal_and_allow_override() {
        let mut incoming = payment(1, "2026-01-01", "received", 10_000, Some(10.0));
        incoming.payment_type = "stability".into();
        let mut transfer = payment(2, "2026-01-02", "received", 8000, Some(2.0));
        transfer.payment_type = "splice_in".into();
        let mut outgoing = payment(3, "2026-01-03", "sent", 8000, Some(16.0));
        outgoing.payment_type = "stability".into();
        outgoing.fee_msat = 2000;
        let mut req = wallet(vec![incoming, transfer, outgoing]);
        let r = tax(&req, 2026);
        assert!(r.text.contains("Short-term $10.00"));
        assert!(r.csv.contains("Assumed receipt value"));
        assert!(r.csv.contains("fee,Stability"));
        assert!(r.csv.lines().all(|row| row.split(',').count() == 12));
        assert_eq!(r.review.len(), 1);
        assert_eq!(r.review[0].usd, None);
        req.basis = vec![Basis {
            id: 1,
            date: "2024-06-01".parse().unwrap(),
            usd: 12.0,
        }];
        let fixed = tax(&req, 2026);
        assert!(fixed.text.contains("Long-term $8.00"));
        assert_eq!(fixed.review[0].usd, Some(12.0));
        assert_eq!(fixed.review[0].date, req.basis[0].date);
    }

    #[test]
    fn no_spot_fallback_or_free_basis_for_missing_history() {
        let mut req = wallet(vec![
            payment(1, "2026-01-01", "received", 1000, Some(2.0)),
            payment(2, "2026-01-02", "sent", 2000, None),
            payment(3, "2027-01-02", "received", 2000, Some(42.0)),
        ]);
        req.price = 87_000.0;
        req.basis = vec![Basis {
            id: 1,
            date: "2026-01-03".parse().unwrap(),
            usd: 99.0,
        }];
        let r = tax(&req, 2026);
        assert_eq!(r.review.len(), 1);
        assert!(r.review[0].usd.is_none());
        assert!(r.csv.contains("Missing basis"));
        assert!(r.csv.contains("Missing historical price"));
        assert!(r.csv.contains("Missing earlier receipt"));
        assert!(r.csv.lines().all(|row| row.split(',').count() == 12));
        assert!(r.text.contains("Incomplete"));
    }
}
