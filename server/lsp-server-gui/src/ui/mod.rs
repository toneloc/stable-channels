pub mod access;
pub mod audit_log;
pub mod balances;
pub mod channel_ledger;
pub mod channels;
pub mod confirm;
pub mod forwarded_payments;
pub mod ldk_log;
pub mod lightning;
pub mod log_view;
pub mod logs;
pub mod network_graph;
pub mod node_info;
pub mod onchain;
pub mod overview;
pub mod payments;
pub mod peers;
pub mod queued_splices;
pub mod revenue;
pub mod settings;
pub mod stable_channels;
pub mod tools;
pub mod widgets;

use dioxus::prelude::*;

use sc_rest_client::sc_protos::access::LIST_TOKENS_PATH;
use crate::actions;
use crate::format::now_secs;
use crate::platform;
use crate::state::{
	ActiveTab, AppCtx, Connection, ConnectionStatus, Dialog, DisplayUnit, Drawer, Forms, Nav, Theme,
};
use widgets::{Icon, TooltipLayer};

const CSS: &str = include_str!("../../assets/app.css");

/// Initial connection settings, form state and whether to auto-connect on launch.
fn startup() -> (Connection, Forms, bool) {
	let conn = Connection::new();
	let forms = Forms::default();

	#[cfg(not(target_arch = "wasm32"))]
	if let Some(gui_config) = crate::config::find_and_load_config() {
		let mut conn = conn;
		let mut forms = forms;
		conn.server_url = gui_config.server_url;
		conn.token = gui_config.token;
		conn.tls_cert_path = gui_config.tls_cert_path;
		conn.network = gui_config.network;
		forms.chain_source = crate::state::ChainSourceForm::from_config(&gui_config.chain_source);
		conn.chain_source = gui_config.chain_source;
		return (conn, forms, true);
	}

	(conn, forms, false)
}

#[component]
pub fn App() -> Element {
	let ctx = use_context_provider(|| {
		let (conn, forms, auto_connect) = startup();
		// First launch with no connection to auto-attempt: land on Settings so connecting is obvious.
		let nav = Nav {
			active_tab: if auto_connect { ActiveTab::Overview } else { ActiveTab::Settings },
			..Default::default()
		};
		AppCtx::new(conn, forms, nav, platform::load_prefs(), auto_connect)
	});

	// Auto-connect once if a daemon config was found at startup.
	use_hook(move || {
		if *ctx.auto_connect.peek() {
			actions::connect(ctx);
		}
	});

	// 1s clock for relative timestamps; every 5s the price poll doubles as a heartbeat.
	use_future(move || async move {
		let mut now = ctx.now;
		let mut tick: u64 = 0;
		loop {
			platform::sleep_ms(1000).await;
			tick += 1;
			now.set(now_secs());
			if ctx.client().is_none() {
				continue;
			}
			if tick % 5 == 0 {
				actions::fetch_price(ctx);
			}
			// Keep the visible page current without the operator pressing Refresh.
			if ctx.prefs.peek().auto_refresh && ctx.is_connected_peek() {
				if tick % 30 == 0 {
					actions::refresh_visible(ctx);
				}
				if tick % 10 == 0 {
					actions::refresh_followed_log(ctx);
				}
			}
		}
	});

	// Web: the container publishes the GUI token at /setup/token.txt (same origin, behind its auth), so connect with zero input.
	#[cfg(target_arch = "wasm32")]
	use_future(move || async move {
		let mut delay_ms = 500;
		loop {
			match platform::fetch_setup_token().await {
				platform::SetupToken::Found(token) => {
					let mut conn = ctx.conn;
					let idle = !matches!(conn.peek().status, ConnectionStatus::Connected);
					if idle && conn.peek().token.trim().is_empty() {
						conn.write().token = token;
						// Leave the Settings landing page once the zero-input login succeeded.
						let mut nav = ctx.nav;
						if actions::connect_now(ctx).await && nav.peek().active_tab == ActiveTab::Settings {
							nav.write().active_tab = ActiveTab::Overview;
						}
					}
					break;
				},
				// Closed to this browser: Settings already asks for a token, so stop asking the page.
				platform::SetupToken::Refused => break,
				platform::SetupToken::Unavailable => {},
			}
			platform::sleep_ms(delay_ms).await;
			delay_ms = (delay_ms * 2).min(5_000);
		}
	});

	// Persist preferences whenever they change.
	use_effect(move || {
		let prefs = *ctx.prefs.read();
		platform::save_prefs(&prefs);
	});

	let theme = match ctx.prefs.read().theme {
		Theme::System => None,
		Theme::Light => Some("light"),
		Theme::Dark => Some("dark"),
	};

	rsx! {
		document::Style { {CSS} }
		div { class: "app", "data-theme": theme,
			Sidebar {}
			div { class: "main",
				TopBar {}
				main { class: "content",
					div { class: "page", CurrentTab {} }
				}
			}
			Drawers {}
			Dialogs {}
			Toast {}
			TooltipLayer {}
		}
	}
}

#[component]
fn CurrentTab() -> Element {
	let ctx = use_context::<AppCtx>();
	let tab = ctx.nav.read().active_tab;
	match tab {
		ActiveTab::Overview => rsx! { overview::Overview {} },
		ActiveTab::NodeInfo => rsx! { node_info::NodeInfo {} },
		ActiveTab::Balances => rsx! { balances::Balances {} },
		ActiveTab::Revenue => rsx! { revenue::Revenue {} },
		ActiveTab::Channels => rsx! { channels::Channels {} },
		ActiveTab::Peers => rsx! { peers::Peers {} },
		ActiveTab::Payments => rsx! { payments::Payments {} },
		ActiveTab::ForwardedPayments => rsx! { forwarded_payments::ForwardedPayments {} },
		ActiveTab::Lightning => rsx! { lightning::Lightning {} },
		ActiveTab::Onchain => rsx! { onchain::Onchain {} },
		ActiveTab::QueuedSplices => rsx! { queued_splices::QueuedSplices {} },
		ActiveTab::StableChannels => rsx! { stable_channels::StableChannels {} },
		ActiveTab::Tools => rsx! { tools::Tools {} },
		ActiveTab::NetworkGraph => rsx! { network_graph::NetworkGraph {} },
		ActiveTab::Logs => rsx! { logs::Logs {} },
		ActiveTab::Settings => rsx! { settings::Settings {} },
		ActiveTab::Access => rsx! { access::Access {} },
	}
}

const DOC_LINKS: [(&str, &str); 4] = [
	("LDK Server", "https://github.com/lightningdevkit/ldk-server"),
	("LDK Node", "https://docs.rs/ldk-node/latest/ldk_node/"),
	("Rust Lightning", "https://docs.rs/lightning/latest/lightning/"),
	("BDK", "https://docs.rs/bdk_wallet/latest/bdk_wallet/"),
];

#[component]
fn Sidebar() -> Element {
	let ctx = use_context::<AppCtx>();
	let active = ctx.nav.read().active_tab;
	// A memo, so the sidebar re-renders when a splice-in starts or stops being live, not on every data change.
	let splice_in_live = use_memo(move || {
		ctx.data.read().queued_splices.as_ref().is_some_and(|q| q.splices.iter().any(queued_splices::splice_in_live))
	});
	let splice_in_live = *splice_in_live.read();
	rsx! {
		nav { class: "sidebar", "aria-label": "Sections",
			div { class: "brand",
				widgets::BrandMark {}
				div {
					div { class: "brand-name", "Stable Channels" }
					div { class: "brand-sub", "LSP Server" }
				}
			}
			for (group, tabs) in ActiveTab::GROUPS {
				div { class: "nav-group", key: "{group}",
					div { class: "nav-group-title", "{group}" }
					for tab in tabs.iter().copied().filter(|tab| tab.in_sidebar(active, splice_in_live) && (*tab != ActiveTab::Access || ctx.can(LIST_TOKENS_PATH))) {
						button {
							key: "{tab:?}",
							class: if tab == active { "nav-item active" } else { "nav-item" },
							"aria-current": if tab == active { "page" } else { "false" },
							onclick: move |_| {
								let mut nav = ctx.nav;
								nav.write().active_tab = tab;
							},
							Icon { name: tab.icon(), size: 18 }
							span { "{tab.label()}" }
						}
					}
				}
			}
			div { class: "sidebar-footer",
				span { class: "nav-group-title", style: "padding: 0 0 2px;", "Documentation" }
				for (label, href) in DOC_LINKS {
					a { key: "{label}", href: "{href}", target: "_blank", rel: "noopener noreferrer",
						"{label}"
						Icon { name: "external", size: 12 }
					}
				}
			}
		}
	}
}

