//! The dialog for sending.

use dioxus::html::HasFileData;
use dioxus::prelude::*;

use super::parts::{AmountField, FormError, Outcome, Rows, TxLink};
use crate::ui::widgets::{Field, Modal, Pill, Spinner, TextInput};
use crate::wallet::send::{
	both, choose_picture, drop_picture, kind_label, note, paste, review, review_rows, send, take_most, Picture, SendResult,
	SendStep,
};
use crate::wallet::WalletCtx;

#[component]
pub fn SendDialog() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut form = wallet.send;
	let snapshot = wallet.snapshot.read();
	let shown = form.read().clone();
	let error = shown.error.clone();
	let busy = shown.busy();
	let close = move || {
		if !form.peek().busy() {
			wallet.close_dialog();
		}
	};
	match &shown.step {
		SendStep::Form | SendStep::Reviewing => {
			let reviewing = shown.step == SendStep::Reviewing;
			let unreadable = shown.found.as_ref().and_then(|found| found.as_ref().err()).map(ToString::to_string);
			let to = shown.destination().cloned();
			let max = to.is_some().then(|| EventHandler::new(move |()| take_most(wallet)));
			rsx! {
				Modal {
					title: "Send",
					onclose: move |_| close(),
					footer: rsx! {
						button { class: "btn", onclick: move |_| close(), "Cancel" }
						button { class: "btn primary", disabled: reviewing, onclick: move |_| review(wallet),
							if reviewing {
								Spinner {}
							}
							"Continue"
						}
					},
					div {
						class: "send-to",
						ondragover: move |event| event.prevent_default(),
						ondrop: move |event| {
							event.prevent_default();
							if let Some(file) = event.files().first() {
								drop_picture(wallet, file.path());
							}
						},
						onpaste: move |_| paste(wallet, true),
						Field { label: "To",
						TextInput {
							value: shown.to.clone(),
							placeholder: "Invoice, offer or bitcoin address",
							mono: true,
							oninput: move |text: String| {
								let handle = wallet.handle();
								let Some(handle) = handle else { return };
								form.write().send_to(&text, |text| handle.destination(text));
							},
						}
						}
						div { class: "send-from",
							button { class: "btn sm", onclick: move |_| paste(wallet, false), "Paste" }
							button { class: "btn sm", onclick: move |_| choose_picture(wallet), "Choose a picture" }
							match shown.picture {
								Picture::None => rsx! {},
								Picture::Reading => rsx! {
									Spinner {}
									span { class: "muted small", "Looking for a QR code" }
								},
								Picture::Failed(error) => rsx! {
									FormError { text: error.to_string() }
								},
							}
						}
					}
					if let Some(to) = &to {
						div { class: "send-kind",
							Pill { tone: kind_label(to).1, "{kind_label(to).0}" }
							if let Some(note) = note(to, &snapshot) {
								span { class: "muted small", "{note}" }
							}
						}
					}
					FormError { text: unreadable }
					if let Some(sats) = shown.fixed_sats() {
						Rows { rows: vec![("Amount".to_string(), both(sats, snapshot.price))] }
					} else {
						AmountField {
							label: "Amount",
							entry: shown.entry.clone(),
							price: snapshot.price.map(|price| price.usd),
							oninput: move |text: String| {
								let price = wallet.snapshot.peek().price;
								form.write().type_in(&text, price);
							},
							onenter: move |_| review(wallet),
							onmax: max,
							max_label: "Send max",
						}
					}
					FormError { text: error }
				}
			}
		},
		SendStep::Check(checked) | SendStep::Sending(checked) => rsx! {
			Modal {
				title: "Check the payment",
				onclose: move |_| close(),
				footer: rsx! {
					button { class: "btn", disabled: busy, onclick: move |_| form.write().back(), "Back" }
					button { class: "btn primary", disabled: busy, onclick: move |_| send(wallet),
						if busy {
							Spinner {}
						}
						"Send"
					}
				},
				Rows { rows: review_rows(checked, snapshot.price) }
				p { class: "wallet-note", "Sent payments can't be taken back." }
			}
		},
		SendStep::Result { result, .. } => {
			let (icon, tone, title, text) = match result {
				SendResult::OnItsWay => (None, "", "Sending", "You can close this. The payment goes on, and History shows its result.".to_string()),
				SendResult::Sent(None) => (Some("check"), "success", "Sent", "The payment arrived.".to_string()),
				SendResult::Sent(Some(_)) => (
					Some("check"),
					"success",
					"Sent",
					"The bitcoin network confirms it next. That usually takes 10 to 60 minutes.".to_string(),
				),
				SendResult::NotSent(why) => (Some("x"), "danger", "Not sent", why.to_string()),
				SendResult::Unsure(why) => (Some("alert"), "warning", "Not certain", why.clone()),
			};
			let done = icon.is_some();
			rsx! {
				Modal {
					title: "Send",
					onclose: move |_| close(),
					footer: rsx! {
						button { class: if done { "btn primary" } else { "btn" }, onclick: move |_| close(), if done { "Done" } else { "Close" } }
					},
					Outcome { icon, tone, title, text }
					if let SendResult::Sent(Some(txid)) = result {
						TxLink { txid: txid.clone() }
					}
				}
			}
		},
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::wallet::fixtures::{account, price};
	use crate::wallet::scan::ScanError;
	use crate::wallet::send::SendForm;
	use wallet_engine::destination::{Destination, SendRefusal};
	use wallet_engine::wallet::{PaidFrom, SendReview};

	#[component]
	fn Probe(form: SendForm) -> Element {
		use_context_provider(crate::wallet::fixtures::app);
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.snapshot.set(account());
			wallet.send.set(form.clone());
			wallet
		});
		rsx! { SendDialog {} }
	}

	fn page(form: &SendForm) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { form: form.clone() });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	fn address(sats: Option<u64>) -> Destination {
		Destination::Onchain { address: "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into(), sats }
	}

	#[test]
	fn the_form_says_what_was_pasted() {
		let mut form = SendForm::new(price());
		let html = page(&form);
		assert!(html.contains("Invoice, offer or bitcoin address") && !html.contains("Send max"));
		form.send_to("x", |_| Ok(address(None)));
		let html = page(&form);
		assert!(html.contains("Bitcoin address") && html.contains("Lightning account") && html.contains("Send max"));
		form.send_to("x", |_| Ok(address(Some(700))));
		let html = page(&form);
		assert!(html.contains("$0.70 (700 sats)") && !html.contains("Send max"));
		form.send_to("x", |_| Err(SendRefusal::WrongNetwork));
		assert!(page(&form).contains("different bitcoin network"));
	}

	#[test]
	fn a_code_can_come_from_a_picture() {
		let mut form = SendForm::new(price());
		let html = page(&form);
		assert!(html.contains("Paste") && html.contains("Choose a picture") && !html.contains("Looking for a QR code"));
		form.look();
		assert!(page(&form).contains("Looking for a QR code"));
		form.looked(form.turn, Err(ScanError::NoCode), |_| Err(SendRefusal::Unreadable));
		assert!(page(&form).contains("No QR code was found in that image."));
	}

	#[test]
	fn nothing_is_sent_without_the_check_step() {
		let mut form = SendForm::new(price());
		form.send_to("x", |_| Ok(address(None)));
		form.type_in("10", price());
		form.review(&account());
		assert_eq!(page(&form).matches("disabled").count(), 1, "Continue waits for the engine");
		form.reviewed(form.turn, Ok(SendReview { to: address(None), msat: 10_000_000, from: PaidFrom::Channel, fee_msat: 300_000, from_usd: 0.0 }));
		let html = page(&form);
		assert!(html.contains("Check the payment") && html.contains("$10.00 (10,000 sats)") && html.contains("be taken back"));
		form.confirm();
		assert_eq!(page(&form).matches("disabled").count(), 2);
		form.sent(Ok("aa".into()));
		assert!(page(&form).contains("Sending"));
	}

	#[test]
	fn a_transaction_can_be_looked_up() {
		let mut form = SendForm::new(price());
		form.step = SendStep::Result { payment_id: Some("aa".into()), result: SendResult::Sent(Some("e1".repeat(32))) };
		assert!(page(&form).contains(&format!("https://mempool.space/tx/{}", "e1".repeat(32))));
		form.step = SendStep::Result { payment_id: Some("aa".into()), result: SendResult::Sent(None) };
		assert!(!page(&form).contains("mempool.space"));
	}
}
