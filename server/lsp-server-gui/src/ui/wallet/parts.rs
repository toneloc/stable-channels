//! Small parts that the wallet's dialogs share.

use dioxus::prelude::*;

use crate::ui::widgets::{Icon, IdCopy, Spinner};
use crate::wallet::amounts::{Entry, EntryUnit};

/// A large amount with the other unit below it. Enter goes on.
#[component]
pub fn AmountField(
	label: String, entry: Entry, price: Option<f64>, oninput: EventHandler<String>, onenter: EventHandler<()>,
	onmax: Option<EventHandler<()>>, #[props(default = "Max")] max_label: &'static str,
) -> Element {
	let placeholder = if entry.unit == EntryUnit::Usd { "0.00" } else { "0" };
	let width = if entry.text.is_empty() { placeholder.len() } else { entry.text.len() };
	rsx! {
		div { class: "amount-field",
			div { class: "amount-field-head",
				span { "{label}" }
				if let Some(onmax) = onmax {
					button { class: "btn sm", r#type: "button", onclick: move |_| onmax.call(()), "{max_label}" }
				}
			}
			div { class: "amount-field-row",
				if entry.unit == EntryUnit::Usd {
					span { "$" }
				}
				input {
					"aria-label": "{label}",
					inputmode: "decimal",
					autocomplete: "off",
					spellcheck: "false",
					placeholder,
					// As wide as its text, so the whole amount stays in the middle.
					style: "width: {width as f64 + 0.3}ch",
					value: "{entry.text}",
					oninput: move |event| oninput.call(event.value()),
					onkeydown: move |event| {
						if event.key() == Key::Enter {
							onenter.call(());
						}
					},
				}
				if entry.unit == EntryUnit::Sats {
					span { "sats" }
				}
			}
			p { class: "muted", "{entry.other(price)}" }
		}
	}
}

#[component]
pub fn Rows(rows: Vec<(String, String)>) -> Element {
	rsx! {
		div { class: "check-rows",
			for (label, value) in rows {
				div { key: "{label}", span { "{label}" } strong { "{value}" } }
			}
		}
	}
}

#[component]
pub fn FormError(text: Option<String>) -> Element {
	rsx! {
		if let Some(text) = text {
			p { class: "form-error", role: "alert", "{text}" }
		}
	}
}

/// How something ended, or that it still runs.
#[component]
pub fn Outcome(#[props(default)] icon: Option<&'static str>, #[props(default)] tone: &'static str, title: String, text: String) -> Element {
	rsx! {
		div { class: "outcome", role: "status",
			div { class: "outcome-mark {tone}",
				match icon {
					Some(name) => rsx! { Icon { name, size: 28 } },
					None => rsx! { Spinner { large: true } },
				}
			}
			h3 { "{title}" }
			p { "{text}" }
		}
	}
}

/// A transaction's id, and the way to look it up.
#[component]
pub fn TxLink(txid: String) -> Element {
	rsx! {
		div { class: "tx-link",
			IdCopy { value: txid.clone() }
			a { href: "https://mempool.space/tx/{txid}", target: "_blank", rel: "noopener noreferrer", "Open in browser" }
		}
	}
}