#[component]
fn TopBar() -> Element {
	let ctx = use_context::<AppCtx>();
	let tab = ctx.nav.read().active_tab;
	let conn = ctx.conn.read();
	let (tone, label) = match &conn.status {
		ConnectionStatus::Disconnected => ("", "Disconnected".to_string()),
		ConnectionStatus::Connected => ("success", "Connected".to_string()),
		ConnectionStatus::Error(_) => ("danger", "Error".to_string()),
	};
	let error = match &conn.status {
		ConnectionStatus::Error(e) => Some(e.clone()),
		_ => None,
	};
	let connected = conn.status == ConnectionStatus::Connected;
	let server_url = conn.server_url.clone();
	// Which token is logged in, whether it can change anything, and its permissions on hover.
	let session = connected.then(|| {
		let permissions = conn.permissions();
		(conn.token_name(), crate::state::is_read_only(&permissions), permissions.join(", "))
	});
	drop(conn);
	let price = ctx.price.read().as_ref().map(|p| p.price).filter(|p| *p > 0.0);
	let unit = ctx.unit();
	let set_unit = move |unit: DisplayUnit| {
		let mut prefs = ctx.prefs;
		prefs.write().display_unit = unit;
	};
	rsx! {
		header { class: "topbar",
			div { class: "page-title",
				h1 { "{tab.title()}" }
				p { "{tab.subtitle()}" }
			}
			div { class: "topbar-right",
				span { class: "price-chip", title: "BTC/USD",
					span { class: "coin", "₿" }
					match price {
						Some(p) => rsx! { "{crate::format::format_usd(p)}" },
						None => rsx! { span { class: "muted", "price —" } },
					}
				}
				div { class: "seg", role: "group", "aria-label": "Display unit",
					widgets::SegBtn { active: unit == DisplayUnit::Usd, onclick: move |_| set_unit(DisplayUnit::Usd), "USD" }
					widgets::SegBtn { active: unit == DisplayUnit::Btc, onclick: move |_| set_unit(DisplayUnit::Btc), "BTC" }
					widgets::SegBtn { active: unit == DisplayUnit::Sats, onclick: move |_| set_unit(DisplayUnit::Sats), "Sats" }
				}
				if let Some((name, read_only, permissions)) = session {
					widgets::Hover { tip: format!("Logged in with token \"{name}\". Permissions: {permissions}"),
						span { class: "conn-pill",
							Icon { name: "key", size: 14 }
							span { class: "url", "{name}" }
							if read_only {
								widgets::Pill { tone: "info", "read-only" }
							}
						}
					}
				}
				match error {
					Some(e) => rsx! {
						widgets::Hover { tip: e,
							span { class: "conn-pill", span { class: "dot {tone}" } "{label}" }
						}
					},
					None => rsx! {
						span { class: "conn-pill",
							span { class: "dot {tone}" }
							"{label}"
							if connected {
								span { class: "url", "· {server_url}" }
							}
						}
					},
				}
			}
		}
	}
}

/// Status message pill: successes fade after a few seconds, errors stay until dismissed.
#[component]
fn Toast() -> Element {
	let ctx = use_context::<AppCtx>();
	use_effect(move || {
		let Some(message) = ctx.status.read().clone() else { return };
		if message.is_error {
			return;
		}
		spawn(async move {
			platform::sleep_ms(6_000).await;
			let mut status = ctx.status;
			if status.peek().as_ref().map(|m| m.id) == Some(message.id) {
				status.set(None);
			}
		});
	});
	let Some(message) = ctx.status.read().clone() else { return rsx! {} };
	rsx! {
		div {
			key: "{message.id}",
			class: if message.is_error { "toast error" } else { "toast" },
			role: "status",
			"aria-live": "polite",
			if message.is_error {
				span { style: "color: var(--red-text); display: inline-flex;", Icon { name: "alert", size: 16 } }
			} else {
				span { style: "color: var(--green-text); display: inline-flex;", Icon { name: "check", size: 16 } }
			}
			span { class: "text", title: "{message.text}", "{message.text}" }
			button {
				class: "icon-btn",
				"aria-label": "Dismiss",
				onclick: move |_| {
					let mut status = ctx.status;
					status.set(None);
				},
				Icon { name: "x", size: 14 }
			}
		}
	}
}

#[component]
fn Dialogs() -> Element {
	let ctx = use_context::<AppCtx>();
	let dialog = *ctx.dialog.read();
	match dialog {
		Some(Dialog::OpenChannel) => rsx! { channels::OpenChannelDialog {} },
		Some(Dialog::CloseChannel) => rsx! { channels::CloseChannelDialog {} },
		Some(Dialog::SpliceIn) => rsx! { channels::SpliceInDialog {} },
		Some(Dialog::SpliceOut) => rsx! { channels::SpliceOutDialog {} },
		Some(Dialog::UpdateChannelConfig) => rsx! { channels::UpdateConfigDialog {} },
		Some(Dialog::ConnectPeer) => rsx! { peers::ConnectPeerDialog {} },
		Some(Dialog::LoadConfig) => rsx! { settings::LoadConfigDialog {} },
		Some(Dialog::ConfirmSend(kind)) => rsx! { confirm::ConfirmSendDialog { kind } },
		Some(Dialog::RefundTradeFee) => rsx! { revenue::RefundTradeFeeDialog {} },
		Some(Dialog::RevokeToken) => rsx! { access::RevokeTokenDialog {} },
		Some(Dialog::ReleaseStabilityPayment) => rsx! { channel_ledger::ReleaseStabilityPaymentDialog {} },
		Some(Dialog::ResolveBooksGap) => rsx! { stable_channels::ResolveBooksGapDialog {} },
		None => rsx! {},
	}
}

#[component]
fn Drawers() -> Element {
	let ctx = use_context::<AppCtx>();
	let drawer = ctx.drawer.read().clone();
	match drawer {
		Some(Drawer::Payment(id)) => rsx! { payments::PaymentDrawer { key: "{id}", payment_id: id.clone() } },
		Some(Drawer::Channel(id)) => rsx! { channels::ChannelDrawer { key: "{id}", user_channel_id: id.clone() } },
		None => rsx! {},
	}
}

/// Close the side panel.
pub fn close_drawer(ctx: AppCtx) {
	let mut drawer = ctx.drawer;
	drawer.set(None);
}

/// Open the side panel for a table row.
pub fn open_drawer(ctx: AppCtx, which: Drawer) {
	let mut drawer = ctx.drawer;
	drawer.set(Some(which));
}

/// Close whatever dialog is open.
pub fn close_dialog(ctx: AppCtx) {
	let mut dialog = ctx.dialog;
	dialog.set(None);
}

/// Open a dialog.
pub fn open_dialog(ctx: AppCtx, which: Dialog) {
	let mut dialog = ctx.dialog;
	dialog.set(Some(which));
}

#[cfg(test)]
mod tests {
	use std::cell::RefCell;
	use std::collections::BTreeSet;

	use dioxus::prelude::*;
	use sc_rest_client::ldk_server_grpc::api::{ListChannelsResponse, ListPaymentsResponse};
	use sc_rest_client::ldk_server_grpc::types::{Channel, Payment};
	use sc_rest_client::sc_protos::stable::{ListChannelLedgerEventsResponse, ListQueuedSplicesResponse, QueuedSpliceInfo};

	use super::*;
	use crate::state::{Op, Prefs, SettlementKind};

	/// Which fixture state the harness should seed before rendering a tab.
	#[derive(Clone, Copy, PartialEq)]
	enum Seed {
		Disconnected,
		Unreachable,
		ConnectedEmpty,
		ConnectedWithData,
	}

