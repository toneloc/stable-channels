//! The backup page: the quiz, and the recovery phrase behind it.

use dioxus::prelude::*;

use crate::state::AppCtx;
use crate::ui::wallet::parts::FormError;
use crate::ui::widgets::{Icon, Modal, Spinner};
use crate::wallet::backup::{copy, done, reveal, Backup as State, Step, CLEAR_SECS, GUIDELINES, QUESTIONS};
use crate::wallet::restore::begin;
use crate::wallet::WalletCtx;

#[component]
pub fn Backup() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut backup = wallet.backup;
	let mut learn = use_signal(|| false);
	// Another page or a locked app: the words go with this page.
	use_drop(move || backup.set(State::default()));
	let step = backup.read().step;
	let more = rsx! {
		button { class: "btn ghost", onclick: move |_| learn.set(true), "Learn more" }
	};
	rsx! {
		match step {
			Step::Start => rsx! { Start {} },
			Step::Intro => rsx! {
				section { class: "card quiz",
					div { class: "outcome-mark", Icon { name: "key", size: 28 } }
					h2 { "To reveal your Secret Recovery Phrase, you need to correctly answer two questions" }
					button { class: "btn primary", onclick: move |_| backup.write().go_on(), "Get started" }
					{more}
				}
			},
			Step::Question(number) => {
				let question = &QUESTIONS[number];
				rsx! {
					section { class: "card quiz",
						span { class: "muted small", "Question {number + 1} of {QUESTIONS.len()}" }
						h2 { "{question.prompt}" }
						for (option, text) in question.options.into_iter().enumerate() {
							button { key: "{number}-{option}", class: "btn quiz-option", onclick: move |_| backup.write().answer(option), "{text}" }
						}
						{more}
					}
				}
			},
			Step::Answered { question, right } => {
				let (tone, icon, next) = if right { ("success", "check", "Continue") } else { ("danger", "x", "Try again") };
				let (heading, text) = if right { QUESTIONS[question].if_right } else { QUESTIONS[question].if_wrong };
				rsx! {
					section { class: "card quiz", role: "status",
						div { class: "outcome-mark {tone}", Icon { name: icon, size: 28 } }
						h2 { "{heading}" }
						p { "{text}" }
						button { class: "btn primary", onclick: move |_| backup.write().go_on(), "{next}" }
						{more}
					}
				}
			},
			Step::Words => rsx! { Words {} },
		}
		if step != Step::Start {
			button { class: "btn ghost", onclick: move |_| backup.write().back(), if step == Step::Words { "Cancel" } else { "Back" } }
		}
		if learn() {
			Modal {
				title: "Self-Custody Guidelines",
				sub: "Your Secret Recovery Phrase gives complete ownership of your Bitcoin and Lightning funds. Follow these core principles to stay secure.",
				onclose: move |_| learn.set(false),
				footer: rsx! { button { class: "btn primary", onclick: move |_| learn.set(false), "Done" } },
				div { class: "stack",
					for (title, text) in GUIDELINES {
						div { key: "{title}", class: "guideline", strong { "{title}" } p { "{text}" } }
					}
				}
			}
		}
	}
}

#[component]
fn Start() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut backup = wallet.backup;
	rsx! {
		section { class: "setting-section",
			div { class: "card",
				button { class: "setting-row", onclick: move |_| backup.write().start(),
					Icon { name: "key", size: 18 }
					span { "Reveal Secret Recovery Phrase" }
					Icon { name: "chevron-right", size: 16 }
				}
			}
			p { "Write these words down and store them safely. Anyone with these words can access your funds." }
		}
		section { class: "setting-section",
			div { class: "card",
				button { class: "setting-row", onclick: move |_| begin(wallet),
					Icon { name: "refresh", size: 18 }
					span { "Restore another wallet" }
					Icon { name: "chevron-right", size: 16 }
				}
			}
			p { "The wallet you use now stays saved on this computer. Its own recovery phrase brings it back." }
		}
	}
}

