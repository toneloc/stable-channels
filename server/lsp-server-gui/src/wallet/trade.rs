//! Buying and selling: the amount, the check step and the result.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use wallet_engine::money::{min_trade_usd, trade_preview, Side, TradeRefusal};
use wallet_engine::snapshot::WalletSnapshot;
use wallet_engine::store::trades::TradeOutcome;
use wallet_engine::wallet::TradePlaced;

use super::amounts::{Entry, EntryUnit};
use super::home::btc_text;
use super::{aside, WalletCtx, WalletDialog};
use crate::format::format_usd;
use crate::lock::Guard;
use crate::platform::sleep_ms;

#[derive(Clone, PartialEq, Debug, Default)]
pub enum TradeStep {
	#[default]
	Amount,
	Check { cents: u64, price: f64 },
	/// The request is on its way to the engine.
	Sending { cents: u64, price: f64 },
	Result { trade_id: String, outcome: TradeOutcome },
}

#[derive(Clone, PartialEq, Debug)]
pub struct TradeForm {
	pub side: Side,
	pub entry: Entry,
	pub step: TradeStep,
	pub error: Option<String>,
}

impl Default for TradeForm {
	fn default() -> Self {
		Self::new(Side::Buy, None)
	}
}

impl TradeForm {
	pub fn new(side: Side, cents: Option<u64>) -> Self {
		let mut form = Self { side, entry: Entry::default(), step: TradeStep::Amount, error: None };
		if let Some(cents) = cents {
			form.fill(cents);
		}
		form
	}

	fn fill(&mut self, cents: u64) {
		self.entry = Entry { text: format!("{}.{:02}", cents / 100, cents % 100), unit: EntryUnit::Usd };
		self.error = None;
	}

	pub fn type_in(&mut self, text: &str) {
		self.entry.type_in(text);
		self.error = None;
	}

	pub fn take_all(&mut self, snapshot: &WalletSnapshot) {
		self.fill(most(self.side, snapshot));
	}

	/// While the request is on its way nothing else may happen here.
	pub fn busy(&self) -> bool {
		matches!(self.step, TradeStep::Sending { .. })
	}

	/// From the amount to the check step.
	pub fn next(&mut self, snapshot: &WalletSnapshot) {
		if self.step != TradeStep::Amount {
			return;
		}
		match self.check(snapshot) {
			Ok((cents, price)) => {
				self.step = TradeStep::Check { cents, price };
				self.error = None;
			},
			Err(refusal) => self.error = Some(refusal.to_string()),
		}
	}

	/// What the screen can tell already. The engine checks everything again.
	fn check(&self, snapshot: &WalletSnapshot) -> Result<(u64, f64), TradeRefusal> {
		let cents = self.entry.cents().filter(|cents| *cents > 0).ok_or(TradeRefusal::NoAmount)?;
		let channel = snapshot.channel.as_ref().filter(|channel| channel.ready).ok_or(TradeRefusal::NoChannel)?;
		let price = snapshot.price.filter(|price| price.trusted).ok_or(TradeRefusal::NoPrice)?.usd;
		if cents > most(self.side, snapshot) {
			return Err(match self.side {
				Side::Buy => TradeRefusal::MoreThanUsd,
				Side::Sell => TradeRefusal::AboveLimit(channel.sell_limit),
			});
		}
		let min_usd = min_trade_usd(price);
		let everything = self.side == Side::Buy && cents == channel.buy_max_cents;
		if (cents as f64) < (min_usd * 100.0).round() && !everything {
			return Err(TradeRefusal::TooSmall { min_usd, or_everything: self.side == Side::Buy });
		}
		Ok((cents, price))
	}

	pub fn back(&mut self) {
		if matches!(self.step, TradeStep::Check { .. }) {
			self.step = TradeStep::Amount;
			self.error = None;
		}
	}

	/// What to send, given out once.
	pub fn confirm(&mut self) -> Option<(Side, u64, f64)> {
		let TradeStep::Check { cents, price } = self.step else { return None };
		self.step = TradeStep::Sending { cents, price };
		self.error = None;
		Some((self.side, cents, price))
	}

	pub fn placed(&mut self, answer: Result<TradePlaced, TradeRefusal>, snapshot: &WalletSnapshot) {
		let TradeStep::Sending { cents, .. } = self.step else { return };
		match answer {
			Ok(placed) => self.step = TradeStep::Result { trade_id: placed.trade_id, outcome: TradeOutcome::Waiting },
			Err(refusal) => {
				let price = snapshot.price.filter(|price| price.trusted && refusal == TradeRefusal::PriceMoved);
				self.step = price.map_or(TradeStep::Amount, |price| TradeStep::Check { cents, price: price.usd });
				self.error = Some(refusal.to_string());
			},
		}
	}
}

fn most(side: Side, snapshot: &WalletSnapshot) -> u64 {
	snapshot.channel.as_ref().map_or(0, |channel| match side {
		Side::Buy => channel.buy_max_cents,
		Side::Sell => channel.sell_limit.max_cents,
	})
}

