//! The wallet's Settings: a list of pages, in Android's order.

pub mod account;
pub mod background;
mod backup;
mod info;
mod logs;
mod lsp;

use dioxus::prelude::*;

use super::intro::{PRIVACY_URL, SUPPORT_EMAIL};
use crate::state::AppCtx;
use crate::ui::widgets::{CopyBtn, Icon};
use crate::wallet::settings::Setting;
use crate::wallet::WalletCtx;

#[component]
pub fn Settings() -> Element {
	let wallet = use_context::<WalletCtx>();
	let Some(setting) = *wallet.setting.read() else { return rsx! { Hub {} } };
	rsx! {
		div { class: "setting-head",
			button { class: "btn sm ghost", onclick: move |_| wallet.open_setting(None), Icon { name: "chevron-left", size: 16 } "Settings" }
			h1 { "{setting.title()}" }
		}
		match setting {
			Setting::Position => rsx! { info::Position {} },
			Setting::Account => rsx! { account::Account {} },
			Setting::Backup => rsx! { backup::Backup {} },
			Setting::Appearance => rsx! { info::Appearance {} },
			Setting::Background => rsx! { background::Background {} },
			Setting::Access => rsx! { crate::ui::lock::Access {} },
			Setting::Node => rsx! { info::Node {} },
			Setting::Lsp => rsx! { lsp::Lsp {} },
			Setting::Logs => rsx! { logs::Logs {} },
			Setting::About => rsx! { info::About {} },
		}
	}
}

#[component]
fn Hub() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let backed_up = wallet.snapshot.read().backed_up;
	let has_lock = wallet.lock.settings.read().is_some();
	rsx! {
		h1 { class: "wallet-title", "Settings" }
		div { class: "notice",
			Icon { name: "shield", size: 18 }
			div { class: "stack tight",
				strong { "Your keys, your coins." }
				span { "Stable Channels is a self-custodial wallet. You control your private keys. Third parties do not custody, access, or freeze your funds." }
			}
		}
		Section { title: "Wallet",
			Row { icon: "activity", to: Setting::Position }
			Row { icon: "zap", to: Setting::Account }
			Row { icon: "key", to: Setting::Backup, value: (!backed_up).then(|| "Not done yet".to_string()) }
		}
		Section { title: "Preferences",
			Row { icon: "sun", to: Setting::Appearance }
			Row { icon: "power", to: Setting::Background }
		}
		Section { title: "Node & network",
			Row { icon: "graph", to: Setting::Node }
			Row { icon: "link", to: Setting::Lsp }
			if !ctx.parts.read().lsp {
				button { class: "setting-row", onclick: move |_| ctx.add_lsp(),
					Icon { name: "plug", size: 18 }
					span { "Manage an LSP" }
					Icon { name: "chevron-right", size: 16 }
				}
			}
		}
		Section { title: "Privacy & security",
			Row { icon: "lock", to: Setting::Access, value: if has_lock { "On" } else { "Off" } }
		}
		Section { title: "Support",
			div { class: "setting-row",
				Icon { name: "info", size: 18 }
				a { href: "mailto:{SUPPORT_EMAIL}", "{SUPPORT_EMAIL}" }
				CopyBtn { value: SUPPORT_EMAIL }
			}
			Row { icon: "file", to: Setting::Logs }
		}
		Section { title: "About",
			Row { icon: "info", to: Setting::About }
			a { class: "setting-row", href: PRIVACY_URL, target: "_blank", rel: "noopener noreferrer",
				Icon { name: "shield", size: 18 }
				span { "Privacy policy" }
				Icon { name: "external", size: 16 }
			}
		}
		// Not every Linux desktop shows the tray icon that also has this.
		section { class: "setting-section",
			div { class: "card",
				button { class: "setting-row", onclick: move |_| crate::tray::quit(ctx, wallet),
					Icon { name: "power", size: 18 }
					span { "Quit Stable Channels" }
				}
			}
		}
	}
}

