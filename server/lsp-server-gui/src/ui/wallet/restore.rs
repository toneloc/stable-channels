//! The page where recovery words are typed in.

use std::rc::Rc;

use dioxus::prelude::*;
use wallet_engine::engine::Phase;
use wallet_engine::restore::Found;

use crate::format::now_secs;
use crate::platform;
use crate::state::AppCtx;
use crate::ui::widgets::{Check, Icon, Modal, SegBtn, Spinner};
use crate::ui::wallet::start::OldApp;
use crate::wallet::restore::{self, OldWallet, RestoreForm, Step};
use crate::wallet::words::{is_invalid, suggestions, Focus};
use crate::wallet::{WalletCtx, WalletState};

const ONE_LSP: &str = "The app can only ask the Stable Channels LSP whether this wallet has an open account. If you used another LSP, first close the account where the wallet still works. The phrase alone may not bring back its money.";

/// The boxes on the page, to move the cursor between them.
type Boxes = CopyValue<Vec<Option<Rc<MountedData>>>>;

fn go_to(boxes: Boxes, from: usize, focus: Focus) {
	let (at, on) = match focus {
		Focus::Stay => return,
		Focus::Box(at) => (at, true),
		Focus::Done => (from, false),
	};
	if let Some(target) = boxes.peek().get(at).cloned().flatten() {
		spawn(async move {
			let _ = target.set_focus(on).await;
		});
	}
}

#[component]
pub fn Restore() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let mut form = wallet.restore;
	let boxes: Boxes = use_hook(|| CopyValue::new(vec![None; 24]));
	use_future(move || async move {
		loop {
			platform::sleep_ms(10_000).await;
			let is_empty = form.peek().as_ref().is_none_or(|form| form.entry.is_empty());
			if let Some(form) = form.write().as_mut().filter(|_| !is_empty) {
				form.expire(now_secs());
			}
		}
	});
	let Some(now) = form() else { return rsx! {} };
	let runs = *wallet.state.read() == WalletState::Open(Phase::Running);
	let old = ctx.parts.read().wallet.then(|| OldWallet::of(&wallet.snapshot.read(), runs));
	let needs_words = old.as_ref().is_some_and(|old| old.needs_words);
	let busy = now.step != Step::Typing;
	let count = now.entry.count();
	let set = move |change: &dyn Fn(&mut RestoreForm)| {
		if let Some(form) = form.write().as_mut() {
			change(form);
		}
	};
	rsx! {
		div { class: "start",
			section { class: "card start-card",
				div { class: "stack tight",
					h1 { "Restore wallet" }
					p { "Enter each word in order, or paste your full recovery phrase into any box." }
				}
				OldApp {}
				if let Some(old) = old {
					div { class: "notice warning",
						Icon { name: "alert", size: 18 }
						div { class: "stack tight",
							strong { "This replaces the wallet on this computer" }
							span { "{old.text}" }
							if old.needs_words {
								Check { label: "I have the recovery phrase of that wallet", checked: now.has_old_words, onchange: {
									let mut set = set;
									move |on| set(&move |form| form.has_old_words = on)
								} }
							}
						}
					}
				}
				div { class: "seg", role: "group", "aria-label": "Number of words",
					for option in [12, 24] {
						SegBtn { key: "{option}", active: count == option, onclick: {
								let mut set = set;
								move |_| set(&move |form| {
									form.entry.set_count(option);
									form.changed(now_secs());
								})
							},
							"{option} words"
						}
					}
				}
				div { class: "word-grid",
					for at in 0..count {
						WordBox { key: "{at}", at, boxes, disabled: busy }
					}
				}
				p { class: "wallet-note left", {ONE_LSP} }
				if let Some(text) = now.error.clone().or(now.hint().map(String::from)) {
					div { class: "field-preview error", role: "alert", "{text}" }
				}
				div { class: "row", style: "justify-content: flex-end;",
					button { class: "btn", onclick: move |_| restore::cancel(ctx, wallet), "Cancel" }
					button { class: "btn primary", disabled: !now.may_restore(needs_words), onclick: move |_| restore::restore(ctx, wallet),
						if busy {
							Spinner {}
							"Restoring..."
						} else {
							"Restore"
						}
					}
				}
			}
			if let Step::Ask(found) = now.step {
				Question { found }
			}
		}
	}
}

