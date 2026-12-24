mod access;
mod auth;
mod backfill;
mod books;
mod channel_audit;
mod channel_close;
mod config;
mod emails;
mod event_inbox;
mod event_loop;
mod fixed_window;
mod geoip;
mod handlers;
mod ldk_client;
mod listener;
pub mod messages;
mod observability;
mod price_task;
mod payment_filter;
mod push;
mod queued_splice;
mod record_limits;
mod revenue;
mod secret_file;
mod shutdown;
mod stability_tick;
mod stable_manager;
mod state;
mod tls;
mod trade_response_retry;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use axum::routing::{post, MethodRouter};
use axum::Router;
use clap::Parser;
use ldk_server_client::client::LdkServerClient;
use ldk_server_client::config as ldk_config;
use ldk_server_client::ldk_server_grpc::api::GetPermissionsRequest;
use sc_protos::access::{
    CREATE_TOKEN_PATH, LIST_TOKENS_PATH, LOGIN_PATH, LOGOUT_PATH, REVOKE_TOKEN_PATH, WHO_AM_I_PATH,
};
use sc_protos::revenue::{GET_REVENUE_PATH, REFUND_TRADE_FEE_PATH};
use sc_protos::stable::{
    AUDIT_LOG_PATH, CANCEL_QUEUED_SPLICE_PATH, EDIT_STABLE_CHANNEL_PATH, GET_PRICE_PATH,
    LDK_LOG_PATH, LIST_CHANNEL_LEDGER_EVENTS_PATH, LIST_OPEN_STABLE_CUTS_PATH, LIST_QUEUED_SPLICES_PATH,
    LIST_SETTLEMENT_PAYMENTS_PATH, LIST_STABLE_CHANNELS_PATH, QUEUE_SPLICE_IN_PATH,
    REGISTER_PUSH_PATH, RELEASE_STABILITY_PAYMENT_PATH, REVIEW_STABLE_CUT_PATH,
};
use ldk_server_client::ldk_server_grpc::endpoints::{
    BOLT11_RECEIVE_PATH, BOLT11_SEND_PATH, BOLT12_RECEIVE_PATH, BOLT12_SEND_PATH,
    CLOSE_CHANNEL_PATH, CONNECT_PEER_PATH, DISCONNECT_PEER_PATH, EXPORT_PATHFINDING_SCORES_PATH,
    FORCE_CLOSE_CHANNEL_PATH, GET_BALANCES_PATH, GET_NODE_INFO_PATH, GET_PAYMENT_DETAILS_PATH,
    GRAPH_GET_CHANNEL_PATH, GRAPH_GET_NODE_PATH, GRAPH_LIST_CHANNELS_PATH, GRAPH_LIST_NODES_PATH,
    LIST_CHANNELS_PATH, LIST_FORWARDED_PAYMENTS_PATH, LIST_PAYMENTS_PATH, LIST_PEERS_PATH, ONCHAIN_RECEIVE_PATH,
    ONCHAIN_SEND_PATH, OPEN_CHANNEL_PATH, SIGN_MESSAGE_PATH, SPLICE_IN_PATH, SPLICE_OUT_PATH,
    SPONTANEOUS_SEND_PATH, UPDATE_CHANNEL_CONFIG_PATH, VERIFY_SIGNATURE_PATH,
};
use stable_channels::audit::{set_audit_ledger, set_audit_log_path};
use stable_channels::db::Database;
use tower_http::trace::TraceLayer;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::Config;
use crate::state::AppState;

/// Longest wait between startup attempts to load the channel list, or to learn the daemon's own token.
const STARTUP_RECONCILE_MAX_RETRY_SECS: u64 = 60;

#[derive(Parser, Debug)]
#[command(name = "stable-channels-lsp", about = "Stable Channels LSP daemon")]
struct Cli {
    /// Path to the SC daemon's config.toml.
    config: PathBuf,
}

#[tokio::main]
async fn main() -> Result<()> {
    let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();

    let cli = Cli::parse();

    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cfg = Config::load(&cli.config).map_err(|e| anyhow::anyhow!(e))?;
    info!("loaded config from {}", cli.config.display());

    let data_dir = PathBuf::from(&cfg.storage.disk.dir_path);
    let network_dir = data_dir.join(&cfg.node.network);
    secret_file::create_private_dir_all(&network_dir)
        .with_context(|| format!("Failed to create network dir {}", network_dir.display()))?;

    let tls_opts = tls::TlsConfig { cert_path: None, key_path: None, hosts: cfg.tls.hosts.clone() };
    let tls_config = tls::get_or_generate_tls_config(Some(tls_opts), &cfg.storage.disk.dir_path)
        .map_err(|e| anyhow::anyhow!(e))?;

    if let Some(path) = old_api_key_file(&cfg) {
        info!(
            "{} is no longer used: the GUI logs in with an LDK Server token; the file can be deleted",
            path.display()
        );
    }

    set_audit_log_path(
        cfg.audit_log_path()
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("audit_log_path is not valid UTF-8"))?,
    );

    let (ldk_server, ldk_endpoint) = build_ldk_server_client(&cfg)?;
    info!("LDK Server gRPC endpoint: {}", ldk_endpoint.base_url);

    let ldk_log_file = cfg.resolve_ldk_log_file();
    match &ldk_log_file {
        Some(p) => info!("LDK Server log file path: {}", p.display()),
        None => info!("LDK Server log file path not configured; /LdkLog will return empty"),
    }

    let db = Database::open(&data_dir).map_err(|e| anyhow::anyhow!("DB open failed: {}", e))?;
    match db.import_legacy_audit_log(&cfg.audit_log_path()) {
        Ok(import) => info!(
            "channel ledger legacy import: imported={}, skipped={}, operational={}, already_imported={}",
            import.imported, import.skipped, import.operational, import.already_imported
        ),
        Err(error) => warn!(
            "channel ledger legacy import skipped after error; continuing with SQLite ledger: {}",
            error
        ),
    }
    set_audit_ledger(db.clone());
    // Persist the restart gap before any stream/reconciliation tasks start. Audit traffic is not
    // evidence of stream health; a failed checkpoint must not silently invent startup coverage.
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
    let last_event_before_start_ms = Some(db.begin_event_stream_gap(now_ms)
        .context("failed to persist event-stream startup gap")?.0);
    let channel_count = db
        .load_all_channels()
        .map_err(|e| anyhow::anyhow!("load_all_channels failed: {}", e))?
        .len();
    info!("loaded {} stable channel records from sqlite", channel_count);
    let db_arc = Arc::new(db);

    let push_cfg = cfg.push.clone().unwrap_or_default();
    let push_service = crate::push::PushService::new(&push_cfg, &data_dir);
    info!("push service initialized");

    let mut stable_manager = crate::stable_manager::StableChannelManager::new(
        Arc::clone(&db_arc),
        data_dir.clone(),
    );
    stable_manager.enforce_max_stabilization = cfg.enforce_max_stabilization;

    let ldk_server = Arc::new(ldk_client::LdkClient::new(ldk_server));
    let tokens = access::tokens::LdkTokens::new(Arc::new(ldk_endpoint), Arc::clone(&ldk_server));
    let state = AppState {
        ldk_server,
        tokens: Arc::new(tokens),
        access: Arc::default(),
        gui_token_id: Arc::default(),
        data_dir: data_dir.clone(),
        network: cfg.node.network.clone(),
        db: db_arc,
        push: Arc::new(tokio::sync::Mutex::new(push_service)),
        push_registrations: Arc::new(crate::push::registrations::Registrations::new(&data_dir)),
        emails: crate::emails::Emails::open_or_off(&data_dir),
        stable_manager: Arc::new(tokio::sync::Mutex::new(stable_manager)),
        geoip: geoip::load(cfg.geoip.country_db.as_deref()),
        geoip_record_ips: cfg.geoip.record_ips.unwrap_or(cfg.geoip.country_db.is_some()),
        geoip_retention_secs: cfg.geoip.retention_days.unwrap_or(90) as i64 * 86_400,
        revenue: Arc::new(revenue::RevenueStore::default()),
        funding_outpoints: Arc::default(),
        ldk_log_file,
        last_event_before_start_ms,
        shutdown: shutdown::Shutdown::default(),
    };
    // Listened for before any worker starts, so neither signal kills the daemon part-way through work.
    let signals = shutdown::Signals::listen().context("failed to listen for SIGTERM and SIGINT")?;

    let (price_tx, _price_rx) = tokio::sync::watch::channel(0.0_f64);
    tokio::spawn(async move {
        price_task::run(price_tx).await;
    });

    // Load the channel list from the database and the node before events, ticks or edits act on it. The books need no price, so this does not wait for one; it retries until it succeeds.
    spawn_startup_load(&state);
    // GUI logins open once LDK Server says who the daemon's token is; the REST server starts now regardless.
    tokio::spawn(open_gui_logins(state.clone()));
    let workers = spawn_workers(&state, signals.listening());

    let stopping = state.clone();
    let router = build_router(state);

    let listen_addr: std::net::SocketAddr =
        cfg.node.rest_service_address.parse().with_context(|| {
            format!(
                "Failed to parse listen address '{}'",
                cfg.node.rest_service_address
            )
        })?;

    info!("listening on https://{}", listen_addr);

    let rustls_config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls_config));
    let limited = listener::limit(axum_server::bind_rustls(listen_addr, rustls_config), listener::LIMITS);
    let (http, server) = serve_rest(limited, router, &stopping.shutdown, HEADER_READ_TIMEOUT);
    serve_until_stopped(signals, &stopping, http, server, workers).await
}

