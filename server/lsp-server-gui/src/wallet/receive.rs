//! Receiving: an invoice for an amount, a reusable code or an address.

use std::sync::atomic::{AtomicU64, Ordering};

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use wallet_engine::engine::Phase;
use wallet_engine::receive::{Asked, Invoice, ReceiveOptions, ReceiveRefusal};
use wallet_engine::snapshot::{ShownPrice, WalletSnapshot};

use super::amounts::{unit_for, Entry, EntryUnit};
use super::{WalletCtx, WalletState};

/// What the Lightning page can offer now.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lightning {
	Message(&'static str),
	/// The payment that opens the account.
	First,
	Open { max_sats: u64 },
}

#[derive(Clone, PartialEq, Debug, Default)]
pub enum ReceiveStep {
	#[default]
	Amount,
	Making,
	Invoice(Invoice),
	/// Can be paid again and again.
	Reusable(String),
}

#[derive(Clone, PartialEq, Debug)]
pub struct ReceiveForm {
	pub on_chain: bool,
	pub entry: Entry,
	pub step: ReceiveStep,
	/// One address for as long as the dialog is open.
	pub address: Option<Result<String, String>>,
	pub error: Option<String>,
	/// Tells an answer for this dialog from one for an earlier one.
	pub turn: u64,
}

static TURN: AtomicU64 = AtomicU64::new(0);

impl Default for ReceiveForm {
	fn default() -> Self {
		Self::new(None)
	}
}

impl ReceiveForm {
	pub fn new(price: Option<ShownPrice>) -> Self {
		Self {
			on_chain: false,
			entry: Entry { text: String::new(), unit: unit_for(price) },
			step: ReceiveStep::Amount,
			address: None,
			error: None,
			turn: TURN.fetch_add(1, Ordering::Relaxed),
		}
	}

	pub fn type_in(&mut self, text: &str, price: Option<ShownPrice>) {
		if self.step != ReceiveStep::Amount {
			return;
		}
		if self.entry.text.is_empty() {
			self.entry.unit = unit_for(price);
		}
		self.entry.type_in(text);
		self.error = None;
	}

	/// The typed amount, given out once.
	pub fn ask(&mut self) -> Option<Asked> {
		let asked = match self.entry.unit {
			EntryUnit::Usd => self.entry.cents().map(Asked::Cents),
			EntryUnit::Sats => self.entry.sats(None).map(Asked::Sats),
		};
		let asked = asked.filter(|asked| !matches!(asked, Asked::Cents(0) | Asked::Sats(0)));
		if asked.is_none() {
			self.error = Some(ReceiveRefusal::NoAmount.to_string());
		}
		asked.filter(|_| self.start())
	}

	/// False while another one is being made.
	pub fn start(&mut self) -> bool {
		if self.step != ReceiveStep::Amount {
			return false;
		}
		self.step = ReceiveStep::Making;
		self.error = None;
		true
	}

	pub fn made(&mut self, turn: u64, answer: Result<ReceiveStep, ReceiveRefusal>) {
		if self.turn != turn || self.step != ReceiveStep::Making {
			return;
		}
		match answer {
			Ok(step) => self.step = step,
			Err(refusal) => {
				self.step = ReceiveStep::Amount;
				self.error = Some(refusal.to_string());
			},
		}
	}

	pub fn again(&mut self) {
		self.step = ReceiveStep::Amount;
		self.entry.text.clear();
		self.error = None;
	}

	pub fn address_made(&mut self, turn: u64, answer: Result<String, String>) {
		if self.turn == turn {
			self.address = Some(answer);
		}
	}
}

pub fn lightning(snapshot: &WalletSnapshot, state: &WalletState) -> Lightning {
	match state {
		WalletState::Open(Phase::Running) => {},
		WalletState::Opening | WalletState::Open(Phase::Starting) => {
			return Lightning::Message("Your wallet is still starting. Try again in a moment.");
		},
		_ => return Lightning::Message("You're offline. Connect to the internet to receive over Lightning."),
	}
	match snapshot.receive {
		_ if snapshot.opening.is_some() => Lightning::Message(OPENING),
		ReceiveOptions::NotReady if snapshot.closing.is_some() => {
			Lightning::Message("Your account is being closed. You can't receive over Lightning while it closes.")
		},
		ReceiveOptions::NotReady => Lightning::Message(OPENING),
		ReceiveOptions::FirstPayment { max_sats: None } => {
			Lightning::Message("Waiting for a current bitcoin price. The first payment needs one.")
		},
		ReceiveOptions::FirstPayment { .. } => Lightning::First,
		ReceiveOptions::Channel { max_sats: 0 } => Lightning::Message(
			"You can't receive over Lightning yet. Your limit can increase when you send a payment or your provider adds funds.",
		),
		ReceiveOptions::Channel { max_sats } => Lightning::Open { max_sats },
	}
}

const OPENING: &str = "Your Lightning account is still opening. Receiving isn't available yet.";

/// Makes an invoice for what is typed.
pub fn create(wallet: WalletCtx) {
	let mut form = wallet.receive;
	let Some(asked) = form.write().ask() else { return };
	invoice(wallet, asked);
}

/// Makes an invoice that the payer picks the amount for.
pub fn create_open(wallet: WalletCtx) {
	let mut form = wallet.receive;
	if form.write().start() {
		invoice(wallet, Asked::Anything);
	}
}

fn invoice(wallet: WalletCtx, asked: Asked) {
	let mut form = wallet.receive;
	let (turn, handle) = (form.peek().turn, wallet.handle());
	spawn_forever(async move {
		let made = match handle {
			Some(handle) => handle.invoice(asked).await,
			None => Err(ReceiveRefusal::NotMade),
		};
		form.write().made(turn, made.map(ReceiveStep::Invoice));
	});
}