/// The line under the amount.
pub fn limit_text(side: Side, snapshot: &WalletSnapshot) -> String {
	let dollars = format_usd(most(side, snapshot) as f64 / 100.0);
	match (side, &snapshot.channel) {
		(Side::Buy, _) => format!("Max: {dollars}"),
		(Side::Sell, Some(channel)) => TradeRefusal::AboveLimit(channel.sell_limit).to_string(),
		(Side::Sell, None) => format!("Maximum additional trade: {dollars}"),
	}
}

pub fn rows(side: Side, cents: u64, price: f64) -> [(String, String); 4] {
	let preview = trade_preview(cents, price);
	let gets = match side {
		Side::Buy => btc_text(preview.gets_sats),
		Side::Sell => format_usd(preview.gets_usd),
	};
	[
		("Amount".into(), format_usd(preview.amount_usd)),
		("Fee (1%)".into(), format_usd(preview.fee_usd)),
		("BTC price".into(), format_usd(price)),
		("You receive".into(), gets),
	]
}

pub struct Shown {
	/// None while it runs.
	pub icon: Option<&'static str>,
	pub tone: &'static str,
	pub title: &'static str,
	pub text: &'static str,
	pub done: bool,
}

pub fn result(outcome: &TradeOutcome) -> Shown {
	let (icon, tone, title, text) = match outcome {
		TradeOutcome::Waiting => (
			None,
			"",
			"Order pending",
			"Your balance changes when the provider confirms the order. Do not place this order again while its result is unknown.",
		),
		TradeOutcome::Delayed => (
			None,
			"",
			"Order result delayed",
			"This takes longer than usual. Keep the app open and online. Your balance changes when the order finishes. Please don't place it again.",
		),
		TradeOutcome::Done => (Some("check"), "success", "Order confirmed", "Your order has been confirmed."),
		TradeOutcome::Refused(why) => (Some("x"), "danger", "Order rejected", *why),
		TradeOutcome::Failed(why) => (Some("x"), "danger", "Order failed", *why),
	};
	Shown { icon, tone, title, text, done: icon.is_some() }
}

/// Sends the order on the check step, after the app password when payments need it: its fee is a payment.
pub fn place(wallet: WalletCtx) {
	wallet.lock.guard(Guard::Payment, move || place_now(wallet));
}

