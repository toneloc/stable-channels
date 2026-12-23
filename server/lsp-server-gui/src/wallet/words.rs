//! The numbered boxes for recovery words, with Android's rules.

use std::fmt;

use wallet_engine::seed::{is_word, words_starting_with};

const FEW: usize = 12;
const MANY: usize = 24;
const SUGGESTIONS: usize = 4;

/// Where the cursor goes after a change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Focus {
	Stay,
	Box(usize),
	Done,
}

#[derive(Clone, PartialEq, Eq)]
pub struct WordEntry {
	/// One for each of the 24 boxes, also when only 12 are shown.
	pub words: Vec<String>,
	count: usize,
	/// More than 24 words were pasted. Nothing was filled in, so none of them is cut off unseen.
	too_many: bool,
}

impl Default for WordEntry {
	fn default() -> Self {
		Self { words: vec![String::new(); MANY], count: FEW, too_many: false }
	}
}

impl fmt::Debug for WordEntry {
	fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
		write!(f, "WordEntry({} boxes)", self.count)
	}
}

impl WordEntry {
	pub fn count(&self) -> usize {
		self.count
	}

	pub fn has_too_many(&self) -> bool {
		self.too_many
	}

	pub fn is_empty(&self) -> bool {
		self.words.iter().all(String::is_empty)
	}

	/// The words in the boxes that are shown.
	pub fn phrase(&self) -> String {
		self.words[..self.count].join(" ")
	}

	/// Words behind the twelfth while 12 is chosen. The first 12 alone could be another wallet.
	pub fn has_hidden(&self) -> bool {
		self.words[self.count..].iter().any(|word| !word.is_empty())
	}

	pub fn is_filled(&self) -> bool {
		!self.too_many && !self.has_hidden() && self.words[..self.count].iter().all(|word| !word.is_empty())
	}

	pub fn set_count(&mut self, count: usize) {
		if [FEW, MANY].contains(&count) {
			self.count = count;
		}
	}

	/// What is typed or pasted into a box. Twelve or more words are a phrase and start at the first box, fewer go on from this one.
	pub fn enter(&mut self, text: &str, at: usize) -> Focus {
		if self.words.get(at).is_none_or(|word| word == text) {
			return Focus::Stay;
		}
		let typed = letters(text);
		let ends = text.chars().last().is_some_and(|last| !last.is_ascii_alphabetic());
		if typed.len() >= FEW {
			// The second half of a phrase whose first half is there already.
			let rest = at > 0 && at + typed.len() == self.count && self.words[..at].iter().all(|word| !word.is_empty());
			return if rest { self.put(typed, at, false) } else { self.fill(without(&self.words[at], typed)) };
		}
		self.too_many = false;
		if typed.len() > 1 {
			return if at + typed.len() > self.count { Focus::Stay } else { self.put(typed, at, ends) };
		}
		let word = typed.into_iter().next().unwrap_or_default();
		let finished = (ends && !word.is_empty()) || suggestions(&word) == [word.as_str()];
		self.words[at] = word;
		if finished { self.next(at) } else { Focus::Stay }
	}

	pub fn choose(&mut self, word: &str, at: usize) -> Focus {
		let Some(place) = self.words.get_mut(at) else { return Focus::Stay };
		*place = word.to_string();
		self.too_many = false;
		self.next(at)
	}

	pub fn next(&self, after: usize) -> Focus {
		if after + 1 < self.count { Focus::Box(after + 1) } else { Focus::Done }
	}

	fn put(&mut self, typed: Vec<String>, at: usize, ends: bool) -> Focus {
		self.too_many = false;
		let last = at + typed.len() - 1;
		self.words.splice(at..=last, typed);
		if ends || last + 1 == self.count { self.next(last) } else { Focus::Box(last) }
	}

