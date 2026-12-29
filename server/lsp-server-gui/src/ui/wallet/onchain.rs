//! The on-chain card and the dialogs behind its buttons.

use dioxus::prelude::*;
use wallet_engine::engine::Phase;

use super::parts::{FormError, Rows};
use crate::ui::widgets::{Icon, Modal, Spinner};
use crate::wallet::onchain::{confirm, rows, shown, Row};
use crate::wallet::send::both;
use crate::wallet::{amount, WalletCtx, WalletDialog, WalletState};

#[component]
pub fn OnchainCard() -> Element {
	let wallet = use_context::<WalletCtx>();
	let snapshot = wallet.snapshot.read();
	let rows = rows(&snapshot, &wallet.records.read().payments);
	if !shown(&snapshot, &rows) {
		return rsx! {};
	}
	rsx! {
		section { class: "card onchain",
			div { class: "onchain-head",
				strong { "On-chain account" }
				strong { "{amount(snapshot.onchain.total_sats, snapshot.price)}" }
			}
			for (index, row) in rows.into_iter().enumerate() {
				OnchainRow { key: "{index}", row }
			}
		}
	}
}

#[component]
pub fn OnchainRow(row: Row) -> Element {
	let wallet = use_context::<WalletCtx>();
	let price = wallet.snapshot.read().price;
	let online = *wallet.state.read() == WalletState::Open(Phase::Running);
	let sign = match (row.leaves, row.waits) {
		(true, _) => "-",
		(false, true) => "+",
		(false, false) => "",
	};
	let mut details = Vec::new();
	if row.sats > 0 {
		details.push(format!("{sign}{}", amount(row.sats, price)));
	}
	match row.progress {
		Some((so_far, needed)) => details.push(format!("{so_far}/{needed} confirmations")),
		None if row.waits && row.note.is_none() => details.push("waiting for confirmation".into()),
		None => {},
	}
	let details = details.join(" · ");
	rsx! {
		div { class: "onchain-row",
			if row.waits {
				Ring { progress: row.progress }
			}
			div { class: "onchain-text",
				span { "{row.title}" }
				if !details.is_empty() {
					span { class: "muted small", "{details}" }
				}
				if let Some(note) = &row.note {
					span { class: "muted small", "{note}" }
				}
			}
			if let Some(txid) = &row.txid {
				a {
					class: "icon-btn",
					href: "https://mempool.space/tx/{txid}",
					target: "_blank",
					rel: "noopener noreferrer",
					title: "Open in browser",
					"aria-label": "Open in browser",
					Icon { name: "external", size: 15 }
				}
			}
			if let Some((label, dialog)) = row.action.clone() {
				button { class: "btn sm", disabled: !online, onclick: move |_| ask_for(wallet, &dialog), "{label}" }
			}
		}
	}
}

/// A close first asks the wallet what it would bring.
fn ask_for(wallet: WalletCtx, dialog: &WalletDialog) {
	match dialog {
		WalletDialog::CloseAccount => crate::wallet::close::ask(wallet),
		other => wallet.ask_for(other.clone()),
	}
}

/// Fills up with every confirmation. Before the first one it turns.
#[component]
fn Ring(progress: Option<(u32, u32)>) -> Element {
	const AROUND: f64 = 2.0 * std::f64::consts::PI * 8.0;
	match progress {
		Some((so_far, needed)) if so_far > 0 => {
			let filled = AROUND * f64::from(so_far) / f64::from(needed.max(1));
			rsx! {
				svg { class: "ring", view_box: "0 0 20 20", "aria-hidden": "true",
					circle { cx: "10", cy: "10", r: "8" }
					circle { class: "filled", cx: "10", cy: "10", r: "8", stroke_dasharray: "{filled} {AROUND}", transform: "rotate(-90 10 10)" }
				}
			}
		},
		_ => rsx! { Spinner {} },
	}
}

