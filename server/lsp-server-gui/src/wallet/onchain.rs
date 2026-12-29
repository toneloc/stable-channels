//! The on-chain card: what is on its way, and what can be done with bitcoin that is not in the account.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use wallet_engine::snapshot::WalletSnapshot;
use wallet_engine::store::payments::Payment;
use wallet_engine::wallet::{ClosingStep, MoveKind, OpenOffer};

use super::{WalletCtx, WalletDialog};
use crate::lock::Guard;

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Row {
	pub title: String,
	/// Below the title, in full sentences.
	pub note: Option<String>,
	pub sats: u64,
	pub leaves: bool,
	/// Confirmations so far and needed.
	pub progress: Option<(u32, u32)>,
	/// Something is going on, even when nobody can say how far it is.
	pub waits: bool,
	pub txid: Option<String>,
	pub action: Option<(&'static str, WalletDialog)>,
}

/// Confirmations until a payment, and the end of an account, are final.
pub const PAYMENT_DEPTH: u32 = 3;
pub const CLOSE_DEPTH: u32 = 6;
/// The provider's node waits for this many before the account has its new size.
const MOVE_DEPTH: u32 = 6;
/// The engine moves nothing smaller.
const SMALLEST_MOVE_SATS: u64 = 1_000;

/// What is on its way first, then what can be done.
pub fn rows(snapshot: &WalletSnapshot, payments: &[Payment]) -> Vec<Row> {
	let mut rows: Vec<Row> = Vec::new();
	rows.extend(opening(snapshot));
	rows.extend(moving(snapshot, payments));
	rows.extend(closing(snapshot));
	rows.extend(payments.iter().filter(|row| row.kind == "onchain" && row.status == "pending").map(|payment| {
		let leaves = payment.direction == "sent";
		Row {
			title: if leaves { "Sending on-chain" } else { "Receiving" }.into(),
			sats: payment.amount_msat / 1000,
			leaves,
			progress: Some((depth(payment.height, snapshot.height).min(PAYMENT_DEPTH), PAYMENT_DEPTH)),
			waits: true,
			txid: payment.txid.clone(),
			..Row::default()
		}
	}));
	rows.extend(ready(snapshot));
	rows
}

/// Confirmations of something in the block at `height`.
pub fn depth(height: Option<u32>, tip: u32) -> u32 {
	height.map_or(0, |height| (tip + 1).saturating_sub(height))
}

pub fn opening(snapshot: &WalletSnapshot) -> Option<Row> {
	let opening = snapshot.opening.as_ref()?;
	let row = Row { sats: opening.sats, txid: opening.txid.clone(), ..Row::default() };
	Some(if opening.can_cancel {
		Row {
			title: "Opening transaction not found".into(),
			action: Some(("Cancel", WalletDialog::CancelOpening)),
			..row
		}
	} else if opening.can_close {
		Row {
			title: "Your provider has not finished opening the account".into(),
			note: Some("You can wait, or close it to get your bitcoin back on-chain.".into()),
			action: Some(("Close", WalletDialog::CloseAccount)),
			..row
		}
	} else {
		let needed = opening.confirmations_needed.filter(|_| opening.txid.is_some());
		Row {
			title: "Opening your Lightning account".into(),
			progress: needed.map(|needed| (opening.confirmations.min(needed), needed)),
			waits: true,
			..row
		}
	})
}

fn moving(snapshot: &WalletSnapshot, payments: &[Payment]) -> Option<Row> {
	let moving = snapshot.moving.as_ref()?;
	let payment = payments.iter().find(|row| row.txid.is_some() && row.txid == moving.txid);
	let title = match moving.kind {
		MoveKind::In => "Moving to your Lightning account",
		MoveKind::Out => "Sending on-chain",
		MoveKind::Provider => "Your provider is changing the size of your account",
	};
	Some(Row {
		title: title.into(),
		sats: moving.sats,
		leaves: moving.kind == MoveKind::Out,
		progress: payment.map(|row| (depth(row.height, snapshot.height).min(MOVE_DEPTH), MOVE_DEPTH)),
		waits: true,
		txid: moving.txid.clone(),
		..Row::default()
	})
}

/// An account whose money is on its way back.
pub fn closing(snapshot: &WalletSnapshot) -> Option<Row> {
	let closing = snapshot.closing.as_ref()?;
	let row = Row { sats: closing.sats, txid: closing.txid.clone(), waits: true, ..Row::default() };
	if closing.slow {
		return Some(Row {
			title: "Closing is slow to confirm".into(),
			note: Some("The app keeps sending it. You can pay a higher fee to confirm it sooner.".into()),
			action: closing.txid.clone().map(|txid| ("Speed up", WalletDialog::SpeedUp { txid })),
			..row
		});
	}
	const THERE: &str = "This money is on the bitcoin blockchain.";
	const KEEP: &str = "Keep the app installed until it arrives.";
	Some(match closing.step {
		ClosingStep::Asked => Row { title: "Closing your account".into(), ..row },
		ClosingStep::Confirming { confirmations } => {
			Row { title: "Closing your account".into(), progress: Some((confirmations.min(CLOSE_DEPTH), CLOSE_DEPTH)), ..row }
		},
		ClosingStep::Locked { blocks } => {
			let s = if blocks == 1 { "" } else { "s" };
			let note = format!(
				"{THERE} It unlocks in {blocks} block{s} (about {}), then moves to your on-chain wallet automatically. {KEEP}",
				time_for(blocks)
			);
			Row { title: "Account closed".into(), note: Some(note), ..row }
		},
		ClosingStep::OnItsWay => {
			let note = format!("{THERE} It moves to your on-chain wallet automatically, which can take about a day. {KEEP}");
			Row { title: "Account closed".into(), note: Some(note), ..row }
		},
	})
}

/// How long so many blocks take, roughly.
pub fn time_for(blocks: u32) -> String {
	let (number, unit) = match blocks {
		0..=5 => (blocks.max(1) * 10, "minute"),
		6..=143 => ((blocks + 3) / 6, "hour"),
		_ => ((blocks + 72) / 144, "day"),
	};
	format!("{number} {unit}{}", if number == 1 { "" } else { "s" })
}

fn ready(snapshot: &WalletSnapshot) -> Option<Row> {
	let title = || "No Lightning account yet".to_string();
	match &snapshot.open_offer {
		OpenOffer::Available { sats, fee_sats, high_fee } => {
			let dialog = WalletDialog::OpenAccount { sats: *sats, fee_sats: *fee_sats, high_fee: *high_fee };
			return Some(Row { title: title(), sats: *sats, action: Some(("Open account", dialog)), ..Row::default() });
		},
		OpenOffer::Blocked(why) => return Some(Row { title: title(), note: Some(why.to_string()), ..Row::default() }),
		OpenOffer::None => {},
	}
	let sats = snapshot.onchain.spendable_sats;
	let free = snapshot.moving.is_none() && snapshot.closing.is_none() && snapshot.opening.is_none();
	let account = snapshot.channel.as_ref().is_some_and(|channel| channel.ready);
	(free && account && sats >= SMALLEST_MOVE_SATS).then(|| Row {
		title: "Move to your Lightning account".into(),
		sats,
		action: Some(("Move", WalletDialog::Move { sats })),
		..Row::default()
	})
}

pub fn shown(snapshot: &WalletSnapshot, rows: &[Row]) -> bool {
	snapshot.onchain.total_sats > 0 || !rows.is_empty()
}

/// A dialog that asks once and then does it.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Confirm {
	pub busy: bool,
	pub error: Option<String>,
}

