//! Platform services that differ between the desktop and web builds.

use crate::state::Prefs;

/// Sleep without blocking the UI thread.
pub async fn sleep_ms(ms: u64) {
	#[cfg(not(target_arch = "wasm32"))]
	tokio::time::sleep(std::time::Duration::from_millis(ms)).await;

	#[cfg(target_arch = "wasm32")]
	{
		use wasm_bindgen::{closure::Closure, JsCast, JsValue};

		let promise = js_sys::Promise::new(&mut |resolve, _reject| {
			let resolve_from_timer = resolve.clone();
			let callback = Closure::once_into_js(move || {
				let _ = resolve_from_timer.call0(&JsValue::UNDEFINED);
			});
			let scheduled = web_sys::window()
				.and_then(|win| {
					win.set_timeout_with_callback_and_timeout_and_arguments_0(
						callback.as_ref().unchecked_ref(),
						ms.min(i32::MAX as u64) as i32,
					)
					.ok()
				})
				.is_some();
			if !scheduled {
				let _ = resolve.call0(&JsValue::UNDEFINED);
			}
		});
		let _ = wasm_bindgen_futures::JsFuture::from(promise).await;
	}
}

/// Runs something that may block on a thread of its own. None when it could not finish.
#[cfg(not(target_arch = "wasm32"))]
pub async fn aside<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
	let (reply, answer) = tokio::sync::oneshot::channel();
	std::thread::Builder::new().name("app-work".into()).spawn(move || drop(reply.send(work()))).ok()?;
	answer.await.ok()
}

#[cfg(not(target_arch = "wasm32"))]
thread_local! {
	// Kept alive so X11 clipboard ownership survives after the copy call returns.
	static CLIPBOARD: std::cell::RefCell<Option<arboard::Clipboard>> = const { std::cell::RefCell::new(None) };
}

/// Copy text to the system clipboard; returns false if the platform refused.
#[cfg(not(target_arch = "wasm32"))]
pub fn copy_text(text: &str) -> bool {
	CLIPBOARD.with(|slot| {
		let mut slot = slot.borrow_mut();
		if slot.is_none() {
			*slot = arboard::Clipboard::new().ok();
		}
		match slot.as_mut() {
			Some(clipboard) => clipboard.set_text(text.to_string()).is_ok(),
			None => false,
		}
	})
}

/// Recognises a copied secret without keeping it.
#[cfg(not(target_arch = "wasm32"))]
struct Secret {
	number: u64,
	keys: std::hash::RandomState,
	hash: u64,
}

#[cfg(not(target_arch = "wasm32"))]
impl Secret {
	fn new(number: u64, text: &str) -> Self {
		use std::hash::BuildHasher;
		let keys = std::hash::RandomState::new();
		Self { number, hash: keys.hash_one(text), keys }
	}

	/// `number` belongs to the copy that asks, a newer one is left alone.
	fn is_in(&self, clipboard: &str, number: Option<u64>) -> bool {
		use std::hash::BuildHasher;
		number.is_none_or(|number| number == self.number) && self.keys.hash_one(clipboard) == self.hash
	}
}

#[cfg(not(target_arch = "wasm32"))]
static SECRET: std::sync::Mutex<Option<Secret>> = std::sync::Mutex::new(None);

/// Copies something that clipboard histories should not keep, and takes it out again after a while.
#[cfg(not(target_arch = "wasm32"))]
pub fn copy_secret(text: &str, stays: std::time::Duration) -> bool {
	#[cfg(target_os = "macos")]
	use arboard::SetExtApple;
	#[cfg(all(unix, not(target_os = "macos")))]
	use arboard::SetExtLinux;
	#[cfg(windows)]
	use arboard::SetExtWindows;

	let copied = CLIPBOARD.with(|slot| {
		let mut slot = slot.borrow_mut();
		if slot.is_none() {
			*slot = arboard::Clipboard::new().ok();
		}
		let Some(clipboard) = slot.as_mut() else { return false };
		#[cfg(windows)]
		let set = clipboard.set().exclude_from_monitoring();
		#[cfg(not(windows))]
		let set = clipboard.set().exclude_from_history();
		set.text(text.to_string()).is_ok()
	});
	if copied {
		let mut secret = SECRET.lock().unwrap_or_else(|error| error.into_inner());
		let number = secret.as_ref().map_or(0, |last| last.number + 1);
		*secret = Some(Secret::new(number, text));
		// A thread, because the page may be paused while the window is hidden.
		std::thread::spawn(move || {
			std::thread::sleep(stays);
			clear_secret(Some(number));
		});
	}
	copied
}