#[component]
fn Section(title: &'static str, children: Element) -> Element {
	rsx! {
		section { class: "setting-section",
			h2 { "{title}" }
			div { class: "card", {children} }
		}
	}
}

#[component]
fn Row(icon: &'static str, to: Setting, value: Option<String>) -> Element {
	let wallet = use_context::<WalletCtx>();
	rsx! {
		button { class: "setting-row", onclick: move |_| wallet.open_setting(Some(to)),
			Icon { name: icon, size: 18 }
			span { "{to.title()}" }
			if let Some(value) = value {
				span { class: "muted", "{value}" }
			}
			Icon { name: "chevron-right", size: 16 }
		}
	}
}

/// A name with its value beside it.
#[component]
pub(super) fn Fact(name: &'static str, children: Element) -> Element {
	rsx! {
		div { class: "fact",
			span { "{name}" }
			strong { {children} }
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::shell::Parts;
	use crate::state::{Connection, Forms, Nav, Prefs};
	use crate::wallet::{fixtures, WalletPage};
	use wallet_engine::snapshot::WalletSnapshot;

	#[component]
	fn Probe(setting: Option<Setting>, snapshot: WalletSnapshot, lsp: bool) -> Element {
		use_context_provider(|| {
			let mut ctx = AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false);
			ctx.parts.set(Parts { wallet: true, lsp });
			ctx
		});
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.state.set(fixtures::running());
			wallet.snapshot.set(snapshot.clone());
			wallet.open_setting(setting);
			assert_eq!(*wallet.page.peek(), WalletPage::Settings);
			wallet
		});
		rsx! { super::super::WalletSide {} }
	}

	fn page(setting: Option<Setting>, snapshot: WalletSnapshot, lsp: bool) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { setting, snapshot, lsp });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn the_list_leads_everywhere() {
		let html = page(None, fixtures::account(), false);
		for text in ["Your keys, your coins.", "Stable position", "Appearance", "Node", "Logs", "About", "Manage an LSP", "Quit Stable Channels"] {
			assert!(html.contains(text), "{text}");
		}
		assert!(html.contains("mailto:support@stablechannels.com") && html.contains("https://stablechannels.com/privacy.html"));
		assert!(!page(None, fixtures::account(), true).contains("Manage an LSP"), "the switch leads there");
	}

	#[test]
	fn every_page_has_a_way_back() {
		for (setting, text) in [
			(Setting::Position, "$60.00"),
			(Setting::Account, "Close account"),
			(Setting::Backup, "Reveal Secret Recovery Phrase"),
			(Setting::Appearance, "Dark"),
			(Setting::Background, "Open at login"),
			(Setting::Access, "Set a password"),
			(Setting::Node, "Click to reveal"),
			(Setting::Lsp, "Connection"),
			(Setting::Logs, "never your recovery phrase"),
			(Setting::About, env!("CARGO_PKG_VERSION")),
		] {
			let html = page(Some(setting), fixtures::account(), false);
			assert!(html.contains(text) && html.contains(">Settings</button>"), "{setting:?}: {html}");
			assert!(!html.contains("Your keys, your coins."));
		}
	}

	#[test]
	fn a_wallet_without_dollars_says_how_to_get_them() {
		let html = page(Some(Setting::Position), fixtures::empty(), false);
		assert!(html.contains("No stable position active") && html.contains("Trade BTC to USD"));
	}

	#[test]
	fn escape_goes_back_to_the_list_and_no_further() {
		#[component]
		fn Steps() -> Element {
			let wallet = use_context_provider(WalletCtx::new);
			use_hook(|| {
				assert!(!wallet.leave_setting(), "Home is not Settings");
				wallet.open_setting(Some(Setting::Node));
				assert!(wallet.leave_setting());
				assert_eq!((*wallet.page.peek(), *wallet.setting.peek()), (WalletPage::Settings, None));
				assert!(!wallet.leave_setting());
			});
			rsx! {}
		}
		VirtualDom::new(Steps).rebuild_in_place();
	}
}
