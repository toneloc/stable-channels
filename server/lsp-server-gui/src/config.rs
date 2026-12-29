//! Configuration loading and saving - mostly used on native platforms only.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// GUI-specific config extracted from the SC daemon config file.
#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct GuiConfig {
	pub server_url: String,
	/// The GUI admin token the daemon keeps at <storage_dir>/<network>/gui.macaroon (hex), when readable.
	pub token: String,
	/// Where that token is, for a message when it is missing.
	pub token_path: PathBuf,
	pub tls_cert_path: String,
	pub network: String,
	pub chain_source: ChainSourceConfig,
}

/// Map network string to the network-scoped directory name used by the SC daemon.
pub fn network_to_dir_name(network: &str) -> &str {
	match network {
		"bitcoin" | "mainnet" => "bitcoin",
		"testnet" => "testnet",
		"testnet4" => "testnet4",
		"signet" => "signet",
		"regtest" => "regtest",
		other => other,
	}
}

/// Read the GUI admin token the daemon writes as hex text to {storage_dir}/{network}/gui.macaroon.
fn load_token_from_file(token_path: &Path) -> Option<String> {
	let token = std::fs::read_to_string(token_path).ok()?.trim().to_string();
	(!token.is_empty()).then_some(token)
}

/// The daemon's data folder: a relative one counts from where this app was started if the token is there, or else from
/// the config file.
fn storage_dir(dir_path: &str, network: &str, config_dir: Option<&Path>, started_in: &Path) -> PathBuf {
	let given = started_in.join(dir_path);
	match config_dir.map(|dir| dir.join(dir_path)) {
		Some(beside) if !token_file(&given, network).exists() && (beside.exists() || !given.exists()) => beside,
		_ => given,
	}
}

/// Where the daemon keeps the GUI admin token.
fn token_file(storage_dir: &Path, network: &str) -> PathBuf {
	storage_dir.join(network_to_dir_name(network)).join("gui.macaroon")
}

/// Chain source type for UI selection
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum ChainSourceType {
	#[default]
	None,
	Bitcoind,
	Electrum,
	Esplora,
}

impl ChainSourceType {
	pub const ALL: [ChainSourceType; 3] =
		[ChainSourceType::Bitcoind, ChainSourceType::Electrum, ChainSourceType::Esplora];

	pub fn label(&self) -> &'static str {
		match self {
			ChainSourceType::None => "None",
			ChainSourceType::Bitcoind => "Bitcoin Core RPC",
			ChainSourceType::Electrum => "Electrum",
			ChainSourceType::Esplora => "Esplora",
		}
	}
}

/// Chain source configuration (Bitcoind RPC, Electrum, or Esplora)
#[derive(Debug, Clone, Default)]
pub enum ChainSourceConfig {
	#[default]
	None,
	Bitcoind {
		rpc_address: String,
		rpc_user: String,
		rpc_password: String,
	},
	Electrum {
		server_url: String,
	},
	Esplora {
		server_url: String,
	},
}

impl ChainSourceConfig {
	#[allow(dead_code)]
	pub fn source_type(&self) -> ChainSourceType {
		match self {
			ChainSourceConfig::None => ChainSourceType::None,
			ChainSourceConfig::Bitcoind { .. } => ChainSourceType::Bitcoind,
			ChainSourceConfig::Electrum { .. } => ChainSourceType::Electrum,
			ChainSourceConfig::Esplora { .. } => ChainSourceType::Esplora,
		}
	}
}

/// Partial deserialization of the SC daemon config file.
/// We only need the fields relevant to connecting as a client.
#[derive(Deserialize)]
struct TomlConfig {
	node: NodeConfig,
	storage: StorageConfig,
	bitcoind: Option<BitcoindConfig>,
	electrum: Option<ElectrumConfig>,
	esplora: Option<EsploraConfig>,
}

#[derive(Deserialize)]
struct NodeConfig {
	network: String,
	rest_service_address: String,
	// The daemon keeps the GUI admin token at {storage_dir}/{network}/gui.macaroon.
}

#[derive(Deserialize)]
struct StorageConfig {
	disk: DiskConfig,
}

#[derive(Deserialize)]
struct DiskConfig {
	dir_path: String,
}

#[derive(Deserialize)]
struct BitcoindConfig {
	rpc_address: String,
	rpc_user: String,
	rpc_password: String,
}

#[derive(Deserialize)]
struct ElectrumConfig {
	server_url: String,
}

#[derive(Deserialize)]
struct EsploraConfig {
	server_url: String,
}

