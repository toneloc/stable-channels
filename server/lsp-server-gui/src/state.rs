use crate::shell::{Parts, Side};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use dioxus::prelude::*;
use sc_rest_client::client::LspRestClient;
use sc_rest_client::ldk_server_grpc::api::{
	ExportPathfindingScoresResponse, GetBalancesResponse, GetNodeInfoResponse,
	GetPaymentDetailsResponse, GraphGetChannelResponse, GraphGetNodeResponse,
	GraphListChannelsResponse, GraphListNodesResponse, ListChannelsResponse,
	ListForwardedPaymentsResponse, ListPaymentsResponse, ListPeersResponse,
};
use sc_rest_client::sc_protos::access::{allows, required, ListTokensResponse, Requirement};
use sc_rest_client::sc_protos::revenue::{GetRevenueResponse, RevenueItem};
use sc_rest_client::sc_protos::stable::{
	GetPriceResponse, ListChannelLedgerEventsResponse, ListOpenStableCutsResponse, ListQueuedSplicesResponse,
	ListStableChannelsResponse, LogResponse, QueuedSpliceInfo,
};

use crate::config::{ChainSourceConfig, ChainSourceType};

#[derive(Clone, PartialEq, Default)]
pub enum ConnectionStatus {
	#[default]
	Disconnected,
	Connected,
	Error(String),
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum ActiveTab {
	#[default]
	Overview,
	NodeInfo,
	Balances,
	Revenue,
	Channels,
	Peers,
	Payments,
	ForwardedPayments,
	Lightning,
	Onchain,
	QueuedSplices,
	StableChannels,
	Tools,
	NetworkGraph,
	Logs,
	Settings,
	Access,
}

impl ActiveTab {
	/// Sidebar groups in display order.
	pub const GROUPS: [(&'static str, &'static [ActiveTab]); 5] = [
		("Overview", &[ActiveTab::Overview, ActiveTab::NodeInfo, ActiveTab::Balances, ActiveTab::Revenue]),
		(
			"Lightning",
			&[
				ActiveTab::Channels,
				ActiveTab::StableChannels,
				ActiveTab::Peers,
				ActiveTab::Lightning,
				ActiveTab::Payments,
				ActiveTab::ForwardedPayments,
			],
		),
		("On-chain", &[ActiveTab::Onchain, ActiveTab::QueuedSplices]),
		("Network", &[ActiveTab::NetworkGraph]),
		("System", &[ActiveTab::Tools, ActiveTab::Logs, ActiveTab::Settings, ActiveTab::Access]),
	];

	pub fn label(self) -> &'static str {
		match self {
			ActiveTab::Overview => "Overview",
			ActiveTab::NodeInfo => "Node info",
			ActiveTab::Balances => "Balances",
			ActiveTab::Revenue => "Revenue",
			ActiveTab::Channels => "Channels",
			ActiveTab::Peers => "Peers",
			ActiveTab::Payments => "Payments",
			ActiveTab::ForwardedPayments => "Forwarded",
			ActiveTab::Lightning => "Lightning",
			ActiveTab::Onchain => "On-chain",
			ActiveTab::QueuedSplices => "Queued splice-ins",
			ActiveTab::StableChannels => "Stable",
			ActiveTab::Tools => "Tools",
			ActiveTab::NetworkGraph => "Graph",
			ActiveTab::Logs => "Logs",
			ActiveTab::Settings => "Settings",
			ActiveTab::Access => "Access",
		}
	}

	pub fn title(self) -> &'static str {
		match self {
			ActiveTab::NodeInfo => "Node information",
			ActiveTab::Lightning => "Lightning payments",
			ActiveTab::Onchain => "On-chain",
			ActiveTab::StableChannels => "Stable channels",
			ActiveTab::ForwardedPayments => "Forwarded payments",
			ActiveTab::NetworkGraph => "Network graph",
			other => other.label(),
		}
	}

	pub fn subtitle(self) -> &'static str {
		match self {
			ActiveTab::Overview => "What needs attention right now",
			ActiveTab::NodeInfo => "Identity, chain source and sync status of the LSP node",
			ActiveTab::Balances => "On-chain and Lightning funds held by the node",
			ActiveTab::Revenue => "What the LSP earned, spent and settled for the peg",
			ActiveTab::Channels => "Open, splice, configure and close Lightning channels",
			ActiveTab::Peers => "Lightning peers this node is connected to",
			ActiveTab::Payments => "Every payment sent or received by the node",
			ActiveTab::ForwardedPayments => "Payments routed through this node and the fees earned",
			ActiveTab::Lightning => "Send and receive over Lightning",
			ActiveTab::Onchain => "Send, receive and review on-chain funds",
			ActiveTab::QueuedSplices => "LSP splice-ins queued for the phone and where each got to",
			ActiveTab::StableChannels => "USD-stabilized channels and their targets",
			ActiveTab::Tools => "Message signing and router utilities",
			ActiveTab::NetworkGraph => "Public channels and nodes known from gossip",
			ActiveTab::Logs => "Audit log, channel history and LDK Server log",
			ActiveTab::Settings => "Connection, display unit and appearance",
			ActiveTab::Access => "Tokens that can log in here or call the LSP",
		}
	}

	pub fn icon(self) -> &'static str {
		match self {
			ActiveTab::Overview => "activity",
			ActiveTab::NodeInfo => "home",
			ActiveTab::Balances => "wallet",
			ActiveTab::Revenue => "coins",
			ActiveTab::Channels => "link",
			ActiveTab::Peers => "users",
			ActiveTab::Payments => "receipt",
			ActiveTab::ForwardedPayments => "forward",
			ActiveTab::Lightning => "zap",
			ActiveTab::Onchain => "cube",
			ActiveTab::QueuedSplices => "merge",
			ActiveTab::StableChannels => "shield",
			ActiveTab::Tools => "wrench",
			ActiveTab::NetworkGraph => "graph",
			ActiveTab::Logs => "file",
			ActiveTab::Settings => "sliders",
			ActiveTab::Access => "key",
		}
	}

	/// Whether the sidebar lists this tab: Queued splice-ins only while a splice-in is live, or while it is open so it never vanishes under the operator.
	pub fn in_sidebar(self, active: ActiveTab, splice_in_live: bool) -> bool {
		self != ActiveTab::QueuedSplices || splice_in_live || active == self
	}
}

/// Time window of the Revenue tab.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum RevenueWindow {
	Today,
	#[default]
	Week,
	Month,
	All,
}

impl RevenueWindow {
	pub const ALL: [RevenueWindow; 4] = [RevenueWindow::Today, RevenueWindow::Week, RevenueWindow::Month, RevenueWindow::All];

	pub fn label(self) -> &'static str {
		match self {
			RevenueWindow::Today => "Today",
			RevenueWindow::Week => "7 days",
			RevenueWindow::Month => "30 days",
			RevenueWindow::All => "All",
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, serde::Serialize, serde::Deserialize)]
pub enum DisplayUnit {
	#[default]
	Usd,
	Btc,
	Sats,
}

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, serde::Serialize, serde::Deserialize)]
pub enum Theme {
	#[default]
	System,
	Light,
	Dark,
}

