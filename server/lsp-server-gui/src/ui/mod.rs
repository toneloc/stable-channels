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
#[cfg(not(target_arch = "wasm32"))]
pub mod qr;
pub mod settings;
pub mod shell;
pub mod stable_channels;
pub mod tools;
#[cfg(not(target_arch = "wasm32"))]
pub mod lock;
#[cfg(not(target_arch = "wasm32"))]
pub mod wallet;
pub mod widgets;

use dioxus::prelude::*;

use sc_rest_client::sc_protos::access::LIST_TOKENS_PATH;
use crate::actions;
use crate::format::now_secs;
use crate::platform;
use crate::shell::Side;
use crate::state::{
	ActiveTab, AppCtx, Connection, ConnectionStatus, Dialog, DisplayUnit, Drawer, Forms, Nav,
};
use widgets::Icon;

const CSS: &str = include_str!("../../assets/app.css");

/// Initial connection settings, form state and whether to auto-connect on launch.
#[cfg(target_arch = "wasm32")]
pub fn startup() -> (Connection, Forms, bool) {
	(Connection::new(), Forms::default(), false)
}

/// Initial connection settings, form state and whether to auto-connect on launch.
#[cfg(not(target_arch = "wasm32"))]
pub fn startup() -> (Connection, Forms, bool) {
	let remembered = crate::files::app_dir().and_then(|dir| crate::profile::load(&dir));
	start_with(crate::config::find_and_load_config(), remembered)
}

/// A config that the app was started with or beside comes before the remembered login.
#[cfg(not(target_arch = "wasm32"))]
pub fn start_with(
	found: Option<(std::path::PathBuf, crate::config::GuiConfig)>, remembered: Option<crate::profile::LspProfile>,
) -> (Connection, Forms, bool) {
	use crate::profile::LspProfile;

	let mut conn = Connection::new();
	let mut forms = Forms::default();
	let (config, kept) = match (found, remembered) {
		(Some((path, config)), remembered) => {
			let kept = remembered == Some(LspProfile::Local { config_path: path.clone() });
			conn.saved = remembered.is_some();
			conn.remember = kept || !conn.saved;
			(Some((path, config)), kept)
		},
		(None, Some(LspProfile::Local { config_path })) => {
			conn.config_file_path = Some(config_path.display().to_string());
			// When the file can't be read now, the login by itself says so and tries again.
			(crate::config::load_config(&config_path).ok().map(|config| (config_path, config)), true)
		},
		(None, Some(LspProfile::Remote { address, network, certificate })) => {
			conn.server_url = address;
			conn.network = network;
			conn.cert_pem = certificate;
			(None, true)
		},
		(None, None) => return (conn, forms, false),
	};
	if let Some((path, config)) = config {
		conn.config_file_path = Some(path.display().to_string());
		conn.server_url = config.server_url;
		conn.token = config.token;
		conn.tls_cert_path = config.tls_cert_path;
		conn.own_token();
		conn.network = config.network;
		forms.chain_source = crate::state::ChainSourceForm::from_config(&config.chain_source);
		conn.chain_source = config.chain_source;
	}
	if kept {
		conn.mark_kept();
	}
	(conn, forms, true)
}