/// Empties the clipboard when a copied secret is still in it. Without a number, whichever it is.
#[cfg(not(target_arch = "wasm32"))]
pub fn clear_secret(number: Option<u64>) {
	let secret = SECRET.lock().unwrap_or_else(|error| error.into_inner());
	// The clipboard is only touched when something was copied.
	let Some(secret) = secret.as_ref() else { return };
	let Ok(mut clipboard) = arboard::Clipboard::new() else { return };
	if clipboard.get_text().is_ok_and(|text| secret.is_in(&text, number)) {
		let _ = clipboard.clear();
	}
}

/// What was copied last.
#[cfg(not(target_arch = "wasm32"))]
pub enum Copied {
	File(std::path::PathBuf),
	Text(String),
	/// Red, green, blue and alpha for each pixel.
	Picture { width: u32, height: u32, rgba: Vec<u8> },
}

/// Blocks, another program may have to hand it over.
#[cfg(not(target_arch = "wasm32"))]
pub fn copied() -> Option<Copied> {
	let mut clipboard = arboard::Clipboard::new().ok()?;
	// A copied file also counts as text, its name.
	if let Some(path) = clipboard.get().file_list().ok().and_then(|files| files.into_iter().next()) {
		return Some(Copied::File(path));
	}
	if let Some(text) = clipboard.get_text().ok().filter(|text| !text.trim().is_empty()) {
		return Some(Copied::Text(text));
	}
	let picture = clipboard.get_image().ok()?;
	Some(Copied::Picture {
		width: picture.width.try_into().ok()?,
		height: picture.height.try_into().ok()?,
		rgba: picture.bytes.into_owned(),
	})
}

/// Copy text via the browser; resolves to false when both clipboard paths fail.
#[cfg(target_arch = "wasm32")]
pub async fn copy_text(text: &str) -> bool {
	// navigator.clipboard needs a secure context; Umbrel serves plain HTTP, so fall back to execCommand.
	let literal = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string());
	let script = format!(
		r#"
		const text = {literal};
		const fallback = () => {{
			const previousFocus = document.activeElement;
			const area = document.createElement("textarea");
			area.value = text;
			area.setAttribute("readonly", "");
			area.style.position = "fixed";
			area.style.left = "-10000px";
			area.style.top = "0";
			document.body.appendChild(area);
			area.select();
			try {{ return document.execCommand("copy"); }} catch (_) {{ return false; }} finally {{
				area.remove();
				if (previousFocus && typeof previousFocus.focus === "function") previousFocus.focus();
			}}
		}};
		if (navigator.clipboard && window.isSecureContext) {{
			return navigator.clipboard.writeText(text).then(() => true, fallback);
		}}
		return fallback();
		"#
	);
	dioxus::document::eval(&script).await.ok().and_then(|v| v.as_bool()).unwrap_or(false)
}

#[cfg(not(target_arch = "wasm32"))]
fn prefs_path() -> Option<std::path::PathBuf> {
	crate::files::app_dir().map(|dir| dir.join("prefs.json"))
}

/// Where the dashboard kept its preferences before the wallet moved in.
#[cfg(not(target_arch = "wasm32"))]
fn old_prefs_path() -> Option<std::path::PathBuf> {
	dirs::config_dir().map(|dir| dir.join("lsp-server-gui").join("prefs.json"))
}

#[cfg(not(target_arch = "wasm32"))]
fn read_prefs(path: Option<std::path::PathBuf>, old: Option<std::path::PathBuf>) -> Option<String> {
	let path = path?;
	if path.exists() {
		return std::fs::read_to_string(path).ok();
	}
	std::fs::read_to_string(old?).ok()
}

#[cfg(target_arch = "wasm32")]
const PREFS_KEY: &str = "lsp-server-gui.prefs";

/// Load persisted preferences, falling back to defaults.
pub fn load_prefs() -> Prefs {
	#[cfg(not(target_arch = "wasm32"))]
	let raw = read_prefs(prefs_path(), old_prefs_path());

	#[cfg(target_arch = "wasm32")]
	let raw = web_sys::window()
		.and_then(|win| win.local_storage().ok().flatten())
		.and_then(|storage| storage.get_item(PREFS_KEY).ok().flatten());

	raw.and_then(|raw| serde_json::from_str(&raw).ok()).unwrap_or_default()
}

/// Persist preferences; failures are ignored (preferences are a convenience).
pub fn save_prefs(prefs: &Prefs) {
	let Ok(raw) = serde_json::to_string(prefs) else { return };

	#[cfg(not(target_arch = "wasm32"))]
	if let Some(path) = prefs_path() {
		let _ = crate::files::write_private(&path, &raw);
	}

	#[cfg(target_arch = "wasm32")]
	if let Some(storage) = web_sys::window().and_then(|win| win.local_storage().ok().flatten()) {
		let _ = storage.set_item(PREFS_KEY, &raw);
	}
}

