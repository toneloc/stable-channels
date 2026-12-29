//! The balance bar. It is a slider, so the arrow keys and screen readers work too.

use dioxus::prelude::*;

use crate::ui::widgets::Icon;
use crate::wallet::bar::Bar;
use crate::wallet::home::{btc_text, buttons};
use crate::wallet::{amount, WalletCtx, WalletDialog};

#[component]
pub fn BalanceBar() -> Element {
	let wallet = use_context::<WalletCtx>();
	// Where the handle is held; without it, it rests at the balance.
	let mut held = use_signal(|| None::<u64>);
	let mut asked = use_signal(|| false);
	use_effect(move || {
		let open = matches!(&*wallet.dialog.read(), Some(WalletDialog::Trade { .. }));
		if !open && *asked.peek() {
			asked.set(false);
			held.set(None);
		}
	});
	let snapshot = wallet.snapshot.read();
	let Some(bar) = Bar::of(&snapshot) else {
		let empty = snapshot.total_sats == 0;
		return rsx! {
			if empty {
				button { class: "balance-bar unfilled", title: "Receive bitcoin", onclick: move |_| wallet.ask_for(WalletDialog::Receive),
					span { class: "balance-bar-track" }
				}
			}
		};
	};
	let on = buttons(&wallet.state.read(), &snapshot);
	let at = held().unwrap_or(bar.usd);
	let mut release = move || {
		let Some(at) = held() else { return };
		if *asked.peek() {
			return;
		}
		match bar.order(at) {
			Some((side, cents)) => {
				asked.set(true);
				wallet.ask_for(WalletDialog::Trade { side, cents: Some(cents) });
			},
			None => held.set(None),
		}
	};
	let shown = |sats: u64| if *wallet.in_btc.read() { btc_text(sats) } else { amount(sats, snapshot.price) };
	let channel = snapshot.channel.as_ref();
	let (usd, btc) = (channel.map_or(0, |channel| channel.usd_sats), channel.map_or(0, |channel| channel.btc_sats));
	rsx! {
		div { class: "balance-bar",
			p { class: "balance-bar-heading", "aria-live": "polite", "{bar.heading(at)}" }
			input {
				r#type: "range",
				"aria-label": "Dollars and bitcoin",
				"aria-valuetext": "{bar.share(at)}",
				style: "--at: {at as f64 / bar.total as f64};",
				min: "0",
				max: "{bar.total}",
				step: "1",
				value: "{at}",
				disabled: !(on.buy || on.sell),
				oninput: move |event| {
					if let Ok(to) = event.value().parse() {
						held.set(Some(bar.hold(to)));
					}
				},
				onpointerup: move |_| release(),
				onchange: move |_| release(),
				onkeydown: move |event| {
					let step = match event.key() {
						Key::ArrowRight | Key::ArrowUp => 100,
						Key::ArrowLeft | Key::ArrowDown => -100,
						Key::PageUp => 1_000,
						Key::PageDown => -1_000,
						Key::Enter => {
							release();
							return;
						},
						_ => return,
					};
					event.prevent_default();
					held.set(Some(bar.hold(at.saturating_add_signed(step))));
				},
			}
			div { class: "balance-bar-labels",
				span { Icon { name: "shield", size: 14 } "USD" strong { "{shown(usd)}" } }
				span { strong { "{shown(btc)}" } "BTC" }
			}
		}
	}
}
