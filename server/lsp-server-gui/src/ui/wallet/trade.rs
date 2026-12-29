//! The dialog for buying and selling.

use dioxus::prelude::*;
use wallet_engine::money::Side;

use super::parts::{AmountField, FormError, Outcome, Rows};
use crate::ui::widgets::{Modal, Spinner};
use crate::wallet::trade::{limit_text, place, result, rows, TradeStep};
use crate::wallet::WalletCtx;

#[component]
pub fn TradeDialog() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut form = wallet.trade;
	let snapshot = wallet.snapshot.read();
	let shown = form.read().clone();
	let (title, question) = match shown.side {
		Side::Buy => ("USD → BTC", "How much USD to convert to BTC?"),
		Side::Sell => ("BTC → USD", "How much BTC to convert to USD?"),
	};
	let error = shown.error.clone();
	let busy = shown.busy();
	let close = move || {
		if !form.peek().busy() {
			wallet.close_dialog();
		}
	};
	let mut next = move || form.write().next(&wallet.snapshot.peek());
	match &shown.step {
		TradeStep::Amount => rsx! {
			Modal {
				title,
				onclose: move |_| close(),
				footer: rsx! {
					button { class: "btn", onclick: move |_| close(), "Cancel" }
					button { class: "btn primary", onclick: move |_| next(), "Continue" }
				},
				AmountField {
					label: question,
					entry: shown.entry.clone(),
					price: snapshot.price.map(|price| price.usd),
					oninput: move |text: String| form.write().type_in(&text),
					onenter: move |_| next(),
					onmax: move |_| form.write().take_all(&wallet.snapshot.peek()),
				}
				if error.is_none() {
					p { class: "wallet-note lines", "{limit_text(shown.side, &snapshot)}" }
				}
				FormError { text: error }
			}
		},
		TradeStep::Check { cents, price } | TradeStep::Sending { cents, price } => rsx! {
			Modal {
				title: "Review {title}",
				onclose: move |_| close(),
				footer: rsx! {
					button { class: "btn", disabled: busy, onclick: move |_| form.write().back(), "Back" }
					button { class: "btn primary", disabled: busy, onclick: move |_| place(wallet),
						if busy {
							Spinner {}
						}
						"Confirm order"
					}
				},
				Rows { rows: rows(shown.side, *cents, *price).to_vec() }
				FormError { text: error }
			}
		},
		TradeStep::Result { outcome, .. } => {
			let shown = result(outcome);
			rsx! {
				Modal {
					title,
					onclose: move |_| close(),
					footer: rsx! {
						button { class: if shown.done { "btn primary" } else { "btn" }, onclick: move |_| close(), if shown.done { "Done" } else { "Close" } }
					},
					Outcome { icon: shown.icon, tone: shown.tone, title: shown.title, text: shown.text }
				}
			}
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::wallet::fixtures::account;
	use crate::wallet::trade::TradeForm;
	use wallet_engine::store::trades::TradeOutcome;

	#[component]
	fn Probe(form: TradeForm) -> Element {
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.snapshot.set(account());
			wallet.trade.set(form.clone());
			wallet
		});
		rsx! { TradeDialog {} }
	}

	fn page(form: TradeForm) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { form });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn each_step_has_its_own_page() {
		let mut form = TradeForm::new(Side::Sell, Some(1_000));
		let html = page(form.clone());
		assert!(html.contains("BTC → USD") && html.contains("value=\"10.00\"") && html.contains("10,000 sats"));
		assert!(html.contains("Maximum additional trade: $35.00") && html.contains("Continue"));
		form.next(&account());
		let html = page(form.clone());
		assert!(html.contains("Review BTC → USD") && html.contains("$9.90") && !html.contains("disabled"));
		form.confirm();
		assert_eq!(page(form.clone()).matches("disabled").count(), 2, "Back and Confirm are off while it is sent");
		form.step = TradeStep::Result { trade_id: "7a11".into(), outcome: TradeOutcome::Waiting };
		let html = page(form.clone());
		assert!(html.contains("Order pending") && html.contains("Close") && !html.contains("Done"));
		form.step = TradeStep::Result { trade_id: "7a11".into(), outcome: TradeOutcome::Done };
		assert!(page(form).contains("Done"));
	}
}
