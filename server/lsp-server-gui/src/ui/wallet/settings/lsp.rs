//! The provider of the wallet's account.

use dioxus::prelude::*;
use wallet_engine::engine::Phase;

use super::Fact;
use crate::state::AppCtx;
use crate::ui::wallet::parts::FormError;
use crate::ui::widgets::{CopyBtn, Field, Icon, Modal, Pill, Spinner, TextInput};
use crate::wallet::lsp::{back_to_standard, blocked, managed, switch, LspForm, Provider};
use crate::wallet::{WalletCtx, WalletState};

#[component]
pub fn Lsp() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let mut form = wallet.lsp;
	use_drop(move || form.write().changed = false);
	let online = *wallet.state.read() == WalletState::Open(Phase::Running);
	let snapshot = wallet.snapshot.read();
	let state = form.read().clone();
	let now = wallet.provider.read().clone();
	let is_own = now.as_ref().is_some_and(|now| now.is_own);
	let connection = if snapshot.lsp_connected { ("success", "Connected") } else { ("warning", "Offline") };
	rsx! {
		section { class: "card facts",
			Fact { name: "Connection", Pill { tone: connection.0, "{connection.1}" } }
			if let Some(Provider { address, node_id, .. }) = now {
				Fact { name: "LSP address",
					if is_own {
						Pill { tone: "info", "Custom" }
					}
					span { class: "break", "{address}" }
				}
				Fact { name: "Node ID", CopyBtn { value: node_id.clone() } }
				p { class: "mono break", "{node_id}" }
			}
		}
		if is_own {
			p { class: "wallet-note left", {OWN_LSP} }
		}
		if state.changed && online {
			div { class: "notice success", role: "status", Icon { name: "check", size: 18 } span { "LSP updated successfully." } }
		}
		if let Some(why) = blocked(&snapshot) {
			div { class: "notice warning", Icon { name: "alert", size: 18 } span { "{why}" } }
		} else {
			button {
				class: "btn primary",
				disabled: !online || state.busy,
				onclick: move |_| form.set(LspForm { open: true, ..LspForm::default() }),
				"Switch LSP"
			}
			if is_own {
				button { class: "btn", disabled: !online || state.busy, onclick: move |_| back_to_standard(ctx, wallet),
					if state.busy && !state.open {
						Spinner {}
					}
					"Back to Stable Channels"
				}
			}
			if !online {
				p { class: "wallet-note", "Reconnect to switch your LSP." }
			}
		}
		if !state.open {
			FormError { text: state.error.clone() }
		}
		if state.open {
			SwitchDialog {}
		}
	}
}

const OWN_LSP: &str = "With an LSP of your choice, your recovery phrase alone may not bring back the money in your Lightning account. Write this LSP down too, and keep the data on this computer safe.";

#[component]
fn SwitchDialog() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let mut form = wallet.lsp;
	let state = form.read().clone();
	let busy = state.busy;
	let mut close = move || {
		if !form.peek().busy {
			form.set(LspForm::default());
		}
	};
	rsx! {
		Modal {
			title: "Switch LSP",
			onclose: move |_| close(),
			footer: rsx! {
				button { class: "btn", disabled: busy, onclick: move |_| close(), "Cancel" }
				button { class: "btn primary", disabled: busy || state.node_id.trim().is_empty(), onclick: move |_| switch(ctx, wallet),
					if busy {
						Spinner {}
						"Checking the LSP"
					} else {
						"Save"
					}
				}
			},
			div { class: "stack",
				p { "Enter the details of a compatible Lightning Service Provider. Your wallet will restart to use it." }
				Field { label: "Node ID",
					TextInput {
						value: state.node_id.clone(),
						mono: true,
						disabled: busy,
						placeholder: "02... or 03... (66 characters)",
						oninput: move |text| {
							let mut form = form.write();
							(form.node_id, form.error) = (text, None);
						},
					}
				}
				Field { label: "Address",
					TextInput {
						value: state.address.clone(),
						mono: true,
						disabled: busy,
						placeholder: "domain.com:9735",
						oninput: move |text| {
							let mut form = form.write();
							(form.address, form.error) = (text, None);
						},
					}
				}
				if let Some(uri) = managed(ctx) {
					button {
						class: "btn sm",
						disabled: busy,
						onclick: move |_| {
							let (node_id, address) = uri.split_once('@').unwrap_or((&uri, ""));
							let mut form = form.write();
							(form.node_id, form.address, form.error) = (node_id.into(), address.into(), None);
						},
						"Use the LSP you manage"
					}
				}
				p { class: "muted small", {OWN_LSP} }
				FormError { text: state.error.clone() }
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::wallet::fixtures::{account, app, empty, running};
	use wallet_engine::snapshot::WalletSnapshot;

	#[component]
	fn Probe(snapshot: WalletSnapshot, state: WalletState, form: LspForm) -> Element {
		use_context_provider(app);
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.snapshot.set(snapshot.clone());
			wallet.state.set(state.clone());
			wallet.lsp.set(form.clone());
			wallet.provider.set(Some(crate::wallet::fixtures::provider(form.address.starts_with("a."))));
			wallet
		});
		rsx! { Lsp {} }
	}

	fn draw(snapshot: WalletSnapshot, state: WalletState, form: LspForm) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { snapshot, state, form });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn each_state_has_its_words() {
		let html = draw(account(), running(), LspForm::default());
		assert!(html.contains("Connected") && html.contains("Close your account before switching") && !html.contains("Switch LSP"));
		let html = draw(empty(), running(), LspForm::default());
		assert!(html.contains("Switch LSP") && !html.contains("disabled") && !html.contains("Back to Stable Channels"));
		assert!(html.contains("lsp.example.com:9735") && !html.contains("Custom"));
		let own = draw(empty(), running(), LspForm { address: "a.".into(), ..Default::default() });
		assert!(own.contains("Custom") && own.contains("Back to Stable Channels") && own.contains("may not bring back"));
		let html = draw(empty(), WalletState::Open(Phase::Starting), LspForm::default());
		assert!(html.contains("disabled") && html.contains("Reconnect to switch"));
		assert!(draw(empty(), running(), LspForm { changed: true, ..Default::default() }).contains("LSP updated"));
	}

	#[test]
	fn the_dialog_keeps_the_fields_and_waits() {
		let form = LspForm { open: true, node_id: "02ab".into(), address: "a.example.com:1".into(), ..Default::default() };
		let html = draw(empty(), running(), LspForm { error: Some("No answer".into()), ..form.clone() });
		assert!(html.contains("02ab") && html.contains("a.example.com:1") && html.contains("No answer"));
		assert_eq!(html.matches("No answer").count(), 1);
		assert!(draw(empty(), running(), LspForm { busy: true, ..form }).contains("Checking the LSP"));
	}
}
