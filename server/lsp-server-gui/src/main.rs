// No black window next to the app on Windows.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod actions;
mod config;
mod dashboard;
#[cfg(not(target_arch = "wasm32"))]
mod files;
mod format;
mod health;
mod history;
mod ledger;
#[cfg(not(target_arch = "wasm32"))]
mod lock;
#[cfg(not(target_arch = "wasm32"))]
mod login;
#[cfg(not(target_arch = "wasm32"))]
mod notify;
#[cfg(not(target_arch = "wasm32"))]
mod owner;
mod platform;
#[cfg(not(target_arch = "wasm32"))]
mod profile;
mod shell;
#[cfg(not(target_arch = "wasm32"))]
mod single;
mod state;
#[cfg(not(target_arch = "wasm32"))]
mod tray;
mod ui;
#[cfg(not(target_arch = "wasm32"))]
mod wallet;
#[cfg(not(target_arch = "wasm32"))]
mod zip;

// Native entry point
#[cfg(not(target_arch = "wasm32"))]
fn main() {
	use dioxus::desktop::tao::event::Event;
	use dioxus::desktop::{Config, LogicalSize, WindowBuilder, WindowCloseBehaviour};

	let _ = rustls::crypto::ring::default_provider().install_default();

	tracing_subscriber::fmt()
		.with_env_filter(
			tracing_subscriber::EnvFilter::try_from_default_env()
				.unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
		)
		.init();

	if std::env::args().any(|arg| arg == single::QUIT) {
		let ended = files::app_dir().map(|dir| single::end_running(&dir, std::time::Duration::from_secs(60)));
		std::process::exit(if matches!(ended, None | Some(Ok(true))) { 0 } else { 1 });
	}

	let (_, _, lsp_found) = ui::startup();
	let parts = shell::Parts::on_this_computer(&platform::load_prefs(), lsp_found);
	let launch = tray::launch(std::env::args().any(|arg| arg == login::BACKGROUND), parts.wallet);
	if launch == tray::Launch::NotAtAll {
		return;
	}
	let in_background = launch == tray::Launch::Background;

	// A folder that can't be used does not keep the app from starting: the wallet has a lock of its own.
	let start = |dir: std::path::PathBuf| match in_background {
		true => single::start_quietly(&dir),
		false => single::start(&dir, std::time::Duration::from_secs(25)),
	};
	let _lock = match files::app_dir().map(start) {
		Some(Ok(single::Start::AlreadyRunning)) => return,
		Some(Ok(single::Start::First(lock))) => Some(lock),
		Some(Err(error)) => {
			tracing::warn!("the app's folder can't be used: {error}");
			None
		},
		None => None,
	};

	if let Ok(entry) = login::here() {
		entry.refresh();
	}
	if in_background {
		tray::start_unseen();
	}
	let ((width, height), (min_width, min_height)) = parts.window_size();
	let window = WindowBuilder::new()
		.with_title("Stable Channels")
		.with_inner_size(LogicalSize::new(width, height))
		.with_min_inner_size(LogicalSize::new(min_width, min_height));
	// Linux loads the page only in a window that is there, so the app hides it a moment later.
	let window = if in_background && !cfg!(target_os = "linux") { window.with_visible(false) } else { window };
	let icon = dioxus::desktop::icon_from_memory(include_bytes!("../assets/icon.png")).expect("the icon is a picture");
	let config = Config::new()
		.with_window(window)
		.with_background_color((0, 0, 0, 255))
		// The Mac takes its icon from the app instead.
		.with_icon(icon)
		// The app decides what closing the window does.
		.with_close_behaviour(WindowCloseBehaviour::WindowHides)
		// Also when the computer shuts down or the Dock ends the app: the wallet stops before the process does.
		.with_custom_event_handler(|event, _| {
			if let Event::LoopDestroyed = event {
				wallet::stop_running();
			}
		});
	#[cfg(target_os = "macos")]
	let config = config.with_menu(tray::menu_bar());
	#[cfg(not(target_os = "macos"))]
	let config = config.with_menu(None);

	dioxus::LaunchBuilder::desktop().with_cfg(config).launch(ui::App);
}

// WASM entry point
#[cfg(target_arch = "wasm32")]
fn main() {
	platform::install_panic_hook();
	dioxus::LaunchBuilder::web().launch(ui::App);
}
