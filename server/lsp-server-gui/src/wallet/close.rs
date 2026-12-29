//! Closing the account, together with the provider or without it.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use wallet_engine::wallet::{CloseRefusal, CloseReview};

use super::{WalletCtx, WalletDialog};
use crate::lock::Guard;

/// What has to be typed before the wallet closes the account alone.
pub const PHRASE: &str = "FORCE CLOSE";

#[derive(Clone, PartialEq, Debug, Default)]
pub enum Step {
	/// Asking the wallet what a close would bring.
	#[default]
	Looking,
	/// Not possible now. The error says why.
	Refused,
	Together(CloseReview),
	Alone(CloseReview),
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct CloseForm {
	pub step: Step,
	pub typed: String,
	pub busy: bool,
	/// The provider said no, so closing without it is offered.
	pub stuck: bool,
	pub error: Option<String>,
}

impl CloseForm {
	pub fn reviewed(&mut self, review: Result<CloseReview, CloseRefusal>) {
		// An answer to a dialog that was closed and opened again changes nothing.
		if self.step != Step::Looking {
			return;
		}
		match review {
			Ok(review) if review.alone => self.step = Step::Alone(review),
			Ok(review) => self.step = Step::Together(review),
			Err(why) => (self.step, self.error) = (Step::Refused, Some(why.to_string())),
		}
	}

	pub fn go_alone(&mut self) {
		if let (Step::Together(review), true, false) = (&self.step, self.stuck, self.busy) {
			*self = Self { step: Step::Alone(review.clone()), ..Self::default() };
		}
	}

	pub fn may_close(&self) -> bool {
		!self.busy
			&& match self.step {
				Step::Looking | Step::Refused => false,
				Step::Together(_) => true,
				Step::Alone(_) => self.typed.trim() == PHRASE,
			}
	}

	/// Whether to close alone, or nothing when it must not start now.
	pub fn start(&mut self) -> Option<bool> {
		if !self.may_close() {
			return None;
		}
		(self.busy, self.error) = (true, None);
		Some(matches!(self.step, Step::Alone(_)))
	}

	pub fn refused(&mut self, why: CloseRefusal) {
		self.busy = false;
		self.stuck = why == CloseRefusal::NotAgreed;
		self.error = Some(why.to_string());
	}
}

/// Opens the dialog and asks the wallet what a close would bring.
pub fn ask(wallet: WalletCtx) {
	let mut form = wallet.close;
	wallet.ask_for(WalletDialog::CloseAccount);
	let handle = wallet.handle();
	spawn_forever(async move {
		let review = match handle {
			Some(handle) => handle.review_close().await,
			None => Err(CloseRefusal::NotStarted),
		};
		form.write().reviewed(review);
	});
}

/// Closes the account and then the dialog. Always needs the app password.
pub fn close(wallet: WalletCtx) {
	// Nothing to ask for when it can't start anyway.
	if wallet.close.peek().may_close() {
		wallet.lock.guard(Guard::Secret, move || close_now(wallet));
	}
}

fn close_now(wallet: WalletCtx) {
	let mut form = wallet.close;
	let Some(alone) = form.write().start() else { return };
	let handle = wallet.handle();
	spawn_forever(async move {
		let closed = match handle {
			Some(handle) => handle.close_account(alone).await,
			None => Err(CloseRefusal::NotStarted),
		};
		match closed {
			Ok(()) => wallet.close_dialog(),
			Err(why) => form.write().refused(why),
		}
	});
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::close_review;
	use super::*;

	fn form(alone: bool) -> CloseForm {
		let mut form = CloseForm::default();
		form.reviewed(Ok(close_review(alone)));
		form
	}

	#[test]
	fn the_review_decides_the_step() {
		assert_eq!(form(false).step, Step::Together(close_review(false)));
		assert_eq!(form(true).step, Step::Alone(close_review(true)));
		let mut refused = CloseForm::default();
		assert!(!refused.may_close(), "nothing is known yet");
		refused.reviewed(Err(CloseRefusal::Moving));
		assert_eq!(refused.step, Step::Refused);
		assert!(refused.error.as_ref().unwrap().contains("last move") && !refused.may_close());
		refused.reviewed(Ok(close_review(false)));
		assert_eq!(refused.step, Step::Refused, "a late answer changes nothing");
	}

	#[test]
	fn closing_alone_needs_the_words() {
		let mut form = form(true);
		for typed in ["", "FORCE", "force close", "FORCE  CLOSE"] {
			form.typed = typed.into();
			assert_eq!(form.start(), None, "{typed:?}");
		}
		form.typed = " FORCE CLOSE ".into();
		assert_eq!(form.start(), Some(true));
	}

	#[test]
	fn two_clicks_ask_once() {
		let mut form = form(false);
		assert_eq!(form.start(), Some(false));
		assert_eq!(form.start(), None);
		form.refused(CloseRefusal::NotStarted);
		assert!(!form.stuck);
		assert_eq!(form.start(), Some(false), "it can be tried again");
		assert_eq!(form.error, None);
	}

	#[test]
	fn a_provider_that_says_no_leads_to_the_close_without_it() {
		let mut form = form(false);
		form.go_alone();
		assert_eq!(form.step, Step::Together(close_review(false)), "not offered before");
		form.start();
		form.go_alone();
		assert!(form.busy, "not while the request runs");
		form.refused(CloseRefusal::NotAgreed);
		assert!(form.stuck && form.error.as_ref().unwrap().contains("without the provider"));
		form.go_alone();
		assert_eq!((&form.step, form.error.clone(), form.may_close()), (&Step::Alone(close_review(false)), None, false));
	}
}
