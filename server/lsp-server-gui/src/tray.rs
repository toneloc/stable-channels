//! What closing the window does, and the icon that stays when the window is gone.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::TryRecvError;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use dioxus::core::spawn_forever;
use dioxus::desktop::muda::{Menu, MenuItem, PredefinedMenuItem};
use dioxus::desktop::tao::event::Event;
use dioxus::desktop::tao::window::Window;
use dioxus::desktop::trayicon::init_tray_icon;
use dioxus::desktop::{
	icon_from_memory, use_muda_event_handler, use_tray_menu_event_handler, use_wry_event_handler, window, WindowCloseBehaviour,
	WindowEvent,
};
use dioxus::prelude::*;
use wallet_engine::engine::Phase;
use wallet_engine::snapshot::WalletSnapshot;
use wallet_engine::wallet::ClosingStep;

use crate::lock::LockState;
use crate::platform::sleep_ms;
use crate::single::Asked;
use crate::state::AppCtx;
use crate::wallet::{shut_down, wallet_dot, Asking, WalletCtx, WalletState};

/// The app is closing, so a new copy may start.
static ENDING: AtomicBool = AtomicBool::new(false);
/// A second start asked for the window.
static SHOW_WINDOW: AtomicBool = AtomicBool::new(false);
/// An installer asked the app to end.
static END_ASKED: AtomicBool = AtomicBool::new(false);
static WINDOW: OnceLock<Arc<Window>> = OnceLock::new();

/// The app was started without its window, and nobody has seen it yet.
static UNSEEN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Launch {
	Window,
	Background,
	NotAtAll,
}

/// `background`: the computer started the app, not the user. `wallet`: there is one to run.
pub fn launch(background: bool, wallet: bool) -> Launch {
	match (background, wallet) {
		(false, _) => Launch::Window,
		(true, true) => Launch::Background,
		(true, false) => Launch::NotAtAll,
	}
}

pub fn start_unseen() {
	UNSEEN.store(true, Ordering::SeqCst);
}

/// The wallet can't go on without its user.
fn needs_user(state: &WalletState, lock: &LockState) -> bool {
	matches!(state, WalletState::NotOpened(_) | WalletState::Open(Phase::Failed { .. } | Phase::Damaged | Phase::Stopped)) || matches!(lock, LockState::Unreadable(_))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum OnClose {
	Hide,
	/// Without an icon there would be no way back to a hidden window.
	Minimise,
	Exit,
}

/// `wallet`: one is running. `tray`: its icon could be made.
pub fn on_close(wallet: bool, tray: bool) -> OnClose {
	match (wallet, tray) {
		(true, true) => OnClose::Hide,
		(true, false) => OnClose::Minimise,
		(false, _) => OnClose::Exit,
	}
}

/// Something that is better finished before the app ends. Nothing is lost when it is not.
pub fn wait_reason(snapshot: &WalletSnapshot) -> Option<&'static str> {
	let unsent = |txid: &Option<String>| txid.is_none();
	if snapshot.open_trade.is_some() {
		Some("A trade is waiting for its answer.")
	} else if snapshot.moving.as_ref().is_some_and(|moving| unsent(&moving.txid)) {
		Some("Bitcoin is about to be moved.")
	} else if snapshot.opening.as_ref().is_some_and(|opening| unsent(&opening.txid)) {
		Some("Your account is being opened.")
	} else if snapshot.closing.as_ref().is_some_and(|closing| closing.step == ClosingStep::Asked) {
		Some("Your account is being closed.")
	} else {
		None
	}
}

const SHOW: &str = "show-window";
const QUIT: &str = "quit";

