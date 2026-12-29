//! The dialog for receiving.

use std::time::Duration;

use dioxus::prelude::*;

use super::parts::{AmountField, FormError};
use crate::format::{format_usd, truncate_id};
use crate::platform::sleep_ms;
use crate::shell::Side;
use crate::state::AppCtx;
use crate::ui::qr::Qr;
use crate::ui::widgets::{Icon, Modal, SegBtn, Spinner};
use crate::wallet::receive::{create, create_open, create_reusable, lightning, show_on_chain, Lightning, ReceiveStep};
use crate::wallet::send::both;
use crate::wallet::{amount, WalletCtx};

#[component]
pub fn ReceiveDialog() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut form = wallet.receive;
	let on_chain = form.read().on_chain;
	rsx! {
		Modal {
			title: "Receive",
			onclose: move |_| wallet.close_dialog(),
			div { class: "seg receive-seg",
				SegBtn { active: !on_chain, onclick: move |_| form.write().on_chain = false, "Lightning" }
				SegBtn { active: on_chain, onclick: move |_| show_on_chain(wallet), "On-chain" }
			}
			if on_chain {
				OnChain {}
			} else {
				OverLightning {}
			}
		}
	}
}

#[component]
fn OverLightning() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut form = wallet.receive;
	let snapshot = wallet.snapshot.read();
	let shown = form.read().clone();
	let can = lightning(&snapshot, &wallet.state.read());
	match (&shown.step, can) {
		(ReceiveStep::Invoice(invoice), _) => {
			let title = invoice.sats.map_or("Any amount".to_string(), |sats| both(sats, snapshot.price));
			let note = if invoice.first_payment {
				"This first payment opens your account. Keep the app open until it arrives. The invoice is valid for 15 minutes."
			} else {
				"Keep the app open until it arrives. The invoice is valid for one hour."
			};
			rsx! {
				Shown { title, code: invoice.text.clone(), text: invoice.text.clone(), note,
					button { class: "btn", onclick: move |_| form.write().again(), "New invoice" }
				}
			}
		},
		(ReceiveStep::Reusable(offer), _) => rsx! {
			Shown {
				title: "Reusable code",
				code: offer.clone(),
				text: offer.clone(),
				note: "This code can be paid again and again, with any amount, while the app is open.",
				button { class: "btn", onclick: move |_| form.write().again(), "Back" }
			}
		},
		(_, Lightning::Message(text)) => rsx! {
			p { class: "receive-message", "{text}" }
		},
		(step, can) => {
			let making = *step == ReceiveStep::Making;
			let limit = match can {
				Lightning::Open { max_sats } => format!("You can receive up to {} right now.", amount(max_sats, snapshot.price)),
				_ => format!("{} maximum for the first payment.", format_usd(100.0)),
			};
			rsx! {
				AmountField {
					label: "Amount",
					entry: shown.entry.clone(),
					price: snapshot.price.map(|price| price.usd),
					oninput: move |text: String| {
						let price = wallet.snapshot.peek().price;
						form.write().type_in(&text, price);
					},
					onenter: move |_| create(wallet),
				}
				if shown.error.is_none() {
					p { class: "wallet-note", "{limit}" }
				}
				FormError { text: shown.error.clone() }
				div { class: "receive-buttons",
					button { class: "btn primary", disabled: making, onclick: move |_| create(wallet),
						if making {
							Spinner {}
						}
						"Create invoice"
					}
					if matches!(can, Lightning::Open { .. }) {
						button { class: "btn", disabled: making, onclick: move |_| create_open(wallet), "Any amount" }
						button { class: "btn", disabled: making, onclick: move |_| create_reusable(wallet), "Reusable code" }
					}
				}
			}
		},
	}
}

#[component]
fn OnChain() -> Element {
	let wallet = use_context::<WalletCtx>();
	// Someone who waits here sees the payment sooner than at the next regular look.
	use_future(move || async move {
		loop {
			sleep_ms(Duration::from_secs(30).as_millis() as u64).await;
			if let Some(handle) = wallet.handle() {
				handle.look_at_the_chain().await;
			}
		}
	});
	let address = wallet.receive.read().address.clone();
	match address {
		Some(Ok(address)) => rsx! {
			Shown {
				title: "Bitcoin address",
				code: "bitcoin:{address}",
				text: address,
				note: "Only send bitcoin to this address. It usually arrives after 10 to 60 minutes.",
			}
		},
		Some(Err(why)) => rsx! {
			FormError { text: why }
			button { class: "btn", onclick: move |_| show_on_chain(wallet), "Try again" }
		},
		None => rsx! {
			div { class: "receive-message", Spinner { large: true } }
		},
	}
}

