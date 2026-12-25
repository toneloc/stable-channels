//! The Assistant page: ask about the node in plain words.

use dioxus::prelude::*;

#[cfg(feature = "native")]
use crate::assistant::Keychain;
use crate::assistant::{footnote, CHECK_FIGURES, key_hint, picker_groups, preset, setup, summary, Availability, Block, Chat, EndpointForm, Message, ModelChoice, Models, Outcome, Provider, Setup, Source, PRESETS, SUGGESTIONS};
use crate::state::AppCtx;
use crate::ui::widgets::{CopyBtn, Gate, Icon, IdCopy, SegBtn, TextInput};

/// Asks the question with the chosen model; nothing happens if that model can't run.
fn send(ctx: AppCtx, text: String) {
	let mut chat = ctx.assistant;
	if !chat.peek().model_ready() {
		return;
	}
	let Some((generation, question)) = chat.write().ask(&text) else { return };
	#[cfg(feature = "native")]
	crate::agent::ask(chat, ctx, generation, question);
	#[cfg(not(feature = "native"))]
	{
		let _ = question;
		let foot = footnote(&chat.peek());
		chat.write().end_reply(generation, foot);
	}
}

/// Stops the answer on its way; what arrived so far stays.
fn stop_reply(mut chat: Signal<Chat>) {
	#[cfg(feature = "native")]
	crate::agent::stop();
	chat.write().stop();
}

/// Ends the conversation and any answer on its way.
fn start_over(mut chat: Signal<Chat>) {
	#[cfg(feature = "native")]
	crate::agent::stop();
	chat.write().new_chat();
}

/// The first line of a tool result, short enough for one row.
fn one_line(result: &str) -> String {
	let line = result.lines().next().unwrap_or("");
	match line.char_indices().nth(160) {
		Some((cut, _)) => format!("{}\u{2026}", &line[..cut]),
		None => line.to_string(),
	}
}

/// Enter sends; Shift+Enter is a new line, and Enter that confirms IME input is not a send.
fn sends(key: Key, shift: bool, composing: bool) -> bool {
	key == Key::Enter && !shift && !composing
}

fn step_class(outcome: Outcome) -> &'static str {
	match outcome {
		Outcome::Running => "running",
		Outcome::Ok => "",
		Outcome::Failed => "failed",
	}
}

#[component]
pub fn Assistant() -> Element {
	let ctx = use_context::<AppCtx>();
	let mut chat = ctx.assistant;
	// Checks Claude Code, Codex and Ollama each time the page opens, so setting one up only takes a revisit; tests set them themselves.
	#[cfg(not(test))]
	use_hook(move || {
		#[cfg(not(feature = "native"))]
		if chat.peek().claude != Availability::DesktopOnly {
			chat.write().claude = Availability::DesktopOnly;
		}
		#[cfg(feature = "native")]
		if chat.peek().endpoints.is_empty() {
			let saved = crate::llm::load_endpoints();
			if !saved.is_empty() {
				chat.write().endpoints = saved;
			}
		}
		#[cfg(feature = "native")]
		if chat.peek().picks == Default::default() {
			let kept = crate::models::load_picks();
			chat.write().picks = kept;
		}
		#[cfg(feature = "native")]
		load_keys(chat, SYSTEM_KEYCHAIN);
		#[cfg(feature = "native")]
		crate::setup::check(chat);
	});
	// The message box, so Stop can hand it the keyboard back with the cursor where it was.
	let mut message_box = use_signal(|| None::<std::rc::Rc<MountedData>>);
	if !ctx.is_connected() {
		return rsx! { Gate {} };
	}
	let (start, tail, messages, expanded, thinking, model_id, picker_open, draft, composer, groups, chosen, ready, foot, form, desktop_only, panel, checking, choices, efforts, models_open) = {
		let c = chat.read();
		let chosen = c.selected().map(|m| m.name).unwrap_or_else(|| "Pick a model".to_string());
		let panel = c.panel.as_deref().and_then(|id| setup(&c, id, std::env::consts::OS));
		(c.is_start(), c.tail(), c.messages.clone(), c.expanded.clone(), c.thinking, c.model_id.clone(), c.picker_open, c.draft.clone(), c.composer, picker_groups(&c), chosen, c.model_ready(), footnote(&c), c.form.clone(), c.claude == Availability::DesktopOnly, panel, c.checking, c.model_choices(), c.effort_choices(), c.models_open)
	};
	let can_send = !thinking && !draft.trim().is_empty() && ready;
	let form_open = form.is_some();
	rsx! {
		div { class: if start { "assistant start" } else { "assistant" },
			if start {
				div { class: "assistant-hello",
					h2 { "What do you want to know?" }
					p { "Answers come from the node's live data, and nothing here can change it." }
				}
			} else {
				div { class: "chat-head",
					button { class: "btn ghost sm", onclick: move |_| start_over(chat),
						Icon { name: "plus", size: 14 }
						"New chat"
					}
				}
				div { class: "chat-scroll",
					div { class: "chat-msgs",
						for (i, message) in messages.into_iter().enumerate() {
							match message {
								Message::User(text) => rsx! { div { key: "{i}", class: "chat-user", "{text}" } },
								Message::Assistant(reply) => {
									let open = expanded.contains(&i);
									let line = summary(&reply.steps);
									rsx! {
										div { key: "{i}", class: "chat-reply",
											if !line.is_empty() {
												button {
													class: if open { "chat-steps-toggle open" } else { "chat-steps-toggle" },
													"aria-expanded": "{open}",
													onclick: move |_| {
														let mut c = chat.write();
														if !c.expanded.remove(&i) {
															c.expanded.insert(i);
														}
													},
													Icon { name: "chevron-right", size: 14 }
													"{line}"
												}
												if open {
													div { class: "chat-steps",
														for (j, step) in reply.steps.iter().enumerate() {
															div { key: "{j}", class: step_class(step.outcome),
																span { class: "mono", "{crate::tools::label(&step.tool)}" }
																span { if step.outcome == Outcome::Running { "\u{2026}" } else { "{one_line(&step.result)}" } }
															}
														}
													}
												}
											}
											for (j, block) in reply.blocks.iter().enumerate() {
												match block {
													Block::Text(text) => rsx! { p { key: "{j}", "{text}" } },
													Block::Table { head, rows } => rsx! {
														{
															let numbers = number_columns(rows);
															let align = move |k: usize| numbers.get(k) == Some(&true);
															rsx! {
																div { key: "{j}", class: "chat-table-wrap",
																	table { class: "chat-table",
																		thead {
																			tr {
																				for (k, cell) in head.iter().enumerate() {
																					th { key: "{k}", scope: "col", class: if align(k) { "right" } else { "" }, "{cell}" }
																				}
																			}
																		}
																		tbody {
																			for (r, cells) in rows.iter().enumerate() {
																				tr { key: "{r}",
																					for (k, cell) in cells.iter().enumerate() {
																						if k == 0 {
																							th { key: "{k}", scope: "row", class: cell_class(cell, false), {cell_text(cell)} }
																						} else {
																							td { key: "{k}", class: cell_class(cell, align(k)), {cell_text(cell)} }
																						}
																					}
																				}
																			}
																		}
																	}
																}
															}
														}
													},
												}
											}
										}
									}
								},
							}
						}
						if thinking {
							div { class: "chat-thinking", "Thinking…" }
						}
						// Keyed by the tail, so it is mounted afresh, and scrolled to, each time the conversation grows.
						for tail in [tail] {
							div {
								key: "{tail}",
								class: "chat-end",
								onmounted: move |e| async move {
									let _ = e.scroll_to(ScrollBehavior::Smooth).await;
								},
							}
						}
					}
				}
			}
			div { class: "composer-wrap",
				div {
					class: "composer",
					onkeydown: move |e| {
						if e.key() == Key::Escape && chat.peek().menu_open() {
							chat.write().close_menus();
						}
					},
					// Not bound to `value`: a re-render would write the draft back over keys typed since; a new box replaces it after each question.
					for box_id in [composer] {
						textarea {
							key: "{box_id}",
							"aria-label": "Message",
							rows: "2",
							placeholder: "Ask about channels, payments or revenue",
							// The Mac's grey word guesses hold up typed letters, so a question could go without its last ones.
							"writingsuggestions": "false",
							initial_value: "{draft}",
							onmounted: move |e| {
								message_box.set(Some(e.data()));
								async move {
									if box_id > 0 {
										let _ = e.set_focus(true).await;
									}
								}
							},
							oninput: move |e| chat.write().draft = e.value(),
							onkeydown: move |e| {
								if sends(e.key(), e.modifiers().contains(Modifiers::SHIFT), e.is_composing()) {
									e.prevent_default();
									let text = chat.peek().draft.clone();
									send(ctx, text);
								}
							},
						}
					}
					div { class: "composer-row",
						div { class: "model-wrap",
							button {
								class: "model-btn",
								"aria-haspopup": "listbox",
								"aria-expanded": "{picker_open}",
								disabled: thinking,
								onclick: move |_| {
									let mut c = chat.write();
									c.picker_open = !c.picker_open;
									c.models_open = false;
									c.form = None;
								},
								"{chosen}"
								Icon { name: "chevron-down", size: 14 }
							}
							if picker_open {
								div { class: "picker-backdrop", onclick: move |_| chat.write().close_menus() }
								div {
									class: "picker",
									role: if form_open { "group" } else { "listbox" },
									"aria-label": "Provider",
									tabindex: "-1",
									onmounted: take_keys,
									if let Some(form) = form {
										EndpointFormView { chat, form }
									} else if let Some(setup) = panel {
										SetupPanel { chat, setup, checking }
									} else {
										if !start {
											p { class: "picker-note", "Another provider starts a new chat." }
										}
										for (title, options) in groups.into_iter() {
											div { key: "{title}",
												div { class: "picker-title", "{title}" }
												for option in options.into_iter() {
													div { key: "{option.id}", class: "picker-row",
														button {
															class: "picker-opt",
															role: "option",
															"aria-selected": "{option.id == model_id}",
															disabled: !option.usable && !option.asks_key && !option.help,
															onclick: {
																let id = option.id.clone();
																move |_| pick(chat, &id)
															},
															span { class: "picker-text",
																span { class: "picker-name", "{option.name}" }
																span { class: "picker-sub", "{option.sub}" }
															}
															if option.id == model_id {
																Icon { name: "check", size: 16 }
															}
														}
														if option.usable && option.help {
															button {
																class: "picker-remove picker-info",
																"aria-label": "How {option.name} is connected",
																title: "How it's connected",
																onclick: {
																	let id = option.id.clone();
																	move |_| chat.write().show_setup(&id)
																},
																Icon { name: "info", size: 14 }
															}
														}
														if let Source::Endpoint(saved) = option.source.clone() {
															button {
																class: "picker-remove",
																"aria-label": "Remove {option.name}",
																title: "Remove",
																onclick: move |_| forget_endpoint(chat, &saved),
																Icon { name: "x", size: 14 }
															}
														}
													}
												}
											}
										}
										div { class: "picker-foot",
											button { class: "picker-opt add", disabled: desktop_only, onclick: move |_| chat.write().open_form(), "Add a provider…" }
										}
									}
								}
							}
						}
						if !choices.is_empty() {
							ModelMenu { chat, choices, efforts, open: models_open, disabled: thinking, ollama: model_id == "ollama", start }
						}
						if thinking {
							button { class: "send-btn", "aria-label": "Stop",
								onclick: move |_| {
									stop_reply(chat);
									async move {
										let text_box = message_box.peek().clone();
										if let Some(text_box) = text_box {
											let _ = text_box.set_focus(true).await;
										}
									}
								},
								Icon { name: "stop", size: 14 }
							}
						} else {
							button {
								class: "send-btn",
								"aria-label": "Send",
								disabled: !can_send,
								onclick: move |_| {
									let text = chat.peek().draft.clone();
									send(ctx, text);
								},
								Icon { name: "arrow-up", size: 16 }
							}
						}
					}
				}
				if start {
					div { class: "chips assistant-suggestions",
						for question in SUGGESTIONS {
							button { key: "{question}", class: "chip", onclick: move |_| send(ctx, question.to_string()), "{question}" }
						}
					}
				}
				if let Some(foot) = foot {
					p { class: "chat-foot", "{foot}" }
				}
			}
		}
	}
}