/// Serve until the REST server ends or a stop signal comes; at a signal, stop within the budget and exit the process with the stop's code, the manager lock still held.
async fn serve_until_stopped(
    mut signals: shutdown::Signals,
    state: &AppState,
    http: axum_server::Handle,
    mut server: tokio::task::JoinHandle<std::io::Result<()>>,
    mut workers: tokio::task::JoinSet<()>,
) -> Result<()> {
    let signal = tokio::select! {
        served = &mut server => {
            served.context("REST server task failed")?.context("axum_server crashed")?;
            return Ok(());
        },
        signal = signals.recv() => signal,
    };
    // `_held` keeps the manager lock until the process exits, which runs no destructors.
    let (code, _held) = stop_after_signal(signal, state, &http, served_cleanly(server), &mut workers).await;
    std::process::exit(code)
}

/// Start the startup load, which ends at the stop as the workers do; the stop waits for it only through the manager lock.
fn spawn_startup_load(state: &AppState) -> tokio::task::JoinHandle<()> {
    let state = state.clone();
    tokio::spawn(async move {
        load_channels_at_startup(&state, state.ldk_server.as_ref(), stable_channels::price_feeds::get_fresh_cached_price_no_fetch).await;
    })
}

/// Longest an HTTP/1 client may take to send a request's headers, the wait for its next request included; HTTP/2 and a connection that has sent no byte yet are under the listener's limits instead.
const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Close an HTTP/1 connection whose next request's headers don't all arrive within `limit`.
fn limit_header_reads<A>(server: &mut axum_server::Server<A>, limit: Duration) {
    server.http_builder().http1().timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(limit);
}

/// Serve the REST API on `server` under the handle the stop drains, so requests in progress finish and new ones are refused.
fn serve_rest(
    mut server: axum_server::Server<listener::Limited>,
    router: Router,
    stop: &shutdown::Shutdown,
    header_read: Duration,
) -> (axum_server::Handle, tokio::task::JoinHandle<std::io::Result<()>>) {
    limit_header_reads(&mut server, header_read);
    stop.serving_http();
    let http = axum_server::Handle::new();
    let serving = tokio::spawn(server.handle(http.clone()).serve(router.into_make_service()));
    (http, serving)
}

/// Wait for the REST server to end after the stop; false when it failed, since requests in progress may then have been cut.
async fn served_cleanly(server: tokio::task::JoinHandle<std::io::Result<()>>) -> bool {
    match server.await {
        Ok(Ok(())) => true,
        Ok(Err(error)) => {
            warn!("REST server failed while stopping: {}", error);
            false
        },
        Err(error) => {
            warn!("REST server task failed while stopping: {}", error);
            false
        },
    }
}

/// Stop after `signal`: tell every loop, drain requests, workers and the manager lock within the budget from now, log what is left, and give the exit code with the lock still held.
async fn stop_after_signal<'a>(
    signal: &str,
    state: &'a AppState,
    http: &axum_server::Handle,
    served: impl std::future::Future<Output = bool>,
    workers: &mut tokio::task::JoinSet<()>,
) -> (i32, Option<tokio::sync::MutexGuard<'a, crate::stable_manager::StableChannelManager>>) {
    let signalled = tokio::time::Instant::now();
    info!("{} received; stopping, with up to {:?} for work in progress", signal, shutdown::SHUTDOWN_BUDGET);
    state.shutdown.begin();
    let deadline = signalled + shutdown::SHUTDOWN_BUDGET;
    let (outcome, held) = shutdown::drain(deadline, http, &state.shutdown, served, workers, &state.stable_manager).await;
    // Logged first, so a supervisor's kill during the saves below can't hide why the stop ran long.
    let code = shutdown::exit_code(&outcome, signalled.elapsed());
    // Past the budget the lock is still taken if nothing holds it, so the corrections left are logged and nothing starts under it before the exit.
    let manager = &state.stable_manager;
    let mut held = held.or_else(|| manager.try_lock().ok());
    match held.as_deref_mut() {
        Some(mgr) => {
            // A book write that failed, such as a tick's backstop, gets one more try within the budget, as at an event's lock; past it the restart's backstop finds the shortfall again.
            mgr.persist_pending_book_updates_until(deadline);
            mgr.report_unfinished_at_exit();
        },
        None => warn!("exiting while work in progress still holds the manager lock, so corrections it left unsaved can't be counted"),
    }
    (code, held)
}

/// Every route behind the session layer, by name, with its handler; each name needs an entry in the permission table.
const ROUTES: &[(&str, fn() -> MethodRouter<AppState>)] = &[
    (GET_NODE_INFO_PATH, || post(handlers::proxy::get_node_info)),
    (GET_BALANCES_PATH, || post(handlers::proxy::get_balances)),
    (LIST_CHANNELS_PATH, || post(handlers::proxy::list_channels)),
    // peers
    (LIST_PEERS_PATH, || post(handlers::peers::list_peers)),
    (CONNECT_PEER_PATH, || post(handlers::peers::connect_peer)),
    (DISCONNECT_PEER_PATH, || post(handlers::peers::disconnect_peer)),
    // payments
    (LIST_PAYMENTS_PATH, || post(handlers::payments::list_payments)),
    (GET_PAYMENT_DETAILS_PATH, || post(handlers::payments::get_payment_details)),
    (LIST_FORWARDED_PAYMENTS_PATH, || post(handlers::payments::list_forwarded_payments)),
    // lightning
    (BOLT11_RECEIVE_PATH, || post(handlers::lightning::bolt11_receive)),
    (BOLT11_SEND_PATH, || post(handlers::lightning::bolt11_send)),
    (BOLT12_RECEIVE_PATH, || post(handlers::lightning::bolt12_receive)),
    (BOLT12_SEND_PATH, || post(handlers::lightning::bolt12_send)),
    (SPONTANEOUS_SEND_PATH, || post(handlers::lightning::spontaneous_send)),
    // onchain
    (ONCHAIN_RECEIVE_PATH, || post(handlers::onchain::onchain_receive)),
    (ONCHAIN_SEND_PATH, || post(handlers::onchain::onchain_send)),
    // channels
    (OPEN_CHANNEL_PATH, || post(handlers::channels::open_channel)),
    (CLOSE_CHANNEL_PATH, || post(handlers::channels::close_channel)),
    (FORCE_CLOSE_CHANNEL_PATH, || post(handlers::channels::force_close_channel)),
    (SPLICE_IN_PATH, || post(handlers::channels::splice_in)),
    (SPLICE_OUT_PATH, || post(handlers::channels::splice_out)),
    (UPDATE_CHANNEL_CONFIG_PATH, || post(handlers::channels::update_channel_config)),
    // graph
    (GRAPH_LIST_CHANNELS_PATH, || post(handlers::graph::graph_list_channels)),
    (GRAPH_GET_CHANNEL_PATH, || post(handlers::graph::graph_get_channel)),
    (GRAPH_LIST_NODES_PATH, || post(handlers::graph::graph_list_nodes)),
    (GRAPH_GET_NODE_PATH, || post(handlers::graph::graph_get_node)),
    // tools
    (SIGN_MESSAGE_PATH, || post(handlers::tools::sign_message)),
    (VERIFY_SIGNATURE_PATH, || post(handlers::tools::verify_signature)),
    (EXPORT_PATHFINDING_SCORES_PATH, || post(handlers::tools::export_pathfinding_scores)),
    // SC-specific
    (GET_PRICE_PATH, || post(handlers::price::get_price)),
    (LIST_STABLE_CHANNELS_PATH, || post(handlers::stable_channels::list_stable_channels)),
    (EDIT_STABLE_CHANNEL_PATH, || post(handlers::stable_channels::edit_stable_channel)),
    (RELEASE_STABILITY_PAYMENT_PATH, || post(handlers::stable_channels::release_stability_payment)),
    (LIST_OPEN_STABLE_CUTS_PATH, || post(handlers::stable_channels::list_open_stable_cuts)),
    (REVIEW_STABLE_CUT_PATH, || post(handlers::stable_channels::review_stable_cut)),
    (REGISTER_PUSH_PATH, || post(handlers::register_push::register_push)),
    (AUDIT_LOG_PATH, || post(handlers::audit_log::audit_log)),
    (LIST_CHANNEL_LEDGER_EVENTS_PATH, || post(handlers::channel_ledger::list_channel_ledger_events)),
    (LDK_LOG_PATH, || post(handlers::ldk_log::ldk_log)),
    (LIST_SETTLEMENT_PAYMENTS_PATH, || post(handlers::stable_channels::list_settlement_payments)),
    (GET_REVENUE_PATH, || post(handlers::revenue::get_revenue)),
    (REFUND_TRADE_FEE_PATH, || post(handlers::revenue::refund_trade_fee)),
    (QUEUE_SPLICE_IN_PATH, || post(handlers::queued_splices::queue_splice_in)),
    (LIST_QUEUED_SPLICES_PATH, || post(handlers::queued_splices::list_queued_splices)),
    (CANCEL_QUEUED_SPLICE_PATH, || post(handlers::queued_splices::cancel_queued_splice)),
    // sessions
    (LOGOUT_PATH, || post(access::handlers::logout)),
    (WHO_AM_I_PATH, || post(access::handlers::who_am_i)),
    // tokens
    (LIST_TOKENS_PATH, || post(access::manage::list_tokens)),
    (CREATE_TOKEN_PATH, || post(access::manage::create_token)),
    (REVOKE_TOKEN_PATH, || post(access::manage::revoke_token)),
];

