//! The lock page and the question for the password.

mod access;

use dioxus::prelude::*;

pub use access::{Access, ChooseDialog};

use crate::lock::{Guard, LockState};
use crate::state::AppCtx;
use crate::ui::wallet::parts::FormError;
use crate::ui::widgets::{BrandMark, Field, Modal, Spinner, TextArea};
use crate::wallet::WalletCtx;

/// Takes the cursor when it appears.
#[component]
fn PasswordInput(value: String, oninput: EventHandler<String>, onenter: EventHandler<()>, #[props(default = true)] first: bool) -> Element {
	rsx! {
		input {
			class: "input",
			r#type: "password",
			autocomplete: "off",
			value,
			oninput: move |event| oninput.call(event.value()),
			onkeydown: move |event| {
				if event.key() == Key::Enter {
					onenter.call(());
				}
			},
			onmounted: move |event| async move {
				if first {
					// The dialog around it takes the cursor too, a moment earlier.
					crate::platform::sleep_ms(30).await;
					let _ = event.set_focus(true).await;
				}
			},
		}
	}
}

/// The field, what went wrong and how long to wait.
#[component]
fn Ask(text: Signal<String>) -> Element {
	let ctx = use_context::<AppCtx>();
	let lock = use_context::<WalletCtx>().lock;
	// Read, so the seconds count down.
	ctx.now.read();
	let wait = lock.tries.read().wait(std::time::Instant::now());
	let error = match wait {
		Some(1) => Some("Try again in 1 second.".to_string()),
		Some(secs) => Some(format!("Try again in {secs} seconds.")),
		None => lock.error.read().clone(),
	};
	rsx! {
		Field { label: "Password",
			PasswordInput { value: text(), oninput: move |new| text.set(new), onenter: move |_| submit(lock, text) }
		}
		FormError { text: error }
	}
}

fn submit(lock: crate::lock::LockCtx, mut text: Signal<String>) {
	if !text.peek().is_empty() {
		lock.answer(std::mem::take(&mut *text.write()));
	}
}

/// What stands in front of a locked app.
#[component]
pub fn LockScreen() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut lock = wallet.lock;
	let text = use_signal(String::new);
	let mut forgot = use_signal(|| false);
	let state = lock.state.read().clone();
	let busy = *lock.busy.read();
	let mut toggle = move |on| {
		forgot.set(on);
		lock.error.set(None);
	};
	rsx! {
		div { class: "start lock",
			BrandMark { height: 44 }
			h1 { "Stable Channels" }
			match state {
				LockState::Reading => rsx! { Spinner { large: true } },
				_ if forgot() => rsx! { Forgotten { onback: move |_| toggle(false) } },
				LockState::Unreadable(error) => rsx! {
					p { "Your system keychain does not give out the app password ({error}). Unlock your keychain and try again." }
					button { class: "btn primary block", onclick: move |_| lock.read_again(), "Try again" }
					button { class: "btn ghost", onclick: move |_| toggle(true), "Forgot your password?" }
				},
				_ => rsx! {
					p { "Enter your password to continue." }
					div { class: "stack lock-form",
						Ask { text }
						button { class: "btn primary block", disabled: busy || text.read().is_empty(), onclick: move |_| submit(lock, text),
							if busy {
								Spinner {}
							}
							"Unlock"
						}
					}
					button { class: "btn ghost", onclick: move |_| toggle(true), "Forgot your password?" }
				},
			}
		}
	}
}

/// The ways in for the owner: the recovery phrase, or without a wallet a token of the LSP.
#[component]
fn Forgotten(onback: EventHandler<()>) -> Element {
	let has_wallet = use_context::<AppCtx>().parts.read().wallet;
	rsx! {
		if has_wallet {
			WithPhrase {}
		} else {
			WithoutWallet {}
		}
		button { class: "btn ghost", onclick: move |_| onback.call(()), "Back" }
	}
}

#[component]
fn WithPhrase() -> Element {
	let lock = use_context::<WalletCtx>().lock;
	let mut phrase = use_signal(String::new);
	let busy = *lock.busy.read();
	let remove = move |_| {
		if let Some(folder) = crate::files::wallet_dir() {
			lock.forgotten(folder, phrase.peek().clone());
		}
	};
	rsx! {
		p { "Enter the recovery phrase of the wallet on this computer. It removes the password, and your wallet stays as it is." }
		div { class: "stack lock-form",
			Field { label: "Recovery phrase",
				TextArea { value: phrase(), rows: 3, placeholder: "12 or 24 words", oninput: move |text| phrase.set(text) }
			}
			FormError { text: lock.error.read().clone() }
			button { class: "btn primary block", disabled: busy || phrase.read().trim().is_empty(), onclick: remove, "Remove the password" }
		}
	}
}

/// What the app would sign in with decides what the owner has to show.
#[component]
fn WithoutWallet() -> Element {
	let mut has_login = use_signal(|| None);
	use_future(move || async move {
		let login = crate::platform::aside(crate::owner::kept_login).await.unwrap_or_else(|| Err("not finished".into()));
		has_login.set(Some(login.map(|login| login.is_some())));
	});
	let now = has_login.read().clone();
	match now {
		None => rsx! { Spinner { large: true } },
		Some(has_login) => rsx! { Operator { has_login } },
	}
}

