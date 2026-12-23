//! What someone types as an amount.

use wallet_engine::money::usable_price;
use wallet_engine::snapshot::ShownPrice;

use crate::format::{format_sats, format_usd};

const SATS_IN_BTC: f64 = 100_000_000.0;
/// More than all bitcoin at any price, and still exact.
const MAX_DIGITS: usize = 12;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum EntryUnit {
	#[default]
	Usd,
	/// For the time without a price.
	Sats,
}

/// Only a trusted price turns dollars into sats.
pub fn unit_for(price: Option<ShownPrice>) -> EntryUnit {
	if price.is_some_and(|price| price.trusted) {
		EntryUnit::Usd
	} else {
		EntryUnit::Sats
	}
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Entry {
	pub text: String,
	pub unit: EntryUnit,
}

impl Entry {
	/// Takes what the field holds now and keeps the part that is an amount.
	pub fn type_in(&mut self, typed: &str) {
		let decimals = match self.unit {
			EntryUnit::Usd => 2,
			EntryUnit::Sats => 0,
		};
		let typed = if decimals > 0 { with_point(typed) } else { typed.to_string() };
		let (whole, fraction) = match typed.split_once('.') {
			Some((whole, fraction)) => (whole, Some(fraction)),
			None => (typed.as_str(), None),
		};
		let digits = |text: &str, most: usize| text.chars().filter(char::is_ascii_digit).take(most).collect::<String>();
		let mut whole = digits(whole, MAX_DIGITS);
		if let Some(first) = whole.find(|c| c != '0').or(whole.len().checked_sub(1)) {
			whole.drain(..first);
		}
		self.text = match fraction {
			Some(fraction) if decimals > 0 => {
				let whole = if whole.is_empty() { "0" } else { &whole };
				format!("{whole}.{}", digits(fraction, decimals))
			},
			_ => whole,
		};
	}

	/// Whole cents, without going through a float. None in sats or without an amount.
	pub fn cents(&self) -> Option<u64> {
		if self.unit != EntryUnit::Usd {
			return None;
		}
		let (whole, fraction) = self.text.split_once('.').unwrap_or((&self.text, ""));
		let whole: u64 = whole.parse().ok()?;
		let fraction: u64 = format!("{fraction:0<2}").parse().ok()?;
		whole.checked_mul(100)?.checked_add(fraction)
	}

	pub fn sats(&self, price: Option<f64>) -> Option<u64> {
		match self.unit {
			EntryUnit::Sats => self.text.parse().ok(),
			EntryUnit::Usd => {
				let price = price.filter(|price| usable_price(*price))?;
				Some((self.cents()? as f64 / 100.0 / price * SATS_IN_BTC).round() as u64)
			},
		}
	}

	/// The same amount in the other unit, empty when that needs a price there is not.
	pub fn other(&self, price: Option<f64>) -> String {
		let Some(price) = price.filter(|price| usable_price(*price)) else { return String::new() };
		let sats = self.sats(Some(price)).unwrap_or(0);
		match self.unit {
			EntryUnit::Usd => format!("{} sats", format_sats(sats)),
			EntryUnit::Sats => format_usd(sats as f64 / SATS_IN_BTC * price),
		}
	}
}

/// A single comma with at most two digits behind it is a decimal comma. Other commas only group digits.
fn with_point(typed: &str) -> String {
	let decimal = !typed.contains('.')
		&& typed.split_once(',').is_some_and(|(_, rest)| rest.len() <= 2 && rest.chars().all(|c| c.is_ascii_digit()));
	if decimal {
		typed.replace(',', ".")
	} else {
		typed.replace(',', "")
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn usd(text: &str) -> Entry {
		Entry { text: text.into(), unit: EntryUnit::Usd }
	}

	fn sats(text: &str) -> Entry {
		Entry { text: text.into(), unit: EntryUnit::Sats }
	}

	#[test]
	fn typing_keeps_only_an_amount() {
		let table = [
			("1,234.567", "1234.56"),
			(" 5 ", "5"),
			("1e9", "19"),
			(".5", "0.5"),
			("1.2.3", "1.23"),
			("-3", "3"),
			("007", "7"),
			("0.05", "0.05"),
			("0", "0"),
			("5.", "5."),
			("$20", "20"),
			("12,50", "12.50"),
			("12,", "12."),
			("1,234", "1234"),
			("1,234,567", "1234567"),
			("", ""),
			("abc", ""),
			("1234567890123456", "123456789012"),
		];
		for (typed, kept) in table {
			let mut entry = usd("");
			entry.type_in(typed);
			assert_eq!(entry.text, kept, "{typed}");
		}
		let mut entry = sats("");
		entry.type_in("1,000.5");
		assert_eq!(entry.text, "1000", "sats have no fractions");
	}

	#[test]
	fn an_amount_is_exact_to_the_cent() {
		for (text, cents) in [("0", Some(0)), ("", None), ("5.", Some(500)), ("0.1", Some(10)), ("0.29", Some(29)), ("1234.56", Some(123_456))] {
			assert_eq!(usd(text).cents(), cents, "{text}");
		}
		assert_eq!(sats("100").cents(), None);
	}

	#[test]
	fn dollars_need_a_price_to_become_sats() {
		assert_eq!(usd("10").sats(Some(100_000.0)), Some(10_000));
		assert_eq!(usd("10").sats(None), None);
		assert_eq!(usd("10").sats(Some(0.0)), None);
		assert_eq!(usd("").sats(Some(100_000.0)), None);
		assert_eq!(sats("250").sats(None), Some(250));
	}

	#[test]
	fn the_line_below_shows_the_other_unit() {
		assert_eq!(usd("10").other(Some(100_000.0)), "10,000 sats");
		assert_eq!(usd("").other(Some(100_000.0)), "0 sats");
		assert_eq!(usd("10").other(None), "");
		assert_eq!(sats("10000").other(Some(100_000.0)), "$10.00");
		assert_eq!(sats("10000").other(None), "");
	}
}
