//! Sending: where to, how much, the check step and the result.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use wallet_engine::destination::{Destination, SendRefusal};
use wallet_engine::snapshot::{ShownPrice, WalletSnapshot};
use wallet_engine::store::payments::Payment;
use wallet_engine::wallet::{PaidFrom, SendReview};

use super::amounts::{unit_for, Entry, EntryUnit};
use super::scan::{self, ScanError};
use super::{amount, aside, WalletCtx, WalletDialog};
use crate::format::{format_sats, format_usd, truncate_id};
use crate::lock::Guard;
use crate::platform::{copied, pick_file, sleep_ms, Copied};

#[derive(Clone, PartialEq, Debug, Default)]
pub enum SendStep {
	#[default]
	Form,
	/// The engine works out what it takes.
	Reviewing,
	Check(SendReview),
	Sending(SendReview),
	Result { payment_id: Option<String>, result: SendResult },
}

/// The amount of a payment.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HowMuch {
	/// What the payee asks for.
	Asked,
	/// The payee gets all of it.
	Sats(u64),
	/// From [Send max]: the fee may come out of it.
	Most(u64),
}

#[derive(Clone, PartialEq, Debug)]
pub enum SendResult {
	OnItsWay,
	/// With its transaction, when there is one.
	Sent(Option<String>),
	NotSent(&'static str),
	Unsure(String),
}

/// A picture that may show where to send to.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Picture {
	#[default]
	None,
	Reading,
	Failed(ScanError),
}

#[derive(Clone, PartialEq, Debug)]
pub struct SendForm {
	pub to: String,
	/// What `to` is, none while it is empty.
	pub found: Option<Result<Destination, SendRefusal>>,
	pub entry: Entry,
	/// Set by [Send max], until something is typed.
	pub most: Option<u64>,
	pub step: SendStep,
	pub error: Option<String>,
	pub picture: Picture,
	/// Changes with every edit, so an answer about something else is told apart.
	pub turn: u64,
}

const CAME_BACK: &str = "The payment did not arrive. The money is back in your wallet.";
const DROPPED: &str = "The bitcoin network did not take this payment. The money is still in your wallet.";
const STAYED: &str = "The payment could not be made. The money is still in your account.";

static TURN: AtomicU64 = AtomicU64::new(0);

impl Default for SendForm {
	fn default() -> Self {
		Self::new(None)
	}
}

impl SendForm {
	pub fn new(price: Option<ShownPrice>) -> Self {
		Self {
			to: String::new(),
			found: None,
			entry: Entry { text: String::new(), unit: unit_for(price) },
			most: None,
			step: SendStep::Form,
			error: None,
			picture: Picture::None,
			turn: TURN.fetch_add(1, Ordering::Relaxed),
		}
	}

	pub fn send_to(&mut self, text: &str, read: impl FnOnce(&str) -> Result<Destination, SendRefusal>) {
		if self.busy() {
			return;
		}
		let text = payee(text);
		self.to = text.to_string();
		self.found = (!text.is_empty()).then(|| read(text));
		self.entry.text.clear();
		self.edited();
	}

	/// A picture is being read. Returns the turn its answer belongs to.
	pub fn look(&mut self) -> u64 {
		if !self.busy() {
			self.edited();
			self.picture = Picture::Reading;
		}
		self.turn
	}

	/// The first code the wallet can pay, or else the first one with the reason.
	pub fn looked(
		&mut self, turn: u64, codes: Result<Vec<String>, ScanError>,
		read: impl Fn(&str) -> Result<Destination, SendRefusal>,
	) {
		if self.turn != turn || self.busy() {
			return;
		}
		match codes {
			Ok(codes) => {
				let Some(code) = codes.iter().find(|code| read(payee(code)).is_ok()).or(codes.first()) else { return };
				self.send_to(code, read);
			},
			Err(error) => self.picture = Picture::Failed(error),
		}
	}

	pub fn type_in(&mut self, text: &str, price: Option<ShownPrice>) {
		if self.busy() {
			return;
		}
		if self.entry.text.is_empty() {
			self.entry.unit = unit_for(price);
		}
		self.entry.type_in(text);
		self.edited();
	}

	/// A review that is still under way was for something else.
	fn edited(&mut self) {
		self.most = None;
		self.error = None;
		self.picture = Picture::None;
		self.step = SendStep::Form;
		self.turn = TURN.fetch_add(1, Ordering::Relaxed);
	}

