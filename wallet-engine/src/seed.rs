//! The wallet words, encrypted on disk with a key that only the system keychain holds.

use ldk_node::bip39::{Language, Mnemonic};
use ring::aead::{Aad, LessSafeKey, Nonce, UnboundKey, CHACHA20_POLY1305};
use ring::digest::{digest, SHA256};
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const SERVICE: &str = "com.stablechannels.wallet";
const SEED_FILE: &str = "seed.json";
const FILE_VERSION: u32 = 1;

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct KeyStoreError(pub String);

/// Where the key that opens the seed file is kept.
pub trait KeyStore: Send + Sync {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, KeyStoreError>;
    fn save(&self, account: &str, key: &[u8]) -> Result<(), KeyStoreError>;
    /// Fine when there is nothing to remove.
    fn remove(&self, account: &str) -> Result<(), KeyStoreError>;
}

/// Keychain on macOS, Credential Manager on Windows, Secret Service on Linux.
pub struct SystemKeyStore;

impl KeyStore for SystemKeyStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
        match keyring::Entry::new(SERVICE, account).and_then(|entry| entry.get_secret()) {
            Ok(key) => Ok(Some(key)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(KeyStoreError(error.to_string())),
        }
    }

    fn save(&self, account: &str, key: &[u8]) -> Result<(), KeyStoreError> {
        keyring::Entry::new(SERVICE, account)
            .and_then(|entry| entry.set_secret(key))
            .map_err(|error| KeyStoreError(error.to_string()))
    }

    fn remove(&self, account: &str) -> Result<(), KeyStoreError> {
        match keyring::Entry::new(SERVICE, account).and_then(|entry| entry.delete_credential()) {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(KeyStoreError(error.to_string())),
        }
    }
}

/// Keeps keys only while the program runs, for tests.
#[derive(Default)]
pub struct MemoryKeyStore {
    keys: Mutex<HashMap<String, Vec<u8>>>,
}

impl KeyStore for MemoryKeyStore {
    fn load(&self, account: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
        Ok(self.keys.lock().unwrap().get(account).cloned())
    }

    fn save(&self, account: &str, key: &[u8]) -> Result<(), KeyStoreError> {
        self.keys
            .lock()
            .unwrap()
            .insert(account.to_string(), key.to_vec());
        Ok(())
    }

