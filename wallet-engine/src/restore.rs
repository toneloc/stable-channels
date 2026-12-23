//! What is known about recovery words before a wallet is restored from them. Nothing here changes anything.

use crate::config::EngineConfig;
use crate::recovery;
use crate::seed::{folder_holds, parse_words, SeedError};
use ldk_node::bip39::Mnemonic;
use serde_json::{json, Value};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Found {
    /// The wallet that is open on this computer already.
    ThisWallet,
    /// A wallet that was replaced earlier. Its folder is still here, with its account.
    EarlierWallet,
    /// The provider has no account with these words.
    NoAccount,
    /// The provider has one, and its data is not on this computer.
    AccountOpen,
    /// The provider could not be asked.
    Unknown,
}

/// Blocks while the provider is asked.
pub fn look(config: &EngineConfig, words: &str) -> Result<Found, SeedError> {
    let words = parse_words(words)?;
    if folder_holds(&config.data_dir, &words) {
        return Ok(Found::ThisWallet);
    }
    if earlier_folder(&config.data_dir, &words).is_some() {
        return Ok(Found::EarlierWallet);
    }
    Ok(match account_open(config, &words) {
        Some(true) => Found::AccountOpen,
        Some(false) => Found::NoAccount,
        None => Found::Unknown,
    })
}

fn account_open(config: &EngineConfig, words: &Mnemonic) -> Option<bool> {
    let url = format!("{}/api/channel-exists", config.lsp_url.as_ref()?);
    let node_id = recovery::node_id(&words.to_seed(""))?;
    let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
    let answer = agent
        .post(&url)
        .set("Content-Type", "application/json")
        .send_string(&json!({ "node_id": node_id }).to_string());
    let page: Value = answer.ok()?.into_json().ok()?;
    page["exists"].as_bool()
}

/// The name of a folder that is moved out of the way at this moment, in unix seconds.
pub(crate) fn set_aside_name(data_dir: &Path, at: i64) -> PathBuf {
    let mut name = prefix(data_dir);
    name.push(at.to_string());
    data_dir.with_file_name(name)
}

fn prefix(data_dir: &Path) -> OsString {
    let mut name = data_dir.file_name().unwrap_or_default().to_os_string();
    name.push("-old-");
    name
}

/// The folder of a wallet with these words that was moved out of the way last.
pub(crate) fn earlier_folder(data_dir: &Path, words: &Mnemonic) -> Option<PathBuf> {
    let prefix = prefix(data_dir).into_string().ok()?;
    let entries = fs::read_dir(data_dir.parent()?).ok()?;
    let mut earlier: Vec<(i64, PathBuf)> = entries
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().into_string().ok()?;
            Some((name.strip_prefix(&prefix)?.parse().ok()?, entry.path()))
        })
        .collect();
    earlier.sort();
    let mut newest_first = earlier.into_iter().rev().map(|(_, folder)| folder);
    newest_first.find(|folder| folder_holds(folder, words))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::explorer::tests::Server;
    use crate::seed::{MemoryKeyStore, SeedVault};
    use std::fs;
    use std::path::Path;
    use std::sync::Arc;

    const WORDS: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
    const OTHER: &str =
        "legal winner thank year wave sausage worth useful legal winner thank yellow";
    const PATH: &str = "/api/channel-exists";

    fn config(folder: &Path, lsp_url: Option<String>) -> EngineConfig {
        EngineConfig {
            lsp_url,
            ..EngineConfig::standard(folder.join("wallet"))
        }
    }

    fn wallet_in(folder: &Path, words: &str) {
        let vault = SeedVault::new(folder.to_path_buf(), Arc::new(MemoryKeyStore::default()));
        vault.import(words).unwrap();
    }

    #[test]
    fn the_provider_is_asked_about_unknown_words() {
        let folder = tempfile::tempdir().unwrap();
        wallet_in(&folder.path().join("wallet"), OTHER);
        let answers = [
            (r#"{"exists":true,"count":1}"#, Found::AccountOpen),
            (r#"{"exists":false,"count":0}"#, Found::NoAccount),
            (r#"{"error":"busy"}"#, Found::Unknown),
            ("hello", Found::Unknown),
        ];
        for (answer, found) in answers {
            let server = Server::new(&[(PATH, answer)]);
            let config = config(folder.path(), Some(server.url.clone()));
            assert_eq!(look(&config, WORDS).unwrap(), found, "{answer}");
            let asked = server.posted.lock().unwrap().clone();
            let node_id = crate::recovery::node_id(&parse_words(WORDS).unwrap().to_seed(""));
            assert_eq!(asked, [format!(r#"{{"node_id":"{}"}}"#, node_id.unwrap())]);
        }
        let nobody = config(folder.path(), Some("http://127.0.0.1:1".to_string()));
        assert_eq!(look(&nobody, WORDS).unwrap(), Found::Unknown);
        assert_eq!(
            look(&config(folder.path(), None), WORDS).unwrap(),
            Found::Unknown
        );
    }

    #[test]
    fn a_wallet_on_this_computer_is_recognised_without_asking() {
        let folder = tempfile::tempdir().unwrap();
        wallet_in(&folder.path().join("wallet"), OTHER);
        wallet_in(&folder.path().join("wallet-old-100"), WORDS);
        let config = config(folder.path(), Some("http://127.0.0.1:1".to_string()));
        assert_eq!(look(&config, OTHER).unwrap(), Found::ThisWallet);
        assert_eq!(
            look(&config, &WORDS.to_uppercase()).unwrap(),
            Found::EarlierWallet
        );
        assert!(matches!(
            look(&config, "abandon abandon"),
            Err(SeedError::BadWords)
        ));
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
    }

    #[test]
    fn the_newest_earlier_folder_wins() {
        let folder = tempfile::tempdir().unwrap();
        let wallet = folder.path().join("wallet");
        for (name, words) in [
            ("wallet-old-99", WORDS),
            ("wallet-old-1000", WORDS),
            ("wallet-old-2000", OTHER),
            ("wallet-old-x", WORDS),
            ("other-old-3000", WORDS),
        ] {
            wallet_in(&folder.path().join(name), words);
        }
        let words = parse_words(WORDS).unwrap();
        assert_eq!(
            earlier_folder(&wallet, &words),
            Some(folder.path().join("wallet-old-1000"))
        );
    }
}
