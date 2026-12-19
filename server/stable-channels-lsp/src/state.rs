//! Shared application state injected into every axum handler.

use std::path::PathBuf;
use std::sync::Arc;

use stable_channels::db::Database;
use tokio::sync::Mutex;

use crate::push::PushService;
use crate::stable_manager::StableChannelManager;

#[derive(Clone)]
pub struct AppState {
    /// gRPC client for LDK Server; every call gives up after `LDK_CALL_TIMEOUT`.
    pub ldk_server: Arc<crate::ldk_client::LdkClient>,
    /// Asks LDK Server about GUI tokens.
    pub tokens: Arc<dyn crate::access::tokens::TokenAuthority>,
    /// GUI sessions and the daemon's own token id; empty until LDK Server first answers about that token.
    pub access: Arc<std::sync::OnceLock<crate::access::Access>>,
    /// The id of the token in gui.macaroon, so ListTokens can tag it and RevokeToken can replace it.
    pub gui_token_id: Arc<Mutex<Option<String>>>,
    /// SC daemon's data directory (audit log, sqlite, etc.).
    pub data_dir: PathBuf,
    /// Network name, e.g. "regtest" / "bitcoin".
    pub network: String,
    /// sqlite handle to the SC daemon's stable channels database.
    pub db: Arc<Database>,
    /// Push notification service. Wrapped in a tokio mutex because `notify` mutates the cooldown map.
    pub push: Arc<Mutex<PushService>>,
    /// Wallet push registrations, stored only for nodes with a channel; kept apart from `push` so registrations and the tick never wait on a send.
    pub push_registrations: Arc<crate::push::registrations::Registrations>,
    /// Optional emails wallets shared, keyed by node id; None when emails.db could not be opened.
    pub emails: Option<Arc<crate::emails::Emails>>,
    /// In-memory + sqlite-backed stable channel manager.
    pub stable_manager: Arc<Mutex<StableChannelManager>>,
    /// Offline IP-to-country lookup for stable counterparties' connection history.
    pub geoip: Arc<dyn crate::geoip::CountryLookup>,
    /// Whether stable users' IPs are recorded at all, and how long a sighting is kept (seconds).
    pub geoip_record_ips: bool,
    pub geoip_retention_secs: i64,
    /// Revenue snapshot rebuilt off the request path.
    pub revenue: Arc<crate::revenue::RevenueStore>,
    /// State of the unauthenticated /api/funding-outpoints route: the LSP's node id, a channel list cache, per-node budgets.
    pub funding_outpoints: Arc<crate::handlers::funding_outpoints::RouteState>,
    /// LDK Server's log file path, resolved at daemon startup. None if not configured.
    pub ldk_log_file: Option<PathBuf>,
    /// Compatibility field: durable stream-gap boundary loaded at startup, NOT newest ledger
    /// activity. The event loop reloads the authoritative checkpoint (fixtures may leave None).
    #[allow(dead_code)]
    pub last_event_before_start_ms: Option<i64>,
    /// Set on SIGTERM or SIGINT; loops end at their next idle wait and start no new event, tick or send.
    pub shutdown: crate::shutdown::Shutdown,
}