    fn remove(&self, account: &str) -> Result<(), KeyStoreError> {
        self.keys.lock().unwrap().remove(account);
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SeedError {
    #[error("There is no wallet on this computer yet.")]
    NoWallet,
    #[error("There is already a wallet on this computer.")]
    AlreadyExists,
    #[error("This recovery phrase is not valid. Check the words and their order.")]
    BadWords,
    #[error("The key for this wallet is missing from your system keychain. Restore the wallet with your recovery phrase.")]
    KeyMissing,
    #[error("Your system keychain can't be opened: {0}")]
    KeyStoreUnavailable(String),
    #[error("The wallet's seed file is damaged. Restore the wallet with your recovery phrase.")]
    Damaged,
    #[error("The wallet's seed file can't be read or written: {0}")]
    Io(#[from] io::Error),
}

#[derive(Serialize, Deserialize)]
struct SeedFile {
    version: u32,
    /// Also the keychain account that holds the key.
    key_id: String,
    nonce: String,
    sealed: String,
    /// A salted hash of the words, so they are recognised even when the key is gone.
    check: String,
}

pub struct SeedVault {
    data_dir: PathBuf,
    keys: Arc<dyn KeyStore>,
}

impl SeedVault {
    pub fn new(data_dir: PathBuf, keys: Arc<dyn KeyStore>) -> Self {
        Self { data_dir, keys }
    }

    /// True for any trace of a wallet, even an unreadable one, so nothing ever makes a new seed over it.
    pub fn exists(&self) -> bool {
        // An unreadable folder counts as a wallet: only a clear "not found" is empty.
        let present = |path: PathBuf| path.try_exists().unwrap_or(true);
        present(self.path()) || present(self.data_dir.join("node"))
    }

    pub fn create(&self) -> Result<Mnemonic, SeedError> {
        let mut entropy = [0u8; 16];
        fill_random(&mut entropy)?;
        let words = Mnemonic::from_entropy(&entropy).map_err(|_| SeedError::BadWords)?;
        self.store(&words)?;
        Ok(words)
    }

    pub fn import(&self, words: &str) -> Result<Mnemonic, SeedError> {
        let words = parse_words(words)?;
        self.store(&words)?;
        Ok(words)
    }

    /// Never writes: a seed that cannot be opened stays exactly as it is.
    pub fn load(&self) -> Result<Mnemonic, SeedError> {
        let bytes = match fs::read(self.path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(if self.exists() {
                    SeedError::Damaged
                } else {
                    SeedError::NoWallet
                });
            }
            Err(error) => return Err(error.into()),
        };
        let file: SeedFile = serde_json::from_slice(&bytes).map_err(|_| SeedError::Damaged)?;
        if file.version != FILE_VERSION {
            return Err(SeedError::Damaged);
        }
        let key = self
            .keys
            .load(&file.key_id)
            .map_err(unavailable)?
            .ok_or(SeedError::KeyMissing)?;
        open_words(&file, &key).ok_or(SeedError::Damaged)
    }

    fn path(&self) -> PathBuf {
        self.data_dir.join(SEED_FILE)
    }

    /// Whether the wallet that is here belongs to these words. Needs no key.
    pub fn holds(&self, words: &Mnemonic) -> bool {
        folder_holds(&self.data_dir, words)
    }

    /// Encrypts the words of this same wallet with a new key.
    pub fn seal_again(&self, words: &Mnemonic) -> Result<(), SeedError> {
        if !self.holds(words) {
            return Err(SeedError::AlreadyExists);
        }
        self.seal(words)
    }

    fn store(&self, words: &Mnemonic) -> Result<(), SeedError> {
        if self.exists() {
            return Err(SeedError::AlreadyExists);
        }
        self.seal(words)
    }

    fn seal(&self, words: &Mnemonic) -> Result<(), SeedError> {
        let (mut id, mut key, mut nonce) = ([0u8; 16], [0u8; 32], [0u8; 12]);
        fill_random(&mut id)?;
        fill_random(&mut key)?;
        fill_random(&mut nonce)?;
        let key_id = hex::encode(id);
        self.keys.save(&key_id, &key).map_err(unavailable)?;
        // Read it back before the file exists: a file whose key is already gone could never be opened.
        if self.keys.load(&key_id).map_err(unavailable)?.as_deref() != Some(&key[..]) {
            return Err(SeedError::KeyStoreUnavailable(
                "it did not keep the wallet's key".to_string(),
            ));
        }
        let mut sealed = words.to_string().into_bytes();
        cipher(&key)
            .and_then(|cipher| {
                let nonce = Nonce::assume_unique_for_key(nonce);
                cipher
                    .seal_in_place_append_tag(nonce, Aad::from(key_id.as_bytes()), &mut sealed)
                    .ok()
            })
            .ok_or_else(|| io::Error::other("the seed could not be encrypted"))?;
        let file = SeedFile {
            version: FILE_VERSION,
            check: words_check(&key_id, words),
            key_id,
            nonce: hex::encode(nonce),
            sealed: hex::encode(sealed),
        };
        write_private(
            &self.path(),
            serde_json::to_string(&file)
                .map_err(io::Error::other)?
                .as_bytes(),
        )?;
        Ok(())
    }
}

/// Whether the wallet in this folder belongs to these words.
pub(crate) fn folder_holds(folder: &Path, words: &Mnemonic) -> bool {
    let file = fs::read(folder.join(SEED_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<SeedFile>(&bytes).ok());
    file.is_some_and(|file| file.check == words_check(&file.key_id, words))
}

/// Accepts what people paste: any spacing, any capitals.
pub fn parse_words(words: &str) -> Result<Mnemonic, SeedError> {
    let tidy = words
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    Mnemonic::parse(tidy).map_err(|_| SeedError::BadWords)
}

/// The words that recovery words are made of and that begin like this. None for nothing.
pub fn words_starting_with(start: &str) -> &'static [&'static str] {
    let all = Language::English.word_list();
    let first = all.partition_point(|word| *word < start);
    let count = all[first..]
        .iter()
        .take_while(|word| !start.is_empty() && word.starts_with(start))
        .count();
    &all[first..first + count]
}

pub fn is_word(word: &str) -> bool {
    words_starting_with(word).first() == Some(&word)
}

fn words_check(salt: &str, words: &Mnemonic) -> String {
    hex::encode(digest(&SHA256, format!("{salt}:{words}").as_bytes()).as_ref())
}

fn unavailable(error: KeyStoreError) -> SeedError {
    SeedError::KeyStoreUnavailable(error.0)
}

fn fill_random(bytes: &mut [u8]) -> io::Result<()> {
    SystemRandom::new()
        .fill(bytes)
        .map_err(|_| io::Error::other("no secure randomness available"))
}

fn cipher(key: &[u8]) -> Option<LessSafeKey> {
    UnboundKey::new(&CHACHA20_POLY1305, key)
        .ok()
        .map(LessSafeKey::new)
}

fn open_words(file: &SeedFile, key: &[u8]) -> Option<Mnemonic> {
    let nonce: [u8; 12] = hex::decode(&file.nonce).ok()?.try_into().ok()?;
    let mut sealed = hex::decode(&file.sealed).ok()?;
    let nonce = Nonce::assume_unique_for_key(nonce);
    let opened = cipher(key)?
        .open_in_place(nonce, Aad::from(file.key_id.as_bytes()), &mut sealed)
        .ok()?;
    Mnemonic::parse(std::str::from_utf8(opened).ok()?).ok()
}

/// The file appears whole or not at all, and only this user can read it.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let folder = path.parent().ok_or_else(|| io::Error::other("no folder"))?;
    fs::create_dir_all(folder)?;
    let temporary = path.with_extension("tmp");
    let mut options = File::options();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&temporary, path)?;
    // Without this a power cut could still lose the new name on some file systems.
    #[cfg(unix)]
    File::open(folder)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    const WORDS: &str =
        "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";