/// The icon in the menu bar or tray, with the wallet's state in its menu. It is there for as long as there is a wallet.
#[component]
pub fn TrayIcon() -> Element {
	let mut wallet = use_context::<WalletCtx>();
	let (line, made) = use_hook(|| {
		let line = MenuItem::new("", false, None);
		// Linux without the tray library panics here; the app goes on without an icon.
		let made = catch_unwind(AssertUnwindSafe(|| make(&line))).unwrap_or_else(|_| Err("no tray library".into()));
		if let Err(error) = &made {
			tracing::warn!("no tray icon: {error}");
		}
		(line, made.is_ok())
	});
	use_effect(move || wallet.tray.set(made));
	use_hook(|| {
		if UNSEEN.load(Ordering::SeqCst) {
			// Without an icon the window must be somewhere, and Linux starts with a visible one.
			window().set_visible(!made);
			window().set_minimized(!made);
			wallet.focused.set(false);
		}
	});
	use_effect(move || {
		let dot = wallet_dot(&wallet.state.read(), &wallet.snapshot.read());
		line.set_text(format!("Wallet: {}", dot.label));
	});
	rsx! {}
}

fn make(line: &MenuItem) -> Result<(), Box<dyn std::error::Error>> {
	let menu = Menu::new();
	menu.append_items(&[
		&MenuItem::with_id(SHOW, "Open Stable Channels", true, None),
		line,
		&PredefinedMenuItem::separator(),
		&MenuItem::with_id(QUIT, "Quit", true, None),
	])?;
	// The Mac draws its menu bar in one colour, dark or light.
	let picture: &[u8] = if cfg!(target_os = "macos") {
		include_bytes!("../assets/tray-template.png")
	} else {
		include_bytes!("../assets/tray.png")
	};
	let tray = init_tray_icon(menu, Some(icon_from_memory(picture)?));
	#[cfg(target_os = "macos")]
	tray.set_icon_as_template(true);
	tray.set_tooltip(Some("Stable Channels"))?;
	Ok(())
}

/// The Mac's menu. Its Quit is the app's own, so the wallet stops cleanly.
#[cfg(target_os = "macos")]
pub fn menu_bar() -> Menu {
	use dioxus::desktop::muda::Submenu;

	let menu = Menu::new();
	let app = Submenu::new("Stable Channels", true);
	let edit = Submenu::new("Edit", true);
	let window = Submenu::new("Window", true);
	let quit = MenuItem::with_id(QUIT, "Quit Stable Channels", true, "Cmd+Q".parse().ok());
	let filled = app
		.append_items(&[
			&PredefinedMenuItem::about(None, None),
			&PredefinedMenuItem::separator(),
			&PredefinedMenuItem::hide(None),
			&PredefinedMenuItem::hide_others(None),
			&PredefinedMenuItem::show_all(None),
			&PredefinedMenuItem::separator(),
			&quit,
		])
		.and_then(|()| {
			edit.append_items(&[
				&PredefinedMenuItem::undo(None),
				&PredefinedMenuItem::redo(None),
				&PredefinedMenuItem::separator(),
				&PredefinedMenuItem::cut(None),
				&PredefinedMenuItem::copy(None),
				&PredefinedMenuItem::paste(None),
				&PredefinedMenuItem::separator(),
				&PredefinedMenuItem::select_all(None),
			])
		})
		.and_then(|()| {
			window.append_items(&[
				&PredefinedMenuItem::minimize(None),
				&PredefinedMenuItem::fullscreen(None),
				&PredefinedMenuItem::close_window(None),
			])
		})
		.and_then(|()| menu.append_items(&[&app, &edit, &window]));
	if let Err(error) = filled {
		tracing::warn!("the menu is not complete: {error}");
	}
	menu
}

/// What the window still does once the framework has hidden it.
#[derive(Clone, Copy, PartialEq)]
enum Then {
	Show,
	Minimise,
}

