//! Who may take a forgotten app password away where there is no wallet: whoever has a token of the LSP this app signs in to.

use std::path::PathBuf;

use sc_rest_client::client::LspRestClient;
use sc_rest_client::error::LspRestError;
use sc_rest_client::sc_protos::access::allows;
use wallet_engine::seed::KeyStore;

use crate::actions::{certificate, explain, Failure};
use crate::config::GuiConfig;
use crate::profile::LspProfile;
use crate::state::Connection;
use crate::ui::start_with;

/// What the app would sign in with after its next start.
#[derive(Clone, PartialEq, Debug)]
pub struct KeptLogin {
	address: String,
	certificate: String,
	token: String,
}

/// Reads it again from where it is kept: the fields on the page may hold something else by now. Blocks.
pub fn kept_login() -> Result<Option<KeptLogin>, String> {
	let remembered = crate::files::app_dir().and_then(|dir| crate::profile::load(&dir));
	login_to_prove(crate::config::find_and_load_config(), remembered, &*crate::files::key_store())
}

fn login_to_prove(
	found: Option<(PathBuf, GuiConfig)>, remembered: Option<LspProfile>, keys: &dyn KeyStore,
) -> Result<Option<KeptLogin>, String> {
	// The remembered one first: anybody can start the app beside a config of their own.
	for (found, remembered) in [(None, remembered), (found, None)] {
		let (conn, _, any) = start_with(found, remembered);
		if any {
			if let Some(login) = login_of(&conn, keys)? {
				return Ok(Some(login));
			}
		}
	}
	Ok(None)
}

/// None when no token is left that anybody could sign in with.
fn login_of(conn: &Connection, keys: &dyn KeyStore) -> Result<Option<KeptLogin>, String> {
	let (address, certificate) = (conn.server_url.trim().to_string(), certificate(conn).unwrap_or_default());
	let token = if !conn.token.is_empty() {
		Some(conn.token.clone())
	} else if conn.config_file_path.is_some() {
		None
	} else {
		crate::profile::saved_token(keys, &address, &certificate).map_err(|e| format!("Your system keychain can't be opened: {e}"))?
	};
	Ok(token.map(|token| KeptLogin { address, certificate, token }))
}

/// Ok when `token` is the one this app signs in with, or when the LSP itself says that it is an admin's.
pub async fn prove(login: KeptLogin, token: String) -> Result<(), String> {
	if token == login.token {
		return Ok(());
	}
	let client = LspRestClient::new(login.address, token, login.certificate.as_bytes())?;
	let answer = client.login().await.map(|_| client.permissions());
	if answer.is_ok() {
		let _ = client.logout().await;
	}
	judge(answer)
}

