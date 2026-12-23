//! Restoring a wallet from its words: what is typed, what is found out about it and how it goes on.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use wallet_engine::config::EngineConfig;
use wallet_engine::engine::OpenMode;
use wallet_engine::restore::{look, Found};
use wallet_engine::seed::parse_words;
use wallet_engine::snapshot::WalletSnapshot;

use super::words::{Focus, WordEntry};
use super::{amount, Fresh, WalletCtx, WalletState};
use crate::format::now_secs;
use crate::lock::Guard;
use crate::platform::aside;
use crate::state::AppCtx;

const NOT_VALID: &str = "This recovery phrase is not valid. Check the words and their order against your backup.";
/// Words that nobody touches are cleared after this long.
const FORGET_SECS: u64 = 300;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Step {
	Typing,
	/// The provider is asked about these words.
	Looking,
	/// The user decides whether to go on.
	Ask(Found),
	Opening,
}

#[derive(Clone, PartialEq, Debug)]
pub struct RestoreForm {
	pub entry: WordEntry,
	/// The box with the cursor and the suggestion that is marked in it.
	pub focused: Option<usize>,
	pub pick: Option<usize>,
	/// The user has the words of the wallet that makes room.
	pub has_old_words: bool,
	pub step: Step,
	pub error: Option<String>,
	touched: u64,
}

impl RestoreForm {
	pub fn new(now: u64) -> Self {
		Self { entry: WordEntry::default(), focused: None, pick: None, has_old_words: false, step: Step::Typing, error: None, touched: now }
	}

	/// Any change takes a restore back that has not begun to open.
	pub fn type_words(&mut self, text: &str, at: usize, now: u64) -> Focus {
		let focus = self.entry.enter(text, at);
		self.changed(now);
		focus
	}

	pub fn changed(&mut self, now: u64) {
		(self.pick, self.error, self.touched) = (None, None, now);
		if self.step != Step::Opening {
			self.step = Step::Typing;
		}
	}

	pub fn hint(&self) -> Option<&'static str> {
		if self.entry.has_too_many() {
			Some("Enter a recovery phrase with 12 or 24 words.")
		} else if self.entry.has_hidden() {
			Some("Words 13 to 24 are filled. Switch to 24 words to restore.")
		} else {
			None
		}
	}

	pub fn may_restore(&self, needs_words: bool) -> bool {
		self.step == Step::Typing && self.entry.is_filled() && (self.has_old_words || !needs_words)
	}

	/// The words to look up, if they can be right.
	fn start(&mut self) -> Option<String> {
		if self.step != Step::Typing || !self.entry.is_filled() {
			return None;
		}
		let phrase = self.entry.phrase();
		if parse_words(&phrase).is_err() {
			self.error = Some(NOT_VALID.into());
			return None;
		}
		(self.step, self.error) = (Step::Looking, None);
		Some(phrase)
	}

	/// Whether the wallet can be opened without another question.
	fn found(&mut self, found: Found) -> bool {
		if self.step != Step::Looking {
			return false;
		}
		self.step = match found {
			Found::ThisWallet | Found::EarlierWallet | Found::NoAccount => Step::Opening,
			Found::AccountOpen | Found::Unknown => Step::Ask(found),
		};
		self.step == Step::Opening
	}

	pub fn failed(&mut self, text: &str) {
		(self.step, self.error) = (Step::Typing, Some(text.into()));
	}

	pub fn expire(&mut self, now: u64) {
		if self.step == Step::Typing && now >= self.touched + FORGET_SECS && !self.entry.is_empty() {
			*self = Self::new(now);
		}
	}
}

/// What the user should know about the wallet that is on this computer now.
#[derive(Clone, PartialEq, Debug)]
pub struct OldWallet {
	pub text: String,
	/// It has or may have money and was never backed up.
	pub needs_words: bool,
}

impl OldWallet {
	/// `runs`: only then the balance is known for sure.
	pub fn of(wallet: &WalletSnapshot, runs: bool) -> Self {
		let mut text = String::new();
		if wallet.total_sats > 0 {
			text = format!("It holds {}. ", amount(wallet.total_sats, wallet.price));
		}
		text.push_str("It stays saved here, and its own recovery phrase brings it back.");
		if wallet.channel.as_ref().is_some_and(|channel| channel.usd > 0.0) {
			text.push_str(" Its dollars are not kept steady while another wallet is open.");
		}
		Self { text, needs_words: (wallet.total_sats > 0 || !runs) && !wallet.backed_up }
	}
}

pub fn begin(wallet: WalletCtx) {
	let mut form = wallet.restore;
	form.set(Some(RestoreForm::new(now_secs())));
}

/// Asks for the app password first. The question that may follow does not ask again.
pub fn restore(ctx: AppCtx, wallet: WalletCtx) {
	wallet.lock.guard(Guard::Secret, move || look_and_open(ctx, wallet));
}

/// Finds out about the words first. Runs on when the page is closed, but changes nothing then.
fn look_and_open(ctx: AppCtx, wallet: WalletCtx) {
	let mut form = wallet.restore;
	let Some(dir) = crate::files::wallet_dir() else { return };
	let Some(phrase) = form.write().as_mut().and_then(RestoreForm::start) else { return };
	spawn_forever(async move {
		let words = phrase.clone();
		let answer = aside(move || look(&EngineConfig::standard(dir), &words)).await;
		let found = answer.and_then(Result::ok).unwrap_or(Found::Unknown);
		let same = form.peek().as_ref().is_some_and(|form| form.entry.phrase() == phrase);
		if same && form.write().as_mut().is_some_and(|form| form.found(found)) {
			super::open(ctx, wallet, OpenMode::Restore(phrase));
		}
	});
}