/// A code to scan, its text and a way to copy it.
#[component]
fn Shown(title: String, code: String, text: String, note: &'static str, children: Element) -> Element {
	let short = if text.len() > 64 { truncate_id(&text, 16, 12) } else { text.clone() };
	rsx! {
		div { class: "receive-code",
			strong { "{title}" }
			Qr { value: code, label: "QR code: {title}" }
			span { class: "mono small", "{short}" }
			div { class: "receive-buttons",
				{children}
				CopyWide { value: text }
			}
			p { class: "wallet-note", "{note}" }
		}
	}
}

/// Says on itself that it copied. A clipboard that fails is told like everywhere else.
#[component]
fn CopyWide(value: String) -> Element {
	let mut ctx = use_context::<AppCtx>();
	let mut copied = use_signal(|| 0u32);
	let copy = move |_| {
		if !crate::platform::copy_text(&value) {
			ctx.tell(Side::Wallet, "Clipboard is not available", true);
			return;
		}
		copied += 1;
		let mine = copied();
		spawn(async move {
			sleep_ms(2_000).await;
			if copied() == mine {
				copied.set(0);
			}
		});
	};
	let (icon, label) = if copied() > 0 { ("check", "Copied!") } else { ("copy", "Copy") };
	rsx! {
		button { class: "btn primary", onclick: copy,
			Icon { name: icon, size: 15 }
			"{label}"
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::wallet::fixtures::{account, empty, price, running};
	use crate::wallet::receive::ReceiveForm;
	use wallet_engine::receive::{Invoice, ReceiveOptions};
	use wallet_engine::snapshot::WalletSnapshot;

	#[component]
	fn Probe(form: ReceiveForm, snapshot: WalletSnapshot) -> Element {
		use_context_provider(crate::wallet::fixtures::app);
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.state.set(running());
			wallet.snapshot.set(snapshot.clone());
			wallet.receive.set(form.clone());
			wallet
		});
		rsx! { ReceiveDialog {} }
	}

	fn page(form: ReceiveForm, snapshot: WalletSnapshot) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { form, snapshot });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	fn first() -> WalletSnapshot {
		WalletSnapshot { receive: ReceiveOptions::FirstPayment { max_sats: Some(100_000) }, ..empty() }
	}

	fn open() -> WalletSnapshot {
		WalletSnapshot { receive: ReceiveOptions::Channel { max_sats: 50_000 }, ..account() }
	}

	#[test]
	fn the_first_payment_needs_an_amount() {
		let html = page(ReceiveForm::new(price()), first());
		assert!(html.contains("$100.00 maximum") && html.contains("Create invoice"));
		assert!(!html.contains("Any amount") && !html.contains("Reusable code"));
	}

	#[test]
	fn an_account_can_ask_for_any_amount() {
		let html = page(ReceiveForm::new(price()), open());
		assert!(html.contains("up to $50.00") && html.contains("Any amount") && html.contains("Reusable code"));
		let mut form = ReceiveForm::new(price());
		form.start();
		assert_eq!(page(form, open()).matches("disabled").count(), 3);
	}

	#[test]
	fn an_invoice_is_shown_with_its_code() {
		let mut form = ReceiveForm::new(price());
		form.step = ReceiveStep::Invoice(Invoice { text: format!("lnbc1{}", "q".repeat(200)), sats: Some(12_500), first_payment: true });
		let html = page(form.clone(), first());
		assert!(html.contains("$12.50 (12,500 sats)") && html.contains("<svg class=\"qr\"") && html.contains("New invoice"));
		assert!(html.contains("opens your account"));
		form.step = ReceiveStep::Invoice(Invoice { text: "lnbc1".into(), sats: None, first_payment: false });
		assert!(page(form, open()).contains("Any amount"));
	}

	#[test]
	fn the_address_page_waits_for_its_address() {
		let mut form = ReceiveForm::new(price());
		form.on_chain = true;
		assert!(page(form.clone(), first()).contains("spinner"));
		form.address = Some(Ok("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into()));
		let html = page(form.clone(), first());
		assert!(html.contains("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4") && html.contains("class=\"qr\""));
		form.address = Some(Err("Check your connection.".into()));
		assert!(page(form, first()).contains("Try again"));
	}
}