	#[component]
	fn Harness(tab: ActiveTab, seed: Seed) -> Element {
		let ctx = use_context_provider(|| {
			let conn = match seed {
				Seed::Disconnected => Connection::new(),
				Seed::Unreachable => {
					let mut conn = Connection::signed_in("admin", &["admin"]);
					conn.status = ConnectionStatus::Error("LSP unreachable: connection refused".into());
					conn
				},
				_ => Connection::signed_in("admin", &["admin"]),
			};
			AppCtx::new(conn, Forms::default(), Nav { active_tab: tab, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			if seed == Seed::ConnectedWithData {
				let mut data = ctx.data;
				let mut d = data.write();
				d.channels = Some(ListChannelsResponse {
					channels: vec![Channel {
						channel_id: "c0ffee".repeat(10),
						user_channel_id: "4242".into(),
						counterparty_node_id: "02ab".repeat(16),
						channel_value_sats: 1_000_000,
						outbound_capacity_msat: 600_000_000,
						inbound_capacity_msat: 400_000_000,
						is_channel_ready: true,
						is_usable: true,
						..Default::default()
					}],
				});
				d.payments = Some(ListPaymentsResponse {
					payments: vec![Payment { payment_id: "pay-1".into(), amount_msat: Some(5_000_000), direction: 1, status: 1, ..Default::default() }],
					next_page_token: None,
				});
				d.settlement_kinds = Some([("pay-1".to_string(), SettlementKind::Stability)].into_iter().collect());
			}
		});
		rsx! { CurrentTab {} }
	}

	fn render(tab: ActiveTab, seed: Seed) -> String {
		let mut dom = VirtualDom::new_with_props(Harness, HarnessProps { tab, seed });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn data_tabs_gate_while_disconnected() {
		for tab in [ActiveTab::Balances, ActiveTab::Channels, ActiveTab::Payments, ActiveTab::Peers, ActiveTab::Logs, ActiveTab::QueuedSplices] {
			let html = render(tab, Seed::Disconnected);
			assert!(html.contains("Not connected to an LSP"), "{tab:?} should gate");
			assert!(html.contains("Open Settings"));
			assert!(!html.contains("Retry"));
		}
	}

	#[test]
	fn unreachable_gate_offers_retry() {
		let html = render(ActiveTab::Channels, Seed::Unreachable);
		assert!(html.contains("Can&#39;t reach the LSP at localhost:3002") || html.contains("Can't reach the LSP at localhost:3002"));
		assert!(html.contains("connection refused"));
		assert!(html.contains("Retry"));
	}

	#[test]
	fn node_info_shows_chain_source_even_when_disconnected() {
		let html = render(ActiveTab::NodeInfo, Seed::Disconnected);
		assert!(html.contains("Chain source"));
		assert!(html.contains("No chain source configured"));
		assert!(html.contains("Not connected to an LSP"));
	}

	#[test]
	fn empty_states_invite_a_refresh() {
		assert!(render(ActiveTab::Channels, Seed::ConnectedEmpty).contains("No channel data available"));
		assert!(render(ActiveTab::Payments, Seed::ConnectedEmpty).contains("No payment data available"));
		assert!(render(ActiveTab::Balances, Seed::ConnectedEmpty).contains("No balance data"));
		assert!(render(ActiveTab::QueuedSplices, Seed::ConnectedEmpty).contains("No splice-ins in progress"), "the tab opens its own page");
	}

	#[test]
	fn loaded_tables_render_rows_and_settlement_labels() {
		let channels = render(ActiveTab::Channels, Seed::ConnectedWithData);
		assert!(channels.contains("1 of 1 channel(s)"));
		assert!(channels.contains("Active"));
		assert!(channels.contains("sats"));
		let payments = render(ActiveTab::Payments, Seed::ConnectedWithData);
		assert!(payments.contains("1 of 1 payment(s)"));
		assert!(payments.contains("Stability"));
		assert!(payments.contains("Succeeded"));
	}

	#[test]
	fn overview_reports_all_clear_or_problems() {
		let calm = render(ActiveTab::Overview, Seed::ConnectedWithData);
		assert!(calm.contains("Needs attention"));
		assert!(calm.contains("All clear"));
		assert!(!calm.contains(">In progress<"), "an empty In progress card is hidden");
		assert!(render(ActiveTab::Overview, Seed::Disconnected).contains("Not connected to an LSP"));
	}

	#[component]
	fn SidebarHarness(tab: ActiveTab, rows: Option<Vec<QueuedSpliceInfo>>) -> Element {
		let ctx = use_context_provider(|| {
			AppCtx::new(Connection::signed_in("ops", &["admin"]), Forms::default(), Nav { active_tab: tab, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			let mut data = ctx.data;
			data.write().queued_splices = rows.clone().map(|splices| ListQueuedSplicesResponse { splices });
		});
		rsx! { Sidebar {} }
	}

	fn render_sidebar(tab: ActiveTab, rows: Option<Vec<QueuedSpliceInfo>>) -> String {
		let mut dom = VirtualDom::new_with_props(SidebarHarness, SidebarHarnessProps { tab, rows });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	/// The opening tag and icon of the sidebar button labelled `label`, when it is listed.
	fn nav_button<'a>(html: &'a str, label: &str) -> Option<&'a str> {
		let at = html.find(&format!("<span>{label}</span>"))?;
		Some(&html[html[..at].rfind("<button")?..at])
	}

	#[test]
	fn the_sidebar_lists_queued_splice_ins_only_while_one_is_live_or_open() {
		let row = |status: &str, pending_on_node: bool| QueuedSpliceInfo { user_channel_id: "7".into(), status: status.into(), pending_on_node, ..Default::default() };
		let listed = |tab: ActiveTab, rows: Option<Vec<QueuedSpliceInfo>>| nav_button(&render_sidebar(tab, rows), "Queued splice-ins").is_some();
		assert!(!listed(ActiveTab::Overview, None), "the daemon has not answered");
		assert!(!listed(ActiveTab::Overview, Some(vec![row("locked", false), row("cancelled", false)])), "nothing live");
		for (status, pending) in [("queued", false), ("failed", false), ("cancelled", true)] {
			assert!(listed(ActiveTab::Overview, Some(vec![row("locked", false), row(status, pending)])), "{status}, pending on node: {pending}");
		}
		// Kept while it is the open page, so it never vanishes under the operator.
		let open = render_sidebar(ActiveTab::QueuedSplices, Some(vec![row("locked", false)]));
		assert!(nav_button(&open, "Queued splice-ins").is_some_and(|button| button.contains("aria-current=\"page\"")));
		// Under On-chain, after On-chain.
		let html = render_sidebar(ActiveTab::Overview, Some(vec![row("queued", false)]));
		let at = |text: &str| html.find(text).unwrap_or_else(|| panic!("missing {text}"));
		assert!(at("<span>On-chain</span>") < at("<span>Queued splice-ins</span>") && at("<span>Queued splice-ins</span>") < at(">Network<"));
		// Every other tab is always listed.
		let plain = render_sidebar(ActiveTab::Overview, None);
		for tab in ActiveTab::GROUPS.iter().flat_map(|(_, tabs)| tabs.iter()).filter(|tab| **tab != ActiveTab::QueuedSplices) {
			assert!(nav_button(&plain, tab.label()).is_some(), "{tab:?}");
		}
	}

	/// The Queued splice-ins button once `change` has run on the mounted sidebar and rendered; None when it is not listed.
	fn entry_after(dom: &mut VirtualDom, change: impl FnOnce(AppCtx)) -> Option<String> {
		let ctx = dom.in_scope(ScopeId::APP, consume_context::<AppCtx>);
		dom.in_runtime(|| change(ctx));
		// Polls the memo's recompute task, then reruns the sidebar it marked dirty.
		dom.render_immediate(&mut dioxus::core::NoOpMutations);
		nav_button(&dioxus_ssr::render(dom), "Queued splice-ins").map(str::to_owned)
	}

	#[test]
	fn the_sidebar_entry_follows_the_queue_after_the_first_render() {
		// In the app the queue always arrives after the sidebar has rendered.
		let mut dom = VirtualDom::new_with_props(SidebarHarness, SidebarHarnessProps { tab: ActiveTab::Overview, rows: None });
		dom.rebuild_in_place();
		assert!(nav_button(&dioxus_ssr::render(&dom), "Queued splice-ins").is_none());
		let queue = |status: &'static str, pending_on_node: bool| {
			move |ctx: AppCtx| {
				let row = QueuedSpliceInfo { user_channel_id: "7".into(), status: status.into(), pending_on_node, ..Default::default() };
				let mut data = ctx.data;
				data.write().queued_splices = Some(ListQueuedSplicesResponse { splices: vec![row] });
			}
		};
		let open = |tab: ActiveTab| {
			move |ctx: AppCtx| {
				let mut nav = ctx.nav;
				nav.write().active_tab = tab;
			}
		};
		let forget = |ctx: AppCtx| {
			let mut data = ctx.data;
			data.write().queued_splices = None;
		};
		let current = |button: Option<String>| button.is_some_and(|button| button.contains("aria-current=\"page\""));
		assert!(entry_after(&mut dom, queue("queued", false)).is_some(), "goes live after the first render");
		assert!(entry_after(&mut dom, queue("locked", false)).is_none(), "locked");
		assert!(entry_after(&mut dom, queue("splicing", true)).is_some(), "live again");
		assert!(entry_after(&mut dom, forget).is_none(), "disconnecting forgets the queue");
		assert!(entry_after(&mut dom, queue("failed", false)).is_some(), "a failed row is still live");
		// Opened while live, then its last row locks: kept until the operator leaves.
		assert!(current(entry_after(&mut dom, open(ActiveTab::QueuedSplices))));
		assert!(current(entry_after(&mut dom, queue("locked", false))), "kept while open");
		assert!(entry_after(&mut dom, open(ActiveTab::Overview)).is_none(), "gone once the operator leaves");
	}

	#[component]
	fn DashboardHarness(feed: bool) -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("admin", &["admin"]);
			AppCtx::new(conn, Forms::default(), Nav { active_tab: ActiveTab::Overview, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			use sc_rest_client::ldk_server_grpc::api::{GetBalancesResponse, GetNodeInfoResponse, ListPeersResponse};
			use sc_rest_client::ldk_server_grpc::types::{BestBlock, Peer};
			use sc_rest_client::sc_protos::revenue::{GetRevenueResponse, RevenueLine};
			use sc_rest_client::sc_protos::stable::{ChannelLedgerEvent, LedgerRef, ListStableChannelsResponse, StableChannelInfo};
			let now = crate::format::now_secs();
			let ms = now as i64 * 1_000;
			let mut opening = Channel {
				user_channel_id: "7".into(),
				counterparty_node_id: "02aa".into(),
				channel_value_sats: 1_000_000,
				is_outbound: true,
				confirmations: Some(1),
				confirmations_required: Some(3),
				..Default::default()
			};
			opening.channel_id = "c7".into();
			let mut closing = Channel { user_channel_id: "8".into(), channel_id: "c8".into(), counterparty_node_id: "02bb".into(), channel_value_sats: 3_000_000, is_channel_ready: true, is_usable: true, ..Default::default() };
			closing.channel_shutdown_state = Some(3);
			let ev = |id: i64, event_type: &str, uid: &str, secs_ago: i64, detail: serde_json::Value| ChannelLedgerEvent {
				id,
				event_type: event_type.into(),
				occurred_at_ms: ms - secs_ago * 1_000,
				status: "completed".into(),
				detail_json: detail.to_string(),
				refs: vec![LedgerRef { role: "user_channel_id".into(), value: uid.into() }],
				..Default::default()
			};
			let mut data = ctx.data;
			let mut d = data.write();
			d.channels = Some(ListChannelsResponse { channels: vec![opening, closing] });
			d.balances = Some(GetBalancesResponse { spendable_onchain_balance_sats: 2_500_000, ..Default::default() });
			d.node_info = Some(GetNodeInfoResponse { current_best_block: Some(BestBlock { block_hash: "h".into(), height: 900_000 }), ..Default::default() });
			d.peers = Some(ListPeersResponse { peers: vec![Peer { node_id: "02aa".into(), is_connected: true, is_persisted: true, ..Default::default() }] });
			d.stable_channels = Some(ListStableChannelsResponse {
				channels: vec![
					StableChannelInfo { user_channel_id: "7".into(), counterparty: "02aa".into(), expected_usd: 50.0, expected_msats: 50_000_000, latest_price: 100_000.0, created_at: now as i64 - 86_400, ..Default::default() },
					StableChannelInfo { user_channel_id: "8".into(), counterparty: "02bb".into(), expected_usd: 25.0, expected_msats: 25_000_000, latest_price: 100_000.0, ..Default::default() },
				],
			});
			d.revenue_week = Some(GetRevenueResponse {
				lines: vec![
					RevenueLine { category: "trade_fee".into(), direction: "in".into(), count: 3, total_msat: 9_000_000 },
					RevenueLine { category: "jit_open_fee".into(), direction: "out".into(), count: 1, total_msat: 2_000_000 },
				],
				partial: !feed,
				untracked: if feed { Vec::new() } else { vec!["close_fee".into()] },
				..Default::default()
			});
			if feed {
				d.activity = Some(ListChannelLedgerEventsResponse {
					events: vec![
						ev(1, "TRADE_APPLIED", "7", 600, serde_json::json!({"new_expected_usd": 50.0, "trade_id": "t1"})),
						ev(2, "SYNC_MESSAGE_SENT", "7", 500, serde_json::json!({"expected_usd": 50.0, "payment_id": "s1"})),
						ev(3, "CHANNEL_SHUTDOWN_STATE_CHANGED", "8", 7_200, serde_json::json!({"shutdown_state": "RESOLVING_HTLCS"})),
					],
					..Default::default()
				});
				d.activity_pages = 1;
			} else {
				d.activity_error = Some("An exact ledger identifier is required".into());
			}
		});
		rsx! { CurrentTab {} }
	}

	fn render_dashboard(feed: bool) -> String {
		let mut dom = VirtualDom::new_with_props(DashboardHarness, DashboardHarnessProps { feed });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn the_dashboard_shows_business_tiles_work_underway_and_activity() {
		let html = render_dashboard(true);
		for text in [
			"Stable users", ">2<", "1 online · +1 new this week",
			"Stabilized", "$75.00", "all at peg",
			"Net this week", "7,000 sats", "earned 9,000 sats · spent 2,000 sats",
			"Room to grow", "~2 more channels", "at your average JIT size of 1,000,000 sats",
			"In progress", "Channel with 02aa opening", "1/3 confirmations", "Closing the channel with 02bb", "resolving HTLCs",
			"Needs attention", "Close with 02bb stuck at resolving HTLCs for 2 h",
			"Recent activity", "Trade applied: stable target $50.00",
		] {
			assert!(html.contains(text), "missing {text}");
		}
		assert!(!html.contains("LSP published balances"), "successful syncs are routine");
		assert!(!html.contains("is opening"), "opening is work underway, not a problem");
	}

	#[test]
	fn an_older_daemon_only_loses_the_activity_card() {
		let html = render_dashboard(false);
		assert!(html.contains("Activity needs a newer LSP"));
		assert!(html.contains("An exact ledger identifier is required"));
		assert!(html.contains("~2 more channels"), "tiles still render");
		assert!(html.contains("Channel with 02aa opening"), "In progress still renders from the channel list");
		assert!(!html.contains("stuck at"), "with no feed the close's age is unknown");
		assert!(html.contains("spent \u{2265} 2,000 sats · some fees not tracked · partial history"), "the week tile names both gaps");
	}

	#[component]
	fn ChannelPanelHarness(new_fields: bool) -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("admin", &["admin"]);
			AppCtx::new(conn, Forms::default(), Nav::default(), Prefs::default(), false)
		});
		use_hook(move || {
			let mut ch = Channel { user_channel_id: "7".into(), channel_id: "c7".into(), counterparty_node_id: "02aa".into(), channel_value_sats: 1_000_000, is_channel_ready: true, is_usable: true, ..Default::default() };
			if new_fields {
				ch.short_channel_id = Some((900_000u64 << 40) | (12 << 16) | 1);
				ch.outbound_scid_alias = Some(123_456);
				ch.inbound_htlc_maximum_msat = Some(400_000_000);
				ch.inbound_htlc_minimum_msat = 1_000;
				ch.reserve_type = Some(2);
				ch.channel_shutdown_state = Some(4);
			}
			let mut data = ctx.data;
			data.write().channels = Some(ListChannelsResponse { channels: vec![ch] });
		});
		rsx! { crate::ui::channels::ChannelDrawer { user_channel_id: "7".to_string() } }
	}