impl GuiConfig {
	fn read(toml: TomlConfig, config_dir: Option<&Path>) -> Self {
		let storage_dir = storage_dir(&toml.storage.disk.dir_path, &toml.node.network, config_dir, Path::new(""));
		let tls_cert_path = storage_dir.join("tls.crt");

		// The daemon makes the GUI admin token; its config holds no token.
		let token_path = token_file(&storage_dir, &toml.node.network);
		let token = load_token_from_file(&token_path).unwrap_or_default();

		let chain_source = if let Some(btc) = toml.bitcoind {
			ChainSourceConfig::Bitcoind {
				rpc_address: btc.rpc_address,
				rpc_user: btc.rpc_user,
				rpc_password: btc.rpc_password,
			}
		} else if let Some(electrum) = toml.electrum {
			ChainSourceConfig::Electrum { server_url: electrum.server_url }
		} else if let Some(esplora) = toml.esplora {
			ChainSourceConfig::Esplora { server_url: esplora.server_url }
		} else {
			ChainSourceConfig::None
		};

		GuiConfig {
			server_url: toml.node.rest_service_address,
			token,
			token_path,
			tls_cert_path: tls_cert_path.to_string_lossy().to_string(),
			network: toml.node.network.clone(),
			chain_source,
		}
	}
}

/// Parse config from TOML string content.
pub fn parse_config_from_str(contents: &str) -> Result<GuiConfig, String> {
	parse_config(contents, None)
}

fn parse_config(contents: &str, config_dir: Option<&Path>) -> Result<GuiConfig, String> {
	let toml_config: TomlConfig =
		toml::from_str(contents).map_err(|e| format!("Not a valid sc-config.toml: {}", e))?;

	Ok(GuiConfig::read(toml_config, config_dir))
}

/// Try to load config from a file path.
pub fn load_config<P: AsRef<Path>>(path: P) -> Result<GuiConfig, String> {
	let contents = std::fs::read_to_string(path.as_ref())
		.map_err(|e| format!("Can't read the file: {}", e))?;

	parse_config(&contents, path.as_ref().parent())
}

/// Search for the SC daemon's `sc-config.toml` in common locations and load it.
pub fn find_and_load_config() -> Option<(PathBuf, GuiConfig)> {
	let search_paths = [
		// Repo root (typical: `cargo run -p lsp-server-gui` from stable-channels/)
		PathBuf::from("sc-config.toml"),
		// SC daemon crate dir (if running from the workspace root)
		PathBuf::from("server/stable-channels-lsp/sc-config.toml"),
		// Sibling crate (if running from inside lsp-server-gui/)
		PathBuf::from("../stable-channels-lsp/sc-config.toml"),
		// Parent of repo root
		PathBuf::from("../sc-config.toml"),
	];

	for path in &search_paths {
		if path.exists() {
			if let Ok(config) = load_config(path) {
				// A remembered path must not depend on where the app is started next time.
				return Some((path.canonicalize().unwrap_or_else(|_| path.clone()), config));
			}
		}
	}

	// Also check if there's an environment variable pointing to the config
	if let Ok(env_path) = std::env::var("SC_CONFIG") {
		let path = PathBuf::from(env_path);
		if path.exists() {
			if let Ok(config) = load_config(&path) {
				return Some((path.canonicalize().unwrap_or(path), config));
			}
		}
	}

	None
}

/// Serializable chain source configs for saving to TOML
#[derive(Serialize)]
struct BitcoindConfigSave {
	rpc_address: String,
	rpc_user: String,
	rpc_password: String,
}

#[derive(Serialize)]
struct ElectrumConfigSave {
	server_url: String,
}

#[derive(Serialize)]
struct EsploraConfigSave {
	server_url: String,
}