	pub fn take_most(&mut self, turn: u64, sats: u64, price: Option<ShownPrice>) {
		if self.step != SendStep::Form || self.turn != turn {
			return;
		}
		if sats == 0 {
			self.error = Some("There is nothing you can send there right now.".into());
			return;
		}
		self.entry.unit = unit_for(price);
		self.entry.text = match price {
			// Rounded down, so it never shows more than there is.
			Some(price) if self.entry.unit == EntryUnit::Usd => {
				let cents = (sats as f64 / 100_000_000.0 * price.usd * 100.0) as u64;
				format!("{}.{:02}", cents / 100, cents % 100)
			},
			_ => sats.to_string(),
		};
		self.most = Some(sats);
		self.error = None;
	}

	pub fn destination(&self) -> Option<&Destination> {
		self.found.as_ref()?.as_ref().ok()
	}

	/// What the payee asked for, rounded up to whole sats.
	pub fn fixed_sats(&self) -> Option<u64> {
		match self.destination()? {
			Destination::Invoice { msat, .. } | Destination::Offer { msat, .. } => msat.map(|msat| msat.div_ceil(1000)),
			Destination::Onchain { sats, .. } => *sats,
		}
	}

	pub fn busy(&self) -> bool {
		matches!(self.step, SendStep::Sending(_))
	}

	/// What the engine should look at, or none with the reason in `error`.
	pub fn review(&mut self, snapshot: &WalletSnapshot) -> Option<(Destination, HowMuch)> {
		if self.step != SendStep::Form {
			return None;
		}
		let to = match &self.found {
			Some(Ok(to)) => to.clone(),
			// The field shows why already.
			Some(Err(_)) => return None,
			None => return self.refuse("Enter an invoice, an offer or a bitcoin address."),
		};
		let much = if self.fixed_sats().is_some() {
			HowMuch::Asked
		} else if let Some(sats) = self.most {
			HowMuch::Most(sats)
		} else {
			let trusted = snapshot.price.filter(|price| price.trusted);
			if self.entry.unit == EntryUnit::Usd && trusted.is_none() && !self.entry.text.is_empty() {
				self.entry = Entry { text: String::new(), unit: EntryUnit::Sats };
				return self.refuse("There is no fresh BTC/USD price right now. Enter the amount in sats.");
			}
			match self.entry.sats(trusted.map(|price| price.usd)).filter(|sats| *sats > 0) {
				Some(sats) => HowMuch::Sats(sats),
				None => return self.refuse(&SendRefusal::NoAmount.to_string()),
			}
		};
		self.error = None;
		self.step = SendStep::Reviewing;
		Some((to, much))
	}

	fn refuse<T>(&mut self, why: &str) -> Option<T> {
		self.error = Some(why.to_string());
		None
	}

	pub fn reviewed(&mut self, turn: u64, answer: Result<SendReview, SendRefusal>) {
		if self.step != SendStep::Reviewing || self.turn != turn {
			return;
		}
		match answer {
			Ok(review) => self.step = SendStep::Check(review),
			Err(refusal) => {
				self.step = SendStep::Form;
				self.error = Some(refusal.to_string());
			},
		}
	}

	pub fn back(&mut self) {
		if matches!(self.step, SendStep::Check(_)) {
			self.step = SendStep::Form;
			self.error = None;
		}
	}

	/// What to send, given out once.
	pub fn confirm(&mut self) -> Option<SendReview> {
		let SendStep::Check(review) = &self.step else { return None };
		let review = review.clone();
		self.step = SendStep::Sending(review.clone());
		Some(review)
	}

	pub fn sent(&mut self, answer: Result<String, SendRefusal>) {
		if !self.busy() {
			return;
		}
		self.step = match answer {
			Ok(id) => SendStep::Result { payment_id: Some(id), result: SendResult::OnItsWay },
			Err(refusal @ SendRefusal::Unsure) => {
				SendStep::Result { payment_id: None, result: SendResult::Unsure(refusal.to_string()) }
			},
			Err(refusal) => {
				self.error = Some(refusal.to_string());
				SendStep::Form
			},
		};
	}
}

/// The first line of a copied text or a code. Notes can follow it.
fn payee(text: &str) -> &str {
	once(text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or_default())
}