/// Native open-file dialog.
#[cfg(not(target_arch = "wasm32"))]
pub async fn pick_file(filters: &[(&str, &[&str])]) -> Option<std::path::PathBuf> {
	let mut dialog = rfd::AsyncFileDialog::new();
	for (name, extensions) in filters {
		dialog = dialog.add_filter(*name, extensions);
	}
	dialog.pick_file().await.map(|handle| handle.path().to_path_buf())
}

/// Native save-file dialog.
#[cfg(not(target_arch = "wasm32"))]
pub async fn save_file(
	filters: &[(&str, &[&str])], file_name: &str, directory: Option<std::path::PathBuf>,
) -> Option<std::path::PathBuf> {
	let mut dialog = rfd::AsyncFileDialog::new().set_file_name(file_name);
	for (name, extensions) in filters {
		dialog = dialog.add_filter(*name, extensions);
	}
	if let Some(directory) = directory {
		dialog = dialog.set_directory(directory);
	}
	dialog.save_file().await.map(|handle| handle.path().to_path_buf())
}

/// Opens the folder of a file, with the file marked where the system can do that.
#[cfg(not(target_arch = "wasm32"))]
pub fn show_in_folder(path: &std::path::Path) {
	use std::process::Command;
	let mut command = if cfg!(target_os = "macos") {
		let mut open = Command::new("open");
		open.arg("-R").arg(path);
		open
	} else if cfg!(target_os = "windows") {
		let mut select = std::ffi::OsString::from("/select,");
		select.push(path);
		let mut explorer = Command::new("explorer");
		explorer.arg(select);
		explorer
	} else {
		let mut open = Command::new("xdg-open");
		open.arg(path.parent().unwrap_or(path));
		open
	};
	// Waited for on a thread of its own, so nothing is left behind when it ends.
	if let Ok(mut child) = command.spawn() {
		std::thread::spawn(move || child.wait());
	}
}

/// The page where the Mac lets its user allow notifications again.
#[cfg(not(target_arch = "wasm32"))]
pub fn open_notification_settings() {
	let page = "x-apple.systempreferences:com.apple.Notifications-Settings.extension";
	if let Ok(mut child) = std::process::Command::new("open").arg(page).spawn() {
		std::thread::spawn(move || child.wait());
	}
}

/// Offer `content` to the browser as a file download.
#[cfg(target_arch = "wasm32")]
pub fn download_text(file_name: &str, mime: &str, content: &str) -> Result<(), String> {
	use wasm_bindgen::JsCast;

	let err = |e: wasm_bindgen::JsValue| format!("{:?}", e);
	let parts = js_sys::Array::of1(&wasm_bindgen::JsValue::from_str(content));
	let options = web_sys::BlobPropertyBag::new();
	options.set_type(mime);
	let blob = web_sys::Blob::new_with_str_sequence_and_options(&parts, &options).map_err(err)?;
	let url = web_sys::Url::create_object_url_with_blob(&blob).map_err(err)?;
	let document = web_sys::window().and_then(|w| w.document()).ok_or("no document")?;
	let anchor = document
		.create_element("a")
		.map_err(err)?
		.dyn_into::<web_sys::HtmlAnchorElement>()
		.map_err(|_| "anchor cast failed".to_string())?;
	anchor.set_href(&url);
	anchor.set_download(file_name);
	anchor.click();
	let _ = web_sys::Url::revoke_object_url(&url);
	Ok(())
}

/// What the setup page answered when asked for the GUI token.
#[cfg(any(target_arch = "wasm32", test))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SetupToken {
	/// A token to log in with.
	Found(String),
	/// The page is closed to this browser (not logged into Umbrel, or not on Umbrel): stop asking.
	Refused,
	/// No usable answer yet; ask again later.
	Unavailable,
}

/// Longest token the setup page may hand over, in hex characters.
#[cfg(any(target_arch = "wasm32", test))]
const MAX_SETUP_TOKEN_HEX: usize = 8192;

/// Reads the setup page's answer: 401/403/404 refuse for good, otherwise a non-empty hex token up to 8192 characters.
#[cfg(any(target_arch = "wasm32", test))]
pub fn read_setup_answer(status: u16, body: &str) -> SetupToken {
	if matches!(status, 401 | 403 | 404) {
		return SetupToken::Refused;
	}
	let token = body.trim();
	let is_token = (200..300).contains(&status)
		&& !token.is_empty()
		&& token.len() <= MAX_SETUP_TOKEN_HEX
		&& token.bytes().all(|b| b.is_ascii_hexdigit());
	if is_token {
		SetupToken::Found(token.to_string())
	} else {
		SetupToken::Unavailable
	}
}

