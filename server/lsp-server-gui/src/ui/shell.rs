//! What is around both sides of the app: the switch at the top and the messages.

use std::rc::Rc;

use dioxus::prelude::*;

use crate::platform;
use crate::shell::{lsp_dot, Dot, Side};
use crate::state::{AppCtx, Op, StatusMessage, Theme};
use crate::ui::widgets::{Icon, TooltipLayer};

/// The whole page. Both sides stay in it, so switching keeps what was typed and where each one was.
#[component]
pub fn Shell() -> Element {
	let ctx = use_context::<AppCtx>();
	let theme = match ctx.prefs.read().theme {
		Theme::System => None,
		Theme::Light => Some("light"),
		Theme::Dark => Some("dark"),
	};
	let parts = *ctx.parts.read();
	let side = ctx.side();
	let locked = use_locked();
	rsx! {
		div { class: "app", "data-theme": theme,
			// Behind the lock everything stays as it was, out of sight and out of reach.
			div { class: "unlocked", hidden: locked, "inert": locked.then_some("true"),
				if parts.has_switch(side) {
					SwitchBar { side }
				}
				if cfg!(not(target_arch = "wasm32")) {
					div { class: "side wallet", hidden: side != Side::Wallet, WalletPane {} }
				}
				if parts.lsp {
					div { class: "side lsp", hidden: side != Side::Lsp,
						super::Sidebar {}
						div { class: "main",
							super::TopBar {}
							main { class: "content",
								div { class: "page", super::CurrentTab {} }
							}
						}
						super::Drawers {}
						super::Dialogs {}
					}
				}
				PasswordDialogs {}
				Toasts { side, locked }
				TooltipLayer {}
			}
			if locked {
				LockPage {}
			}
			// The app can also be closed while it is locked.
			WalletDialogs {}
		}
	}
}

/// What the wallet shows in the shell.
#[cfg(not(target_arch = "wasm32"))]
mod wallet_parts {
	use super::*;
	use crate::ui::wallet::WalletCard;
	pub use crate::ui::wallet::{CloseDialogs as WalletDialogs, WalletSide as WalletPane};
	use crate::wallet::{wallet_dot, WalletCtx};

	/// The bottom of the LSP's sidebar.
	#[component]
	pub fn WalletCorner() -> Element {
		let ctx = use_context::<AppCtx>();
		rsx! {
			div { class: "wallet-corner",
				if ctx.parts.read().wallet {
					WalletCard {}
				} else {
					button { class: "btn sm block", onclick: move |_| ctx.show(Side::Wallet), "Add a wallet" }
				}
			}
		}
	}

	pub use crate::ui::lock::LockScreen as LockPage;

	pub fn use_locked() -> bool {
		use_context::<WalletCtx>().lock.covers()
	}

	#[component]
	pub fn PasswordDialogs() -> Element {
		rsx! {
			crate::ui::lock::ChooseDialog {}
			crate::ui::lock::AskDialog {}
		}
	}

	/// Tells whether the window is somewhere on the screen.
	pub fn use_window_seen() -> Rc<dyn Fn() -> bool> {
		use_hook(|| {
			let window = try_consume_context::<dioxus::desktop::DesktopContext>();
			Rc::new(move || window.as_ref().is_none_or(|window| window.is_visible() && !window.is_minimized()))
		})
	}

	pub fn use_wallet_dot() -> Option<Dot> {
		let wallet = use_context::<WalletCtx>();
		let dot = wallet_dot(&wallet.state.read(), &wallet.snapshot.read());
		Some(dot)
	}
}

/// A browser has no wallet.
#[cfg(target_arch = "wasm32")]
mod wallet_parts {
	use super::*;

	#[component]
	pub fn WalletPane() -> Element {
		rsx! {}
	}

	#[component]
	pub fn WalletCorner() -> Element {
		rsx! {}
	}

	#[component]
	pub fn WalletDialogs() -> Element {
		rsx! {}
	}

	#[component]
	pub fn PasswordDialogs() -> Element {
		rsx! {}
	}

	#[component]
	pub fn LockPage() -> Element {
		rsx! {}
	}

	pub fn use_locked() -> bool {
		false
	}

	pub fn use_window_seen() -> Rc<dyn Fn() -> bool> {
		use_hook(|| Rc::new(|| true))
	}

	pub fn use_wallet_dot() -> Option<Dot> {
		None
	}
}

pub use wallet_parts::WalletCorner;
use wallet_parts::{use_locked, use_wallet_dot, use_window_seen, LockPage, PasswordDialogs, WalletDialogs, WalletPane};

#[component]
fn SwitchBar(side: Side) -> Element {
	let ctx = use_context::<AppCtx>();
	let lsp = lsp_dot(&ctx.conn.read(), ctx.busy(Op::Login));
	let attention = use_memo(move || super::overview::attention_count(ctx));
	let (count, urgent) = *attention.read();
	let wallet = use_wallet_dot();
	rsx! {
		header { class: "switchbar",
			div { class: "seg switch", role: "group", "aria-label": "Switch between wallet and server",
				Half { on: side == Side::Wallet, side: Side::Wallet, label: "Wallet", dot: wallet }
				Half { on: side == Side::Lsp, side: Side::Lsp, label: "Server", dot: Some(lsp),
					if count > 0 {
						span {
							class: if urgent { "badge-count danger" } else { "badge-count warning" },
							title: if count == 1 { "1 thing needs attention".to_string() } else { format!("{count} things need attention") },
							"{count}"
						}
					}
				}
			}
		}
	}
}

