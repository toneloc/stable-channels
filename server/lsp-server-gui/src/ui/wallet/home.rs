//! The wallet's Home page.

use dioxus::prelude::*;
use wallet_engine::engine::Phase;
use wallet_engine::money::Side as TradeSide;

use super::bar::BalanceBar;
use super::chart::PriceCard;
use super::onchain::OnchainCard;
use crate::ui::widgets::{Icon, Pill};
use crate::wallet::backup::needs_backup;
use crate::wallet::home::{balance, buttons};
use crate::wallet::settings::Setting;
use crate::wallet::{broken_text, wallet_dot, WalletCtx, WalletDialog, WalletState};

#[component]
pub fn Home() -> Element {
	let wallet = use_context::<WalletCtx>();
	let state = wallet.state.read();
	let waiting = match &*state {
		WalletState::Open(Phase::Retrying { local, seconds, .. }) => Some((*local, *seconds)),
		_ => None,
	};
	rsx! {
		if let Some((local, seconds)) = waiting {
			div { class: "notice warning",
				Icon { name: "alert", size: 18 }
				span {
					if local {
						"The wallet can't open its data. Check that this computer's disk has free space."
					} else {
						"The wallet can't reach the bitcoin network. Check your internet connection."
					}
					" Your bitcoin is safe, and the wallet tries again every {seconds} seconds."
				}
			}
		}
		if let WalletState::Open(Phase::Broken { why, .. }) = &*state {
			div { class: "notice warning",
				Icon { name: "alert", size: 18 }
				span { "{broken_text(*why)}. Your bitcoin is safe." }
			}
		}
		Balance {}
		if needs_backup(&wallet.snapshot.read()) {
			div { class: "notice warning",
				Icon { name: "key", size: 18 }
				div { class: "stack tight",
					strong { "Back up your recovery phrase" }
					span { "If this computer breaks, only these words bring your money back." }
				}
				button { class: "btn sm", onclick: move |_| wallet.open_setting(Some(Setting::Backup)), "Back up" }
			}
		}
		BalanceBar {}
		OnchainCard {}
		Actions {}
		PriceCard {}
	}
}

#[component]
fn Balance() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut in_btc = wallet.in_btc;
	let snapshot = wallet.snapshot.read();
	let dot = wallet_dot(&wallet.state.read(), &snapshot);
	let shown = balance(&snapshot, in_btc());
	let arrived = *wallet.arrived.read();
	rsx! {
		section { class: "wallet-balance",
			div { class: "wallet-balance-head",
				span { class: "muted", "Total balance" }
				Pill { tone: dot.tone, "{dot.label}" }
			}
			button {
				// A new key draws it again, which starts the animation again.
				key: "{arrived}",
				class: if arrived > 0 { "wallet-balance-value flash" } else { "wallet-balance-value" },
				title: "Switch between dollars and bitcoin",
				onclick: move |_| in_btc.toggle(),
				strong { "{shown.big}" }
				span { "{shown.small}" }
			}
		}
	}
}

#[component]
fn Actions() -> Element {
	let wallet = use_context::<WalletCtx>();
	let on = buttons(&wallet.state.read(), &wallet.snapshot.read());
	let trade = |side| WalletDialog::Trade { side, cents: None };
	let actions = [
		("Send", "arrow-up", "send", on.send, WalletDialog::Send),
		("Receive", "arrow-down", "receive", on.receive, WalletDialog::Receive),
		("USD → BTC", "arrow-up-right", "buy", on.buy, trade(TradeSide::Buy)),
		("BTC → USD", "arrow-down-right", "sell", on.sell, trade(TradeSide::Sell)),
	];
	rsx! {
		if let Some(note) = on.note {
			p { class: "wallet-note", "{note}" }
		}
		div { class: "wallet-actions",
			for (label, icon, class, on, dialog) in actions {
				button {
					key: "{label}",
					class: "wallet-action {class}",
					disabled: !on,
					onclick: move |_| wallet.ask_for(dialog.clone()),
					Icon { name: icon, size: 18 }
					"{label}"
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use super::*;
	use crate::state::AppCtx;
	use crate::state::{Connection, Forms, Nav, Prefs};
	use crate::wallet::fixtures::{account, empty, running};
	use wallet_engine::snapshot::WalletSnapshot;

	thread_local! {
		static WALLET: Cell<Option<WalletCtx>> = const { Cell::new(None) };
	}

	#[component]
	fn Probe(snapshot: WalletSnapshot) -> Element {
		use_context_provider(|| AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false));
		let wallet = use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.state.set(running());
			wallet.snapshot.set(snapshot.clone());
			wallet
		});
		WALLET.with(|cell| cell.set(Some(wallet)));
		rsx! { Home {} }
	}

	fn home(snapshot: WalletSnapshot) -> (VirtualDom, WalletCtx) {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { snapshot });
		dom.rebuild_in_place();
		(dom, WALLET.with(|cell| cell.get()).unwrap())
	}

	fn off(html: &str, class: &str) -> bool {
		let button = html.split("<button").find(|part| part.contains(&format!("wallet-action {class}"))).expect(class);
		button.split('>').next().unwrap().contains("disabled")
	}

	#[test]
	fn the_buttons_of_an_empty_wallet_lead_to_receive() {
		let (dom, _) = home(empty());
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("$0.00") && html.contains("Receive funds to get started."));
		assert_eq!(["send", "receive", "buy", "sell"].map(|class| off(&html, class)), [true, false, true, true]);
	}

	#[test]
	fn the_bar_shows_both_sides_and_an_empty_one_leads_to_receive() {
		let html = dioxus_ssr::render(&home(account()).0);
		assert!(html.contains("--at: 0.6;") && html.contains("60% USD · 40% BTC"));
		assert!(html.contains("$60.00") && html.contains("$40.00"));
		let slider = html.split("<input").nth(1).unwrap().split('>').next().unwrap();
		assert!(!slider.contains("disabled"));
		let html = dioxus_ssr::render(&home(empty()).0);
		assert!(html.contains("balance-bar unfilled") && !html.contains("<input"));
		let waiting = WalletSnapshot { open_trade: Some(crate::wallet::fixtures::trade("sent")), ..account() };
		let html = dioxus_ssr::render(&home(waiting).0);
		assert!(html.split("<input").nth(1).unwrap().split('>').next().unwrap().contains("disabled"));
	}

	#[test]
	fn the_balance_can_be_shown_in_bitcoin() {
		let (mut dom, wallet) = home(account());
		assert!(dioxus_ssr::render(&dom).contains("<strong>$100.00</strong>"));
		dom.in_scope(ScopeId::ROOT, || {
			let mut in_btc = wallet.in_btc;
			in_btc.set(true);
		});
		dom.render_immediate_to_vec();
		assert!(dioxus_ssr::render(&dom).contains("<strong>0.00 100 000 BTC</strong>"));
	}
}