/// Everything that opens, hides or ends the app from outside the page.
pub fn use_window_events(ctx: AppCtx, wallet: WalletCtx) {
	use_hook(answer_second_starts);
	use_hook(keep_page_awake);
	// Other programs can't record the window while it shows the recovery phrase. Linux has no such switch.
	use_effect(move || {
		let secret = wallet.backup.read().step == crate::wallet::backup::Step::Words;
		window().set_content_protection(secret);
	});
	use_effect(move || {
		if needs_user(&wallet.state.read(), &wallet.lock.state.read()) && UNSEEN.load(Ordering::SeqCst) {
			show_window();
		}
	});
	// The page inside has the focus there, so nothing tells the window that the user went to another program.
	#[cfg(windows)]
	use_future(move || async move {
		loop {
			crate::platform::sleep_ms(500).await;
			let focused = in_front(false, foreground());
			if focused != *wallet.focused.peek() {
				attention(wallet, focused);
			}
		}
	});
	let mut then = use_hook(|| CopyValue::new(None::<Then>));
	use_wry_event_handler(move |event, _| match event {
		Event::WindowEvent { event: WindowEvent::CloseRequested, .. } => {
			wallet.hide_words();
			then.set(closed(ctx, wallet));
		},
		Event::WindowEvent { event: WindowEvent::Focused(focused), .. } => {
			attention(wallet, in_front(*focused, foreground()));
		},
		Event::MainEventsCleared if PULSE.swap(false, Ordering::SeqCst) => {
			let _ = window().webview.evaluate_script("0");
		},
		// The last step of the same turn, so nobody sees the window go and come back.
		Event::MainEventsCleared => match then.take() {
			_ if END_ASKED.swap(false, Ordering::SeqCst) => quit(ctx, wallet),
			_ if SHOW_WINDOW.swap(false, Ordering::SeqCst) => show_window(),
			Some(Then::Show) => show_window(),
			Some(Then::Minimise) => {
				window().set_visible(true);
				window().set_minimized(true);
			},
			None => {},
		},
		// A click on the Dock.
		Event::Reopen { .. } => show_window(),
		_ => {},
	});
	let chosen = move |id: &str| match id {
		SHOW => show_window(),
		QUIT => quit(ctx, wallet),
		_ => {},
	};
	// One library sends both menus' clicks, through whichever handler was set first.
	use_muda_event_handler(move |event| chosen(&event.id().0));
	use_tray_menu_event_handler(move |event| chosen(&event.id().0));
}

/// `said`: what the window's own event tells. On Windows the page inside takes the focus from its window, which then
/// says that it lost it, so there the system is asked (`foreground`).
fn in_front(said: bool, foreground: Option<bool>) -> bool {
	foreground.unwrap_or(said)
}

/// Whether the window that the user works with is this one.
#[cfg(windows)]
fn foreground() -> Option<bool> {
	use dioxus::desktop::tao::platform::windows::WindowExtWindows;
	let active = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
	Some(active.0 as isize == window().hwnd())
}

#[cfg(not(windows))]
fn foreground() -> Option<bool> {
	None
}

/// The user came to the window or left it.
fn attention(wallet: WalletCtx, focused: bool) {
	if focused {
		// A window that comes back after hours locks before anyone reads it.
		crate::lock::used(wallet);
	} else {
		wallet.hide_words();
	}
	wallet.focused.clone().set(focused);
}

pub fn show_window() {
	UNSEEN.store(false, Ordering::SeqCst);
	let window = window();
	window.set_visible(true);
	window.set_minimized(false);
	window.set_focus();
}

/// Shows the window from any thread.
pub fn ask_for_window() {
	ask_main_thread(&SHOW_WINDOW);
}

fn ask_main_thread(wish: &AtomicBool) {
	wish.store(true, Ordering::SeqCst);
	// Only wakes the main thread, which is the one that may touch the window.
	if let Some(window) = WINDOW.get() {
		window.request_redraw();
	}
}

/// Someone started the app again. A thread watches for that, because the page may be paused while the window is hidden.
fn answer_second_starts() {
	let _ = WINDOW.set(window().window.clone());
	crate::notify::start();
	let Some(dir) = crate::files::app_dir() else { return };
	std::thread::spawn(move || {
		crate::single::answer(&dir, Duration::from_millis(500), &ENDING, |asked| {
			ask_main_thread(if asked == Asked::End { &END_ASKED } else { &SHOW_WINDOW });
		});
	});
}

/// The user closed the window.
fn closed(ctx: AppCtx, wallet: WalletCtx) -> Option<Then> {
	let mut asking = wallet.asking;
	let does = on_close(wallet.is_running(), *wallet.tray.peek());
	if does == OnClose::Exit {
		quit(ctx, wallet);
		return None;
	}
	if !ctx.prefs.peek().close_explained && *asking.peek() != Some(Asking::FirstClose) {
		asking.set(Some(Asking::FirstClose));
		return Some(Then::Show);
	}
	explained(ctx, wallet);
	ctx.show_first();
	wallet.focused.clone().set(false);
	(does == OnClose::Minimise).then_some(Then::Minimise)
}