/// The second dropdown: which of the picked provider's models answers, and with how much effort.
#[component]
fn ModelMenu(chat: Signal<Chat>, choices: Vec<ModelChoice>, efforts: Vec<(&'static str, &'static str, bool)>, open: bool, disabled: bool, ollama: bool, start: bool) -> Element {
	let model = choices.iter().find(|m| m.chosen).map_or("Pick a model".to_string(), |m| m.name.clone());
	let chosen = match efforts.iter().find(|(_, _, chosen)| *chosen) {
		Some((_, effort, _)) => format!("{model} \u{b7} {effort}"),
		None => model,
	};
	let (older, current): (Vec<_>, Vec<_>) = choices.into_iter().partition(|m| m.older);
	let groups = [("Models", current), ("Older models", older)].into_iter().filter(|(_, models)| !models.is_empty());
	rsx! {
		div { class: "model-wrap",
			button {
				class: "model-btn",
				"aria-haspopup": "listbox",
				"aria-expanded": "{open}",
				"aria-label": "Model: {chosen}",
				disabled,
				onclick: move |_| {
					let mut c = chat.write();
					c.models_open = !c.models_open;
					c.picker_open = false;
					c.form = None;
					c.panel = None;
				},
				"{chosen}"
				Icon { name: "chevron-down", size: 14 }
			}
			if open {
				div { class: "picker-backdrop", onclick: move |_| chat.write().close_menus() }
				div {
					class: "picker picker-models",
					role: "group",
					"aria-label": "Model and effort",
					tabindex: "-1",
					onmounted: take_keys,
					if !start {
						p { class: "picker-note", if efforts.is_empty() { "Another model starts a new chat." } else { "Another model or effort starts a new chat." } }
					}
					for (title, models) in groups {
						div { key: "{title}", role: "listbox", "aria-label": "{title}",
							div { class: "picker-title", "{title}" }
							for m in models {
								button {
									key: "{m.id}",
									class: "picker-opt",
									role: "option",
									"aria-selected": "{m.chosen}",
									disabled: !m.usable,
									onclick: {
										let id = m.id.clone();
										move |_| pick_model(chat, &id)
									},
									span { class: "picker-text",
										span { class: "picker-name", "{m.name}" }
										if !m.sub.is_empty() {
											span { class: "picker-sub", "{m.sub}" }
										}
									}
									if m.chosen {
										Icon { name: "check", size: 16 }
									}
								}
							}
						}
					}
					if !efforts.is_empty() {
						div { class: "picker-effort",
							div { class: "picker-title", "Effort" }
							div { class: "seg", role: "group", "aria-label": "Effort",
								for (level, name, on) in efforts {
									SegBtn { key: "{name}", active: on, onclick: move |_| pick_effort(chat, level), "{name}" }
								}
							}
						}
					}
					if ollama {
						div { class: "picker-foot",
							button {
								class: "picker-opt add",
								onclick: move |_| {
									let mut c = chat.write();
									c.models_open = false;
									c.picker_open = true;
									c.show_setup("ollama");
								},
								"Get another model\u{2026}"
							}
						}
					}
				}
			}
		}
	}
}

/// Whether a table cell is a channel, payment or peer id, whole or shortened.
fn is_id(cell: &str) -> bool {
	let id: String = cell.chars().filter(|c| !matches!(c, '\u{2026}' | '.')).collect();
	let digits = id.chars().filter(char::is_ascii_digit).count();
	id.chars().all(|c| c.is_ascii_alphanumeric()) && id.len() >= 8 && digits > 0 && (digits < id.len() || id.len() >= 16)
}

