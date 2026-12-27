//! Before there is an open wallet: opening and what went wrong.

use dioxus::prelude::*;

use crate::state::AppCtx;
use wallet_engine::engine::OpenMode;

use crate::ui::widgets::{BrandMark, Icon, Spinner};
use crate::wallet::{self, Problem, WalletCtx};

#[component]
pub fn Wait(text: &'static str) -> Element {
	rsx! {
		div { class: "start",
			BrandMark { height: 56 }
			div {
				h1 { "{text}" }
				p { "This may take a moment" }
			}
			Spinner { large: true }
		}
	}
}

const OLD_VERSION: &str = "https://github.com/toneloc/stable-channels/releases/tag/v0.9.9";

/// For whoever used the old desktop wallet, which this app replaces.
#[component]
pub fn OldApp() -> Element {
	if !*use_context::<WalletCtx>().old_app.read() {
		return rsx! {};
	}
	rsx! {
		div { class: "notice warning old-app",
			Icon { name: "alert", size: 18 }
			div { class: "stack tight",
				strong { "Your old Stable Channels wallet is still on this computer" }
				span { "This app does not open it. If it has an open channel, close that channel in the old version first. Then restore its recovery phrase here. The other way round, the channel can only be force-closed." }
				a { href: OLD_VERSION, target: "_blank", rel: "noopener noreferrer", "Get the old version" }
			}
		}
	}
}

#[component]
pub fn Trouble(problem: Problem, onrestore: EventHandler<()>) -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let Problem { title, text, retry, restore, repair } = problem;
	// A wallet that could not be made leaves nothing behind.
	let was_new = wallet.fresh.read().is_some() && !ctx.parts.read().wallet;
	rsx! {
		div { class: "start",
			span { class: "trouble", Icon { name: "alert", size: 28 } }
			div {
				h1 { "{title}" }
				p { "{text}" }
			}
			div { class: "row", style: "justify-content: center;",
				if was_new {
					button { class: "btn", onclick: move |_| wallet.start_over(), "Back" }
				}
				if restore {
					button { class: if retry { "btn" } else { "btn primary" }, onclick: move |_| onrestore.call(()), "Restore a wallet" }
				}
				if repair {
					button { class: if retry { "btn" } else { "btn primary" }, onclick: move |_| wallet::open(ctx, wallet, OpenMode::Repair), "Repair" }
				}
				if retry {
					button { class: "btn primary", onclick: move |_| wallet::try_again(ctx, wallet), "Try again" }
				}
			}
		}
	}
}