#[component]
pub fn App() -> Element {
	let ctx = use_context_provider(|| {
		let (conn, forms, auto_connect) = startup();
		let mut prefs = platform::load_prefs();
		let parts = crate::shell::Parts::on_this_computer(&prefs, auto_connect);
		let first = parts.first();
		if first == Side::Lsp {
			prefs.side = first;
		}
		// First launch with no connection to auto-attempt: land on Settings so connecting is obvious.
		let nav = Nav {
			active_tab: if auto_connect { ActiveTab::Overview } else { ActiveTab::Settings },
			..Default::default()
		};
		let mut ctx = AppCtx::new(conn, forms, nav, prefs, auto_connect);
		ctx.parts.set(parts);
		ctx.open_side.set(first);
		ctx
	});

	#[cfg(not(target_arch = "wasm32"))]
	{
		let wallet = use_context_provider(crate::wallet::WalletCtx::new);
		use_hook(move || {
			let has_wallet = ctx.parts.peek().wallet;
			let mut state = wallet.state;
			if has_wallet {
				state.set(crate::wallet::WalletState::Opening);
			}
			wallet.lock.start(ctx.prefs.peek().has_lock, move || {
				if has_wallet {
					// Opening only starts from another state.
					state.set(crate::wallet::WalletState::None);
					crate::wallet::open(ctx, wallet, wallet_engine::engine::OpenMode::Existing);
				}
			});
		});
	}

	// Auto-connect once if a daemon config was found at startup.
	use_hook(move || {
		if ctx.conn.peek().is_kept() {
			actions::connect_saved(ctx);
		} else if *ctx.auto_connect.peek() {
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
				actions::retry_login(ctx);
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
				if tick % 10 == 0 && ctx.side_peek() == Side::Lsp {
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
						conn.write().own_token();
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

	#[cfg(not(target_arch = "wasm32"))]
	crate::tray::use_window_events(ctx, use_context::<crate::wallet::WalletCtx>());
	#[cfg(not(target_arch = "wasm32"))]
	shell::use_keys(ctx, use_context::<crate::wallet::WalletCtx>());
	#[cfg(not(target_arch = "wasm32"))]
	crate::lock::use_lock(ctx, use_context::<crate::wallet::WalletCtx>());
	#[cfg(not(target_arch = "wasm32"))]
	shell::use_window_size(ctx);

	rsx! {
		document::Style { {CSS} }
		shell::Shell {}
		{outside_the_page(ctx)}
	}
}

/// What only the desktop has: the icon that stays when the window is closed.
#[cfg(not(target_arch = "wasm32"))]
fn outside_the_page(ctx: AppCtx) -> Element {
	rsx! {
		if ctx.parts.read().wallet {
			crate::tray::TrayIcon {}
		}
	}
}

#[cfg(target_arch = "wasm32")]
fn outside_the_page(_ctx: AppCtx) -> Element {
	rsx! {}
}

#[component]
pub fn CurrentTab() -> Element {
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
pub fn Sidebar() -> Element {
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
			shell::WalletCorner {}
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
pub fn TopBar() -> Element {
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

#[component]
pub fn Dialogs() -> Element {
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
		Some(Dialog::ReviewStableCuts) => rsx! { stable_channels::ReviewStableCutsDialog {} },
		None => rsx! {},
	}
}

#[component]
pub fn Drawers() -> Element {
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

	#[component]
	fn CardProbe(saved: bool) -> Element {
		let ctx = use_context_provider(|| {
			let mut conn = Connection::new();
			if saved {
				conn.mark_kept();
			}
			AppCtx::new(conn, Forms::default(), Nav::default(), Prefs::default(), false)
		});
		let _ = ctx;
		rsx! { settings::Settings {} }
	}

	#[test]
	fn the_connection_card_offers_to_remember_and_to_forget() {
		for saved in [false, true] {
			let mut dom = VirtualDom::new_with_props(CardProbe, CardProbeProps { saved });
			dom.rebuild_in_place();
			let html = dioxus_ssr::render(&dom);
			assert!(html.contains("Remember this login"));
			assert_eq!(html.contains("Forget this LSP"), saved);
			assert_eq!(html.contains("Saved in your keychain"), saved, "the empty field says where the token is");
		}
	}

	#[cfg(not(target_arch = "wasm32"))]
	#[test]
	fn a_config_that_was_found_comes_before_the_remembered_login() {
		use crate::profile::LspProfile;
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("sc-config.toml");
		std::fs::write(&file, "[node]\nnetwork = \"signet\"\nrest_service_address = \"127.0.0.1:3111\"\n[storage.disk]\ndir_path = \"data\"\n").unwrap();
		let found = || Some((file.clone(), crate::config::load_config(&file).unwrap()));
		let remote = || LspProfile::Remote { address: "203.0.113.5:3002".into(), network: "bitcoin".into(), certificate: "CERT".into() };

		let (conn, _, auto) = start_with(found(), Some(remote()));
		assert!(conn.server_url.contains("3111") && auto && !conn.is_kept());
		assert!(conn.saved && !conn.remember, "the other login stays as it is and can be forgotten");
		let (conn, _, auto) = start_with(found(), Some(LspProfile::Local { config_path: file.clone() }));
		assert!(conn.is_kept() && auto, "it is the same one");
		let (conn, _, auto) = start_with(None, Some(remote()));
		assert!(conn.server_url == "203.0.113.5:3002" && conn.is_kept() && auto);
		let gone = dir.path().join("moved.toml");
		let (conn, _, auto) = start_with(None, Some(LspProfile::Local { config_path: gone }));
		assert!(conn.is_kept() && auto, "the login says what is wrong and tries again");
		let (conn, _, auto) = start_with(found(), None);
		assert!(!conn.saved && conn.remember && auto);
		std::fs::create_dir_all(dir.path().join("data/signet")).unwrap();
		std::fs::write(dir.path().join("data/signet/gui.macaroon"), "0201").unwrap();
		let (mut conn, _, _) = start_with(found(), None);
		assert_eq!(conn.token, "0201");
		conn.server_url = "203.0.113.5:3002".into();
		conn.check_token();
		assert_eq!(conn.token, "", "it belongs to the LSP of that config");
		assert!(!start_with(None, None).2);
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

	const DISAGREES_SINCE_MS: i64 = 1_764_200_000_000;

	/// A stable user on the Stable tab whose books are in `state`.
	fn books_channel(uid: &str, state: Option<&str>, gap_sats: u64, kind: Option<&str>) -> sc_rest_client::sc_protos::stable::StableChannelInfo {
		sc_rest_client::sc_protos::stable::StableChannelInfo {
			channel_id: format!("7c3e9a{uid}"),
			user_channel_id: uid.into(),
			counterparty: format!("02{uid}"),
			expected_usd: 50.0,
			expected_msats: 50_000_000,
			booked_sats: state.map(|_| 50_000),
			books_state: state.map(str::to_owned),
			books_gap_sats: state.map(|_| gap_sats),
			books_gap_since_ms: (gap_sats > 0).then_some(DISAGREES_SINCE_MS),
			books_gap_kind: kind.map(str::to_owned),
			books_checked_at_ms: state.map(|_| chrono::Utc::now().timestamp_millis()),
			..Default::default()
		}
	}

	#[component]
	fn BooksHarness(channels: Vec<sc_rest_client::sc_protos::stable::StableChannelInfo>) -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("ops", &["admin"]);
			AppCtx::new(conn, Forms::default(), Nav { active_tab: ActiveTab::StableChannels, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			let mut data = ctx.data;
			data.write().stable_channels = Some(sc_rest_client::sc_protos::stable::ListStableChannelsResponse { channels: channels.clone() });
		});
		rsx! { CurrentTab {} }
	}

	fn render_books(channels: Vec<sc_rest_client::sc_protos::stable::StableChannelInfo>) -> String {
		let mut dom = VirtualDom::new_with_props(BooksHarness, BooksHarnessProps { channels });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn a_disagreeing_channel_shows_its_gap_and_no_resolve_button() {
		let since = crate::format::local_datetime((DISAGREES_SINCE_MS / 1000) as u64);
		let html = render_books(vec![
			books_channel("41", Some("paused"), 20_000, Some("balance")),
			books_channel("42", Some("paused"), 12_000, Some("backing")),
			books_channel("43", Some("paused"), 7_000, None),
			books_channel("44", Some("paused"), 3_000, Some("surplus")),
		]);
		assert!(html.contains(">Disagrees</span>"));
		assert!(html.contains(&format!("Disagrees since {since}: the user holds 20,000 sats less than the books")));
		assert!(html.contains(&format!("Disagrees since {since}: the stable part is 12,000 sats above the books")));
		assert!(html.contains(&format!("Disagrees since {since}: the user holds 7,000 sats less than the books")), "a gap of unknown kind reads as the balance's");
		assert!(html.contains(&format!("Disagrees since {since}: the user holds 3,000 sats more than the books")), "money the books cannot name reads as a surplus");
		assert!(!html.contains("Resolve"), "the books only log, so there is nothing to resolve");
		assert!(!html.contains("Paused") && !html.contains("paused"));
	}

	#[test]
	fn books_badges_read_ok_checking_and_disagrees() {
		let html = render_books(vec![
			books_channel("51", Some("ok"), 0, None),
			books_channel("52", Some("watching"), 9_000, Some("balance")),
			books_channel("53", Some("paused"), 9_000, Some("balance")),
			books_channel("54", None, 0, None),
		]);
		assert!(html.contains(">Books OK</span>") && html.contains(">Checking</span>") && html.contains(">Disagrees</span>"));
		assert_eq!(html.matches("Disagrees since").count(), 1, "only a lasting gap names its figures");
		assert_eq!(html.matches("Books: 50,000 sats").count(), 3, "each badge names the books' figure");
		assert!(!html.contains("Resolve"));
	}

	#[test]
	fn books_no_pass_checks_any_more_read_as_not_checked_with_what_the_last_check_found() {
		let mut stale = books_channel("61", Some("ok"), 0, None);
		stale.books_checked_at_ms = Some(chrono::Utc::now().timestamp_millis() - 2 * 3_600_000);
		let html = render_books(vec![stale, books_channel("62", Some("ok"), 0, None)]);
		assert_eq!(html.matches(">Not checked</span>").count(), 1);
		assert_eq!(html.matches(">Books OK</span>").count(), 1, "only the recent check reads as OK");
		assert!(html.contains("Last checked 2 hours ago: Books OK"));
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

	use crate::state::{CutChoice, CutReviewResult, ReviewStableCutForm};
	use crate::ui::stable_channels::cut_fixtures::{blocked_cut, confirm_only_cut, open_cut, waiting_cut, CUT_AT_MS, CUT_CHANNEL, CUT_UID, OTHER_CUT_UID};
	use crate::ui::stable_channels::{CutRefusal, LIST_FAILED_GIVE_BACK, LIST_FAILED_REVIEW};
	use sc_rest_client::sc_protos::stable::{ListOpenStableCutsResponse, ListStableChannelsResponse, OpenStableCut, StableChannelInfo};

	const CUT_USER: &str = "03d5a1c94f7e2b6803a9e4c17f52d0b8e63a1f9c7d4b2e805a6c3f1e9d7b4a2c68";
	const OTHER_CUT_USER: &str = "02a7c4e19b3d5f6082e1c7a94b6d3f5081e2c7a94b6d3f5081e2c7a94b6d3f5081";

	/// The stable users of the cut tests: the fixture cut's channel at $900 on 900,000 sats, and another user at $50.
	fn cut_channels() -> Vec<StableChannelInfo> {
		vec![
			StableChannelInfo { channel_id: CUT_CHANNEL.into(), user_channel_id: CUT_UID.into(), counterparty: CUT_USER.into(), expected_usd: 900.0, expected_msats: 900_000_000, ..Default::default() },
			StableChannelInfo {
				channel_id: "7c1d0e6b2a9f4c3e8d5b0a1f6e2c9d4b3a8f7e6d5c4b3a2918f7e6d5c4b3a291".into(),
				user_channel_id: OTHER_CUT_UID.into(),
				counterparty: OTHER_CUT_USER.into(),
				expected_usd: 50.0,
				expected_msats: 50_000_000,
				..Default::default()
			},
		]
	}

	/// The Stable tab over `channels` and the daemon's list of open cuts, which is None until the daemon sent one.
	#[component]
	fn CutsPageHarness(channels: Vec<StableChannelInfo>, cuts: Option<Vec<OpenStableCut>>, permissions: Vec<&'static str>) -> Element {
		let ctx = use_context_provider(|| {
			let conn = Connection::signed_in("ops", &permissions);
			AppCtx::new(conn, Forms::default(), Nav { active_tab: ActiveTab::StableChannels, ..Default::default() }, Prefs::default(), false)
		});
		use_hook(move || {
			let mut data = ctx.data;
			let mut d = data.write();
			d.stable_channels = Some(ListStableChannelsResponse { channels: channels.clone() });
			d.open_stable_cuts = cuts.clone().map(|cuts| ListOpenStableCutsResponse { cuts });
		});
		rsx! { CurrentTab {} }
	}

	fn render_cuts_page(channels: Vec<StableChannelInfo>, cuts: Option<Vec<OpenStableCut>>, permissions: &[&'static str]) -> String {
		let mut dom = VirtualDom::new_with_props(CutsPageHarness, CutsPageHarnessProps { channels, cuts, permissions: permissions.to_vec() });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	/// The table row that shows `text`.
	fn table_row<'a>(html: &'a str, text: &str) -> &'a str {
		html.split("<tr").find(|row| row.contains(text)).unwrap_or_else(|| panic!("no row shows {text}"))
	}

	#[test]
	fn a_channel_with_open_cuts_shows_how_many_wait_for_a_review() {
		let other = OpenStableCut { user_channel_id: OTHER_CUT_UID.into(), ..open_cut(4_121) };
		let html = render_cuts_page(cut_channels(), Some(vec![open_cut(4_117), other, open_cut(4_130)]), &["admin"]);
		assert_eq!(html.matches(" to review</span>").count(), 2, "{html}");
		assert!(table_row(&html, "$900.00").contains(">2 cuts to review</span>"), "the channel's own count");
		assert!(table_row(&html, "$50.00").contains(">1 cut to review</span>"));
		assert_eq!(html.matches("Review cuts</button>").count(), 2);
		// A channel without an open cut has no marker, and a daemon that sent no list marks nothing.
		let one = render_cuts_page(cut_channels(), Some(vec![open_cut(4_117)]), &["admin"]);
		assert!(table_row(&one, "$900.00").contains(">1 cut to review</span>") && !table_row(&one, "$50.00").contains("to review"));
		assert_eq!(one.matches("Review cuts</button>").count(), 1);
		for cuts in [Some(Vec::new()), None] {
			let html = render_cuts_page(cut_channels(), cuts, &["admin"]);
			assert!(!html.contains("to review") && !html.contains("Review cuts") && !html.contains("See cuts"), "{html}");
		}
	}

	#[test]
	fn the_marker_shows_with_channels_read_and_reviewing_needs_channels_manage() {
		let read_only = render_cuts_page(cut_channels(), Some(vec![open_cut(4_117)]), &READONLY_PERMISSIONS);
		assert!(read_only.contains(">1 cut to review</span>"), "a token without channels:manage still sees the marker");
		assert!(read_only.contains("See cuts</button>") && !read_only.contains("Review cuts</button>"));
		let manager = render_cuts_page(cut_channels(), Some(vec![open_cut(4_117)]), &["channels:read", "channels:manage"]);
		assert!(manager.contains(">1 cut to review</span>") && manager.contains("Review cuts</button>") && !manager.contains("See cuts</button>"));
	}

	#[test]
	fn a_channel_cut_down_to_no_target_is_still_listed_with_its_marker() {
		let mut channels = cut_channels();
		channels[0].expected_usd = 0.0;
		channels[0].expected_msats = 0;
		channels.push(StableChannelInfo { user_channel_id: "189476124653200987495269098788434301048".into(), counterparty: "02ff".into(), ..Default::default() });
		let html = render_cuts_page(channels, Some(vec![open_cut(4_117)]), &["admin"]);
		assert!(html.contains(">1 cut to review</span>"), "the cut is not hidden with the channels that have no target: {html}");
		assert!(html.contains("1 channel has no stable position"), "only the channel without a cut is counted as hidden");
	}

	/// The review dialog for `form`, over the fixture channels and the daemon's list of open cuts.
	#[component]
	fn CutDialogHarness(form: ReviewStableCutForm, cuts: Option<Vec<OpenStableCut>>, permissions: Vec<&'static str>) -> Element {
		let ctx = use_context_provider(|| AppCtx::new(Connection::signed_in("ops", &permissions), Forms::default(), Nav::default(), Prefs::default(), false));
		use_hook(move || {
			let mut data = ctx.data;
			let mut d = data.write();
			d.stable_channels = Some(ListStableChannelsResponse { channels: cut_channels() });
			d.open_stable_cuts = cuts.clone().map(|cuts| ListOpenStableCutsResponse { cuts });
			let mut forms = ctx.forms;
			forms.write().review_stable_cut = form.clone();
		});
		rsx! { crate::ui::stable_channels::ReviewStableCutsDialog {} }
	}

	const CUT_MANAGER: [&str; 2] = ["channels:read", "channels:manage"];

	/// The dialog as a token with `permissions` sees it: on the fixture channel's list, or on cut `cut_id` with `choice` picked.
	fn render_cut_dialog(cut_id: Option<u64>, choice: Option<CutChoice>, cuts: Option<Vec<OpenStableCut>>, permissions: &[&'static str]) -> String {
		render_cut_form(ReviewStableCutForm { user_channel_id: CUT_UID.into(), user: CUT_USER.into(), cut_id, choice, ..Default::default() }, cuts, permissions)
	}

	fn render_cut_form(form: ReviewStableCutForm, cuts: Option<Vec<OpenStableCut>>, permissions: &[&'static str]) -> String {
		let mut dom = VirtualDom::new_with_props(CutDialogHarness, CutDialogHarnessProps { form, cuts, permissions: permissions.to_vec() });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	/// Text as the rendered page holds it.
	fn in_html(text: &str) -> String {
		text.replace('\'', "&#39;")
	}

	/// The value the dialog shows beside `label`.
	fn kv_value(html: &str, label: &str) -> Option<String> {
		let at = html.find(&format!(">{label}<"))?;
		let rest = &html[at..];
		let value = &rest[rest.find("class=\"v\"")?..];
		let value = &value[value.find('>')? + 1..];
		Some(value[..value.find('<')?].to_owned())
	}

	/// Whether the `tag` whose opening tag holds `marker` is disabled; None when the dialog has no such control.
	fn control_disabled(html: &str, tag: &str, marker: &str) -> Option<bool> {
		let opening = html.split(&format!("<{tag}")).skip(1).map(|rest| &rest[..rest.find('>').unwrap_or(rest.len())]).find(|opening| opening.contains(marker))?;
		Some(opening.contains("disabled"))
	}

	const CONFIRM_RADIO: &str = "value=\"spend\"";
	const GIVE_BACK_RADIO: &str = "value=\"not_a_spend\"";
	const SEND_BUTTON: &str = "btn primary";

	#[test]
	fn the_cut_list_shows_each_open_cut_of_the_channel_and_no_other() {
		let other = OpenStableCut { user_channel_id: OTHER_CUT_UID.into(), sats_deducted: 7_000, usd_deducted: 7.0, ..open_cut(4_121) };
		let later = OpenStableCut {
			cut_at_ms: CUT_AT_MS + 86_400_000,
			sats_deducted: 20_000,
			usd_deducted: 19.0,
			price_at_cut: 95_000.0,
			expected_usd_after: 881.0,
			backing_sats_after: 880_000,
			..confirm_only_cut(4_130, CutRefusal::TradeAfterCut)
		};
		let html = render_cut_dialog(None, None, Some(vec![open_cut(4_117), other, later, blocked_cut(4_140, CutRefusal::CheckOpen)]), &CUT_MANAGER);
		assert!(html.contains("Cuts to review") && html.contains(&in_html("on two checks in a row")), "{html}");
		// When, what it took at which price, and what it left.
		for at_ms in [CUT_AT_MS, CUT_AT_MS + 86_400_000] {
			assert!(html.contains(&crate::format::local_datetime((at_ms / 1000) as u64)), "{at_ms}");
		}
		assert_eq!(html.matches("Took 100,000 sats ($100.00) at a BTC price of $100,000.00").count(), 2);
		assert_eq!(html.matches("Left a target of $900.00 on 900,000 sats of backing").count(), 2);
		assert!(html.contains("Took 20,000 sats ($19.00) at a BTC price of $95,000.00") && html.contains("Left a target of $881.00 on 880,000 sats of backing"));
		assert!(!html.contains("7,000 sats"), "another channel's cut is not listed");
		// What the daemon's list allows for each, and one way in per cut.
		for state in [">Can be given back<", ">Can only be confirmed<", ">Cannot be reviewed now<"] {
			assert_eq!(html.matches(state).count(), 1, "{state}");
		}
		assert_eq!(html.matches("Review</button>").count(), 3);
		// A channel with no open cut left, and a list the daemon has not sent.
		assert!(render_cut_dialog(None, None, Some(Vec::new()), &CUT_MANAGER).contains("No cuts wait for a review on this channel."));
		let unloaded = render_cut_dialog(None, None, None, &CUT_MANAGER);
		assert!(unloaded.contains("The list of cuts is not loaded.") && !unloaded.contains("No cuts wait"), "{unloaded}");
	}

	#[test]
	fn a_cut_whose_splice_out_has_not_locked_says_there_is_nothing_to_do_yet() {
		let list = render_cut_dialog(None, None, Some(vec![waiting_cut(4_117)]), &CUT_MANAGER);
		assert!(list.contains(">Waiting for the splice-out<") && list.contains("There is nothing to do until then.") && !list.contains(">Can only be confirmed<"), "{list}");
		let review = render_cut_dialog(Some(4_117), None, Some(vec![waiting_cut(4_117)]), &CUT_MANAGER);
		assert!(review.contains("waited to lock") && review.contains("There is nothing to do until then."), "{review}");
		assert_eq!(control_disabled(&review, "input", CONFIRM_RADIO), Some(false), "an operator who knows better can still confirm it");
		// Any other cut says nothing about a splice.
		let other = render_cut_dialog(Some(4_117), None, Some(vec![open_cut(4_117)]), &CUT_MANAGER);
		assert!(!other.contains("splice-out") && other.contains("on two checks in a row"), "{other}");
	}

	#[test]
	fn the_review_dialog_says_what_each_choice_does_and_previews_the_give_back() {
		let html = render_cut_dialog(Some(4_117), None, Some(vec![open_cut(4_117)]), &CUT_MANAGER);
		assert_eq!(kv_value(&html, "Cut made"), Some(crate::format::local_datetime((CUT_AT_MS / 1000) as u64)), "{html}");
		assert_eq!(kv_value(&html, "Taken by the cut").as_deref(), Some("100,000 sats ($100.00)"));
		assert_eq!(kv_value(&html, "BTC price at the cut").as_deref(), Some("$100,000.00"));
		assert_eq!(kv_value(&html, "Left by the cut").as_deref(), Some("Target $900.00, backing 900,000 sats"));
		assert_eq!(kv_value(&html, "Channel now").as_deref(), Some("Target $900.00, backing 900,000 sats"));
		for text in [
			"Confirm as the user's spend",
			"Nothing changes: the cut stands, the target and the backing stay as they are, and confirming sends nothing to the user's wallet.",
			"The cut leaves this list and cannot be given back later.",
			"Give back: not a spend",
			"The stable target and its backing go up again, out of sats in the user's own balance outside the stable part, valued at today's BTC price and never by more than the cut took.",
			"No funds move, apart from the 1 msat that carries the next balance sync to tell the user's wallet the new target.",
			"Giving it back now returns the whole cut: 100,000 sats ($100.00).",
			"The LSP prices the give-back at the moment of the review, once it has read the user's balance from its node.",
			"If the user's balance or the BTC price has changed by then, the result can differ from this preview: smaller, or larger up to the whole cut, or the give-back can be refused.",
			"It is never more than the cut took.",
			"Optional, up to 500 characters",
		] {
			assert!(html.contains(&in_html(text)), "missing {text}: {html}");
		}
		// A give-back is told to the wallet by a sync that carries 1 msat, so the dialog never says that no payment is sent.
		assert!(!html.to_lowercase().contains("no payment") && !html.contains("differ slightly"), "{html}");
		// The preview is no ceiling: a price that rose or sats that arrived can make the result larger, so the note does not say it can only shrink.
		assert!(!html.contains("can be smaller than this preview") && !html.contains("works this out again"), "{html}");
		// Nothing is picked for the operator, and nothing can be sent before a choice.
		assert!(!html.contains("checked"), "{html}");
		assert_eq!((control_disabled(&html, "input", CONFIRM_RADIO), control_disabled(&html, "input", GIVE_BACK_RADIO)), (Some(false), Some(false)));
		assert_eq!(control_disabled(&html, "button", SEND_BUTTON), Some(true));
		// The send button names the choice it sends.
		for (choice, label) in [(CutChoice::Spend, "Confirm as the user's spend</button>"), (CutChoice::NotASpend, "Give back: not a spend</button>")] {
			let html = render_cut_dialog(Some(4_117), Some(choice), Some(vec![open_cut(4_117)]), &CUT_MANAGER);
			assert!(html.contains(&in_html(label)), "{choice:?}: {html}");
			assert_eq!(control_disabled(&html, "button", SEND_BUTTON), Some(false), "{choice:?}");
			assert_eq!(html.matches("checked").count(), 1, "{choice:?}");
		}
		// A give-back of less than the cut says so, with both figures.
		let part = OpenStableCut { give_back_sats: 40_000, give_back_usd: 40.0, ..open_cut(4_117) };
		let html = render_cut_dialog(Some(4_117), None, Some(vec![part]), &CUT_MANAGER);
		assert!(html.contains("Giving it back now returns 40,000 sats ($40.00). That is part of the cut, which took 100,000 sats ($100.00)."), "{html}");
		// The note under it names the whole cut only as the most a review can give back.
		assert!(!html.contains("returns the whole") && html.contains("larger up to the whole cut"), "{html}");
		// All the cut's dollars on fewer sats is the whole amount, as for a cut that emptied the target.
		let dearer = OpenStableCut { give_back_sats: 80_000, give_back_usd: 100.0, ..open_cut(4_117) };
		let html = render_cut_dialog(Some(4_117), None, Some(vec![dearer]), &CUT_MANAGER);
		assert!(html.contains(&in_html("Giving it back now returns the whole $100.00 the cut took, on 80,000 sats at today's BTC price.")), "{html}");
		assert!(!html.contains("part of the cut") && !html.contains("left out"), "{html}");
	}

	#[test]
	fn the_dialog_shows_the_price_a_cut_stored_and_says_when_none_was_recorded() {
		// The cut took the last $512.37 of the target with all 600,000 sats at $93,500: the price reads as stored, with no "at least".
		let emptied = OpenStableCut {
			sats_deducted: 600_000,
			usd_deducted: 512.37,
			price_at_cut: 93_500.0,
			expected_usd_after: 0.0,
			backing_sats_after: 0,
			give_back_sats: 547_989,
			give_back_usd: 512.37,
			..open_cut(4_117)
		};
		let list = render_cut_dialog(None, None, Some(vec![emptied.clone()]), &CUT_MANAGER);
		assert!(list.contains("Took 600,000 sats ($512.37) at a BTC price of $93,500.00"), "{list}");
		let review = render_cut_dialog(Some(4_117), None, Some(vec![emptied]), &CUT_MANAGER);
		assert_eq!(kv_value(&review, "BTC price at the cut").as_deref(), Some("$93,500.00"), "{review}");
		assert!(!list.contains("at least") && !review.contains("at least"), "{list} {review}");
		// A row that stored no price lists 0: both views say it was not recorded, and neither shows a price of $0.00.
		for no_price in [0.0, f64::NAN] {
			let priceless = OpenStableCut { price_at_cut: no_price, ..open_cut(4_117) };
			let list = render_cut_dialog(None, None, Some(vec![priceless.clone()]), &CUT_MANAGER);
			assert!(list.contains("Took 100,000 sats ($100.00); the BTC price was not recorded"), "{no_price}: {list}");
			let review = render_cut_dialog(Some(4_117), None, Some(vec![priceless]), &CUT_MANAGER);
			assert_eq!(kv_value(&review, "BTC price at the cut").as_deref(), Some("Not recorded"), "{no_price}: {review}");
			for html in [&list, &review] {
				assert!(!html.contains("$0.00") && !html.contains("NaN") && !html.contains("BTC price of"), "{no_price}: {html}");
			}
		}
	}

	#[test]
	fn the_dialog_never_offers_a_give_back_the_list_did_not_allow() {
		// Confirm-only: the give-back cannot be picked or sent, its reason reads in plain words, and no figure is previewed.
		for reason in [CutRefusal::TradeAfterCut, CutRefusal::EditAfterCut, CutRefusal::TopUpPending, CutRefusal::NodeUnavailable, CutRefusal::ReserveHidden, CutRefusal::SpliceSuspected, CutRefusal::NotCovered, CutRefusal::Failed] {
			let listed = || Some(vec![confirm_only_cut(4_117, reason)]);
			let html = render_cut_dialog(Some(4_117), None, listed(), &CUT_MANAGER);
			assert_eq!((control_disabled(&html, "input", CONFIRM_RADIO), control_disabled(&html, "input", GIVE_BACK_RADIO)), (Some(false), Some(true)), "{reason:?}");
			// A read that failed behind the list tried no review, so it does not say that nothing was changed.
			let words = if reason == CutRefusal::Failed { LIST_FAILED_GIVE_BACK } else { reason.sentence() };
			assert!(html.contains(&in_html(words)), "{reason:?}: {html}");
			assert!(!html.contains(&in_html(reason.daemon_words())) && !html.contains("nothing was changed"), "{reason:?}: the daemon's own wording is not shown beside this app's");
			assert!(!html.contains("Giving it back now") && !html.contains("this preview"), "{reason:?}: nothing is previewed");
			// A give-back picked before the list changed is not sent, and the button no longer names it; confirming still is.
			let stale = render_cut_dialog(Some(4_117), Some(CutChoice::NotASpend), listed(), &CUT_MANAGER);
			assert_eq!(control_disabled(&stale, "button", SEND_BUTTON), Some(true), "{reason:?}");
			assert!(stale.contains("Choose one above</button>") && !stale.contains("Give back: not a spend</button>"), "{reason:?}: {stale}");
			let confirm = render_cut_dialog(Some(4_117), Some(CutChoice::Spend), listed(), &CUT_MANAGER);
			assert_eq!(control_disabled(&confirm, "button", SEND_BUTTON), Some(false), "{reason:?}");
			assert!(confirm.contains(&in_html("Confirm as the user's spend</button>")), "{reason:?}");
		}
		// Figures on a cut the list refuses open no give-back and are not previewed.
		let refused_with_figures = OpenStableCut { give_back_sats: 100_000, give_back_usd: 100.0, ..confirm_only_cut(4_117, CutRefusal::TradeAfterCut) };
		let html = render_cut_dialog(Some(4_117), Some(CutChoice::NotASpend), Some(vec![refused_with_figures]), &CUT_MANAGER);
		assert_eq!((control_disabled(&html, "input", GIVE_BACK_RADIO), control_disabled(&html, "button", SEND_BUTTON)), (Some(true), Some(true)));
		assert!(!html.contains("Giving it back now") && !html.contains("checked"), "{html}");
		// No review taken at all: neither choice can be picked or sent.
		for reason in [CutRefusal::Loading, CutRefusal::UpdatePending, CutRefusal::CheckOpen, CutRefusal::NoPrice, CutRefusal::BooksChanged, CutRefusal::Failed] {
			for choice in [None, Some(CutChoice::Spend), Some(CutChoice::NotASpend)] {
				let html = render_cut_dialog(Some(4_117), choice, Some(vec![blocked_cut(4_117, reason)]), &CUT_MANAGER);
				assert_eq!((control_disabled(&html, "input", CONFIRM_RADIO), control_disabled(&html, "input", GIVE_BACK_RADIO)), (Some(true), Some(true)), "{reason:?}");
				assert_eq!(control_disabled(&html, "button", SEND_BUTTON), Some(true), "{reason:?} {choice:?}");
				let words = if reason == CutRefusal::Failed { LIST_FAILED_REVIEW } else { reason.sentence() };
				assert!(html.contains(&in_html(words)) && !html.contains("Giving it back now") && !html.contains("nothing was changed"), "{reason:?}: {html}");
				// The button names no choice the list does not take.
				assert!(html.contains("Choose one above</button>"), "{reason:?} {choice:?}: {html}");
			}
		}
		// A list that names nothing to give back and no reason offers none either.
		let nothing = OpenStableCut { give_back_sats: 0, give_back_usd: 0.0, ..open_cut(4_117) };
		let html = render_cut_dialog(Some(4_117), Some(CutChoice::NotASpend), Some(vec![nothing]), &CUT_MANAGER);
		assert_eq!((control_disabled(&html, "input", GIVE_BACK_RADIO), control_disabled(&html, "button", SEND_BUTTON)), (Some(true), Some(true)));
		assert!(html.contains(&in_html("The LSP's list shows nothing to give back for this cut right now.")), "{html}");
	}

	#[test]
	fn without_channels_manage_the_dialog_only_reads() {
		let list = render_cut_dialog(None, None, Some(vec![open_cut(4_117)]), &READONLY_PERMISSIONS);
		assert!(list.contains("Took 100,000 sats ($100.00) at a BTC price of $100,000.00"), "the list still reads");
		assert!(list.contains("View</button>") && !list.contains("Review</button>"));
		for choice in [None, Some(CutChoice::Spend), Some(CutChoice::NotASpend)] {
			let html = render_cut_dialog(Some(4_117), choice, Some(vec![open_cut(4_117)]), &READONLY_PERMISSIONS);
			assert!(html.contains("This token can read cuts but cannot review them (needs channels:manage)."), "{html}");
			assert_eq!((control_disabled(&html, "input", CONFIRM_RADIO), control_disabled(&html, "input", GIVE_BACK_RADIO)), (Some(true), Some(true)), "{choice:?}");
			assert_eq!(control_disabled(&html, "button", SEND_BUTTON), None, "{choice:?}: nothing to send with");
			assert!(!html.contains(">Reason<"), "{choice:?}: no reason to type");
			// What each choice would do still reads.
			assert!(html.contains("Giving it back now returns the whole cut: 100,000 sats ($100.00).") && html.contains(&in_html("Confirm as the user's spend")), "{choice:?}");
		}
		let manager = render_cut_dialog(Some(4_117), None, Some(vec![open_cut(4_117)]), &CUT_MANAGER);
		assert!(!manager.contains("cannot review them") && manager.contains(">Reason<"));
	}

	#[test]
	fn after_a_review_the_dialog_shows_what_the_daemon_answered() {
		let given_back = CutReviewResult { choice: CutChoice::NotASpend, given_back_sats: 79_950, given_back_usd: 99.94, new_expected_usd: 999.94, new_backing_sats: 979_950 };
		let form = |result: CutReviewResult| ReviewStableCutForm { user_channel_id: CUT_UID.into(), user: CUT_USER.into(), cut_id: Some(4_117), choice: Some(result.choice), result: Some(result), ..Default::default() };
		// The result reads the same whether the refreshed list still holds the cut or no longer does.
		for cuts in [Some(vec![open_cut(4_117)]), Some(Vec::new()), None] {
			let html = render_cut_form(form(given_back.clone()), cuts, &CUT_MANAGER);
			assert!(html.contains("Cut given back: 79,950 sats ($99.94). The target is now $999.94 and the backing 979,950 sats."), "{html}");
			assert!(html.contains(&in_html("No funds moved. The user's wallet is told the new target with the next balance sync, which carries 1 msat.")), "{html}");
			assert_eq!(kv_value(&html, "Given back").as_deref(), Some("79,950 sats ($99.94)"));
			assert_eq!(kv_value(&html, "Target after the review").as_deref(), Some("$999.94"));
			assert_eq!(kv_value(&html, "Backing after the review").as_deref(), Some("979,950 sats"));
			assert_eq!(control_disabled(&html, "button", SEND_BUTTON), None, "a reviewed cut cannot be sent again");
			assert!(!html.contains("type=\"radio\"") && html.contains("Back to the list</button>"));
		}
		let confirmed = CutReviewResult { choice: CutChoice::Spend, given_back_sats: 0, given_back_usd: 0.0, new_expected_usd: 900.0, new_backing_sats: 900_000 };
		let html = render_cut_form(form(confirmed), Some(Vec::new()), &CUT_MANAGER);
		assert!(html.contains(&in_html("Cut confirmed as the user's spend. The target stays at $900.00 and the backing at 900,000 sats.")), "{html}");
		assert!(!html.contains("balance sync"), "a confirmed cut sends the wallet nothing: {html}");
		assert_eq!(kv_value(&html, "Given back").as_deref(), Some("Nothing"));
		assert_eq!((kv_value(&html, "Target after the review").as_deref(), kv_value(&html, "Backing after the review").as_deref()), (Some("$900.00"), Some("900,000 sats")));
	}

	#[test]
	fn a_refusal_and_a_cut_that_left_the_list_read_in_the_dialog() {
		// The dialog on cut 4117 after the daemon refused its last review with `refusal`.
		let refused_with = |choice: CutChoice, refusal: CutRefusal| ReviewStableCutForm {
			user_channel_id: CUT_UID.into(),
			user: CUT_USER.into(),
			cut_id: Some(4_117),
			choice: Some(choice),
			notice: Some(refusal.sentence().into()),
			..Default::default()
		};
		// The sentence a kept refusal reads as: about the last review, not about what the list allows now.
		let as_past = |refusal: CutRefusal| in_html(&format!("The last review was refused: {}", refusal.sentence()));
		// The daemon's refusal of the last try stays above the choices.
		let refused = refused_with(CutChoice::NotASpend, CutRefusal::NotCovered);
		let html = render_cut_form(refused.clone(), Some(vec![open_cut(4_117)]), &CUT_MANAGER);
		assert_eq!(html.matches(&in_html(CutRefusal::NotCovered.sentence())).count(), 1, "{html}");
		assert!(html.contains(&as_past(CutRefusal::NotCovered)), "{html}");
		// Once the list read after it gives the same reason, the sentence reads once, where the list puts it.
		let html = render_cut_form(refused, Some(vec![confirm_only_cut(4_117, CutRefusal::NotCovered)]), &CUT_MANAGER);
		assert_eq!(html.matches(&in_html(CutRefusal::NotCovered.sentence())).count(), 1, "{html}");
		assert!(html.contains("Not available: </strong>") && !html.contains("The last review was refused"), "{html}");
		let held = refused_with(CutChoice::Spend, CutRefusal::CheckOpen);
		let html = render_cut_form(held.clone(), Some(vec![blocked_cut(4_117, CutRefusal::CheckOpen)]), &CUT_MANAGER);
		assert_eq!(html.matches(CutRefusal::CheckOpen.sentence()).count(), 1, "{html}");
		assert!(!html.contains("The last review was refused"), "{html}");
		// A refusal the list does not repeat still reads beside the list's own reason, as past.
		let html = render_cut_form(held.clone(), Some(vec![confirm_only_cut(4_117, CutRefusal::TradeAfterCut)]), &CUT_MANAGER);
		assert!(html.contains(&as_past(CutRefusal::CheckOpen)) && html.contains(CutRefusal::TradeAfterCut.sentence()), "{html}");
		assert_eq!(html.matches("The last review was refused").count(), 1, "the list's own reason holds now: {html}");
		// A refusal whose cause has cleared never reads as holding now beside the choices the newer list allows.
		let settled = render_cut_form(refused_with(CutChoice::NotASpend, CutRefusal::TopUpPending), Some(vec![open_cut(4_117)]), &CUT_MANAGER);
		assert!(settled.contains(&as_past(CutRefusal::TopUpPending)), "{settled}");
		assert_eq!(settled.matches(CutRefusal::TopUpPending.sentence()).count(), 1, "{settled}");
		assert_eq!((control_disabled(&settled, "input", GIVE_BACK_RADIO), control_disabled(&settled, "button", SEND_BUTTON)), (Some(false), Some(false)));
		// A refusal about a cut the list has since dropped no longer holds: only that the cut is gone reads.
		let html = render_cut_form(held, Some(Vec::new()), &CUT_MANAGER);
		assert!(html.contains("no longer in the LSP") && !html.contains(CutRefusal::CheckOpen.sentence()) && !html.contains("The last review was refused"), "{html}");
		// A cut someone else reviewed meanwhile has nothing left to send.
		let gone = render_cut_dialog(Some(4_117), Some(CutChoice::Spend), Some(vec![open_cut(4_130)]), &CUT_MANAGER);
		assert!(gone.contains(&in_html("This cut is no longer in the LSP's list of cuts to review: it was already reviewed, or its channel is closed.")), "{gone}");
		assert_eq!(control_disabled(&gone, "button", SEND_BUTTON), None);
		assert!(!gone.contains("type=\"radio\"") && gone.contains("Back to the list</button>"));
		// When the daemon refused the last try because the cut is gone, its reason is what reads.
		for said_gone in [CutRefusal::NotOpen, CutRefusal::ChannelClosed] {
			let html = render_cut_form(refused_with(CutChoice::Spend, said_gone), Some(Vec::new()), &CUT_MANAGER);
			assert!(html.contains(said_gone.sentence()) && !html.contains("no longer in the LSP"), "{said_gone:?}: {html}");
			assert_eq!(control_disabled(&html, "button", SEND_BUTTON), None, "{said_gone:?}");
		}
		// A reason longer than the daemon takes cannot be sent, and the dialog says why.
		let wordy = ReviewStableCutForm { user_channel_id: CUT_UID.into(), user: CUT_USER.into(), cut_id: Some(4_117), choice: Some(CutChoice::Spend), reason: "x".repeat(501), ..Default::default() };
		let html = render_cut_form(wordy, Some(vec![open_cut(4_117)]), &CUT_MANAGER);
		assert_eq!(control_disabled(&html, "button", SEND_BUTTON), Some(true));
		assert!(html.contains("Too long: 501 characters, and the LSP takes 500 at most"), "{html}");
	}
}
