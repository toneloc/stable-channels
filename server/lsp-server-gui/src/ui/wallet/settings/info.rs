//! Settings pages that mostly show something.

use dioxus::prelude::*;

use super::Fact;
use crate::state::{AppCtx, Theme};
use crate::ui::widgets::{CopyBtn, Icon, IdCopy, Pill};
use crate::wallet::settings::Position as Facts;
use crate::wallet::{wallet_dot, WalletCtx};

#[component]
pub fn Position() -> Element {
	let wallet = use_context::<WalletCtx>();
	let lsp = wallet.provider.read().as_ref().map(|lsp| lsp.node_id.clone());
	let facts = Facts::of(&wallet.snapshot.read());
	let Some(facts) = facts else {
		return rsx! {
			section { class: "card setting-empty",
				strong { "No stable position active" }
				p { "Trade BTC to USD to create a stable position." }
			}
		};
	};
	let tone = if facts.is_off { "warning" } else { "success" };
	rsx! {
		section { class: "card facts",
			Fact { name: "Dollar target", "{facts.target}" }
			Fact { name: "Bitcoin behind it", "{facts.backing}" }
			Fact { name: "Your other bitcoin", "{facts.native}" }
			Fact { name: "Distance from the target", "{facts.distance}" }
			Fact { name: "Status", Pill { tone, "{facts.status}" } }
			if let Some(lsp) = lsp {
				Fact { name: "Provider", IdCopy { value: lsp } }
			}
		}
	}
}

#[component]
pub fn Appearance() -> Element {
	let mut prefs = use_context::<AppCtx>().prefs;
	let now = prefs.read().theme;
	rsx! {
		section { class: "card setting-text",
			strong { "Theme" }
			p { "Choose how the app looks. Changes apply immediately." }
			div { class: "chips",
				for (theme, icon, label) in [(Theme::Light, "sun", "Light"), (Theme::Dark, "moon", "Dark"), (Theme::System, "monitor", "System")] {
					button {
						key: "{label}",
						class: if theme == now { "chip on" } else { "chip" },
						"aria-pressed": if theme == now { "true" } else { "false" },
						onclick: move |_| prefs.write().theme = theme,
						Icon { name: icon, size: 16 }
						"{label}"
					}
				}
			}
		}
	}
}

#[component]
pub fn Node() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut shown = use_signal(|| false);
	let snapshot = wallet.snapshot.read();
	let dot = wallet_dot(&wallet.state.read(), &snapshot);
	let node_id = wallet.handle().and_then(|handle| handle.node_id());
	rsx! {
		section { class: "card facts",
			Fact { name: "Status", Pill { tone: dot.tone, "{dot.label}" } }
			Fact { name: "Network", "Bitcoin" }
			if snapshot.height > 0 {
				Fact { name: "Block height", "{snapshot.height}" }
			}
			Fact { name: "Node ID",
				match node_id.filter(|_| shown()) {
					Some(id) => rsx! { CopyBtn { value: id } },
					None if shown() => rsx! { span { class: "muted", "Not running" } },
					None => rsx! { button { class: "btn sm ghost", onclick: move |_| shown.set(true), "Click to reveal" } },
				}
			}
			if let Some(id) = wallet.handle().and_then(|handle| handle.node_id()).filter(|_| shown()) {
				p { class: "mono break", "{id}" }
			}
		}
	}
}

#[component]
pub fn About() -> Element {
	rsx! {
		section { class: "card facts",
			Fact { name: "Version", {env!("CARGO_PKG_VERSION")} }
			Fact { name: "Network", "Bitcoin" }
			Fact { name: "Custody", "Self-custodial" }
		}
		p { class: "wallet-note",
			"Stable Channels is a self-custodial Bitcoin wallet that maintains a stable USD value using Lightning Network channels. You control your private keys. No third party can access or freeze your funds."
		}
	}
}