/// Persisted per-user preferences.
#[derive(Clone, Copy, PartialEq, Debug, serde::Serialize, serde::Deserialize)]
pub struct Prefs {
	#[serde(default)]
	pub display_unit: DisplayUnit,
	#[serde(default)]
	pub theme: Theme,
	/// Refresh the visible page in the background.
	#[serde(default = "default_true")]
	pub auto_refresh: bool,
	/// The side that was chosen last. The LSP's keeps its place in the app also without a saved login.
	#[serde(default)]
	pub side: Side,
	/// The user was told that closing the window keeps the wallet running.
	#[serde(default)]
	pub close_explained: bool,
	/// The wallet's price chart is unfolded.
	#[serde(default)]
	pub chart_open: bool,
	/// The pages for a new user were gone through.
	#[serde(default)]
	pub intro_done: bool,
	/// There is an app password, so nothing is shown before the keychain has answered.
	#[serde(default)]
	pub has_lock: bool,
	/// The system tells about payments while the window is not in front.
	#[serde(default = "default_true")]
	pub notify: bool,
}

fn default_true() -> bool {
	true
}

impl Default for Prefs {
	fn default() -> Self {
		Self {
			display_unit: DisplayUnit::default(),
			theme: Theme::default(),
			auto_refresh: true,
			side: Default::default(),
			close_explained: false,
			chart_open: false,
			intro_done: false,
			has_lock: false,
			notify: true,
		}
	}
}

/// Stable-channel settlement classification recorded by the daemon, keyed by payment_id.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SettlementKind {
	Stability,
	Trade,
	Sync,
}

impl SettlementKind {
	/// Parse the daemon's `kind` string; unknown strings are ignored.
	pub fn parse(s: &str) -> Option<Self> {
		match s {
			"stability" => Some(Self::Stability),
			"trade" => Some(Self::Trade),
			"sync" => Some(Self::Sync),
			_ => None,
		}
	}
}

#[derive(Default, Clone)]
pub struct OpenChannelForm {
	pub node_pubkey: String,
	pub address: String,
	pub channel_amount_sats: String,
	pub push_to_counterparty_msat: String,
	pub announce_channel: bool,
	pub forwarding_fee_proportional_millionths: String,
	pub forwarding_fee_base_msat: String,
	pub cltv_expiry_delta: String,
}

#[derive(Default, Clone)]
pub struct Bolt11ReceiveForm {
	pub amount_msat: String,
	pub description: String,
	pub expiry_secs: String,
}

#[derive(Default, Clone)]
pub struct Bolt11SendForm {
	pub invoice: String,
	pub amount_msat: String,
}

#[derive(Default, Clone)]
pub struct Bolt12ReceiveForm {
	pub description: String,
	pub amount_msat: String,
	pub expiry_secs: String,
	pub quantity: String,
}

#[derive(Default, Clone)]
pub struct Bolt12SendForm {
	pub offer: String,
	pub amount_msat: String,
	pub quantity: String,
	pub payer_note: String,
}

#[derive(Default, Clone)]
pub struct OnchainSendForm {
	pub address: String,
	pub amount_sats: String,
	pub send_all: bool,
	pub fee_rate_sat_per_vb: String,
}

#[derive(Default, Clone)]
pub struct SpliceForm {
	pub user_channel_id: String,
	pub counterparty_node_id: String,
	pub splice_amount_sats: String,
	pub address: String,
}

#[derive(Default, Clone)]
pub struct UpdateChannelConfigForm {
	pub user_channel_id: String,
	pub counterparty_node_id: String,
	pub forwarding_fee_proportional_millionths: String,
	pub forwarding_fee_base_msat: String,
	pub cltv_expiry_delta: String,
}

#[derive(Default, Clone)]
pub struct CloseChannelForm {
	pub user_channel_id: String,
	pub counterparty_node_id: String,
	pub force_close_reason: String,
}

#[derive(Default, Clone)]
pub struct ConnectPeerForm {
	pub node_pubkey: String,
	pub address: String,
	pub persist: bool,
}

#[derive(Default, Clone)]
pub struct SpontaneousSendForm {
	pub amount_msat: String,
	pub node_id: String,
}

#[derive(Default, Clone)]
pub struct SignMessageForm {
	pub message: String,
}

#[derive(Default, Clone)]
pub struct VerifySignatureForm {
	pub message: String,
	pub signature: String,
	pub public_key: String,
}

#[derive(Default, Clone)]
pub struct GraphGetChannelForm {
	pub short_channel_id: String,
}

#[derive(Default, Clone)]
pub struct GraphGetNodeForm {
	pub node_id: String,
}

#[derive(Clone)]
pub struct LogForm {
	pub max_lines: String,
}

impl Default for LogForm {
	fn default() -> Self {
		Self { max_lines: "200".to_string() }
	}
}

/// Editable chain source configuration (used on native only)
#[allow(dead_code)]
#[derive(Default, Clone)]
pub struct ChainSourceForm {
	pub source_type: ChainSourceType,
	// Bitcoind fields
	pub btc_rpc_address: String,
	pub btc_rpc_user: String,
	pub btc_rpc_password: String,
	// Electrum/Esplora field
	pub server_url: String,
}

#[allow(dead_code)]
impl ChainSourceForm {
	pub fn from_config(config: &ChainSourceConfig) -> Self {
		match config {
			ChainSourceConfig::None => Self::default(),
			ChainSourceConfig::Bitcoind { rpc_address, rpc_user, rpc_password } => Self {
				source_type: ChainSourceType::Bitcoind,
				btc_rpc_address: rpc_address.clone(),
				btc_rpc_user: rpc_user.clone(),
				btc_rpc_password: rpc_password.clone(),
				server_url: String::new(),
			},
			ChainSourceConfig::Electrum { server_url } => Self {
				source_type: ChainSourceType::Electrum,
				server_url: server_url.clone(),
				..Default::default()
			},
			ChainSourceConfig::Esplora { server_url } => Self {
				source_type: ChainSourceType::Esplora,
				server_url: server_url.clone(),
				..Default::default()
			},
		}
	}

	pub fn to_config(&self) -> ChainSourceConfig {
		match self.source_type {
			ChainSourceType::None => ChainSourceConfig::None,
			ChainSourceType::Bitcoind => ChainSourceConfig::Bitcoind {
				rpc_address: self.btc_rpc_address.clone(),
				rpc_user: self.btc_rpc_user.clone(),
				rpc_password: self.btc_rpc_password.clone(),
			},
			ChainSourceType::Electrum => {
				ChainSourceConfig::Electrum { server_url: self.server_url.clone() }
			},
			ChainSourceType::Esplora => {
				ChainSourceConfig::Esplora { server_url: self.server_url.clone() }
			},
		}
	}
}

#[derive(Default, Clone)]
pub struct EditStableChannelForm {
	pub channel_id: String,
	pub expected_usd: String,
	pub note: String,
}

#[derive(Clone)]
pub struct ChannelLedgerForm {
	pub identifier: String,
	pub category: String,
	pub status: String,
	pub completeness: String,
    pub newest_first: bool,
    pub show_technical: bool,
}

