//! Where the desktop app keeps its own files.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use wallet_engine::seed::{KeyStore, KeyStoreError, SystemKeyStore};

/// Folder of the app's settings, the LSP login and the lock.
pub fn app_dir() -> Option<PathBuf> {
	match trial_home() {
		Some(home) => Some(home.join("app")),
		None => Some(dirs::config_dir()?.join("StableChannels")),
	}
}

/// Folder of the wallet.
pub fn wallet_dir() -> Option<PathBuf> {
	match trial_home() {
		Some(home) => Some(home.join("wallet")),
		None => wallet_engine::config::default_data_dir(),
	}
}

/// Whether the old desktop wallet is still on this computer. A trial run does not look for it.
pub fn has_old_wallet() -> bool {
	trial_home().is_none() && wallet_engine::config::has_old_wallet()
}

/// Where secrets are kept: the system keychain, or a plain file in a developer's trial run.
pub fn key_store() -> Arc<dyn KeyStore> {
	match trial_home() {
		Some(home) => Arc::new(FileKeyStore(home.join("keys.json"))),
		None => Arc::new(SystemKeyStore),
	}
}

/// Stands in for the keychain in a trial run.
struct FileKeyStore(PathBuf);

impl FileKeyStore {
	fn read(&self) -> Result<BTreeMap<String, Vec<u8>>, KeyStoreError> {
		match fs::read_to_string(&self.0) {
			Ok(text) => serde_json::from_str(&text).map_err(|e| KeyStoreError(e.to_string())),
			Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
			Err(e) => Err(KeyStoreError(e.to_string())),
		}
	}

	fn change(&self, change: impl FnOnce(&mut BTreeMap<String, Vec<u8>>)) -> Result<(), KeyStoreError> {
		let mut keys = self.read()?;
		change(&mut keys);
		let text = serde_json::json!(keys).to_string();
		write_private(&self.0, &text).map_err(|e| KeyStoreError(e.to_string()))
	}
}

impl KeyStore for FileKeyStore {
	fn load(&self, account: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
		Ok(self.read()?.remove(account))
	}

	fn save(&self, account: &str, key: &[u8]) -> Result<(), KeyStoreError> {
		self.change(|keys| drop(keys.insert(account.to_string(), key.to_vec())))
	}

	fn remove(&self, account: &str) -> Result<(), KeyStoreError> {
		self.change(|keys| drop(keys.remove(account)))
	}
}

/// A developer's trial run keeps everything in one folder and never touches the keychain. Debug builds only.
fn trial_home() -> Option<PathBuf> {
	// Tests never see the files of the person who runs them.
	if cfg!(test) {
		Some(std::env::temp_dir().join(format!("stable-channels-test-{}", std::process::id())))
	} else if cfg!(debug_assertions) {
		std::env::var_os("STABLE_CHANNELS_HOME").map(PathBuf::from)
	} else {
		None
	}
}

/// Replaces a file as a whole; only the owner may read it.
pub fn write_private(path: &Path, text: &str) -> io::Result<()> {
	if let Some(folder) = path.parent() {
		fs::create_dir_all(folder)?;
	}
	let new = path.with_extension("new");
	// A leftover of a crash would keep its own permissions.
	let _ = fs::remove_file(&new);
	let mut options = OpenOptions::new();
	options.write(true).create_new(true);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	let mut file = options.open(&new)?;
	file.write_all(text.as_bytes())?;
	file.sync_all()?;
	drop(file);
	fs::rename(&new, path)
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_private_file_is_replaced_whole() {
		let dir = tempfile::tempdir().unwrap();
		let path = dir.path().join("new folder").join("login.json");
		write_private(&path, "a long first text").unwrap();
		write_private(&path, "second").unwrap();
		assert_eq!(fs::read_to_string(&path).unwrap(), "second");
		assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1, "no temporary file stays");
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
		}
	}

	#[test]
	fn the_trial_key_file_works_like_a_keychain() {
		let dir = tempfile::tempdir().unwrap();
		let keys = FileKeyStore(dir.path().join("keys"));
		assert!(keys.load("a").unwrap().is_none());
		keys.save("a", b"one").unwrap();
		keys.save("b", b"two").unwrap();
		assert_eq!(keys.load("a").unwrap().unwrap(), b"one");
		keys.remove("a").unwrap();
		keys.remove("a").unwrap();
		assert!(keys.load("a").unwrap().is_none());
		assert_eq!(keys.load("b").unwrap().unwrap(), b"two");
	}
}