/// Half of a text that was pasted twice in a row.
fn once(text: &str) -> &str {
	let half = text.len() / 2;
	match text.split_at_checked(half) {
		Some((first, second)) if half >= 20 && first == second => first,
		_ => text,
	}
}

pub fn kind_label(to: &Destination) -> (&'static str, &'static str) {
	match to {
		Destination::Invoice { .. } => ("Lightning invoice", "info"),
		Destination::Offer { .. } => ("Lightning offer", "purple"),
		Destination::Onchain { .. } => ("Bitcoin address", "orange"),
	}
}

pub fn note(to: &Destination, snapshot: &WalletSnapshot) -> Option<&'static str> {
	(matches!(to, Destination::Onchain { .. }) && snapshot.channel.is_some()).then_some("This is paid from your Lightning account.")
}

/// Dollars and sats, or only sats without a price.
pub fn both(sats: u64, price: Option<ShownPrice>) -> String {
	let in_sats = format!("{} sats", format_sats(sats));
	match price {
		Some(_) => format!("{} ({in_sats})", amount(sats, price)),
		None => in_sats,
	}
}

pub fn review_rows(review: &SendReview, price: Option<ShownPrice>) -> Vec<(String, String)> {
	let (sats, fee) = (review.msat.div_ceil(1000), review.fee_msat.div_ceil(1000));
	let about = if review.from == PaidFrom::Lightning { "up to" } else { "about" };
	let to = match &review.to {
		// Groups of four, so it can be compared with the original.
		Destination::Onchain { address, .. } => {
			address.as_bytes().chunks(4).map(String::from_utf8_lossy).collect::<Vec<_>>().join(" ")
		},
		Destination::Invoice { text, .. } | Destination::Offer { text, .. } => truncate_id(text, 14, 10),
	};
	let mut rows = vec![
		("To", to),
		("Amount", both(sats, price)),
		("Network fee", format!("{about} {}", amount(fee, price))),
	];
	if review.from == (PaidFrom::Onchain { everything: true }) {
		rows.push(("They receive", format!("about {}", amount(sats.saturating_sub(fee), price))));
	} else {
		rows.push(("Total", format!("{about} {}", amount(sats + fee, price))));
	}
	if review.from_usd >= 0.005 {
		rows.push(("From your dollars", format!("about {}", format_usd(review.from_usd))));
	}
	rows.into_iter().map(|(label, value)| (label.to_string(), value)).collect()
}

fn result_of(payment: &Payment) -> SendResult {
	let on_chain = matches!(payment.kind.as_str(), "onchain" | "move_out");
	match (payment.status.as_str(), &payment.txid) {
		("failed", _) => SendResult::NotSent(match payment.kind.as_str() {
			"onchain" => DROPPED,
			"move_out" => STAYED,
			_ => CAME_BACK,
		}),
		// A transaction is sent once the network has it. It needs no more help from the app.
		(_, Some(txid)) if on_chain => SendResult::Sent(Some(txid.clone())),
		("completed", _) => SendResult::Sent(None),
		_ => SendResult::OnItsWay,
	}
}

/// Asks the engine what the payment on screen takes.
pub fn review(wallet: WalletCtx) {
	let mut form = wallet.send;
	let Some((to, much)) = form.write().review(&wallet.snapshot.peek()) else { return };
	let turn = form.peek().turn;
	let handle = wallet.handle();
	spawn_forever(async move {
		let answer = match (handle, much) {
			(Some(handle), HowMuch::Asked) => handle.review_send(to, None).await,
			(Some(handle), HowMuch::Sats(sats)) => handle.review_send(to, Some(sats)).await,
			(Some(handle), HowMuch::Most(sats)) => handle.review_most(to, sats).await,
			(None, _) => Err(SendRefusal::LspOffline),
		};
		form.write().reviewed(turn, answer);
	});
}

/// Fills in the most that can go to the destination on screen.
pub fn take_most(wallet: WalletCtx) {
	let mut form = wallet.send;
	let (turn, to) = (form.peek().turn, form.peek().destination().cloned());
	let (Some(to), Some(handle)) = (to, wallet.handle()) else { return };
	spawn_forever(async move {
		let sats = handle.max_send_sats(to).await;
		form.write().take_most(turn, sats, wallet.snapshot.peek().price);
	});
}

fn read_text(wallet: WalletCtx, text: &str) -> Result<Destination, SendRefusal> {
	wallet.handle().map_or(Err(SendRefusal::Unreadable), |handle| handle.destination(text))
}