impl Default for ChannelLedgerForm {
    fn default() -> Self {
        Self {
            identifier: String::new(),
            category: String::new(),
            status: String::new(),
            completeness: String::new(),
            newest_first: true,
            show_technical: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChannelLedgerRequestKey {
    pub identifier: String,
    pub category: String,
    pub status: String,
    pub completeness: String,
    pub show_technical: bool,
}

impl From<&ChannelLedgerForm> for ChannelLedgerRequestKey {
    fn from(form: &ChannelLedgerForm) -> Self {
        Self {
            identifier: form.identifier.trim().to_owned(),
            category: form.category.clone(),
            status: form.status.clone(),
            completeness: form.completeness.clone(),
            show_technical: form.show_technical,
        }
    }
}

/// The stability payment the release dialog is about, and how the history describes it.
#[derive(Default, Clone)]
pub struct ReleaseStabilityPaymentForm {
	pub payment_id: String,
	pub summary: String,
	/// The answer waiting for confirmation (true = arrived), set once the daemon has returned the channel's figures for it.
	pub confirming: Option<bool>,
	/// The figures and consequence the daemon returned for that answer.
	pub notice: String,
}

/// What an operator decides about one balance-check cut.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CutChoice {
	/// The cut was the user's spend: it stands, and nothing moves.
	Spend,
	/// It was not a spend: it goes back to stable out of the user's own balance.
	NotASpend,
}

impl CutChoice {
	/// The choice as the daemon spells it.
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Spend => "spend",
			Self::NotASpend => "not_a_spend",
		}
	}
}

/// The daemon's figures for a review it stored.
#[derive(Clone, Debug, PartialEq)]
pub struct CutReviewResult {
	pub choice: CutChoice,
	pub given_back_sats: u64,
	pub given_back_usd: f64,
	/// The channel's target and backing after the review.
	pub new_expected_usd: f64,
	pub new_backing_sats: u64,
}

/// The channel whose open cuts the review dialog lists, the cut and choice picked there, and the daemon's last answer.
#[derive(Default, Clone, PartialEq)]
pub struct ReviewStableCutForm {
	pub user_channel_id: String,
	/// The user's node id.
	pub user: String,
	/// The cut under review; None while the dialog lists the channel's cuts.
	pub cut_id: Option<u64>,
	/// None until the operator picks one.
	pub choice: Option<CutChoice>,
	pub reason: String,
	/// Why the last review of this cut changed nothing.
	pub notice: Option<String>,
	/// What the daemon answered once it stored the review of this cut.
	pub result: Option<CutReviewResult>,
}

impl ReviewStableCutForm {
	/// Open one of the channel's cuts, with nothing picked, typed or answered yet.
	pub fn open_cut(&mut self, cut_id: u64) {
		self.back_to_list();
		self.cut_id = Some(cut_id);
	}

	/// Back to the channel's list of cuts.
	pub fn back_to_list(&mut self) {
		*self = Self { user_channel_id: std::mem::take(&mut self.user_channel_id), user: std::mem::take(&mut self.user), ..Default::default() };
	}

	/// Pick a choice; a refusal of the last try no longer applies.
	pub fn choose(&mut self, choice: CutChoice) {
		self.choice = Some(choice);
		self.notice = None;
	}
}

/// The rejected trade fee the refund dialog is about to send back.
#[derive(Default, Clone)]
pub struct RefundTradeFeeForm {
	pub trade_payment_id: String,
	pub amount_msat: u64,
	pub node_id: String,
}

/// A token just created: its hex is shown once and never logged (no Debug).
#[derive(Clone)]
pub struct CreatedToken {
	pub name: String,
	pub hex: String,
}

/// The token the revoke dialog is about.
#[derive(Default, Clone)]
pub struct RevokeTokenForm {
	pub id: String,
	pub name: String,
	pub is_you: bool,
	pub is_gui_token: bool,
}

/// When a new token stops working.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Expiry {
	#[default]
	Never,
	/// This many days after the token is made.
	Days(u32),
	/// A local day from the calendar (none until one is picked) and a time on it.
	At { day: Option<chrono::NaiveDate>, hour: u32, minute: u32 },
}

/// The Access page: the create form, the token just made, and the revoke target.
#[derive(Default, Clone)]
pub struct AccessForm {
	pub name: String,
	pub preset: String,
	pub permissions: Vec<String>,
	pub expiry: Expiry,
	/// First day of the month the calendar shows.
	pub calendar_month: Option<chrono::NaiveDate>,
	pub created: Option<CreatedToken>,
	pub revoke: RevokeTokenForm,
}

#[derive(Default, Clone)]
pub struct Forms {
	pub open_channel: OpenChannelForm,
	pub bolt11_receive: Bolt11ReceiveForm,
	pub edit_stable_channel: EditStableChannelForm,
	pub bolt11_send: Bolt11SendForm,
	pub bolt12_receive: Bolt12ReceiveForm,
	pub bolt12_send: Bolt12SendForm,
	pub onchain_send: OnchainSendForm,
	pub splice_in: SpliceForm,
	pub splice_out: SpliceForm,
	pub update_channel_config: UpdateChannelConfigForm,
	pub close_channel: CloseChannelForm,
	pub connect_peer: ConnectPeerForm,
	pub spontaneous_send: SpontaneousSendForm,
	pub sign_message: SignMessageForm,
	pub verify_signature: VerifySignatureForm,
	pub graph_get_channel: GraphGetChannelForm,
	pub graph_get_node: GraphGetNodeForm,
	pub ldk_log: LogForm,
	pub audit_log: LogForm,
	pub channel_ledger: ChannelLedgerForm,
	pub chain_source: ChainSourceForm,
	pub refund_trade_fee: RefundTradeFeeForm,
	pub release_stability_payment: ReleaseStabilityPaymentForm,
	pub review_stable_cut: ReviewStableCutForm,
	pub access: AccessForm,
}

#[derive(Clone, PartialEq, Debug)]
pub struct StatusMessage {
	pub text: String,
	pub is_error: bool,
	/// Distinguishes consecutive identical messages so the toast timer restarts.
	pub id: u64,
	/// The side of the app it is about.
	pub side: Side,
}

/// Most messages of one side at once.
const MAX_TOASTS: usize = 3;

/// Adds a message. A repeated one moves to the end, and a success makes room before an unread error does.
pub fn push_toast(toasts: &mut Vec<StatusMessage>, message: StatusMessage) {
	let side = message.side;
	toasts.retain(|old| (&old.text, old.side) != (&message.text, side));
	toasts.push(message);
	while toasts.iter().filter(|old| old.side == side).count() > MAX_TOASTS {
		let oldest = |any: bool| toasts.iter().position(|old| old.side == side && (any || !old.is_error));
		let Some(leaves) = oldest(false).or_else(|| oldest(true)) else { break };
		toasts.remove(leaves);
	}
}

#[derive(Clone, Copy, PartialEq, Default)]
pub enum LightningTab {
	#[default]
	Bolt11Send,
	Bolt11Receive,
	Bolt12Send,
	Bolt12Receive,
	SpontaneousSend,
}

#[derive(Clone, Copy, PartialEq, Default)]
pub enum OnchainTab {
	#[default]
	Send,
	Receive,
	History,
}

#[derive(Clone, Copy, PartialEq, Default)]
pub enum LogsTab {
	#[default]
	Audit,
	ChannelLedger,
	Ldk,
}

/// Connection settings and the live client.
#[derive(Clone, Default)]
pub struct Connection {
	pub server_url: String,
	/// LDK Server token (hex) the GUI logs in with.
	pub token: String,
	pub tls_cert_path: String,
	pub status: ConnectionStatus,
	pub client: Option<Arc<LspRestClient>>,
	pub config_file_path: Option<String>,
	/// The certificate of a remembered login, used while no file is named.
	pub cert_pem: String,
	/// Keep the login on this computer once it works.
	pub remember: bool,
	/// A login is kept on this computer. It may be another one than the fields hold.
	pub saved: bool,
	/// Address, token and certificate of that login as this session knows them.
	pub kept: Option<[String; 3]>,
	/// The LSP refused the token, so only the user can sign in again.
	pub refused: bool,
	/// The message that says why there is no login.
	pub told: Option<u64>,
	/// Logins in a row that got no answer, and when the app tries the next one by itself.
	pub failures: u32,
	pub retry_at: Option<u64>,
	/// Address and certificate of the LSP the token belongs to. None for one that was only typed.
	pub token_lsp: Option<[String; 2]>,
	pub network: String,
	pub chain_source: ChainSourceConfig,
	/// Token name and permissions for tests, which have no daemon to log in to.
	#[cfg(test)]
	pub test_session: Option<(String, Vec<String>)>,
}