/// Whether a table cell is an amount, a count or a percentage; a date or an id isn't.
fn is_number(cell: &str) -> bool {
	let digits = cell.trim_start_matches(['+', '-', '\u{2212}', '~', '\u{2248}', '$', '\u{20bf}']);
	let is_date = digits.len() > 4 && digits.as_bytes()[4] == b'-' && digits.bytes().take(4).all(|b| b.is_ascii_digit());
	digits.starts_with(|c: char| c.is_ascii_digit()) && !is_date && !is_id(cell)
}

/// The columns of an answer's table that hold only numbers and gaps, which line up on the right; the first one names the row.
fn number_columns(rows: &[Vec<String>]) -> Vec<bool> {
	let gap = |cell: &str| cell.is_empty() || matches!(cell, "\u{2014}" | "\u{2013}" | "-");
	let width = rows.iter().map(Vec::len).max().unwrap_or(0);
	let column = |k: usize| rows.iter().filter_map(move |r| r.get(k)).map(String::as_str);
	(0..width).map(|k| k > 0 && column(k).any(is_number) && column(k).all(|c| gap(c) || is_number(c))).collect()
}

fn cell_class(cell: &str, right: bool) -> &'static str {
	match (is_id(cell), right) {
		(true, _) => "mono",
		(_, true) => "right num",
		_ => "",
	}
}

/// A cell's text; a whole id is shortened, with a copy button.
fn cell_text(cell: &str) -> Element {
	if is_id(cell) && cell.len() > 20 {
		return rsx! { IdCopy { value: cell.to_string(), head: 6, tail: 6 } };
	}
	rsx! { "{cell}" }
}

/// Gives an opened dropdown the keyboard, so Escape reaches it: a clicked button doesn't get it on a Mac.
async fn take_keys(e: MountedEvent) {
	let _ = e.set_focus(true).await;
}

/// Checks Claude Code, Codex and Ollama again.
fn check_again(chat: Signal<Chat>) {
	#[cfg(feature = "native")]
	crate::setup::check(chat);
	#[cfg(not(feature = "native"))]
	let _ = chat;
}

