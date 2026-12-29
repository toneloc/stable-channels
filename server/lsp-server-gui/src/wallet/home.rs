//! What the Home page shows and which of its buttons work.

use wallet_engine::engine::Phase;
use wallet_engine::snapshot::WalletSnapshot;

use super::WalletState;
use crate::format::{format_amount_sats, format_usd};
use crate::state::DisplayUnit;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Buttons {
	pub send: bool,
	pub receive: bool,
	pub buy: bool,
	pub sell: bool,
	/// Why something is off, when the page does not say it anyway.
	pub note: Option<&'static str>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Balance {
	pub big: String,
	pub small: String,
}

const GET_STARTED: &str = "Receive funds to get started.";
const NO_PRICE: &str = "Buying and selling wait for a current bitcoin price.";
const OPEN_ORDER: &str = "Your last order is still being processed.";
const NO_SELLING: &str =
	"BTC → USD is unavailable right now. Stable Channels needs more funds on its side of your Lightning account.";

pub fn buttons(state: &WalletState, snapshot: &WalletSnapshot) -> Buttons {
	if *state != WalletState::Open(Phase::Running) {
		return Buttons::default();
	}
	let account = snapshot.channel.as_ref().filter(|channel| channel.ready);
	let priced = snapshot.price.is_some_and(|price| price.trusted);
	let trading = account.filter(|channel| channel.usable && priced && snapshot.open_trade.is_none());
	let note = if snapshot.total_sats == 0 {
		Some(GET_STARTED)
	} else if account.is_none() {
		None
	} else if !priced {
		Some(NO_PRICE)
	} else if snapshot.open_trade.is_some() {
		Some(OPEN_ORDER)
	} else {
		account.filter(|channel| channel.sell_limit.max_cents == 0 && channel.sell_limit.lsp_limited).map(|_| NO_SELLING)
	};
	Buttons {
		send: account.is_some_and(|channel| channel.spendable_sats > 0) || snapshot.onchain.spendable_sats > 0,
		receive: true,
		buy: trading.is_some_and(|channel| channel.buy_max_cents > 0),
		sell: trading.is_some_and(|channel| channel.sell_limit.max_cents > 0),
		note,
	}
}

pub fn balance(snapshot: &WalletSnapshot, in_btc: bool) -> Balance {
	let btc = btc_text(snapshot.total_sats);
	let usd = match snapshot.price {
		Some(price) => Some(format_amount_sats(snapshot.total_sats, DisplayUnit::Usd, Some(price.usd))),
		None if snapshot.total_sats == 0 => Some(format_usd(0.0)),
		None => None,
	};
	if in_btc {
		Balance { big: btc, small: usd.unwrap_or_else(|| "—".into()) }
	} else {
		Balance { big: usd.unwrap_or_else(|| "Fetching price...".into()), small: btc }
	}
}

/// "0.00 190 079 BTC": the groups make the sats readable.
pub fn btc_text(sats: u64) -> String {
	let (whole, rest) = (sats / 100_000_000, sats % 100_000_000);
	format!("{whole}.{:02} {:03} {:03} BTC", rest / 1_000_000, rest / 1_000 % 1_000, rest % 1_000)
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{account, channel, empty, only_onchain, running};
	use super::*;
	use wallet_engine::money::SellLimit;
	use wallet_engine::snapshot::{ChannelSnapshot, ShownPrice};
	use wallet_engine::store::trades::Trade;

	fn with(channel: ChannelSnapshot) -> WalletSnapshot {
		WalletSnapshot { channel: Some(channel), ..account() }
	}

	fn on(send: bool, receive: bool, buy: bool, sell: bool, note: Option<&'static str>) -> Buttons {
		Buttons { send, receive, buy, sell, note }
	}

	#[test]
	fn a_button_works_only_when_its_action_can() {
		let limit = |max_cents, lsp_limited| SellLimit { max_cents, lsp_limited };
		let untrusted = Some(ShownPrice { usd: 100_000.0, trusted: false });
		let table = [
			("an account", account(), on(true, true, true, true, None)),
			("nothing yet", empty(), on(false, true, false, false, Some(GET_STARTED))),
			("only on-chain", only_onchain(5_000), on(true, true, false, false, None)),
			("unconfirmed on-chain", { let mut s = only_onchain(5_000); s.onchain.spendable_sats = 0; s }, on(false, true, false, false, None)),
			("no dollars", with(ChannelSnapshot { buy_max_cents: 0, ..channel() }), on(true, true, false, true, None)),
			("only dollars", with(ChannelSnapshot { sell_limit: limit(0, false), ..channel() }), on(true, true, true, false, None)),
			("the provider is short", with(ChannelSnapshot { sell_limit: limit(0, true), ..channel() }), on(true, true, true, false, Some(NO_SELLING))),
			("the provider is away", with(ChannelSnapshot { usable: false, ..channel() }), on(true, true, false, false, None)),
			("not confirmed", with(ChannelSnapshot { ready: false, usable: false, ..channel() }), on(false, true, false, false, None)),
			("no price", WalletSnapshot { price: None, ..account() }, on(true, true, false, false, Some(NO_PRICE))),
			("an old price", WalletSnapshot { price: untrusted, ..account() }, on(true, true, false, false, Some(NO_PRICE))),
			("an open order", WalletSnapshot { open_trade: Some(trade()), ..account() }, on(true, true, false, false, Some(OPEN_ORDER))),
		];
		for (name, snapshot, expected) in table {
			assert_eq!(buttons(&running(), &snapshot), expected, "{name}");
		}
	}

	#[test]
	fn nothing_works_while_the_wallet_does_not_run() {
		let retrying = Phase::Retrying { reason: "x".into(), local: false, seconds: 4 };
		for state in [WalletState::Opening, WalletState::Open(Phase::Starting), WalletState::Open(retrying), WalletState::Closing] {
			assert_eq!(buttons(&state, &account()), Buttons::default(), "{state:?}");
		}
	}

	#[test]
	fn bitcoin_is_written_in_groups() {
		for (sats, text) in [(190_079, "0.00 190 079 BTC"), (0, "0.00 000 000 BTC"), (123_456_789, "1.23 456 789 BTC"), (1, "0.00 000 001 BTC")] {
			assert_eq!(btc_text(sats), text);
		}
	}

	#[test]
	fn the_balance_shows_both_units() {
		let of = |snapshot: &WalletSnapshot, in_btc| {
			let balance = balance(snapshot, in_btc);
			(balance.big, balance.small)
		};
		let pair = |big: &str, small: &str| (big.to_string(), small.to_string());
		assert_eq!(of(&account(), false), pair("$100.00", "0.00 100 000 BTC"));
		assert_eq!(of(&account(), true), pair("0.00 100 000 BTC", "$100.00"));
		let unpriced = WalletSnapshot { price: None, ..account() };
		assert_eq!(of(&unpriced, false), pair("Fetching price...", "0.00 100 000 BTC"));
		assert_eq!(of(&unpriced, true), pair("0.00 100 000 BTC", "—"));
		assert_eq!(of(&WalletSnapshot::default(), false), pair("$0.00", "0.00 000 000 BTC"));
	}

	fn trade() -> Trade {
		super::super::fixtures::trade("sent")
	}
}
