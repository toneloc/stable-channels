//! Wallets in the states the tests need.

use wallet_engine::engine::Phase;
use wallet_engine::money::SellLimit;
use wallet_engine::node::{OnchainView, Outpoint};
use wallet_engine::snapshot::{ChannelSnapshot, ShownPrice, WalletSnapshot};

use super::WalletState;
use crate::state::{AppCtx, Connection, Forms, Nav, Prefs};

/// The app around the wallet. Must run inside a component.
pub fn app() -> AppCtx {
	AppCtx::new(Connection::default(), Forms::default(), Nav::default(), Prefs::default(), false)
}

pub fn running() -> WalletState {
	WalletState::Open(Phase::Running)
}

pub fn price() -> Option<ShownPrice> {
	Some(ShownPrice { usd: 100_000.0, trusted: true })
}

/// $60 in dollars, $40 in bitcoin.
pub fn channel() -> ChannelSnapshot {
	ChannelSnapshot {
		ready: true,
		usable: true,
		usd: 60.0,
		usd_sats: 60_000,
		btc_sats: 40_000,
		spendable_sats: 99_000,
		receivable_sats: 50_000,
		sell_limit: SellLimit { max_cents: 3_500, lsp_limited: false },
		buy_max_cents: 6_000,
		channel_id: "c1".repeat(32),
		capacity_sats: 150_000,
		reserve_sats: 1_000,
		funding: Some(Outpoint { txid: "f1".repeat(32), vout: 1 }),
	}
}

pub fn account() -> WalletSnapshot {
	WalletSnapshot { price: price(), total_sats: 100_000, channel: Some(channel()), lsp_connected: true, ..Default::default() }
}

pub fn empty() -> WalletSnapshot {
	WalletSnapshot { price: price(), lsp_connected: true, ..Default::default() }
}

pub fn only_onchain(sats: u64) -> WalletSnapshot {
	WalletSnapshot { total_sats: sats, onchain: OnchainView { total_sats: sats, spendable_sats: sats }, ..empty() }
}

/// Buying $10 of bitcoin.
pub fn trade(status: &str) -> wallet_engine::store::trades::Trade {
	wallet_engine::store::trades::Trade {
		trade_id: "7a11".into(),
		fee_payment_id: "fee0".into(),
		request_hash: "hash".into(),
		user_channel_id: "1".into(),
		side: "buy".into(),
		amount_usd: 10.0,
		amount_btc: 0.000_099,
		fee_usd: 0.1,
		fee_msat: 100_000,
		price: 100_000.0,
		old_expected_usd: 60.0,
		new_expected_usd: 50.0,
		old_backing_sats: 60_000,
		new_backing_sats: 50_000,
		status: status.into(),
		reason: None,
		created_at: 1_797_970_000,
		updated_at: 1_797_970_000,
	}
}

/// Sending 1,000 sats.
pub fn payment(kind: &str, status: &str, txid: Option<&str>) -> wallet_engine::store::payments::Payment {
	wallet_engine::store::payments::Payment {
		payment_id: "aa".into(),
		kind: kind.into(),
		direction: "sent".into(),
		status: status.into(),
		amount_msat: 1_000_000,
		fee_msat: 0,
		price: None,
		usd_deducted: None,
		destination: None,
		txid: txid.map(str::to_string),
		height: None,
		created_at: 0,
	}
}

/// The account of [`account`], locked for a day after a close alone.
pub fn close_review(alone: bool) -> wallet_engine::wallet::CloseReview {
	wallet_engine::wallet::CloseReview { sats: 100_000, usd: 100.0, alone, lock_blocks: Some(144) }
}

/// Public test words on the screen.
pub fn phrase_shown() -> super::backup::Backup {
	super::backup::with_words("legal winner thank year wave sausage worth useful legal winner thank yellow")
}

/// $50 out of the account to a bitcoin address.
pub fn send_review() -> wallet_engine::wallet::SendReview {
	let address = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into();
	wallet_engine::wallet::SendReview {
		to: wallet_engine::destination::Destination::Onchain { address, sats: None },
		msat: 50_000_000,
		from: wallet_engine::wallet::PaidFrom::Channel,
		fee_msat: 320_000,
		from_usd: 10.32,
	}
}

pub fn provider(is_own: bool) -> super::lsp::Provider {
	let node_id = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798".into();
	super::lsp::Provider { node_id, address: "lsp.example.com:9735".into(), is_own }
}
