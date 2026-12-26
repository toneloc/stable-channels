//! The two sides of the app and what is set up on this computer.

use crate::state::{Connection, ConnectionStatus, Prefs};

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, serde::Serialize, serde::Deserialize)]
pub enum Side {
	#[default]
	Wallet,
	Lsp,
}

/// What is set up on this computer.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Parts {
	pub wallet: bool,
	pub lsp: bool,
}

impl Parts {
	/// `lsp_found`: there is a remembered login or an LSP's config file. Someone who chose the LSP side runs an LSP too.
	pub fn on_this_computer(prefs: &Prefs, lsp_found: bool) -> Self {
		#[cfg(target_arch = "wasm32")]
		let wallet = false;
		#[cfg(not(target_arch = "wasm32"))]
		let wallet = crate::files::wallet_dir()
			.is_some_and(|dir| wallet_engine::seed::SeedVault::new(dir, crate::files::key_store()).exists());
		Self { wallet, lsp: cfg!(target_arch = "wasm32") || lsp_found || prefs.side == Side::Lsp }
	}

	/// The side that is on screen: without an LSP there is only the wallet.
	pub fn shown(self, wanted: Side) -> Side {
		if self.lsp { wanted } else { Side::Wallet }
	}

	/// A wallet user never sees the switch. An operator who is adding a wallet needs it to get back.
	pub fn has_switch(self, shown: Side) -> bool {
		self.lsp && (self.wallet || shown == Side::Wallet)
	}

	/// The side the app opens with. An operator without a wallet starts at the LSP.
	pub fn first(self, wanted: Side) -> Side {
		if self.lsp && !self.wallet { Side::Lsp } else { self.shown(wanted) }
	}

	/// The window's size and its smallest size.
	pub fn window_size(self) -> ((f64, f64), (f64, f64)) {
		if self.lsp { ((1200.0, 800.0), (1000.0, 640.0)) } else { ((500.0, 820.0), (460.0, 600.0)) }
	}
}

/// The state of one side in a word, with the colour of its dot.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Dot {
	pub tone: &'static str,
	pub label: &'static str,
}

pub fn lsp_dot(conn: &Connection, logging_in: bool) -> Dot {
	let (tone, label) = match &conn.status {
		ConnectionStatus::Connected => ("success", "Connected"),
		ConnectionStatus::Error(_) if conn.refused => ("danger", "Sign in again"),
		ConnectionStatus::Error(_) if conn.is_kept() => ("warning", "Reconnecting"),
		_ if logging_in => ("warning", "Connecting"),
		ConnectionStatus::Error(_) => ("danger", "Not connected"),
		ConnectionStatus::Disconnected => ("", "Not connected"),
	};
	Dot { tone, label }
}

#[cfg(test)]
mod tests {
	use super::*;

	const WALLET: Parts = Parts { wallet: true, lsp: false };
	const LSP: Parts = Parts { wallet: false, lsp: true };
	const BOTH: Parts = Parts { wallet: true, lsp: true };
	const NOTHING: Parts = Parts { wallet: false, lsp: false };

	#[test]
	fn the_lsp_side_exists_only_with_an_lsp() {
		for parts in [NOTHING, WALLET] {
			assert_eq!([Side::Wallet, Side::Lsp].map(|side| parts.shown(side)), [Side::Wallet; 2]);
		}
		for parts in [LSP, BOTH] {
			assert_eq!([Side::Wallet, Side::Lsp].map(|side| parts.shown(side)), [Side::Wallet, Side::Lsp]);
		}
	}

	#[test]
	fn the_switch_shows_only_when_there_are_two_sides() {
		let table = [
			(NOTHING, Side::Wallet, false),
			(WALLET, Side::Wallet, false),
			(LSP, Side::Lsp, false),
			(LSP, Side::Wallet, true),
			(BOTH, Side::Wallet, true),
			(BOTH, Side::Lsp, true),
		];
		for (parts, side, visible) in table {
			assert_eq!(parts.has_switch(side), visible, "{parts:?} {side:?}");
		}
	}

	#[test]
	fn the_app_opens_where_there_is_something() {
		let table = [(NOTHING, Side::Wallet, Side::Wallet), (WALLET, Side::Lsp, Side::Wallet), (LSP, Side::Wallet, Side::Lsp)];
		for (parts, wanted, side) in table {
			assert_eq!(parts.first(wanted), side, "{parts:?}");
		}
		assert_eq!([Side::Wallet, Side::Lsp].map(|side| BOTH.first(side)), [Side::Wallet, Side::Lsp]);
	}

	#[test]
	fn the_window_grows_only_for_an_lsp() {
		let small = ((500.0, 820.0), (460.0, 600.0));
		let large = ((1200.0, 800.0), (1000.0, 640.0));
		assert_eq!([NOTHING, WALLET, LSP, BOTH].map(Parts::window_size), [small, small, large, large]);
	}

	#[test]
	fn the_dot_tells_the_lsps_state() {
		let conn = |status: ConnectionStatus, kept: bool, refused: bool| {
			let mut conn = Connection { status, refused, ..Connection::new() };
			if kept {
				conn.mark_kept();
			}
			conn
		};
		let error = || ConnectionStatus::Error("connection refused".into());
		let table = [
			(conn(ConnectionStatus::Connected, true, false), false, ("success", "Connected")),
			(conn(ConnectionStatus::Disconnected, true, false), true, ("warning", "Connecting")),
			(conn(ConnectionStatus::Disconnected, true, false), false, ("", "Not connected")),
			(conn(error(), true, false), false, ("warning", "Reconnecting")),
			(conn(error(), true, false), true, ("warning", "Reconnecting")),
			(conn(error(), true, true), false, ("danger", "Sign in again")),
			(conn(error(), false, false), false, ("danger", "Not connected")),
		];
		for (conn, logging_in, (tone, label)) in table {
			assert_eq!(lsp_dot(&conn, logging_in), Dot { tone, label });
		}
	}
}
