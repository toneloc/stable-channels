//! Showing the recovery phrase: a short quiz first, then the words for as long as the user looks at them.

use std::fmt;

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use wallet_engine::snapshot::WalletSnapshot;

use super::WalletCtx;
use crate::lock::Guard;
use crate::platform::{aside, copy_secret};
use crate::shell::Side;
use crate::state::AppCtx;

/// So long the copied words stay in the clipboard.
pub const CLEAR_SECS: u64 = 60;

pub struct Question {
	pub prompt: &'static str,
	pub options: [&'static str; 2],
	pub right: usize,
	/// The heading and the explanation after a right and a wrong answer.
	pub if_right: (&'static str, &'static str),
	pub if_wrong: (&'static str, &'static str),
}

pub const QUESTIONS: [Question; 2] = [
	Question {
		prompt: "If you lose your Secret Recovery Phrase, Stable Channels...",
		options: ["Can get it back for you", "Can't help you"],
		right: 1,
		if_right: (
			"Right! No one can help get your Secret Recovery Phrase back",
			"Write it down, engrave it on metal, or keep it in multiple secret spots so you never lose it. If you lose it, it's gone forever.",
		),
		if_wrong: (
			"Wrong! No one can help get your Secret Recovery Phrase back",
			"If you lose your Secret Recovery Phrase, it's gone forever. No one can help you get it back, no matter what they might say.",
		),
	},
	Question {
		prompt: "If anyone, even a support agent, asks for your Secret Recovery Phrase...",
		options: ["You're being scammed", "You should give it to them"],
		right: 0,
		if_right: (
			"Right! Never share your Secret Recovery Phrase with anyone",
			"Stable Channels support will never ask for your recovery phrase. Anyone asking for it is trying to steal your funds.",
		),
		if_wrong: (
			"Wrong! Never share your Secret Recovery Phrase with anyone",
			"No legitimate agent, developer, or service will ever ask for your recovery phrase. If they do, it is always a scam.",
		),
	},
];

pub const GUIDELINES: [(&str, &str); 4] = [
	(
		"Your Words Are Your Master Key",
		"Your words mathematically derive all private keys in your wallet. Anyone with these words has full, irreversible control of your funds.",
	),
	(
		"We never have it",
		"Stable Channels never stores your Secret Recovery Phrase and will never ask for it. Without your written copy, no one can recover your wallet.",
	),
	(
		"Beware of Impersonators",
		"Support staff, developers, or bots will never ask for your recovery phrase. Never share it with anyone under any circumstance.",
	),
	(
		"Store Offline on Physical Media",
		"Write your words on paper or stamp them on metal kept in a private, secure location. Never take screenshots or save digital copies in cloud notes.",
	),
];

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Step {
	/// The page with the way in.
	#[default]
	Start,
	Intro,
	Question(usize),
	Answered {
		question: usize,
		right: bool,
	},
	Words,
}

/// Never printed.
#[derive(Clone, PartialEq)]
pub struct Phrase(String);

impl fmt::Debug for Phrase {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		f.write_str("Phrase")
	}
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct Backup {
	pub step: Step,
	/// Only while the words are on the screen.
	phrase: Option<Phrase>,
	/// Reading them from the keychain.
	pub busy: bool,
	/// They were on the screen since the quiz, and are not any more.
	seen: bool,
	pub error: Option<String>,
}

impl Backup {
	pub fn start(&mut self) {
		*self = Self { step: Step::Intro, ..Self::default() };
	}

	pub fn answer(&mut self, option: usize) {
		if let Step::Question(question) = self.step {
			self.step = Step::Answered { question, right: QUESTIONS[question].right == option };
		}
	}

	/// The next question, the same one after a wrong answer, or the words.
	pub fn go_on(&mut self) {
		self.step = match self.step {
			Step::Intro => Step::Question(0),
			Step::Answered { question, right: false } => Step::Question(question),
			Step::Answered { question, right: true } if question + 1 < QUESTIONS.len() => Step::Question(question + 1),
			Step::Answered { .. } => Step::Words,
			step => step,
		};
	}

	pub fn back(&mut self) {
		self.step = match self.step {
			Step::Question(0) => Step::Intro,
			Step::Question(question) => Step::Question(question - 1),
			Step::Answered { question, .. } => Step::Question(question),
			_ => Step::Start,
		};
		if self.step == Step::Start {
			*self = Self::default();
		}
	}

	/// True when the words have to be read now.
	fn ask(&mut self) -> bool {
		let may = self.step == Step::Words && !self.busy && self.phrase.is_none();
		if may {
			(self.busy, self.error) = (true, None);
		}
		may
	}

	fn read(&mut self, words: Result<String, String>) {
		// The page was left in the meantime.
		if !self.busy {
			return;
		}
		self.busy = false;
		match words {
			Ok(words) => self.phrase = Some(Phrase(words)),
			Err(why) => self.error = Some(why),
		}
	}

	/// `focused`: the window had the user's attention until now.
	pub fn hide(&mut self, focused: bool) {
		self.seen |= focused && self.phrase.is_some();
		self.phrase = None;
	}

	/// Whether the words are or were on the screen.
	pub fn was_seen(&self, focused: bool) -> bool {
		self.seen || (focused && self.phrase.is_some())
	}

