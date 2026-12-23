//! Saves the logs for someone who helps.

use std::path::PathBuf;

use dioxus::prelude::*;

use crate::platform::{aside, save_file, show_in_folder};
use crate::ui::widgets::Spinner;
use crate::wallet::settings::{write_logs, LogsError};
use crate::wallet::WalletCtx;

const FILE: &str = "stable_channels_logs.zip";

#[component]
pub fn Logs() -> Element {
	let wallet = use_context::<WalletCtx>();
	let mut busy = use_signal(|| false);
	let mut done = use_signal(|| None::<Result<PathBuf, LogsError>>);
	let save = move |_| {
		busy.set(true);
		done.set(None);
		spawn(async move {
			let logs = wallet.handle().map(|handle| handle.log_files()).unwrap_or_default();
			let result = if logs.is_empty() {
				Some(Err(LogsError::Nothing))
			} else if let Some(target) = save_file(&[("Zip", &["zip"])], FILE, dirs::download_dir()).await {
				let written = aside(move || write_logs(&logs, &target).map(|_| target)).await;
				Some(written.unwrap_or(Err(LogsError::NotSaved)))
			} else {
				// No place was chosen.
				None
			};
			done.set(result);
			busy.set(false);
		});
	};
	rsx! {
		section { class: "card setting-text",
			p { "Save app logs to a file for debugging and support." }
			p { "They show amounts, addresses and when things happened, but never your recovery phrase. Share them only with someone you trust." }
			match done.read().clone() {
				Some(Ok(path)) => rsx! {
					div { class: "notice",
						span { class: "break", "Saved to {path.display()}" }
						button { class: "btn sm", onclick: move |_| show_in_folder(&path), "Show in folder" }
					}
				},
				Some(Err(error)) => rsx! { div { class: "field-preview error", role: "alert", "{error}" } },
				None => rsx! {},
			}
			button { class: "btn primary", disabled: busy(), onclick: save,
				if busy() {
					Spinner {}
				}
				"Download logs"
			}
		}
	}
}