impl Connection {
	pub fn new() -> Self {
		Self { server_url: "localhost:3002".into(), remember: true, ..Default::default() }
	}

	pub fn login_fields(&self) -> [String; 3] {
		[&self.server_url, &self.token, &self.tls_cert_path].map(Clone::clone)
	}

	/// The fields hold the login that is kept on this computer.
	#[cfg(not(target_arch = "wasm32"))]
	pub fn mark_kept(&mut self) {
		self.kept_as(self.login_fields());
		self.own_token();
	}

	/// This login is kept now. The fields may have changed since it worked.
	#[cfg(not(target_arch = "wasm32"))]
	pub fn kept_as(&mut self, fields: [String; 3]) {
		(self.saved, self.kept) = (true, Some(fields));
	}

	/// No login is kept on this computer any more.
	#[cfg(not(target_arch = "wasm32"))]
	pub fn not_kept(&mut self) {
		(self.saved, self.kept) = (false, None);
	}

	/// False once the user has changed a field, so nothing is overwritten or tried behind their back.
	pub fn is_kept(&self) -> bool {
		self.saved && self.kept == Some(self.login_fields())
	}

	fn lsp(&self) -> [String; 2] {
		[&self.server_url, &self.tls_cert_path].map(Clone::clone)
	}

	pub fn type_token(&mut self, token: String) {
		(self.token, self.token_lsp) = (token, None);
	}

	/// The token was saved for the LSP in the fields, came with its config or was accepted by it.
	pub fn own_token(&mut self) {
		self.token_lsp = (!self.token.is_empty()).then(|| self.lsp());
	}

	/// For every change of the address or the certificate. A token is never offered to another LSP, and the remembered one comes back with its own.
	pub fn check_token(&mut self) {
		if self.token_lsp.as_ref().is_some_and(|lsp| *lsp != self.lsp()) {
			self.type_token(String::new());
		}
		if let Some([address, token, certificate]) = self.kept.clone().filter(|_| self.saved && self.token.is_empty()) {
			if [address, certificate] == self.lsp() {
				self.token = token;
				self.own_token();
			}
		}
	}

	/// An LSP took the login `used`. False when the fields hold another one by now.
	pub fn accepted(&mut self, used: &[String; 3]) -> bool {
		if self.token == used[1] {
			self.token_lsp = Some([used[0].clone(), used[2].clone()]);
			self.check_token();
		}
		self.login_fields() == *used
	}

	/// Permissions of the logged-in token, from its last Login or WhoAmI; none without a session.
	pub fn permissions(&self) -> Vec<String> {
		#[cfg(test)]
		if let Some((_, permissions)) = &self.test_session {
			return permissions.clone();
		}
		self.client.as_ref().map(|c| c.permissions()).unwrap_or_default()
	}

	/// Name of the logged-in token.
	pub fn token_name(&self) -> String {
		#[cfg(test)]
		if let Some((name, _)) = &self.test_session {
			return name.clone();
		}
		self.client.as_ref().map(|c| c.token_name()).unwrap_or_default()
	}
}

#[cfg(test)]
impl Connection {
	/// A connected session with this token name and permissions, without a daemon.
	pub fn signed_in(name: &str, permissions: &[&str]) -> Self {
		let mut conn = Self::new();
		conn.status = ConnectionStatus::Connected;
		conn.test_session = Some((name.to_string(), permissions.iter().map(|p| p.to_string()).collect()));
		conn
	}
}

/// Permissions that move money, change channels or peers, manage tokens or sign as the node; a session with none is read-only.
pub const WRITE_PERMISSIONS: [&str; 8] = [
	"payments:send",
	"onchain:send",
	"channels:manage",
	"channels:force_close",
	"peers:manage",
	"macaroons:manage",
	"messages:sign",
	"admin",
];

/// True when the session holds none of [`WRITE_PERMISSIONS`].
pub fn is_read_only(permissions: &[String]) -> bool {
	!permissions.iter().any(|p| WRITE_PERMISSIONS.contains(&p.as_str()))
}

/// Whether a session with `permissions` may call `route`; Login and routes missing from the table never are.
pub fn route_allowed(permissions: &[String], route: &str) -> bool {
	match required(route) {
		Some(Requirement::Permission(permission)) => allows(permissions, permission),
		Some(Requirement::AnySession) => true,
		Some(Requirement::NoSession) | None => false,
	}
}

/// The permission `route` needs, for the "needs …" notice (every GUI route has one; see the tests).
pub fn permission_for(route: &str) -> &'static str {
	match required(route) {
		Some(Requirement::Permission(permission)) => permission,
		_ => "admin",
	}
}

#[derive(Clone, Copy, PartialEq, Default)]
pub struct Nav {
	pub active_tab: ActiveTab,
	pub lightning_tab: LightningTab,
	pub onchain_tab: OnchainTab,
	pub logs_tab: LogsTab,
}

/// Cached daemon responses.
#[derive(Clone, Default)]
pub struct Data {
	pub tokens: Option<ListTokensResponse>,
	pub node_info: Option<GetNodeInfoResponse>,
	pub balances: Option<GetBalancesResponse>,
	pub channels: Option<ListChannelsResponse>,
	pub payments: Option<ListPaymentsResponse>,
	pub payments_page_token: Option<String>,
	pub peers: Option<ListPeersResponse>,
	pub forwarded_payments: Option<ListForwardedPaymentsResponse>,
	pub forwarded_payments_page_token: Option<String>,
	pub payment_details: Option<GetPaymentDetailsResponse>,
	pub stable_channels: Option<ListStableChannelsResponse>,
	/// Balance-check cuts no operator has reviewed, with what a review of each would do now; None until the daemon answered.
	pub open_stable_cuts: Option<ListOpenStableCutsResponse>,
	/// Every channel's queued LSP splice-in and where it got to; None until the daemon answered.
	pub queued_splices: Option<ListQueuedSplicesResponse>,
	/// payment_id (hex) -> settlement classification, fetched alongside payments.
	pub settlement_kinds: Option<HashMap<String, SettlementKind>>,
	pub ldk_log: Option<LogResponse>,
	pub audit_log: Option<LogResponse>,
	pub channel_ledger: Option<ListChannelLedgerEventsResponse>,
	pub channel_ledger_cursor: Option<String>,
	pub graph_channels: Option<GraphListChannelsResponse>,
	pub graph_channel_detail: Option<GraphGetChannelResponse>,
	pub graph_nodes: Option<GraphListNodesResponse>,
	pub graph_node_detail: Option<GraphGetNodeResponse>,
	/// Payments pages currently loaded (auto-refresh only replaces a single first page).
	pub payments_pages: usize,
	/// Pages fetched so far by an in-flight "Load all".
	pub payments_load_all_progress: Option<usize>,
	/// node_id -> gossip alias (None when the node has no public announcement).
	pub aliases: HashMap<String, Option<String>>,
	pub alias_queue: Vec<String>,
	/// Unix seconds of each operation's last successful response.
	pub fetched_at: HashMap<Op, u64>,
	pub revenue: Option<GetRevenueResponse>,
	/// Revenue activity rows loaded so far (first page plus "Load more").
	pub revenue_items: Vec<RevenueItem>,
	pub revenue_cursor: Option<String>,
	pub revenue_pages: usize,
	/// Revenue of the last 7 days for the Overview tile, independent of the Revenue tab's window.
	pub revenue_week: Option<GetRevenueResponse>,
	pub revenue_week_error: Option<String>,
	/// Newest channel-state events across every channel (the Overview feed), pages so far.
	pub activity: Option<ListChannelLedgerEventsResponse>,
	pub activity_cursor: Option<String>,
	pub activity_pages: usize,
	/// Why the last feed request failed; cleared on success.
	pub activity_error: Option<String>,
	/// The daemon refused the feed (or the route is missing): stop asking until the next connect.
	pub activity_unsupported: bool,
	pub revenue_week_unsupported: bool,
}