/// Every route the daemon serves; Login and the wallet routes, added after the session layer, are exempt from it.
fn build_router(state: AppState) -> Router {
    let mut router = Router::new();
    for (route, handler) in ROUTES {
        router = router.route(&format!("/{route}"), handler());
    }
    router
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            access::middleware::session_layer,
        ))
        // The token in Login's body is its proof, so it sits outside the session layer and caps its body itself.
        .route(&format!("/{LOGIN_PATH}"), post(access::handlers::login))
        // Legacy push registration for deployed wallets: unsigned JSON, no HMAC.
        // Registered AFTER the session layer so it is exempt from it (axum layers only
        // wrap routes added before them). Audit-flagged REGISTER_PUSH_LEGACY_*.
        .route(
            "/api/register-push",
            post(handlers::register_push::register_push_legacy),
        )
        // Restore guard for wallets: "does my node_id still have a channel?"
        // asked before a seed-only restore wipes LDK state and force-closes it.
        .route(
            "/api/channel-exists",
            post(handlers::channel_exists::channel_exists),
        )
        // A restored wallet's funding outpoints, to recover a force close; the node key signs the request.
        .route(
            "/api/funding-outpoints",
            post(handlers::funding_outpoints::funding_outpoints),
        )
        // Optional wallet email: proven by a node-key signature, not HMAC, so wallets with no channel can share one.
        .route(
            "/api/register-email",
            post(handlers::register_email::register_email),
        )
        // Defense-in-depth body cap covering every route, including the endpoints outside the session layer
        // that never reach its own capped read.
        .layer(axum::extract::DefaultBodyLimit::max(auth::MAX_AUTH_BODY_BYTES))
        // Outside every other layer and route, so no request starts once a stop is asked for, even on a connection that missed the server's notice.
        .layer(axum::middleware::from_fn_with_state(state.shutdown.clone(), shutdown::refuse_once_stopping))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}

/// The api_key file the daemon used before token logins, if it is still on disk; it is no longer read.
fn old_api_key_file(cfg: &Config) -> Option<PathBuf> {
    let path = cfg.local_api_key_path();
    std::fs::symlink_metadata(&path).is_ok().then_some(path)
}

/// Asks LDK Server about the daemon's own token until it answers, then opens GUI logins.
async fn open_gui_logins(state: AppState) {
    let mut retry = Duration::from_secs(1);
    let own = loop {
        match state.ldk_server.get_permissions(GetPermissionsRequest {}).await {
            Ok(response) => match response.macaroon {
                Some(info) => break access::tokens::TokenFacts::from(info),
                None => warn!(
                    "LDK Server's answer about the daemon's token had no details; GUI logins wait, retrying in {:?}",
                    retry
                ),
            },
            Err(error) => warn!(
                "could not ask LDK Server about the daemon's token; GUI logins wait, retrying in {:?}: {}",
                retry, error.message
            ),
        }
        tokio::time::sleep(retry).await;
        retry = (retry * 2).min(Duration::from_secs(STARTUP_RECONCILE_MAX_RETRY_SECS));
    };
    access::start(&state, own).await;
}

/// Build the gRPC client and return it together with where it connects (base URL and cert).
fn build_ldk_server_client(cfg: &Config) -> Result<(LdkServerClient, access::tokens::LdkEndpoint)> {
    let ldk_cfg_opt = if let Some(p) = &cfg.ldk_server.config_path {
        Some(ldk_config::load_config(&PathBuf::from(p)).map_err(|e| anyhow::anyhow!(e))?)
    } else {
        None
    };
    let ldk_cfg_ref = ldk_cfg_opt.as_ref();

    let base_url = if let Some(addr) = &cfg.ldk_server.grpc_address {
        addr.clone()
    } else {
        ldk_config::resolve_base_url(None, ldk_cfg_ref)
    };

    let cert_path = if let Some(p) = &cfg.ldk_server.cert_path {
        PathBuf::from(p)
    } else {
        ldk_config::resolve_cert_path(None, ldk_cfg_ref)
            .ok_or_else(|| anyhow::anyhow!("Could not resolve LDK Server TLS cert path"))?
    };
    let cert_pem = std::fs::read(&cert_path)
        .with_context(|| format!("Failed to read LDK Server cert at {}", cert_path.display()))?;

    if let Some(p) = &cfg.ldk_server.api_key_path {
        warn!(
            "[ldk_server] api_key_path = {} is ignored: LDK Server now uses macaroons (set macaroon_path, or config_path to use its admin.macaroon)",
            p
        );
    }
    let macaroon = resolve_ldk_macaroon(cfg.ldk_server.macaroon_path.as_deref(), ldk_cfg_ref)?;

    let client = LdkServerClient::new(base_url.clone(), macaroon, &cert_pem)
        .map_err(|e| anyhow::anyhow!("LdkServerClient::new failed: {}", e))?;
    Ok((client, access::tokens::LdkEndpoint { base_url, cert_pem }))
}

/// LDK Server's macaroon: the `macaroon_path` file if set, else `admin.macaroon` in LDK Server's storage dir.
fn resolve_ldk_macaroon(macaroon_path: Option<&str>, ldk_cfg: Option<&ldk_config::Config>) -> Result<String> {
    if let Some(p) = macaroon_path {
        return read_macaroon_file(std::path::Path::new(p));
    }
    let default_path = ldk_config::resolve_macaroon_path(ldk_cfg).map_err(|e| anyhow::anyhow!(e))?;
    ldk_config::resolve_macaroon(None, ldk_cfg).map_err(|e| anyhow::anyhow!(e))?.ok_or_else(|| match default_path {
        Some(path) => anyhow::anyhow!(
            "LDK Server macaroon not found at {} (start LDK Server once to create it, or set [ldk_server] macaroon_path)",
            path.display()
        ),
        None => anyhow::anyhow!("Could not locate LDK Server's macaroon; set [ldk_server] macaroon_path or config_path"),
    })
}

fn read_macaroon_file(path: &std::path::Path) -> Result<String> {
    use std::io::Read;
    // Hex doubles the size; the slack covers a trailing newline.
    let limit = ldk_server_client::macaroon::MAX_MACAROON_BYTES * 2 + 16;
    let file = std::fs::File::open(path)
        .with_context(|| format!("Failed to open LDK Server macaroon file {}", path.display()))?;
    let mut raw = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut raw)
        .with_context(|| format!("Failed to read LDK Server macaroon file {}", path.display()))?;
    if raw.len() > limit {
        anyhow::bail!("LDK Server macaroon file {} is larger than {} bytes", path.display(), limit);
    }
    let token = std::str::from_utf8(&raw)
        .map(str::trim)
        .map_err(|_| anyhow::anyhow!("LDK Server macaroon file {} is not a hex macaroon (an old api_key file?)", path.display()))?;
    ldk_server_client::macaroon::parse_reusable_macaroon(token)
        .map_err(|e| anyhow::anyhow!("Invalid LDK Server macaroon in {}: {}", path.display(), e))?;
    Ok(token.to_owned())
}

/// Start the background work once both stop signals are caught; a stop waits for what comes back, while observability and revenue only read and record, so they just end at their next wait.
fn spawn_workers(state: &AppState, _signals_caught: shutdown::Listening) -> tokio::task::JoinSet<()> {
    let mut workers = tokio::task::JoinSet::new();
    event_loop::spawn(state.clone(), &mut workers);
    stability_tick::spawn(state.clone(), &mut workers);
    queued_splice::spawn(state.clone(), &mut workers);
    observability::spawn(state.clone());
    trade_response_retry::spawn(state.clone(), &mut workers);
    revenue::spawn(state.clone());
    workers
}

