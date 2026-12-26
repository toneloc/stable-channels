//! The Lightning account, and closing it.

use dioxus::prelude::*;
use wallet_engine::engine::Phase;
use wallet_engine::wallet::ClosingStep;

use super::Fact;
use crate::ui::wallet::onchain::OnchainRow;
use crate::ui::wallet::parts::{FormError, Rows};
use crate::ui::widgets::{Field, Icon, IdCopy, Modal, Pill, Spinner, TextInput};
use crate::wallet::close::{ask, close, Step, PHRASE};
use crate::wallet::home::btc_text;
use crate::wallet::onchain::{closing, opening, time_for};
use crate::wallet::send::both;
use crate::wallet::{WalletCtx, WalletState};

#[component]
pub fn Account() -> Element {
	let wallet = use_context::<WalletCtx>();
	let snapshot = wallet.snapshot.read();
	let online = *wallet.state.read() == WalletState::Open(Phase::Running);
	let closing_row = closing(&snapshot);
	let opens = opening(&snapshot);
	// Until the node has dropped the account, a close that got stuck can be done alone.
	let asked = snapshot.closing.as_ref().is_some_and(|closing| closing.step == ClosingStep::Asked);
	let Some(account) = snapshot.channel.clone().filter(|_| closing_row.is_none()) else {
		return match closing_row {
			Some(row) => rsx! {
				section { class: "card onchain", OnchainRow { row } }
				if asked {
					button { class: "btn ghost danger", disabled: !online, onclick: move |_| ask(wallet), "Close without the provider" }
				}
			},
			None if opens.is_some() => rsx! {
				section { class: "card onchain",
					for row in opens {
						OnchainRow { row }
					}
				}
			},
			None => rsx! {
				section { class: "card setting-empty",
					strong { "No account open yet" }
					p { "Receive funds to get started." }
				}
			},
		};
	};
	let (tone, status) = match (online && account.usable, account.ready) {
		(true, _) => ("success", "Ready"),
		(false, true) => ("warning", "Offline"),
		(false, false) => ("warning", "Opening"),
	};
	let own = account.usd_sats + account.btc_sats;
	let provider = account.capacity_sats.saturating_sub(own);
	let part = own as f64 / account.capacity_sats.max(1) as f64 * 100.0;
	rsx! {
		section { class: "card facts",
			Fact { name: "Status", Pill { tone, "{status}" } }
			Fact { name: "Capacity", "{btc_text(account.capacity_sats)}" }
			div { class: "sides", "aria-hidden": "true", i { style: "width: {part:.1}%" } }
			Fact { name: "Your side", "{btc_text(own)}" }
			Fact { name: "Provider's side", "{btc_text(provider)}" }
			Fact { name: "You can send", "{btc_text(account.spendable_sats)}" }
			Fact { name: "You can receive", "{btc_text(account.receivable_sats)}" }
			if account.reserve_sats > 0 {
				Fact { name: "Reserve", "{btc_text(account.reserve_sats)}" }
			}
			Fact { name: "Account ID", IdCopy { value: account.channel_id.clone() } }
			if let Some(funding) = &account.funding {
				Fact { name: "Opening transaction",
					IdCopy { value: funding.txid.clone(), head: 6, tail: 6 }
					a {
						class: "icon-btn",
						href: "https://mempool.space/tx/{funding.txid}",
						target: "_blank",
						rel: "noopener noreferrer",
						title: "Open in browser",
						"aria-label": "Open in browser",
						Icon { name: "external", size: 15 }
					}
				}
			}
		}
		p { class: "wallet-note",
			"The reserve and a small amount for network fees stay in the account until it closes."
		}
		button { class: "btn danger", disabled: !online, onclick: move |_| ask(wallet), "Close account" }
		if !online {
			p { class: "wallet-note", "The wallet has to be online to close the account." }
		}
	}
}

