//! Where the wallet lives and whom it talks to.

use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::bitcoin::Network;
use ldk_node::lightning::ln::msgs::SocketAddress;
use stable_channels::constants::{
    DEFAULT_CHAIN_URL, DEFAULT_LSP_ADDRESS, DEFAULT_LSP_PUBKEY, DEFAULT_USER_ALIAS,
    FALLBACK_CHAIN_URL,
};
use std::fmt;
use std::path::{Path, PathBuf};

pub use stable_channels::constants::DEFAULT_NETWORK;

/// The Lightning provider this wallet has its channel with.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LspPeer {
    pub node_id: PublicKey,
    pub address: SocketAddress,
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LspRefusal {
    #[error("This is not a valid node ID.")]
    BadKey,
    #[error("Enter the address as host:port.")]
    BadAddress,
    #[error("This is the node ID of your own wallet.")]
    OwnKey,
    #[error("Close your account before switching LSPs.")]
    AccountOpen,
    #[error("An account is being opened with your current LSP.")]
    Opening,
    #[error("An invoice of your current LSP can still be paid. Try again in {minutes} min.")]
    InvoiceOpen { minutes: u64 },
    #[error("The app is still looking for your earlier account with this LSP. Try again later.")]
    Searching,
    #[error("This LSP does not answer. Nothing was changed.")]
    NoAnswer,
    #[error("Start the wallet before changing the LSP.")]
    NotRunning,
    #[error("The change could not be saved, so your LSP stays the same.")]
    NotSaved,
}

impl LspPeer {
    /// Takes the two parts, or both of them as `key@host:port` in the first field.
    pub fn parse(node_id: &str, address: &str) -> Result<Self, LspRefusal> {
        let (key, rest) = node_id.trim().split_once('@').unwrap_or((node_id, ""));
        let address = Some(address.trim()).filter(|text| !text.is_empty());
        let node_id = key.trim().parse().map_err(|_| LspRefusal::BadKey)?;
        let address = address.unwrap_or(rest.trim());
        let (host, port) = address.rsplit_once(':').ok_or(LspRefusal::BadAddress)?;
        if host.is_empty() || port.parse::<u16>().is_ok_and(|port| port == 0) {
            return Err(LspRefusal::BadAddress);
        }
        let address = address.parse().map_err(|_| LspRefusal::BadAddress)?;
        Ok(Self { node_id, address })
    }
}

impl fmt::Display for LspPeer {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}@{}", self.node_id, self.address)
    }
}

const LSP_URL: &str = "https://stablechannels.com";
const GOSSIP_URL: &str = "https://rapidsync.lightningdevkit.org/snapshot/";

#[derive(Clone, Debug)]
pub struct EngineConfig {
    pub data_dir: PathBuf,
    pub network: Network,
    /// Esplora addresses, tried in order.
    pub chain_urls: Vec<String>,
    pub gossip_url: Option<String>,
    pub lsp: LspPeer,
    /// The provider's web address, which only a restored wallet needs.
    pub lsp_url: Option<String>,
}

impl EngineConfig {
    /// What the shared constants say.
    pub fn standard(data_dir: PathBuf) -> Self {
        Self::on(DEFAULT_NETWORK, data_dir)
    }

    fn on(network: &str, data_dir: PathBuf) -> Self {
        let network: Network = network.parse().expect("the shared network is valid");
        // Both know mainnet only.
        let on_mainnet = |url: &str| (network == Network::Bitcoin).then(|| url.to_string());
        Self {
            data_dir,
            network,
            chain_urls: vec![
                DEFAULT_CHAIN_URL.to_string(),
                FALLBACK_CHAIN_URL.to_string(),
            ],
            gossip_url: on_mainnet(GOSSIP_URL),
            lsp_url: on_mainnet(LSP_URL),
            lsp: LspPeer {
                node_id: DEFAULT_LSP_PUBKEY
                    .parse()
                    .expect("the shared LSP key is valid"),
                address: DEFAULT_LSP_ADDRESS
                    .parse()
                    .expect("the shared LSP address is valid"),
            },
        }
    }

    /// The same wallet with another provider, whose web address nobody knows.
    pub fn with_lsp(self, lsp: LspPeer) -> Self {
        Self {
            lsp,
            lsp_url: None,
            ..self
        }
    }

    /// The Lightning node's own folder.
    pub fn node_dir(&self) -> PathBuf {
        self.data_dir.join("node")
    }

    /// Everything the node knows, its channels above all.
    pub fn node_store(&self) -> PathBuf {
        self.node_dir().join("ldk_node_data.sqlite")
    }
}

/// A new folder, so the old desktop wallet's `user` folder is never touched. It stays on this computer: Windows copies its other data folder between computers, and an old copy of a channel can cost its money.
pub fn default_data_dir() -> Option<PathBuf> {
    let folder = folder_name(DEFAULT_NETWORK);
    Some(dirs::data_local_dir()?.join("StableChannels").join(folder))
}

/// Whether the old desktop wallet left one of its own on this computer. It is never opened: a copy of a channel's data can cost its money.
pub fn has_old_wallet() -> bool {
    dirs::data_dir().is_some_and(|base| old_wallet_in(&base))
}