    fn vault() -> (tempfile::TempDir, Arc<MemoryKeyStore>, SeedVault) {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(MemoryKeyStore::default());
        let vault = SeedVault::new(dir.path().join("wallet"), keys.clone());
        (dir, keys, vault)
    }

    #[test]
    fn the_word_list_is_searched_by_its_beginning() {
        let all = Language::English.word_list();
        for start in ["a", "act", "ex", "m", "zoo", "zz", "", "Act"] {
            let expected: Vec<_> = all
                .iter()
                .copied()
                .filter(|word| !start.is_empty() && word.starts_with(start))
                .collect();
            assert_eq!(words_starting_with(start), expected, "{start}");
        }
        assert!(all.iter().all(|word| is_word(word)));
        assert!(!is_word("") && !is_word("abando") && !is_word("abandons"));
    }

    #[test]
    fn a_created_seed_loads_back() {
        let (_dir, _keys, vault) = vault();
        assert!(!vault.exists());
        assert!(matches!(vault.load(), Err(SeedError::NoWallet)));
        let created = vault.create().unwrap();
        assert_eq!(created.word_count(), 12);
        assert!(vault.exists());
        assert_eq!(vault.load().unwrap(), created);
        assert!(matches!(vault.create(), Err(SeedError::AlreadyExists)));
        assert!(matches!(vault.import(WORDS), Err(SeedError::AlreadyExists)));
        assert_eq!(vault.load().unwrap(), created);
    }