impl Confirm {
	/// False while the request is on its way.
	pub fn start(&mut self) -> bool {
		if self.busy {
			return false;
		}
		*self = Self { busy: true, error: None };
		true
	}

	pub fn refused(&mut self, why: String) {
		*self = Self { busy: false, error: Some(why) };
	}
}

/// Does what the open dialog asks about, after the app password when payments need it.
pub fn confirm(wallet: WalletCtx) {
	if *wallet.dialog.peek() == Some(WalletDialog::CancelOpening) {
		// Nothing leaves the wallet.
		return confirm_now(wallet);
	}
	wallet.lock.guard(Guard::Payment, move || confirm_now(wallet));
}

/// Closes the dialog when it worked.
fn confirm_now(wallet: WalletCtx) {
	let mut form = wallet.confirm;
	let Some(dialog) = wallet.dialog.peek().clone() else { return };
	if !form.write().start() {
		return;
	}
	let handle = wallet.handle();
	spawn_forever(async move {
		let done = match (handle, dialog) {
			(None, _) => Err("The wallet is not running.".to_string()),
			(Some(handle), WalletDialog::Move { .. }) => handle.move_in().await.map(drop).map_err(|refusal| refusal.to_string()),
			(Some(handle), WalletDialog::OpenAccount { sats, .. }) => {
				handle.open_account(sats).await.map_err(|refusal| refusal.to_string())
			},
			(Some(handle), WalletDialog::CancelOpening) => handle.cancel_opening().await.map_err(|refusal| refusal.to_string()),
			_ => Ok(()),
		};
		match done {
			Ok(()) => wallet.close_dialog(),
			Err(why) => form.write().refused(why),
		}
	});
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{account, only_onchain, payment};
	use super::*;
	use wallet_engine::node::OnchainView;
	use wallet_engine::wallet::{Closing, Moving, OpenBlock, Opening};

	const TX: &str = "e1e1";

	fn tx() -> Option<String> {
		Some(TX.to_string())
	}

	fn titles(rows: &[Row]) -> Vec<&str> {
		rows.iter().map(|row| row.title.as_str()).collect()
	}

	fn only(snapshot: &WalletSnapshot) -> Row {
		let mut rows = rows(snapshot, &[]);
		assert_eq!(rows.len(), 1, "{:?}", titles(&rows));
		rows.remove(0)
	}

	fn closing(step: ClosingStep, slow: bool) -> WalletSnapshot {
		WalletSnapshot { closing: Some(Closing { sats: 90_000, step, txid: tx(), slow }), channel: None, ..account() }
	}

	#[test]
	fn an_account_that_opens_shows_how_far_it_is() {
		let opening = |can_cancel, txid| Opening { sats: 50_000, txid, confirmations: 1, confirmations_needed: Some(3), can_cancel, can_close: false };
		let row = only(&WalletSnapshot { opening: Some(opening(false, tx())), ..only_onchain(0) });
		assert_eq!((row.progress, row.sats, row.txid, row.action), (Some((1, 3)), 50_000, tx(), None));
		let row = only(&WalletSnapshot { opening: Some(opening(false, None)), ..only_onchain(0) });
		assert_eq!((row.progress, row.waits), (None, true));
		let row = only(&WalletSnapshot { opening: Some(opening(true, tx())), ..only_onchain(0) });
		assert_eq!(row.title, "Opening transaction not found");
		assert_eq!(row.action, Some(("Cancel", WalletDialog::CancelOpening)));
	}

	#[test]
	fn an_opening_the_provider_never_finishes_can_be_closed() {
		let opening = Opening { sats: 50_000, txid: tx(), confirmations: 900, confirmations_needed: Some(3), can_cancel: false, can_close: true };
		let row = only(&WalletSnapshot { opening: Some(opening), ..only_onchain(0) });
		assert_eq!(row.title, "Your provider has not finished opening the account");
		assert_eq!((row.waits, row.action), (false, Some(("Close", WalletDialog::CloseAccount))));
	}

	#[test]
	fn the_three_moves_are_told_apart() {
		let moving = |kind, sats| WalletSnapshot { moving: Some(Moving { kind, sats, txid: None }), ..account() };
		let row = only(&moving(MoveKind::In, 20_000));
		assert!(row.title.contains("Moving to your Lightning account") && !row.leaves && row.waits);
		let row = only(&moving(MoveKind::Out, 20_000));
		assert!(row.title.contains("Sending on-chain") && row.leaves);
		let row = only(&moving(MoveKind::Provider, 0));
		assert!(row.title.contains("provider") && row.action.is_none());
	}

	#[test]
	fn a_move_counts_its_confirmations() {
		let moving = |txid: Option<&str>| WalletSnapshot {
			moving: Some(Moving { kind: MoveKind::Out, sats: 20_000, txid: txid.map(String::from) }),
			height: 902,
			..account()
		};
		let mut row = payment("move_out", "pending", Some(TX));
		row.height = Some(901);
		let progress = |snapshot: &WalletSnapshot, row: &Payment| rows(snapshot, std::slice::from_ref(row)).remove(0).progress;
		assert_eq!(progress(&moving(Some(TX)), &row), Some((2, 6)));
		row.height = None;
		assert_eq!(progress(&moving(Some(TX)), &row), Some((0, 6)));
		assert_eq!(progress(&moving(None), &row), None, "not sent yet");
		row.txid = Some("bb".repeat(32));
		assert_eq!(progress(&moving(Some(TX)), &row), None, "another transaction");
	}

	#[test]
	fn a_closed_account_says_where_the_money_is() {
		assert_eq!(only(&closing(ClosingStep::Asked, false)).progress, None);
		assert_eq!(only(&closing(ClosingStep::Confirming { confirmations: 2 }, false)).progress, Some((2, 6)));
		let row = only(&closing(ClosingStep::Locked { blocks: 288 }, false));
		assert!(row.note.as_ref().unwrap().contains("unlocks in 288 blocks (about 2 days)"), "{row:?}");
		let row = only(&closing(ClosingStep::Locked { blocks: 1 }, false));
		assert!(row.note.as_ref().unwrap().contains("1 block (about 10 minutes)"), "{row:?}");
		let row = only(&closing(ClosingStep::OnItsWay, false));
		assert!(row.note.as_ref().unwrap().contains("moves to your on-chain wallet"));
		let row = only(&closing(ClosingStep::Confirming { confirmations: 0 }, true));
		assert_eq!(row.action, Some(("Speed up", WalletDialog::SpeedUp { txid: TX.into() })));
	}

	#[test]
	fn deposits_and_payments_count_their_confirmations() {
		let snapshot = WalletSnapshot { height: 902, ..only_onchain(0) };
		let row = |direction: &str, status: &str, height, sats: u64| {
			let mut row = payment("onchain", status, Some(TX));
			(row.direction, row.height, row.amount_msat) = (direction.into(), height, sats * 1000);
			row
		};
		let all = [
			row("received", "pending", Some(901), 7_000),
			row("received", "pending", None, 8_000),
			row("sent", "pending", None, 9_000),
			row("received", "completed", Some(800), 6_000),
			payment("move_out", "pending", Some(TX)),
			payment("lightning", "pending", None),
		];
		let rows = rows(&snapshot, &all);
		assert_eq!(titles(&rows), ["Receiving", "Receiving", "Sending on-chain"]);
		assert_eq!(rows.iter().map(|row| (row.progress, row.sats, row.leaves)).collect::<Vec<_>>(), [
			(Some((2, 3)), 7_000, false),
			(Some((0, 3)), 8_000, false),
			(Some((0, 3)), 9_000, true),
		]);
	}

	#[test]
	fn bitcoin_beside_an_account_can_be_moved_into_it() {
		let onchain = OnchainView { total_sats: 30_000, spendable_sats: 25_000 };
		let row = only(&WalletSnapshot { onchain, ..account() });
		assert_eq!((row.sats, row.action), (25_000, Some(("Move", WalletDialog::Move { sats: 25_000 }))));
		let dust = OnchainView { total_sats: 900, spendable_sats: 900 };
		assert_eq!(rows(&WalletSnapshot { onchain: dust, ..account() }, &[]), []);
		let moving = Some(Moving { kind: MoveKind::Out, sats: 5_000, txid: None });
		assert_eq!(only(&WalletSnapshot { onchain, moving, ..account() }).action, None, "one move at a time");
	}

	#[test]
	fn an_account_can_be_opened_with_bitcoin() {
		let offer = |open_offer| WalletSnapshot { open_offer, ..only_onchain(50_000) };
		let row = only(&offer(OpenOffer::Available { sats: 50_000, fee_sats: 300, high_fee: false }));
		let dialog = WalletDialog::OpenAccount { sats: 50_000, fee_sats: 300, high_fee: false };
		assert_eq!((row.title.as_str(), row.action), ("No Lightning account yet", Some(("Open account", dialog))));
		let row = only(&offer(OpenOffer::Blocked(OpenBlock::Confirming)));
		assert_eq!((row.note, row.action), (Some(OpenBlock::Confirming.to_string()), None));
	}

	#[test]
	fn the_card_is_there_for_money_or_news() {
		assert!(!shown(&account(), &[]));
		assert!(shown(&only_onchain(10), &[]));
		assert!(shown(&closing(ClosingStep::Asked, false), &rows(&closing(ClosingStep::Asked, false), &[])));
	}

	#[test]
	fn a_request_runs_once_and_its_refusal_stays_on_screen() {
		let mut confirm = Confirm::default();
		assert!(confirm.start());
		assert!(!confirm.start());
		confirm.refused("No.".into());
		assert_eq!((confirm.busy, confirm.error.as_deref()), (false, Some("No.")));
		assert!(confirm.start());
		assert_eq!(confirm.error, None);
	}
}