async fn look_at(wallet: WalletCtx, read: impl FnOnce() -> Result<Vec<String>, ScanError> + Send + 'static) {
	let mut form = wallet.send;
	let turn = form.write().look();
	// A reader that gave up found no code.
	let codes = aside(read).await.unwrap_or(Err(ScanError::NoCode));
	form.write().looked(turn, codes, |text| read_text(wallet, text));
}

pub fn choose_picture(wallet: WalletCtx) {
	let turn = wallet.send.peek().turn;
	spawn_forever(async move {
		let path = pick_file(&[("Pictures", &["png", "jpg", "jpeg"])]).await;
		if let Some(path) = path.filter(|_| wallet.send.peek().turn == turn) {
			look_at(wallet, move || scan::read_file(&path)).await;
		}
	});
}

pub fn drop_picture(wallet: WalletCtx, path: PathBuf) {
	spawn_forever(look_at(wallet, move || scan::read_file(&path)));
}

/// `by_key` when the page already put copied text where the cursor is.
pub fn paste(wallet: WalletCtx, by_key: bool) {
	let mut form = wallet.send;
	spawn_forever(async move {
		match aside(copied).await.flatten() {
			Some(Copied::File(path)) => look_at(wallet, move || scan::read_file(&path)).await,
			Some(Copied::Picture { width, height, rgba }) => {
				look_at(wallet, move || scan::read_pixels(width, height, rgba)).await;
			},
			_ if by_key => {},
			Some(Copied::Text(text)) => form.write().send_to(&text, |text| read_text(wallet, text)),
			None => form.write().picture = Picture::Failed(ScanError::NothingCopied),
		}
	});
}

/// Sends the payment on the check step, after the app password when payments need it.
pub fn send(wallet: WalletCtx) {
	wallet.lock.guard(Guard::Payment, move || send_now(wallet));
}

