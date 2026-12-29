//! The balance bar: how many dollars and how much bitcoin, and a handle to change it.

use wallet_engine::money::Side;
use wallet_engine::snapshot::WalletSnapshot;

use crate::format::format_usd;

/// All in cents. The handle stands at the dollars, so moving it right makes more of them.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Bar {
	pub usd: u64,
	pub total: u64,
	/// As far as the handle goes.
	pub least: u64,
	pub most: u64,
	pub lsp_limited: bool,
}

/// A smaller move is no trade.
const LEAST_ORDER: u64 = 100;

impl Bar {
	/// None without an account that holds something, or without a price.
	pub fn of(snapshot: &WalletSnapshot) -> Option<Self> {
		let channel = snapshot.channel.as_ref()?;
		let price = snapshot.price?.usd;
		let usd = (channel.usd * 100.0).round() as u64;
		let btc = (channel.btc_sats as f64 / 100_000_000.0 * price * 100.0).round() as u64;
		let total = usd + btc;
		(total > 0).then(|| Self {
			usd,
			total,
			least: usd.saturating_sub(channel.buy_max_cents),
			most: (usd + channel.sell_limit.max_cents).min(total),
			lsp_limited: channel.sell_limit.lsp_limited,
		})
	}

	pub fn hold(&self, at: u64) -> u64 {
		at.max(self.least).min(self.most)
	}

	/// The trade that letting go here asks for.
	pub fn order(&self, at: u64) -> Option<(Side, u64)> {
		let at = self.hold(at);
		let (side, cents) = if at > self.usd { (Side::Sell, at - self.usd) } else { (Side::Buy, self.usd - at) };
		(cents >= LEAST_ORDER).then_some((side, cents))
	}

	pub fn share(&self, at: u64) -> String {
		let usd = (at * 100 + self.total / 2) / self.total;
		format!("{usd}% USD · {}% BTC", 100 - usd.min(100))
	}

	/// The line above the bar, empty while the handle rests.
	pub fn heading(&self, at: u64) -> String {
		if at == self.usd {
			return String::new();
		}
		if at >= self.most && self.most > self.usd {
			let limit = format_usd((self.most - self.usd) as f64 / 100.0);
			let why = if self.lsp_limited {
				"Limited by Stable Channels' available funding."
			} else {
				"Keeps a small BTC reserve in the channel."
			};
			return format!("Maximum additional trade: {limit}. {why}");
		}
		self.share(at)
	}
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{account, channel, empty};
	use super::*;
	use wallet_engine::money::SellLimit;
	use wallet_engine::snapshot::ChannelSnapshot;

	/// $60 and $40, at most $35 more dollars.
	fn bar() -> Bar {
		Bar::of(&account()).unwrap()
	}

	#[test]
	fn the_bar_shows_the_account() {
		assert_eq!(bar(), Bar { usd: 6_000, total: 10_000, least: 0, most: 9_500, lsp_limited: false });
		assert_eq!(Bar::of(&empty()), None);
		assert_eq!(Bar::of(&WalletSnapshot { price: None, ..account() }), None);
		let nothing = ChannelSnapshot { usd: 0.0, btc_sats: 0, ..channel() };
		assert_eq!(Bar::of(&WalletSnapshot { channel: Some(nothing), ..account() }), None);
	}

	#[test]
	fn the_handle_stops_at_the_limits() {
		for (at, held) in [(0, 0), (4_000, 4_000), (9_500, 9_500), (9_501, 9_500), (10_000, 9_500)] {
			assert_eq!(bar().hold(at), held);
		}
		let short = ChannelSnapshot { buy_max_cents: 2_000, sell_limit: SellLimit { max_cents: 0, lsp_limited: true }, ..channel() };
		let short = Bar::of(&WalletSnapshot { channel: Some(short), ..account() }).unwrap();
		assert_eq!((short.hold(0), short.hold(10_000)), (4_000, 6_000));
	}

	#[test]
	fn letting_go_asks_for_a_trade_of_at_least_a_dollar() {
		let table = [
			(6_000, None),
			(6_099, None),
			(5_901, None),
			(6_100, Some((Side::Sell, 100))),
			(5_900, Some((Side::Buy, 100))),
			(0, Some((Side::Buy, 6_000))),
			(10_000, Some((Side::Sell, 3_500))),
		];
		for (at, order) in table {
			assert_eq!(bar().order(at), order, "{at}");
		}
	}

	#[test]
	fn the_line_above_follows_the_handle() {
		assert_eq!(bar().heading(6_000), "");
		assert_eq!(bar().heading(7_000), "70% USD · 30% BTC");
		assert_eq!(bar().heading(0), "0% USD · 100% BTC");
		assert_eq!(bar().heading(9_999), "Maximum additional trade: $35.00. Keeps a small BTC reserve in the channel.");
		let short = Bar { lsp_limited: true, ..bar() };
		assert_eq!(short.heading(9_500), "Maximum additional trade: $35.00. Limited by Stable Channels' available funding.");
	}
}