/// The user goes on although the account may be closed by it.
pub fn restore_anyway(ctx: AppCtx, wallet: WalletCtx) {
	let mut form = wallet.restore;
	let phrase = form.write().as_mut().and_then(|form| {
		matches!(form.step, Step::Ask(_)).then(|| {
			form.step = Step::Opening;
			form.entry.phrase()
		})
	});
	if let Some(phrase) = phrase {
		super::open(ctx, wallet, OpenMode::Restore(phrase));
	}
}

/// The app locks itself. A restore that has begun goes on.
pub fn clear_words(wallet: WalletCtx) {
	let mut form = wallet.restore;
	let typed = form.peek().as_ref().is_some_and(|form| form.step != Step::Opening && !form.entry.is_empty());
	if typed {
		form.set(Some(RestoreForm::new(now_secs())));
	}
}

/// Clears the words. After a restore that failed, the wallet from before opens again.
pub fn cancel(ctx: AppCtx, wallet: WalletCtx) {
	let mut form = wallet.restore;
	form.set(None);
	let failed = matches!(*wallet.state.peek(), WalletState::NotOpened(_)) && *wallet.fresh.peek() == Some(Fresh::Restored);
	if failed && ctx.parts.peek().wallet {
		super::open(ctx, wallet, OpenMode::Existing);
	} else if failed {
		wallet.start_over();
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::wallet::fixtures;

	fn filled(count: usize) -> RestoreForm {
		let mut form = RestoreForm::new(100);
		form.entry.enter(&format!("{}{}", "abandon ".repeat(count - 1), if count == 12 { "about" } else { "art" }), 0);
		form
	}

	#[test]
	fn only_a_valid_phrase_is_looked_up() {
		let mut form = RestoreForm::new(100);
		assert!(!form.may_restore(false) && form.start().is_none());
		let mut form = filled(12);
		assert!(form.may_restore(false));
		assert!(!form.may_restore(true), "the old wallet's words come first");
		form.has_old_words = true;
		assert!(form.may_restore(true));
		form.entry.enter("zoo", 0);
		assert!(form.start().is_none());
		assert_eq!((form.error.as_deref(), form.step), (Some(NOT_VALID), Step::Typing));
		let mut form = filled(24);
		assert!(form.start().unwrap().ends_with("art"));
		assert_eq!(form.step, Step::Looking);
		assert!(form.start().is_none() && !form.may_restore(false), "one click is enough");
	}

	#[test]
	fn what_was_found_decides_how_it_goes_on() {
		for (found, goes_on) in [
			(Found::ThisWallet, true),
			(Found::EarlierWallet, true),
			(Found::NoAccount, true),
			(Found::AccountOpen, false),
			(Found::Unknown, false),
		] {
			let mut form = filled(12);
			form.start();
			assert_eq!(form.found(found), goes_on, "{found:?}");
			assert_eq!(form.step, if goes_on { Step::Opening } else { Step::Ask(found) });
		}
		// Whoever changed something meanwhile has taken it back.
		let mut form = filled(12);
		form.start();
		form.type_words("zoo", 0, 101);
		assert!(!form.found(Found::NoAccount));
		assert_eq!(form.step, Step::Typing);
	}

	#[test]
	fn the_words_do_not_stay_for_ever() {
		let mut form = filled(12);
		form.expire(100 + 299);
		assert!(!form.entry.is_empty());
		form.type_words("zoo", 0, 390);
		form.expire(100 + 300);
		assert!(!form.entry.is_empty(), "typing counts");
		form.expire(690);
		assert!(form.entry.is_empty());
		// Not while they are used.
		let mut form = filled(12);
		form.start();
		form.expire(10_000);
		assert!(!form.entry.is_empty());
		assert!(!format!("{form:?}").contains("abandon"));
	}

	#[test]
	fn a_failure_keeps_the_words() {
		let mut form = filled(12);
		form.start();
		form.found(Found::NoAccount);
		form.failed("The disk is full.");
		assert_eq!((form.error.as_deref(), form.step), (Some("The disk is full."), Step::Typing));
		assert!(form.may_restore(false));
	}

	#[test]
	fn hidden_and_surplus_words_are_explained() {
		let mut form = filled(24);
		assert_eq!(form.hint(), None);
		form.entry.set_count(12);
		assert_eq!(form.hint(), Some("Words 13 to 24 are filled. Switch to 24 words to restore."));
		let mut form = filled(12);
		form.entry.enter(&"abandon ".repeat(25), 0);
		assert_eq!(form.hint(), Some("Enter a recovery phrase with 12 or 24 words."));
	}

	#[test]
	fn the_wallet_that_makes_room_is_described() {
		let mut wallet = fixtures::account();
		let old = OldWallet::of(&wallet, true);
		assert_eq!(old.text, "It holds $100.00. It stays saved here, and its own recovery phrase brings it back. Its dollars are not kept steady while another wallet is open.");
		assert!(old.needs_words);
		wallet.backed_up = true;
		assert!(!OldWallet::of(&wallet, true).needs_words);
		assert!(!OldWallet::of(&wallet, false).needs_words);
		let old = OldWallet::of(&fixtures::empty(), true);
		assert_eq!(old.text, "It stays saved here, and its own recovery phrase brings it back.");
		assert!(!old.needs_words);
		// Money may have arrived that a wallet that does not run can't know of.
		assert!(OldWallet::of(&fixtures::empty(), false).needs_words);
	}
}