#[component]
fn Words() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let backup = wallet.backup;
	let mut asking = use_signal(|| false);
	let state = backup.read();
	let words = state.shown(*wallet.focused.read());
	let shown = words.is_some();
	rsx! {
		p { class: "wallet-note left", "Your Secret Recovery Phrase gives full access to your wallet. Do not share it with anyone." }
		if cfg!(target_os = "linux") {
			p { class: "wallet-note left", "Other programs on this computer can record the screen. Close those you don't trust first." }
		}
		div { class: "phrase",
			match words {
				Some(words) => rsx! {
					ol { class: "word-grid",
						for (index, word) in words.into_iter().enumerate() {
							li { key: "{index}", class: "word-box", span { class: "word-number", "{index + 1}" } span { class: "word", "{word}" } }
						}
					}
				},
				None => rsx! {
					div { class: "word-grid", "aria-hidden": "true",
						for index in 0..12 {
							div { key: "{index}", class: "word-box", span { class: "word-number", "{index + 1}" } span { class: "word", "•••••" } }
						}
					}
					button { class: "phrase-cover", disabled: state.busy, onclick: move |_| reveal(wallet),
						if state.busy {
							Spinner {}
						}
						strong { "Click to reveal" }
						span { "Make sure no one is watching your screen." }
					}
				},
			}
		}
		FormError { text: state.error.clone() }
		if shown {
			div { class: "row", style: "justify-content: center;",
				button { class: "btn", onclick: move |_| asking.set(true), Icon { name: "copy", size: 16 } "Copy" }
				button { class: "btn", onclick: move |_| wallet.hide_words(), "Hide" }
			}
		}
		button { class: "btn primary", disabled: !state.was_seen(*wallet.focused.read()), onclick: move |_| done(ctx, wallet), "I wrote it down" }
		if asking() && shown {
			Modal {
				title: "Copy Secret Recovery Phrase?",
				onclose: move |_| asking.set(false),
				footer: rsx! {
					button { class: "btn", onclick: move |_| asking.set(false), "Cancel" }
					button {
						class: "btn primary",
						onclick: move |_| {
							asking.set(false);
							copy(ctx, wallet);
						},
						"Copy to clipboard"
					}
				},
				p { "Your clipboard is accessible to other apps. For your protection, it will be automatically cleared in {CLEAR_SECS} seconds." }
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use super::*;
	use crate::wallet::fixtures;

	thread_local! {
		static WALLET: Cell<Option<WalletCtx>> = const { Cell::new(None) };
	}

	#[component]
	fn Probe() -> Element {
		use_context_provider(fixtures::app);
		let wallet = use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.backup.set(fixtures::phrase_shown());
			WALLET.with(|cell| cell.set(Some(wallet)));
			wallet
		});
		let shown = wallet.in_btc;
		rsx! {
			if !shown() {
				Backup {}
			}
		}
	}

	fn page(change: impl FnOnce(WalletCtx)) -> (String, WalletCtx) {
		let mut dom = VirtualDom::new(Probe);
		dom.rebuild_in_place();
		let wallet = WALLET.with(|cell| cell.get()).unwrap();
		dom.in_scope(ScopeId::ROOT, || change(wallet));
		dom.render_immediate(&mut dioxus::core::NoOpMutations);
		let html = dioxus_ssr::render(&dom);
		// Kept, so its signals can still be read.
		std::mem::forget(dom);
		(html, wallet)
	}

	#[test]
	fn the_words_leave_the_page_with_the_users_attention() {
		assert!(page(|_| ()).0.contains("sausage"));
		let away = page(|mut wallet| wallet.focused.set(false)).0;
		assert!(!away.contains("sausage") && away.contains("Click to reveal"));
		let hidden = page(|wallet| wallet.hide_words()).0;
		assert!(!hidden.contains("sausage") && hidden.contains("•••••"));
		let left = page(|wallet| wallet.backup.clone().write().back()).0;
		assert!(!left.contains("sausage") && left.contains("Reveal Secret Recovery Phrase"));
	}

	/// The words were read, but the window was not in front, so nobody saw them.
	#[test]
	fn words_that_nobody_saw_are_no_backup() {
		let unseen = |mut wallet: WalletCtx| {
			wallet.focused.set(false);
			wallet.backup.set(fixtures::phrase_shown());
		};
		let noted = |html: &str| !html.split("<button").any(|part| part.contains("I wrote it down") && part.contains("disabled"));
		assert!(!noted(&page(unseen).0));
		let hidden = page(|wallet| {
			unseen(wallet);
			wallet.hide_words();
		});
		assert!(!noted(&hidden.0));
		assert!(noted(&page(|_| ()).0), "they are on the screen");
		assert!(noted(&page(|wallet| wallet.hide_words()).0), "they were");
	}

	#[test]
	fn leaving_the_page_forgets_them() {
		let (html, wallet) = page(|mut wallet| wallet.in_btc.set(true));
		assert_eq!(html.trim_matches(|c: char| !c.is_alphanumeric()), "");
		assert_eq!(*wallet.backup.peek(), State::default());
	}
}