	fn fill(&mut self, mut typed: Vec<String>) -> Focus {
		if typed.len() > MANY {
			self.too_many = true;
			return Focus::Stay;
		}
		let count = if typed.len() > FEW { MANY } else { FEW };
		let filled = typed.len();
		typed.resize(MANY, String::new());
		*self = Self { words: typed, count, too_many: false };
		if filled < count { Focus::Box(filled) } else { Focus::Done }
	}
}

pub fn suggestions(start: &str) -> &'static [&'static str] {
	let all = words_starting_with(start);
	&all[..all.len().min(SUGGESTIONS)]
}

/// A box is marked once its letters can't become a word any more, or when it is left without one.
pub fn is_invalid(word: &str, is_editing: bool) -> bool {
	!word.is_empty() && !is_word(word) && (!is_editing || suggestions(word).is_empty())
}

/// Everything that is not a letter only separates words.
fn letters(text: &str) -> Vec<String> {
	let lower = text.to_lowercase();
	lower.split(|c: char| !c.is_ascii_lowercase()).filter(|word| !word.is_empty()).map(String::from).collect()
}

/// A phrase pasted beside letters in the box arrives joined to them. They go when that alone makes a word.
fn without(letters: &str, mut typed: Vec<String>) -> Vec<String> {
	let rest = |joined: &str, word: Option<&str>| word.filter(|word| !is_word(joined) && is_word(word)).map(String::from);
	if letters.is_empty() {
		return typed;
	}
	let last = typed.len() - 1;
	if let Some(word) = rest(&typed[0], typed[0].strip_prefix(letters)) {
		typed[0] = word;
	} else if let Some(word) = rest(&typed[last], typed[last].strip_suffix(letters)) {
		typed[last] = word;
	}
	typed
}

#[cfg(test)]
mod tests {
	use super::*;

	fn phrase(count: usize) -> String {
		format!("{}{}", "abandon ".repeat(count - 1), if count == 12 { "about" } else { "art" })
	}

	fn typed(phrase: &str) -> WordEntry {
		let mut entry = WordEntry::default();
		entry.enter(phrase, 0);
		entry
	}

	#[test]
	fn suggests_up_to_four_words() {
		assert_eq!(suggestions("ab"), ["abandon", "ability", "able", "about"]);
		for nothing in ["", "xq", "zz", "Ab"] {
			assert!(suggestions(nothing).is_empty(), "{nothing}");
		}
		assert_eq!(suggestions("zoo"), ["zoo"]);
	}

	#[test]
	fn marks_only_what_cannot_be_right() {
		assert!(!is_invalid("aba", true), "it can still become a word");
		assert!(is_invalid("abandonx", true));
		assert!(is_invalid("aba", false));
		assert!(!is_invalid("abandon", false) && !is_invalid("", false));
	}

	#[test]
	fn a_word_that_is_finished_moves_on() {
		let mut entry = WordEntry::default();
		assert_eq!(entry.enter("zoo", 0), Focus::Box(1), "no other word starts like this");
		assert_eq!(entry.enter("zoo", 0), Focus::Stay, "nothing was changed");
		assert_eq!(entry.enter("act", 1), Focus::Stay, "it can become actor");
		assert_eq!(entry.enter("act ", 1), Focus::Box(2));
		assert_eq!(entry.enter("Act\u{2019}", 2), Focus::Box(3));
		assert_eq!(entry.words[..3], ["zoo", "act", "act"]);
		assert_eq!(entry.enter("zoo", 11), Focus::Done);
		assert_eq!(entry.choose("ability", 3), Focus::Box(4));
		assert_eq!(entry.words[3], "ability");
	}

	#[test]
	fn a_space_never_empties_other_boxes() {
		let mut entry = typed(&phrase(12));
		assert_eq!(entry.enter("ab out", 11), Focus::Stay);
		assert_eq!(entry.phrase(), phrase(12));
		assert_eq!(entry.enter(" ", 2), Focus::Stay);
		assert_eq!((entry.words[0].as_str(), entry.words[2].as_str(), entry.words[11].as_str()), ("abandon", "", "about"));
	}