#[component]
fn WordBox(at: usize, boxes: Boxes, disabled: bool) -> Element {
	let mut form = use_context::<WalletCtx>().restore;
	let Some(now) = form() else { return rsx! {} };
	let word = now.entry.words[at].clone();
	let has_cursor = now.focused == Some(at);
	let invalid = is_invalid(&word, has_cursor);
	let choices = if has_cursor && suggestions(&word) != [word.as_str()] { suggestions(&word) } else { &[] };
	let mut boxes = boxes;
	let mut choose = move |choice: &'static str| {
		let focus = form.write().as_mut().map(|form| {
			form.changed(now_secs());
			form.entry.choose(choice, at)
		});
		go_to(boxes, at, focus.unwrap_or(Focus::Stay));
	};
	let picked = now.pick;
	let is_empty = word.is_empty();
	let onkeydown = move |event: KeyboardEvent| {
		let count = choices.len();
		let mark = |step: usize| Some(picked.map_or(if step == 1 { 0 } else { count - 1 }, |at| (at + step) % count));
		match event.key() {
			Key::ArrowDown | Key::ArrowUp if count > 0 => {
				event.prevent_default();
				let pick = mark(if event.key() == Key::ArrowDown { 1 } else { count - 1 });
				if let Some(form) = form.write().as_mut() {
					form.pick = pick;
				}
			},
			Key::Tab if picked.is_some() && !event.modifiers().shift() => {
				event.prevent_default();
				choose(choices[picked.unwrap_or(0)]);
			},
			Key::Enter => {
				event.prevent_default();
				match choices.get(picked.unwrap_or(0)) {
					Some(choice) => choose(choice),
					None => go_to(boxes, at, form.peek().as_ref().map_or(Focus::Stay, |form| form.entry.next(at))),
				}
			},
			Key::Backspace if is_empty && at > 0 => {
				event.prevent_default();
				go_to(boxes, at, Focus::Box(at - 1));
			},
			_ => {},
		}
	};
	rsx! {
		div { class: if invalid { "word-box invalid" } else { "word-box" },
			span { class: "word-number", "aria-hidden": "true", "{at + 1}" }
			input {
				r#type: "text",
				"aria-label": "Word {at + 1}",
				"aria-invalid": if invalid { "true" },
				title: if invalid { "not in the word list" },
				autocomplete: "off",
				"autocorrect": "off",
				"autocapitalize": "off",
				spellcheck: "false",
				disabled,
				value: "{word}",
				onmounted: move |e| {
					if let Some(place) = boxes.write().get_mut(at) {
						*place = Some(e.data());
					}
				},
				oninput: move |e| {
					let focus = form.write().as_mut().map(|form| form.type_words(&e.value(), at, now_secs()));
					go_to(boxes, at, focus.unwrap_or(Focus::Stay));
				},
				onfocus: move |_| {
					if let Some(form) = form.write().as_mut() {
						(form.focused, form.pick) = (Some(at), None);
					}
				},
				onblur: move |_| {
					if let Some(form) = form.write().as_mut().filter(|form| form.focused == Some(at)) {
						(form.focused, form.pick) = (None, None);
					}
				},
				onkeydown,
			}
			if !choices.is_empty() {
				div { class: "word-list", role: "listbox",
					for (index, choice) in choices.iter().copied().enumerate() {
						button {
							key: "{choice}",
							r#type: "button",
							tabindex: "-1",
							role: "option",
							"aria-selected": if picked == Some(index) { "true" } else { "false" },
							class: if picked == Some(index) { "on" } else { "" },
							// Before the box loses the cursor, which would close the list.
							onmousedown: move |e| {
								e.prevent_default();
								choose(choice);
							},
							"{choice}"
						}
					}
				}
			}
		}
	}
}

/// Before a restore that can close an account.
#[component]
fn Question(found: Found) -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let mut form = wallet.restore;
	let mut back = move || {
		if let Some(form) = form.write().as_mut() {
			form.changed(now_secs());
		}
	};
	let (title, text, go) = match found {
		Found::AccountOpen => (
			"This wallet still has an open account",
			"Your provider has an open account for these words. The words alone can't bring it back, so restoring closes it, and its bitcoin comes to your on-chain wallet. If this wallet still works on another device, use it there instead.",
			"Restore anyway",
		),
		_ => (
			"Couldn't check for an open account",
			"The server couldn't be reached to check whether this wallet still has an open account. If it does, restoring from the words alone closes it. Continue only if you're sure, or try again with a network connection.",
			"Continue anyway",
		),
	};
	rsx! {
		Modal {
			title,
			onclose: move |_| back(),
			footer: rsx! {
				button { class: "btn", onclick: move |_| back(), "Cancel" }
				button { class: "btn danger", onclick: move |_| restore::restore_anyway(ctx, wallet), "{go}" }
			},
			p { "{text}" }
		}
	}
}