	/// The words for the page, only while its window has the user's attention.
	pub fn shown(&self, focused: bool) -> Option<Vec<String>> {
		let phrase = self.phrase.as_ref().filter(|_| focused)?;
		Some(phrase.0.split_whitespace().map(str::to_string).collect())
	}
}

impl WalletCtx {
	/// Whatever hides the window or leaves the page also takes the words off the screen.
	pub fn hide_words(self) {
		let mut backup = self.backup;
		if backup.peek().phrase.is_some() {
			let focused = *self.focused.peek();
			backup.write().hide(focused);
		}
	}
}

/// Shows the words, after the app password when there is one.
pub fn reveal(wallet: WalletCtx) {
	wallet.lock.guard(Guard::Secret, move || reveal_now(wallet));
}

fn reveal_now(wallet: WalletCtx) {
	let mut backup = wallet.backup;
	let Some(handle) = wallet.handle() else { return };
	if !backup.write().ask() {
		return;
	}
	spawn_forever(async move {
		let words = aside(move || handle.words().map_err(|error| error.to_string())).await;
		backup.write().read(words.unwrap_or_else(|| Err("The recovery phrase can't be read. Try again.".into())));
	});
}

pub fn copy(mut ctx: AppCtx, wallet: WalletCtx) {
	let Some(phrase) = wallet.backup.peek().phrase.clone() else { return };
	let copied = copy_secret(&phrase.0, std::time::Duration::from_secs(CLEAR_SECS));
	let text = if copied { "Copied. It is cleared in 60 seconds." } else { "The clipboard can't be used right now." };
	ctx.tell(Side::Wallet, text, !copied);
}

/// The user has written them down. Without having seen them it only leaves the page.
pub fn done(mut ctx: AppCtx, wallet: WalletCtx) {
	let mut backup = wallet.backup;
	let seen = std::mem::take(&mut *backup.write()).was_seen(*wallet.focused.peek());
	let Some(handle) = wallet.handle().filter(|_| seen) else { return };
	spawn_forever(async move {
		if !matches!(aside(move || handle.words_backed_up()).await, Some(Ok(()))) {
			ctx.tell(Side::Wallet, "The backup could not be noted. The reminder stays on Home.", true);
		}
	});
}

/// There is money that only this computer can reach.
pub fn needs_backup(wallet: &WalletSnapshot) -> bool {
	!wallet.backed_up && (wallet.total_sats > 0 || wallet.opening.is_some())
}

/// The page with public test words on it.
#[cfg(test)]
pub fn with_words(words: &str) -> Backup {
	Backup { step: Step::Words, phrase: Some(Phrase(words.into())), ..Backup::default() }
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{account, empty};
	use super::*;

	const WORDS: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";

	fn at_the_words() -> Backup {
		let mut backup = Backup::default();
		backup.start();
		backup.go_on();
		for question in &QUESTIONS {
			backup.answer(question.right);
			backup.go_on();
		}
		backup
	}

	#[test]
	fn two_right_answers_lead_to_the_words() {
		let mut backup = Backup::default();
		backup.go_on();
		backup.answer(0);
		assert_eq!(backup.step, Step::Start, "nothing to answer yet");
		backup.start();
		backup.go_on();
		backup.answer(0);
		assert_eq!(backup.step, Step::Answered { question: 0, right: false });
		backup.go_on();
		assert_eq!(backup.step, Step::Question(0), "the same one again");
		backup.answer(1);
		backup.go_on();
		assert_eq!(backup.step, Step::Question(1));
		backup.answer(1);
		assert_eq!(backup.step, Step::Answered { question: 1, right: false });
		backup.go_on();
		backup.answer(0);
		backup.go_on();
		assert_eq!(backup.step, Step::Words);
		assert_eq!(at_the_words().step, Step::Words);
	}

	#[test]
	fn back_goes_one_step_and_forgets_the_words() {
		let mut backup = at_the_words();
		assert!(backup.ask());
		backup.read(Ok(WORDS.into()));
		backup.back();
		assert_eq!(backup, Backup::default());
		backup.start();
		backup.go_on();
		backup.back();
		assert_eq!(backup.step, Step::Intro);
		backup.back();
		assert_eq!(backup.step, Step::Start);
	}

	#[test]
	fn the_words_are_there_only_while_someone_looks() {
		let mut backup = Backup::default();
		assert!(!backup.ask(), "the quiz comes first");
		backup = at_the_words();
		assert!(backup.ask() && !backup.ask(), "one read at a time");
		backup.read(Err("The keychain is locked.".into()));
		assert_eq!((backup.shown(true), backup.was_seen(true)), (None, false));
		assert!(backup.ask());
		assert_eq!(backup.error, None);
		backup.read(Ok(WORDS.into()));
		assert_eq!(backup.shown(true).unwrap().len(), 12);
		assert_eq!(backup.shown(false), None);
		assert!(!format!("{backup:?}").contains("sausage"));
		assert!(backup.was_seen(true) && !backup.was_seen(false));
		backup.hide(false);
		assert_eq!((backup.shown(true), backup.was_seen(true)), (None, false), "nobody saw them");
		assert!(backup.ask());
		backup.read(Ok(WORDS.into()));
		backup.hide(true);
		assert_eq!((backup.shown(true), backup.was_seen(false)), (None, true));
		let mut left = at_the_words();
		left.ask();
		left.back();
		left.read(Ok(WORDS.into()));
		assert_eq!(left, Backup::default(), "too late");
	}

	#[test]
	fn the_reminder_is_for_money_without_a_backup() {
		let with = |sats, backed_up| WalletSnapshot { total_sats: sats, backed_up, ..account() };
		assert!(needs_backup(&with(1, false)));
		assert!(!needs_backup(&with(1, true)));
		assert!(!needs_backup(&empty()));
	}
}