fn old_wallet_in(base: &Path) -> bool {
    let folder = base.join("StableChannels").join(DEFAULT_USER_ALIAS);
    // The words, or the key of a wallet from before there were words.
    ["seed_phrase", "keys_seed"]
        .iter()
        .any(|key| folder.join(key).is_file())
}

/// A developer's build for a test network never opens the real wallet.
fn folder_name(network: &str) -> String {
    match network {
        "bitcoin" => "wallet".to_string(),
        other => format!("wallet-{other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ldk_node::bitcoin::Network;
    use stable_channels::constants::{
        DEFAULT_CHAIN_URL, DEFAULT_LSP_ADDRESS, DEFAULT_LSP_PUBKEY, DEFAULT_NETWORK,
        FALLBACK_CHAIN_URL,
    };
    use std::path::PathBuf;

    #[test]
    fn the_old_wallet_is_noticed_by_its_key() {
        for (file, found) in [
            ("seed_phrase", true),
            ("keys_seed", true),
            ("audit_log.txt", false),
        ] {
            let base = tempfile::tempdir().unwrap();
            assert!(!old_wallet_in(base.path()));
            let folder = base.path().join("StableChannels").join("user");
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(folder.join(file), "x").unwrap();
            assert_eq!(old_wallet_in(base.path()), found, "{file}");
        }
    }

    #[test]
    fn a_test_network_is_never_the_real_wallet() {
        let config = EngineConfig::on("signet", PathBuf::from("/tmp/wallet"));
        assert_eq!(config.network, Network::Signet);
        assert_eq!(config.chain_urls[0], DEFAULT_CHAIN_URL);
        assert_eq!((config.gossip_url, config.lsp_url), (None, None));
        assert_eq!(folder_name("bitcoin"), "wallet");
        assert_eq!(folder_name("signet"), "wallet-signet");
    }

    #[test]
    fn the_defaults_match_the_shared_constants() {
        assert_eq!(DEFAULT_NETWORK, "bitcoin", "releases are for mainnet");
        let config = EngineConfig::standard(PathBuf::from("/tmp/wallet"));
        assert_eq!(config.network, Network::Bitcoin);
        assert_eq!(
            config.chain_urls,
            vec![
                DEFAULT_CHAIN_URL.to_string(),
                FALLBACK_CHAIN_URL.to_string()
            ]
        );
        assert_eq!(config.lsp.node_id.to_string(), DEFAULT_LSP_PUBKEY);
        assert_eq!(config.lsp.address.to_string(), DEFAULT_LSP_ADDRESS);
        assert_eq!(
            config.gossip_url.as_deref(),
            Some("https://rapidsync.lightningdevkit.org/snapshot/")
        );
        assert_eq!(
            config.lsp_url.as_deref(),
            Some("https://stablechannels.com")
        );
        assert_eq!(config.node_dir(), PathBuf::from("/tmp/wallet/node"));
    }

    #[test]
    fn an_lsp_is_read_from_what_people_paste() {
        let (key, upper) = (DEFAULT_LSP_PUBKEY, DEFAULT_LSP_PUBKEY.to_uppercase());
        let both = format!("{key}@lsp.example.com:9735");
        let good = [
            (key, "lsp.example.com:9735", "lsp.example.com:9735"),
            (upper.as_str(), " 1.2.3.4:19735\n", "1.2.3.4:19735"),
            (both.as_str(), "", "lsp.example.com:9735"),
            // What stands in the address field counts more.
            (both.as_str(), "1.2.3.4:9735", "1.2.3.4:9735"),
            (
                key,
                "[::1]:9735",
                "[0000:0000:0000:0000:0000:0000:0000:0001]:9735",
            ),
        ];
        for (node_id, address, expected) in good {
            let peer = LspPeer::parse(node_id, address).unwrap();
            assert_eq!(peer.node_id.to_string(), key);
            assert_eq!(peer.address.to_string(), expected);
            // The same comes back from the wallet's records.
            assert_eq!(LspPeer::parse(&peer.to_string(), ""), Ok(peer));
        }
        let onion = "vww6ybal4bd7szmgncyruucpgfkqahzddi37ktceo3ah7ngmcopnpyyd.onion:9735";
        assert!(LspPeer::parse(key, onion).is_ok());
        for node_id in ["", "hello", &key[2..], &format!("{key}00")] {
            assert_eq!(
                LspPeer::parse(node_id, "1.2.3.4:9735"),
                Err(LspRefusal::BadKey),
                "{node_id}"
            );
        }
        for address in [
            "",
            "lsp.example.com",
            "lsp.example.com:",
            "lsp.example.com:99999",
            "https://lsp.example.com:9735",
            "lsp.example.com:9735/path",
            ":9735",
            "lsp.example.com:0",
        ] {
            assert_eq!(
                LspPeer::parse(key, address),
                Err(LspRefusal::BadAddress),
                "{address}"
            );
        }
    }

    #[test]
    fn the_default_folder_is_not_the_old_wallets_folder() {
        let dir = default_data_dir().unwrap();
        assert!(dir.ends_with("StableChannels/wallet"), "{}", dir.display());
    }
}