/// Update the chain source in an existing config file.
/// Preserves all other config sections.
pub fn save_chain_source<P: AsRef<Path>>(
	path: P, chain_source: &ChainSourceConfig,
) -> Result<(), String> {
	// Read existing file
	let contents = std::fs::read_to_string(path.as_ref())
		.map_err(|e| format!("Can't read the file: {}", e))?;

	// Parse as generic TOML value to preserve structure
	let mut doc: toml::Value =
		toml::from_str(&contents).map_err(|e| format!("Not a valid TOML file: {}", e))?;

	let table = doc.as_table_mut().ok_or_else(|| "Not a valid config file".to_string())?;

	// Remove existing chain source sections
	table.remove("bitcoind");
	table.remove("electrum");
	table.remove("esplora");

	// Add new chain source section
	match chain_source {
		ChainSourceConfig::None => {
			// No chain source - leave all removed
		},
		ChainSourceConfig::Bitcoind { rpc_address, rpc_user, rpc_password } => {
			let btc_config = BitcoindConfigSave {
				rpc_address: rpc_address.clone(),
				rpc_user: rpc_user.clone(),
				rpc_password: rpc_password.clone(),
			};
			let value = toml::Value::try_from(btc_config)
				.map_err(|e| format!("Can't write the Bitcoin Core settings: {}", e))?;
			table.insert("bitcoind".to_string(), value);
		},
		ChainSourceConfig::Electrum { server_url } => {
			let electrum_config = ElectrumConfigSave { server_url: server_url.clone() };
			let value = toml::Value::try_from(electrum_config)
				.map_err(|e| format!("Can't write the Electrum settings: {}", e))?;
			table.insert("electrum".to_string(), value);
		},
		ChainSourceConfig::Esplora { server_url } => {
			let esplora_config = EsploraConfigSave { server_url: server_url.clone() };
			let value = toml::Value::try_from(esplora_config)
				.map_err(|e| format!("Can't write the Esplora settings: {}", e))?;
			table.insert("esplora".to_string(), value);
		},
	}

	// Write back to file
	let output =
		toml::to_string_pretty(&doc).map_err(|e| format!("Can't write the config: {}", e))?;

	std::fs::write(path.as_ref(), output)
		.map_err(|e| format!("Can't write the file: {}", e))?;

	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;

	fn config_in(dir: &Path) -> String {
		format!(
			"[node]\nnetwork = \"signet\"\nrest_service_address = \"127.0.0.1:3002\"\n[storage.disk]\ndir_path = \"{}\"\n",
			dir.display()
		)
	}

	#[test]
	fn the_gui_token_is_read_from_gui_macaroon_as_text() {
		let dir = std::env::temp_dir().join(format!("sc-gui-token-{}", std::process::id()));
		std::fs::create_dir_all(dir.join("signet")).unwrap();
		std::fs::write(dir.join("signet").join("gui.macaroon"), "0201abcdef\n").unwrap();
		std::fs::write(dir.join("signet").join("api_key"), [7u8; 32]).unwrap();
		let config = parse_config_from_str(&config_in(&dir)).unwrap();
		std::fs::remove_dir_all(&dir).unwrap();
		assert_eq!(config.token, "0201abcdef", "the hex text, trimmed; the old api_key is not used");
	}

	#[test]
	fn a_relative_storage_folder_counts_from_the_config_file() {
		let dir = tempfile::tempdir().unwrap();
		let file = dir.path().join("sc-config.toml");
		std::fs::write(&file, config_in(Path::new("./data/lsp"))).unwrap();
		std::fs::create_dir_all(dir.path().join("data/lsp/signet")).unwrap();
		std::fs::write(dir.path().join("data/lsp/signet/gui.macaroon"), "0201\n").unwrap();
		let config = load_config(&file).unwrap();
		assert_eq!(config.token, "0201");
		assert_eq!(Path::new(&config.tls_cert_path), dir.path().join("./data/lsp/tls.crt"));
		assert_eq!(config.token_path, dir.path().join("./data/lsp/signet/gui.macaroon"));
	}

	#[test]
	fn a_storage_folder_with_the_token_where_the_app_was_started_comes_first() {
		let dir = tempfile::tempdir().unwrap();
		let (started, config) = (dir.path().join("started"), dir.path().join("config"));
		let found = || storage_dir("./data/lsp", "mainnet", Some(&config), &started);
		assert_eq!(found(), config.join("./data/lsp"), "neither is there");
		std::fs::create_dir_all(started.join("data/lsp/bitcoin")).unwrap();
		assert_eq!(found(), started.join("./data/lsp"));
		std::fs::create_dir_all(config.join("data/lsp/bitcoin")).unwrap();
		assert_eq!(found(), config.join("./data/lsp"), "no token in either");
		std::fs::write(started.join("data/lsp/bitcoin/gui.macaroon"), "0201").unwrap();
		assert_eq!(found(), started.join("./data/lsp"));
		std::fs::write(config.join("data/lsp/bitcoin/gui.macaroon"), "0301").unwrap();
		assert_eq!(found(), started.join("./data/lsp"), "where the daemon reads it from too");
	}

	#[test]
	fn without_gui_macaroon_the_token_is_left_empty() {
		let dir = std::env::temp_dir().join(format!("sc-gui-no-token-{}", std::process::id()));
		std::fs::create_dir_all(dir.join("signet")).unwrap();
		std::fs::write(dir.join("signet").join("api_key"), [7u8; 32]).unwrap();
		let config = parse_config_from_str(&config_in(&dir)).unwrap();
		std::fs::remove_dir_all(&dir).unwrap();
		assert!(config.token.is_empty());
	}
}