/// Fetch the same-origin GUI token the serving container publishes at /setup/token.txt.
#[cfg(target_arch = "wasm32")]
pub async fn fetch_setup_token() -> SetupToken {
	use wasm_bindgen::JsCast;

	let Some(win) = web_sys::window() else { return SetupToken::Unavailable };
	let Ok(resp) = wasm_bindgen_futures::JsFuture::from(win.fetch_with_str("/setup/token.txt")).await else {
		return SetupToken::Unavailable;
	};
	let Ok(resp) = resp.dyn_into::<web_sys::Response>() else { return SetupToken::Unavailable };
	if !resp.ok() {
		return read_setup_answer(resp.status(), "");
	}
	let Ok(text) = resp.text() else { return SetupToken::Unavailable };
	let body = wasm_bindgen_futures::JsFuture::from(text).await.ok().and_then(|t| t.as_string()).unwrap_or_default();
	read_setup_answer(resp.status(), &body)
}

/// Show a crash notice in the page when the app panics after mounting.
#[cfg(target_arch = "wasm32")]
pub fn install_panic_hook() {
	let previous = std::panic::take_hook();
	std::panic::set_hook(Box::new(move |info| {
		previous(info);
		// The std hook writes to a stderr that goes nowhere in the browser, so echo the message to the console.
		web_sys::console::error_1(&info.to_string().into());
		if let Some(body) = web_sys::window().and_then(|w| w.document()).and_then(|d| d.body()) {
			body.set_inner_html(
				"<div id=\"loading_text\"><p>The app has crashed. See the developer console for details.</p></div>",
			);
		}
	}));
}

#[cfg(test)]
mod tests {
	use super::*;

	#[cfg(not(target_arch = "wasm32"))]
	#[test]
	fn only_the_secret_itself_is_taken_out_of_the_clipboard() {
		let secret = Secret::new(3, "legal winner");
		assert!(secret.is_in("legal winner", Some(3)) && secret.is_in("legal winner", None));
		assert!(!secret.is_in("something else", None), "copied by the user since then");
		assert!(!secret.is_in("legal winner", Some(2)), "a newer copy has its own 60 seconds");
	}

	#[cfg(not(target_arch = "wasm32"))]
	#[test]
	fn old_settings_are_taken_over_once() {
		let dir = tempfile::tempdir().unwrap();
		let (new, old) = (dir.path().join("new.json"), dir.path().join("old.json"));
		let read = || read_prefs(Some(new.clone()), Some(old.clone()));
		assert_eq!(read(), None);
		std::fs::write(&old, "old").unwrap();
		assert_eq!(read().as_deref(), Some("old"));
		std::fs::write(&new, "new").unwrap();
		assert_eq!(read().as_deref(), Some("new"));
	}

	#[test]
	fn unknown_and_missing_settings_keep_the_defaults() {
		let old: Prefs = serde_json::from_str(r#"{"theme":"Dark","auto_refresh":false,"later":1}"#).unwrap();
		assert_eq!(old, Prefs { theme: crate::state::Theme::Dark, auto_refresh: false, ..Prefs::default() });
		let prefs = Prefs { side: crate::shell::Side::Lsp, close_explained: true, ..Prefs::default() };
		assert_eq!(serde_json::from_str::<Prefs>(&serde_json::to_string(&prefs).unwrap()).unwrap(), prefs);
	}

	#[test]
	fn the_setup_page_hands_over_any_hex_token_up_to_8192_characters() {
		let token = "0201".repeat(60);
		assert_eq!(read_setup_answer(200, &format!("{token}\n")), SetupToken::Found(token));
		let upper = "AB".repeat(4096);
		assert_eq!(read_setup_answer(200, &upper), SetupToken::Found(upper.clone()));
		assert_eq!(read_setup_answer(200, &"ab".repeat(4097)), SetupToken::Unavailable, "longer than 8192");
		for body in ["", "  \n", "not hex", "<html></html>"] {
			assert_eq!(read_setup_answer(200, body), SetupToken::Unavailable, "{body:?}");
		}
	}

	#[test]
	fn a_refused_setup_page_stops_the_polling() {
		for status in [401, 403, 404] {
			assert_eq!(read_setup_answer(status, "0201"), SetupToken::Refused, "{status}");
		}
		assert_eq!(read_setup_answer(502, ""), SetupToken::Unavailable, "a gateway hiccup is retried");
	}
}