#[component]
fn Half(on: bool, side: Side, label: &'static str, dot: Option<Dot>, children: Element) -> Element {
	let ctx = use_context::<AppCtx>();
	rsx! {
		button {
			class: if on { "on" } else { "" },
			"aria-pressed": if on { "true" } else { "false" },
			title: dot.map(|dot| dot.label),
			onclick: move |_| ctx.show(side),
			if let Some(dot) = dot {
				span { class: "dot {dot.tone}" }
			}
			"{label}"
			{children}
		}
	}
}

/// Messages, each only on the side that it is about.
#[component]
fn Toasts(side: Side, locked: bool) -> Element {
	let ctx = use_context::<AppCtx>();
	let toasts = ctx.toasts.read().clone();
	if toasts.is_empty() {
		return rsx! {};
	}
	rsx! {
		div { class: if side == Side::Lsp { "toasts lsp" } else { "toasts" },
			for message in toasts {
				Toast { key: "{message.id}", here: message.side == side, locked, message }
			}
		}
	}
}

/// How long a message stays, in milliseconds.
const SUCCESS_STAYS: u64 = 6_000;
const ERROR_STAYS: u64 = 10_000;

/// Whether the time of a message runs: not while someone points at it, and for an error only while it can be read.
fn time_runs(is_error: bool, seen: bool, held: bool) -> bool {
	!held && (seen || !is_error)
}

/// Goes by itself. `here`: its side is on screen.
#[component]
fn Toast(message: StatusMessage, here: bool, locked: bool) -> Element {
	const STEP: u64 = 250;
	let ctx = use_context::<AppCtx>();
	let StatusMessage { id, is_error, text, .. } = message;
	let window = use_window_seen();
	let mut readable = use_hook(|| CopyValue::new(false));
	let mut held = use_hook(|| CopyValue::new(false));
	readable.set(here && !locked);
	use_future(move || {
		let window = window.clone();
		async move {
			let mut left = if is_error { ERROR_STAYS } else { SUCCESS_STAYS };
			while left > 0 {
				platform::sleep_ms(STEP).await;
				let seen = readable() && window();
				if !seen {
					// Nothing tells when the pointer left a message that went out of sight.
					held.set(false);
				}
				if time_runs(is_error, seen, held()) {
					left -= STEP;
				}
			}
			ctx.dismiss(id);
		}
	});
	if !here {
		return rsx! {};
	}
	rsx! {
		div {
			class: if is_error { "toast error" } else { "toast" },
			role: "status",
			"aria-live": "polite",
			// Whoever points at it is still reading.
			onmouseenter: move |_| held.set(true),
			onmouseleave: move |_| held.set(false),
			if is_error {
				span { style: "color: var(--red-text); display: inline-flex;", Icon { name: "alert", size: 16 } }
			} else {
				span { style: "color: var(--green-text); display: inline-flex;", Icon { name: "check", size: 16 } }
			}
			span { class: "text", title: "{text}", "{text}" }
			button { class: "icon-btn", "aria-label": "Dismiss", onclick: move |_| ctx.dismiss(id), Icon { name: "x", size: 14 } }
		}
	}
}

/// Ctrl or Cmd with 1 and 2 switches sides, with L it locks. The keys that would reload the page do nothing.
#[cfg(not(target_arch = "wasm32"))]
pub fn use_keys(ctx: AppCtx, wallet: crate::wallet::WalletCtx) {
	const LISTEN: &str = r#"
		let told = 0;
		const used = () => {
			const now = Date.now();
			if (Math.abs(now - told) > 2000) {
				told = now;
				dioxus.send("used");
			}
		};
		for (const name of ["pointermove", "pointerdown", "wheel", "keydown"]) {
			window.addEventListener(name, used, { capture: true, passive: true });
		}
		window.addEventListener("keydown", (e) => {
			const command = (e.ctrlKey || e.metaKey) && !e.altKey;
			if (e.key === "F5" || (command && e.key.toLowerCase() === "r")) {
				e.preventDefault();
			} else if (command && ["1", "2", "l"].includes(e.key.toLowerCase())) {
				e.preventDefault();
				dioxus.send(e.key.toLowerCase());
			} else if (e.key === "Escape" && !document.querySelector("[role=dialog]")) {
				dioxus.send(e.key);
			}
		});
	"#;
	use_future(move || async move {
		let mut keys = document::eval(LISTEN);
		while let Ok(key) = keys.recv::<String>().await {
			let parts = *ctx.parts.peek();
			if key == "used" {
				crate::lock::used(wallet);
				continue;
			}
			if wallet.lock.state.peek().covers(*wallet.lock.hint.peek()) {
				continue;
			}
			if key == "l" {
				crate::lock::lock_now(wallet);
				continue;
			}
			if key == "Escape" {
				if ctx.side_peek() == Side::Wallet {
					wallet.leave_setting();
				}
				continue;
			}
			// A dialog is about what is behind it.
			if ctx.dialog.peek().is_none() && parts.has_switch(ctx.side_peek()) {
				ctx.show(if key == "1" { Side::Wallet } else { Side::Lsp });
			}
		}
	});
}