impl Data {
	/// Gossip alias for a node, when known.
	pub fn alias(&self, node_id: &str) -> Option<String> {
		self.aliases.get(node_id).cloned().flatten()
	}
}

/// Outputs of user-initiated operations.
#[derive(Clone, Default)]
pub struct Results {
	pub onchain_address: Option<String>,
	pub generated_invoice: Option<String>,
	pub generated_offer: Option<String>,
	pub last_payment_id: Option<String>,
	pub last_txid: Option<String>,
	pub sign_result: Option<String>,
	pub verify_result: Option<bool>,
	pub export_scores_result: Option<ExportPathfindingScoresResponse>,
}

/// Column a table is sorted by, with direction (true = descending).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Sort<C> {
	pub column: C,
	pub descending: bool,
}

impl<C: PartialEq + Copy> Sort<C> {
	/// Clicking the active column flips direction; a new column starts descending.
	pub fn toggled(self, column: C) -> Self {
		if self.column == column {
			Self { column, descending: !self.descending }
		} else {
			Self { column, descending: true }
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChannelSortColumn {
	Capacity,
	Outbound,
	Inbound,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChannelStatusFilter {
	All,
	Ready,
	Usable,
	Pending,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PaymentSortColumn {
	Amount,
	Timestamp,
}

/// Log viewer controls (one per log).
#[derive(Clone, PartialEq)]
pub struct LogViewState {
	pub filter: String,
	pub wrap: bool,
	pub follow: bool,
}

impl Default for LogViewState {
	fn default() -> Self {
		Self { filter: String::new(), wrap: false, follow: true }
	}
}

/// An open Release confirmation on the Queued splice-ins card. It belongs to one call as the operator saw it: the channel, the request (`created_at`, which a re-queue changes), the call (`last_attempt_at`, which a new call or the node's answer changes) and the splice the node reported signed for it (`funding_txo`), so a tick cannot arm another row, a later call on the same channel, or a call the node signed after the operator checked it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct QueuedRelease {
	pub user_channel_id: String,
	pub created_at: i64,
	pub last_attempt_at: i64,
	pub funding_txo: String,
	pub confirmed: bool,
}

impl QueuedRelease {
	/// The confirmation for the call `row` has pending on the node, with its tick.
	pub fn for_call(row: &QueuedSpliceInfo, confirmed: bool) -> Self {
		Self {
			user_channel_id: row.user_channel_id.clone(),
			created_at: row.created_at,
			last_attempt_at: row.last_attempt_at,
			funding_txo: row.funding_txo.clone(),
			confirmed,
		}
	}

	/// Whether `row` still has this confirmation's call pending on the node. A status change or a repeat push is still the same call.
	pub fn is_for(&self, row: &QueuedSpliceInfo) -> bool {
		row.pending_on_node
			&& row.user_channel_id == self.user_channel_id
			&& row.created_at == self.created_at
			&& row.last_attempt_at == self.last_attempt_at
			&& row.funding_txo == self.funding_txo
	}
}

/// Session-only UI state that must survive tab switches (filters, sorts, confirmations).
#[derive(Clone, PartialEq)]
pub struct ViewState {
	pub channel_filter: String,
	pub channel_status: ChannelStatusFilter,
	pub channel_sort: Sort<ChannelSortColumn>,
	pub payment_filter: String,
	/// -1 = all, else matches payment.status
	pub payment_status: i32,
	/// -1 = all, else matches payment.direction
	pub payment_direction: i32,
	pub payment_sort: Sort<PaymentSortColumn>,
	pub scid_filter: String,
	pub node_filter: String,
	pub audit_view: LogViewState,
	pub ldk_view: LogViewState,
	pub force_close_confirm: bool,
	pub splice_out_confirm: bool,
	pub send_all_confirm: bool,
	/// The queued splice-in whose Release confirmation is open, if any.
	pub queued_release: Option<QueuedRelease>,
	pub config_paste_text: String,
	/// Payment type filter ("" = all).
	pub payment_type: String,
	pub revenue_window: RevenueWindow,
	/// Revenue activity category filter (empty = all).
	pub revenue_categories: Vec<String>,
	/// Stable tab also lists channels without a USD target (routing peers, bitcoin-only wallets).
	pub stable_show_unpositioned: bool,
	/// Overview activity widened from 24 h to 7 days by "Show more".
	pub activity_extended: bool,
}

impl ViewState {
	/// The row's Release: opens the confirmation for its pending call, unticked. Nothing is sent from here.
	pub fn open_release(&mut self, row: &QueuedSpliceInfo) {
		self.queued_release = Some(QueuedRelease::for_call(row, false));
	}

	/// The confirmation's tick, for the call `row` has pending now.
	pub fn tick_release(&mut self, row: &QueuedSpliceInfo, confirmed: bool) {
		self.queued_release = Some(QueuedRelease::for_call(row, confirmed));
	}

	/// "Keep waiting": closes the confirmation.
	pub fn close_release(&mut self) {
		self.queued_release = None;
	}

	/// Whether the open confirmation's call is no longer pending on the node in `rows`.
	pub fn release_outlived(&self, rows: &[QueuedSpliceInfo]) -> bool {
		self.queued_release.as_ref().is_some_and(|release| !rows.iter().any(|row| release.is_for(row)))
	}
}

impl Default for ViewState {
	fn default() -> Self {
		Self {
			channel_filter: String::new(),
			channel_status: ChannelStatusFilter::All,
			channel_sort: Sort { column: ChannelSortColumn::Capacity, descending: true },
			payment_filter: String::new(),
			payment_status: -1,
			payment_direction: -1,
			payment_sort: Sort { column: PaymentSortColumn::Timestamp, descending: true },
			scid_filter: String::new(),
			node_filter: String::new(),
			audit_view: LogViewState::default(),
			ldk_view: LogViewState::default(),
			force_close_confirm: false,
			splice_out_confirm: false,
			send_all_confirm: false,
			queued_release: None,
			config_paste_text: String::new(),
			payment_type: String::new(),
			revenue_window: RevenueWindow::default(),
			revenue_categories: Vec::new(),
			stable_show_unpositioned: false,
			activity_extended: false,
		}
	}
}

/// Every daemon operation; at most one of each runs at a time.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Op {
	NodeInfo,
	Balances,
	Channels,
	Payments,
	Peers,
	ForwardedPayments,
	PaymentDetails,
	OnchainReceive,
	OnchainSend,
	Bolt11Receive,
	Bolt11Send,
	Bolt12Receive,
	Bolt12Send,
	OpenChannel,
	CloseChannel,
	ForceCloseChannel,
	SpliceIn,
	SpliceOut,
	UpdateChannelConfig,
	ConnectPeer,
	DisconnectPeer,
	SpontaneousSend,
	SignMessage,
	VerifySignature,
	GraphListChannels,
	GraphGetChannel,
	GraphListNodes,
	GraphGetNode,
	ExportPathfindingScores,
	GetPrice,
	ListStableChannels,
	ListQueuedSplices,
	CancelQueuedSplice,
	EditStableChannel,
	ReleaseStabilityPayment,
	ListOpenStableCuts,
	ReviewStableCut,
	ListSettlementPayments,
	GetRevenue,
	RefundTradeFee,
	LdkLog,
	AuditLog,
	ChannelLedger,
	ChannelLedgerExport,
	ActivityFeed,
	RevenueWeek,
	/// Native file dialogs (config load/save, certificate browse).
	FileDialog,
	/// Background gossip alias lookups.
	Aliases,
	/// Fetching every remaining payments page.
	PaymentsAll,
	/// Exporting a table (native save dialog).
	Export,
	/// Logging in with the token (Connect).
	Login,
	ListTokens,
	CreateToken,
	RevokeToken,
}

impl Op {
	/// True when it moves money or changes a channel, a stable channel or a token: its outcome is shown even after its session ended, so it is never sent twice.
	pub fn must_report(self) -> bool {
		match self {
			Op::OnchainSend
			| Op::Bolt11Send
			| Op::Bolt12Send
			| Op::SpontaneousSend
			| Op::OpenChannel
			| Op::CloseChannel
			| Op::ForceCloseChannel
			| Op::SpliceIn
			| Op::CancelQueuedSplice
			| Op::SpliceOut
			| Op::UpdateChannelConfig
			| Op::EditStableChannel
			| Op::ReleaseStabilityPayment
			| Op::ReviewStableCut
			| Op::RefundTradeFee
			| Op::CreateToken
			| Op::RevokeToken => true,
			Op::NodeInfo
			| Op::Balances
			| Op::Channels
			| Op::Payments
			| Op::Peers
			| Op::ForwardedPayments
			| Op::PaymentDetails
			| Op::OnchainReceive
			| Op::Bolt11Receive
			| Op::Bolt12Receive
			| Op::ConnectPeer
			| Op::DisconnectPeer
			| Op::SignMessage
			| Op::VerifySignature
			| Op::GraphListChannels
			| Op::GraphGetChannel
			| Op::GraphListNodes
			| Op::GraphGetNode
			| Op::ExportPathfindingScores
			| Op::GetPrice
			| Op::ListStableChannels
			| Op::ListQueuedSplices
			| Op::ListOpenStableCuts
			| Op::ListSettlementPayments
			| Op::GetRevenue
			| Op::LdkLog
			| Op::AuditLog
			| Op::ChannelLedger
			| Op::ChannelLedgerExport
			| Op::ActivityFeed
			| Op::RevenueWeek
			| Op::FileDialog
			| Op::Aliases
			| Op::PaymentsAll
			| Op::Export
			| Op::Login
			| Op::ListTokens => false,
		}
	}
}

#[derive(Clone, Default, PartialEq)]
pub struct Pending(HashSet<Op>);

impl Pending {
	pub fn has(&self, op: Op) -> bool {
		self.0.contains(&op)
	}
	pub fn insert(&mut self, op: Op) {
		self.0.insert(op);
	}
	pub fn remove(&mut self, op: Op) {
		self.0.remove(&op);
	}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dialog {
	OpenChannel,
	CloseChannel,
	SpliceIn,
	SpliceOut,
	UpdateChannelConfig,
	ConnectPeer,
	/// Web-only paste-a-config dialog.
	#[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
	LoadConfig,
	/// Review step shown before any payment leaves the node.
	ConfirmSend(SendKind),
	/// Confirm step before a rejected trade's fee is sent back.
	RefundTradeFee,
	/// Operator's decision about a stability payment the node will not report on.
	ReleaseStabilityPayment,
	/// A channel's open balance-check cuts and the review of one; the channel and the cut are in the form.
	ReviewStableCuts,
	/// Confirm step before a token is revoked.
	RevokeToken,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SendKind {
	Bolt11,
	Bolt12,
	Keysend,
	Onchain,
}

/// Side panel with the full record behind a table row.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Drawer {
	Payment(String),
	/// Keyed by user_channel_id, which stays stable across splices.
	Channel(String),
}

/// Hover tooltip anchored at the pointer position (client coordinates).
#[derive(Clone, PartialEq)]
pub struct Tooltip {
	pub text: String,
	pub x: f64,
	pub y: f64,
}

/// App-wide reactive state, provided once at the root and read with `use_context`.
#[derive(Clone, Copy)]
pub struct AppCtx {
	pub conn: Signal<Connection>,
	pub prefs: Signal<Prefs>,
	pub nav: Signal<Nav>,
	/// Messages of both sides, the newest last.
	pub toasts: Signal<Vec<StatusMessage>>,
	/// The side on screen.
	pub open_side: Signal<Side>,
	/// What is set up on this computer.
	pub parts: Signal<Parts>,
	pub price: Signal<Option<GetPriceResponse>>,
	pub now: Signal<u64>,
	pub data: Signal<Data>,
	pub results: Signal<Results>,
	pub forms: Signal<Forms>,
	pub view: Signal<ViewState>,
	pub pending: Signal<Pending>,
	pub dialog: Signal<Option<Dialog>>,
	pub drawer: Signal<Option<Drawer>>,
	pub tooltip: Signal<Option<Tooltip>>,
	/// Bumped whenever ledger identifier/filters change; stale ledger results are dropped.
	pub ledger_gen: Signal<u64>,
	pub status_seq: Signal<u64>,
	/// Bumped by every login and every end of a session. The answer to an older login is dropped.
	pub login_seq: Signal<u64>,
	/// True when a daemon config was found at startup (native only).
	pub auto_connect: Signal<bool>,
}

impl AppCtx {
	/// Create every signal; must run inside a component (e.g. in `use_context_provider`).
	pub fn new(conn: Connection, forms: Forms, nav: Nav, prefs: Prefs, auto_connect: bool) -> Self {
		Self {
			conn: Signal::new(conn),
			prefs: Signal::new(prefs),
			nav: Signal::new(nav),
			toasts: Signal::new(Vec::new()),
			open_side: Signal::new(prefs.side),
			parts: Signal::new(Parts { wallet: false, lsp: true }),
			price: Signal::new(None),
			now: Signal::new(crate::format::now_secs()),
			data: Signal::new(Data::default()),
			results: Signal::new(Results::default()),
			forms: Signal::new(forms),
			view: Signal::new(ViewState::default()),
			pending: Signal::new(Pending::default()),
			dialog: Signal::new(None),
			drawer: Signal::new(None),
			tooltip: Signal::new(None),
			ledger_gen: Signal::new(0),
			status_seq: Signal::new(0),
			login_seq: Signal::new(0),
			auto_connect: Signal::new(auto_connect),
		}
	}

	pub fn busy(&self, op: Op) -> bool {
		self.pending.read().has(op)
	}

	/// Connection check that does not subscribe the caller to changes.
	pub fn is_connected_peek(&self) -> bool {
		matches!(self.conn.peek().status, ConnectionStatus::Connected)
	}

	pub fn is_connected(&self) -> bool {
		matches!(self.conn.read().status, ConnectionStatus::Connected)
	}

	pub fn client(&self) -> Option<Arc<LspRestClient>> {
		self.conn.peek().client.clone()
	}

	/// For components: true when connected and the token may call `route` (subscribes to connection changes).
	pub fn can(&self, route: &str) -> bool {
		let conn = self.conn.read();
		conn.status == ConnectionStatus::Connected && route_allowed(&conn.permissions(), route)
	}

	/// For actions: true when a client is logged in and its token may call `route`; a failed heartbeat does not stop it.
	pub fn may_call(&self, route: &str) -> bool {
		let conn = self.conn.peek();
		conn.client.is_some() && route_allowed(&conn.permissions(), route)
	}

	pub fn unit(&self) -> DisplayUnit {
		self.prefs.read().display_unit
	}

	pub fn price_value(&self) -> Option<f64> {
		self.price.read().as_ref().map(|p| p.price)
	}

	pub fn fmt_sats(&self, sats: u64) -> String {
		crate::format::format_amount_sats(sats, self.unit(), self.price_value())
	}

	pub fn fmt_msat(&self, msat: u64) -> String {
		crate::format::format_amount_msat(msat, self.unit(), self.price_value())
	}

	/// Parse an amount typed in the active display unit into sats.
	pub fn parse_amount_sats(&self, input: &str) -> Option<u64> {
		crate::format::parse_amount_to_sats(input, self.prefs.peek().display_unit, self.price_peek())
	}

	/// Same, scaled to msats for the Lightning APIs.
	pub fn parse_amount_msat(&self, input: &str) -> Option<u64> {
		crate::format::parse_amount_to_msat(input, self.prefs.peek().display_unit, self.price_peek())
	}

	fn price_peek(&self) -> Option<f64> {
		self.price.peek().as_ref().map(|p| p.price)
	}

	pub fn success(mut self, text: impl Into<String>) {
		self.tell(Side::Lsp, text, false);
	}

	pub fn error(mut self, text: impl Into<String>) {
		self.tell(Side::Lsp, text, true);
	}

	/// Shows a message about one side of the app.
	pub fn tell(&mut self, side: Side, text: impl Into<String>, is_error: bool) {
		let id = *self.status_seq.peek() + 1;
		self.status_seq.set(id);
		push_toast(&mut self.toasts.write(), StatusMessage { text: text.into(), is_error, id, side });
	}

	pub fn dismiss(mut self, id: u64) {
		self.toasts.write().retain(|message| message.id != id);
	}

	/// The side on screen (subscribes to changes).
	pub fn side(&self) -> Side {
		self.parts.read().shown(*self.open_side.read())
	}

	pub fn side_peek(&self) -> Side {
		self.parts.peek().shown(*self.open_side.peek())
	}

	/// Someone who runs an LSP wants to manage it here: its side opens where the login is entered.
	pub fn add_lsp(mut self) {
		self.parts.write().lsp = true;
		self.nav.write().active_tab = ActiveTab::Settings;
		self.show(Side::Lsp);
	}

	/// What the user finds when the window opens again.
	pub fn show_first(mut self) {
		let first = self.parts.peek().first();
		self.open_side.set(first);
	}

	/// The user chose this side.
	pub fn show(mut self, side: Side) {
		if *self.open_side.peek() != side {
			self.open_side.set(side);
		}
		if self.prefs.peek().side != side {
			self.prefs.write().side = side;
		}
	}
}

#[cfg(test)]
mod tests {
	use std::cell::RefCell;

	fn at(address: &str, token: &str) -> Connection {
		Connection { server_url: address.into(), token: token.into(), tls_cert_path: "a.crt".into(), ..Connection::new() }
	}

	#[test]
	fn a_token_leaves_the_form_with_its_lsp() {
		let changes: [fn(&mut Connection); 2] = [|c| c.server_url = "b:3002".into(), |c| c.tls_cert_path = "b.crt".into()];
		for change in changes {
			for (how, stays) in [("typed", true), ("accepted", false), ("loaded", false)] {
				let mut conn = at("a:3002", "");
				conn.type_token("0201".into());
				match how {
					"accepted" => assert!(conn.accepted(&conn.login_fields().clone())),
					"loaded" => conn.own_token(),
					_ => {},
				}
				conn.check_token();
				assert_eq!(conn.token, "0201", "{how}: nothing changed yet");
				change(&mut conn);
				conn.check_token();
				assert_eq!(conn.token == "0201", stays, "{how}");
			}
		}
	}

	#[test]
	fn the_remembered_token_comes_back_with_its_lsp() {
		let mut conn = at("a:3002", "0201");
		conn.mark_kept();
		conn.server_url = "b:3002".into();
		conn.check_token();
		assert_eq!(conn.token, "");
		conn.server_url = "a:3002".into();
		conn.check_token();
		assert!(conn.token == "0201" && conn.is_kept());
	}

	#[test]
	fn a_token_accepted_elsewhere_does_not_stay_for_the_next_address() {
		let mut conn = at("a:3002", "0201");
		let used = conn.login_fields();
		// The user typed another address while the login was on its way.
		conn.server_url = "b:3002".into();
		assert!(!conn.accepted(&used));
		assert_eq!(conn.token, "");
		conn.type_token("0302".into());
		assert!(!conn.accepted(&used));
		assert_eq!(conn.token, "0302", "a newer token is not touched");
	}

	#[test]
	fn three_messages_are_shown_and_errors_stay_longest() {
		let message = |id: u64, text: &str, is_error: bool| StatusMessage { id, text: text.into(), is_error, side: Side::Lsp };
		let mut toasts = Vec::new();
		let ids = |toasts: &[StatusMessage]| toasts.iter().map(|m| m.id).collect::<Vec<_>>();
		for (id, text, is_error) in [(1, "down", true), (2, "sent", false), (3, "saved", false)] {
			push_toast(&mut toasts, message(id, text, is_error));
		}
		assert_eq!(ids(&toasts), [1, 2, 3]);
		push_toast(&mut toasts, message(4, "copied", false));
		assert_eq!(ids(&toasts), [1, 3, 4], "the oldest success makes room");
		push_toast(&mut toasts, message(5, "down", true));
		assert_eq!(ids(&toasts), [3, 4, 5], "the same message is shown once");
		push_toast(&mut toasts, message(6, "refused", true));
		push_toast(&mut toasts, message(7, "expired", true));
		assert_eq!(ids(&toasts), [5, 6, 7]);
		push_toast(&mut toasts, message(8, "late", true));
		assert_eq!(ids(&toasts), [6, 7, 8], "only then the oldest error");
		for id in 9..12 {
			push_toast(&mut toasts, StatusMessage { side: Side::Wallet, ..message(id, &id.to_string(), true) });
		}
		assert_eq!(ids(&toasts), [6, 7, 8, 9, 10, 11], "one side never pushes out what the other has to say");
	}

	use sc_rest_client::ldk_server_grpc::endpoints::*;
	use sc_rest_client::ldk_server_grpc::permissions::{INVOICE_PERMISSIONS, READONLY_PERMISSIONS};
	use sc_rest_client::sc_protos::access::{required, Requirement, LOGIN_PATH, WHO_AM_I_PATH};
	use sc_rest_client::sc_protos::revenue::{GET_REVENUE_PATH, REFUND_TRADE_FEE_PATH};
	use sc_rest_client::sc_protos::stable::*;

	use super::*;

	fn owned(permissions: &[&str]) -> Vec<String> {
		permissions.iter().map(|p| p.to_string()).collect()
	}

	/// Every route the GUI calls; each must be in the shared table with a permission.
	const GUI_ROUTES: [&str; 41] = [
		GET_NODE_INFO_PATH, GET_BALANCES_PATH, LIST_CHANNELS_PATH, LIST_PAYMENTS_PATH, LIST_PEERS_PATH,
		LIST_FORWARDED_PAYMENTS_PATH, GET_PAYMENT_DETAILS_PATH, ONCHAIN_RECEIVE_PATH, ONCHAIN_SEND_PATH,
		BOLT11_RECEIVE_PATH, BOLT11_SEND_PATH, BOLT12_RECEIVE_PATH, BOLT12_SEND_PATH, OPEN_CHANNEL_PATH,
		CLOSE_CHANNEL_PATH, FORCE_CLOSE_CHANNEL_PATH, SPLICE_IN_PATH, SPLICE_OUT_PATH, UPDATE_CHANNEL_CONFIG_PATH,
		CONNECT_PEER_PATH, DISCONNECT_PEER_PATH, SPONTANEOUS_SEND_PATH, SIGN_MESSAGE_PATH, VERIFY_SIGNATURE_PATH,
		GRAPH_LIST_CHANNELS_PATH, GRAPH_GET_CHANNEL_PATH, GRAPH_LIST_NODES_PATH, GRAPH_GET_NODE_PATH,
		EXPORT_PATHFINDING_SCORES_PATH, GET_PRICE_PATH, LIST_STABLE_CHANNELS_PATH, EDIT_STABLE_CHANNEL_PATH,
		RELEASE_STABILITY_PAYMENT_PATH, LIST_SETTLEMENT_PAYMENTS_PATH, GET_REVENUE_PATH, REFUND_TRADE_FEE_PATH,
		LDK_LOG_PATH, AUDIT_LOG_PATH, LIST_CHANNEL_LEDGER_EVENTS_PATH, LIST_OPEN_STABLE_CUTS_PATH, REVIEW_STABLE_CUT_PATH,
	];

	#[test]
	fn every_route_the_gui_calls_needs_a_permission() {
		for route in GUI_ROUTES {
			assert!(matches!(required(route), Some(Requirement::Permission(_))), "{route} has no permission in the table");
			assert_eq!(Some(Requirement::Permission(permission_for(route))), required(route));
		}
	}

	#[test]
	fn cuts_are_listed_with_channels_read_and_reviewed_with_channels_manage() {
		assert_eq!(permission_for(LIST_OPEN_STABLE_CUTS_PATH), "channels:read");
		assert_eq!(permission_for(REVIEW_STABLE_CUT_PATH), "channels:manage");
		assert!(route_allowed(&owned(&READONLY_PERMISSIONS), LIST_OPEN_STABLE_CUTS_PATH), "a read-only token sees the cuts");
		assert!(!route_allowed(&owned(&READONLY_PERMISSIONS), REVIEW_STABLE_CUT_PATH), "and cannot review them");
		assert!(route_allowed(&owned(&["channels:manage"]), REVIEW_STABLE_CUT_PATH));
	}

	#[test]
	fn the_review_dialog_starts_each_cut_with_nothing_picked_or_typed() {
		let mut form = ReviewStableCutForm { user_channel_id: "201866329415087326954011873260549137612".into(), user: "02ab".into(), ..Default::default() };
		form.open_cut(4_117);
		form.choose(CutChoice::NotASpend);
		form.reason = "the payment failed back".into();
		form.notice = Some("refused".into());
		// Picking the other choice drops the notice about the last one, and keeps the reason.
		form.choose(CutChoice::Spend);
		assert_eq!((form.choice, form.notice.as_deref(), form.reason.as_str()), (Some(CutChoice::Spend), None, "the payment failed back"));
		// Another cut never inherits the choice, the reason or the answer of the last.
		form.result = Some(CutReviewResult { choice: CutChoice::Spend, given_back_sats: 0, given_back_usd: 0.0, new_expected_usd: 900.0, new_backing_sats: 900_000 });
		form.open_cut(4_130);
		assert_eq!((form.cut_id, form.choice, form.reason.as_str(), form.notice.as_deref(), form.result.as_ref()), (Some(4_130), None, "", None, None));
		form.choose(CutChoice::NotASpend);
		form.back_to_list();
		assert_eq!((form.cut_id, form.choice), (None, None));
		assert_eq!((form.user_channel_id.as_str(), form.user.as_str()), ("201866329415087326954011873260549137612", "02ab"), "the list stays on its channel");
		assert_eq!((CutChoice::Spend.as_str(), CutChoice::NotASpend.as_str()), ("spend", "not_a_spend"), "the daemon's two words");
	}

	#[test]
	fn a_route_needs_its_permission_or_admin() {
		assert!(route_allowed(&owned(&["payments:read"]), LIST_PAYMENTS_PATH));
		assert!(!route_allowed(&owned(&["node:read"]), LIST_PAYMENTS_PATH));
		assert!(route_allowed(&owned(&["admin"]), BOLT11_SEND_PATH));
		assert!(route_allowed(&owned(&[]), WHO_AM_I_PATH), "any session may ask who it is");
		assert!(!route_allowed(&owned(&["admin"]), LOGIN_PATH), "Login is never a session call");
		assert!(!route_allowed(&owned(&["admin"]), "NoSuchRoute"), "a route missing from the table is refused");
	}

	#[test]
	fn read_only_means_no_permission_that_moves_money_or_changes_channels() {
		assert!(is_read_only(&owned(&READONLY_PERMISSIONS)));
		assert!(is_read_only(&owned(&INVOICE_PERMISSIONS)), "receiving moves nothing out");
		let writes = [
			"payments:send",
			"onchain:send",
			"channels:manage",
			"channels:force_close",
			"peers:manage",
			"macaroons:manage",
			"messages:sign",
			"admin",
		];
		for write in writes {
			assert!(!is_read_only(&owned(&["node:read", write])), "{write} is a write permission");
		}
	}

	thread_local! {
		static SEEN: RefCell<Vec<bool>> = const { RefCell::new(Vec::new()) };
	}

	#[component]
	fn CanProbe(status: ConnectionStatus) -> Element {
		let ctx = use_context_provider(|| {
			let mut conn = Connection::signed_in("t", &["payments:read"]);
			conn.status = status.clone();
			AppCtx::new(conn, Forms::default(), Nav::default(), Prefs::default(), false)
		});
		SEEN.with(|s| *s.borrow_mut() = vec![ctx.can(LIST_PAYMENTS_PATH), ctx.can(GET_NODE_INFO_PATH), ctx.can(WHO_AM_I_PATH)]);
		rsx! {}
	}

	fn can_while(status: ConnectionStatus) -> Vec<bool> {
		let mut dom = VirtualDom::new_with_props(CanProbe, CanProbeProps { status });
		dom.rebuild_in_place();
		SEEN.with(|s| s.borrow().clone())
	}

	#[test]
	fn can_follows_the_permissions_only_while_connected() {
		assert_eq!(can_while(ConnectionStatus::Connected), vec![true, false, true]);
		assert_eq!(can_while(ConnectionStatus::Error("LSP unreachable".into())), vec![false, false, false]);
		assert_eq!(can_while(ConnectionStatus::Disconnected), vec![false, false, false]);
	}
}
