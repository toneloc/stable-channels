//! The wallet's Settings: which pages there are and what stands on them.

use std::path::{Path, PathBuf};

use dioxus::prelude::*;
use wallet_engine::snapshot::WalletSnapshot;

use super::home::btc_text;
use super::{WalletCtx, WalletPage};
use crate::format::format_usd;
use crate::zip::{archive, end_of};

/// The page behind a row.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Setting {
	Position,
	Account,
	Backup,
	Appearance,
	Background,
	Access,
	Node,
	Lsp,
	Logs,
	About,
}

impl Setting {
	pub fn title(self) -> &'static str {
		match self {
			Self::Position => "Stable position",
			Self::Account => "Lightning account",
			Self::Backup => "Backup",
			Self::Appearance => "Appearance",
			Self::Background => "Background",
			Self::Access => "App access",
			Self::Node => "Node",
			Self::Lsp => "LSP",
			Self::Logs => "Logs",
			Self::About => "About",
		}
	}
}

impl WalletCtx {
	/// Without a page it is the list of them.
	pub fn open_setting(mut self, setting: Option<Setting>) {
		self.setting.set(setting);
		self.page.set(WalletPage::Settings);
	}

	/// What Escape does when nothing is open on top. True when there was a page to leave.
	pub fn leave_setting(mut self) -> bool {
		let is_open = *self.page.peek() == WalletPage::Settings && self.setting.peek().is_some();
		if is_open {
			self.setting.set(None);
		}
		is_open
	}
}

/// The dollars, what stands behind them and how far that is from the target.
#[derive(Clone, PartialEq, Debug)]
pub struct Position {
	pub target: String,
	pub backing: String,
	pub native: String,
	pub distance: String,
	pub status: &'static str,
	pub is_off: bool,
}

/// Below these nobody pays anybody. The same as in the engine.
const SMALLEST_PERCENT: f64 = 0.1;
const SMALLEST_USD: f64 = 0.25;

impl Position {
	pub fn of(wallet: &WalletSnapshot) -> Option<Self> {
		let channel = wallet.channel.as_ref().filter(|channel| channel.usd > 0.0)?;
		let price = wallet.price.filter(|price| price.trusted);
		let off = price.map(|price| channel.usd_sats as f64 / 1e8 * price.usd - channel.usd);
		let percent = off.map(|off| off / channel.usd * 100.0);
		let is_off = off.zip(percent).is_some_and(|(off, percent)| off.abs() >= SMALLEST_USD && percent.abs() >= SMALLEST_PERCENT);
		let distance = match percent {
			None => "Unknown".to_string(),
			Some(percent) if percent.abs() < 0.005 => "On target".to_string(),
			Some(percent) => format!("{:.2}% {}", percent.abs(), if percent > 0.0 { "above" } else { "below" }),
		};
		let status = match off {
			None => "Waiting for a current bitcoin price",
			Some(_) if !is_off => "Stable",
			Some(off) if off > 0.0 => "Your wallet pays the difference to the provider",
			Some(_) => "The provider pays the difference to you",
		};
		Some(Self {
			target: format_usd(channel.usd),
			backing: btc_text(channel.usd_sats),
			native: btc_text(channel.btc_sats),
			distance,
			status,
			is_off,
		})
	}
}

/// So much of each log is enough to help somebody.
const LOG_BYTES: u64 = 20 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LogsError {
	Nothing,
	NotSaved,
}

impl std::fmt::Display for LogsError {
	fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
		f.write_str(match self {
			Self::Nothing => "No logs available",
			Self::NotSaved => "Failed to save logs",
		})
	}
}

/// Blocks.
pub fn write_logs(logs: &[PathBuf], target: &Path) -> Result<(), LogsError> {
	let read = |log: &PathBuf| Some((log.file_name()?.to_str()?.to_string(), end_of(log, LOG_BYTES).ok()?));
	let files: Vec<_> = logs.iter().filter_map(read).collect();
	if files.is_empty() {
		return Err(LogsError::Nothing);
	}
	std::fs::write(target, archive(&files)).map_err(|_| LogsError::NotSaved)
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::wallet::fixtures;
	use wallet_engine::snapshot::{ChannelSnapshot, ShownPrice};

	#[test]
	fn the_distance_from_the_target_has_a_direction() {
		let at = |usd: f64| {
			let channel = ChannelSnapshot { usd: 60.0, usd_sats: 60_000, ..fixtures::channel() };
			Position::of(&WalletSnapshot { price: Some(ShownPrice { usd, trusted: true }), channel: Some(channel), ..fixtures::account() }).unwrap()
		};
		let table = [
			(100_000.0, "On target", "Stable"),
			// Under 25 cents nothing is paid, whatever the percentage says.
			(100_200.0, "0.20% above", "Stable"),
			(101_000.0, "1.00% above", "Your wallet pays the difference to the provider"),
			(99_000.0, "1.00% below", "The provider pays the difference to you"),
		];
		for (usd, distance, status) in table {
			let position = at(usd);
			assert_eq!((position.distance.as_str(), position.status), (distance, status), "{usd}");
		}
		assert_eq!((at(100_000.0).target.as_str(), at(100_000.0).backing.as_str()), ("$60.00", "0.00 060 000 BTC"));
	}

	#[test]
	fn without_dollars_or_a_price_there_is_less_to_say() {
		assert_eq!(Position::of(&fixtures::empty()), None);
		let none = ChannelSnapshot { usd: 0.0, ..fixtures::channel() };
		assert_eq!(Position::of(&WalletSnapshot { channel: Some(none), ..fixtures::account() }), None);
		let old = WalletSnapshot { price: Some(ShownPrice { usd: 100_000.0, trusted: false }), ..fixtures::account() };
		let position = Position::of(&old).unwrap();
		assert_eq!((position.distance.as_str(), position.status), ("Unknown", "Waiting for a current bitcoin price"));
	}

	#[test]
	fn the_logs_go_into_one_file() {
		let folder = tempfile::tempdir().unwrap();
		let target = folder.path().join("logs.zip");
		assert_eq!(write_logs(&[], &target), Err(LogsError::Nothing));
		let log = folder.path().join("audit_log.txt");
		std::fs::write(&log, "opened\n").unwrap();
		write_logs(&[log.clone(), folder.path().join("gone.log")], &target).unwrap();
		let bytes = std::fs::read(&target).unwrap();
		assert!(bytes.windows(13).any(|part| part == b"audit_log.txt"));
		assert_eq!(write_logs(&[log], &folder.path().join("no/folder.zip")), Err(LogsError::NotSaved));
		assert_eq!(LogsError::Nothing.to_string(), "No logs available");
	}
}
