//! The LSP login that the desktop app remembers.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use bitcoin_hashes::{sha256, Hash};
use serde::{Deserialize, Serialize};
use wallet_engine::seed::KeyStore;

const FILE: &str = "lsp-profile.json";
/// Name of the token in the system keychain.
const TOKEN: &str = "lsp-token";

#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum LspProfile {
	/// The LSP runs on this computer: its own files hold the token and the certificate, and they may change.
	Local { config_path: PathBuf },
	/// The token is in the system keychain, never in this file.
	Remote { address: String, network: String, certificate: String },
}

/// What the keychain holds. The token names its LSP, because the profile is written separately.
#[derive(Serialize, Deserialize)]
struct SavedToken {
	lsp: String,
	token: String,
}

/// Names one LSP. Windows keeps too little in one entry for the certificate itself.
fn fingerprint(address: &str, certificate: &str) -> String {
	sha256::Hash::hash(format!("{address}\n{certificate}").as_bytes()).to_string()
}

pub fn load(dir: &Path) -> Option<LspProfile> {
	serde_json::from_str(&fs::read_to_string(dir.join(FILE)).ok()?).ok()
}

/// Saves the login of an LSP that just accepted it.
pub fn remember(dir: &Path, keys: &dyn KeyStore, profile: &LspProfile, token: &str) -> Result<(), String> {
	match profile {
		// A computer without a keychain has no earlier token in it.
		LspProfile::Local { .. } => drop(keys.remove(TOKEN)),
		LspProfile::Remote { address, certificate, .. } => {
			let saved = SavedToken { lsp: fingerprint(address, certificate), token: token.to_string() };
			keys.save(TOKEN, serde_json::json!(saved).to_string().as_bytes()).map_err(|e| e.to_string())?;
		},
	}
	let text = serde_json::json!(profile).to_string();
	crate::files::write_private(&dir.join(FILE), &text).map_err(|e| e.to_string())
}

/// The token for this LSP. One that was saved for another LSP is never handed out.
pub fn saved_token(keys: &dyn KeyStore, address: &str, certificate: &str) -> Result<Option<String>, String> {
	let entry = keys.load(TOKEN).map_err(|e| e.to_string())?;
	let saved = entry.and_then(|entry| serde_json::from_slice::<SavedToken>(&entry).ok());
	Ok(saved.filter(|saved| saved.lsp == fingerprint(address, certificate)).map(|saved| saved.token))
}

pub fn forget(dir: &Path, keys: &dyn KeyStore) -> Result<(), String> {
	let local = matches!(load(dir), Some(LspProfile::Local { .. }));
	match fs::remove_file(dir.join(FILE)) {
		Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.to_string()),
		_ => {},
	}
	let removed = keys.remove(TOKEN).map_err(|e| e.to_string());
	if local { Ok(()) } else { removed }
}

/// Seconds until the next try after this many logins that got no answer. The LSP allows ten a minute.
pub fn retry_wait(failures: u32) -> u64 {
	(10 << failures.saturating_sub(1).min(3)).min(60)
}

#[cfg(test)]
mod tests {
	use super::*;
	use wallet_engine::seed::{KeyStoreError, MemoryKeyStore};

	const ADDRESS: &str = "203.0.113.5:3002";

	fn remote() -> LspProfile {
		LspProfile::Remote { address: ADDRESS.into(), network: "bitcoin".into(), certificate: "CERT".into() }
	}

	#[test]
	fn a_token_goes_only_to_the_lsp_it_was_saved_for() {
		let dir = tempfile::tempdir().unwrap();
		let keys = MemoryKeyStore::default();
		remember(dir.path(), &keys, &remote(), "first").unwrap();
		assert_eq!(saved_token(&keys, ADDRESS, "OTHER"), Ok(None));
		// The next login reaches the keychain, but its file can't be written.
		fs::create_dir(dir.path().join("lsp-profile.new")).unwrap();
		let next = LspProfile::Remote { address: "203.0.113.9:3002".into(), network: "bitcoin".into(), certificate: "CERT".into() };
		assert!(remember(dir.path(), &keys, &next, "second").is_err());
		assert_eq!(load(dir.path()), Some(remote()), "the file still names the first LSP");
		assert_eq!(saved_token(&keys, ADDRESS, "CERT"), Ok(None), "it never gets the second one's token");
	}

	#[test]
	fn a_local_profile_keeps_only_the_path() {
		let dir = tempfile::tempdir().unwrap();
		let keys = MemoryKeyStore::default();
		remember(dir.path(), &keys, &remote(), "aa11").unwrap();
		let local = LspProfile::Local { config_path: "/lsp/sc-config.toml".into() };
		remember(dir.path(), &keys, &local, "0201secret").unwrap();
		assert_eq!(load(dir.path()), Some(local));
		assert!(!fs::read_to_string(dir.path().join(FILE)).unwrap().contains("secret"));
		assert_eq!(saved_token(&keys, ADDRESS, "CERT"), Ok(None), "the token of the login before is gone too");
	}

	#[test]
	fn a_remote_profile_never_holds_the_token() {
		let dir = tempfile::tempdir().unwrap();
		let keys = MemoryKeyStore::default();
		remember(dir.path(), &keys, &remote(), "0201secret").unwrap();
		assert_eq!(load(dir.path()), Some(remote()));
		assert!(!fs::read_to_string(dir.path().join(FILE)).unwrap().contains("secret"));
		assert_eq!(saved_token(&keys, ADDRESS, "CERT"), Ok(Some("0201secret".into())));
	}

	struct Locked;

	impl KeyStore for Locked {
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

	#[test]
	fn a_keychain_that_refuses_leaves_no_half_login() {
		let dir = tempfile::tempdir().unwrap();
		assert!(remember(dir.path(), &Locked, &remote(), "0201secret").is_err());
		assert_eq!(load(dir.path()), None);
	}

	#[test]
	fn an_lsp_on_this_computer_needs_no_keychain() {
		let dir = tempfile::tempdir().unwrap();
		let local = LspProfile::Local { config_path: "/lsp/sc-config.toml".into() };
		remember(dir.path(), &Locked, &local, "0201secret").unwrap();
		assert_eq!(load(dir.path()), Some(local));
		forget(dir.path(), &Locked).unwrap();
		assert_eq!(load(dir.path()), None);
		remember(dir.path(), &MemoryKeyStore::default(), &remote(), "0201secret").unwrap();
		assert!(forget(dir.path(), &Locked).is_err(), "a token may still be there");
	}

	#[test]
	fn forgetting_removes_the_login_and_the_token() {
		let dir = tempfile::tempdir().unwrap();
		let keys = MemoryKeyStore::default();
		forget(dir.path(), &keys).unwrap();
		remember(dir.path(), &keys, &remote(), "0201secret").unwrap();
		forget(dir.path(), &keys).unwrap();
		assert_eq!((load(dir.path()), saved_token(&keys, ADDRESS, "CERT")), (None, Ok(None)));
	}

	#[test]
	fn the_wait_between_logins_grows_to_a_minute() {
		assert_eq!([1, 2, 3, 4, 40].map(retry_wait), [10, 20, 40, 60, 60]);
	}
}