/// Follows the payment for as long as its result is on screen.
fn send_now(wallet: WalletCtx) {
	let mut form = wallet.send;
	let Some(review) = form.write().confirm() else { return };
	let handle = wallet.handle();
	spawn_forever(async move {
		let answer = match &handle {
			Some(handle) => handle.send(review).await,
			None => Err(SendRefusal::LspOffline),
		};
		form.write().sent(answer);
		let Some(handle) = handle else { return };
		loop {
			let SendStep::Result { payment_id: Some(id), result: SendResult::OnItsWay } = form.peek().step.clone() else { return };
			if *wallet.dialog.peek() != Some(WalletDialog::Send) {
				return;
			}
			let (reader, asked) = (handle.clone(), id.clone());
			let now = aside(move || reader.payment(&asked)).await.and_then(Result::ok).flatten().map(|payment| result_of(&payment));
			// The dialog may show another payment by now.
			let same = matches!(&form.peek().step, SendStep::Result { payment_id: Some(shown), .. } if *shown == id);
			if let Some(result) = now.filter(|now| same && *now != SendResult::OnItsWay) {
				form.write().step = SendStep::Result { payment_id: Some(id), result };
			}
			sleep_ms(500).await;
		}
	});
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{account, only_onchain, payment, price};
	use super::*;

	const ADDRESS: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";

	fn invoice(msat: Option<u64>) -> Destination {
		Destination::Invoice { text: "lnbc1".into(), payment_id: "aa".into(), msat, expires_at: 2_000_000_000 }
	}

	fn address(sats: Option<u64>) -> Destination {
		Destination::Onchain { address: ADDRESS.into(), sats }
	}

	fn review(to: Destination, sats: u64, from: PaidFrom, fee_sats: u64, from_usd: f64) -> SendReview {
		SendReview { to, msat: sats * 1000, from, fee_msat: fee_sats * 1000, from_usd }
	}

	fn form(to: Destination, amount: &str) -> SendForm {
		let mut form = SendForm::new(price());
		form.send_to("x", |_| Ok(to.clone()));
		form.type_in(amount, price());
		form
	}

	#[test]
	fn a_destination_is_named() {
		let offer = Destination::Offer { text: "lno1".into(), msat: None, expires_at: None };
		assert_eq!(kind_label(&invoice(None)), ("Lightning invoice", "info"));
		assert_eq!(kind_label(&offer), ("Lightning offer", "purple"));
		assert_eq!(kind_label(&address(None)), ("Bitcoin address", "orange"));
	}

	#[test]
	fn another_destination_clears_the_amount() {
		let mut form = form(address(None), "12");
		form.most = Some(5);
		form.send_to(" y ", |text| {
			assert_eq!(text, "y");
			Err(SendRefusal::Unreadable)
		});
		assert_eq!((form.entry.text.as_str(), form.most), ("", None));
		assert_eq!(form.found, Some(Err(SendRefusal::Unreadable)));
		form.send_to("  ", |_| panic!("nothing to read"));
		assert_eq!(form.found, None);
	}

	#[test]
	fn an_address_pasted_twice_is_read_once() {
		let mut form = SendForm::new(price());
		form.send_to(&format!("{ADDRESS}{ADDRESS}"), |text| {
			assert_eq!(text, ADDRESS);
			Ok(address(None))
		});
		assert_eq!(form.to, ADDRESS);
	}

	#[test]
	fn only_the_first_line_of_copied_text_is_read() {
		let mut form = SendForm::new(price());
		let read = |text: &str| if text == ADDRESS { Ok(address(None)) } else { Err(SendRefusal::Unreadable) };
		form.send_to(&format!("\n  {ADDRESS} \r\nThank you!"), read);
		assert_eq!((form.to.as_str(), form.destination()), (ADDRESS, Some(&address(None))));
		let turn = form.look();
		form.looked(turn, Ok(vec!["https://example.com".into(), format!("{ADDRESS}\nTable 4")]), read);
		assert_eq!((form.to.as_str(), form.destination()), (ADDRESS, Some(&address(None))));
	}

	#[test]
	fn a_picture_fills_in_the_code_the_wallet_can_pay() {
		let read = |text: &str| if text == ADDRESS { Ok(address(None)) } else { Err(SendRefusal::Unreadable) };
		let mut form = SendForm::new(price());
		let turn = form.look();
		assert_eq!(form.picture, Picture::Reading);
		form.looked(turn, Ok(vec!["https://example.com".into(), ADDRESS.into()]), read);
		assert_eq!((form.to.as_str(), form.picture), (ADDRESS, Picture::None));
		assert_eq!(form.destination(), Some(&address(None)));
		// With nothing to pay, the text and the reason are shown.
		let turn = form.look();
		form.looked(turn, Ok(vec!["https://example.com".into()]), read);
		assert_eq!(form.to, "https://example.com");
		assert_eq!(form.found, Some(Err(SendRefusal::Unreadable)));
	}

	#[test]
	fn a_picture_without_a_code_leaves_the_form_alone() {
		let mut form = form(address(None), "12");
		let turn = form.look();
		form.looked(turn, Err(ScanError::NoCode), |_| panic!("nothing to read"));
		assert_eq!((form.to.as_str(), form.entry.text.as_str()), ("x", "12"));
		assert_eq!(form.picture, Picture::Failed(ScanError::NoCode));
		form.send_to("y", |_| Ok(address(None)));
		assert_eq!(form.picture, Picture::None);
	}

	#[test]
	fn a_late_picture_does_not_replace_what_was_typed_since() {
		let mut form = SendForm::new(price());
		let turn = form.look();
		form.send_to("y", |_| Ok(address(None)));
		form.looked(turn, Ok(vec!["z".into()]), |_| panic!("nobody waits for this"));
		form.looked(turn, Err(ScanError::NoCode), |_| panic!("nobody waits for this"));
		assert_eq!((form.to.as_str(), form.picture), ("y", Picture::None));
		// A payment on its way is not touched either.
		form.step = SendStep::Sending(review(address(None), 1, PaidFrom::Channel, 0, 0.0));
		let turn = form.look();
		form.looked(turn, Ok(vec!["z".into()]), |_| panic!("the form is busy"));
		assert_eq!((form.to.as_str(), form.picture), ("y", Picture::None));
	}

	#[test]
	fn an_amount_the_payee_set_is_fixed() {
		assert_eq!(form(invoice(Some(1_500)), "").fixed_sats(), Some(2));
		assert_eq!(form(address(Some(700)), "").fixed_sats(), Some(700));
		assert_eq!(form(invoice(None), "").fixed_sats(), None);
	}

	#[test]
	fn a_review_asks_for_what_the_form_says() {
		let ask = |mut form: SendForm, snapshot: &WalletSnapshot| {
			let asked = form.review(snapshot);
			(asked.map(|(_, much)| much), form.step == SendStep::Reviewing, form.error)
		};
		assert_eq!(ask(form(invoice(Some(1_500)), ""), &account()), (Some(HowMuch::Asked), true, None));
		assert_eq!(ask(form(invoice(None), "10"), &account()), (Some(HowMuch::Sats(10_000)), true, None));
		let mut all = form(address(None), "");
		all.take_most(all.turn, 40_001, price());
		assert_eq!(all.entry.text, "40.00");
		assert_eq!(ask(all.clone(), &account()), (Some(HowMuch::Most(40_001)), true, None), "to the last sat");
		all.type_in("39", price());
		assert_eq!(ask(all, &account()), (Some(HowMuch::Sats(39_000)), true, None), "typing is not [Send max]");
		let mut fixed = form(address(Some(40_001)), "");
		fixed.most = Some(40_001);
		assert_eq!(ask(fixed, &account()), (Some(HowMuch::Asked), true, None), "the payee's amount is paid in full");
		for (form, error) in [
			(SendForm::new(price()), "Enter an invoice"),
			(form(address(None), ""), "valid amount"),
			(form(address(None), "0"), "valid amount"),
		] {
			let (asked, reviewing, shown) = ask(form, &account());
			assert_eq!((asked, reviewing), (None, false));
			assert!(shown.as_ref().is_some_and(|shown| shown.contains(error)), "{shown:?}");
		}
	}

	#[test]
	fn an_unreadable_destination_is_not_reviewed() {
		let mut form = SendForm::new(price());
		form.send_to("x", |_| Err(SendRefusal::Unreadable));
		form.type_in("5", price());
		assert_eq!(form.review(&account()), None);
		assert_eq!((form.step, form.error), (SendStep::Form, None), "its reason is on screen already");
	}

	#[test]
	fn without_a_fresh_price_the_amount_is_in_sats() {
		let old = Some(ShownPrice { usd: 100_000.0, trusted: false });
		let mut typed = form(address(None), "10");
		assert_eq!(typed.review(&WalletSnapshot { price: old, ..account() }), None);
		assert_eq!((typed.entry.text.as_str(), typed.entry.unit), ("", EntryUnit::Sats));
		assert!(typed.error.as_ref().unwrap().contains("in sats"));
		typed.type_in("2500", old);
		assert_eq!(typed.review(&WalletSnapshot { price: old, ..account() }).unwrap().1, HowMuch::Sats(2_500));
		let mut form = SendForm::new(None);
		assert_eq!(form.entry.unit, EntryUnit::Sats);
		form.type_in("1", price());
		assert_eq!(form.entry.unit, EntryUnit::Usd, "an empty field follows the price");
	}

	#[test]
	fn one_confirm_sends_once() {
		let checked = review(invoice(None), 10_000, PaidFrom::Lightning, 150, 0.0);
		let mut form = form(invoice(None), "10");
		assert_eq!(form.confirm(), None);
		form.review(&account());
		assert_eq!(form.review(&account()), None);
		form.reviewed(form.turn, Ok(checked.clone()));
		assert_eq!(form.confirm(), Some(checked));
		assert!(form.busy());
		assert_eq!(form.confirm(), None);
		form.back();
		assert!(form.busy());
		form.sent(Ok("aa".into()));
		assert_eq!(form.step, SendStep::Result { payment_id: Some("aa".into()), result: SendResult::OnItsWay });
		assert_eq!(form.confirm(), None);
	}

	#[test]
	fn a_refusal_keeps_what_was_typed() {
		let mut form = form(address(None), "10");
		form.review(&account());
		form.reviewed(form.turn, Err(SendRefusal::Settling));
		assert_eq!((form.step.clone(), form.entry.text.as_str()), (SendStep::Form, "10"));
		assert_eq!(form.error, Some(SendRefusal::Settling.to_string()));
		form.review(&account());
		form.reviewed(form.turn, Ok(review(address(None), 10_000, PaidFrom::Channel, 300, 0.0)));
		form.confirm();
		form.sent(Err(SendRefusal::NotSent));
		assert_eq!((form.step, form.error), (SendStep::Form, Some(SendRefusal::NotSent.to_string())));
	}

	#[test]
	fn a_payment_that_may_have_left_cannot_be_repeated_from_here() {
		let mut form = form(address(None), "10");
		form.review(&account());
		form.reviewed(form.turn, Ok(review(address(None), 10_000, PaidFrom::Channel, 300, 0.0)));
		form.confirm();
		form.sent(Err(SendRefusal::Unsure));
		let expected = SendResult::Unsure(SendRefusal::Unsure.to_string());
		assert_eq!(form.step, SendStep::Result { payment_id: None, result: expected });
	}

	#[test]
	fn an_answer_about_something_else_is_ignored() {
		let mut form = form(address(None), "10");
		form.review(&account());
		let first = form.turn;
		form.send_to("y", |_| Ok(invoice(None)));
		assert_eq!(form.step, SendStep::Form);
		form.take_most(first, 90_000, price());
		assert_eq!(form.most, None);
		form.type_in("20", price());
		form.review(&account());
		form.reviewed(first, Ok(review(address(None), 10_000, PaidFrom::Channel, 300, 0.0)));
		assert_eq!(form.step, SendStep::Reviewing, "still waits for its own answer");
	}

	#[test]
	fn the_check_step_names_everything_that_leaves() {
		let text = |review: SendReview| {
			review_rows(&review, price()).into_iter().skip(1).map(|(label, value)| format!("{label}: {value}")).collect::<Vec<_>>()
		};
		assert_eq!(
			text(review(invoice(None), 10_000, PaidFrom::Lightning, 150, 0.0)),
			["Amount: $10.00 (10,000 sats)", "Network fee: up to $0.15", "Total: up to $10.15"]
		);
		assert_eq!(
			text(review(address(None), 50_000, PaidFrom::Channel, 300, 10.3)),
			["Amount: $50.00 (50,000 sats)", "Network fee: about $0.30", "Total: about $50.30", "From your dollars: about $10.30"]
		);
		assert_eq!(
			text(review(address(None), 50_000, PaidFrom::Onchain { everything: true }, 300, 0.0)),
			["Amount: $50.00 (50,000 sats)", "Network fee: about $0.30", "They receive: about $49.70"]
		);
		let sats = review_rows(&review(invoice(None), 10_000, PaidFrom::Lightning, 150, 0.0), None);
		assert_eq!(sats[1], ("Amount".to_string(), "10,000 sats".to_string()));
	}

	#[test]
	fn an_address_is_shown_whole_and_an_invoice_is_not() {
		let to = |to| review_rows(&review(to, 1_000, PaidFrom::Lightning, 1, 0.0), price())[0].1.clone();
		assert_eq!(to(address(None)).replace(' ', ""), ADDRESS);
		assert!(to(address(None)).starts_with("bc1q w508 d6qe"));
		let long = Destination::Offer { text: format!("lno1{}", "q".repeat(300)), msat: None, expires_at: None };
		assert!(to(long).len() < 40);
	}

	#[test]
	fn the_result_follows_the_payment() {
		const TX: &str = "e1e1";
		let table = [
			(payment("lightning", "pending", None), SendResult::OnItsWay),
			(payment("lightning", "completed", None), SendResult::Sent(None)),
			(payment("lightning", "failed", None), SendResult::NotSent(CAME_BACK)),
			(payment("offer", "failed", None), SendResult::NotSent(CAME_BACK)),
			(payment("onchain", "pending", Some(TX)), SendResult::Sent(Some(TX.into()))),
			(payment("onchain", "failed", Some(TX)), SendResult::NotSent(DROPPED)),
			(payment("move_out", "pending", None), SendResult::OnItsWay),
			(payment("move_out", "pending", Some(TX)), SendResult::Sent(Some(TX.into()))),
			(payment("move_out", "completed", Some(TX)), SendResult::Sent(Some(TX.into()))),
			(payment("move_out", "failed", None), SendResult::NotSent(STAYED)),
		];
		for (payment, expected) in table {
			assert_eq!(result_of(&payment), expected, "{} {}", payment.kind, payment.status);
		}
	}

	#[test]
	fn a_note_says_what_an_address_is_paid_from() {
		assert_eq!(note(&address(None), &account()), Some("This is paid from your Lightning account."));
		assert_eq!(note(&address(None), &only_onchain(50_000)), None);
		assert_eq!(note(&invoice(None), &account()), None);
	}

	#[test]
	fn each_form_has_its_own_turn() {
		assert_ne!(SendForm::new(None).turn, SendForm::new(None).turn);
	}
}
