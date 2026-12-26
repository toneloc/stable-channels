//! The pages before the first wallet, in Android's order and words.

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum IntroPage {
	#[default]
	Welcome,
	Add,
	Target,
	Stay,
	Control,
	Ready,
}

impl IntroPage {
	pub const EACH: [Self; 6] = [Self::Welcome, Self::Add, Self::Target, Self::Stay, Self::Control, Self::Ready];

	pub fn words(self) -> (&'static str, &'static str) {
		match self {
			Self::Welcome => ("Stable Money. Your Bitcoin.", "Your keys, your bitcoin."),
			Self::Add => ("Add bitcoin", "Click Receive on Home for a Lightning invoice or a bitcoin address."),
			Self::Target => ("Set a dollar target", "On Home, move the slider to set your dollar target."),
			Self::Stay => (
				"Stay connected to stay stable",
				"Small, frequent payments keep your dollar balance steady. The app keeps running when you close its window.",
			),
			Self::Control => (
				"You stay in control",
				"Back up your recovery phrase in Settings. Anyone with it can spend your bitcoin.",
			),
			Self::Ready => ("Ready when you are", "Create or restore your wallet."),
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Intro {
	pub page: IntroPage,
	agreed: bool,
	nudged: bool,
	seen: bool,
}

impl Intro {
	/// For someone who went through it before.
	pub fn seen() -> Self {
		Self { page: IntroPage::Ready, agreed: true, nudged: false, seen: true }
	}

	pub fn is_seen(&self) -> bool {
		self.seen
	}

	pub fn next(&mut self) {
		self.go(IntroPage::EACH.get(self.page as usize + 1).copied().unwrap_or(IntroPage::Ready));
	}

	pub fn skip(&mut self) {
		self.go(IntroPage::Ready);
	}

	/// Only with the consent.
	fn go(&mut self, page: IntroPage) {
		self.nudged = !self.agreed;
		if self.agreed {
			self.page = page;
		}
	}

	pub fn back(&mut self) {
		self.page = IntroPage::EACH[(self.page as usize).saturating_sub(1)];
	}

	pub fn has_back(&self) -> bool {
		!self.seen && self.page != IntroPage::Welcome
	}

	pub fn agree(&mut self, agreed: bool) {
		(self.agreed, self.nudged) = (agreed, false);
	}

	/// Whether the tick that is missing was asked for.
	pub fn nudged(&self) -> bool {
		self.nudged
	}

	pub fn may_start(&self) -> bool {
		self.agreed
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn nothing_goes_on_without_the_consent() {
		let mut intro = Intro::default();
		assert!(!intro.nudged());
		intro.next();
		assert_eq!((intro.page, intro.nudged()), (IntroPage::Welcome, true));
		let mut intro = Intro::default();
		intro.skip();
		assert_eq!((intro.page, intro.nudged()), (IntroPage::Welcome, true));
		assert!(!intro.may_start());
		intro.agree(true);
		assert!(!intro.nudged());
		intro.skip();
		assert_eq!(intro.page, IntroPage::Ready);
		assert!(intro.may_start());
		// Back at the start the tick can be taken away again.
		(0..9).for_each(|_| intro.back());
		assert_eq!(intro.page, IntroPage::Welcome);
		intro.agree(false);
		intro.skip();
		assert_eq!((intro.page, intro.may_start()), (IntroPage::Welcome, false));
	}

	#[test]
	fn the_pages_follow_each_other() {
		let mut intro = Intro::default();
		intro.agree(true);
		let mut seen = vec![intro.page];
		for _ in 0..7 {
			intro.next();
			seen.push(intro.page);
		}
		seen.dedup();
		assert_eq!(seen, IntroPage::EACH);
		intro.back();
		assert_eq!(intro.page, IntroPage::Control);
	}

	#[test]
	fn who_has_seen_it_starts_at_the_end() {
		let intro = Intro::seen();
		assert_eq!((intro.page, intro.may_start(), intro.has_back()), (IntroPage::Ready, true, false));
	}

	#[test]
	fn every_page_says_something_else() {
		for (index, page) in IntroPage::EACH.into_iter().enumerate() {
			let (title, text) = page.words();
			assert!(!title.contains(';') && !text.contains(';') && !text.contains("phone") && !text.contains("Tap"), "{text}");
			assert!(IntroPage::EACH[..index].iter().all(|other| other.words() != (title, text)));
		}
	}
}
