//! What goes on while the window is closed.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;

use super::WalletCtx;
use crate::login::{here, LoginError};
use crate::notify::{self, Permission};
use crate::platform::aside;
use crate::state::AppCtx;

/// Whether the computer opens the app at login.
#[derive(Clone, PartialEq, Debug, Default)]
pub enum AtLogin {
	/// Not looked at yet.
	#[default]
	Unknown,
	Set(bool),
	/// The app is in a place that can't be opened at login.
	NotHere(LoginError),
}

impl AtLogin {
	fn read() -> Self {
		match here() {
			Ok(entry) => Self::Set(entry.is_on()),
			Err(why) => Self::NotHere(why),
		}
	}
}

/// Reads what the computer has now, because the system's own settings change it too.
pub fn look(wallet: WalletCtx) {
	notify::look();
	let mut at_login = wallet.at_login;
	spawn_forever(async move {
		if let Some(found) = aside(AtLogin::read).await {
			at_login.set(found);
		}
	});
}

pub fn open_at_login(ctx: AppCtx, wallet: WalletCtx, on: bool) {
	let (mut ctx, mut at_login) = (ctx, wallet.at_login);
	// The box shows the click already, so a refusal must be a change back.
	at_login.set(AtLogin::Set(on));
	spawn_forever(async move {
		let done = aside(move || (here().and_then(|entry| entry.set(on)), AtLogin::read())).await;
		let Some((changed, found)) = done else { return };
		if let Err(why) = changed {
			ctx.tell(crate::shell::Side::Wallet, why.to_string(), true);
		}
		at_login.set(found);
	});
}

pub fn tell_me(ctx: AppCtx, on: bool) {
	let mut prefs = ctx.prefs;
	prefs.write().notify = on;
	if on {
		notify::ask();
	}
}

/// What stands below the switch for notifications, and whether the system's settings help.
pub fn notify_note(wanted: bool, permission: Permission) -> (&'static str, bool) {
	match permission {
		_ if !wanted => ("Payments and trouble are only shown in the app.", false),
		Permission::Denied => ("Notifications are switched off for Stable Channels in your system settings.", true),
		Permission::Never => ("Notifications work only in the installed app.", false),
		Permission::Unknown | Permission::Allowed => ("Tells you about payments and trouble while the wallet is not on screen.", false),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn the_note_says_what_really_happens() {
		assert!(notify_note(true, Permission::Allowed).0.contains("while the wallet is not on screen"));
		assert_eq!(notify_note(true, Permission::Denied), ("Notifications are switched off for Stable Channels in your system settings.", true));
		assert!(!notify_note(false, Permission::Denied).1, "nobody wants them");
	}

	#[test]
	fn a_trial_copy_is_never_opened_at_login() {
		assert!(matches!(AtLogin::read(), AtLogin::NotHere(_)));
	}
}