/// Follows the order for as long as its result is on screen.
fn place_now(wallet: WalletCtx) {
	let mut form = wallet.trade;
	let Some((side, cents, price)) = form.write().confirm() else { return };
	let handle = wallet.handle();
	spawn_forever(async move {
		let answer = match &handle {
			Some(handle) => handle.place_trade(side, cents, price).await,
			None => Err(TradeRefusal::LspOffline),
		};
		form.write().placed(answer, &wallet.snapshot.peek());
		let Some(handle) = handle else { return };
		loop {
			let TradeStep::Result { trade_id, outcome } = form.peek().step.clone() else { return };
			let open = matches!(&*wallet.dialog.peek(), Some(WalletDialog::Trade { .. }));
			if !open || !matches!(outcome, TradeOutcome::Waiting | TradeOutcome::Delayed) {
				return;
			}
			let (reader, id) = (handle.clone(), trade_id.clone());
			let now = aside(move || reader.trade(&id)).await.and_then(Result::ok).flatten().map(|trade| trade.outcome());
			// The dialog may show another order by now.
			let same = matches!(&form.peek().step, TradeStep::Result { trade_id: shown, .. } if *shown == trade_id);
			if let Some(now) = now.filter(|now| same && *now != outcome) {
				form.write().step = TradeStep::Result { trade_id, outcome: now };
			}
			sleep_ms(500).await;
		}
	});
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{account, channel, price};
	use super::*;
	use wallet_engine::money::SellLimit;
	use wallet_engine::snapshot::{ChannelSnapshot, ShownPrice};

	fn form(side: Side, text: &str) -> TradeForm {
		let mut form = TradeForm::new(side, None);
		form.entry.type_in(text);
		form
	}

	fn placed() -> TradePlaced {
		TradePlaced { trade_id: "7a11".into(), fee_payment_id: "fee0".into() }
	}

	#[test]
	fn only_an_amount_that_can_be_traded_is_checked() {
		let ok = |side, text: &str, cents| (side, text.to_string(), account(), Ok(cents));
		let no = |side, text: &str, snapshot, error: &str| (side, text.to_string(), snapshot, Err(error.to_string()));
		let short = ChannelSnapshot { sell_limit: SellLimit { max_cents: 200, lsp_limited: true }, ..channel() };
		let table = [
			ok(Side::Buy, "60", 6_000),
			ok(Side::Buy, "0.50", 50),
			ok(Side::Sell, "35", 3_500),
			no(Side::Buy, "", account(), "Enter a valid amount"),
			no(Side::Buy, "0", account(), "Enter a valid amount"),
			no(Side::Buy, "60.01", account(), "more than your USD balance"),
			no(Side::Sell, "35.01", account(), "Maximum additional trade: $35.00"),
			no(Side::Sell, "3", WalletSnapshot { channel: Some(short), ..account() }, "available funding"),
			no(Side::Sell, "0.05", account(), "too small"),
			no(Side::Buy, "5", WalletSnapshot { price: None, ..account() }, "price is needed"),
			no(Side::Buy, "5", WalletSnapshot { price: Some(ShownPrice { usd: 1.0, trusted: false }), ..account() }, "price is needed"),
			no(Side::Buy, "5", WalletSnapshot { channel: None, ..account() }, "no open channel"),
		];
		for (side, text, snapshot, expected) in table {
			let mut form = form(side, &text);
			form.next(&snapshot);
			match expected {
				Ok(cents) => assert_eq!((form.step, form.error), (TradeStep::Check { cents, price: 100_000.0 }, None), "{text}"),
				Err(error) => {
					assert_eq!(form.step, TradeStep::Amount, "{text}");
					assert!(form.error.as_ref().is_some_and(|shown| shown.contains(&error)), "{text}: {:?}", form.error);
				},
			}
		}
		let few = ChannelSnapshot { buy_max_cents: 4, ..channel() };
		let mut all = form(Side::Buy, "0.04");
		all.next(&WalletSnapshot { channel: Some(few), ..account() });
		assert_eq!(all.step, TradeStep::Check { cents: 4, price: 100_000.0 }, "the last cents may always go");
	}

	#[test]
	fn a_second_click_sends_nothing() {
		let mut form = form(Side::Buy, "10");
		assert_eq!(form.confirm(), None, "not before the check step");
		form.next(&account());
		assert_eq!(form.confirm(), Some((Side::Buy, 1_000, 100_000.0)));
		assert!(form.busy());
		assert_eq!(form.confirm(), None);
		form.back();
		form.next(&account());
		assert!(form.busy(), "nothing else moves while it is on its way");
		form.placed(Ok(placed()), &account());
		assert_eq!(form.step, TradeStep::Result { trade_id: "7a11".into(), outcome: TradeOutcome::Waiting });
		assert_eq!(form.confirm(), None);
	}

	#[test]
	fn a_refused_trade_keeps_what_was_typed() {
		let mut form = form(Side::Buy, "10");
		form.next(&account());
		form.confirm();
		form.placed(Err(TradeRefusal::Settling), &account());
		assert_eq!((form.step.clone(), form.entry.text.as_str()), (TradeStep::Amount, "10"));
		assert!(form.error.unwrap().contains("still settling"));
	}

	#[test]
	fn a_moved_price_is_reviewed_again_at_the_new_one() {
		let mut form = form(Side::Buy, "10");
		form.next(&account());
		form.confirm();
		let moved = WalletSnapshot { price: Some(ShownPrice { usd: 90_000.0, trusted: true }), ..account() };
		form.placed(Err(TradeRefusal::PriceMoved), &moved);
		assert_eq!(form.step, TradeStep::Check { cents: 1_000, price: 90_000.0 });
		assert!(form.error.unwrap().contains("price moved"));
	}

	#[test]
	fn the_check_step_shows_the_fee_and_what_comes_out() {
		let text = |side| rows(side, 1_000, 100_000.0).map(|(label, value)| format!("{label}: {value}")).join(" / ");
		assert_eq!(text(Side::Buy), "Amount: $10.00 / Fee (1%): $0.10 / BTC price: $100,000.00 / You receive: 0.00 009 900 BTC");
		assert_eq!(text(Side::Sell), "Amount: $10.00 / Fee (1%): $0.10 / BTC price: $100,000.00 / You receive: $9.90");
	}

	#[test]
	fn the_largest_amount_fills_the_field() {
		let mut form = TradeForm::new(Side::Sell, None);
		form.take_all(&account());
		assert_eq!(form.entry.text, "35.00");
		assert_eq!(TradeForm::new(Side::Buy, Some(1_234)).entry.text, "12.34");
		assert_eq!(price().unwrap().usd, 100_000.0);
	}

	#[test]
	fn a_result_is_final_only_when_the_provider_decided() {
		let table = [
			(TradeOutcome::Waiting, "Order pending", false),
			(TradeOutcome::Delayed, "Order result delayed", false),
			(TradeOutcome::Done, "Order confirmed", true),
			(TradeOutcome::Refused("The market moved."), "Order rejected", true),
			(TradeOutcome::Failed("No fee was paid."), "Order failed", true),
		];
		for (outcome, title, done) in table {
			let shown = result(&outcome);
			assert_eq!((shown.title, shown.done), (title, done));
			assert!(!shown.text.contains(';'));
			if !done {
				assert!(shown.text.contains("again"), "{title} warns against a second order");
			}
		}
		assert_eq!(result(&TradeOutcome::Refused("The market moved.")).text, "The market moved.");
	}
}