/// Load the channel list, retrying until it succeeds or a stop is asked for.
async fn load_channels_at_startup(state: &AppState, ldk: &dyn crate::stable_manager::LdkServerCalls, price: fn() -> f64) {
    let mut retry = Duration::from_secs(1);
    loop {
        let peers = {
            let mut mgr = state.stable_manager.lock().await;
            // A load can send a startup SYNC, so none starts once a stop is asked for.
            if state.shutdown.is_stopping() {
                return;
            }
            if !mgr.is_hydrated() {
                mgr.reconcile_from_grpc(ldk, price()).await;
            }
            mgr.channel_peer_ids()
        };
        if peers.is_some() {
            // Registrations held since start are stored now rather than at the first tick after the load.
            crate::stability_tick::share_channel_peers(&state.push_registrations, peers);
            return;
        }
        tracing::warn!("startup reconcile failed; retrying in {:?}", retry);
        if !state.shutdown.sleep(retry).await {
            return;
        }
        retry = (retry * 2).min(Duration::from_secs(STARTUP_RECONCILE_MAX_RETRY_SECS));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use ldk_server_client::ldk_server_grpc::error::ErrorCode;
    use ldk_server_client::ldk_server_grpc::permissions::{ALL_PERMISSIONS, READONLY_PERMISSIONS};
    use prost::Message;
    use sc_protos::access::{required, session_header, LoginRequest, Requirement, WhoAmIResponse, SESSION_UNKNOWN};
    use tower::ServiceExt;

    use crate::access::testing::{
        fresh_nonce, login, offline_state, offline_state_before_logins, open_as, post, refusal, sign, signed_post,
        test_macaroon, FakeLdk,
    };

    fn config_with_storage(dir: &std::path::Path) -> Config {
        let mut cfg: Config = toml::from_str(
            r#"
            [node]
            rest_service_address = "127.0.0.1:3002"
            network = "regtest"
            [storage.disk]
            dir_path = ""
            [ldk_server]
            "#,
        )
        .unwrap();
        cfg.storage.disk.dir_path = dir.to_str().unwrap().to_owned();
        cfg
    }

    #[tokio::test]
    async fn register_email_needs_no_admin_auth_but_keeps_the_body_cap() {
        let dir = tempfile::tempdir().unwrap();
        let router = build_router(offline_state(dir.path(), &FakeLdk::new()));
        let post = |path: &str, body: Vec<u8>| {
            Request::post(path)
                .body(axum::body::Body::from(body))
                .unwrap()
        };

        let admin = router
            .clone()
            .oneshot(post("/GetNodeInfo", vec![]))
            .await
            .unwrap();
        assert_eq!(
            admin.status(),
            StatusCode::UNAUTHORIZED,
            "admin routes need a session"
        );
        // With emails.db off the handler itself answers 503, so this status proves the request got past auth to it.
        let reached = router
            .clone()
            .oneshot(post("/api/register-email", b"{}".to_vec()))
            .await
            .unwrap();
        assert_eq!(reached.status(), StatusCode::SERVICE_UNAVAILABLE);
        let oversized = router
            .clone()
            .oneshot(post(
                "/api/register-email",
                vec![b'x'; auth::MAX_AUTH_BODY_BYTES + 1],
            ))
            .await
            .unwrap();
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
        // More than one byte over: the request layer stops reading there, and the route still refuses it.
        let further = router.oneshot(post("/api/register-email", vec![b'x'; auth::MAX_AUTH_BODY_BYTES + 2])).await.unwrap();
        assert_eq!(further.status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    fn route_names() -> impl Iterator<Item = &'static str> {
        ROUTES.iter().map(|(route, _)| *route)
    }

    #[tokio::test]
    async fn admin_routes_need_a_session() {
        use bitcoin_hashes::hmac::{Hmac, HmacEngine};
        use bitcoin_hashes::{sha256, Hash, HashEngine};
        let dir = tempfile::tempdir().unwrap();
        let router = build_router(offline_state(dir.path(), &FakeLdk::new()));
        // What the old daemon accepted: HMAC over ts and body, keyed with the hex of its 32-byte api_key.
        let ts = access::unix_now();
        let mut engine: HmacEngine<sha256::Hash> = HmacEngine::new("42".repeat(32).as_bytes());
        engine.input(&ts.to_be_bytes());
        let old_header = format!("HMAC {}:{:x}", ts, Hmac::<sha256::Hash>::from_engine(engine));
        let unknown_session = session_header("00112233445566778899aabbccddeeff", ts, &fresh_nonce(), &"0".repeat(64));

        for auth in [None, Some(old_header.as_str()), Some(unknown_session.as_str())] {
            let (status, bytes) = post(&router, "/GetNodeInfo", auth, vec![]).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{auth:?}");
            assert_eq!(refusal(&bytes), (ErrorCode::AuthError, SESSION_UNKNOWN.to_string()), "{auth:?}");
        }
    }

    #[test]
    fn every_route_behind_the_session_layer_is_in_the_permission_table() {
        let routes: Vec<&str> = route_names().collect();
        assert_eq!(routes.iter().collect::<HashSet<_>>().len(), routes.len(), "a route is listed twice");
        for route in routes {
            match required(route) {
                Some(Requirement::Permission(permission)) => {
                    assert!(ALL_PERMISSIONS.contains(&permission), "{route} needs {permission}, which LDK doesn't know")
                }
                Some(Requirement::AnySession) => {}
                other => panic!("{route} is behind the session layer but the table says {other:?}"),
            }
        }
        assert!(route_names().any(|r| r == "Logout") && route_names().any(|r| r == "WhoAmI"));
        assert!(!route_names().any(|r| r == "Login"), "Login proves itself and sits outside the layer");
    }

    #[test]
    fn the_ldk_backed_rows_match_ldk_server() {
        use ldk_server_client::ldk_server_grpc::permissions::{method_authorization, MethodAuthorization};
        let proxied = [
            "GetNodeInfo", "GetBalances", "ExportPathfindingScores", "OnchainReceive", "OnchainSend",
            "Bolt11Receive", "Bolt12Receive", "Bolt11Send", "Bolt12Send", "SpontaneousSend", "SpliceOut",
            "GetPaymentDetails", "ListPayments", "ListForwardedPayments", "ListChannels", "OpenChannel",
            "UpdateChannelConfig", "CloseChannel", "SpliceIn", "ForceCloseChannel", "ListPeers", "ConnectPeer",
            "DisconnectPeer", "SignMessage", "VerifySignature", "GraphListChannels", "GraphGetChannel",
            "GraphListNodes", "GraphGetNode",
        ];
        for route in proxied {
            assert!(route_names().any(|r| r == route), "{route} is proxied but not served");
            assert!(matches!(method_authorization(route), MethodAuthorization::Permission(_)), "LDK Server has no {route}");
        }
        for route in route_names() {
            if let MethodAuthorization::Permission(permission) = method_authorization(route) {
                assert_eq!(required(route), Some(Requirement::Permission(permission)), "{route}");
            }
        }
    }

    #[tokio::test]
    async fn login_then_whoami_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let token = fake.add(1, "night-shift", &["admin"]);
        let router = build_router(offline_state(dir.path(), &fake));

        let session = login(&router, &token).await;
        assert_eq!(session.token_name, "night-shift");
        let (status, bytes) = post(&router, "/WhoAmI", Some(&sign(&session, "WhoAmI", b"")), vec![]).await;
        assert_eq!(status, StatusCode::OK, "{:?}", refusal(&bytes));
        let me = WhoAmIResponse::decode(&bytes[..]).unwrap();
        assert_eq!(me.token_id, session.token_id);
        assert_eq!((me.token_name.as_str(), me.permissions), ("night-shift", vec!["admin".to_string()]));

        let (status, _) = post(&router, "/Logout", Some(&sign(&session, "Logout", b"")), vec![]).await;
        assert_eq!(status, StatusCode::OK);
        let (status, bytes) = post(&router, "/WhoAmI", Some(&sign(&session, "WhoAmI", b"")), vec![]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(refusal(&bytes), (ErrorCode::AuthError, SESSION_UNKNOWN.to_string()), "logged out");
    }

    #[tokio::test]
    async fn a_read_only_session_is_refused_before_the_handler_runs() {
        use sc_protos::stable::EditStableChannelRequest;
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let token = fake.add(2, "auditor", &READONLY_PERMISSIONS);
        let state = offline_state(dir.path(), &fake);
        let user_channel_id = "5e1d0c4b3a29f8e7d6c5b4a392817060";
        state.db.save_channel("chan-7f3a", user_channel_id, 125.0, 0, 50_000, Some("before")).unwrap();
        let rows = |state: &AppState| format!("{:?}", state.db.load_all_channels().unwrap());
        let (rows_before, events_before) = (rows(&state), state.db.max_ledger_event_id().unwrap());
        let router = build_router(state.clone());
        let session = login(&router, &token).await;

        let edit = EditStableChannelRequest {
            channel_id: "chan-7f3a".into(),
            expected_usd: Some(1.0),
            note: Some("after".into()),
        };
        let body = edit.encode_to_vec();
        let auth = sign(&session, "EditStableChannel", &body);
        let (status, bytes) = post(&router, "/EditStableChannel", Some(&auth), body).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(refusal(&bytes), (ErrorCode::AuthError, "this token lacks channels:manage".to_string()));
        assert_eq!(rows(&state), rows_before);
        assert_eq!(state.db.max_ledger_event_id().unwrap(), events_before);
    }

    #[tokio::test]
    async fn a_signature_covers_the_route_it_was_made_for() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let token = fake.add(3, "operator", &["admin"]);
        let router = build_router(offline_state(dir.path(), &fake));
        let session = login(&router, &token).await;

        let (status, bytes) = post(&router, "/WhoAmI", Some(&sign(&session, "Logout", b"")), vec![]).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(refusal(&bytes), (ErrorCode::AuthError, "request signature does not match".to_string()));
    }

    #[tokio::test]
    async fn until_ldk_answers_about_the_daemon_token_logins_wait_and_wallet_routes_still_serve() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let token = fake.add(4, "operator", &["admin"]);
        let state = offline_state_before_logins(dir.path(), &fake);
        let router = build_router(state.clone());

        let body = LoginRequest { token: token.clone() }.encode_to_vec();
        let (status, bytes) = post(&router, "/Login", None, body).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(refusal(&bytes), (ErrorCode::InternalServerError, "Can't reach LDK Server".to_string()));
        let (status, bytes) = post(&router, "/GetNodeInfo", None, vec![]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(refusal(&bytes), (ErrorCode::AuthError, SESSION_UNKNOWN.to_string()));
        let (status, _) = post(&router, "/api/register-email", None, b"{}".to_vec()).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "the wallet route's own handler answered");

        open_as(&state, &fake, &["admin"]);
        let session = login(&router, &token).await;
        assert_eq!(session.permissions, ["admin"]);
    }

    #[tokio::test]
    async fn a_daemon_token_that_is_not_admin_caps_every_session() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let token = fake.add(5, "operator", &["admin"]);
        let state = offline_state_before_logins(dir.path(), &fake);
        open_as(&state, &fake, &["node:read", "channels:read", "macaroons:manage"]);
        let router = build_router(state);

        let session = login(&router, &token).await;

        assert_eq!(session.permissions, ["channels:read", "macaroons:manage", "node:read"]);
        let (status, bytes) = post(&router, "/OnchainSend", Some(&sign(&session, "OnchainSend", b"")), vec![]).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(refusal(&bytes), (ErrorCode::AuthError, "this token lacks onchain:send".to_string()));
    }

    #[tokio::test]
    async fn a_daemon_token_without_macaroons_manage_lets_no_one_log_in() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let token = fake.add(5, "operator", &["admin"]);
        let state = offline_state_before_logins(dir.path(), &fake);
        open_as(&state, &fake, &["node:read", "channels:read"]);
        let router = build_router(state);

        let (status, bytes) = post(&router, "/Login", None, LoginRequest { token }.encode_to_vec()).await;

        assert_eq!(status, StatusCode::UNAUTHORIZED, "LDK Server won't list tokens to this daemon token");
        let expected = (ErrorCode::AuthError, "LDK Server refused this token (wrong, revoked or expired)".to_string());
        assert_eq!(refusal(&bytes), expected);
    }

    #[tokio::test]
    async fn proxy_calls_go_out_with_the_callers_token() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let token = fake.add(6, "operator", &["admin"]);
        let router = build_router(offline_state(dir.path(), &fake));

        let (status, bytes) = signed_post(&router, &token, "GetNodeInfo", vec![]).await;

        assert_ne!(status, StatusCode::OK);
        let (_, message) = refusal(&bytes);
        // The caller's client points at localhost:2 and the daemon's at localhost:1.
        assert!(message.contains("localhost:2"), "{message}");
    }

    #[tokio::test]
    async fn splice_in_still_uses_the_daemon_token() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let token = fake.add(7, "operator", &["admin"]);
        let router = build_router(offline_state(dir.path(), &fake));
        let body = ldk_server_client::ldk_server_grpc::api::SpliceInRequest { user_channel_id: "9".into(), ..Default::default() }
            .encode_to_vec();

        let (status, bytes) = signed_post(&router, &token, "SpliceIn", body).await;

        assert_ne!(status, StatusCode::OK);
        let (_, message) = refusal(&bytes);
        assert!(message.contains("localhost:1"), "{message}");
    }

    #[tokio::test]
    async fn stable_channel_locations_need_peers_read() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        let channels_only = fake.add(8, "channels", &["channels:read"]);
        let readonly = fake.add(9, "readonly", &READONLY_PERMISSIONS);
        let mut state = offline_state(dir.path(), &fake);
        state.geoip_record_ips = true;
        let node = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798".to_string();
        state.db.record_peer_sighting(&node, "1.2.3.4", None, 10).unwrap();
        state.stable_manager.lock().await.stable_channels.push(stable_channels::types::StableChannel {
            counterparty: node.parse().unwrap(),
            ..Default::default()
        });
        let router = build_router(state);

        let locations = |bytes: &[u8]| {
            let resp = sc_protos::stable::ListStableChannelsResponse::decode(bytes).unwrap();
            assert_eq!(resp.channels.len(), 1);
            resp.channels[0].recent_locations.len()
        };
        let (status, bytes) = signed_post(&router, &channels_only, "ListStableChannels", vec![]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(locations(&bytes), 0);
        let (status, bytes) = signed_post(&router, &readonly, "ListStableChannels", vec![]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(locations(&bytes), 1);
    }

    #[tokio::test]
    async fn login_refusals_never_echo_the_token_and_the_body_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let fake = FakeLdk::new();
        fake.add(6, "operator", &["admin"]);
        let router = build_router(offline_state(dir.path(), &fake));
        let unlisted = test_macaroon(b"0f1e2d3c4b5a69788796a5b4c3d2e1f0");

        for token in ["not a token".to_string(), unlisted.clone()] {
            let body = LoginRequest { token: token.clone() }.encode_to_vec();
            let (status, bytes) = post(&router, "/Login", None, body).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED);
            let (code, message) = refusal(&bytes);
            assert_eq!(code, ErrorCode::AuthError);
            assert_eq!(message, "LDK Server refused this token (wrong, revoked or expired)");
            assert!(!message.contains(&token));
        }

        let declared = Request::post("/Login")
            .header(axum::http::header::CONTENT_LENGTH, (auth::MAX_AUTH_BODY_BYTES + 1).to_string())
            .body(Body::from(LoginRequest { token: unlisted }.encode_to_vec()))
            .unwrap();
        let response = router.clone().oneshot(declared).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let (status, _) = post(&router, "/Login", None, vec![b'x'; auth::MAX_AUTH_BODY_BYTES + 1]).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "a body over the cap is not read in full");
    }

    #[test]
    fn an_old_api_key_file_is_noted_and_left_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = config_with_storage(dir.path());
        assert_eq!(old_api_key_file(&cfg), None);

        let path = cfg.local_api_key_path();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, [0x42u8; 32]).unwrap();

        assert_eq!(old_api_key_file(&cfg), Some(path.clone()));
        assert_eq!(std::fs::read(&path).unwrap(), [0x42u8; 32]);
    }

    fn ldk_config_with_storage(dir: &std::path::Path) -> ldk_config::Config {
        let path = dir.join("ldk-server.toml");
        let text = format!(
            "[node]\nnetwork = \"regtest\"\ngrpc_service_address = \"127.0.0.1:3536\"\n[storage.disk]\ndir_path = \"{}\"\n",
            dir.display()
        );
        std::fs::write(&path, text).unwrap();
        ldk_config::load_config(&path).unwrap()
    }

    fn write_admin_macaroon(storage: &std::path::Path, contents: &str) -> PathBuf {
        let path = storage.join("regtest").join("macaroons").join("admin.macaroon");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[tokio::test]
    async fn a_config_still_naming_the_old_api_key_connects_with_ldk_servers_admin_macaroon() {
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let ldk_dir = dir.path().join("ldk");
        std::fs::create_dir_all(&ldk_dir).unwrap();
        ldk_config_with_storage(&ldk_dir);
        tls::get_or_generate_tls_config(None, ldk_dir.to_str().unwrap()).unwrap();
        write_admin_macaroon(&ldk_dir, &test_macaroon(b"admin"));
        let old_key = ldk_dir.join("regtest").join("api_key");
        std::fs::write(&old_key, [0x42u8; 32]).unwrap();
        let mut cfg = config_with_storage(&dir.path().join("sc"));
        cfg.ldk_server.config_path = Some(ldk_dir.join("ldk-server.toml").to_str().unwrap().to_owned());
        cfg.ldk_server.api_key_path = Some(old_key.to_str().unwrap().to_owned());

        let (_, endpoint) = build_ldk_server_client(&cfg).unwrap();

        assert_eq!(endpoint.base_url, "127.0.0.1:3536");
    }

    #[test]
    fn the_ldk_server_macaroon_comes_from_macaroon_path_with_its_newline_trimmed() {
        let dir = tempfile::tempdir().unwrap();
        let token = test_macaroon(b"sc-daemon");
        let path = dir.path().join("sc-daemon.macaroon");
        std::fs::write(&path, format!("{token}\n")).unwrap();

        let resolved = resolve_ldk_macaroon(Some(path.to_str().unwrap()), None).unwrap();

        assert_eq!(resolved, token);
    }

    #[test]
    fn without_macaroon_path_the_admin_macaroon_in_ldk_servers_storage_dir_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let ldk_cfg = ldk_config_with_storage(dir.path());
        let admin = test_macaroon(b"admin");
        write_admin_macaroon(dir.path(), &format!("{admin}\n"));

        assert_eq!(resolve_ldk_macaroon(None, Some(&ldk_cfg)).unwrap(), admin);

        let scoped = test_macaroon(b"scoped");
        let scoped_path = dir.path().join("scoped.macaroon");
        std::fs::write(&scoped_path, &scoped).unwrap();
        let resolved = resolve_ldk_macaroon(Some(scoped_path.to_str().unwrap()), Some(&ldk_cfg)).unwrap();
        assert_eq!(resolved, scoped, "macaroon_path wins over LDK Server's admin.macaroon");
    }

    #[test]
    fn a_missing_admin_macaroon_stops_startup_and_names_where_it_looked() {
        let dir = tempfile::tempdir().unwrap();
        let ldk_cfg = ldk_config_with_storage(dir.path());
        let expected = dir.path().join("regtest").join("macaroons").join("admin.macaroon");

        let error = resolve_ldk_macaroon(None, Some(&ldk_cfg)).unwrap_err().to_string();

        assert!(error.contains(&expected.display().to_string()), "{error}");
    }

    #[test]
    fn an_old_api_key_file_is_not_accepted_as_a_macaroon() {
        let dir = tempfile::tempdir().unwrap();
        let ldk_cfg = ldk_config_with_storage(dir.path());
        let old_key = dir.path().join("regtest").join("api_key");
        std::fs::create_dir_all(old_key.parent().unwrap()).unwrap();
        for raw in [vec![0xdeu8; 32], vec![0x42u8; 32]] {
            std::fs::write(&old_key, &raw).unwrap();

            let error = resolve_ldk_macaroon(Some(old_key.to_str().unwrap()), Some(&ldk_cfg))
                .unwrap_err()
                .to_string();

            assert!(error.contains(&old_key.display().to_string()), "{error}");
        }
        let admin_path = write_admin_macaroon(dir.path(), "4242");
        let error = resolve_ldk_macaroon(None, Some(&ldk_cfg)).unwrap_err().to_string();
        assert!(error.contains(&admin_path.display().to_string()), "{error}");
    }

    #[test]
    fn an_oversized_macaroon_file_is_refused_before_parsing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("huge.macaroon");
        std::fs::write(&path, "a".repeat(ldk_server_client::macaroon::MAX_MACAROON_BYTES * 2 + 17)).unwrap();

        let error = resolve_ldk_macaroon(Some(path.to_str().unwrap()), None).unwrap_err().to_string();

        assert!(error.contains("larger than"), "{error}");
    }

    #[tokio::test]
    async fn the_startup_load_starts_nothing_once_a_stop_is_asked_for() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mgr, ldk) = crate::stable_manager::tests::fifty_dollars_then_restart().await;
        let dir = tempfile::tempdir().unwrap();
        let mut state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        state.stable_manager = Arc::new(tokio::sync::Mutex::new(mgr));
        state.shutdown.begin();
        let listed = ldk.list_channels_calls.load(std::sync::atomic::Ordering::SeqCst);
        tokio::time::timeout(Duration::from_secs(5), load_channels_at_startup(&state, &ldk, || 100_000.0)).await.expect("the load ends at once");
        assert!(!state.stable_manager.lock().await.is_hydrated(), "no load starts, since a load can send a startup SYNC");
        assert_eq!(ldk.list_channels_calls.load(std::sync::atomic::Ordering::SeqCst), listed, "LDK Server isn't asked");
        assert!(ldk.sends.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_during_the_wait_to_load_again_ends_the_startup_load() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mgr, ldk) = crate::stable_manager::tests::fifty_dollars_then_restart().await;
        // The node is down, so the load fails and the next try waits a second.
        ldk.list_channels_fails.store(true, std::sync::atomic::Ordering::SeqCst);
        let dir = tempfile::tempdir().unwrap();
        let mut state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        state.stable_manager = Arc::new(tokio::sync::Mutex::new(mgr));
        let stopping = state.shutdown.clone();
        let start = tokio::time::Instant::now();
        let loading = async {
            tokio::time::timeout(Duration::from_secs(3_600), load_channels_at_startup(&state, &ldk, || 100_000.0)).await.expect("the load ends");
            start.elapsed()
        };
        let (took, ()) = tokio::join!(loading, async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            stopping.begin();
        });
        assert_eq!(took, Duration::from_millis(500), "the wait ends when the stop comes");
    }

    #[tokio::test]
    async fn a_stop_signal_ends_every_worker_and_exits_cleanly() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        let mut workers = spawn_workers(&state, shutdown::Listening::in_tests());
        assert_eq!(workers.len(), 5, "the event loop, the tick and its wake watcher, queued splices and trade answers");
        // Every worker has started its first pass or wait by then.
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!state.shutdown.is_stopping());
        let start = tokio::time::Instant::now();
        // Nothing but the stop sequence tells the workers to stop.
        let (code, held) = shutdown::tests::within_real_time(
            Duration::from_secs(20),
            stop_after_signal("SIGTERM", &state, &axum_server::Handle::new(), async { true }, &mut workers),
        )
        .await;
        assert_eq!(code, 0, "a clean stop");
        assert!(held.is_some(), "the lock comes back held for the exit");
        assert!(start.elapsed() < Duration::from_secs(5), "each worker ends at its next wait: {:?}", start.elapsed());
    }

    /// Log lines written on this thread while the returned guard lives.
    pub(crate) fn capture_logs() -> (Arc<std::sync::Mutex<Vec<u8>>>, tracing::subscriber::DefaultGuard) {
        #[derive(Clone)]
        struct Lines(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Lines {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let lines = Lines(Arc::default());
        let writer = lines.clone();
        let subscriber = tracing_subscriber::fmt().with_ansi(false).with_writer(move || writer.clone()).finish();
        (lines.0, tracing::subscriber::set_default(subscriber))
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_with_a_worker_still_running_at_the_budget_exits_1() {
        let dir = tempfile::tempdir().unwrap();
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        crate::stable_manager::tests::leave_a_splice_correction(&mut *state.stable_manager.lock().await, 42);
        let (logs, _logging) = capture_logs();
        let mut workers = tokio::task::JoinSet::new();
        workers.spawn(std::future::pending::<()>());
        let start = tokio::time::Instant::now();
        let (code, held) = shutdown::tests::within_real_time(
            Duration::from_secs(30),
            stop_after_signal("SIGTERM", &state, &axum_server::Handle::new(), async { true }, &mut workers),
        )
        .await;
        assert_eq!(code, 1, "work cut off is not a clean stop");
        assert_eq!(start.elapsed(), shutdown::SHUTDOWN_BUDGET, "the budget runs from the signal");
        assert!(held.is_some(), "nothing held the lock at the budget, so it is taken for the exit");
        let printed = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
        assert!(printed.contains("1 splice correction(s) not applied"), "the corrections left are logged: {printed}");
        drop(held);

        // Work still holding the lock at the budget leaves them uncounted, and says so.
        let holder = Arc::clone(&state.stable_manager).lock_owned().await;
        let mut workers = tokio::task::JoinSet::new();
        let (code, held) = shutdown::tests::within_real_time(
            Duration::from_secs(30),
            stop_after_signal("SIGTERM", &state, &axum_server::Handle::new(), async { true }, &mut workers),
        )
        .await;
        assert_eq!(code, 1);
        assert!(held.is_none());
        let printed = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
        assert!(printed.contains("can't be counted"), "{printed}");
        drop(holder);
    }

    #[tokio::test]
    async fn a_book_correction_whose_save_failed_gets_one_more_try_at_the_exit() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let mut state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        let mut mgr = crate::stable_manager::tests::make_manager();
        crate::stable_manager::tests::seed_persisted_save_test_channel(&mut mgr, 10.0);
        stable_channels::audit::set_audit_ledger(stable_channels::db::Database::open(mgr.data_dir()).unwrap());
        // A tick's backstop correction whose save failed waits in memory; no event comes to try it again.
        crate::stable_manager::tests::leave_unsaved_correction(&mut mgr);
        let uid = crate::stable_manager::tests::USER_CHANNEL_ID_DECIMAL;
        let corrected = mgr.stable_channels[0].backing_sats - 1;
        assert_ne!(crate::stable_manager::tests::saved_target_and_backing(&mgr, uid).1, corrected);
        state.stable_manager = Arc::new(tokio::sync::Mutex::new(mgr));
        let (code, held) = shutdown::tests::within_real_time(
            Duration::from_secs(30),
            stop_after_signal("SIGTERM", &state, &axum_server::Handle::new(), async { true }, &mut tokio::task::JoinSet::new()),
        )
        .await;
        assert_eq!(code, 0);
        let mgr = held.expect("the lock is taken for the exit");
        assert!(mgr.unsaved_book_updates().is_empty(), "saved at the exit, so the restart starts from it");
        assert_eq!(crate::stable_manager::tests::saved_target_and_backing(&mgr, uid).1, corrected);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_past_the_budget_logs_why_first_and_starts_no_book_save() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let mut state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        let mut mgr = crate::stable_manager::tests::make_manager();
        crate::stable_manager::tests::seed_persisted_save_test_channel(&mut mgr, 10.0);
        stable_channels::audit::set_audit_ledger(stable_channels::db::Database::open(mgr.data_dir()).unwrap());
        crate::stable_manager::tests::leave_unsaved_correction(&mut mgr);
        let uid = crate::stable_manager::tests::USER_CHANNEL_ID_DECIMAL;
        let saved = crate::stable_manager::tests::saved_target_and_backing(&mgr, uid).1;
        state.stable_manager = Arc::new(tokio::sync::Mutex::new(mgr));
        let (logs, _logging) = capture_logs();
        let mut workers = tokio::task::JoinSet::new();
        workers.spawn(std::future::pending::<()>());
        let (code, held) = shutdown::tests::within_real_time(
            Duration::from_secs(30),
            stop_after_signal("SIGTERM", &state, &axum_server::Handle::new(), async { true }, &mut workers),
        )
        .await;
        assert_eq!(code, 1);
        let mgr = held.expect("nothing held the lock at the budget, so it is taken for the exit");
        assert_eq!(mgr.unsaved_book_updates().len(), 1, "no save starts past the budget");
        assert_eq!(crate::stable_manager::tests::saved_target_and_backing(&mgr, uid).1, saved);
        let printed = String::from_utf8(logs.lock().unwrap().clone()).unwrap();
        let exceeded = printed.find("SHUTDOWN_BUDGET_EXCEEDED").expect(&printed);
        let left = printed.find("1 book correction(s) unsaved").expect(&printed);
        assert!(exceeded < left, "why the stop ran long is logged before the exit's work: {printed}");
    }

    #[tokio::test]
    async fn every_route_refuses_requests_once_a_stop_is_asked_for_and_closes_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let state = offline_state(dir.path(), &FakeLdk::new());
        let stop = state.shutdown.clone();
        let router = build_router(state);
        let post = |path: &str| Request::post(path).body(Body::from(b"{}".to_vec())).unwrap();
        let before = router.clone().oneshot(post("/GetNodeInfo")).await.unwrap();
        assert_eq!(before.status(), StatusCode::UNAUTHORIZED, "before the stop the session layer answers");
        stop.begin();
        // A route behind the session layer, Login, and the wallet routes outside it.
        let login = format!("/{LOGIN_PATH}");
        for path in ["/GetNodeInfo", login.as_str(), "/api/register-push", "/api/channel-exists", "/api/funding-outpoints", "/api/register-email"] {
            let refused = router.clone().oneshot(post(path)).await.unwrap();
            assert_eq!(refused.status(), StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert_eq!(refused.headers().get(axum::http::header::CONNECTION).map(|value| value.as_bytes()), Some(&b"close"[..]), "{path}");
        }
    }

    /// Trusts any certificate, for a test client of the daemon's self-signed one.
    #[derive(Debug)]
    struct AnyCertificate;

    impl tokio_rustls::rustls::client::danger::ServerCertVerifier for AnyCertificate {
        fn verify_server_cert(
            &self,
            _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _: &[tokio_rustls::rustls::pki_types::CertificateDer<'_>],
            _: &tokio_rustls::rustls::pki_types::ServerName<'_>,
            _: &[u8],
            _: tokio_rustls::rustls::pki_types::UnixTime,
        ) -> Result<tokio_rustls::rustls::client::danger::ServerCertVerified, tokio_rustls::rustls::Error> {
            Ok(tokio_rustls::rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _: &tokio_rustls::rustls::DigitallySignedStruct,
        ) -> Result<tokio_rustls::rustls::client::danger::HandshakeSignatureValid, tokio_rustls::rustls::Error> {
            Ok(tokio_rustls::rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &tokio_rustls::rustls::pki_types::CertificateDer<'_>,
            _: &tokio_rustls::rustls::DigitallySignedStruct,
        ) -> Result<tokio_rustls::rustls::client::danger::HandshakeSignatureValid, tokio_rustls::rustls::Error> {
            Ok(tokio_rustls::rustls::client::danger::HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<tokio_rustls::rustls::SignatureScheme> {
            tokio_rustls::rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
        }
    }

    /// Finish a TLS handshake with the daemon on an open TCP connection.
    pub(crate) async fn tls_connect(tcp: tokio::net::TcpStream) -> std::io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
        let client = tokio_rustls::rustls::ClientConfig::builder().dangerous().with_custom_certificate_verifier(Arc::new(AnyCertificate)).with_no_client_auth();
        let name = tokio_rustls::rustls::pki_types::ServerName::try_from("localhost").unwrap();
        tokio_rustls::TlsConnector::from(Arc::new(client)).connect(name, tcp).await
    }

    /// Everything the server sends on `stream` until it closes it; a close without TLS's close_notify also ends what it sent.
    async fn read_until_closed(stream: &mut tokio_rustls::client::TlsStream<tokio::net::TcpStream>) -> String {
        use tokio::io::AsyncReadExt;
        let mut sent = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut sent)).await.expect("the server closes the connection");
        String::from_utf8_lossy(&sent).into_owned()
    }

    #[tokio::test]
    async fn connections_mid_handshake_or_part_sent_at_the_stop_hold_nothing_and_the_stop_exits_0() {
        use tokio::io::AsyncWriteExt;
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        let certs = tempfile::tempdir().unwrap();
        let tls = tls::get_or_generate_tls_config(None, certs.path().to_str().unwrap()).unwrap();
        let config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls));
        let (http, server) = serve_rest(listener::limit(axum_server::bind_rustls("127.0.0.1:0".parse().unwrap(), config), listener::LIMITS), build_router(state.clone()), &state.shutdown, HEADER_READ_TIMEOUT);
        let address = tokio::time::timeout(Duration::from_secs(5), http.listening()).await.unwrap().unwrap();
        // One connection is still in its TLS handshake at the stop.
        let in_handshake = tokio::net::TcpStream::connect(address).await.unwrap();
        // Another has sent part of its first request and stalls for good: past the protocol check, so the server's own notice leaves it open.
        let mut part_sent = tls_connect(tokio::net::TcpStream::connect(address).await.unwrap()).await.unwrap();
        part_sent.write_all(b"POST /GetNodeInfo HTTP/1.1\r\nHost: lsp\r\nContent-Length: 0\r\n").await.unwrap();
        part_sent.flush().await.unwrap();
        shutdown::tests::within_real_time(Duration::from_secs(10), async {
            while http.connection_count() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        // Time for the server to read that part, so the server's own notice leaves the connection open.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = std::time::Instant::now();
        let mut workers = tokio::task::JoinSet::new();
        // A broken stop that never begins would leave the client waiting, so the whole exchange has a real-time limit.
        let ((code, held), (late, rest)) = shutdown::tests::within_real_time(Duration::from_secs(30), async {
            tokio::join!(stop_after_signal("SIGTERM", &state, &http, served_cleanly(server), &mut workers), async {
                state.shutdown.stopped().await;
                // The handshake ends after the stop, and a request comes on that connection.
                let late = match tls_connect(in_handshake).await {
                    Ok(mut stream) => {
                        let _ = stream.write_all(b"POST /GetNodeInfo HTTP/1.1\r\nHost: lsp\r\nContent-Length: 0\r\n\r\n").await;
                        read_until_closed(&mut stream).await
                    },
                    Err(_) => String::new(),
                };
                (late, read_until_closed(&mut part_sent).await)
            })
        })
        .await;
        assert!(late.is_empty() || late.starts_with("HTTP/1.1 503"), "nothing is served on a connection whose handshake ended after the stop: {late}");
        assert!(rest.is_empty(), "closed unserved: {rest:?}");
        assert_eq!(code, 0, "both connections closed, so the stop is clean");
        assert!(held.is_some());
        assert!(started.elapsed() < Duration::from_secs(15), "well inside the 45 s budget: {:?}", started.elapsed());
    }

    #[test]
    fn a_stop_signal_exits_the_process_with_the_stops_code() {
        const NAME: &str = "tests::a_stop_signal_exits_the_process_with_the_stops_code";
        let Some(case) = shutdown::tests::own_process_case() else {
            // The REST server is bound to the handle the stop drains, so it ends and the process exits 0.
            let (code, printed) = shutdown::tests::exit_in_own_process(NAME, "clean");
            assert_eq!(code, Some(0), "{printed}");
            // A REST server that fails while stopping may have cut requests, so the process exits 1.
            let (code, printed) = shutdown::tests::exit_in_own_process(NAME, "failed");
            assert_eq!(code, Some(1), "{printed}");
            return;
        };
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
            let signals = shutdown::Signals::listen().unwrap();
            let (http, server) = if case == "clean" {
                let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
                let certs = tempfile::tempdir().unwrap();
                let tls = tls::get_or_generate_tls_config(None, certs.path().to_str().unwrap()).unwrap();
                let config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls));
                let (http, server) = serve_rest(listener::limit(axum_server::bind_rustls("127.0.0.1:0".parse().unwrap(), config), listener::LIMITS), Router::new(), &state.shutdown, HEADER_READ_TIMEOUT);
                tokio::time::timeout(Duration::from_secs(5), http.listening()).await.unwrap().unwrap();
                (http, server)
            } else {
                // The server ends with an error once the stop comes.
                let stopping = state.shutdown.clone();
                let server = tokio::spawn(async move {
                    stopping.stopped().await;
                    Err::<(), _>(std::io::Error::other("accept failed"))
                });
                (axum_server::Handle::new(), server)
            };
            // The supervisor's stop.
            let sent = std::process::Command::new("kill").args(["-TERM", &std::process::id().to_string()]).status().unwrap();
            assert!(sent.success());
            let returned = serve_until_stopped(signals, &state, http, server, tokio::task::JoinSet::new()).await;
            panic!("returned instead of exiting the process: {returned:?}");
        });
    }

    #[tokio::test]
    async fn the_startup_load_main_starts_ends_at_the_stop() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        // LDK Server can't be reached, so the load keeps waiting to try again.
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        let load = spawn_startup_load(&state);
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!load.is_finished(), "still trying to load");
        state.shutdown.begin();
        shutdown::tests::within_real_time(Duration::from_secs(10), load).await.expect("the load ends at the stop");
    }

    #[tokio::test]
    async fn the_rest_server_main_starts_is_drained_by_the_stop() {
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let tls = tls::get_or_generate_tls_config(None, dir.path().to_str().unwrap()).unwrap();
        let config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls));
        let stop = shutdown::Shutdown::default();
        let (http, server) = serve_rest(listener::limit(axum_server::bind_rustls("127.0.0.1:0".parse().unwrap(), config), listener::LIMITS), Router::new(), &stop, HEADER_READ_TIMEOUT);
        let listening = tokio::time::timeout(Duration::from_secs(5), http.listening()).await;
        assert!(matches!(listening, Ok(Some(_))), "the server listens under the handle the stop drains");
        let manager = tokio::sync::Mutex::new(());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut workers = tokio::task::JoinSet::new();
        stop.begin();
        assert!(tokio::time::timeout(Duration::from_millis(50), stop.reading_ends()).await.is_err(), "events are read until this server has drained");
        let drained = shutdown::drain(deadline, &http, &stop, served_cleanly(server), &mut workers, &manager);
        let (outcome, held) = shutdown::tests::within_real_time(Duration::from_secs(20), drained).await;
        assert_eq!(outcome, shutdown::Stop::Clean, "the stop ended the server");
        assert!(held.is_some());
        tokio::time::timeout(Duration::from_secs(1), stop.reading_ends()).await.expect("then the event reader may end");
    }

    #[tokio::test]
    async fn a_body_declared_over_the_cap_is_refused_before_it_arrives() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = tempfile::tempdir().unwrap();
        let http = axum_server::Handle::new();
        let app = build_router(offline_state(dir.path(), &FakeLdk::new()));
        let server = tokio::spawn(axum_server::bind("127.0.0.1:0".parse().unwrap()).handle(http.clone()).serve(app.into_make_service()));
        let address = tokio::time::timeout(Duration::from_secs(5), http.listening()).await.unwrap().unwrap();
        let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let head = format!("POST /{LOGIN_PATH} HTTP/1.1\r\nHost: lsp\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", auth::MAX_AUTH_BODY_BYTES + 1);
        stream.write_all(head.as_bytes()).await.unwrap();
        // No body follows; reading it would wait for the body timeout.
        let mut answer = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut answer)).await.expect("refused at once");
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        http.shutdown();
        let _ = server.await;
    }

    #[tokio::test]
    async fn a_connection_whose_request_headers_stall_is_closed_while_running() {
        use tokio::io::AsyncWriteExt;
        let _ = tokio_rustls::rustls::crypto::ring::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let tls = tls::get_or_generate_tls_config(None, dir.path().to_str().unwrap()).unwrap();
        let config = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(tls));
        let ok = Router::new().route("/ok", axum::routing::get(|| async { "ok" }));
        let (http, server) = serve_rest(listener::limit(axum_server::bind_rustls("127.0.0.1:0".parse().unwrap(), config), listener::LIMITS), ok, &shutdown::Shutdown::default(), Duration::from_millis(300));
        let address = tokio::time::timeout(Duration::from_secs(5), http.listening()).await.unwrap().unwrap();
        // Half a request head, then nothing.
        let mut stalled = tls_connect(tokio::net::TcpStream::connect(address).await.unwrap()).await.unwrap();
        stalled.write_all(b"GET /ok HTTP/1.1\r\nHost: lsp\r\n").await.unwrap();
        // One answer, then no next request.
        let mut idle = tls_connect(tokio::net::TcpStream::connect(address).await.unwrap()).await.unwrap();
        idle.write_all(b"GET /ok HTTP/1.1\r\nHost: lsp\r\n\r\n").await.unwrap();
        let (stalled, idle) = tokio::join!(read_until_closed(&mut stalled), read_until_closed(&mut idle));
        assert!(!stalled.contains("200 OK"), "{stalled}");
        assert!(idle.starts_with("HTTP/1.1 200") && idle.ends_with("ok"), "answered, then closed once no next request came: {idle}");
        http.shutdown();
        let _ = server.await;
    }

    #[tokio::test]
    async fn a_rest_server_that_failed_while_stopping_exits_1() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(served_cleanly(tokio::spawn(async { Ok(()) })).await);
        let failed = tokio::spawn(async { Err(std::io::Error::other("accept failed")) });
        assert!(!served_cleanly(failed).await, "an error from the server");
        let cut = tokio::spawn(std::future::pending::<std::io::Result<()>>());
        cut.abort();
        assert!(!served_cleanly(cut).await, "a server task that ended without an answer");
        let dir = tempfile::tempdir().unwrap();
        let state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        let failed = tokio::spawn(async { Err(std::io::Error::other("accept failed")) });
        let (code, held) = shutdown::tests::within_real_time(
            Duration::from_secs(20),
            stop_after_signal("SIGTERM", &state, &axum_server::Handle::new(), served_cleanly(failed), &mut tokio::task::JoinSet::new()),
        )
        .await;
        assert_eq!(code, 1, "requests in progress may have been cut, so it is not a clean stop");
        assert!(held.is_some(), "the lock is still taken, so nothing runs under it before the exit");
    }

    #[tokio::test(start_paused = true)]
    async fn a_startup_load_waiting_for_the_lock_when_the_stop_comes_starts_nothing() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mgr, ldk) = crate::stable_manager::tests::fifty_dollars_then_restart().await;
        let dir = tempfile::tempdir().unwrap();
        let mut state = offline_state_before_logins(dir.path(), &FakeLdk::new());
        state.stable_manager = Arc::new(tokio::sync::Mutex::new(mgr));
        let listed = ldk.list_channels_calls.load(std::sync::atomic::Ordering::SeqCst);
        // An edit or a tick holds the lock as the stop comes.
        let holder = state.stable_manager.lock().await;
        let stopping = state.shutdown.clone();
        let ((), ()) = tokio::join!(
            shutdown::tests::within_real_time(Duration::from_secs(30), load_channels_at_startup(&state, &ldk, || 100_000.0)),
            async move {
                tokio::time::sleep(Duration::from_millis(10)).await;
                stopping.begin();
                drop(holder);
            },
        );
        assert!(!state.stable_manager.lock().await.is_hydrated(), "no load starts, since a load can send a startup SYNC");
        assert_eq!(ldk.list_channels_calls.load(std::sync::atomic::Ordering::SeqCst), listed, "LDK Server isn't asked");
        assert!(ldk.sends.lock().unwrap().is_empty());
    }
}