#[component]
pub fn OnchainDialog(dialog: WalletDialog) -> Element {
	let wallet = use_context::<WalletCtx>();
	let form = wallet.confirm.read().clone();
	let price = wallet.snapshot.read().price;
	let busy = form.busy;
	let close = move || {
		if !wallet.confirm.peek().busy {
			wallet.close_dialog();
		}
	};
	let row = |label: &str, value: String| (label.to_string(), value);
	let (title, no, yes) = match &dialog {
		WalletDialog::Move { .. } => ("Move to your Lightning account?", "Cancel", "Move"),
		WalletDialog::OpenAccount { .. } => ("Open account", "Cancel", "Open account"),
		WalletDialog::CancelOpening => ("Cancel opening the account?", "Not now", "Cancel opening"),
		_ => ("Speed up the close", "Not now", "Open mempool.space"),
	};
	let body = match &dialog {
		WalletDialog::Move { sats } => rsx! {
			Rows { rows: vec![row("Amount", both(*sats, price))] }
			p { "This moves all of your on-chain bitcoin. The network fee comes out of it." }
		},
		WalletDialog::OpenAccount { sats, fee_sats, high_fee } => rsx! {
			Rows {
				rows: vec![
					row("From on-chain account", both(*sats, price)),
					row("Estimated network fee", amount(*fee_sats, price)),
					row("Ready in", "Usually under an hour".into()),
				],
			}
			if *high_fee {
				div { class: "notice warning",
					Icon { name: "alert", size: 18 }
					span { "Network fees are currently high relative to your balance. You may want to wait for lower fees." }
				}
			}
			p { "This uses all of your on-chain bitcoin. It can't be cancelled or sped up once sent." }
			p { "You can close the app while the opening transaction confirms. Check Home for progress when you return." }
			p { "Once the account opens, you can send over Lightning. Receiving payments and using BTC → USD may take longer to become available." }
		},
		WalletDialog::CancelOpening => rsx! {
			p { "The opening transaction hasn't been found on the bitcoin network. The app checks again before it cancels. If that works, your bitcoin stays in your on-chain account." }
		},
		_ => rsx! {
			p { "mempool.space can get your close confirmed sooner for an extra fee. On the page that opens, choose Accelerate and follow the steps." }
		},
	};
	rsx! {
		Modal {
			title,
			onclose: move |_| close(),
			footer: rsx! {
				button { class: "btn", disabled: busy, onclick: move |_| close(), "{no}" }
				if let WalletDialog::SpeedUp { txid } = &dialog {
					a {
						class: "btn primary",
						href: "https://mempool.space/tx/{txid}",
						target: "_blank",
						rel: "noopener noreferrer",
						onclick: move |_| close(),
						"{yes}"
					}
				} else {
					button { class: "btn primary", disabled: busy, onclick: move |_| confirm(wallet),
						if busy {
							Spinner {}
						}
						"{yes}"
					}
				}
			},
			div { class: "onchain-dialog", {body} }
			FormError { text: form.error.clone() }
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::wallet::fixtures::{account, only_onchain, payment, running};
	use crate::wallet::onchain::Confirm;
	use crate::wallet::Records;
	use wallet_engine::wallet::OpenOffer;
	use wallet_engine::snapshot::WalletSnapshot;
	use wallet_engine::store::payments::Payment;

	#[component]
	fn Probe(snapshot: WalletSnapshot, payments: Vec<Payment>, dialog: Option<WalletDialog>, form: Confirm) -> Element {
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.snapshot.set(snapshot.clone());
			wallet.records.set(Records { payments: payments.clone(), ..Records::default() });
			wallet.confirm.set(form.clone());
			wallet
		});
		rsx! {
			OnchainCard {}
			if let Some(dialog) = dialog {
				OnchainDialog { dialog }
			}
		}
	}

	fn page(snapshot: WalletSnapshot, payments: Vec<Payment>, dialog: Option<WalletDialog>, form: Confirm) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { snapshot, payments, dialog, form });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn a_deposit_shows_its_amount_and_confirmations() {
		let mut deposit = payment("onchain", "pending", Some("e1e1"));
		(deposit.direction, deposit.height) = ("received".into(), Some(901));
		let snapshot = WalletSnapshot { height: 901, ..only_onchain(1_000) };
		let html = page(snapshot, vec![deposit], None, Confirm::default());
		assert!(html.contains("+$1.00 · 1/3 confirmations") && html.contains("mempool.space/tx/e1e1"), "{html}");
	}

	#[test]
	fn money_moves_only_while_the_wallet_is_online() {
		#[component]
		fn Card(state: WalletState) -> Element {
			use_context_provider(|| {
				let mut wallet = WalletCtx::new();
				let open_offer = OpenOffer::Available { sats: 50_000, fee_sats: 300, high_fee: false };
				wallet.snapshot.set(WalletSnapshot { open_offer, ..only_onchain(50_000) });
				wallet.state.set(state.clone());
				wallet
			});
			rsx! { OnchainCard {} }
		}
		let off = |state| {
			let mut dom = VirtualDom::new_with_props(Card, CardProps { state });
			dom.rebuild_in_place();
			let html = dioxus_ssr::render(&dom);
			assert!(html.contains("Open account"), "{html}");
			html.contains("disabled")
		};
		assert!(!off(running()));
		assert!(off(WalletState::Open(Phase::Retrying { reason: "x".into(), local: false, seconds: 8 })));
	}

	#[test]
	fn a_wallet_with_only_an_account_has_no_card() {
		assert!(!page(account(), Vec::new(), None, Confirm::default()).contains("On-chain account"));
	}

	#[test]
	fn opening_an_account_warns_about_a_high_fee() {
		let dialog = |high_fee| Some(WalletDialog::OpenAccount { sats: 50_000, fee_sats: 2_000, high_fee });
		let html = page(account(), Vec::new(), dialog(true), Confirm::default());
		assert!(html.contains("$50.00 (50,000 sats)") && html.contains("$2.00") && html.contains("currently high"));
		assert!(!page(account(), Vec::new(), dialog(false), Confirm::default()).contains("currently high"));
	}

	#[test]
	fn a_running_request_turns_both_buttons_off() {
		let form = Confirm { busy: true, error: None };
		let html = page(account(), Vec::new(), Some(WalletDialog::CancelOpening), form);
		assert_eq!(html.matches("disabled").count(), 2);
	}

	#[test]
	fn speeding_up_leads_to_the_browser() {
		let html = page(account(), Vec::new(), Some(WalletDialog::SpeedUp { txid: "c1c1".into() }), Confirm::default());
		assert!(html.contains("href=\"https://mempool.space/tx/c1c1\"") && html.contains("Accelerate"));
	}
}