/// The user has read what closing does.
fn explained(ctx: AppCtx, wallet: WalletCtx) {
	let (mut prefs, mut asking) = (ctx.prefs, wallet.asking);
	if !prefs.peek().close_explained {
		prefs.write().close_explained = true;
	}
	asking.set(None);
}

/// "Keep running" in the first explanation: now the window does what closing it asked for.
pub fn keep_running(ctx: AppCtx, wallet: WalletCtx) {
	if ctx.prefs.peek().notify {
		// From now on the user may miss something, so this is when the system is asked.
		crate::notify::ask();
	}
	explained(ctx, wallet);
	ctx.show_first();
	wallet.focused.clone().set(false);
	if *wallet.tray.peek() {
		window().set_visible(false);
	} else {
		window().set_minimized(true);
	}
}

/// Ends the app, after a question when something is better finished first.
pub fn quit(ctx: AppCtx, wallet: WalletCtx) {
	let reason = wallet.is_running().then(|| wait_reason(&wallet.snapshot.peek())).flatten();
	let mut asking = wallet.asking;
	match reason {
		Some(reason) => {
			asking.set(Some(Asking::Quit(reason)));
			show_window();
		},
		None => quit_now(ctx, wallet),
	}
}

pub fn quit_now(ctx: AppCtx, wallet: WalletCtx) {
	if *wallet.state.peek() == WalletState::Closing {
		return;
	}
	let mut asking = wallet.asking;
	asking.set(None);
	let window = window();
	window.set_visible(false);
	ENDING.store(true, Ordering::SeqCst);
	let done = shut_down(ctx, wallet);
	let (ended, wait) = std::sync::mpsc::channel::<()>();
	std::thread::spawn(move || {
		let _ = done.blocking_recv();
		drop(ended);
		// The usual end is below. A paused page never gets there, and nothing is left to save.
		std::thread::sleep(Duration::from_secs(2));
		std::process::exit(0);
	});
	spawn_forever(async move {
		while wait.try_recv() != Err(TryRecvError::Disconnected) {
			sleep_ms(50).await;
		}
		window.set_close_behavior(WindowCloseBehaviour::WindowCloses);
		window.close();
	});
}

/// How often the page of a hidden window is called. Measured on macOS: 5 s is enough, with 10 s it falls asleep in between.
const PULSE_EVERY: Duration = Duration::from_secs(3);
static PULSE: AtomicBool = AtomicBool::new(false);

/// Nobody sees the page of a closed window, so it is paused, and the framework waits for the page before it runs any of its tasks.
fn keep_page_awake() {
	// A hidden page gets no animation frames. Without this it takes changes only in one.
	let _ = window().webview.evaluate_script("window.interpreter.headless = true");
	std::thread::spawn(|| loop {
		std::thread::sleep(PULSE_EVERY);
		ask_main_thread(&PULSE);
	});
	#[cfg(target_os = "macos")]
	stay_awake_on_a_mac();
}

