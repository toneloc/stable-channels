//! What the app does while its window is closed.

use dioxus::prelude::*;

use crate::notify::permission;
use crate::state::AppCtx;
use crate::ui::widgets::Check;
use crate::wallet::background::{look, notify_note, open_at_login, tell_me, AtLogin};
use crate::wallet::WalletCtx;

#[component]
pub fn Background() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	use_hook(move || look(wallet));
	let wanted = ctx.prefs.read().notify;
	// Read, so an answer from the system shows up.
	ctx.now.read();
	let (note, in_settings) = notify_note(wanted, permission());
	rsx! {
		section { class: "card setting-text",
			LoginCheck {}
			p { "Your dollar balance is only kept steady while the app runs. It starts without its window." }
			Check { checked: wanted, label: "Notifications", onchange: move |on| tell_me(ctx, on) }
			p { "{note}" }
			if in_settings && cfg!(target_os = "macos") {
				button { class: "btn", onclick: move |_| crate::platform::open_notification_settings(), "Open system settings" }
			}
		}
		p { class: "wallet-note left", "Closing the window keeps the wallet running. To end it, choose Quit in the menu of its icon." }
	}
}

/// The switch, or why there is none.
#[component]
pub fn LoginCheck() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let at_login = wallet.at_login.read().clone();
	rsx! {
		Check {
			checked: at_login == AtLogin::Set(true),
			disabled: !matches!(at_login, AtLogin::Set(_)),
			label: "Open at login",
			onchange: move |on| open_at_login(ctx, wallet, on),
		}
		if let AtLogin::NotHere(why) = at_login {
			p { "{why}" }
		}
	}
}
