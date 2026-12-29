//! The history: one line per order and payment, and the details behind it.

use wallet_engine::snapshot::ShownPrice;
use wallet_engine::store::payments::Payment;
use wallet_engine::store::trades::{Trade, TradeOutcome};

use super::amount;
use super::home::btc_text;
use super::onchain::{depth, CLOSE_DEPTH, PAYMENT_DEPTH};
use super::send::both;
use crate::format::{ago, format_usd, local_datetime};

#[derive(Clone, PartialEq, Debug)]
pub struct Line {
	pub id: String,
	pub icon: &'static str,
	pub tone: &'static str,
	pub title: &'static str,
	pub sub: String,
	pub amount: String,
	pub status: String,
	pub status_tone: &'static str,
}

#[derive(Clone, PartialEq, Debug)]
pub struct Detail {
	pub label: &'static str,
	pub value: String,
	/// An id or address, shown short.
	pub copy: bool,
	pub link: Option<String>,
}

pub fn order_line(trade: &Trade, now: u64) -> Line {
	let (status, status_tone) = order_status(trade);
	let buys = trade.side == "buy";
	Line {
		id: trade.trade_id.clone(),
		icon: if buys { "arrow-up-right" } else { "arrow-down-right" },
		tone: if buys { "orange" } else { "purple" },
		title: action(trade),
		sub: ago(trade.created_at.max(0) as u64, now),
		amount: format_usd(trade.amount_usd),
		status: status.into(),
		status_tone,
	}
}

fn action(trade: &Trade) -> &'static str {
	if trade.side == "buy" {
		"USD → BTC"
	} else {
		"BTC → USD"
	}
}

fn order_status(trade: &Trade) -> (&'static str, &'static str) {
	match trade.outcome() {
		TradeOutcome::Waiting => ("Awaiting result", "warning"),
		TradeOutcome::Delayed => ("Result delayed", "warning"),
		TradeOutcome::Done => ("Completed", "success"),
		TradeOutcome::Refused(_) => ("Rejected", "danger"),
		TradeOutcome::Failed(_) => ("Failed", "danger"),
	}
}

/// `tip` is the newest block. Without a price at the time, the amount is worth what it is now.
pub fn payment_line(payment: &Payment, tip: u32, price: Option<ShownPrice>, now: u64) -> Line {
	let (icon, tone, title, sign) = match payment.direction.as_str() {
		"received" => ("arrow-down", "green", "Received", "+"),
		"sent" => ("arrow-up", "blue", "Sent", "-"),
		_ => ("arrow-right", "gray", "Moved", ""),
	};
	let (status, status_tone) = payment_status(payment, tip);
	Line {
		id: payment.payment_id.clone(),
		icon,
		tone,
		title,
		sub: format!("{} · {}", kind(payment), ago(payment.created_at.max(0) as u64, now)),
		amount: format!("{sign}{}", amount(payment.amount_msat / 1000, price_then(payment, price))),
		status,
		status_tone,
	}
}

fn price_then(payment: &Payment, now: Option<ShownPrice>) -> Option<ShownPrice> {
	payment.price.map(|usd| ShownPrice { usd, trusted: true }).or(now)
}

fn kind(payment: &Payment) -> &'static str {
	match payment.kind.as_str() {
		"lightning" => "Lightning",
		"offer" => "Bolt12",
		"stability" => "Settlement",
		"move_in" if payment.payment_id.starts_with("opening-") => "Account opening",
		"move_in" => "Splice in",
		"move_out" => "Splice out",
		"close" => "Account close",
		_ => "On-chain",
	}
}

fn payment_status(payment: &Payment, tip: u32) -> (String, &'static str) {
	// A move is final with the account's new size, so its confirmations are not counted here.
	let needed = match payment.kind.as_str() {
		"onchain" => PAYMENT_DEPTH,
		"close" => CLOSE_DEPTH,
		_ => 0,
	};
	match payment.status.as_str() {
		"completed" if needed > 0 => ("Confirmed".into(), "success"),
		"completed" => ("Completed".into(), "success"),
		"failed" => ("Failed".into(), "danger"),
		_ if needed > 0 && payment.txid.is_some() => {
			(format!("{} of {needed} confirmations", depth(payment.height, tip).min(needed)), "warning")
		},
		_ => ("Pending".into(), "warning"),
	}
}

fn text(label: &'static str, value: impl Into<String>) -> Detail {
	Detail { label, value: value.into(), copy: false, link: None }
}

fn id(label: &'static str, value: &str) -> Detail {
	Detail { copy: true, ..text(label, value) }
}

