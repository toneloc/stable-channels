//! Which provider the wallet uses, and changing it.

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use wallet_engine::config::{LspPeer, LspRefusal, DEFAULT_NETWORK};
use wallet_engine::engine::{OpenMode, WalletHandle};
use wallet_engine::snapshot::WalletSnapshot;

use super::WalletCtx;
use crate::lock::Guard;
use crate::state::AppCtx;

/// The provider of the wallet that is open.
#[derive(Clone, PartialEq, Debug)]
pub struct Provider {
	pub node_id: String,
	pub address: String,
	/// Another one than Stable Channels.
	pub is_own: bool,
}

impl Provider {
	pub fn of(wallet: &WalletHandle) -> Self {
		let lsp = wallet.lsp();
		Self { node_id: lsp.node_id.to_string(), address: lsp.address.to_string(), is_own: wallet.own_lsp() }
	}
}

#[derive(Clone, PartialEq, Debug, Default)]
pub struct LspForm {
	/// The dialog with the two fields is open.
	pub open: bool,
	pub node_id: String,
	pub address: String,
	pub busy: bool,
	pub error: Option<String>,
	/// The wallet opened again with the new one.
	pub changed: bool,
}

impl LspForm {
	/// The provider in the fields, or nothing and the reason below them.
	pub fn read(&mut self) -> Option<LspPeer> {
		if self.busy {
			return None;
		}
		match LspPeer::parse(&self.node_id, &self.address) {
			Ok(peer) => {
				self.error = None;
				Some(peer)
			},
			Err(why) => {
				self.error = Some(why.to_string());
				None
			},
		}
	}

	/// False while the request is on its way.
	pub fn start(&mut self) -> bool {
		if self.busy {
			return false;
		}
		(self.busy, self.error, self.changed) = (true, None, false);
		true
	}

	/// The fields keep what was typed.
	pub fn refused(&mut self, why: LspRefusal) {
		(self.busy, self.error) = (false, Some(why.to_string()));
	}
}

/// Why the provider can't be changed now. The wallet checks it again.
pub fn blocked(wallet: &WalletSnapshot) -> Option<&'static str> {
	if wallet.channel.is_some() {
		Some("Your LSP cannot be changed while your account is open. Close your account before switching.")
	} else if wallet.opening.is_some() {
		Some("An account is being opened with your current LSP.")
	} else {
		None
	}
}

/// The LSP on the other side of the app as `key@host:port`, when a wallet can use it.
pub fn managed(ctx: AppCtx) -> Option<String> {
	if crate::config::network_to_dir_name(&ctx.conn.read().network) != DEFAULT_NETWORK {
		return None;
	}
	let data = ctx.data.read();
	let uris = &data.node_info.as_ref()?.node_uris;
	uris.iter().find(|uri| LspPeer::parse(uri, "").is_ok()).cloned()
}

/// The provider in the fields becomes the wallet's.
pub fn switch(ctx: AppCtx, wallet: WalletCtx) {
	let mut form = wallet.lsp;
	let Some(peer) = form.write().read() else { return };
	wallet.lock.guard(Guard::Secret, move || change(ctx, wallet, Some(peer)));
}

pub fn back_to_standard(ctx: AppCtx, wallet: WalletCtx) {
	wallet.lock.guard(Guard::Secret, move || change(ctx, wallet, None));
}

fn change(ctx: AppCtx, wallet: WalletCtx, peer: Option<LspPeer>) {
	let mut form = wallet.lsp;
	if !form.write().start() {
		return;
	}
	let handle = wallet.handle();
	spawn_forever(async move {
		let changed = match handle {
			Some(handle) => handle.change_lsp(peer).await,
			None => Err(LspRefusal::NotRunning),
		};
		match changed {
			Ok(()) => {
				// The wallet has ended itself. Only a new start uses the new provider.
				super::open(ctx, wallet, OpenMode::Existing);
				form.set(LspForm { changed: true, ..LspForm::default() });
			},
			Err(why) => form.write().refused(why),
		}
	});
}

#[cfg(test)]
mod tests {
	use super::super::fixtures::{account, app, empty};
	use super::*;
	use wallet_engine::wallet::Opening;

	const KEY: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

	#[test]
	fn the_fields_are_read_before_anything_starts() {
		let mut form = LspForm { node_id: "02ab".into(), address: "lsp.example.com:9735".into(), ..Default::default() };
		assert_eq!(form.read(), None);
		assert_eq!(form.error.as_deref(), Some("This is not a valid node ID."));
		form.node_id = KEY.into();
		assert_eq!(form.read().unwrap().to_string(), format!("{KEY}@lsp.example.com:9735"));
		assert_eq!(form.error, None);
		let both = LspForm { node_id: format!("{KEY}@lsp.example.com:9735"), ..Default::default() }.read();
		assert_eq!(both, form.read());
	}

	#[test]
	fn a_refusal_keeps_what_was_typed() {
		let mut form = LspForm { open: true, node_id: KEY.into(), address: "lsp.example.com:9735".into(), ..Default::default() };
		assert!(form.start());
		assert!(!form.start() && form.read().is_none(), "one request for two clicks");
		form.refused(LspRefusal::NoAnswer);
		assert_eq!((form.open, form.busy, form.node_id.as_str()), (true, false, KEY));
		assert_eq!(form.error.as_deref(), Some("This LSP does not answer. Nothing was changed."));
		assert!(form.start() && form.error.is_none());
	}

	#[test]
	fn an_account_keeps_its_provider() {
		assert!(blocked(&account()).unwrap().contains("Close your account"));
		let opening = Opening { sats: 1, txid: None, confirmations: 0, confirmations_needed: None, can_cancel: false, can_close: false };
		assert!(blocked(&WalletSnapshot { opening: Some(opening), ..empty() }).is_some());
		assert_eq!(blocked(&empty()), None);
	}

	#[test]
	fn the_managed_lsp_is_offered_only_when_a_wallet_can_use_it() {
		#[component]
		fn Probe() -> Element {
			let mut ctx = use_context_provider(app);
			use_hook(move || {
				let with = |ctx: &mut AppCtx, network: &str, uris: &[String]| {
					ctx.conn.write().network = network.into();
					ctx.data.write().node_info =
						Some(sc_rest_client::ldk_server_grpc::api::GetNodeInfoResponse { node_uris: uris.to_vec(), ..Default::default() });
					managed(*ctx)
				};
				assert_eq!(managed(ctx), None, "not connected");
				let good = format!("{KEY}@lsp.example.com:9735");
				assert_eq!(with(&mut ctx, "bitcoin", &["nonsense".into(), good.clone()]), Some(good.clone()));
				assert_eq!(with(&mut ctx, "signet", &[good]), None);
				assert_eq!(with(&mut ctx, "bitcoin", &[]), None);
			});
			rsx! {}
		}
		VirtualDom::new(Probe).rebuild_in_place();
	}
}