/// A row's setup panel, in the model list's place: what it needs, how it stands, and the steps.
#[component]
fn SetupPanel(chat: Signal<Chat>, setup: Setup, checking: bool) -> Element {
	let (pull, pulls) = {
		let c = chat.read();
		(c.pulling().unwrap_or_default(), c.pulls())
	};
	rsx! {
		div { class: "picker-form picker-setup",
			div { class: "picker-title", "{setup.title}" }
			p { class: "setup-status", "{setup.status}" }
			if let Some(needs) = setup.needs {
				p { class: "setup-needs", "{needs}" }
			}
			if let Some(problem) = setup.problem {
				p { class: "setup-problem", role: "alert", "{problem}" }
			}
			if let Some(run_in) = setup.run_in {
				p { class: "setup-needs", "{run_in}" }
			}
			if !setup.steps.is_empty() {
				ol { class: "setup-steps",
					for (i, step) in setup.steps.into_iter().enumerate() {
						li { key: "{i}", class: "setup-step",
							if !step.label.is_empty() {
								span { class: "setup-label", "{step.label}" }
							}
							if let Some((text, action)) = step.action {
								button { class: "setup-link", r#type: "button", onclick: move |_| run_action(chat, action), "{text}" }
							}
							if step.pull {
								select { class: "select sm setup-pull", "aria-label": "Ollama model", value: "{pull}", onchange: move |e| chat.write().choose_pull(&e.value()),
									for p in pulls.iter() {
										option { key: "{p.tag}", value: "{p.tag}", selected: p.tag == pull, "{p.label}" }
									}
								}
							}
							if let Some(command) = step.command {
								div { class: "setup-command",
									code { class: "mono", "{command}" }
									CopyBtn { value: command.clone() }
								}
							}
							if let Some((text, href)) = step.link {
								a { class: "picker-link", href: "{href}", target: "_blank", rel: "noopener noreferrer", "{text}" }
							}
						}
					}
				}
			}
			if let Some(note) = setup.note {
				p { class: "setup-needs", "{note}" }
			}
			div { class: "picker-form-actions",
				button { class: "btn sm ghost", onclick: move |_| chat.write().close_panel(), "Back" }
				if setup.recheck {
					button { class: "btn sm primary", disabled: checking, onclick: move |_| check_again(chat), if checking { "Checking\u{2026}" } else { "Check again" } }
				}
			}
		}
	}
}

/// Does what a setup panel's button says; the web build has no panels.
fn run_action(chat: Signal<Chat>, action: crate::assistant::SetupAction) {
	#[cfg(feature = "native")]
	match action {
		crate::assistant::SetupAction::SignIn => crate::codex::sign_in(chat),
		crate::assistant::SetupAction::CancelSignIn => crate::codex::cancel_sign_in(chat),
		crate::assistant::SetupAction::SignOut => crate::codex::sign_out(chat),
	}
	#[cfg(not(feature = "native"))]
	let _ = (chat, action);
}

/// Changes the open endpoint form.
fn edit_form(mut chat: Signal<Chat>, change: impl FnOnce(&mut EndpointForm)) {
	if let Some(form) = chat.write().form.as_mut() {
		change(form);
	}
}

/// Changes the chat; one that starts a new conversation ends the old one's session at once.
fn change<T>(mut chat: Signal<Chat>, f: impl FnOnce(&mut Chat) -> T) -> T {
	let before = chat.peek().generation;
	let out = f(&mut chat.write());
	if chat.peek().generation != before {
		#[cfg(feature = "native")]
		crate::agent::stop();
	}
	out
}

fn pick(chat: Signal<Chat>, id: &str) {
	change(chat, |c| c.select(id));
}

/// Chooses the picked provider's model and keeps it for the next run.
fn pick_model(chat: Signal<Chat>, id: &str) {
	if change(chat, |c| c.choose_model(id)) {
		keep_picks(chat);
	}
}

/// Chooses the picked provider's effort level and keeps it for the next run.
fn pick_effort(chat: Signal<Chat>, level: &str) {
	if change(chat, |c| c.choose_effort(level)) {
		keep_picks(chat);
	}
}

fn keep_picks(chat: Signal<Chat>) {
	#[cfg(all(feature = "native", not(test)))]
	crate::models::save_picks(&chat.peek().picks);
	#[cfg(not(all(feature = "native", not(test))))]
	let _ = chat;
}

/// Where keys live between runs, and whether it's there; tests use their own.
#[cfg(feature = "native")]
#[derive(Clone, Copy)]
struct Keyring {
	store: &'static dyn crate::assistant::KeyStore,
	available: fn() -> bool,
}

#[cfg(feature = "native")]
const SYSTEM_KEYCHAIN: Keyring = Keyring { store: &crate::keychain::OsKeychain, available: crate::keychain::available };

/// Reads saved endpoints' keys from the system keychain, off the UI thread; with no keychain, or after it failed once, they're asked for as before.
#[cfg(feature = "native")]
#[cfg_attr(test, allow(dead_code))]
fn load_keys(mut chat: Signal<Chat>, keyring: Keyring) {
	let (endpoints, held, keychain) = {
		let c = chat.peek();
		(c.endpoints.clone(), c.keys.clone(), c.keychain)
	};
	if keychain == Keychain::Missing {
		return;
	}
	// Not scope-bound, like every keychain and model-list task here: the page or form may close first.
	dioxus::core::spawn_forever(async move {
		let loaded = tokio::task::spawn_blocking(move || match (keyring.available)() {
			true => crate::assistant::stored_keys(keyring.store, &endpoints, &held),
			false => (Vec::new(), Keychain::Missing),
		})
		.await;
		let Ok((found, keychain)) = loaded else { return };
		let mut c = chat.write();
		for (id, key) in found {
			// One removed meanwhile, or whose key was typed meanwhile, keeps what the page has now.
			if c.endpoints.iter().any(|e| e.id == id) && c.key(&id).is_none() {
				c.put_key(&id, key);
			}
		}
		c.keychain = keychain;
	});
}

/// Puts an endpoint's key in the keychain, off the UI thread; a failure means keys last until the app closes.
#[cfg(feature = "native")]
fn store_key(mut chat: Signal<Chat>, id: String, keyring: Keyring) {
	let (sealed, keychain) = {
		let c = chat.peek();
		(c.endpoints.iter().find(|e| e.id == id).zip(c.key(&id)).map(|(e, key)| crate::assistant::sealed_key(e, &key)), c.keychain)
	};
	let Some(sealed) = sealed else { return };
	if keychain == Keychain::Missing {
		return;
	}
	dioxus::core::spawn_forever(async move {
		let set_id = id.clone();
		let stored = tokio::task::spawn_blocking(move || (keyring.available)() && keyring.store.set(&set_id, &sealed).is_ok()).await.unwrap_or(false);
		if !stored {
			chat.write().keychain = Keychain::Missing;
			return;
		}
		if chat.peek().keychain == Keychain::Unknown {
			chat.write().keychain = Keychain::Works;
		}
		// Removed while its key was being stored: the removal's delete may have run first.
		if !chat.peek().endpoints.iter().any(|e| e.id == id) {
			forget_key(id, keyring);
		}
	});
}

/// Deletes an endpoint's key from the keychain, off the UI thread.
#[cfg(feature = "native")]
fn forget_key(id: String, keyring: Keyring) {
	dioxus::core::spawn_forever(async move {
		let _ = tokio::task::spawn_blocking(move || keyring.store.delete(&id)).await;
	});
}

/// Asks the provider for its models with the typed key; a list that arrives after the key changed is dropped.
fn load_models(chat: Signal<Chat>) {
	let mut chat = chat;
	let Some((provider, base_url, key)) = chat.write().start_model_list() else { return };
	#[cfg(feature = "native")]
	dioxus::core::spawn_forever(async move {
		let result = crate::llm::list_models(provider, &base_url, &key).await;
		chat.write().apply_models(provider, &key, result);
	});
	#[cfg(not(feature = "native"))]
	let _ = (provider, base_url, key);
}

/// Saves the endpoint form; a file that can't be written leaves the endpoint working until the app closes.
fn save_form(chat: Signal<Chat>) {
	#[cfg(feature = "native")]
	save_with(chat, SYSTEM_KEYCHAIN);
	#[cfg(not(feature = "native"))]
	let _ = chat;
}

#[cfg(feature = "native")]
fn save_with(chat: Signal<Chat>, keyring: Keyring) {
	if let Some(done) = change(chat, |c| c.submit_form(crate::llm::check_base_url)) {
		if let Some(endpoints) = done.endpoints {
			let _ = crate::llm::save_endpoints(&endpoints);
		}
		if let Some(id) = done.key_for {
			store_key(chat, id, keyring);
		}
	}
}

/// Forgets a saved endpoint and its key; one that is answering is stopped first.
fn forget_endpoint(mut chat: Signal<Chat>, id: &str) {
	#[cfg(feature = "native")]
	if chat.peek().model_id == format!("endpoint:{id}") {
		crate::agent::stop();
	}
	let endpoints = chat.write().remove_endpoint(id);
	#[cfg(feature = "native")]
	{
		let _ = crate::llm::save_endpoints(&endpoints);
		forget_key(id.to_string(), SYSTEM_KEYCHAIN);
	}
	#[cfg(not(feature = "native"))]
	let _ = endpoints;
}

/// Adds a provider, or asks for a saved endpoint's API key, in the model list's place.
#[component]
fn EndpointFormView(chat: Signal<Chat>, form: EndpointForm) -> Element {
	let editing = form.editing.is_some();
	let hint = key_hint(chat.read().keychain);
	if !editing && form.provider.is_none() {
		return rsx! {
			div { class: "picker-form",
				div { class: "picker-title", "Add a provider" }
				div { class: "picker-providers",
					for p in PRESETS.iter() {
						button { key: "{p.name}", class: "picker-opt", onclick: move |_| chat.write().choose_provider(p.provider), "{p.name}" }
					}
					button { class: "picker-opt", onclick: move |_| chat.write().choose_provider(Provider::Other), "Other (any OpenAI-compatible address)" }
				}
				div { class: "picker-form-actions",
					button { class: "btn sm ghost", onclick: move |_| chat.write().cancel_form(), "Cancel" }
				}
			}
		};
	}
	let preset = if editing { None } else { form.provider.and_then(preset) };
	let title = match (editing, preset) {
		(true, _) => format!("Add the API key for {}", form.name),
		(false, Some(p)) => p.name.to_string(),
		(false, None) => "Add a provider".to_string(),
	};
	let chosen = form.model.clone();
	rsx! {
		div { class: "picker-form",
			div { class: "picker-title", "{title}" }
			if let Some(p) = preset {
				a { class: "picker-link", href: "{p.key_page}", target: "_blank", rel: "noopener noreferrer", "Get a key ↗" }
			}
			if !editing && preset.is_none() {
				label { class: "field",
					span { class: "field-label", "Name" }
					TextInput { value: form.name.clone(), small: true, placeholder: "OpenAI", oninput: move |v| edit_form(chat, |f| f.name = v) }
				}
				label { class: "field",
					span { class: "field-label", "Address" }
					TextInput { value: form.base_url.clone(), small: true, mono: true, placeholder: "https://api.openai.com/v1", oninput: move |v| edit_form(chat, |f| f.base_url = v) }
				}
				label { class: "field",
					span { class: "field-label", "Model" }
					TextInput { value: form.model.clone(), small: true, mono: true, placeholder: "gpt-4o-mini", oninput: move |v| edit_form(chat, |f| f.model = v) }
				}
			}
			label { class: "field",
				span { class: "field-label", "API key" }
				TextInput { value: form.key.0.clone(), small: true, password: true, placeholder: if editing || preset.is_some() { "" } else { "Only if the server needs one" }, oninput: move |v| chat.write().set_form_key(v) }
				span { class: "field-hint", "{hint}" }
			}
			if preset.is_some() {
				match form.models.clone() {
					Models::Loaded(ids) => rsx! {
						label { class: "field",
							span { class: "field-label", "Model" }
							select { class: "select sm mono", value: "{chosen}", onchange: move |e| edit_form(chat, |f| f.model = e.value()),
								for id in ids {
									option { key: "{id}", value: "{id}", selected: id == chosen, "{id}" }
								}
							}
						}
					},
					Models::Failed => rsx! {
						label { class: "field",
							span { class: "field-label", "Model" }
							TextInput { value: form.model.clone(), small: true, mono: true, placeholder: "The model's id", oninput: move |v| edit_form(chat, |f| f.model = v) }
						}
					},
					Models::NotLoaded | Models::Loading => rsx! {},
				}
			}
			if let Some(error) = form.error.clone() {
				p { class: "field-preview error", "{error}" }
			}
			p { class: "setup-needs", "{CHECK_FIGURES}" }
			div { class: "picker-form-actions",
				if !editing {
					button { class: "btn sm ghost", onclick: move |_| chat.write().back_to_providers(), "Back" }
				}
				button { class: "btn sm ghost", onclick: move |_| chat.write().cancel_form(), "Cancel" }
				match (preset.is_some(), &form.models) {
					(true, Models::NotLoaded) => rsx! { button { class: "btn sm primary", onclick: move |_| load_models(chat), "Continue" } },
					(true, Models::Loading) => rsx! { button { class: "btn sm primary", disabled: true, "Loading…" } },
					_ => rsx! { button { class: "btn sm primary", onclick: move |_| save_form(chat), "Save" } },
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::assistant::{Availability, Chat, Method, Plan, SUGGESTIONS};
	use crate::models::PULLS;

	const SIGNED_IN: Availability = Availability::SignedIn { method: Method::ClaudeAccount, plan: Some(Plan::Max) };
	use crate::state::{ActiveTab, Connection, Forms, Nav, Prefs};

	#[component]
	fn Harness(chat: Chat) -> Element {
		let ctx = use_context_provider(|| {
			AppCtx::new(Connection::signed_in("ops", &["node:read"]), Forms::default(), Nav { active_tab: ActiveTab::Assistant, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			let mut assistant = ctx.assistant;
			assistant.set(chat.clone());
		});
		rsx! { Assistant {} }
	}

	/// A finished answer about stable channels, built the way a live one arrives.
	fn answer_below_par(chat: &mut Chat, generation: u64) {
		chat.add_step(generation, "toolu_01", "mcp__sc__stable_channels");
		chat.finish_step(generation, "toolu_01", "4 stable channels", false);
		chat.add_step(generation, "toolu_02", "mcp__sc__price");
		chat.finish_step(generation, "toolu_02", "$97,412 at 14:02", false);
		chat.add_text(generation, "Two of the four are below par:\n\n| Customer | Below by |\n|---|---|\n| 03b2…6aa1 | $1.29 |");
		chat.end_reply(generation, None);
	}

	fn render_with(chat: Chat) -> String {
		let mut dom = VirtualDom::new_with_props(Harness, HarnessProps { chat });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	/// The opening tag of the button that carries `marker`.
	fn button_with<'a>(html: &'a str, marker: &str) -> &'a str {
		let at = html.find(marker).unwrap();
		let start = html[..at].rfind("<button").unwrap();
		&html[start..=at + html[at..].find('>').unwrap()]
	}

	thread_local! {
		static CTX: std::cell::Cell<Option<AppCtx>> = const { std::cell::Cell::new(None) };
	}

	#[component]
	fn SessionHarness() -> Element {
		let ctx = use_context_provider(|| AppCtx::new(Connection::signed_in("ops", &["node:read"]), Forms::default(), Nav::default(), Prefs::default(), false));
		CTX.with(|c| c.set(Some(ctx)));
		rsx! {}
	}

	#[test]
	fn the_conversation_does_not_outlive_its_session() {
		let mut dom = VirtualDom::new(SessionHarness);
		dom.rebuild_in_place();
		let ctx = CTX.with(|c| c.get()).unwrap();
		dom.in_scope(ScopeId::ROOT, || {
			let mut chat = ctx.assistant;
			let (generation, _) = chat.write().ask("What did token A ask?").unwrap();
			chat.write().draft = "half typed".into();
			chat.write().picker_open = true;
			crate::actions::disconnect(ctx);
			answer_below_par(&mut chat.write(), generation);
			let c = chat.peek();
			assert!(c.is_start() && !c.thinking && c.draft.is_empty() && !c.picker_open, "the next token must not see this chat");
		});
	}

	#[test]
	fn enter_sends_but_shift_enter_and_ime_input_do_not() {
		assert!(sends(Key::Enter, false, false));
		assert!(!sends(Key::Enter, true, false));
		assert!(!sends(Key::Enter, false, true));
		assert!(!sends(Key::Character("a".into()), false, false));
	}

	#[test]
	fn a_new_chat_shows_the_greeting_and_suggestions() {
		let html = render_with(Chat::default());
		assert!(html.contains("What do you want to know?"));
		for s in SUGGESTIONS {
			assert!(html.contains(s), "{s}");
		}
		assert!(html.contains("installed on this computer."));
		assert!(!html.contains("chat-user"));
	}

	#[test]
	fn a_conversation_folds_its_tool_calls_until_opened() {
		let mut chat = Chat::default();
		let (g, _) = chat.ask("Which stable channels are below par?").unwrap();
		answer_below_par(&mut chat, g);
		let closed = render_with(chat.clone());
		assert!(closed.contains("Looked at stable channels and price") && closed.contains("03b2…6aa1"));
		assert!(!closed.contains("4 stable channels"));
		chat.expanded.insert(1);
		assert!(render_with(chat).contains("4 stable channels"));
	}

	#[test]
	fn the_picker_greys_out_samples_and_shows_claude_status() {
		let mut chat = Chat::default();
		chat.picker_open = true;
		let mut chat_for_web = chat.clone();
		let greyed = |html: &str| html.split("<button").filter(|b| b.contains("picker-opt") && b[..b.find('>').unwrap()].contains("disabled")).count();
		let html = render_with(chat.clone());
		for t in ["On this computer", "CLI agents", "Add a provider…", "Not installed", "Looking for Ollama…"] {
			assert!(html.contains(t), "{t}");
		}
		for sample in ["qwen3:8b", "llama3.1:8b", "OpenRouter"] {
			assert!(!html.contains(sample), "{sample} is only a sample");
		}
		assert_eq!(html.matches("aria-selected=\"true\"").count(), 1);
		assert_eq!(greyed(&html), 1, "only the Ollama row, still looking, has nothing to open; Claude Code and Codex open their setup");
		chat.claude = SIGNED_IN;
		chat.ollama = crate::assistant::Ollama::Models(vec![("llama3.2:latest".into(), true), ("gemma3:1b".into(), false)]);
		let html = render_with(chat);
		assert_eq!(greyed(&html), 0, "Claude Code and Ollama can run; Codex opens its setup");
		assert!(html.contains("Claude account · Max plan") && html.contains("2 models"));
		chat_desktop_only(&mut chat_for_web);
		let html = render_with(chat_for_web);
		assert!(html.contains("Desktop app only"));
		assert_eq!(greyed(&html), 4, "Ollama, Claude Code, Codex and Add a provider");
	}

	fn with_claude_models() -> Chat {
		let m = |id: &str, name: &str, default: bool, older: bool| crate::models::CliModel { id: id.into(), name: name.into(), about: "About it.".into(), default, older, efforts: if older { vec![] } else { vec!["low", "medium", "xhigh"] } };
		Chat { claude: SIGNED_IN, claude_models: vec![m("opus", "Opus 5.6", true, false), m("haiku", "Haiku 5.5", false, false), m("claude-opus-5-5", "Opus 5.5", false, true)], ..Chat::default() }
	}

	#[test]
	fn the_model_dropdown_sits_beside_the_providers() {
		let html = render_with(Chat { claude: SIGNED_IN, ..Chat::default() });
		assert!(!html.contains("aria-label=\"Model: "), "no dropdown before Claude Code has listed its models");
		let mut chat = with_claude_models();
		let html = render_with(chat.clone());
		assert!(html.contains("aria-label=\"Model: Opus 5.6 \u{b7} Medium\"") && !html.contains("Haiku 5.5"), "closed, it names what answers");
		chat.models_open = true;
		assert!(chat.choose_model("haiku"));
		chat.models_open = true;
		let html = render_with(chat);
		for t in ["aria-label=\"Model: Haiku 5.5 \u{b7} Medium\"", "About it.", "Older models", "Opus 5.5"] {
			assert!(html.contains(t), "{t}: {html}");
		}
		assert_eq!(html.matches("aria-selected=\"true\"").count(), 1);
		assert!(!html.contains("Get another model") && !html.contains("Default"), "that is Ollama's, and nothing is called Default");
	}

	#[test]
	fn the_dropdowns_say_a_change_starts_a_new_chat_only_when_there_is_one() {
		let mut chat = with_claude_models();
		for (provider, models, says) in [(true, false, "Another provider starts a new chat."), (false, true, "Another model or effort starts a new chat.")] {
			chat.new_chat();
			(chat.picker_open, chat.models_open) = (provider, models);
			assert!(!render_with(chat.clone()).contains("starts a new chat"), "nothing to lose on the start page");
			let (generation, _) = chat.ask("hi").unwrap();
			chat.end_reply(generation, None);
			(chat.picker_open, chat.models_open) = (provider, models);
			let html = render_with(chat.clone());
			assert!(html.contains(says), "{says}: {html}");
		}
	}

	#[test]
	fn an_ollama_model_starts_a_new_chat_without_an_effort_to_mention() {
		let mut chat = Chat { ollama: crate::assistant::Ollama::Models(vec![("qwen3.5:9b".into(), true)]), ..Chat::default() };
		chat.select("ollama");
		let (generation, _) = chat.ask("hi").unwrap();
		chat.end_reply(generation, None);
		chat.models_open = true;
		assert!(render_with(chat).contains("Another model starts a new chat."));
	}

	#[test]
	fn the_model_dropdown_holds_the_effort_levels() {
		let mut chat = with_claude_models();
		chat.models_open = true;
		let html = render_with(chat.clone());
		assert!(html.contains("aria-label=\"Effort\"") && html.contains("X-high") && !html.contains(">High<") && !html.contains(">Default<"), "{html}");
		assert_eq!(html.matches("aria-pressed=\"true\"").count(), 1, "one level is in use");
		assert!(chat.choose_effort("xhigh"));
		assert!(render_with(chat.clone()).contains("aria-label=\"Model: Opus 5.6 \u{b7} X-high\""), "the button names it too");
		assert!(chat.choose_model("claude-opus-5-5"));
		chat.models_open = true;
		assert!(!render_with(chat).contains("aria-label=\"Effort\""), "a model that takes none shows none");
	}

	#[test]
	fn ollamas_dropdown_offers_another_model_and_greys_out_the_ones_without_tools() {
		let mut chat = Chat { ollama: crate::assistant::Ollama::Models(vec![("gemma3:1b".into(), false), ("qwen3.5:9b".into(), true)]), ..Chat::default() };
		chat.select("ollama");
		chat.models_open = true;
		let html = render_with(chat);
		assert!(html.contains("aria-label=\"Model: qwen3.5:9b\"") && html.contains("Get another model"));
		assert!(button_with(&html, "gemma3:1b").contains("disabled"));
	}

	#[test]
	fn the_ollama_panel_has_a_dropdown_of_models_to_get() {
		let mut chat = Chat { claude: SIGNED_IN, ollama: crate::assistant::Ollama::Models(vec![]), picker_open: true, ..Chat::default() };
		chat.show_setup("ollama");
		chat.choose_pull("ministral-3:14b");
		let html = render_with(chat);
		for p in &PULLS {
			assert!(html.contains(p.label), "{}", p.label);
		}
		assert!(html.contains("ollama pull ministral-3:14b"), "{html}");
		let mut chat = Chat { claude: SIGNED_IN, ollama: crate::assistant::Ollama::Models(vec![("qwen3.5:4b".into(), true)]), picker_open: true, ..Chat::default() };
		chat.show_setup("ollama");
		let html = render_with(chat);
		assert!(!html.contains("value=\"qwen3.5:4b\"") && html.contains("value=\"gemma4:12b\""), "one that's here isn't offered: {html}");
	}

	#[test]
	fn only_ids_in_a_table_get_the_code_font() {
		for id in ["0c63838f1b", "0c63838f\u{2026}", "03b2\u{2026}6aa1", "0c63838f...", "03b26a..5dddcd", "bcrt1qxy2k"] {
			assert!(is_id(id), "{id}");
		}
		for words in ["Trade fees", "Stability", "$4.50", "12", "2026-12-23", "Dec 21", "50,844 sats", "GPT-6", "accede", "", "\u{2014}"] {
			assert!(!is_id(words), "{words}");
		}
		let mut chat = Chat { claude: SIGNED_IN, ..Chat::default() };
		let (generation, _) = chat.ask("hi").unwrap();
		chat.add_text(generation, "| Kind | Sats |\n|---|---|\n| Trade fees | 92 |\n| 0c63838f1b | 5 |");
		chat.end_reply(generation, None);
		let html = render_with(chat);
		assert!(html.contains("scope=\"row\" class=\"mono\">0c63838f1b") && !html.contains("class=\"mono\">Trade fees"), "{html}");
	}

	/// The page with one answer in it.
	fn answered(text: &str) -> String {
		let mut chat = Chat { claude: SIGNED_IN, ..Chat::default() };
		let (generation, _) = chat.ask("hi").unwrap();
		chat.add_text(generation, text);
		chat.end_reply(generation, None);
		render_with(chat)
	}

	#[test]
	fn a_long_id_in_a_table_is_shortened_with_a_copy_button() {
		let id = "0c63838fd559d7531665d62040287cb645315e4a1c5697a1355483fdecc0c9f2";
		let html = answered(&format!("| State | Channel | Short |\n|---|---|---|\n| Active | {id} | 0c63838f\u{2026} |"));
		assert!(html.contains(">0c6383..c0c9f2<") && !html.contains(&format!(">{id}<")), "{html}");
		assert_eq!(html.matches("aria-label=\"Copy\"").count(), 1, "one that came shortened has nothing to copy: {html}");
	}

	#[test]
	fn number_columns_line_up_right_and_words_left() {
		let html = answered("| Channel | State | Can send | Drift |\n|---|---|---|---|\n| 0c63838f\u{2026} | Active | 372,927 | +$0.38 (8.50%) |\n| Total | | 561,479 | \u{2014} |");
		for t in ["class=\"\">Active<", "class=\"\">State<", "class=\"right\">Can send<", "class=\"right num\">372,927<", "class=\"right num\">+$0.38 (8.50%)<", "class=\"right num\">\u{2014}<"] {
			assert!(html.contains(t), "{t}: {html}");
		}
	}

	#[test]
	fn the_messages_scroll_above_the_message_box() {
		let html = answered("Fine.");
		let (scroll, end, form) = (html.find("chat-scroll").unwrap(), html.find("chat-end").unwrap(), html.find("composer-wrap").unwrap());
		assert!(html.find("New chat").unwrap() < scroll, "New chat stays in reach in a long conversation: {html}");
		assert!(scroll < end && end < form, "{html}");
		assert!(!render_with(Chat::default()).contains("chat-scroll"), "the start page has no messages");
	}

	/// The Mac's grey word guesses hold up typed letters, so a question could be sent without its last ones.
	#[test]
	fn the_message_box_shows_no_word_guesses() {
		assert!(answered("Fine.").contains(r#"writingsuggestions="false""#));
	}

	#[test]
	fn an_open_picker_can_be_dismissed_by_clicking_away() {
		let mut chat = Chat::default();
		assert!(!render_with(chat.clone()).contains("picker-backdrop"));
		chat.picker_open = true;
		assert!(render_with(chat).contains("picker-backdrop"));
	}

	#[test]
	fn nothing_is_written_under_the_message_box_when_the_model_can_answer() {
		let html = render_with(Chat { claude: SIGNED_IN, ..Chat::default() });
		assert!(!html.contains("chat-foot") && !html.contains("Answers can be wrong"), "{html}");
	}

	#[test]
	fn adding_a_provider_says_answers_can_be_wrong() {
		let html = render_with(Chat { claude: SIGNED_IN, picker_open: true, form: Some(EndpointForm { provider: Some(Provider::Other), ..EndpointForm::default() }), ..Chat::default() });
		assert!(html.contains("Answers can be wrong"), "{html}");
	}

	/// Keys a test keychain was given, by endpoint id.
	static STORED: std::sync::Mutex<Vec<(String, String)>> = std::sync::Mutex::new(Vec::new());

	struct TestKeychain;

	impl crate::assistant::KeyStore for TestKeychain {
		fn get(&self, _: &str) -> Result<Option<String>, ()> {
			Ok(None)
		}

		fn set(&self, id: &str, key: &str) -> Result<(), ()> {
			STORED.lock().unwrap().push((id.to_string(), key.to_string()));
			Ok(())
		}

		fn delete(&self, _: &str) -> Result<(), ()> {
			Ok(())
		}
	}

	fn always() -> bool {
		true
	}

	#[tokio::test]
	async fn a_saved_key_reaches_the_keychain_after_its_form_closes() {
		use crate::assistant::{sealed_key, Endpoint, Provider};
		fn endpoint() -> Endpoint {
			Endpoint { id: "1".into(), name: "OpenAI".into(), base_url: "https://api.openai.com/v1".into(), model: "gpt-5-mini".into(), needs_key: true, provider: Provider::OpenAi }
		}
		#[component]
		fn Page() -> Element {
			let chat = use_signal(|| {
				let mut chat = Chat { claude: SIGNED_IN, picker_open: true, endpoints: vec![endpoint()], ..Chat::default() };
				chat.select("endpoint:1");
				chat.set_form_key("sk-again".into());
				chat
			});
			let open = chat.read().form.is_some();
			rsx! {
				if open {
					Form { chat }
				}
			}
		}
		// Saves from its own scope, as the Save button does; saving closes it.
		#[component]
		fn Form(chat: Signal<Chat>) -> Element {
			use_hook(move || spawn(async move { save_with(chat, Keyring { store: &TestKeychain, available: always }) }));
			rsx! {}
		}
		let mut dom = VirtualDom::new(Page);
		dom.rebuild_in_place();
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
		while STORED.lock().unwrap().is_empty() && tokio::time::Instant::now() < deadline {
			let _ = tokio::time::timeout(std::time::Duration::from_millis(50), dom.wait_for_work()).await;
			dom.render_immediate(&mut dioxus::core::NoOpMutations);
		}
		assert_eq!(*STORED.lock().unwrap(), [("1".to_string(), sealed_key(&endpoint(), "sk-again"))]);
	}

	#[test]
	fn the_key_hint_follows_the_keychain() {
		use crate::assistant::Keychain;
		let mut chat = Chat { claude: SIGNED_IN, picker_open: true, ..Chat::default() };
		chat.open_form();
		chat.choose_provider(crate::assistant::Provider::Anthropic);
		chat.keychain = Keychain::Works;
		let html = render_with(chat.clone());
		assert!(html.contains("Kept in your system") && html.contains("keychain."), "{html}");
		assert!(!html.contains("never saved") && !html.contains("No keychain found"));
		chat.keychain = Keychain::Missing;
		let html = render_with(chat);
		assert!(html.contains("No keychain found: kept until the app closes.") && !html.contains("Kept in your system"), "{html}");
	}

	#[test]
	fn add_a_provider_lists_the_presets_and_other() {
		let mut chat = Chat { claude: SIGNED_IN, picker_open: true, ..Chat::default() };
		assert!(!button_with(&render_with(chat.clone()), "Add a provider…").contains("disabled"));
		chat.open_form();
		let html = render_with(chat);
		for t in ["Add a provider", "Anthropic", "OpenAI", "Google Gemini", "OpenRouter", "Other (any OpenAI-compatible address)", "Cancel"] {
			assert!(html.contains(t), "{t}: {html}");
		}
		assert!(!html.contains("type=\"password\"") && !html.contains("Add a provider…"), "no key until a provider is chosen; the form takes the list's place");
	}

	/// The open form, changed by `change`, as the page shows it.
	#[test]
	fn a_row_that_cant_answer_opens_its_panel() {
		let mut chat = Chat { claude: SIGNED_IN, picker_open: true, ..Chat::default() };
		let list = render_with(chat.clone());
		assert!(!button_with(&list, ">Codex<").contains("disabled"), "Codex opens its setup");
		chat.select("codex");
		let html = render_with(chat);
		for t in [">Codex<", "Needs a ChatGPT account. The Free plan works, with limits.", "Codex isn&#39;t installed.", "npm install -g @openai/codex", "aria-label=\"Copy\"", "Check again", "Back"] {
			assert!(html.contains(t), "{t}: {html}");
		}
		assert!(!html.contains("Add a provider…"), "the panel takes the list's place");
	}

	#[test]
	fn a_signed_in_claude_row_has_an_info_button() {
		let mut chat = Chat { claude: SIGNED_IN, picker_open: true, ..Chat::default() };
		let html = render_with(chat.clone());
		assert!(html.contains("aria-label=\"How Claude Code is connected\""), "{html}");
		assert!(!html.contains("aria-label=\"How Codex is connected\""), "only rows that can answer have one");
		chat.show_setup(crate::assistant::CLAUDE);
		let html = render_with(chat);
		assert!(html.contains("signed in with your Claude account (Max plan)") && html.contains("claude auth logout"), "{html}");
	}

	#[test]
	fn check_again_waits_while_checking() {
		let mut chat = Chat { claude: SIGNED_IN, picker_open: true, ..Chat::default() };
		chat.select("codex");
		assert!(!button_with(&render_with(chat.clone()), "Check again").contains("disabled"));
		chat.checking = true;
		let busy = render_with(chat);
		assert!(button_with(&busy, "Checking…").contains("disabled") && !busy.contains("Check again"));
	}

	fn codex_panel(codex: crate::assistant::Codex, note: Option<&str>) -> String {
		let mut chat = Chat { claude: SIGNED_IN, codex, codex_note: note.map(str::to_string), picker_open: true, ..Chat::default() };
		chat.show_setup(crate::assistant::CODEX);
		assert_eq!(chat.panel.as_deref(), Some(crate::assistant::CODEX));
		render_with(chat)
	}

	#[test]
	fn a_signed_out_codex_panel_has_a_sign_in_button() {
		let html = codex_panel(crate::assistant::Codex::SignedOut, None);
		assert!(button_with(&html, "Sign in with ChatGPT").contains("class=\"setup-link\""), "{html}");
		assert!(html.contains("The ChatGPT app and Codex in your terminal keep their own."));
		assert!(!html.contains("btn sm primary setup"), "the panel's only primary button is Check again");
		let failed = codex_panel(crate::assistant::Codex::SignedOut, Some("Sign-in didn't finish: Login timed out"));
		assert!(failed.contains("role=\"alert\">Sign-in didn&#39;t finish: Login timed out<"), "{failed}");
	}

	#[test]
	fn signing_in_shows_the_page_link_and_cancel() {
		let url = "https://auth.openai.com/oauth/authorize?x=1";
		let html = codex_panel(crate::assistant::Codex::SigningIn { url: url.into(), login: "L1".into() }, None);
		for t in ["href=\"https://auth.openai.com/oauth/authorize?x=1\"", "target=\"_blank\"", "rel=\"noopener noreferrer\"", "Open the ChatGPT sign-in page ↗", "Finish signing in on the ChatGPT page in your browser."] {
			assert!(html.contains(t), "{t}: {html}");
		}
		assert!(button_with(&html, "Cancel sign-in").contains("setup-link"));
		assert!(!html.contains("Sign in with ChatGPT"));
	}

	#[test]
	fn check_again_shows_only_where_a_check_can_change_something() {
		use crate::assistant::{Codex, CodexSignIn};
		for codex in [Codex::NotInstalled, Codex::TooOld("0.150.0".into()), Codex::SignedOut, Codex::Unchecked] {
			assert!(codex_panel(codex.clone(), None).contains("Check again"), "{codex:?}");
		}
		let waiting = Codex::SigningIn { url: "https://auth.openai.com/a".into(), login: "L1".into() };
		for codex in [waiting, Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus")))] {
			let html = codex_panel(codex.clone(), None);
			assert!(!html.contains("Check again") && html.contains("Back"), "{codex:?}: {html}");
		}
		let mut chat = Chat { claude: SIGNED_IN, picker_open: true, ..Chat::default() };
		chat.show_setup(crate::assistant::CLAUDE);
		let html = render_with(chat);
		assert!(html.contains("claude auth logout") && html.contains("Check again"), "signing out happens in a terminal, so this app has to look again: {html}");
	}

	#[test]
	fn a_signed_in_codex_panel_offers_sign_out() {
		let codex = crate::assistant::Codex::SignedIn(crate::assistant::CodexSignIn::ChatGpt(Some("Plus")));
		let mut chat = Chat { claude: SIGNED_IN, codex: codex.clone(), picker_open: true, ..Chat::default() };
		assert!(render_with(chat.clone()).contains("aria-label=\"How Codex is connected\""), "a usable Codex row has an info button");
		chat.show_setup(crate::assistant::CODEX);
		let html = render_with(chat);
		assert!(html.contains("Signed in with ChatGPT (Plus plan)"), "{html}");
		assert!(button_with(&html, "Sign out of Codex here").contains("setup-link"));
	}

	#[component]
	fn PanelHarness(setup: crate::assistant::Setup) -> Element {
		use_context_provider(|| AppCtx::new(Connection::signed_in("ops", &["node:read"]), Forms::default(), Nav::default(), Prefs::default(), false));
		let chat = use_signal(Chat::default);
		rsx! { SetupPanel { chat, setup: setup.clone(), checking: false } }
	}

	#[test]
	fn the_ollama_download_link_opens_the_browser() {
		let chat = Chat { claude: SIGNED_IN, ollama: crate::assistant::Ollama::NotInstalled, ..Chat::default() };
		let setup = crate::assistant::setup(&chat, "ollama", "macos").unwrap();
		let mut dom = VirtualDom::new_with_props(PanelHarness, PanelHarnessProps { setup });
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		for t in ["href=\"https://ollama.com/download\"", "target=\"_blank\"", "rel=\"noopener noreferrer\"", "Download Ollama ↗", "ollama pull qwen3.5:9b", "Run the command in the Terminal app."] {
			assert!(html.contains(t), "{t}: {html}");
		}
		assert!(!html.contains("install.sh"), "macOS gets the download page, not the Linux script");
	}

	fn form_html(change: impl FnOnce(&mut Chat)) -> String {
		let mut chat = Chat { claude: SIGNED_IN, picker_open: true, ..Chat::default() };
		chat.open_form();
		chat.choose_provider(crate::assistant::Provider::Anthropic);
		change(&mut chat);
		render_with(chat)
	}

	#[test]
	fn a_preset_shows_its_key_page_and_asks_for_the_key_first() {
		let html = form_html(|_| {});
		assert!(html.contains("href=\"https://console.anthropic.com/settings/keys\"") && html.contains("Get a key ↗"), "{html}");
		assert!(html.contains("type=\"password\"") && html.contains("Back"));
		assert!(!button_with(&html, "Continue").contains("disabled"));
		assert!(!html.contains("Address") && !html.contains(">Save<"), "{html}");
		let html = form_html(|c| c.form.as_mut().unwrap().models = crate::assistant::Models::Loading);
		assert!(button_with(&html, "Loading…").contains("disabled"));
	}

	#[test]
	fn loaded_models_show_as_a_list_with_the_suggestion_chosen() {
		let html = form_html(|c| {
			let f = c.form.as_mut().unwrap();
			f.models = crate::assistant::Models::Loaded(vec!["claude-haiku-5-5".into(), "claude-sonnet-5-5".into()]);
			f.model = "claude-sonnet-5-5".into();
		});
		let option = |id: &str| html.split("<option").skip(1).map(|o| o[..o.find('>').unwrap()].to_string()).find(|tag| tag.contains(&format!("value=\"{id}\""))).unwrap();
		assert!(html.contains("<select"), "{html}");
		assert!(option("claude-sonnet-5-5").contains("selected") && !option("claude-haiku-5-5").contains("selected"), "{html}");
		assert!(html.contains(">Save<") && !html.contains("Continue"));
	}

	#[test]
	fn a_failed_model_list_becomes_a_text_field_with_the_error() {
		let html = form_html(|c| {
			let f = c.form.as_mut().unwrap();
			f.models = crate::assistant::Models::Failed;
			f.error = Some("The provider refused the key (401).".into());
		});
		assert!(!html.contains("<select") && html.contains("Model") && html.contains("The provider refused the key (401)."), "{html}");
		assert_eq!(html.matches("<input").count(), 2, "the key and the model: {html}");
		assert!(html.contains(">Save<"));
	}

	#[test]
	fn endpoints_can_be_added_and_removed_from_the_picker() {
		use crate::assistant::{Endpoint, Secret};
		let mut chat = Chat { claude: SIGNED_IN, picker_open: true, ..Chat::default() };
		chat.endpoints = vec![Endpoint { id: "1".into(), name: "OpenAI".into(), base_url: "https://api.openai.com/v1".into(), model: "gpt-4o-mini".into(), needs_key: true, provider: crate::assistant::Provider::Other }];
		let html = render_with(chat.clone());
		assert!(html.contains("Endpoints") && html.contains("aria-label=\"Remove OpenAI\""), "{html}");
		assert!(!button_with(&html, "Add a provider").contains("disabled"));
		assert!(!button_with(&html, "Add its API key again").contains("disabled"), "a missing key can be added again");
		chat.open_form();
		chat.choose_provider(crate::assistant::Provider::Other);
		chat.form.as_mut().unwrap().key = Secret("sk-typed-456".into());
		let html = render_with(chat.clone());
		for t in ["Add a provider", "Name", "Address", "Model", "API key", "type=\"password\"", "Save", "Cancel", "Back"] {
			assert!(html.contains(t), "{t}");
		}
		assert!(!html.contains("Add a provider…") && !html.contains("Remove OpenAI"), "the form takes the list's place");
		chat.form.as_mut().unwrap().error = Some("Give it a name.".into());
		assert!(render_with(chat.clone()).contains("Give it a name."));
		chat.select("endpoint:1");
		let html = render_with(chat.clone());
		assert!(html.contains("Add the API key for OpenAI") && !html.contains("Address"), "only the key is asked for");
		let mut web = Chat { picker_open: true, ..chat };
		web.form = None;
		chat_desktop_only(&mut web);
		assert!(button_with(&render_with(web), "Add a provider").contains("disabled"));
	}

	#[test]
	fn the_model_button_waits_for_the_answer() {
		let mut chat = Chat { claude: SIGNED_IN, ..Chat::default() };
		assert!(!button_with(&render_with(chat.clone()), "model-btn").contains("disabled"));
		chat.ask("hi").unwrap();
		assert!(button_with(&render_with(chat), "model-btn").contains("disabled"), "Stop first");
	}

	fn chat_desktop_only(chat: &mut Chat) {
		chat.claude = Availability::DesktopOnly;
	}

	#[test]
	fn a_running_reply_shows_its_steps_and_stop() {
		let mut chat = Chat { claude: SIGNED_IN, ..Chat::default() };
		let (g, _) = chat.ask("What price does the LSP use?").unwrap();
		chat.draft = "and another".into();
		chat.add_step(g, "toolu_01", "mcp__sc__price");
		chat.expanded.insert(1);
		let html = render_with(chat.clone());
		assert!(html.contains("Looking at price"), "{html}");
		assert!(html.contains("<div class=\"running\"><span class=\"mono\">price</span><span>…</span>"), "{html}");
		assert!(html.contains("aria-label=\"Stop\"") && !html.contains("aria-label=\"Send\""), "Stop takes Send's place");
		chat.finish_step(g, "toolu_01", "GetPriceResponse { price: 97412.5 }\nmore detail", false);
		chat.add_text(g, "The LSP prices BTC at **$97,412**.");
		chat.end_reply(g, None);
		let html = render_with(chat);
		assert!(html.contains("Looked at price") && html.contains("GetPriceResponse { price: 97412.5 }") && !html.contains("more detail"));
		assert!(html.contains("The LSP prices BTC at $97,412."));
		assert!(!button_with(&html, "aria-label=\"Send\"").contains("disabled") && !html.contains("aria-label=\"Stop\""));
	}

	#[test]
	fn the_footnote_says_when_claude_is_missing() {
		let mut chat = Chat::default();
		assert!(render_with(chat.clone()).contains("installed on this computer. Open the model list for help."));
		chat_desktop_only(&mut chat);
		assert!(render_with(chat).contains("The assistant runs in the desktop app."));
	}

	#[test]
	fn send_waits_for_claude_and_a_question() {
		let mut chat = Chat { claude: SIGNED_IN, ..Chat::default() };
		assert!(button_with(&render_with(chat.clone()), "aria-label=\"Send\"").contains("disabled"), "nothing to send");
		chat.draft = "hi".into();
		assert!(!button_with(&render_with(chat.clone()), "aria-label=\"Send\"").contains("disabled"));
		chat.claude = Availability::NotInstalled;
		assert!(button_with(&render_with(chat), "aria-label=\"Send\"").contains("disabled"), "Claude Code can't run");
	}
}