pub fn payment_details(payment: &Payment, tip: u32, price: Option<ShownPrice>) -> Vec<Detail> {
	let price = price_then(payment, price);
	let over_lightning = matches!(payment.kind.as_str(), "lightning" | "offer" | "stability");
	let direction = match payment.direction.as_str() {
		"received" => "Received",
		"sent" => "Sent",
		_ => "Moved",
	};
	let mut details = vec![
		text("Direction", direction),
		text("Type", kind(payment)),
		text("Amount", both(payment.amount_msat / 1000, price)),
	];
	if let Some(price) = payment.price {
		details.push(text("BTC price", format_usd(price)));
	}
	if payment.fee_msat > 0 {
		details.push(text("Fee", both(payment.fee_msat.div_ceil(1000), price)));
	}
	if let Some(usd) = payment.usd_deducted.filter(|usd| *usd >= 0.005) {
		details.push(text("From your dollars", format_usd(usd)));
	}
	details.push(text("Status", payment_status(payment, tip).0));
	if payment.txid.is_some() && payment.height.is_some() {
		details.push(text("Confirmations", depth(payment.height, tip).to_string()));
	}
	details.push(text("Date", local_datetime(payment.created_at.max(0) as u64)));
	if over_lightning {
		details.push(id("Payment ID", &payment.payment_id));
	}
	if let Some(txid) = &payment.txid {
		details.push(Detail { link: Some(format!("https://mempool.space/tx/{txid}")), ..id("Transaction", txid) });
	}
	if let Some(address) = &payment.destination {
		details.push(id("Address", address));
	}
	details
}

