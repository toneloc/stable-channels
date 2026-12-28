//! API keys in the operating system's keychain: macOS Keychain, Windows Credential Manager, or the Secret Service on Linux.
// Every call can block (on Linux it may wait for an unlock prompt), so callers run them in spawn_blocking.

use crate::assistant::KeyStore;

const SERVICE: &str = "lsp-server-gui";

/// The operating system's keychain; each endpoint's key is one entry, named by the endpoint's id.
pub struct OsKeychain;

fn entry(id: &str) -> Result<keyring::Entry, ()> {
	keyring::Entry::new(SERVICE, id).map_err(|_| ())
}

// The keychain's error text is never kept: it could name the entry or echo what was asked.
impl KeyStore for OsKeychain {
	fn get(&self, id: &str) -> Result<Option<String>, ()> {
		match entry(id)?.get_password() {
			Ok(key) => Ok(Some(key)),
			Err(keyring::Error::NoEntry) => Ok(None),
			Err(_) => Err(()),
		}
	}

	fn set(&self, id: &str, key: &str) -> Result<(), ()> {
		entry(id)?.set_password(key).map_err(|_| ())
	}

	fn delete(&self, id: &str) -> Result<(), ()> {
		match entry(id)?.delete_credential() {
			Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
			Err(_) => Err(()),
		}
	}
}

/// Whether this computer has a keychain to use; the first call connects to it.
pub fn available() -> bool {
	keyring::Entry::store_status().is_ok()
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::assistant::KeyStore;

	#[test]
	fn os_keychain_is_a_key_store() {
		let store: &dyn KeyStore = &OsKeychain;
		let _ = store;
	}

	#[tokio::test]
	#[ignore = "uses this computer's keychain, which may ask to be unlocked"]
	async fn the_os_keychain_keeps_a_key() {
		let mut buf = [0u8; 8];
		getrandom::getrandom(&mut buf).unwrap();
		let id = format!("test-{}", buf.iter().map(|b| format!("{b:02x}")).collect::<String>());
		// As the page calls it: off the async threads, inside the app's runtime.
		tokio::task::spawn_blocking(move || {
			assert!(available(), "a keychain is running");
			assert_eq!(OsKeychain.set(&id, "k1"), Ok(()));
			assert_eq!(OsKeychain.get(&id), Ok(Some("k1".to_string())));
			assert_eq!(OsKeychain.delete(&id), Ok(()));
			assert_eq!(OsKeychain.get(&id), Ok(None));
			assert_eq!(OsKeychain.delete(&id), Ok(()), "a missing key is already deleted");
		})
		.await
		.unwrap();
	}
}