fn judge(answer: Result<Vec<String>, LspRestError>) -> Result<(), String> {
	match answer.map_err(|e| explain(&e, true)) {
		Ok(permissions) if allows(&permissions, "admin") => Ok(()),
		Ok(_) => Err("This token has no admin rights.".to_string()),
		Err(Failure::SignedOut(why)) => Err(format!("Your LSP does not accept this token ({why}).")),
		Err(Failure::Show(why)) => Err(format!("Your LSP could not check this token ({why}).")),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::profile::remember;
	use sc_rest_client::error::LspRestErrorCode::{AuthError, InternalServerError};
	use wallet_engine::seed::{KeyStoreError, MemoryKeyStore};

	fn remote() -> Connection {
		Connection { server_url: "203.0.113.5:3002".into(), cert_pem: "CERT".into(), ..Connection::new() }
	}

	#[test]
	fn the_login_is_read_from_where_it_is_kept() {
		let dir = tempfile::tempdir().unwrap();
		let keys = MemoryKeyStore::default();
		assert_eq!(login_of(&remote(), &keys), Ok(None), "nothing is left to protect");
		let profile = LspProfile::Remote { address: "203.0.113.5:3002".into(), network: "bitcoin".into(), certificate: "CERT".into() };
		remember(dir.path(), &keys, &profile, "0201").unwrap();
		let kept = KeptLogin { address: "203.0.113.5:3002".into(), certificate: "CERT".into(), token: "0201".into() };
		assert_eq!(login_of(&remote(), &keys), Ok(Some(kept)));
		// An LSP on this computer keeps the token in its own file.
		let local = |token: &str| Connection { token: token.into(), config_file_path: Some("sc-config.toml".into()), ..Connection::new() };
		assert_eq!(login_of(&local("0302"), &keys).unwrap().unwrap().token, "0302");
		assert_eq!(login_of(&local(""), &keys), Ok(None));
	}

	#[test]
	fn a_config_somebody_brings_along_does_not_replace_the_remembered_login() {
		let dir = tempfile::tempdir().unwrap();
		let keys = MemoryKeyStore::default();
		let profile = LspProfile::Remote { address: "203.0.113.5:3002".into(), network: "bitcoin".into(), certificate: "CERT".into() };
		remember(dir.path(), &keys, &profile, "0201").unwrap();
		let config = || {
			let storage = dir.path().join("data/signet");
			std::fs::create_dir_all(&storage).unwrap();
			std::fs::write(storage.join("gui.macaroon"), "0999").unwrap();
			let path = dir.path().join("own.toml");
			std::fs::write(&path, "[node]\nnetwork = \"signet\"\nrest_service_address = \"127.0.0.1:3111\"\n[storage.disk]\ndir_path = \"data\"\n").unwrap();
			Some((path.clone(), crate::config::load_config(&path).unwrap()))
		};
		let token = |found, remembered| login_to_prove(found, remembered, &keys).unwrap().map(|login| login.token);
		assert_eq!(token(config(), Some(profile.clone())).as_deref(), Some("0201"));
		assert_eq!(token(None, Some(profile)).as_deref(), Some("0201"));
		assert_eq!(token(config(), None).as_deref(), Some("0999"));
		// A remembered login without its token opens nothing, and the config's is next.
		let gone = LspProfile::Remote { address: "203.0.113.9:3002".into(), network: "bitcoin".into(), certificate: "CERT".into() };
		assert_eq!(token(config(), Some(gone.clone())).as_deref(), Some("0999"));
		assert_eq!(token(None, Some(gone)), None);
		assert_eq!(token(None, None), None);
	}

	#[test]
	fn a_keychain_that_does_not_answer_proves_nothing() {
		struct Shut;
		impl KeyStore for Shut {
			fn load(&self, _: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
				Err(KeyStoreError("locked".into()))
			}
			fn save(&self, _: &str, _: &[u8]) -> Result<(), KeyStoreError> {
				Err(KeyStoreError("locked".into()))
			}
			fn remove(&self, _: &str) -> Result<(), KeyStoreError> {
				Err(KeyStoreError("locked".into()))
			}
		}
		assert!(login_of(&remote(), &Shut).unwrap_err().contains("keychain can't be opened"));
	}

	#[test]
	fn only_the_apps_own_token_or_an_admins_counts() {
		let refused = LspRestError::new(AuthError, "token revoked or expired");
		let down = LspRestError::new(InternalServerError, "Can't reach LDK Server");
		assert_eq!(judge(Ok(vec!["admin".into()])), Ok(()));
		for (answer, why) in [(Ok(vec!["channels:read".into()]), "no admin rights"), (Err(refused), "does not accept"), (Err(down), "could not check")] {
			assert!(judge(answer).unwrap_err().contains(why), "{why}");
		}
		let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
		let login = |token: &str| KeptLogin { address: "127.0.0.1:9".into(), certificate: crate::actions::tests::TEST_CERT.into(), token: token.into() };
		assert_eq!(runtime.block_on(prove(login("0201"), "0201".into())), Ok(()), "without asking the LSP");
		assert!(runtime.block_on(prove(login("0201"), "0302".into())).unwrap_err().contains("could not check"));
	}
}