pub fn create_reusable(wallet: WalletCtx) {
	let mut form = wallet.receive;
	if !form.write().start() {
		return;
	}
	let (turn, handle) = (form.peek().turn, wallet.handle());
	spawn_forever(async move {
		let made = match handle {
			Some(handle) => handle.reusable_offer().await,
			None => Err(ReceiveRefusal::NotMade),
		};
		form.write().made(turn, made.map(ReceiveStep::Reusable));
	});
}

/// Shows the on-chain page, with a new address the first time.
pub fn show_on_chain(wallet: WalletCtx) {
	let mut form = wallet.receive;
	form.write().on_chain = true;
	if matches!(form.peek().address, Some(Ok(_))) {
		return;
	}
	form.write().address = None;
	let (turn, handle) = (form.peek().turn, wallet.handle());
	spawn_forever(async move {
		let made = match handle {
			Some(handle) => handle.address().await,
			None => Err(ReceiveRefusal::NotMade),
		};
		form.write().address_made(turn, made.map_err(|refusal| refusal.to_string()));
	});
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{account, empty, price, running};
	use super::*;
	use wallet_engine::engine::Phase;
	use wallet_engine::wallet::{Closing, ClosingStep, Opening};

	fn invoice() -> Invoice {
		Invoice { text: "lnbc1".into(), sats: Some(10_000), first_payment: false }
	}

	fn receives(receive: ReceiveOptions, snapshot: WalletSnapshot) -> WalletSnapshot {
		WalletSnapshot { receive, ..snapshot }
	}

	#[test]
	fn the_page_says_what_can_be_received() {
		let first = || receives(ReceiveOptions::FirstPayment { max_sats: Some(100_000) }, empty());
		let opening = Opening { sats: 50_000, txid: None, confirmations: 0, confirmations_needed: Some(1), can_cancel: true, can_close: false };
		let closing = Closing { sats: 50_000, step: ClosingStep::Asked, txid: None, slow: false };
		let not_ready = || receives(ReceiveOptions::NotReady, account());
		assert_eq!(lightning(&first(), &running()), Lightning::First);
		assert_eq!(lightning(&receives(ReceiveOptions::Channel { max_sats: 50_000 }, account()), &running()), Lightning::Open { max_sats: 50_000 });
		let says = |snapshot: &WalletSnapshot, state: &WalletState| match lightning(snapshot, state) {
			Lightning::Message(text) => text,
			other => panic!("{other:?}"),
		};
		assert!(says(&WalletSnapshot { opening: Some(opening), ..first() }, &running()).contains("still opening"));
		assert!(says(&not_ready(), &running()).contains("still opening"));
		assert!(says(&WalletSnapshot { closing: Some(closing), ..not_ready() }, &running()).contains("being closed"));
		assert!(says(&receives(ReceiveOptions::Channel { max_sats: 0 }, account()), &running()).contains("can't receive over Lightning yet"));
		assert!(says(&receives(ReceiveOptions::FirstPayment { max_sats: None }, empty()), &running()).contains("current bitcoin price"));
		let offline = WalletState::Open(Phase::Retrying { reason: "x".into(), local: false, seconds: 8 });
		assert!(says(&first(), &offline).contains("offline"));
		assert!(says(&first(), &WalletState::Open(Phase::Starting)).contains("starting"));
	}

	#[test]
	fn the_amount_is_asked_for_as_typed() {
		let mut form = ReceiveForm::new(price());
		assert_eq!(form.ask(), None);
		assert!(form.error.as_ref().unwrap().contains("valid amount"));
		form.type_in("12.5", price());
		assert_eq!(form.error, None);
		assert_eq!(form.ask(), Some(Asked::Cents(1_250)));
		assert_eq!(form.step, ReceiveStep::Making);
		assert_eq!(form.ask(), None, "one invoice per click");
		let mut sats = ReceiveForm::new(None);
		sats.type_in("2100", None);
		assert_eq!(sats.ask(), Some(Asked::Sats(2_100)));
	}

	#[test]
	fn any_amount_needs_nothing_typed() {
		let mut form = ReceiveForm::new(price());
		assert!(form.start());
		assert!(!form.start(), "only one at a time");
	}

	#[test]
	fn a_new_invoice_starts_over_and_a_refusal_keeps_the_amount() {
		let mut form = ReceiveForm::new(price());
		form.type_in("12", price());
		form.ask();
		form.made(form.turn, Err(ReceiveRefusal::AboveLimit { max_sats: 9_000 }));
		assert_eq!((form.step.clone(), form.entry.text.as_str()), (ReceiveStep::Amount, "12"));
		assert!(form.error.as_ref().unwrap().contains("9,000 sats"));
		form.ask();
		form.made(form.turn, Ok(ReceiveStep::Invoice(invoice())));
		assert_eq!(form.step, ReceiveStep::Invoice(invoice()));
		form.again();
		assert_eq!((form.step, form.entry.text.as_str()), (ReceiveStep::Amount, ""));
	}

	#[test]
	fn an_answer_for_an_earlier_dialog_changes_nothing() {
		let mut old = ReceiveForm::new(price());
		old.start();
		let mut form = ReceiveForm::new(price());
		form.start();
		form.made(old.turn, Ok(ReceiveStep::Invoice(invoice())));
		assert_eq!(form.step, ReceiveStep::Making);
		form.address_made(old.turn, Ok("bc1q".into()));
		assert_eq!(form.address, None);
		form.address_made(form.turn, Ok("bc1q".into()));
		assert_eq!(form.address, Some(Ok("bc1q".into())));
	}
}