	#[test]
	fn the_channel_panel_shows_ldk_fields_only_when_reported() {
		let mut dom = VirtualDom::new_with_props(ChannelPanelHarness, ChannelPanelHarnessProps { new_fields: true });
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		for text in ["Short channel ID", "900000x12x1", "SCID aliases", "out 123456", "in —", "Largest payment it can receive", "Smallest payment it accepts", "Reserve type", "No reserve (trusted peer)", "Close stage", "negotiating fee", "Closing · negotiating fee"] {
			assert!(html.contains(text), "missing {text}");
		}
		let mut dom = VirtualDom::new_with_props(ChannelPanelHarness, ChannelPanelHarnessProps { new_fields: false });
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		for text in ["Short channel ID", "SCID aliases", "Largest payment", "Smallest payment", "Reserve type", "Close stage"] {
			assert!(!html.contains(text), "{text} must not render as 0 or unknown");
		}
		assert!(html.contains("Active"));
	}

	#[component]
	fn OnchainPaymentHarness() -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("admin", &["admin"]);
			AppCtx::new(conn, Forms::default(), Nav { active_tab: ActiveTab::Payments, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			use sc_rest_client::ldk_server_grpc::types::{payment_kind, transaction_type, CooperativeClose, Onchain, PaymentKind, TransactionType};
			let onchain = |id: &str, kind: Option<transaction_type::Kind>| Payment {
				payment_id: id.into(),
				kind: Some(PaymentKind { kind: Some(payment_kind::Kind::Onchain(Onchain { txid: "t".repeat(64), status: None, tx_type: kind.map(|kind| TransactionType { kind: Some(kind) }) })) }),
				amount_msat: Some(5_000_000),
				direction: 1,
				status: 1,
				..Default::default()
			};
			let mut data = ctx.data;
			data.write().payments = Some(ListPaymentsResponse {
				payments: vec![
					onchain("close", Some(transaction_type::Kind::CooperativeClose(CooperativeClose { channel_id: "c".into(), counterparty_node_id: "02aa".into() }))),
					onchain("plain", None),
				],
				next_page_token: None,
			});
		});
		rsx! { CurrentTab {} }
	}

	#[test]
	fn onchain_payments_are_labelled_by_transaction_type() {
		let mut dom = VirtualDom::new(OnchainPaymentHarness);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains(">Co-op close<"));
		assert!(html.contains(">On-chain<"), "an unclassified transaction keeps the plain label");
		assert!(html.contains("option value=\"Force close\""), "the type filter offers the new labels");
	}

	#[test]
	fn lightning_offers_every_payment_flow() {
		let html = render(ActiveTab::Lightning, Seed::ConnectedEmpty);
		for label in ["BOLT11 send", "BOLT11 receive", "BOLT12 send", "BOLT12 receive", "Keysend", "Pay invoice"] {
			assert!(html.contains(label), "missing {label}");
		}
	}

	#[component]
	fn HistoryHarness() -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("admin", &["admin"]);
			let nav = Nav { active_tab: ActiveTab::Logs, logs_tab: crate::state::LogsTab::ChannelLedger, ..Default::default() };
			AppCtx::new(conn, Forms::default(), nav, Prefs::default(), false)
		});
		use_hook(move || {
			let mut forms = ctx.forms;
			forms.write().channel_ledger.identifier = "uid-1".into();
			let ev = |id: i64, event_type: &str, detail: &str| sc_rest_client::sc_protos::stable::ChannelLedgerEvent {
				id,
				event_type: event_type.into(),
				occurred_at_ms: 1_790_000_000_000 + id,
				detail_json: detail.into(),
				..Default::default()
			};
			let mut data = ctx.data;
			data.write().channel_ledger = Some(ListChannelLedgerEventsResponse {
				events: vec![ev(1, "CHANNEL_PENDING", "{}"), ev(2, "SYNC_MESSAGE_SENT", r#"{"expected_usd":43.63}"#)],
				// Older rows exist beyond the loaded page.
				overview: Some(sc_rest_client::sc_protos::stable::ChannelLedgerOverview {
					oldest_occurred_at_ms: Some(1_780_000_000_000),
					..Default::default()
				}),
				..Default::default()
			});
		});
		rsx! { CurrentTab {} }
	}

	#[test]
	fn channel_history_reads_as_sentences() {
		let mut dom = VirtualDom::new(HistoryHarness);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("Channel history"));
		assert!(html.contains("LSP published balances: target $43.63"));
		assert!(html.contains("Show technical events"));
		assert!(!html.contains("Raw JSON"), "technical cards stay hidden by default");
		assert!(html.contains(&crate::history::day_label(1_780_000_000_000)), "history start comes from the whole ledger, not the loaded page");
	}

	#[component]
	fn LocationHarness(connected: Option<bool>, last_seen_at: i64) -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("admin", &["admin"]);
			AppCtx::new(conn, Forms::default(), Nav { active_tab: ActiveTab::StableChannels, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			use sc_rest_client::sc_protos::stable::{ListStableChannelsResponse, PeerLocation, StableChannelInfo};
			let mut data = ctx.data;
			data.write().stable_channels = Some(ListStableChannelsResponse {
				channels: vec![StableChannelInfo {
					user_channel_id: "u".into(),
					counterparty: "02ab".into(),
					expected_usd: 10.0,
					expected_msats: 10_000_000,
					recent_locations: vec![PeerLocation {
						ip: "118.95.161.42".into(),
						country_code: "IN".into(),
						country_name: "India".into(),
						first_seen_at: 1_790_000_000,
						last_seen_at,
					}],
					..Default::default()
				}],
			});
			if let Some(is_connected) = connected {
				use sc_rest_client::ldk_server_grpc::{api::ListPeersResponse, types::Peer};
				let peer = Peer { node_id: "02ab".into(), is_connected, ..Default::default() };
				data.write().peers = Some(ListPeersResponse { peers: vec![peer], ..Default::default() });
			}
		});
		rsx! { CurrentTab {} }
	}

	#[test]
	fn stable_tab_shows_where_each_user_connects_from() {
		let html = render_location(None, 1_790_000_000);
		assert!(html.contains("Location"));
		assert!(html.contains("IN · India"));
		assert!(html.contains("118.95.161.42"));
		assert!(html.contains("seen "), "peer list not loaded: the cell shows when it was seen");
	}

	fn render_location(connected: Option<bool>, last_seen_at: i64) -> String {
		let mut dom = VirtualDom::new_with_props(LocationHarness, LocationHarnessProps { connected, last_seen_at });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn a_connected_wallet_hides_seen_until_its_sighting_goes_stale() {
		let now = chrono::Utc::now().timestamp();
		assert!(!render_location(Some(true), now).contains("seen "));
		assert!(render_location(Some(true), now - 3_600).contains("seen 1 hour ago"));
	}

	thread_local! {
		static OBSERVED: RefCell<Option<(u64, bool, bool, bool)>> = const { RefCell::new(None) };
	}

	#[component]
	fn InvalidationProbe() -> Element {
		let ctx = use_context_provider(|| {
			AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false)
		});
		use_hook(move || {
			let mut data = ctx.data;
			data.write().channel_ledger = Some(ListChannelLedgerEventsResponse::default());
			data.write().channel_ledger_cursor = Some("50".into());
			let mut pending = ctx.pending;
			pending.write().insert(Op::ChannelLedger);
			pending.write().insert(Op::ChannelLedgerExport);
			crate::actions::invalidate_channel_ledger(ctx);
			let d = ctx.data.peek();
			let p = ctx.pending.peek();
			OBSERVED.with(|o| {
				*o.borrow_mut() = Some((
					*ctx.ledger_gen.peek(),
					d.channel_ledger.is_none() && d.channel_ledger_cursor.is_none(),
					!p.has(Op::ChannelLedger),
					!p.has(Op::ChannelLedgerExport),
				))
			});
		});
		rsx! {}
	}

	#[test]
	fn ledger_invalidation_drops_data_and_frees_pending_slots() {
		let mut dom = VirtualDom::new(InvalidationProbe);
		dom.rebuild_in_place();
		assert_eq!(OBSERVED.with(|o| *o.borrow()), Some((1, true, true, true)));
	}

	/// Custom properties declared inside the first `{ ... }` block that follows `selector`.
	fn tokens_after(css: &str, selector: &str) -> BTreeSet<String> {
		let start = css.find(selector).expect("selector present");
		let open = start + css[start..].find('{').unwrap();
		let close = open + css[open..].find('}').unwrap();
		css[open..close]
			.lines()
			.filter_map(|line| line.trim().strip_prefix("--"))
			.filter_map(|decl| decl.split(':').next())
			.map(str::to_owned)
			.collect()
	}

	#[test]
	fn key_value_labels_keep_their_gap_from_the_value() {
		let shared = CSS.split(".kv > .k, .kv > .v {").nth(1).expect("shared key/value rule").split('}').next().unwrap();
		assert!(!shared.contains("padding:"), "a padding shorthand here resets the label's right padding to zero");
		let label = CSS.split(".kv > .k {").nth(1).expect("label rule").split('}').next().unwrap();
		assert!(label.contains("padding-right: 24px"));
	}

	#[test]
	fn every_theme_defines_the_same_tokens() {
		let dark = tokens_after(CSS, ".app[data-theme=\"dark\"] {");
		let system_light = tokens_after(CSS, ".app:not([data-theme=\"dark\"]) {");
		let forced_light = tokens_after(CSS, ".app[data-theme=\"light\"] {");
		assert!(dark.len() > 20);
		assert_eq!(dark, system_light);
		assert_eq!(dark, forced_light);
	}

	#[test]
	fn text_roles_and_accent_are_distinct() {
		let value = |block: &str, token: &str| {
			let start = CSS.find(block).unwrap();
			let body = &CSS[start..start + CSS[start..].find('}').unwrap()];
			let line = body.lines().find(|l| l.trim().starts_with(&format!("--{token}:"))).unwrap();
			line.split(':').nth(1).unwrap().trim().trim_end_matches(';').to_owned()
		};
		for block in [".app[data-theme=\"dark\"] {", ".app[data-theme=\"light\"] {"] {
			let (text, secondary, accent) = (value(block, "text"), value(block, "text-2"), value(block, "orange"));
			assert_ne!(text, secondary);
			assert_ne!(secondary, accent);
			assert_ne!(text, accent);
		}
	}

	#[component]
	fn RevenueHarness(loaded: bool) -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("admin", &["admin"]);
			AppCtx::new(conn, Forms::default(), Nav { active_tab: ActiveTab::Revenue, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			use sc_rest_client::sc_protos::revenue::{GetRevenueResponse, RevenueItem, RevenueLine};
			if !loaded {
				return;
			}
			let line = |category: &str, count: u64, total_msat: u64| RevenueLine { category: category.into(), direction: String::new(), count, total_msat };
			let items = vec![RevenueItem {
				key: "t1".into(),
				occurred_at: 1_790_000_000,
				category: "trade_fee".into(),
				direction: "in".into(),
				amount_msat: 2_000_000,
				node_id: "02ab".into(),
				payment_id: "t1".into(),
				trade_rejected: true,
				..Default::default()
			}];
			let mut data = ctx.data;
			let mut d = data.write();
			d.revenue_items = items.clone();
			d.revenue = Some(GetRevenueResponse {
				lines: vec![line("trade_fee", 1, 2_000_000), line("trade_fee_rejected", 1, 2_000_000), line("channel_funding_fee", 1, 3_000_000), line("jit_open_fee", 2, 574_000), line("stability_out", 1, 50_000_000), line("close_fee", 1, 1_000_000), line("claim_sweep_fee", 2, 400_000)],
				items,
				next_cursor: None,
				snapshot_at: crate::format::now_secs() as i64,
				partial: false,
				untracked: vec!["onchain_fee".into(), "close_fee_bump".into()],
				item_count: 1,
			});
		});
		rsx! { CurrentTab {} }
	}

	fn render_revenue(loaded: bool) -> String {
		let mut dom = VirtualDom::new_with_props(RevenueHarness, RevenueHarnessProps { loaded });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn revenue_tab_shows_earned_spent_net_and_the_peg_apart() {
		let html = render_revenue(true);
		assert!(html.contains("1 rejected · show</button>"), "the rejected count filters the list to those trades");
		assert!(html.contains(">Rejected trades</button>"), "a chip for rejected trades");
		for text in ["Earned", "Spent", "Net", "Stability net", "Stability payments, not revenue", "JIT channel opens", "574 sats", "2 opens · 287 sats each", "not tracked", "Trade fee", "Activity"] {
			assert!(html.contains(text), "missing {text}");
		}
		assert!(!html.contains("free opening"), "the always-zero JIT fee line is gone");
		assert!(html.contains("Trade and routing fees") && !html.contains("JIT fees"), "no JIT earnings while opens are free");
		assert!(html.contains("\u{2264} \u{2212}2,974 sats"), "net is a ceiling: 2,000 earned − 4,974 known spent, on-chain fees untracked");
		assert!(html.contains("\u{2265} 4,974 sats"), "spent is a floor");
		assert!(html.contains("At most, as some fees are not tracked"));
		for text in ["Channel closes", "Close fee bumps", "Claims &", ">Channel close</button>", ">Claim or sweep</button>"] {
			assert!(html.contains(text), "missing {text}");
		}
		assert_eq!(html.matches("not tracked on this node").count(), 2, "on-chain fees and close fee bumps are unknown, never 0");
		assert!(html.contains("\u{2212}50,000 sats"), "stability net is negative");
		assert!(html.contains(">Refund<"), "a rejected trade fee row offers Refund");
		assert!(html.contains("not tracked on this node"), "an untracked category never reads as zero");
	}

	#[test]
	fn revenue_tab_without_data_offers_refresh() {
		let html = render_revenue(false);
		assert!(html.contains("Refresh"));
	}

	#[component]
	fn RefundDialogHarness() -> Element {
		let ctx = use_context_provider(|| AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false));
		use_hook(move || {
			let mut forms = ctx.forms;
			forms.write().refund_trade_fee = crate::state::RefundTradeFeeForm { trade_payment_id: "t1".into(), amount_msat: 2_000_000, node_id: "02ab".into() };
		});
		rsx! { crate::ui::revenue::RefundTradeFeeDialog {} }
	}

	#[component]
	fn ReleaseDialogHarness() -> Element {
		let ctx = use_context_provider(|| AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false));
		use_hook(move || {
			let mut forms = ctx.forms;
			forms.write().release_stability_payment =
				crate::state::ReleaseStabilityPaymentForm { payment_id: "p1".into(), summary: "LSP sent 520 sats to keep the peg".into(), ..Default::default() };
		});
		rsx! { crate::ui::channel_ledger::ReleaseStabilityPaymentDialog {} }
	}

	#[component]
	fn ReleaseConfirmHarness() -> Element {
		let ctx = use_context_provider(|| AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false));
		use_hook(move || {
			let mut forms = ctx.forms;
			forms.write().release_stability_payment = crate::state::ReleaseStabilityPaymentForm {
				payment_id: "p1".into(),
				summary: "LSP sent 520 sats to keep the peg".into(),
				confirming: Some(false),
				notice: "The channel holds 62500 sats".into(),
			};
		});
		rsx! { crate::ui::channel_ledger::ReleaseStabilityPaymentDialog {} }
	}

	#[test]
	fn the_release_dialog_names_the_payment_and_offers_both_answers() {
		let mut dom = VirtualDom::new(ReleaseDialogHarness);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("LSP sent 520 sats to keep the peg"));
		assert!(html.contains("It arrived") && html.contains("It did not arrive") && !html.contains("Confirm:"));
		assert!(html.contains("pays the user twice"));

		// Once the daemon has returned the figures, only that answer can be confirmed.
		let mut dom = VirtualDom::new(ReleaseConfirmHarness);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("The channel holds 62500 sats"));
		assert!(html.contains("Confirm: it did not arrive") && html.contains("Back"));
		assert!(!html.contains("It arrived") && !html.contains("Confirm: it arrived"));
	}

	#[test]
	fn a_release_is_sent_as_confirmed_only_for_the_answer_the_figures_were_shown_for() {
		let mut form = crate::state::ReleaseStabilityPaymentForm { payment_id: "p1".into(), ..Default::default() };
		for arrived in [true, false] {
			let first = crate::actions::release_request(&form, arrived);
			assert_eq!((first.payment_id.as_str(), first.acknowledged), ("p1", false));
			assert_eq!(first.decision, if arrived { "arrived" } else { "not_arrived" });
		}
		form.confirming = Some(false);
		assert!(crate::actions::release_request(&form, false).acknowledged);
		assert!(!crate::actions::release_request(&form, true).acknowledged, "the figures were shown for the other answer");
	}

	#[test]
	fn figures_for_one_payment_never_reach_the_dialog_of_another() {
		// The operator cancelled payment A's dialog while its figures were loading and opened payment B's.
		let mut form = crate::state::ReleaseStabilityPaymentForm { payment_id: "B".into(), summary: "payment B".into(), ..Default::default() };
		assert!(!crate::actions::show_release_preview(&mut form, "A", false, "The channel holds 1 sats".into()));
		assert_eq!((form.confirming, form.notice.as_str()), (None, ""));
		assert!(!crate::actions::release_request(&form, false).acknowledged);

		assert!(crate::actions::show_release_preview(&mut form, "B", false, "The channel holds 2 sats".into()));
		assert_eq!((form.confirming, form.notice.as_str()), (Some(false), "The channel holds 2 sats"));

		// A's release finishing must not close or clear B's dialog either.
		assert!(!crate::actions::finish_release(&mut form, "A"));
		assert_eq!((form.payment_id.as_str(), form.confirming), ("B", Some(false)));
		assert!(crate::actions::finish_release(&mut form, "B"));
		assert!(form.payment_id.is_empty() && form.confirming.is_none() && form.notice.is_empty());
	}

	#[test]
	fn the_refund_dialog_names_the_amount_and_the_user() {
		let mut dom = VirtualDom::new(RefundDialogHarness);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("Send 2,000 sats back to"));
		assert!(html.contains("Send refund"));
	}

	const PAUSED_SINCE_MS: i64 = 1_764_200_000_000;

	/// A stable user on the Stable tab whose books are in `state`.
	fn books_channel(uid: &str, state: Option<&str>, gap_sats: u64, kind: Option<&str>, accepted_sats: u64) -> sc_rest_client::sc_protos::stable::StableChannelInfo {
		sc_rest_client::sc_protos::stable::StableChannelInfo {
			channel_id: format!("7c3e9a{uid}"),
			user_channel_id: uid.into(),
			counterparty: format!("02{uid}"),
			expected_usd: 50.0,
			expected_msats: 50_000_000,
			booked_sats: state.map(|_| 50_000),
			books_state: state.map(str::to_owned),
			books_gap_sats: state.map(|_| gap_sats),
			books_gap_since_ms: (gap_sats > 0).then_some(PAUSED_SINCE_MS),
			books_accepted_gap_sats: state.map(|_| accepted_sats),
			books_gap_kind: kind.map(str::to_owned),
			..Default::default()
		}
	}

	#[component]
	fn BooksHarness(channels: Vec<sc_rest_client::sc_protos::stable::StableChannelInfo>, permissions: Vec<&'static str>) -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("ops", &permissions);
			AppCtx::new(conn, Forms::default(), Nav { active_tab: ActiveTab::StableChannels, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			let mut data = ctx.data;
			data.write().stable_channels = Some(sc_rest_client::sc_protos::stable::ListStableChannelsResponse { channels: channels.clone() });
		});
		rsx! { CurrentTab {} }
	}

	fn render_books(channels: Vec<sc_rest_client::sc_protos::stable::StableChannelInfo>) -> String {
		render_books_as(channels, &["admin"])
	}

	fn render_books_as(channels: Vec<sc_rest_client::sc_protos::stable::StableChannelInfo>, permissions: &[&'static str]) -> String {
		let mut dom = VirtualDom::new_with_props(BooksHarness, BooksHarnessProps { channels, permissions: permissions.to_vec() });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn a_paused_channel_shows_its_gap_and_a_resolve_button() {
		let since = crate::format::local_datetime((PAUSED_SINCE_MS / 1000) as u64);
		let html = render_books(vec![
			books_channel("41", Some("paused"), 20_000, Some("balance"), 500),
			books_channel("42", Some("paused"), 12_000, Some("backing"), 0),
			books_channel("43", Some("paused"), 7_000, None, 0),
		]);
		assert!(html.contains(">Paused</span>"));
		assert!(html.contains(&format!("Paused since {since}: the user holds 20,000 sats less than the books")));
		assert!(html.contains(&format!("Paused since {since}: the stable part is 12,000 sats above the books")));
		assert!(html.contains(&format!("Paused since {since}: the user holds 7,000 sats less than the books")), "a gap of unknown kind reads as the balance's");
		assert_eq!(html.matches("Resolve</button>").count(), 3, "every paused row offers Resolve");
		assert!(!html.contains("Accepted gap"), "a paused row shows its gap, not what was accepted before");
		let read_only = render_books_as(vec![books_channel("41", Some("paused"), 20_000, Some("balance"), 500)], &READONLY_PERMISSIONS);
		assert!(read_only.contains(">Paused</span>") && !read_only.contains("Resolve</button>"), "a token without channels:manage sees the gap but can't resolve it");
	}

	#[test]
	fn healthy_channels_show_no_resolve_button() {
		let html = render_books(vec![
			books_channel("51", Some("ok"), 0, None, 1_200),
			books_channel("52", Some("watching"), 9_000, Some("balance"), 0),
			books_channel("53", None, 0, None, 0),
		]);
		assert!(html.contains(">Books OK</span>") && html.contains(">Checking</span>"));
		assert!(html.contains("Accepted gap: 1,200 sats"));
		assert_eq!(html.matches("Accepted gap").count(), 1, "only a gap that was kept is shown");
		assert!(!html.contains(">Paused</span>") && !html.contains("Paused since"));
		assert!(!html.contains("Resolve</button>"));
	}

	#[component]
	fn ResolveDialogHarness(form: crate::state::ResolveBooksGapForm) -> Element {
		let ctx = use_context_provider(|| AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false));
		use_hook(move || {
			let mut forms = ctx.forms;
			forms.write().resolve_books_gap = form.clone();
		});
		rsx! { crate::ui::stable_channels::ResolveBooksGapDialog {} }
	}

	fn render_resolve(form: crate::state::ResolveBooksGapForm) -> String {
		let mut dom = VirtualDom::new_with_props(ResolveDialogHarness, ResolveDialogHarnessProps { form });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	fn paused_form() -> crate::state::ResolveBooksGapForm {
		crate::state::ResolveBooksGapForm {
			channel_id: "7c3e9a41".into(),
			user: "02ab41".into(),
			booked_sats: 50_000,
			gap_sats: 20_000,
			since_ms: Some(PAUSED_SINCE_MS),
			..Default::default()
		}
	}

	fn previewed(choice: i32) -> crate::state::BooksPreview {
		use sc_rest_client::sc_protos::stable::ResolveBooksGapResponse;
		let figures = ResolveBooksGapResponse {
			ok: false,
			status: "The books hold 50,200 sats for the user and the channel 30,100 sats, with 50,000 sats of backing: a gap of 20,100 sats. Confirm to apply".into(),
			needs_acknowledgement: true,
			booked_sats: 50_200,
			actual_sats: 30_100,
			gap_sats: 20_100,
			new_expected_usd: Some(50.0),
			new_backing_sats: Some(29_900),
		};
		crate::state::BooksPreview { choice, figures }
	}

	#[test]
	fn the_resolve_dialog_offers_the_three_choices() {
		let html = render_resolve(paused_form());
		assert!(html.contains("Resolve the gap on this channel"));
		let since = crate::format::local_datetime((PAUSED_SINCE_MS / 1000) as u64);
		assert!(html.contains(&format!("Paused since {since}: the user holds 20,000 sats less than the books")));
		for text in [
			"The user spent it",
			"Set the books to the balance; the target is cut if the books fall below the stable part.",
			"The user paid the LSP",
			"Set the books to the balance and lower the stable part; the target is kept.",
			"Keep the books",
			"Keep the books and the gap; payments resume, and the alarm returns only if the gap grows.",
		] {
			assert!(html.contains(text), "missing {text}");
		}
		assert!(html.contains(">Preview</button>"));
		assert!(!html.contains("Confirm</button>"), "nothing to confirm before a preview");
	}

	#[test]
	fn the_resolve_dialog_shows_the_preview_figures_before_confirming() {
		let mut form = paused_form();
		form.choice = Some(2);
		form.preview = Some(previewed(2));
		form.latest_price = Some(100_000.0);
		let html = render_resolve(form.clone());
		for text in ["Books now", "50,200 sats", "Balance now", "30,100 sats", "Gap now", "20,100 sats", "Target after", "$50.00", "Stable part after", "29,900 sats", "a gap of 20,100 sats. Confirm to apply"] {
			assert!(html.contains(text), "missing {text}");
		}
		assert!(html.contains("The next stability check tops the stable part back up to the target at the current price."));
		assert!(html.contains(">Preview</button>") && html.contains("Confirm</button>"));

		// Picking another choice drops figures that were for the old one.
		form.choose(1);
		assert!(form.preview.is_none());
		let html = render_resolve(form.clone());
		assert!(!html.contains("Confirm</button>") && !html.contains("Confirm to apply") && !html.contains("30,100 sats"));
		assert!(!html.contains("tops the stable part back up"));

		// Figures for the spend choice carry no top-up line.
		form.preview = Some(previewed(1));
		let html = render_resolve(form);
		assert!(html.contains("Confirm</button>") && !html.contains("tops the stable part back up"));
	}

	#[test]
	fn the_resolve_dialog_mentions_the_next_top_up_only_when_one_is_due() {
		let shows_top_up = |new_backing_sats: u64, latest_price: Option<f64>| {
			let mut form = paused_form();
			form.choice = Some(2);
			let mut preview = previewed(2);
			preview.figures.new_backing_sats = Some(new_backing_sats);
			form.preview = Some(preview);
			form.latest_price = latest_price;
			render_resolve(form).contains("The next stability check tops the stable part back up to the target at the current price.")
		};
		// A $50 target on 29,900 sats at $100k is $20.10 short: the next check tops it up.
		assert!(shows_top_up(29_900, Some(100_000.0)));
		// At par, or short by less than the $0.25 a stability payment needs, nothing is topped up.
		assert!(!shows_top_up(50_000, Some(100_000.0)));
		assert!(!shows_top_up(49_800, Some(100_000.0)));
		// At $170k the same 29,900 sats hold the target.
		assert!(!shows_top_up(29_900, Some(170_000.0)));
		// Without a price nothing can be said.
		assert!(!shows_top_up(29_900, None));
	}

	#[test]
	fn a_resolve_confirm_echoes_the_figures_its_preview_showed() {
		let mut form = paused_form();
		assert!(crate::actions::books_resolution_request(&form, false).is_none(), "no choice, no request");
		form.choose(2);
		form.reason = "  paid the LSP's invoice  ".into();
		let preview = crate::actions::books_resolution_request(&form, false).unwrap();
		assert_eq!((preview.channel_id.as_str(), preview.choice, preview.acknowledged), ("7c3e9a41", 2, false));
		assert_eq!((preview.expected_actual_sats, preview.expected_gap_sats, preview.reason.as_deref()), (None, None, Some("paid the LSP's invoice")));
		assert_eq!((preview.expected_new_expected_usd, preview.expected_new_backing_sats), (None, None));
		assert!(!crate::actions::books_resolution_request(&form, true).unwrap().acknowledged, "a confirm with nothing previewed only asks for the figures");

		let figures = previewed(2).figures;
		assert!(crate::actions::preview_books_resolution(&mut form, "7c3e9a41", 2, figures));
		let confirm = crate::actions::books_resolution_request(&form, true).unwrap();
		assert_eq!((confirm.choice, confirm.acknowledged, confirm.expected_actual_sats, confirm.expected_gap_sats), (2, true, Some(30_100), Some(20_100)));
		assert_eq!((confirm.expected_new_expected_usd, confirm.expected_new_backing_sats), (Some(50.0), Some(29_900)), "the target and stable part previewed");
		assert_eq!(confirm.reason.as_deref(), Some("paid the LSP's invoice"));

		// The daemon found other figures at the confirm: they become the preview, and the next confirm echoes them.
		let moved = sc_rest_client::sc_protos::stable::ResolveBooksGapResponse { actual_sats: 29_000, gap_sats: 21_000, new_backing_sats: Some(29_000), ..previewed(2).figures };
		assert!(crate::actions::preview_books_resolution(&mut form, "7c3e9a41", 2, moved));
		let again = crate::actions::books_resolution_request(&form, true).unwrap();
		assert_eq!((again.expected_actual_sats, again.expected_gap_sats), (Some(29_000), Some(21_000)));
		assert_eq!((again.expected_new_expected_usd, again.expected_new_backing_sats), (Some(50.0), Some(29_000)));

		// Another choice needs its own preview.
		form.choose(3);
		let other = crate::actions::books_resolution_request(&form, true).unwrap();
		assert_eq!((other.choice, other.acknowledged, other.expected_actual_sats), (3, false, None));
		form.reason = "   ".into();
		assert_eq!(crate::actions::books_resolution_request(&form, false).unwrap().reason, None, "a blank reason is left out");
	}

	#[test]
	fn resolve_figures_for_one_channel_or_choice_never_reach_another() {
		let mut form = paused_form();
		form.choose(1);
		// The operator moved on to another channel, or another choice, while the figures were loading.
		assert!(!crate::actions::preview_books_resolution(&mut form, "7c3e9a99", 1, previewed(1).figures));
		assert!(!crate::actions::preview_books_resolution(&mut form, "7c3e9a41", 2, previewed(2).figures));
		assert!(form.preview.is_none());
		assert!(crate::actions::preview_books_resolution(&mut form, "7c3e9a41", 1, previewed(1).figures));

		// A resolution of another channel finishing must not close or clear this dialog.
		assert!(!crate::actions::finish_books_resolution(&mut form, "7c3e9a99"));
		assert_eq!((form.channel_id.as_str(), form.choice), ("7c3e9a41", Some(1)));
		assert!(crate::actions::finish_books_resolution(&mut form, "7c3e9a41"));
		assert!(form.channel_id.is_empty() && form.choice.is_none() && form.preview.is_none());
	}

	use sc_rest_client::ldk_server_grpc::permissions::{INVOICE_PERMISSIONS, READONLY_PERMISSIONS};

	/// A logged-in session with these permissions, over one channel, stable user, peer and refundable trade.
	#[component]
	fn SessionHarness(tab: ActiveTab, permissions: Vec<&'static str>) -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("ops", &permissions);
			AppCtx::new(conn, Forms::default(), Nav { active_tab: tab, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			use sc_rest_client::ldk_server_grpc::api::ListPeersResponse;
			use sc_rest_client::ldk_server_grpc::types::Peer;
			use sc_rest_client::sc_protos::revenue::{GetRevenueResponse, RevenueItem};
			use sc_rest_client::sc_protos::stable::{ListStableChannelsResponse, StableChannelInfo};
			let mut data = ctx.data;
			let mut d = data.write();
			d.channels = Some(ListChannelsResponse {
				channels: vec![Channel { channel_id: "c7".into(), user_channel_id: "7".into(), counterparty_node_id: "02aa".into(), channel_value_sats: 1_000_000, is_channel_ready: true, is_usable: true, ..Default::default() }],
			});
			d.stable_channels = Some(ListStableChannelsResponse {
				channels: vec![StableChannelInfo { user_channel_id: "7".into(), channel_id: "c7".into(), counterparty: "02aa".into(), expected_usd: 50.0, expected_msats: 50_000_000, ..Default::default() }],
			});
			d.peers = Some(ListPeersResponse { peers: vec![Peer { node_id: "02aa".into(), address: "203.0.113.9:9735".into(), is_connected: true, ..Default::default() }], ..Default::default() });
			let rejected = RevenueItem { key: "t1".into(), occurred_at: 1_790_000_000, category: "trade_fee".into(), direction: "in".into(), amount_msat: 2_000_000, node_id: "02ab".into(), payment_id: "t1".into(), trade_rejected: true, ..Default::default() };
			d.revenue_items = vec![rejected.clone()];
			d.revenue = Some(GetRevenueResponse { items: vec![rejected], item_count: 1, snapshot_at: crate::format::now_secs() as i64, ..Default::default() });
		});
		rsx! { CurrentTab {} }
	}

	fn render_as(tab: ActiveTab, permissions: &[&'static str]) -> String {
		let mut dom = VirtualDom::new_with_props(SessionHarness, SessionHarnessProps { tab, permissions: permissions.to_vec() });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	/// The notice a page shows for a token without its permission (SSR escapes the apostrophe).
	fn says_no_access(html: &str) -> bool {
		html.contains("This token can&#39;t see this") || html.contains("This token can't see this")
	}

	#[test]
	fn a_read_only_session_shows_no_send_or_edit_controls() {
		let readonly = &READONLY_PERMISSIONS;
		let lightning = render_as(ActiveTab::Lightning, readonly);
		for text in ["BOLT11 send", "BOLT11 receive", "BOLT12 send", "BOLT12 receive", "Keysend", "Pay invoice", "Generate invoice"] {
			assert!(!lightning.contains(text), "Lightning shows {text}");
		}
		assert!(says_no_access(&lightning) && lightning.contains("needs payments:send or invoices:create"));
		let onchain = render_as(ActiveTab::Onchain, readonly);
		for text in ["Send on-chain", "Generate address", "Send</button>", "Receive</button>"] {
			assert!(!onchain.contains(text), "On-chain shows {text}");
		}
		assert!(onchain.contains("Transaction history"), "the read-only history tab stays");
		let stable = render_as(ActiveTab::StableChannels, readonly);
		assert!(stable.contains("Stable channels") && stable.contains("History</button>"), "the stable table still reads");
		for text in ["Edit stable channel", "Edit this channel", ">Submit<"] {
			assert!(!stable.contains(text), "Stable shows {text}");
		}
		let channels = render_as(ActiveTab::Channels, readonly);
		assert!(channels.contains("1 of 1 channel(s)"));
		assert!(!channels.contains("Open channel") && !channels.contains("Channel actions"));
		let peers = render_as(ActiveTab::Peers, readonly);
		assert!(peers.contains("Connected peers: 1"));
		assert!(!peers.contains("Connect peer") && !peers.contains(">Disconnect<"));
		let revenue = render_as(ActiveTab::Revenue, readonly);
		assert!(revenue.contains("Activity") && !revenue.contains(">Refund<"));
	}

	#[component]
	fn LogsHarness(tab: crate::state::LogsTab, permissions: Vec<&'static str>) -> Element {
		use_context_provider(|| {
			let nav = Nav { active_tab: ActiveTab::Logs, logs_tab: tab, ..Default::default() };
			AppCtx::new(Connection::signed_in("ops", &permissions), Forms::default(), nav, Prefs::default(), false)
		});
		rsx! { CurrentTab {} }
	}

	#[test]
	fn a_page_the_token_cannot_read_shows_which_permission_it_needs() {
		let payments = render_as(ActiveTab::Payments, &["node:read"]);
		assert!(says_no_access(&payments) && payments.contains("needs payments:read"));
		assert!(!payments.contains("No payment data available"), "a missing permission is not an empty table");
		let mut dom = VirtualDom::new_with_props(LogsHarness, LogsHarnessProps { tab: crate::state::LogsTab::Ldk, permissions: READONLY_PERMISSIONS.to_vec() });
		dom.rebuild_in_place();
		let ldk_log = dioxus_ssr::render(&dom);
		assert!(says_no_access(&ldk_log) && ldk_log.contains("needs admin"));
		let node = render_as(ActiveTab::NodeInfo, &["payments:read"]);
		assert!(node.contains("needs node:read") && node.contains("Chain source"), "local config still shows");
	}

	#[test]
	fn overview_cards_the_token_cannot_read_say_what_they_need() {
		let html = render_as(ActiveTab::Overview, &["node:read", "channels:read"]);
		assert!(html.contains("Stable users") && html.contains("needs payments:read"), "Net this week needs payments:read");
		let html = render_as(ActiveTab::Overview, &["node:read"]);
		assert!(html.contains("needs channels:read"), "stable users, room to grow and the feed need channels:read");
		assert!(!says_no_access(&render_as(ActiveTab::Overview, &["admin"])), "an admin sees every card");
	}

	#[test]
	fn an_admin_session_shows_every_control() {
		let admin: &[&'static str] = &["admin"];
		let lightning = render_as(ActiveTab::Lightning, admin);
		for text in ["BOLT11 send", "BOLT11 receive", "BOLT12 send", "BOLT12 receive", "Keysend", "Pay invoice"] {
			assert!(lightning.contains(text), "Lightning lacks {text}");
		}
		let onchain = render_as(ActiveTab::Onchain, admin);
		for text in ["Send on-chain", "Send</button>", "Receive</button>", "History</button>"] {
			assert!(onchain.contains(text), "On-chain lacks {text}");
		}
		let stable = render_as(ActiveTab::StableChannels, admin);
		for text in ["Edit stable channel", "Edit this channel", ">Submit<"] {
			assert!(stable.contains(text), "Stable lacks {text}");
		}
		let channels = render_as(ActiveTab::Channels, admin);
		assert!(channels.contains("Open channel") && channels.contains("Channel actions"));
		let peers = render_as(ActiveTab::Peers, admin);
		assert!(peers.contains("Connect peer") && peers.contains(">Disconnect<"));
		assert!(render_as(ActiveTab::Revenue, admin).contains(">Refund<"));
		for (_, tabs) in ActiveTab::GROUPS {
			for tab in tabs.iter().copied() {
				assert!(!says_no_access(&render_as(tab, admin)), "{tab:?} refuses an admin");
			}
		}
	}

	#[test]
	fn a_token_that_can_only_receive_sees_only_the_receive_flows() {
		let invoice = &INVOICE_PERMISSIONS;
		let lightning = render_as(ActiveTab::Lightning, invoice);
		assert!(lightning.contains("BOLT11 receive") && lightning.contains("Generate invoice"), "the first allowed flow opens");
		assert!(!lightning.contains("BOLT11 send") && !lightning.contains("Pay invoice"));
		let onchain = render_as(ActiveTab::Onchain, invoice);
		assert!(onchain.contains("Generate address") && !onchain.contains("Send on-chain"));
	}

	#[component]
	fn TopBarHarness(name: &'static str, permissions: Vec<&'static str>) -> Element {
		use_context_provider(|| AppCtx::new(Connection::signed_in(name, &permissions), Forms::default(), Nav::default(), Prefs::default(), false));
		rsx! { TopBar {} }
	}

	fn render_topbar(name: &'static str, permissions: &[&'static str]) -> String {
		let mut dom = VirtualDom::new_with_props(TopBarHarness, TopBarHarnessProps { name, permissions: permissions.to_vec() });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn the_header_names_the_token_and_marks_a_read_only_session() {
		let viewer = render_topbar("ops-viewer", &READONLY_PERMISSIONS);
		assert!(viewer.contains("ops-viewer") && viewer.contains("read-only"));
		let admin = render_topbar("sc-gui-admin-1", &["admin"]);
		assert!(admin.contains("sc-gui-admin-1") && !admin.contains("read-only"));
		assert!(!render_topbar("payer", &["node:read", "payments:send"]).contains("read-only"));
		assert!(!render_topbar("token-admin", &["node:read", "macaroons:manage"]).contains("read-only"));
		assert!(!render_topbar("signer", &["node:read", "messages:sign"]).contains("read-only"));
	}
}