/// An LSP needs a larger window than a wallet. The app never makes a window smaller by itself.
#[cfg(not(target_arch = "wasm32"))]
pub fn use_window_size(ctx: AppCtx) {
	use dioxus::desktop::{window, LogicalSize};

	let mut last = use_hook(|| CopyValue::new(ctx.parts.peek().window_size()));
	use_effect(move || {
		let wanted = ctx.parts.read().window_size();
		if last() == wanted {
			return;
		}
		last.set(wanted);
		let ((width, height), (min_width, min_height)) = wanted;
		let window = window();
		window.set_min_inner_size(Some(LogicalSize::new(min_width, min_height)));
		// The Mac keeps reporting the first inner size, whatever the window does later.
		let now = window.outer_size().to_logical::<f64>(window.scale_factor());
		if now.width < min_width || now.height < min_height {
			window.set_inner_size(LogicalSize::new(now.width.max(width), now.height.max(height)));
		}
	});
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::actions;
	use crate::shell::Parts;
	use crate::wallet::{Asking, Problem, WalletCtx, WalletState};
	use wallet_engine::engine::Phase;
	use wallet_engine::node::Broken;
	use crate::state::{Connection, Forms, Nav, Prefs};

	#[derive(Clone, Copy, PartialEq, Default)]
	struct Start {
		parts: Parts,
		side: Side,
		/// The LSP refuses the login before the page is drawn.
		refused: bool,
		message: Option<(Side, &'static str)>,
	}

	#[component]
	fn Probe(start: Start) -> Element {
		let mut ctx = use_context_provider(|| {
			let conn = Connection::signed_in("ops", &["admin"]);
			let prefs = Prefs { side: start.side, ..Default::default() };
			let mut ctx = AppCtx::new(conn, Forms::default(), Nav::default(), prefs, false);
			ctx.parts.set(start.parts);
			ctx
		});
		use_context_provider(crate::wallet::WalletCtx::new);
		use_hook(move || {
			if start.refused {
				actions::end_session(ctx, "token revoked or expired".into());
			}
			if let Some((side, text)) = start.message {
				ctx.tell(side, text, true);
			}
		});
		rsx! { Shell {} }
	}

	#[test]
	fn a_locked_app_shows_nothing_of_either_side() {
		#[component]
		fn Locked() -> Element {
			let mut ctx = use_context_provider(crate::wallet::fixtures::app);
			let wallet = use_context_provider(|| {
				let mut wallet = WalletCtx::new();
				crate::lock::fixtures::locked_with(wallet.lock, crate::lock::LockState::Locked, false);
				wallet.asking.set(Some(Asking::Quit("A trade is waiting for its answer.")));
				wallet
			});
			use_hook(move || {
				ctx.parts.set(Parts { wallet: true, lsp: true });
				ctx.tell(Side::Wallet, "Payment received: $12.34", false);
				assert!(wallet.lock.covers());
			});
			rsx! { Shell {} }
		}
		let mut dom = VirtualDom::new(Locked);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		let (before, behind) = html.split_once("class=\"unlocked\"").unwrap();
		assert!(!before.contains("Wallet"));
		let tag = behind.split_once('>').unwrap().0;
		assert!(tag.contains("hidden") && tag.contains("inert"), "{tag}");
		// Everything that says something is behind it, only the lock and the way out are in front.
		let (behind, front) = html.split_once("start lock").unwrap();
		assert!(behind.contains("Payment received") && behind.contains("switchbar") && !front.contains("Payment received"));
		assert!(front.contains("Unlock") && front.contains("A trade is waiting for its answer."));
	}

	fn page(start: Start) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { start });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[component]
	fn Picture(parts: Parts, side: Side, theme: Theme, state: WalletState, asking: Option<Asking>, message: bool, empty: bool, dialog: &'static str) -> Element {
		let mut ctx = use_context_provider(|| {
			let conn = Connection::signed_in("ops", &["admin"]);
			let active_tab = if dialog == "lsp-settings" { crate::state::ActiveTab::Settings } else { Default::default() };
			let nav = Nav { active_tab, ..Default::default() };
			let mut ctx = AppCtx::new(conn, Forms::default(), nav, Prefs { side, theme, chart_open: dialog.starts_with("chart"), ..Default::default() }, false);
			ctx.parts.set(parts);
			ctx
		});
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.state.set(state.clone());
			wallet.asking.set(asking);
			wallet.tray.set(true);
			let mut snapshot = if empty { crate::wallet::fixtures::empty() } else { crate::wallet::fixtures::account() };
			if !empty {
				snapshot.total_sats += 50_000;
				snapshot.onchain = wallet_engine::node::OnchainView { total_sats: 50_000, spendable_sats: 50_000 };
			}
			wallet.snapshot.set(snapshot);
			dialog_state(wallet, dialog);
			wallet
		});
		use_hook(move || {
			if message {
				ctx.tell(Side::Wallet, "Payment received: $12.34", false);
				ctx.tell(Side::Lsp, "HTTP request failed: connection refused", true);
			}
		});
		rsx! { Shell {} }
	}

	fn send_state(mut wallet: WalletCtx, step: &str) {
		use crate::wallet::send::{SendResult, SendStep};
		use wallet_engine::destination::{Destination, SendRefusal};
		use wallet_engine::wallet::{PaidFrom, SendReview};
		wallet.ask_for(crate::wallet::WalletDialog::Send);
		let price = crate::wallet::fixtures::price();
		let address = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";
		let onchain = Destination::Onchain { address: address.into(), sats: None };
		let mut form = wallet.send.write();
		let result = |result| SendStep::Result { payment_id: Some(String::new()), result };
		let review = SendReview { to: onchain.clone(), msat: 50_000_000, from: PaidFrom::Channel, fee_msat: 320_000, from_usd: 10.32 };
		match step {
			"empty" => {},
			"no-code" => {
				let turn = form.look();
				form.looked(turn, Err(crate::wallet::scan::ScanError::NoCode), |_| Err(SendRefusal::Unreadable));
			},
			"looking" => {
				form.look();
			},
			"unreadable" => form.send_to("hello", |_| Err(SendRefusal::Unreadable)),
			"fixed" => {
				let invoice = "lnbc125u1p5q9xyzpp5hello";
				form.send_to(invoice, |text| {
					Ok(Destination::Invoice { text: text.into(), payment_id: String::new(), msat: Some(12_500_000), expires_at: i64::MAX })
				});
			},
			"check" => form.step = SendStep::Check(review),
			"way" => form.step = result(SendResult::OnItsWay),
			"sent" => form.step = result(SendResult::Sent(Some("e1".repeat(32)))),
			"unsure" => form.step = result(SendResult::Unsure(SendRefusal::Unsure.to_string())),
			_ => {
				form.send_to(address, |_| Ok(onchain));
				form.type_in("50", price);
				form.error = (step == "error").then(|| SendRefusal::TooMuch { max_sats: 41_000 }.to_string());
			},
		}
	}

	fn receive_state(mut wallet: WalletCtx, step: &str) {
		use crate::wallet::receive::ReceiveStep;
		use wallet_engine::receive::{Invoice, ReceiveOptions};
		wallet.ask_for(crate::wallet::WalletDialog::Receive);
		let first = step == "first";
		wallet.snapshot.write().receive = match step {
			"first" => ReceiveOptions::FirstPayment { max_sats: Some(100_000) },
			"message" => ReceiveOptions::Channel { max_sats: 0 },
			_ => ReceiveOptions::Channel { max_sats: 50_000 },
		};
		let mut form = wallet.receive.write();
		form.type_in("12.50", crate::wallet::fixtures::price());
		match step {
			"making" => form.step = ReceiveStep::Making,
			"invoice" => {
				let text = format!("lnbc125u1p5q9xyzpp5{}", "8f3t4qw508d6qejxtdg4y5r3zarvary0c5xw7k".repeat(7));
				form.step = ReceiveStep::Invoice(Invoice { text, sats: Some(12_500), first_payment: first });
			},
			"address" => {
				form.on_chain = true;
				form.address = Some(Ok("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into()));
			},
			_ => {},
		}
	}

	fn history_state(mut wallet: WalletCtx, name: &str) {
		use crate::wallet::fixtures::{payment, trade};
		use wallet_engine::store::trades::Trade;
		wallet.page.set(crate::wallet::WalletPage::History);
		if name == "history-empty" {
			return;
		}
		let now = crate::format::now_secs() as i64;
		let mut records = wallet.records.write();
		for (index, status) in ["sent", "accepted", "rejected", "uncertain", "send_failed"].iter().enumerate() {
			let side = if index % 2 == 0 { "buy" } else { "sell" };
			let row = Trade { trade_id: index.to_string(), side: side.into(), created_at: now - 400 * index as i64, ..trade(status) };
			records.trades.push(row);
		}
		let all = [
			("lightning", "received", "completed", None),
			("stability", "sent", "completed", None),
			("onchain", "received", "pending", Some(900)),
			("move_in", "moved", "completed", Some(800)),
			("close", "moved", "pending", Some(900)),
			("offer", "sent", "failed", None),
			("onchain", "sent", "completed", Some(800)),
		];
		for (index, (kind, direction, status, height)) in all.into_iter().enumerate() {
			let txid = height.map(|_| "e1".repeat(32));
			let mut row = payment(kind, status, txid.as_deref());
			(row.payment_id, row.direction, row.height) = (format!("{index}{}", "ab".repeat(31)), direction.into(), height);
			(row.created_at, row.price) = (now - 5_000 * index as i64, Some(97_412.0));
			if index == 6 {
				(row.fee_msat, row.destination) = (320_000, Some("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4".into()));
			}
			records.payments.push(row);
		}
		wallet.snapshot.write().height = 901;
		wallet.history_orders.set(!name.contains("payment"));
		if name == "history-payment" {
			wallet.history_open.set(records.payments.last().map(|row| row.payment_id.clone()));
		}
	}

	fn onchain_state(mut wallet: WalletCtx, step: &str) {
		use crate::wallet::fixtures::{only_onchain, payment};
		use crate::wallet::WalletDialog;
		use wallet_engine::wallet::{Closing, ClosingStep, MoveKind, Moving, OpenBlock, OpenOffer, Opening};
		let txid = || Some("e1".repeat(32));
		let mut snapshot = wallet.snapshot.write();
		match step {
			"busy" => {
				snapshot.moving = Some(Moving { kind: MoveKind::In, sats: 50_000, txid: txid() });
				snapshot.height = 901;
				let mut deposit = payment("onchain", "pending", Some("e2"));
				(deposit.direction, deposit.height, deposit.amount_msat) = ("received".into(), Some(900), 20_000_000);
				let sent = payment("onchain", "pending", Some("e3"));
				wallet.records.write().payments = vec![deposit, sent];
			},
			"opening" | "stuck" => {
				*snapshot = only_onchain(0);
				let can_close = step == "stuck";
				let confirmations = if can_close { 150 } else { 1 };
				let opening = Opening { sats: 50_000, txid: txid(), confirmations, confirmations_needed: Some(3), can_cancel: false, can_close };
				(snapshot.opening, snapshot.total_sats) = (Some(opening), 50_000);
			},
			"closed" => {
				*snapshot = only_onchain(0);
				let closing = Closing { sats: 90_000, step: ClosingStep::Locked { blocks: 288 }, txid: txid(), slow: false };
				(snapshot.closing, snapshot.total_sats) = (Some(closing), 90_000);
			},
			"slow" => {
				*snapshot = only_onchain(0);
				let closing = Closing { sats: 90_000, step: ClosingStep::Asked, txid: txid(), slow: true };
				(snapshot.closing, snapshot.total_sats) = (Some(closing), 90_000);
			},
			"blocked" => {
				*snapshot = only_onchain(50_000);
				snapshot.open_offer = OpenOffer::Blocked(OpenBlock::Confirming);
			},
			_ => {
				*snapshot = only_onchain(50_000);
				snapshot.open_offer = OpenOffer::Available { sats: 50_000, fee_sats: 1_400, high_fee: true };
			},
		}
		drop(snapshot);
		match step {
			"open" => wallet.ask_for(WalletDialog::OpenAccount { sats: 50_000, fee_sats: 1_400, high_fee: true }),
			"move" => wallet.ask_for(WalletDialog::Move { sats: 50_000 }),
			_ => {},
		}
	}

	/// Opens what a picture's name says.
	fn dialog_state(mut wallet: WalletCtx, name: &str) {
		let name = name.strip_prefix("wide-").unwrap_or(name);
		use crate::wallet::trade::TradeStep;
		use crate::wallet::WalletDialog;
		use wallet_engine::money::Side as TradeSide;
		use wallet_engine::store::trades::TradeOutcome;
		let account = crate::wallet::fixtures::account();
		if let Some(step) = name.strip_prefix("lock-") {
			use crate::lock::{fixtures::locked_with, Guard, LockState};
			let mut lock = wallet.lock;
			let state = if ["page", "wrong"].contains(&step) { LockState::Locked } else { LockState::Open };
			if step == "none" {
				return wallet.open_setting(Some(crate::wallet::settings::Setting::Access));
			}
			locked_with(lock, state, true);
			match step {
				"wrong" => (0..5).for_each(|_| lock.tries.write().wrong(std::time::Instant::now())),
				"choose" => {
					lock.settings.set(None);
					wallet.open_setting(Some(crate::wallet::settings::Setting::Access));
					lock.choosing.set(true);
				},
				"access" => wallet.open_setting(Some(crate::wallet::settings::Setting::Access)),
				"ask" => {
					send_state(wallet, "review");
					lock.guard(Guard::Payment, || ());
				},
				_ => {},
			}
			return;
		}
		if let Some(step) = name.strip_prefix("phrase-") {
			use crate::wallet::backup::Step;
			let mut backup = crate::wallet::fixtures::phrase_shown();
			match step {
				"intro" => backup.step = Step::Intro,
				"question" => backup.step = Step::Question(0),
				"wrong" => backup.step = Step::Answered { question: 1, right: false },
				"hidden" => backup.hide(true),
				_ => {},
			}
			wallet.backup.set(backup);
			return wallet.open_setting(Some(crate::wallet::settings::Setting::Backup));
		}
		if let Some(step) = name.strip_prefix("close-") {
			use crate::wallet::close::CloseForm;
			use wallet_engine::wallet::CloseRefusal;
			let mut form = CloseForm::default();
			form.reviewed(Ok(crate::wallet::fixtures::close_review(step == "alone")));
			if step == "refused" {
				form.start();
				form.refused(CloseRefusal::NotAgreed);
			}
			wallet.open_setting(Some(crate::wallet::settings::Setting::Account));
			wallet.ask_for(WalletDialog::CloseAccount);
			wallet.close.set(form);
			return;
		}
		if let Some(page) = name.strip_prefix("settings-") {
			use crate::wallet::settings::Setting;
			return wallet.open_setting(match page {
				"position" => Some(Setting::Position),
				"account" => Some(Setting::Account),
				"backup" => Some(Setting::Backup),
				"appearance" => Some(Setting::Appearance),
				"background" => {
					wallet.at_login.set(crate::wallet::background::AtLogin::Set(true));
					Some(Setting::Background)
				},
				"node" => Some(Setting::Node),
				"lsp" | "lsp-dialog" | "lsp-account" => {
					let form = crate::wallet::lsp::LspForm { open: page == "lsp-dialog", ..Default::default() };
					wallet.lsp.set(form);
					wallet.provider.set(Some(crate::wallet::fixtures::provider(page == "lsp")));
					if page != "lsp-account" {
						wallet.snapshot.set(crate::wallet::fixtures::empty());
					}
					Some(Setting::Lsp)
				},
				"logs" => Some(Setting::Logs),
				"about" => Some(Setting::About),
				_ => None,
			});
		}
		if name.ends_with("-old") {
			wallet.old_app.set(true);
		}
		if let Some(step) = name.strip_prefix("restore-") {
			use crate::wallet::restore::{RestoreForm, Step};
			let mut form = RestoreForm::new(crate::format::now_secs());
			let phrase = "legal winner thank year wave sausage worth useful legal winner thank yellow";
			let text = match step {
				"empty" => "",
				"typing" => "legal winner thank yeer wave sa",
				"many" => &format!("{phrase} {phrase}"),
				_ => phrase,
			};
			form.type_words(text, 0, crate::format::now_secs());
			match step {
				"typing" => form.focused = Some(5),
				"ask" => form.step = Step::Ask(wallet_engine::restore::Found::AccountOpen),
				"busy" => form.step = Step::Looking,
				"many" => form.failed("This recovery phrase is not valid. Check the words and their order against your backup."),
				_ => {},
			}
			wallet.restore.set(Some(form));
			return;
		}
		if let Some(page) = name.strip_prefix("intro-") {
			let mut intro = wallet.intro.write();
			intro.next();
			intro.agree(page != "nudge");
			let pages = ["nudge", "add", "target", "stay", "control", "ready"];
			(0..pages.iter().position(|name| *name == page).unwrap()).for_each(|_| intro.next());
			if page == "nudge" {
				intro.next();
			}
			return;
		}
		if let Some(step) = name.strip_prefix("send-") {
			return send_state(wallet, step);
		}
		if name.starts_with("chart") {
			if name != "chart-empty" {
				wallet.past_prices.set(Some(wallet_engine::history::PriceHistory::seed()));
			}
			return;
		}
		if name.starts_with("history") {
			return history_state(wallet, name);
		}
		if let Some(step) = name.strip_prefix("onchain-") {
			return onchain_state(wallet, step);
		}
		if let Some(step) = name.strip_prefix("receive-") {
			return receive_state(wallet, step);
		}
		let Some(step) = name.strip_prefix("trade-") else { return };
		wallet.ask_for(WalletDialog::Trade { side: if step == "buy" { TradeSide::Buy } else { TradeSide::Sell }, cents: Some(1_250) });
		let mut form = wallet.trade.write();
		let result = |outcome| TradeStep::Result { trade_id: String::new(), outcome };
		match step {
			"error" => {
				form.type_in("99");
				form.next(&account);
			},
			"check" => form.next(&account),
			"sending" => {
				form.next(&account);
				form.confirm();
			},
			"waiting" => form.step = result(TradeOutcome::Waiting),
			"done" => form.step = result(TradeOutcome::Done),
			"refused" => form.step = result(TradeOutcome::Refused("The market moved outside the quote range. Refresh and retry.")),
			_ => {},
		}
	}

	/// Not a check: writes every state as a page to look at. Usage: PAGES=<folder> cargo test pages_to_look_at -- --ignored
	#[test]
	#[ignore = "writes files to look at"]
	fn pages_to_look_at() {
		let folder = std::path::PathBuf::from(std::env::var_os("PAGES").expect("PAGES names the folder"));
		let problem = Problem {
			title: "Your system keychain can't be opened",
			text: "The key for your wallet is kept there. Unlock the keychain, then try again. (locked)".into(),
			retry: true,
			restore: true,
			repair: false,
		};
		let nothing = Parts::default();
		let running = || WalletState::Open(Phase::Running);
		let retrying = WalletState::Open(Phase::Retrying { reason: "x".into(), local: false, seconds: 8 });
		let states = [
			("welcome", nothing, Side::Wallet, WalletState::None, None, false),
			("intro-nudge", nothing, Side::Wallet, WalletState::None, None, false),
			("intro-add", nothing, Side::Wallet, WalletState::None, None, false),
			("intro-target", nothing, Side::Wallet, WalletState::None, None, false),
			("intro-stay", nothing, Side::Wallet, WalletState::None, None, false),
			("intro-control", nothing, Side::Wallet, WalletState::None, None, false),
			("intro-ready", nothing, Side::Wallet, WalletState::None, None, false),
			("welcome-old", nothing, Side::Wallet, WalletState::None, None, false),
			("restore-old", nothing, Side::Wallet, WalletState::None, None, false),
			("add-wallet", LSP, Side::Wallet, WalletState::None, None, false),
			("restore-empty", nothing, Side::Wallet, WalletState::None, None, false),
			("restore-typing", nothing, Side::Wallet, WalletState::None, None, false),
			("restore-over", WALLET, Side::Wallet, running(), None, false),
			("restore-many", WALLET, Side::Wallet, running(), None, false),
			("restore-ask", nothing, Side::Wallet, WalletState::None, None, false),
			("restore-busy", nothing, Side::Wallet, WalletState::None, None, false),
			("opening", WALLET, Side::Wallet, WalletState::Opening, None, false),
			("problem", WALLET, Side::Wallet, WalletState::NotOpened(problem), None, false),
			("damaged", WALLET, Side::Wallet, WalletState::Open(Phase::Damaged), None, false),
			("home", WALLET, Side::Wallet, running(), None, false),
			("empty", WALLET, Side::Wallet, running(), None, false),
			("offline", WALLET, Side::Wallet, retrying, None, false),
			("broken", WALLET, Side::Wallet, WalletState::Open(Phase::Broken { why: Broken::NotSaved, seconds: 8 }), None, false),
			("settings-list", WALLET, Side::Wallet, running(), None, false),
			("lock-page", WALLET, Side::Wallet, running(), None, false),
			("lock-wrong", WALLET, Side::Wallet, running(), None, false),
			("lock-none", WALLET, Side::Wallet, running(), None, false),
			("lock-access", WALLET, Side::Wallet, running(), None, false),
			("lock-choose", WALLET, Side::Wallet, running(), None, false),
			("lock-ask", WALLET, Side::Wallet, running(), None, false),
			("settings-position", WALLET, Side::Wallet, running(), None, false),
			("settings-account", WALLET, Side::Wallet, running(), None, false),
			("settings-backup", WALLET, Side::Wallet, running(), None, false),
			("phrase-intro", WALLET, Side::Wallet, running(), None, false),
			("phrase-question", WALLET, Side::Wallet, running(), None, false),
			("phrase-wrong", WALLET, Side::Wallet, running(), None, false),
			("phrase-hidden", WALLET, Side::Wallet, running(), None, false),
			("phrase-shown", WALLET, Side::Wallet, running(), None, false),
			("close-together", WALLET, Side::Wallet, running(), None, false),
			("close-refused", WALLET, Side::Wallet, running(), None, false),
			("close-alone", WALLET, Side::Wallet, running(), None, false),
			("settings-appearance", WALLET, Side::Wallet, running(), None, false),
			("settings-background", WALLET, Side::Wallet, running(), None, false),
			("settings-node", WALLET, Side::Wallet, running(), None, false),
			("settings-lsp", WALLET, Side::Wallet, running(), None, false),
			("settings-lsp-dialog", WALLET, Side::Wallet, running(), None, false),
			("settings-lsp-account", WALLET, Side::Wallet, running(), None, false),
			("settings-logs", WALLET, Side::Wallet, running(), None, false),
			("settings-about", WALLET, Side::Wallet, running(), None, false),
			("first-close", WALLET, Side::Wallet, running(), Some(Asking::FirstClose), false),
			("send-empty", WALLET, Side::Wallet, running(), None, false),
			("send-form", WALLET, Side::Wallet, running(), None, false),
			("send-no-code", WALLET, Side::Wallet, running(), None, false),
			("send-looking", WALLET, Side::Wallet, running(), None, false),
			("send-unreadable", WALLET, Side::Wallet, running(), None, false),
			("send-fixed", WALLET, Side::Wallet, running(), None, false),
			("send-error", WALLET, Side::Wallet, running(), None, false),
			("send-check", WALLET, Side::Wallet, running(), None, false),
			("send-way", WALLET, Side::Wallet, running(), None, false),
			("send-sent", WALLET, Side::Wallet, running(), None, false),
			("send-unsure", WALLET, Side::Wallet, running(), None, false),
			("receive-first", WALLET, Side::Wallet, running(), None, false),
			("receive-open", WALLET, Side::Wallet, running(), None, false),
			("receive-message", WALLET, Side::Wallet, running(), None, false),
			("receive-invoice", WALLET, Side::Wallet, running(), None, false),
			("receive-address", WALLET, Side::Wallet, running(), None, false),
			("onchain-busy", WALLET, Side::Wallet, running(), None, false),
			("onchain-opening", WALLET, Side::Wallet, running(), None, false),
			("onchain-stuck", WALLET, Side::Wallet, running(), None, false),
			("onchain-closed", WALLET, Side::Wallet, running(), None, false),
			("onchain-slow", WALLET, Side::Wallet, running(), None, false),
			("onchain-blocked", WALLET, Side::Wallet, running(), None, false),
			("onchain-offer", WALLET, Side::Wallet, running(), None, false),
			("onchain-open", WALLET, Side::Wallet, running(), None, false),
			("onchain-move", WALLET, Side::Wallet, running(), None, false),
			("chart", WALLET, Side::Wallet, running(), None, false),
			("chart-empty", WALLET, Side::Wallet, running(), None, false),
			("history", WALLET, Side::Wallet, running(), None, false),
			("history-payments", WALLET, Side::Wallet, running(), None, false),
			("history-payment", WALLET, Side::Wallet, running(), None, false),
			("history-empty", WALLET, Side::Wallet, running(), None, false),
			("chart-wide", BOTH, Side::Wallet, running(), None, false),
			("history-payments-wide", BOTH, Side::Wallet, running(), None, false),
			("send-wide", BOTH, Side::Wallet, running(), None, false),
			("onchain-wide", BOTH, Side::Wallet, running(), None, false),
			("wide-settings-list", BOTH, Side::Wallet, running(), None, false),
			("wide-settings-account", BOTH, Side::Wallet, running(), None, false),
			("wide-lock-access", BOTH, Side::Wallet, running(), None, false),
			("wide-lock-page", BOTH, Side::Wallet, running(), None, false),
			("wide-phrase-shown", BOTH, Side::Wallet, running(), None, false),
			("lsp-settings", BOTH, Side::Lsp, running(), None, false),
			("trade-buy", WALLET, Side::Wallet, running(), None, false),
			("trade-error", WALLET, Side::Wallet, running(), None, false),
			("trade-check", WALLET, Side::Wallet, running(), None, false),
			("trade-sending", WALLET, Side::Wallet, running(), None, false),
			("trade-waiting", WALLET, Side::Wallet, running(), None, false),
			("trade-done", WALLET, Side::Wallet, running(), None, false),
			("trade-refused", BOTH, Side::Wallet, running(), None, false),
			("quit", WALLET, Side::Wallet, running(), Some(Asking::Quit("A trade is waiting for its answer.")), false),
			("both-wallet", BOTH, Side::Wallet, running(), None, true),
			("both-lsp", BOTH, Side::Lsp, running(), None, true),
			("lsp-only", LSP, Side::Lsp, WalletState::None, None, false),
		];
		for (name, parts, side, state, asking, message) in states {
			for (theme, suffix) in [(Theme::Light, "light"), (Theme::Dark, "dark")] {
				let props = PictureProps { parts, side, theme, state: state.clone(), asking, message, empty: name == "empty", dialog: name };
				let mut dom = VirtualDom::new_with_props(Picture, props);
				dom.rebuild_in_place();
				let page = format!("<!doctype html><meta charset=utf-8><style>{}</style>{}", crate::ui::CSS, dioxus_ssr::render(&dom));
				let ((width, height), _) = parts.window_size();
				std::fs::write(folder.join(format!("{name}-{suffix}-{width}x{height}.html")), page).unwrap();
			}
		}
	}

	const WALLET: Parts = Parts { wallet: true, lsp: false };
	const LSP: Parts = Parts { wallet: false, lsp: true };
	const BOTH: Parts = Parts { wallet: true, lsp: true };
	const SWITCH: &str = "Switch between wallet and server";

	/// Whether each side is in the page and on screen: the wallet's, then the LSP's.
	fn sides(html: &str) -> [Option<bool>; 2] {
		["side wallet", "side lsp"].map(|class| {
			let tag = html.split('<').find(|tag| tag.contains(&format!("class=\"{class}\"")))?;
			Some(!tag.contains("hidden"))
		})
	}

	#[test]
	fn a_wallet_only_app_shows_no_switch() {
		let html = page(Start { parts: WALLET, side: Side::Lsp, ..Default::default() });
		assert!(!html.contains(SWITCH));
		assert_eq!(sides(&html), [Some(true), None], "nothing of the LSP is in the page");
	}

	#[test]
	fn both_sides_stay_in_the_page() {
		for (side, shown) in [(Side::Wallet, [Some(true), Some(false)]), (Side::Lsp, [Some(false), Some(true)])] {
			let html = page(Start { parts: BOTH, side, ..Default::default() });
			assert!(html.contains(SWITCH));
			assert_eq!(sides(&html), shown);
		}
	}

	#[test]
	fn the_switch_names_both_states() {
		let html = page(Start { parts: BOTH, ..Default::default() });
		assert!(html.contains("title=\"Connected\"") && html.contains("title=\"Not set up\""), "{html}");
		assert!(html.contains("Wallet</button>") && html.contains("Server</button>"), "{html}");
		let html = page(Start { parts: BOTH, refused: true, ..Default::default() });
		assert!(html.contains("title=\"Sign in again\""));
	}

	#[test]
	fn a_lost_login_does_not_leave_the_wallet() {
		let html = page(Start { parts: BOTH, refused: true, ..Default::default() });
		assert_eq!(sides(&html), [Some(true), Some(false)]);
		assert!(!html.contains("toast error") && html.contains("title=\"Sign in again\""), "only the switch says it here");
	}

	#[test]
	fn an_lsp_only_app_offers_a_wallet() {
		let html = page(Start { parts: LSP, side: Side::Lsp, ..Default::default() });
		assert!(!html.contains(SWITCH));
		assert_eq!(sides(&html)[1], Some(true));
		assert!(html.contains("Add a wallet"));
		let html = page(Start { parts: LSP, side: Side::Wallet, ..Default::default() });
		assert!(html.contains(SWITCH), "the way back");
		assert_eq!(sides(&html), [Some(true), Some(false)]);
		let html = page(Start { parts: BOTH, side: Side::Lsp, ..Default::default() });
		assert!(!html.contains("Add a wallet") && html.contains("Stable Channels Wallet"));
	}

	#[test]
	fn a_message_stays_on_its_own_side() {
		for about in [Side::Wallet, Side::Lsp] {
			for side in [Side::Wallet, Side::Lsp] {
				let html = page(Start { parts: BOTH, side, message: Some((about, "peer lost")), ..Default::default() });
				assert_eq!(html.contains("peer lost"), side == about, "{about:?} on {side:?}");
			}
		}
	}

	/// A page whose clock only the test moves.
	struct Clocked {
		runtime: tokio::runtime::Runtime,
		dom: VirtualDom,
	}

	impl Clocked {
		fn new(start: Start) -> Self {
			let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
			let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { start });
			dom.rebuild_in_place();
			Self { runtime, dom }
		}

		fn wait(&mut self, seconds: u64) -> String {
			let dom = &mut self.dom;
			self.runtime.block_on(async {
				let end = tokio::time::Instant::now() + std::time::Duration::from_secs(seconds);
				while tokio::time::timeout_at(end, dom.wait_for_work()).await.is_ok() {
					dom.render_immediate(&mut dioxus::dioxus_core::NoOpMutations);
				}
				dom.render_immediate(&mut dioxus::dioxus_core::NoOpMutations);
			});
			dioxus_ssr::render(&self.dom)
		}

		fn does(&self, act: impl FnOnce(AppCtx, WalletCtx)) {
			self.dom.in_scope(ScopeId::APP, || act(consume_context(), consume_context()));
		}
	}

	#[test]
	fn every_message_goes_by_itself() {
		let mut page = Clocked::new(Start { parts: BOTH, side: Side::Lsp, message: Some((Side::Lsp, "peer lost")), ..Default::default() });
		page.does(|ctx, _| ctx.success("Copied"));
		let html = page.wait(5);
		assert!(html.contains("peer lost") && html.contains("Copied"));
		let html = page.wait(3);
		assert!(html.contains("peer lost") && !html.contains("Copied"), "an error stays longer");
		assert!(!page.wait(4).contains("peer lost"));
	}

	#[test]
	fn an_error_waits_until_someone_can_read_it() {
		let mut page = Clocked::new(Start { parts: BOTH, message: Some((Side::Lsp, "peer lost")), ..Default::default() });
		page.does(|ctx, _| ctx.success("Copied"));
		assert!(!page.wait(60).contains("peer lost"));
		page.does(|ctx, _| ctx.show(Side::Lsp));
		let html = page.wait(8);
		assert!(html.contains("peer lost") && !html.contains("Copied"), "old good news is not shown late");
		assert!(!page.wait(4).contains("peer lost"));
	}

	#[test]
	fn a_message_stays_while_someone_points_at_it() {
		for (is_error, seen, runs) in [(true, true, true), (true, false, false), (false, true, true), (false, false, true)] {
			assert_eq!(time_runs(is_error, seen, false), runs, "{is_error} {seen}");
			assert!(!time_runs(is_error, seen, true));
		}
	}

	#[test]
	fn a_message_behind_the_lock_waits_too() {
		let mut page = Clocked::new(Start { parts: BOTH, message: Some((Side::Wallet, "not sent")), ..Default::default() });
		page.does(|_, wallet| drop(crate::lock::fixtures::locked_with(wallet.lock, crate::lock::LockState::Locked, false)));
		page.wait(60);
		page.does(|_, wallet| wallet.lock.state.clone().set(crate::lock::LockState::Off));
		assert!(page.wait(8).contains("not sent"));
		assert!(!page.wait(4).contains("not sent"));
	}
}
