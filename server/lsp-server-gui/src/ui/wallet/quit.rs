//! What the app says before it closes.

use dioxus::prelude::*;

use crate::state::AppCtx;
use crate::tray::{keep_running, quit, quit_now};
use crate::ui::wallet::settings::background::LoginCheck;
use crate::ui::widgets::Modal;
use crate::wallet::{background, Asking, WalletCtx};

#[component]
pub fn CloseDialogs() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let mut asking = wallet.asking;
	let place = match (*wallet.tray.read(), cfg!(target_os = "macos")) {
		(true, true) => "leaves it running in the menu bar",
		(true, false) => "leaves it running in the tray",
		(false, _) => "only minimises it",
	};
	use_effect(move || {
		if asking() == Some(Asking::FirstClose) {
			background::look(wallet);
		}
	});
	match asking() {
		None => rsx! {},
		Some(Asking::FirstClose) => rsx! {
			Modal {
				title: "Stable Channels keeps running",
				onclose: move |_| keep_running(ctx, wallet),
				footer: rsx! {
					button { class: "btn", onclick: move |_| quit(ctx, wallet), "Quit" }
					button { class: "btn primary", onclick: move |_| keep_running(ctx, wallet), "Keep running" }
				},
				p { "Your dollar balance is only kept steady while the app runs, so closing the window {place}." }
				LoginCheck {}
			}
		},
		Some(Asking::Quit(reason)) => rsx! {
			Modal {
				title: "Quit now?",
				onclose: move |_| asking.set(None),
				footer: rsx! {
					button { class: "btn", onclick: move |_| quit_now(ctx, wallet), "Quit anyway" }
					button { class: "btn primary", onclick: move |_| asking.set(None), "Keep running" }
				},
				p { "{reason} It is better to wait until that is done. If you quit, your money is safe and the app goes on with it when you open it again." }
			}
		},
	}
}