    #[test]
    fn the_file_never_holds_the_words() {
        let (dir, _keys, vault) = vault();
        let words = vault.import(WORDS).unwrap();
        let folder = dir.path().join("wallet");
        let files: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|f| f.unwrap().path())
            .collect();
        assert_eq!(
            files,
            vec![folder.join("seed.json")],
            "no temporary file is left behind"
        );
        let text = fs::read_to_string(&files[0]).unwrap();
        for secret in [
            "abandon",
            "about",
            &hex::encode(words.to_entropy()),
            &hex::encode(words.to_seed("")),
        ] {
            assert!(!text.contains(secret), "found {secret}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn a_missing_key_is_an_error_and_writes_nothing() {
        let (dir, _keys, vault) = vault();
        vault.create().unwrap();
        let path = dir.path().join("wallet/seed.json");
        let before = fs::read(&path).unwrap();
        let other = SeedVault::new(
            dir.path().join("wallet"),
            Arc::new(MemoryKeyStore::default()),
        );
        assert!(matches!(other.load(), Err(SeedError::KeyMissing)));
        assert!(matches!(other.create(), Err(SeedError::AlreadyExists)));
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_wrong_key_or_a_changed_file_is_damaged() {
        let (dir, keys, vault) = vault();
        vault.create().unwrap();
        let path = dir.path().join("wallet/seed.json");
        let good = fs::read_to_string(&path).unwrap();
        let mut file: serde_json::Value = serde_json::from_str(&good).unwrap();
        let sealed = file["sealed"].as_str().unwrap().to_string();
        let flipped = if sealed.starts_with('0') { "1" } else { "0" };
        file["sealed"] = format!("{flipped}{}", &sealed[1..]).into();
        fs::write(&path, file.to_string()).unwrap();
        assert!(matches!(vault.load(), Err(SeedError::Damaged)));
        fs::write(&path, &good).unwrap();
        let account = file["key_id"].as_str().unwrap();
        keys.save(account, &[7; 32]).unwrap();
        assert!(matches!(vault.load(), Err(SeedError::Damaged)));
    }

    #[test]
    fn an_empty_or_cut_file_is_damaged_and_blocks_create() {
        let (dir, _keys, vault) = vault();
        vault.create().unwrap();
        let path = dir.path().join("wallet/seed.json");
        let good = fs::read(&path).unwrap();
        for broken in [&good[..0], &good[..good.len() / 2], &b"{\"version\":2}"[..]] {
            fs::write(&path, broken).unwrap();
            assert!(vault.exists());
            assert!(matches!(vault.load(), Err(SeedError::Damaged)));
            assert!(matches!(vault.create(), Err(SeedError::AlreadyExists)));
            assert_eq!(fs::read(&path).unwrap(), broken);
        }
    }

    #[test]
    fn create_refuses_when_a_node_folder_exists() {
        let (dir, _keys, vault) = vault();
        fs::create_dir_all(dir.path().join("wallet/node")).unwrap();
        assert!(vault.exists());
        assert!(
            matches!(vault.load(), Err(SeedError::Damaged)),
            "node data without its seed is not a new wallet"
        );
        assert!(matches!(vault.create(), Err(SeedError::AlreadyExists)));
        assert!(!dir.path().join("wallet/seed.json").exists());
    }

    #[test]
    fn import_accepts_extra_spaces_and_capitals_and_refuses_a_wrong_checksum() {
        let (_dir, _keys, vault) = vault();
        assert!(matches!(
            vault.import(&WORDS.replace("about", "abandon")),
            Err(SeedError::BadWords)
        ));
        assert!(matches!(
            vault.import("abandon about"),
            Err(SeedError::BadWords)
        ));
        assert!(matches!(vault.import(""), Err(SeedError::BadWords)));
        assert!(!vault.exists());
        let messy = format!("  {}\n", WORDS.to_uppercase().replace(' ', "  \t"));
        assert_eq!(vault.import(&messy).unwrap().to_string(), WORDS);
        assert_eq!(vault.load().unwrap().to_string(), WORDS);
    }

    /// Says it saved a key but forgets it, or cannot be reached at all.
    struct BadKeyStore {
        locked: AtomicBool,
    }

    impl KeyStore for BadKeyStore {
        fn load(&self, _account: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
            if self.locked.load(Ordering::Relaxed) {
                return Err(KeyStoreError("locked".to_string()));
            }
            Ok(None)
        }

        fn save(&self, _account: &str, _key: &[u8]) -> Result<(), KeyStoreError> {
            self.load("").map(|_| ())
        }

        fn remove(&self, _: &str) -> Result<(), KeyStoreError> {
            Err(KeyStoreError("locked".to_string()))
        }
    }

    #[test]
    fn a_keychain_that_loses_the_key_at_once_leaves_no_seed_file() {
        let dir = tempfile::tempdir().unwrap();
        let keys = Arc::new(BadKeyStore {
            locked: AtomicBool::new(false),
        });
        let vault = SeedVault::new(dir.path().join("wallet"), keys.clone());
        assert!(matches!(
            vault.create(),
            Err(SeedError::KeyStoreUnavailable(_))
        ));
        assert!(!vault.exists());
        keys.locked.store(true, Ordering::Relaxed);
        assert!(matches!(
            vault.create(),
            Err(SeedError::KeyStoreUnavailable(_))
        ));
        assert!(!vault.exists());
    }

    #[test]
    fn a_locked_keychain_is_not_a_missing_wallet() {
        let (dir, _keys, vault) = vault();
        vault.create().unwrap();
        let keys = Arc::new(BadKeyStore {
            locked: AtomicBool::new(true),
        });
        let locked = SeedVault::new(dir.path().join("wallet"), keys);
        assert!(matches!(
            locked.load(),
            Err(SeedError::KeyStoreUnavailable(_))
        ));
    }

    #[test]
    #[ignore = "writes one test entry to this computer's keychain and removes it"]
    fn the_system_keychain_keeps_a_key() {
        let account = format!("engine-test-{}", std::process::id());
        let keys = SystemKeyStore;
        assert_eq!(keys.load(&account).unwrap(), None);
        keys.save(&account, &[9; 32]).unwrap();
        assert_eq!(keys.load(&account).unwrap(), Some(vec![9; 32]));
        keyring::Entry::new(SERVICE, &account)
            .unwrap()
            .delete_credential()
            .unwrap();
        assert_eq!(keys.load(&account).unwrap(), None);
    }
}