#[component]
fn Operator(has_login: Result<bool, String>) -> Element {
	let ctx = use_context::<AppCtx>();
	let lock = use_context::<WalletCtx>().lock;
	let mut token = use_signal(String::new);
	let busy = *lock.busy.read();
	let mut remove = move || lock.forgotten_with_token(ctx, std::mem::take(&mut *token.write()));
	match has_login {
		Ok(true) => rsx! {
			p { "Enter an admin token of your LSP or the token this app signs in with. It removes the password, and this app stays signed in." }
			div { class: "stack lock-form",
				Field { label: "Token", hint: "The first admin token is in <storage_dir>/<network>/gui.macaroon.",
					PasswordInput { value: token(), oninput: move |text| token.set(text), onenter: move |_| {
						if !token.peek().trim().is_empty() {
							remove();
						}
					} }
				}
				FormError { text: lock.error.read().clone() }
				button { class: "btn primary block", disabled: busy || token.read().trim().is_empty(), onclick: move |_| remove(),
					if busy {
						Spinner {}
					}
					"Remove the password"
				}
			}
		},
		Ok(false) => rsx! {
			p { "This app has no saved login for an LSP. You can remove the password and sign in again with a token." }
			FormError { text: lock.error.read().clone() }
			button { class: "btn primary block", disabled: busy, onclick: move |_| lock.forgotten_without_login(ctx), "Remove the password" }
		},
		Err(why) => rsx! { p { "{why}" } },
	}
}

/// Asks before the thing that waits is done.
#[component]
pub fn AskDialog() -> Element {
	let lock = use_context::<WalletCtx>().lock;
	let asking = *lock.asking.read();
	match asking {
		Some(what) => rsx! { Question { what } },
		None => rsx! {},
	}
}

#[component]
fn Question(what: Guard) -> Element {
	let lock = use_context::<WalletCtx>().lock;
	let text = use_signal(String::new);
	let busy = *lock.busy.read();
	let why = match what {
		Guard::Payment | Guard::Trade => "Enter your app password to confirm.",
		Guard::Secret => "Enter your app password to continue.",
	};
	rsx! {
		Modal {
			title: "Password",
			onclose: move |_| lock.never_mind(),
			footer: rsx! {
				button { class: "btn", onclick: move |_| lock.never_mind(), "Cancel" }
				button { class: "btn primary", disabled: busy || text.read().is_empty(), onclick: move |_| submit(lock, text),
					if busy {
						Spinner {}
					}
					"Confirm"
				}
			},
			div { class: "stack",
				p { "{why}" }
				Ask { text }
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::lock::fixtures::locked_with;
	use crate::shell::Parts;
	use crate::wallet::fixtures;

	#[component]
	fn Probe(state: LockState, wallet: bool, page: &'static str) -> Element {
		use_context_provider(|| {
			let mut ctx = fixtures::app();
			ctx.parts.set(Parts { wallet, lsp: !wallet });
			ctx
		});
		let mut ctx = use_context_provider(|| {
			let mut ctx = WalletCtx::new();
			locked_with(ctx.lock, state.clone(), true);
			if page == "ask" {
				ctx.lock.guard(Guard::Payment, || ());
			}
			if page == "off" {
				ctx.lock.settings.set(None);
			}
			ctx.lock.choosing.set(page == "choose");
			ctx.snapshot.set(fixtures::account());
			ctx
		});
		let _ = &mut ctx;
		match page {
			"ask" => rsx! { AskDialog {} },
			"choose" => rsx! { ChooseDialog {} },
			"access" | "off" => rsx! { Access {} },
			"forgot" => rsx! { Forgotten { onback: |_| () } },
			"login" => rsx! { Operator { has_login: Ok(true) } },
			"no login" => rsx! { Operator { has_login: Ok(false) } },
			"shut" => rsx! { Operator { has_login: Err("Your system keychain can't be opened".to_string()) } },
			_ => rsx! { LockScreen {} },
		}
	}

	fn draw(state: LockState, wallet: bool, page: &'static str) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { state, wallet, page });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn the_lock_page_has_a_way_in_for_each_state() {
		let html = draw(LockState::Locked, true, "lock");
		assert!(html.contains("Unlock") && html.contains("Forgot your password?") && html.contains("type=\"password\""));
		let html = draw(LockState::Unreadable("no answer".into()), true, "lock");
		assert!(html.contains("no answer") && html.contains("Try again") && html.contains("Forgot"));
		assert!(!draw(LockState::Reading, true, "lock").contains("<button"));
	}

	#[test]
	fn who_forgot_it_needs_the_phrase_or_a_token() {
		let html = draw(LockState::Locked, true, "forgot");
		assert!(html.contains("recovery phrase of the wallet") && !html.contains("token"));
		// Until the app knows whether it has a login, there is nothing to click but Back.
		let html = draw(LockState::Locked, false, "forgot");
		assert!(html.matches("<button").count() == 1 && html.contains(">Back<"));
		let html = draw(LockState::Locked, false, "login");
		assert!(html.contains("Enter an admin token of your LSP") && html.contains("disabled") && html.contains("type=\"password\""));
		let html = draw(LockState::Locked, false, "no login");
		assert!(html.contains("no saved login") && !html.contains("disabled"));
		assert!(!draw(LockState::Locked, false, "shut").contains("<button"));
	}

	#[test]
	fn the_settings_show_what_is_on() {
		let html = draw(LockState::Off, true, "off");
		assert!(html.contains("Set a password") && !html.contains("Lock now"));
		let html = draw(LockState::Open, true, "access");
		for text in ["App lock", "Payment confirmation", "Trade confirmation", "15 min", "1 hour", "Lock now", "Change password", "Remove password"] {
			assert!(html.contains(text), "{text}");
		}
		assert!(draw(LockState::Open, true, "ask").contains("Enter your app password to confirm."));
		assert!(draw(LockState::Open, true, "choose").contains("New password again"));
		assert!(!draw(LockState::Open, true, "none").contains("New password again"));
	}
}