pub fn order_details(trade: &Trade) -> Vec<Detail> {
	let mut details = vec![
		text("Action", action(trade)),
		text("Amount", format_usd(trade.amount_usd)),
		text("BTC amount", btc_text((trade.amount_btc * 100_000_000.0).round() as u64)),
		text("BTC price", format_usd(trade.price)),
		text("Fee", format_usd(trade.fee_usd)),
		text("Status", order_status(trade).0),
	];
	if let TradeOutcome::Refused(why) | TradeOutcome::Failed(why) = trade.outcome() {
		details.push(text("Reason", why));
	}
	details.push(text("Date", local_datetime(trade.created_at.max(0) as u64)));
	details.push(id("Payment ID", &trade.fee_payment_id));
	details.push(id("Order ID", &trade.trade_id));
	details
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{payment, price, trade};
	use super::*;

	const NOW: u64 = 1_797_970_300;

	fn at(mut row: Payment, direction: &str) -> Payment {
		(row.direction, row.created_at) = (direction.into(), NOW as i64 - 300);
		row
	}

	fn find<'a>(details: &'a [Detail], label: &str) -> Option<&'a str> {
		details.iter().find(|detail| detail.label == label).map(|detail| detail.value.as_str())
	}

	#[test]
	fn an_order_has_a_line_per_state() {
		let line = order_line(&trade("accepted"), NOW);
		assert_eq!((line.title, line.sub.as_str(), line.amount.as_str()), ("USD → BTC", "5m ago", "$10.00"));
		assert_eq!((line.status.as_str(), line.status_tone, line.icon), ("Completed", "success", "arrow-up-right"));
		let sell = Trade { side: "sell".into(), ..trade("accepted") };
		assert_eq!((order_line(&sell, NOW).title, order_line(&sell, NOW).icon), ("BTC → USD", "arrow-down-right"));
		for (status, text, tone) in [
			("sent", "Awaiting result", "warning"),
			("uncertain", "Result delayed", "warning"),
			("rejected", "Rejected", "danger"),
			("send_failed", "Failed", "danger"),
		] {
			let line = order_line(&trade(status), NOW);
			assert_eq!((line.status.as_str(), line.status_tone), (text, tone), "{status}");
		}
	}

	#[test]
	fn a_payment_has_a_line_per_kind() {
		let table = [
			("lightning", "received", "Received", "Lightning · 5m ago", "+$1.00", "arrow-down"),
			("lightning", "sent", "Sent", "Lightning · 5m ago", "-$1.00", "arrow-up"),
			("offer", "sent", "Sent", "Bolt12 · 5m ago", "-$1.00", "arrow-up"),
			("stability", "received", "Received", "Settlement · 5m ago", "+$1.00", "arrow-down"),
			("onchain", "received", "Received", "On-chain · 5m ago", "+$1.00", "arrow-down"),
			("move_in", "moved", "Moved", "Splice in · 5m ago", "$1.00", "arrow-right"),
			("move_out", "sent", "Sent", "Splice out · 5m ago", "-$1.00", "arrow-up"),
			("close", "moved", "Moved", "Account close · 5m ago", "$1.00", "arrow-right"),
		];
		for (kind, direction, title, sub, amount, icon) in table {
			let line = payment_line(&at(payment(kind, "completed", None), direction), 900, price(), NOW);
			assert_eq!((line.title, line.sub.as_str(), line.amount.as_str(), line.icon), (title, sub, amount, icon));
		}
	}

	#[test]
	fn an_opened_account_is_no_splice() {
		let row = Payment { payment_id: "opening-1".into(), ..at(payment("move_in", "completed", None), "moved") };
		assert_eq!(payment_line(&row, 900, price(), NOW).sub, "Account opening · 5m ago");
	}

	#[test]
	fn a_payment_is_worth_what_it_was_then() {
		let old = Payment { price: Some(50_000.0), ..payment("lightning", "completed", None) };
		assert_eq!(payment_line(&old, 900, price(), NOW).amount, "-$0.50");
		assert_eq!(payment_line(&payment("lightning", "completed", None), 900, None, NOW).amount, "-1,000 sats");
	}

	#[test]
	fn a_payment_has_a_status_per_state() {
		let status = |kind: &str, status: &str, height| {
			let row = Payment { height, ..payment(kind, status, Some("e1")) };
			payment_line(&row, 900, None, NOW).status
		};
		assert_eq!(status("lightning", "completed", None), "Completed");
		assert_eq!(status("lightning", "pending", None), "Pending");
		assert_eq!(status("lightning", "failed", None), "Failed");
		assert_eq!(status("onchain", "pending", None), "0 of 3 confirmations");
		assert_eq!(status("onchain", "pending", Some(899)), "2 of 3 confirmations");
		assert_eq!(status("onchain", "completed", Some(800)), "Confirmed");
		assert_eq!(status("close", "pending", Some(900)), "1 of 6 confirmations");
		assert_eq!(status("move_in", "pending", None), "Pending");
		let unseen = payment("onchain", "pending", None);
		assert_eq!(payment_line(&unseen, 900, None, NOW).status, "Pending");
	}

	#[test]
	fn the_details_of_a_lightning_payment() {
		let row = Payment { fee_msat: 12_000, price: Some(100_000.0), usd_deducted: Some(0.4), ..payment("lightning", "completed", None) };
		let details = payment_details(&row, 900, price());
		for (label, value) in [
			("Direction", "Sent"),
			("Type", "Lightning"),
			("Amount", "$1.00 (1,000 sats)"),
			("BTC price", "$100,000.00"),
			("Fee", "$0.01 (12 sats)"),
			("From your dollars", "$0.40"),
			("Status", "Completed"),
			("Payment ID", "aa"),
		] {
			assert_eq!(find(&details, label), Some(value), "{label}");
		}
		assert_eq!((find(&details, "Transaction"), find(&details, "Confirmations")), (None, None));
	}

	#[test]
	fn the_details_of_an_on_chain_payment() {
		let row = Payment { height: Some(890), destination: Some("bc1q".into()), ..payment("onchain", "completed", Some("e1")) };
		let details = payment_details(&row, 900, None);
		assert_eq!((find(&details, "Address"), find(&details, "Confirmations")), (Some("bc1q"), Some("11")));
		let tx = details.iter().find(|detail| detail.label == "Transaction").unwrap();
		assert_eq!((tx.value.as_str(), tx.copy, tx.link.as_deref()), ("e1", true, Some("https://mempool.space/tx/e1")));
		assert_eq!(find(&details, "Payment ID"), None, "it is the transaction or a name of our own");
		assert_eq!(find(&details, "Fee"), None, "not known");
	}

	#[test]
	fn the_details_of_an_order_say_why_it_was_refused() {
		let details = order_details(&trade("accepted"));
		for (label, value) in [
			("Action", "USD → BTC"),
			("Amount", "$10.00"),
			("BTC amount", "0.00 009 900 BTC"),
			("BTC price", "$100,000.00"),
			("Fee", "$0.10"),
			("Status", "Completed"),
			("Payment ID", "fee0"),
			("Order ID", "7a11"),
		] {
			assert_eq!(find(&details, label), Some(value), "{label}");
		}
		assert_eq!(find(&details, "Reason"), None);
		assert!(find(&order_details(&trade("rejected")), "Reason").is_some());
	}
}