#[component]
pub fn CloseDialog() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut signal = wallet.close;
	let form = signal.read().clone();
	let snapshot = wallet.snapshot.read();
	let usd = snapshot.channel.as_ref().map_or(0.0, |channel| channel.usd);
	let price = snapshot.price;
	let busy = form.busy;
	let leave = move || {
		if !wallet.close.peek().busy {
			wallet.close_dialog();
		}
	};
	let dollars = rsx! {
		if usd > 0.0 {
			p { "Your {crate::format::format_usd(usd)} become bitcoin too, so their value is no longer kept steady." }
		}
	};
	let row = |label: &str, value: String| (label.to_string(), value);
	let (title, yes, body) = match &form.step {
		Step::Looking => ("Close account", "", rsx! { div { class: "row", Spinner {} span { class: "muted", "Checking your account" } } }),
		Step::Refused => ("Close account", "", rsx! {}),
		Step::Together(review) => (
			"Close account?",
			"Close account",
			rsx! {
				Rows {
					rows: vec![
						row("To your on-chain account", both(review.sats, price)),
						row("Network fee", "Comes out of it".into()),
						row("Ready in", "Usually about an hour".into()),
					],
				}
				p { "This closes the account together with your provider and returns your bitcoin to your on-chain account after confirmation." }
				{dollars}
			},
		),
		Step::Alone(review) => {
			let time = review.lock_blocks.map_or("a day".into(), |blocks| time_for(blocks.into()));
			(
				"Close without the provider?",
				"Close without the provider",
				rsx! {
					Rows {
						rows: vec![
							row("To your on-chain account", both(review.sats, price)),
							row("Network fee", "Comes out of it".into()),
							row("Locked for", format!("About {time}")),
						],
					}
					p { "Your provider can't help right now. If you can wait, try again later. Closing together is faster and costs less." }
					p { "Your bitcoin moves to your on-chain account when the lock ends." }
					{dollars}
					div { class: "notice warning",
						Icon { name: "alert", size: 18 }
						span { "Do not remove the app or its data until the money arrives. The app needs its data to claim it." }
					}
					div { class: "notice warning",
						Icon { name: "alert", size: 18 }
						span { "If this computer was restored from a backup, wait until your provider is back. Closing with old data can lose all the money in the account." }
					}
					Field { label: "Type {PHRASE} to confirm",
						TextInput { value: form.typed.clone(), disabled: busy, oninput: move |text| signal.write().typed = text }
					}
				},
			)
		},
	};
	let may_close = form.may_close();
	rsx! {
		Modal {
			title,
			onclose: move |_| leave(),
			footer: rsx! {
				button { class: "btn", disabled: busy, onclick: move |_| leave(), if yes.is_empty() { "Close" } else { "Cancel" } }
				if form.stuck {
					button { class: "btn", disabled: busy, onclick: move |_| signal.write().go_alone(), "Close without the provider" }
				}
				if !yes.is_empty() {
					button { class: "btn danger", disabled: !may_close, onclick: move |_| close(wallet),
						if busy {
							Spinner {}
						}
						if form.stuck { "Try again" } else { "{yes}" }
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
	use crate::wallet::close::CloseForm;
	use crate::wallet::fixtures::{account, close_review, empty, running};
	use wallet_engine::snapshot::WalletSnapshot;
	use wallet_engine::wallet::{CloseRefusal, Closing, Opening};

	#[component]
	fn Probe(snapshot: WalletSnapshot, state: WalletState, form: Option<CloseForm>) -> Element {
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.snapshot.set(snapshot.clone());
			wallet.state.set(state.clone());
			wallet.close.set(form.clone().unwrap_or_default());
			wallet
		});
		if form.is_some() { rsx! { CloseDialog {} } } else { rsx! { Account {} } }
	}

	fn draw(snapshot: WalletSnapshot, state: WalletState, form: Option<CloseForm>) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { snapshot, state, form });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	fn dialog(change: impl Fn(&mut CloseForm)) -> String {
		let mut form = CloseForm::default();
		change(&mut form);
		draw(account(), running(), Some(form))
	}

	#[test]
	fn the_page_shows_both_sides_and_the_close_button() {
		let html = draw(account(), running(), None);
		for text in ["Ready", "0.00 150 000 BTC", "0.00 100 000 BTC", "0.00 050 000 BTC", "0.00 099 000 BTC", "width: 66.7%", "mempool.space/tx/f1f1"] {
			assert!(html.contains(text), "{text}: {html}");
		}
		assert!(html.contains("Close account") && !html.contains("disabled"));
		let html = draw(account(), WalletState::Open(Phase::Starting), None);
		assert!(html.contains("has to be online") && html.contains("disabled") && html.contains("Offline"));
		assert!(draw(empty(), running(), None).contains("No account open yet"));
	}

	#[test]
	fn while_it_opens_the_page_says_so() {
		let opening = |can_close| {
			let opening = Opening { sats: 50_000, txid: None, confirmations: 900, confirmations_needed: Some(3), can_cancel: false, can_close };
			draw(WalletSnapshot { opening: Some(opening), ..empty() }, running(), None)
		};
		let html = opening(false);
		assert!(html.contains("Opening your Lightning account") && !html.contains("No account open yet"));
		assert!(!html.contains("<button"), "{html}");
		let html = opening(true);
		assert!(html.contains("has not finished") && html.contains(">Close<"), "{html}");
	}

	#[test]
	fn while_it_closes_the_page_says_so() {
		let closing = |step| WalletSnapshot { closing: Some(Closing { sats: 100_000, step, txid: None, slow: false }), ..account() };
		let html = draw(closing(ClosingStep::Asked), running(), None);
		assert!(html.contains("Closing your account") && html.contains("Close without the provider"));
		assert!(!html.contains("Capacity"));
		let html = draw(closing(ClosingStep::Confirming { confirmations: 2 }), running(), None);
		assert!(html.contains("2/6 confirmations") && !html.contains("without the provider"));
	}

	#[test]
	fn the_dialog_follows_the_steps() {
		let html = dialog(|_| {});
		assert!(html.contains("Checking your account") && !html.contains("btn danger"));
		let html = dialog(|form| form.reviewed(Err(CloseRefusal::NotConfirmed)));
		assert!(html.contains("still being confirmed") && !html.contains("btn danger"));
		let html = dialog(|form| form.reviewed(Ok(close_review(false))));
		assert!(html.contains("Close account?") && html.contains("$100.00") && html.contains("no longer kept steady"));
		assert!(!html.contains("Close without the provider"), "only after the provider said no");
		let html = dialog(|form| {
			form.reviewed(Ok(close_review(false)));
			form.start();
			form.refused(CloseRefusal::NotAgreed);
		});
		assert!(html.contains("Try again") && html.contains("Close without the provider"));
		let html = dialog(|form| form.reviewed(Ok(close_review(true))));
		assert!(html.contains("Type FORCE CLOSE to confirm") && html.contains("About 1 day") && html.contains("disabled"));
		assert!(html.contains("Do not remove the app or its data"));
		assert!(html.contains("restored from a backup") && html.contains("lose all"), "an old copy loses the money");
	}
}
