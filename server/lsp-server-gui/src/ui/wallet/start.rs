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
