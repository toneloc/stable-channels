//! The settings of the app password, the same on both sides.

use dioxus::prelude::*;

use super::PasswordInput;
use crate::lock::{lock_now, Guard, LockSettings, IDLE_MINUTES};
use crate::state::AppCtx;
use crate::ui::wallet::parts::FormError;
use crate::ui::widgets::{Check, Field, Icon, Modal, SegBtn, Spinner};
use crate::wallet::WalletCtx;

#[component]
pub fn Access() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut lock = wallet.lock;
	let choose = move |_| {
		lock.guard(Guard::Secret, move || {
			lock.error.set(None);
			lock.choosing.set(true);
		})
	};
	let Some(settings) = lock.settings.read().clone() else {
		return rsx! {
			section { class: "card setting-text",
				strong { "App password" }
				p { "Keeps others who use this computer out of your wallet and your LSP. Your wallet keeps running behind the lock." }
				button { class: "btn primary", onclick: choose, "Set a password" }
			}
		};
	};
	// Whoever finds the app open must not be able to switch the lock off.
	let change = {
		let settings = settings.clone();
		move |new: fn(&mut LockSettings, u32), value: u32| {
			let mut settings = settings.clone();
			new(&mut settings, value);
			lock.guard(Guard::Secret, move || lock.change(Some(settings)));
		}
	};
	let (on_lock, on_payments, on_trades, on_idle) = (change.clone(), change.clone(), change.clone(), change);
	// Drawn again after each click, because the box shows the click before it is allowed.
	let clicks = use_signal(|| 0u32);
	let count = move || *clicks.clone().write() += 1;
	rsx! {
		section { class: "card setting-text", key: "{clicks}",
			Check {
				checked: settings.app_lock,
				label: "App lock",
				onchange: move |on| {
					count();
					on_lock(|settings, on| settings.app_lock = on == 1, u32::from(on));
				},
			}
			p { "Ask for the password when the app starts and when nobody has used it for a while." }
			if settings.app_lock {
				div { class: "row", style: "gap: 10px;",
					span { class: "muted", "Lock after" }
					div { class: "seg",
						for minutes in IDLE_MINUTES {
							SegBtn {
								key: "{minutes}",
								active: settings.idle_minutes == minutes,
								onclick: {
									let change = on_idle.clone();
									move |_| change(|settings, minutes| settings.idle_minutes = minutes, minutes)
								},
								if minutes == 60 { "1 hour" } else { "{minutes} min" }
							}
						}
					}
				}
			}
			Check {
				checked: settings.payments,
				label: "Payment confirmation",
				onchange: move |on| {
					count();
					on_payments(|settings, on| settings.payments = on == 1, u32::from(on));
				},
			}
			p { "Ask for the password before your wallet pays and before bitcoin moves between your accounts." }
			Check {
				checked: settings.trades,
				label: "Trade confirmation",
				onchange: move |on| {
					count();
					on_trades(|settings, on| settings.trades = on == 1, u32::from(on));
				},
			}
			p { "Ask for the password before each trade between bitcoin and dollars." }
			p { "The recovery phrase, another wallet, another provider and closing the account always need the password." }
			if !*lock.choosing.read() && lock.asking.read().is_none() {
				FormError { text: lock.error.read().clone() }
			}
		}
		div { class: "row", style: "flex-wrap: wrap;",
			button { class: "btn", onclick: move |_| lock_now(wallet), Icon { name: "lock", size: 16 } "Lock now" }
			button { class: "btn", onclick: choose, "Change password" }
			button { class: "btn danger", onclick: move |_| lock.guard(Guard::Secret, move || lock.change(None)), "Remove password" }
		}
	}
}

/// A new password, typed twice.
#[component]
pub fn ChooseDialog() -> Element {
	let lock = use_context::<WalletCtx>().lock;
	if *lock.choosing.read() {
		rsx! { Choose {} }
	} else {
		rsx! {}
	}
}

#[component]
fn Choose() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut lock = wallet.lock;
	let mut first = use_signal(String::new);
	let mut second = use_signal(String::new);
	let busy = *lock.busy.read();
	let is_new = lock.settings.read().is_none();
	let has_wallet = use_context::<AppCtx>().parts.read().wallet;
	let unsaved = is_new && !wallet.snapshot.read().backed_up && wallet.handle().is_some();
	let save = move || lock.choose(first.peek().clone(), second.peek().clone());
	let mut close = move || {
		if !*lock.busy.peek() {
			lock.choosing.set(false);
		}
	};
	rsx! {
		Modal {
			title: if is_new { "Set a password" } else { "Change password" },
			onclose: move |_| close(),
			footer: rsx! {
				button { class: "btn", disabled: busy, onclick: move |_| close(), "Cancel" }
				button { class: "btn primary", disabled: busy || first.read().is_empty(), onclick: move |_| save(),
					if busy {
						Spinner {}
					}
					"Save"
				}
			},
			div { class: "stack",
				if unsaved {
					div { class: "notice warning",
						Icon { name: "alert", size: 18 }
						span { "Back up your recovery phrase first. If you forget the password, only the phrase lets you in." }
					}
				} else if has_wallet {
					p { "If you forget it, the recovery phrase of your wallet removes it." }
				} else {
					p { "If you forget it, an admin token of your LSP removes it." }
				}
				Field { label: "New password", hint: "At least 6 characters",
					PasswordInput { value: first(), oninput: move |text| first.set(text), onenter: move |_| save() }
				}
				Field { label: "New password again",
					PasswordInput { value: second(), first: false, oninput: move |text| second.set(text), onenter: move |_| save() }
				}
				FormError { text: lock.error.read().clone() }
			}
		}
	}
}