#[cfg(target_os = "macos")]
fn stay_awake_on_a_mac() {
	use dioxus::desktop::wry::WebViewExtMacOS;
	use objc2::{runtime::NSObjectProtocol, sel};
	use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
	use objc2_web_kit::WKInactiveSchedulingPolicy;

	// The Mac slows down apps without a window. The wallet keeps the dollars steady there, and the Mac itself may still sleep.
	let reason = NSString::from_str("Keeps the wallet's dollars steady");
	let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep;
	std::mem::forget(NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &reason));
	let page = window().webview.webview();
	unsafe {
		let preferences = page.configuration().preferences();
		// New in macOS 14; older ones only slow the page down.
		if preferences.respondsToSelector(sel!(setInactiveSchedulingPolicy:)) {
			preferences.setInactiveSchedulingPolicy(WKInactiveSchedulingPolicy::None);
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn only_a_wallet_is_worth_a_start_in_the_background() {
		assert_eq!(launch(false, false), Launch::Window);
		assert_eq!(launch(false, true), Launch::Window);
		assert_eq!(launch(true, true), Launch::Background);
		assert_eq!(launch(true, false), Launch::NotAtAll);
	}

	#[test]
	fn windows_asks_the_system_whether_the_window_is_in_front() {
		for said in [true, false] {
			assert_eq!(in_front(said, None), said);
			assert!(in_front(said, Some(true)) && !in_front(said, Some(false)));
		}
	}

	#[test]
	fn a_wallet_that_needs_its_user_shows_the_window() {
		let problem = crate::wallet::Problem { retry: true, ..Default::default() };
		let gone = LockState::Unreadable("no answer".into());
		for (state, lock, shows) in [
			(WalletState::Opening, LockState::Reading, false),
			(WalletState::Opening, gone, true),
			(WalletState::Open(Phase::Running), LockState::Locked, false),
			(WalletState::Open(Phase::Retrying { reason: "offline".into(), local: false, seconds: 8 }), LockState::Off, false),
			(WalletState::Open(Phase::Failed { reason: "disk full".into() }), LockState::Off, true),
			(WalletState::Open(Phase::Damaged), LockState::Off, true),
			(WalletState::Open(Phase::Stopped), LockState::Off, true),
			(WalletState::NotOpened(problem), LockState::Off, true),
		] {
			assert_eq!(needs_user(&state, &lock), shows, "{state:?} {lock:?}");
		}
	}
	use wallet_engine::store::trades::Trade;
	use wallet_engine::wallet::{Closing, MoveKind, Moving, Opening};

	#[test]
	fn closing_the_window_never_stops_a_wallet() {
		let table = [
			(true, true, OnClose::Hide),
			(true, false, OnClose::Minimise),
			(false, true, OnClose::Exit),
			(false, false, OnClose::Exit),
		];
		for (wallet, tray, does) in table {
			assert_eq!(on_close(wallet, tray), does, "{wallet} {tray}");
		}
	}

	#[test]
	fn quitting_waits_only_for_what_is_still_being_agreed() {
		let trade = Trade {
			trade_id: "t".into(),
			fee_payment_id: "p".into(),
			request_hash: "h".into(),
			user_channel_id: "1".into(),
			side: "buy".into(),
			amount_usd: 5.0,
			amount_btc: 0.00005,
			fee_usd: 0.05,
			fee_msat: 50_000,
			price: 100_000.0,
			old_expected_usd: 10.0,
			new_expected_usd: 5.0,
			old_backing_sats: 10_000,
			new_backing_sats: 5_000,
			status: "sent".into(),
			reason: None,
			created_at: 0,
			updated_at: 0,
		};
		let moving = |txid: Option<&str>| Some(Moving { kind: MoveKind::In, sats: 5_000, txid: txid.map(String::from) });
		let opening = |txid: Option<&str>| {
			let txid = txid.map(String::from);
			Some(Opening { sats: 50_000, txid, confirmations: 0, confirmations_needed: Some(3), can_cancel: false, can_close: false })
		};
		let closing = |step| Some(Closing { sats: 50_000, step, txid: None, slow: false });
		let none = WalletSnapshot::default;
		let table = [
			(none(), None),
			(WalletSnapshot { open_trade: Some(trade), ..none() }, Some("A trade is waiting for its answer.")),
			(WalletSnapshot { moving: moving(None), ..none() }, Some("Bitcoin is about to be moved.")),
			(WalletSnapshot { moving: moving(Some("aa")), ..none() }, None),
			(WalletSnapshot { opening: opening(None), ..none() }, Some("Your account is being opened.")),
			(WalletSnapshot { opening: opening(Some("aa")), ..none() }, None),
			(WalletSnapshot { closing: closing(ClosingStep::Asked), ..none() }, Some("Your account is being closed.")),
			(WalletSnapshot { closing: closing(ClosingStep::Confirming { confirmations: 1 }), ..none() }, None),
		];
		for (snapshot, reason) in table {
			assert_eq!(wait_reason(&snapshot), reason);
		}
	}
}