	#[test]
	fn a_whole_phrase_fits_into_any_box() {
		let mut entry = WordEntry::default();
		assert_eq!(entry.enter(&phrase(24), 5), Focus::Done);
		assert_eq!((entry.count(), entry.phrase()), (24, phrase(24)));
		assert!(entry.is_filled());
		assert_eq!(entry.enter(&phrase(12), 20), Focus::Done);
		assert_eq!((entry.count(), entry.phrase()), (12, phrase(12)));
		// Thirteen words are no phrase, but nothing is cut off.
		let mut entry = WordEntry::default();
		assert_eq!(entry.enter(&format!("zoo {}", phrase(12)), 0), Focus::Box(13));
		assert_eq!(entry.count(), 24);
	}

	#[test]
	fn a_phrase_can_come_in_two_halves() {
		let whole = phrase(24);
		let words: Vec<_> = whole.split(' ').collect();
		let mut entry = typed(&words[..12].join(" "));
		entry.set_count(24);
		assert_eq!(entry.enter(&words[12..].join(" "), 12), Focus::Done);
		assert_eq!((entry.count(), entry.phrase()), (24, whole));
	}

	#[test]
	fn a_few_words_fill_from_their_box() {
		let mut entry = WordEntry::default();
		assert_eq!(entry.enter("1. abandon\n2. ability", 0), Focus::Box(1));
		assert_eq!(entry.words[..2], ["abandon", "ability"]);
		let mut entry = typed(&phrase(24));
		assert_eq!(entry.enter("abandon a", 4), Focus::Box(5));
		assert_eq!((entry.words[5].as_str(), entry.words[23].as_str()), ("a", "art"));
		assert_eq!(entry.enter("able ", 10), Focus::Box(11));
		let mut entry = typed(&phrase(12));
		assert_eq!(entry.enter("abandon ability able", 10), Focus::Stay, "they do not fit");
		assert_eq!(entry.phrase(), phrase(12));
	}

	#[test]
	fn too_many_words_are_refused_as_a_whole() {
		let mut entry = typed(&phrase(12));
		assert_eq!(entry.enter(&format!("zoo {}", phrase(24)), 0), Focus::Stay);
		assert!(entry.has_too_many() && !entry.is_filled());
		assert_eq!(entry.phrase(), phrase(12));
		entry.enter("able", 0);
		assert!(!entry.has_too_many() && entry.is_filled());
	}

	#[test]
	fn hidden_words_hold_the_restore_back() {
		let mut entry = typed(&phrase(24));
		entry.set_count(12);
		assert!(entry.has_hidden() && !entry.is_filled());
		entry.set_count(13);
		assert_eq!(entry.count(), 12);
		entry.set_count(24);
		assert!(!entry.has_hidden() && entry.is_filled());
		let mut twelve = typed(&phrase(12));
		assert!(!twelve.has_hidden() && twelve.is_filled());
		twelve.set_count(24);
		assert!(!twelve.is_filled());
	}

	#[test]
	fn letters_beside_a_pasted_phrase_are_dropped() {
		for pasted in [format!("ab{}", phrase(12)), format!("{}ab", phrase(12))] {
			let mut entry = WordEntry::default();
			assert_eq!(entry.enter("ab", 0), Focus::Stay);
			assert_eq!(entry.enter(&pasted, 0), Focus::Done);
			assert_eq!(entry.phrase(), phrase(12));
		}
		// "ex" before "act" makes a word of its own, so it stays.
		let mut entry = WordEntry::default();
		entry.enter("ex", 0);
		entry.enter(&format!("exact {}", "abandon ".repeat(11)), 0);
		assert_eq!(entry.words[0], "exact");
	}

	#[test]
	fn the_words_are_never_printed() {
		assert!(!format!("{:?}", typed(&phrase(12))).contains("abandon"));
	}
}
