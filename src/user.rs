use eframe::{egui, App, Frame};
use ldk_node::bitcoin::{Network, OutPoint};
use ldk_node::config::{AnchorChannelsConfig, BackgroundSyncConfig, Config, EsploraSyncConfig};
use ldk_node::lightning::offers::offer::Offer;
use ldk_node::lightning_invoice::Bolt11Invoice;
use ldk_node::{bitcoin::secp256k1::PublicKey, lightning::ln::msgs::SocketAddress};
use ldk_node::{Builder, Event, Node};

use chrono::{TimeZone, Utc};
use egui::{Color32, CursorIcon, OpenUrl, RichText, Sense, TextureOptions};
use image::{GrayImage, Luma};
use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::payment::{PaymentDirection, PaymentKind, PaymentStatus};
use qrcode::QrCode;
use serde_json::json;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use stable_channels::audit::*;
use stable_channels::constants::*;
use stable_channels::db::{
    self, DailyPriceRecord, Database, InboundStabilityRegistration, PaymentRecord, TradeRecord,
};
use stable_channels::historical_prices::get_seed_prices;
use stable_channels::price_feeds::{get_cached_price_no_fetch, get_fresh_cached_price_no_fetch};
use stable_channels::stable;
use stable_channels::stable::update_balances;
use stable_channels::types::*;

// ============================================================================
// UI Theme — semantic palette, radii, spacing. Use these constants everywhere
// instead of hardcoded Color32::from_rgb / corner_radius literals.
// ============================================================================
#[allow(dead_code)]
mod theme {
    use egui::Color32;

    // Wrapper so replace_all over `Color32::from_rgb(...)` callsites in the
    // rest of this file doesn't accidentally rewrite the theme constants
    // themselves into self-referential definitions.
    const fn rgb(r: u8, g: u8, b: u8) -> Color32 {
        Color32::from_rgb(r, g, b)
    }

    // Surfaces & text
    pub const SURFACE: Color32 = Color32::WHITE;
    pub const ON_SURFACE: Color32 = Color32::BLACK;
    pub const MUTED: Color32 = rgb(100, 116, 139); // slate-500 — secondary text
    pub const SUBTLE_BG: Color32 = rgb(241, 245, 249); // slate-100 — chip bg
    pub const SELECTED_BG: Color32 = rgb(226, 232, 240); // slate-200 — selected
    pub const BORDER: Color32 = rgb(203, 213, 225); // slate-300 — outlines
    pub const DISABLED_TEXT: Color32 = rgb(148, 163, 184); // slate-400

    // Brand / action colors
    pub const PRIMARY: Color32 = rgb(30, 41, 59); // slate-800 — primary button
    pub const PRIMARY_HOVER: Color32 = rgb(15, 23, 42); // slate-900
    pub const TEXT_ON_PRIMARY: Color32 = Color32::WHITE;

    // Semantic colors
    pub const SUCCESS: Color32 = rgb(16, 185, 129); // emerald-500
    pub const SUCCESS_HOVER: Color32 = rgb(5, 150, 105); // emerald-600
    pub const DANGER: Color32 = rgb(244, 63, 94); // rose-500
    pub const DANGER_HOVER: Color32 = rgb(225, 29, 72); // rose-600
    pub const WARNING: Color32 = rgb(217, 119, 6); // amber-600
    pub const INFO: Color32 = rgb(100, 150, 255); // blue accent

    // iOS-style action colors — vibrant enough to read clearly but not neon.
    // Tuned to look polished on a flat white egui surface without SwiftUI's
    // material softening.
    pub const IOS_BLUE: Color32 = rgb(60, 130, 235); // clear blue — Send
    pub const IOS_GREEN: Color32 = rgb(70, 190, 110); // clear green — Receive
    pub const IOS_ORANGE: Color32 = rgb(245, 165, 70); // clear orange — Buy
    pub const IOS_RED: Color32 = rgb(235, 95, 95); // clear coral red — Sell

    // Corner radii (pick from these — don't sprinkle magic numbers)
    pub const RADIUS_SM: f32 = 8.0;
    pub const RADIUS_MD: f32 = 14.0;
    pub const RADIUS_LG: f32 = 20.0;
    pub const RADIUS_PILL: f32 = 25.0;
    pub const CARD_FILL: Color32 = Color32::from_rgb(245, 246, 250);
    pub const CARD_STROKE: Color32 = Color32::from_rgb(228, 230, 238);
}

#[derive(Clone, Debug, PartialEq)]
pub enum Tab {
    Home,
    Settings,
    History,
}

#[derive(Clone, Debug, PartialEq)]
pub enum FundTab {
    Lightning,
    Onchain,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TransferTab {
    Send,
    Receive,
}

#[derive(Clone, Debug)]
pub enum TradeAction {
    BuyBtc,
    SellBtc,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChartPeriod {
    Day1,
    Week1,
    Month1,
    Year1,
    Year3,
    All,
}

impl ChartPeriod {
    fn label(&self) -> &'static str {
        match self {
            ChartPeriod::Day1 => "1D",
            ChartPeriod::Week1 => "1W",
            ChartPeriod::Month1 => "1M",
            ChartPeriod::Year1 => "1Y",
            ChartPeriod::Year3 => "3Y",
            ChartPeriod::All => "ALL",
        }
    }

    fn days(&self) -> u32 {
        match self {
            ChartPeriod::Day1 => 1,
            ChartPeriod::Week1 => 7,
            ChartPeriod::Month1 => 30,
            ChartPeriod::Year1 => 365,
            ChartPeriod::Year3 => 1095,
            ChartPeriod::All => 9999, // All available data
        }
    }
}

/// Mathematical curve patterns for animated progress indicators (Open/Closed & Liskov Substitution).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CurvePattern {
    SixPetalSpiral,
    SpiralSearch,
}

#[derive(Clone, Debug)]
pub struct PendingTrade {
    pub action: TradeAction,
    pub amount_usd: f64,
    pub btc_price: f64,
    pub fee_usd: f64,
    pub btc_amount: f64,
    pub btc_sats: u64,
    pub net_amount_usd: f64,
    pub is_full_peg: bool,
}

/// Trade payment that's been sent but not yet confirmed by LDK.
/// Stored in a map keyed by PaymentId so we can finalize on PaymentSuccessful
/// or revert on PaymentFailed.
#[derive(Clone, Debug)]
struct PendingTradePayment {
    new_expected_usd: f64,
    backing_sats: Option<u64>,
    trade_db_id: i64,
    action: String,
}

/// Outgoing payment awaiting LDK confirmation.
#[derive(Clone, Debug)]
struct PendingPayment {
    payment_db_id: i64,
    amount_msat: u64,
    amount_usd: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
struct IncomingSync {
    channel_id: String,
    expected_usd: f64,
    backing_sats: u64,
    sync_version: u64,
    trade_id: Option<String>,
    trade_payment_id: Option<String>,
    request_hash: Option<String>,
}

/// Confirmation counts cannot prove that both peers have locked a splice.
/// - splices (splice_in, splice_out): wait for the matching channel funding to lock
/// - onchain (inbound / outbound) / channel_close: 6 confirmations
/// - lightning: 0 confirmations
pub struct ConfirmationPolicy;

impl ConfirmationPolicy {
    pub const DEFAULT_ONCHAIN_REQUIRED: u32 = 6;
    pub const SPLICE_REQUIRED: u32 = 0;
    pub const LIGHTNING_REQUIRED: u32 = 0;

    pub fn required(payment_type: &str, _direction: &str) -> u32 {
        match payment_type {
            "splice_in" | "splice_out" => Self::SPLICE_REQUIRED,
            "onchain" | "channel_close" => Self::DEFAULT_ONCHAIN_REQUIRED,
            "lightning" => Self::LIGHTNING_REQUIRED,
            _ => 0,
        }
    }
}

pub fn required_confirmations_for_payment(payment_type: &str, direction: &str) -> u32 {
    ConfirmationPolicy::required(payment_type, direction)
}

pub fn payment_status_display(
    status: &str,
    payment_type: &str,
    direction: &str,
    confirmations: u32,
) -> (String, Color32) {
    match status {
        "completed" => ("Confirmed".to_string(), theme::SUCCESS),
        "pending" if matches!(payment_type, "splice_in" | "splice_out") => {
            ("Waiting for channel lock".to_string(), theme::WARNING)
        }
        "pending" => {
            let threshold = required_confirmations_for_payment(payment_type, direction);
            if threshold > 0 {
                (
                    format!("{}/{}", confirmations, threshold),
                    Color32::from_rgb(234, 179, 8),
                )
            } else {
                ("Pending".to_string(), Color32::from_rgb(234, 179, 8))
            }
        }
        "failed" => ("Failed".to_string(), theme::DANGER_HOVER),
        _ => (status.to_string(), Color32::DARK_GRAY),
    }
}

/// Determines if a pending outbound on-chain send deduction should be cleared.
/// Clears when wallet sync succeeds (proving spend is incorporated) or when the payment
/// reaches a terminal failed status (proving broadcast failed and inputs remain spendable).
/// During network outages or incomplete sync, returns false (fails closed) to prevent
/// re-exposing already-spent funds.
pub fn should_clear_pending_outbound(
    sync_succeeded: bool,
    payment_status: Option<PaymentStatus>,
) -> bool {
    if sync_succeeded {
        return true;
    }
    match payment_status {
        Some(PaymentStatus::Failed) => true,
        _ => false,
    }
}

/// Why a trade could not be prepared or sent by this wallet. Distinct from a signed
/// TRADE_REJECTED_V1 reason code: these are decided locally, before anything is signed or
/// sent, so no fee has been spent and there is nothing to reconcile with the LSP. Every
/// local refusal must carry its own variant so it surfaces with its own message instead of
/// collapsing into a generic failure (issue #272); the taxonomy mirrors the mobile apps'.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LocalTradeAllocationError {
    StabilizationLimit(u64),
    InvalidValues,
    LiveBalanceUnavailable,
    FeeUnavailable,
    FeeExceedsBalance,
    TargetExceedsCapacity,
    SettlementRequired,
    UnsafeAllocation,
    TooSmall,
}

/// The trade's fee, refusing what the LSP refuses: any trade but a full exit whose fee rounds down to nothing.
fn local_trade_fee_sats(
    current_expected_usd: f64,
    new_expected_usd: f64,
    price: f64,
) -> Result<u64, LocalTradeAllocationError> {
    let fee_sats =
        stable_channels::stabilization::trade_fee_sats(current_expected_usd, new_expected_usd, price)
            .ok_or(LocalTradeAllocationError::FeeUnavailable)?;
    if fee_sats == 0 && new_expected_usd != 0.0 {
        return Err(LocalTradeAllocationError::TooSmall);
    }
    Ok(fee_sats)
}

/// The smallest whole-cent order the LSP accepts buying or selling: a sell moves the target by the order less its fee, and the LSP's price can be this one ÷ (1 − the quote band).
fn min_trade_usd(price: f64) -> f64 {
    let usd = 100.0 * price / SATS_IN_BTC as f64 / (1.0 - MAX_TRADE_QUOTE_DEVIATION_PERCENT / 100.0)
        / (1.0 - STABLE_CHANNEL_TRADE_FEE_RATE);
    // The next cent strictly above, with room for rounding, so an order that lands exactly on 100 sats can't fall short.
    ((usd * 100.0 + 1e-6).floor() + 1.0) / 100.0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SignedStabilityHandling {
    Applied,
    Invalid,
    Retry,
}

struct BackupSnapshotDir {
    path: PathBuf,
}

impl BackupSnapshotDir {
    fn create() -> Result<Self, String> {
        let parent = std::env::temp_dir();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();

        for attempt in 0..100u32 {
            let path = parent.join(format!(
                "stable-channels-backup-{}-{}-{}",
                std::process::id(),
                timestamp,
                attempt
            ));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("Failed to create private backup workspace: {}", e)),
            }
        }

        Err("Failed to allocate a private backup workspace".to_string())
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for BackupSnapshotDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[derive(Clone, Debug)]
pub struct PendingSplice {
    pub payment_row_id: i64,
    pub user_channel_id: u128,
    pub direction: String, // "in" or "out"
    pub amount_sats: u64,
    pub address: Option<String>, // For splice_out
    pub onchain_sats_at_start: u64,
    pub channel_value_sats_at_start: u64,
    pub new_funding_txo: Option<OutPoint>,
    pub channel_ready_seen: bool,
}

impl PendingSplice {
    fn note_negotiated_funding(&mut self, user_channel_id: u128, funding_txo: OutPoint) {
        if self.user_channel_id == user_channel_id && self.new_funding_txo != Some(funding_txo) {
            self.new_funding_txo = Some(funding_txo);
            // A fee bump must not inherit proof for the funding transaction it replaced.
            self.channel_ready_seen = false;
        }
    }

    fn matches_funding(&self, user_channel_id: u128, funding_txo: Option<OutPoint>) -> bool {
        self.user_channel_id == user_channel_id
            && self.new_funding_txo.is_some()
            && self.new_funding_txo == funding_txo
    }

    fn note_channel_ready(&mut self, user_channel_id: u128, funding_txo: Option<OutPoint>) {
        if self.matches_funding(user_channel_id, funding_txo) {
            self.channel_ready_seen = true;
        }
    }

    fn splice_in_complete(
        &self,
        onchain_sats: u64,
        live_channel: Option<(u128, OutPoint, bool)>,
    ) -> bool {
        let funding_locked = self.new_funding_txo.is_some()
            && (self.channel_ready_seen
                || live_channel.is_some_and(|(id, funding, ready)| {
                    ready && self.matches_funding(id, Some(funding))
                }));
        self.direction == "in"
            && self.onchain_sats_at_start > 0
            && onchain_sats < self.onchain_sats_at_start
            && funding_locked
    }
}

#[derive(Clone)]
struct Toast {
    message: String,
    emoji: String,
    created_at: std::time::Instant,
    duration_secs: f32,
}

impl Toast {
    fn new(message: &str, emoji: &str, duration_secs: f32) -> Self {
        Self {
            message: message.to_string(),
            emoji: emoji.to_string(),
            created_at: std::time::Instant::now(),
            duration_secs,
        }
    }

    fn is_expired(&self) -> bool {
        self.created_at.elapsed().as_secs_f32() > self.duration_secs
    }

    fn progress(&self) -> f32 {
        (self.created_at.elapsed().as_secs_f32() / self.duration_secs).min(1.0)
    }
}

/// A splice-out deduction awaiting its off-thread esplora funding-output lookup.
struct PendingSpliceDeduction {
    old_value_sats: u64,
    receiver_sats_at_start: u64,
    backing_sats_at_start: u64,
    txid: String,
    vout: u32,
    channel_ready_seen: bool,
    rx: Option<std::sync::mpsc::Receiver<Option<u64>>>,
    resolved_new_value: Option<Option<u64>>,
    retry_after: Option<std::time::Instant>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpliceReconcileAction {
    AlreadyReconciled,
    NoOutgoingDeduction,
    DeferToFundingLookup,
    ReconcileNow,
}

fn splice_reconcile_action(
    direction: Option<&str>,
    already_reconciled: bool,
    funding_lookup_pending: bool,
) -> SpliceReconcileAction {
    if already_reconciled {
        SpliceReconcileAction::AlreadyReconciled
    } else if direction == Some("in") {
        SpliceReconcileAction::NoOutgoingDeduction
    } else if funding_lookup_pending {
        SpliceReconcileAction::DeferToFundingLookup
    } else {
        SpliceReconcileAction::ReconcileNow
    }
}

pub struct UserApp {
    pub node: Arc<Node>,
    pub status_message: String,
    pub btc_price: f64,
    show_onboarding: bool,
    qr_texture: Option<egui::TextureHandle>,
    onchain_qr_texture: Option<egui::TextureHandle>,
    waiting_for_payment: bool,
    trigger_fund_wallet: bool,
    fund_tab: FundTab,
    stable_channel: Arc<Mutex<StableChannel>>,
    background_started: bool,
    mempool_ws: stable_channels::mempool_ws::MempoolWs,
    ws_events: Option<std::sync::mpsc::Receiver<stable_channels::mempool_ws::WsEvent>>,
    audit_log_path: String,
    show_log_window: bool,
    show_diagnostics_window: bool,
    log_contents: String,
    log_last_read: std::time::Instant,

    // UI fields
    pub invoice_amount: String,
    pub jit_amount_input: String,
    pub jit_choice_open: bool,
    pub jit_fixed_mode: bool,
    pub invoice_result: String,
    pub invoice_to_pay: String,
    pub on_chain_address: String,
    pub on_chain_amount: String,
    pub onchain_send_address: String,
    pub onchain_send_amount: String,
    pending_splice: Arc<std::sync::Mutex<Option<PendingSplice>>>,
    auto_splice_in_progress: Arc<std::sync::atomic::AtomicBool>,
    /// On-chain sats at initiation; wallet spend and funding lock are tracked separately.
    auto_splice_onchain_at_start: Arc<std::sync::atomic::AtomicU64>,
    pub pending_outbound_onchain_sats: Arc<std::sync::atomic::AtomicU64>,
    pub show_onchain_receive: bool,
    pub show_onchain_send: bool,
    pub show_advanced: bool,
    settings_show_sats: bool,
    balance_last_update: std::time::Instant,
    confirm_close_popup: bool,
    show_confirm_trade: bool,
    trade_amount_input: String,
    pending_trade: Option<PendingTrade>,
    trade_error: String,

    // Balance fields
    pub lightning_balance_btc: f64,
    pub onchain_balance_btc: f64,
    pub lightning_balance_usd: f64,
    pub onchain_balance_usd: f64,
    pub total_balance_btc: f64,
    pub total_balance_usd: f64,

    // Cached fee rate (sat/vB) — fetched asynchronously
    cached_fee_rate: Option<u64>,
    fee_rate_receiver: Option<std::sync::mpsc::Receiver<u64>>,

    // Database
    db: Database,

    // Toast notifications
    toasts: Vec<Toast>,

    // Network
    network: Network,

    // New UI state
    current_tab: Tab,
    show_transfer_modal: bool,
    show_buy_modal: bool,
    show_sell_modal: bool,
    modal_opened_at: std::time::Instant,
    transfer_tab: TransferTab,
    send_input: String,
    send_all: bool,
    send_amount: String,
    send_amount_usd: String,
    send_amount_editing: bool, // true = user is editing BTC field, false = USD field
    send_error: String,
    bolt12_offer: String,

    // Lightning receive state
    show_lightning_receive: bool,
    lightning_receive_amount: String,
    lightning_receive_amount_usd: String,
    lightning_receive_editing_btc: bool,
    lightning_receive_invoice: String,
    lightning_receive_qr: Option<egui::TextureHandle>,
    lightning_receive_error: String,
    jit_specify_amount: bool,

    // Chart state
    chart_period: ChartPeriod,
    chart_prices: Vec<DailyPriceRecord>,
    chart_last_update: std::time::Instant,
    intraday_prices: Vec<(i64, f64)>, // (timestamp, price) for 1D chart
    last_price_record: std::time::Instant,
    // Unix time the app started; payments recorded since then without a fresh price are priced at the next one.
    started_unix: i64,

    // Syncing state
    is_syncing: bool,

    // In-flight trade payments awaiting LDK confirmation
    pending_trade_payments: HashMap<PaymentId, PendingTradePayment>,

    // In-flight outgoing payments awaiting LDK confirmation
    pending_payments: HashMap<PaymentId, PendingPayment>,

    // Non-blocking daily price update
    daily_prices_receiver: Option<std::sync::mpsc::Receiver<bool>>,
    // ZIP creation runs off-thread; completion is polled from the UI loop.
    backup_receiver: Option<std::sync::mpsc::Receiver<Result<String, String>>>,
    // Startup historical/intraday Kraken backfill — off-thread so it never blocks the first frame.
    historical_backfill_receiver: Option<std::sync::mpsc::Receiver<bool>>,
    // In-flight splice-out esplora lookup; the deduction is applied when it lands.
    pending_splice_deduction: Option<PendingSpliceDeduction>,

    // Bar chart display toggle: false = default (Stable=USD, BTC=BTC), true = swapped
    bar_chart_show_btc: bool,
    bar_chart_anim: f32, // 0.0 = idle, >0 = animating after toggle

    // Balance bar slider: drag to initiate buy/sell trades
    bar_slider_drag_offset: f32,
    bar_slider_dragging: bool,
    bar_slider_at_sell_limit: bool,
    bar_slider_release_at: Option<std::time::Instant>,

    // History tables display toggle: false = USD, true = BTC
    history_show_btc: bool,

    // Detail modals for history rows
    selected_payment: Option<PaymentRecord>,
    selected_trade: Option<TradeRecord>,

    // Seed phrase backup
    show_seed_words: bool,
    saved_mnemonic: Option<String>,

    // Restore wallet modal
    show_restore_modal: bool,
    restore_seed_input: String,
    restore_error: String,

    // Inline copy feedback: button key → moment the value was copied. The UI
    // reads back via `is_copied(key)` and renders "✓ Copied" for ~2 seconds.
    copy_feedback: HashMap<&'static str, std::time::Instant>,

    // Balance flash: set when incoming payment detected, fades over 2s
    payment_flash_at: Option<std::time::Instant>,
    last_known_total_sats: u64,

    // Three-step trade flow: Some(action) = show success screen
    trade_success: Option<TradeAction>,
}

/// Renders a single-line amount text field with iOS-style rounded, light-gray styling.
/// Returns the inner `Response` so callers can check `has_focus()` etc.
fn amount_field(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32) -> egui::Response {
    egui::Frame::new()
        .fill(Color32::from_rgb(242, 242, 247))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin {
            left: 10,
            right: 10,
            top: 7,
            bottom: 7,
        })
        .stroke(egui::Stroke::new(0.5, Color32::from_rgb(210, 210, 215)))
        .show(ui, |ui| {
            ui.add(
                egui::TextEdit::singleline(text)
                    .frame(false)
                    .hint_text(hint)
                    .desired_width(width),
            )
        })
        .inner
}

fn wallet_node_config(lsp_pubkey: PublicKey) -> Config {
    Config {
        anchor_channels_config: AnchorChannelsConfig {
            trusted_peers_no_reserve: vec![lsp_pubkey],
            per_channel_reserve_sats: 25_000,
            // Preserve existing anchor commitments until mobile recovery supports v3 sweeps.
            enable_zero_fee_commitments: false,
        },
        lsps2_max_total_lsp_fee_limit_msat: Some(MAX_TOTAL_LSP_FEE_LIMIT_MSAT),
        ..Default::default()
    }
}

fn wallet_network(name: &str) -> Result<Network, String> {
    Network::from_str(&name.to_ascii_lowercase())
        .map_err(|error| format!("Invalid wallet network {name}: {error}"))
}

/// This wallet supports ordinary Bitcoin addresses, not required BIP21/BIP321 extensions.
/// Validate keys before discarding the query, including percent-encoded required names.
fn validate_bitcoin_uri_requirements(input: &str) -> Result<(), String> {
    if !input.get(..8).is_some_and(|prefix| prefix.eq_ignore_ascii_case("bitcoin:")) {
        return Ok(());
    }
    let Some((_, query)) = input.split_once('?') else { return Ok(()) };
    for pair in query.split('#').next().unwrap_or(query).split('&') {
        let key = pair.split('=').next().unwrap_or("");
        let mut decoded = Vec::new();
        let mut bytes = key.bytes();
        while let Some(byte) = bytes.next() {
            if byte == b'%' {
                let high = bytes.next().and_then(|b| (b as char).to_digit(16));
                let low = bytes.next().and_then(|b| (b as char).to_digit(16));
                match (high, low) {
                    (Some(high), Some(low)) => decoded.push((high * 16 + low) as u8),
                    _ => return Err("Invalid Bitcoin URI parameter encoding".into()),
                }
            } else {
                decoded.push(byte);
            }
        }
        let name = std::str::from_utf8(&decoded)
            .map_err(|_| "Invalid Bitcoin URI parameter encoding".to_string())?;
        if name.to_ascii_lowercase().starts_with("req-") {
            return Err(format!("Unsupported required Bitcoin URI parameter: {name}"));
        }
    }
    Ok(())
}

impl UserApp {
    pub fn new() -> Result<Self, String> {
        println!("Initializing user node...");

        let data_dir = get_user_data_dir();
        std::fs::create_dir_all(&data_dir).map_err(|e| {
            format!(
                "Failed to create user data directory {}: {}",
                data_dir.display(),
                e
            )
        })?;

        let lsp_pubkey = DEFAULT_LSP_PUBKEY
            .parse::<PublicKey>()
            .map_err(|e| format!("Invalid LSP pubkey: {}", e))?;

        let audit_log_path = audit_log_path_for("user");
        set_audit_log_path(&audit_log_path);

        // Trust the LSP peer so no onchain anchor reserve is held for their channel
        let config = wallet_node_config(lsp_pubkey);

        let mut builder = Builder::from_config(config);

        let network = wallet_network(DEFAULT_NETWORK)?;

        println!("[Init] Setting network to: {:?}", network);
        builder.set_network(network);

        let esplora_cfg = EsploraSyncConfig {
            background_sync_config: Some(BackgroundSyncConfig {
                onchain_wallet_sync_interval_secs: ONCHAIN_WALLET_SYNC_INTERVAL_SECS,
                lightning_wallet_sync_interval_secs: LIGHTNING_WALLET_SYNC_INTERVAL_SECS,
                fee_rate_cache_update_interval_secs: FEE_RATE_CACHE_UPDATE_INTERVAL_SECS,
            }),
            ..Default::default()
        };

        builder.set_chain_source_esplora(DEFAULT_CHAIN_URL.to_string(), Some(esplora_cfg));
        builder
            .set_gossip_source_rgs("https://rapidsync.lightningdevkit.org/snapshot/".to_string());
        builder.set_storage_dir_path(data_dir.to_string_lossy().into_owned());
        builder
            .set_listening_addresses(vec![format!("127.0.0.1:{}", DEFAULT_USER_PORT)
                .parse()
                .unwrap()])
            .unwrap();
        let _ = builder.set_node_alias(DEFAULT_USER_ALIAS.to_string());

        // Let's set up our LSP
        let lsp_address = DEFAULT_LSP_ADDRESS
            .parse::<SocketAddress>()
            .map_err(|e| format!("Invalid LSP address: {}", e))?;

        builder.add_liquidity_source(lsp_pubkey, lsp_address, None, true);

        // Determine mnemonic for wallet
        let seed_phrase_path = data_dir.join("seed_phrase");
        let keys_seed_path = data_dir.join("keys_seed");
        for secret_path in [&seed_phrase_path, &keys_seed_path] {
            if secret_path.exists() {
                restrict_secret_file_permissions(secret_path).map_err(|e| {
                    format!(
                        "Failed to secure wallet secret {}: {}",
                        secret_path.display(),
                        e
                    )
                })?;
            }
        }
        let mut mnemonic_words: Option<String> = None;
        let mut node_entropy: Option<ldk_node::entropy::NodeEntropy> = None;

        if seed_phrase_path.exists() {
            // Existing wallet — re-read saved mnemonic
            if let Ok(saved) = std::fs::read_to_string(&seed_phrase_path) {
                let trimmed = saved.trim().to_string();
                if !trimmed.is_empty() {
                    let mnemonic = ldk_node::bip39::Mnemonic::from_str(&trimmed)
                        .expect("Invalid saved mnemonic");
                    let entropy =
                        ldk_node::entropy::NodeEntropy::from_bip39_mnemonic(mnemonic, None);
                    node_entropy = Some(entropy);
                    mnemonic_words = Some(trimmed);
                }
            }
        } else if !keys_seed_path.exists() {
            // Truly new wallet — no seed_phrase, no keys_seed
            for name in [
                "ldk_node_data.sqlite",
                "ldk_node_data.sqlite-wal",
                "ldk_node_data.sqlite-shm",
            ] {
                std::fs::remove_file(data_dir.join(name)).ok();
            }
            let mnemonic = ldk_node::bip39::Mnemonic::generate(ldk_node::bip39::WordCount::Words24)
                .map_err(|e| format!("Failed to generate wallet mnemonic: {e}"))?;
            let words = mnemonic.to_string();
            write_secret_file(&seed_phrase_path, &words).expect("Failed to save seed phrase");
            let entropy = ldk_node::entropy::NodeEntropy::from_bip39_mnemonic(mnemonic, None);
            node_entropy = Some(entropy);
            mnemonic_words = Some(words);
        }
        // Only remaining case: keys_seed exists but no seed_phrase → pre-upgrade wallet

        // Use provided entropy or fall back to seed file
        let entropy = node_entropy.unwrap_or_else(|| {
            ldk_node::entropy::NodeEntropy::from_seed_path(
                keys_seed_path.to_string_lossy().to_string(),
            )
            .expect("Failed to load seed")
        });
        let node = Arc::new(builder.build(entropy).expect("Failed to build node"));
        node.start().expect("Failed to start node");

        println!("User node started: {}", node.node_id());

        // And the LSP
        if let Ok(socket_addr) = SocketAddress::from_str(DEFAULT_LSP_ADDRESS) {
            if let Err(e) = node.connect(lsp_pubkey, socket_addr, true) {
                println!("Failed to connect to LSP node: {}", e);
            }
        }

        // Use non-blocking cache read at startup - background thread will fetch price
        let btc_price = get_cached_price_no_fetch();

        // Set initial timestamp if we have a valid cached price
        let initial_timestamp = if btc_price > 0.0 {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0)
        } else {
            0
        };

        let sc_init = StableChannel {
            channel_id: ldk_node::lightning::ln::types::ChannelId::from_bytes([0; 32]),
            user_channel_id: 0,
            counterparty: lsp_pubkey,
            is_stable_receiver: true,
            expected_usd: USD::from_f64(0.0),
            expected_btc: Bitcoin::from_sats(0),
            stable_receiver_btc: Bitcoin::default(),
            stable_receiver_usd: USD::default(),
            stable_provider_btc: Bitcoin::default(),
            stable_provider_usd: USD::default(),
            latest_price: btc_price,
            risk_level: 0,
            payment_made: false,
            timestamp: initial_timestamp,
            formatted_datetime: "2021-06-01 12:00:00".to_string(),
            sc_dir: "/".to_string(),
            prices: String::new(),
            onchain_btc: Bitcoin::from_sats(0),
            onchain_usd: USD(0.0),
            note: Some(String::new()),
            native_channel_btc: Bitcoin::from_sats(0),
            backing_sats: 0,
            native_sats: 0,
            last_stability_payment: 0,
        };
        let stable_channel = Arc::new(Mutex::new(sc_init));

        let show_onboarding = false;

        // Initialize SQLite database
        let db =
            Database::open(&data_dir).map_err(|e| format!("Failed to open database: {}", e))?;
        let startup_now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .min(i64::MAX as u64) as i64;
        let _ = db.mark_unresolved_trades_unknown(startup_now);

        // Mempool websocket: idle until the first receive address is tracked; events are
        // consumed by a thread spawned in start_background_if_needed().
        let (ws_tx, ws_events) = std::sync::mpsc::channel();
        let mempool_ws = stable_channels::mempool_ws::MempoolWs::start(ws_tx);

        let mut app = Self {
            node: Arc::clone(&node),
            status_message: String::new(),
            invoice_result: String::new(),
            show_onboarding,
            qr_texture: None,
            onchain_qr_texture: None,
            waiting_for_payment: false,
            trigger_fund_wallet: false,
            fund_tab: FundTab::Lightning,
            stable_channel: Arc::clone(&stable_channel),
            background_started: false,
            mempool_ws,
            ws_events: Some(ws_events),
            btc_price,
            invoice_amount: "0".to_string(),
            jit_amount_input: String::new(),
            jit_choice_open: false,
            jit_fixed_mode: false,
            invoice_to_pay: String::new(),
            on_chain_address: String::new(),
            on_chain_amount: "0".to_string(),
            onchain_send_address: String::new(),
            onchain_send_amount: String::new(),
            pending_splice: Arc::new(std::sync::Mutex::new(None)),
            auto_splice_in_progress: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            auto_splice_onchain_at_start: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            pending_outbound_onchain_sats: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            show_onchain_receive: false,
            show_onchain_send: false,
            lightning_balance_btc: 0.0,
            onchain_balance_btc: 0.0,
            lightning_balance_usd: 0.0,
            onchain_balance_usd: 0.0,
            total_balance_btc: 0.0,
            total_balance_usd: 0.0,
            cached_fee_rate: None,
            fee_rate_receiver: None,
            show_log_window: false,
            show_diagnostics_window: false,
            log_contents: String::new(),
            log_last_read: std::time::Instant::now(),
            audit_log_path,
            show_advanced: false,
            settings_show_sats: true,
            balance_last_update: std::time::Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(std::time::Instant::now),
            confirm_close_popup: false,
            show_confirm_trade: false,
            trade_amount_input: String::new(),
            pending_trade: None,
            trade_error: String::new(),
            db,
            toasts: Vec::new(),
            network,
            current_tab: Tab::Home,
            show_transfer_modal: false,
            show_buy_modal: false,
            show_sell_modal: false,
            modal_opened_at: std::time::Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(std::time::Instant::now),
            transfer_tab: TransferTab::Send,
            send_input: String::new(),
            send_all: false,
            send_amount: String::new(),
            send_amount_usd: String::new(),
            send_amount_editing: true,
            send_error: String::new(),
            bolt12_offer: String::new(),
            show_lightning_receive: false,
            lightning_receive_amount: String::new(),
            lightning_receive_amount_usd: String::new(),
            lightning_receive_editing_btc: true,
            lightning_receive_invoice: String::new(),
            lightning_receive_qr: None,
            lightning_receive_error: String::new(),
            jit_specify_amount: false,
            chart_period: ChartPeriod::Month1,
            chart_prices: Vec::new(),
            // checked_sub guards against Windows panics where Instant origin =
            // system boot. Subtracting a duration larger than uptime underflows.
            // Fallback (Instant::now()) means the first refresh fires after the
            // normal interval instead of immediately — acceptable trade-off.
            chart_last_update: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(3600))
                .unwrap_or_else(std::time::Instant::now),
            intraday_prices: Vec::new(),
            last_price_record: std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(300))
                .unwrap_or_else(std::time::Instant::now),
            started_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
            is_syncing: true, // Always start syncing until we have price AND balance data
            pending_trade_payments: HashMap::new(),
            pending_payments: HashMap::new(),
            daily_prices_receiver: None,
            backup_receiver: None,
            historical_backfill_receiver: None,
            pending_splice_deduction: None,
            bar_chart_show_btc: false,
            bar_chart_anim: 0.0,
            bar_slider_drag_offset: 0.0,
            bar_slider_dragging: false,
            bar_slider_at_sell_limit: false,
            bar_slider_release_at: None,
            history_show_btc: false,
            selected_payment: None,
            selected_trade: None,
            show_seed_words: false,
            saved_mnemonic: mnemonic_words,
            show_restore_modal: false,
            restore_seed_input: String::new(),
            restore_error: String::new(),
            copy_feedback: HashMap::new(),
            payment_flash_at: None,
            last_known_total_sats: 0,
            trade_success: None,
        };

        // Backfill historical + intraday prices from Kraken on a background thread so a
        // slow/hung feed can't block startup before the first frame.
        app.start_historical_backfill();

        // Load whatever is already in the DB immediately (non-blocking); the chart
        // refreshes when the backfill thread completes.
        app.load_chart_data();

        {
            let mut sc = app.stable_channel.lock().unwrap();
            update_balances(&app.node, &mut sc);
        }

        // Load persisted channel settings from database
        app.load_channel_settings();

        // Background thread is started via start_background_if_needed() in the update loop

        Ok(app)
    }

    fn start_background_if_needed(&mut self) {
        if self.background_started {
            return;
        }

        // Websocket events: record receives at mempool-sighting time (pending, later
        // completed by the balance-delta path), fail rows on RBF/eviction.
        if let Some(ws_rx) = self.ws_events.take() {
            let ws_db = self.db.clone();
            std::thread::spawn(move || {
                for event in ws_rx {
                    match event {
                        stable_channels::mempool_ws::WsEvent::Receive {
                            address,
                            txid,
                            amount_sats,
                        } => {
                            let (amount_usd, price) = history_valuation(amount_sats * 1000);
                            // Atomic txid-dedup + insert; the balance-delta path can race
                            // this without producing a second row.
                            let recorded = ws_db
                                .record_websocket_receive(
                                    &txid,
                                    &address,
                                    amount_sats * 1000,
                                    amount_usd,
                                    price,
                                )
                                .unwrap_or(false);
                            if recorded {
                                audit_event(
                                    "WEBSOCKET_INSTANT_PAYMENT_RECORDED",
                                    json!({ "txid": txid, "amount_sats": amount_sats }),
                                );
                            }
                        }
                        stable_channels::mempool_ws::WsEvent::Removed { address, txid } => {
                            let failed = ws_db.fail_payment_by_txid(&txid).unwrap_or(false);
                            audit_event(
                                "WEBSOCKET_RBF_FAILED_PAYMENT",
                                json!({ "txid": txid, "address": address, "row_failed": failed }),
                            );
                        }
                    }
                }
            });
        }

        let node_arc = Arc::clone(&self.node);
        let sc_arc = Arc::clone(&self.stable_channel);
        let db = self.db.clone();
        let splice_flag = Arc::clone(&self.auto_splice_in_progress);
        let splice_onchain_start = Arc::clone(&self.auto_splice_onchain_at_start);
        let started_unix = self.started_unix;
        let pending_splice = Arc::clone(&self.pending_splice);

        std::thread::spawn(move || {
            fn current_unix_time() -> i64 {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs()
                    .try_into()
                    .unwrap_or(0)
            }

            let mut prev_onchain_sats: u64 = node_arc.list_balances().total_onchain_balance_sats;
            // Deposits whose LDK payment entry updated after this moment are "new" for the
            // insert fallback; older entries are history and must not re-materialize as rows.
            let thread_started_unix: u64 = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            // When a balance rise first went unexplained by any txid; bounds the deferral
            // before the anonymous-aggregate fallback records it.
            let mut unexplained_since: Option<std::time::Instant> = None;
            // History rows recorded after this moment without a fresh price are priced at the next one.
            let mut priced_since = started_unix;

            loop {
                // Refresh the shared price state outside the channel lock. This preserves the
                // last display value through transient failures while honoring accounting
                // quarantine for validated large-move conflicts.
                let price = stable_channels::price_feeds::refresh_cached_price()
                    .ok()
                    .filter(|price| *price > 0.0);
                if let Some(price) = price {
                    let now = current_unix_time();
                    match db.fill_unpriced_payments(price, priced_since) {
                        Ok(filled) => {
                            if filled > 0 {
                                audit_event("UNPRICED_PAYMENTS_PRICED", json!({ "rows": filled, "price": price }));
                            }
                            priced_since = now;
                        }
                        Err(e) => audit_event("UNPRICED_PAYMENTS_PRICE_FAILED", json!({ "error": e.to_string() })),
                    }
                }

                // Automatic stability payments require a freshly validated consensus price.
                // The last trusted cached price remains available to the UI during an outage.
                if let Some(price) = price {
                    let mut payment_sent = false;

                    // Brief lock to update values
                    if let Ok(mut sc) = sc_arc.lock() {
                        if !node_arc.list_channels().is_empty() {
                            stable_channels::stable::update_balances(&node_arc, &mut sc);
                            if stable_channels::stable::repair_overbacked_allocation_if_safe(
                                &node_arc, &mut sc, price,
                            )
                            .is_some()
                            {
                                if let Err(e) = db.save_channel(
                                    &sc.channel_id.to_string(),
                                    &format!("{}", sc.user_channel_id),
                                    sc.expected_usd.0,
                                    sc.backing_sats,
                                    sc.native_sats,
                                    sc.note.as_deref(),
                                ) {
                                    audit_event(
                                        "OVERBACKED_REPAIR_PERSIST_FAILED",
                                        json!({
                                            "user_channel_id": format!("{}", sc.user_channel_id),
                                            "error": e.to_string(),
                                        }),
                                    );
                                }
                            }

                            if let Some(payment_info) =
                                stable_channels::stable::check_stability(&node_arc, &mut sc, price)
                            {
                                // Record sent stability payment as pending (confirmed on PaymentSuccessful)
                                let amount_usd =
                                    (payment_info.amount_msat as f64 / 1000.0 / 100_000_000.0)
                                        * payment_info.btc_price;
                                if let Err(e) = db.record_pending_stability_payment(
                                    &payment_info.payment_id,
                                    payment_info.amount_msat,
                                    Some(amount_usd),
                                    payment_info.btc_price,
                                    &payment_info.counterparty,
                                    &sc.channel_id.to_string(),
                                    &format!("{}", sc.user_channel_id),
                                    sc.expected_usd.0,
                                    payment_info.backing_sats_before,
                                    payment_info.backing_sats_after,
                                    sc.native_sats,
                                    sc.note.as_deref(),
                                ) {
                                    audit_event(
                                        "STABILITY_PAYMENT_PERSIST_FAILED",
                                        json!({
                                            "payment_id": payment_info.payment_id,
                                            "user_channel_id": format!("{}", sc.user_channel_id),
                                            "backing_sats_before": payment_info.backing_sats_before,
                                            "backing_sats_after": payment_info.backing_sats_after,
                                            "error": e.to_string(),
                                        }),
                                    );
                                }
                                payment_sent = true;
                            }
                            stable_channels::stable::update_balances(&node_arc, &mut sc);
                        }
                        sc.latest_price = price;
                        sc.timestamp = current_unix_time();
                    }

                    // After a stability payment, drop the lock and wait for
                    // LDK's background processor to persist the ChannelManager.
                    // Without this, a crash/restart can find the ChannelMonitor
                    // ahead of the ChannelManager, causing a force close.
                    if payment_sent {
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }

                // Housekeeping must continue during a price-feed outage. Only the optional USD
                // metadata depends on price; balance observations and splice completion do not.
                'housekeeping: {
                    // Balance FIRST, payments second: the payments snapshot can then only be
                    // fresher than the balance it must explain, so a sync landing between the
                    // two reads can no longer produce a delta whose txid is missing from the
                    // snapshot (which is what used to recreate the anonymous fallback row).
                    let current_onchain = node_arc.list_balances().total_onchain_balance_sats;

                    // Completion is keyed to LDK's confirmation view, never to mempool or
                    // balance sight: sweep every inbound on-chain payment LDK reports
                    // Succeeded (confirmed) and complete its row. Confirmation is authoritative
                    // even if a prior mempool eviction marked the row failed. The sweep covers
                    // every deposit, not just the latest.
                    let mut new_deposits: Vec<(String, u64, PaymentStatus)> = Vec::new();
                    let payments = match crate::payment_history::list_all_payments(&node_arc) {
                        Ok(payments) => payments,
                        Err(error) => {
                            // Keep the balance watermark and anonymous-deposit timer untouched.
                            // Missing history cannot justify a new deposit or completed payment.
                            audit_event("ONCHAIN_HISTORY_UNAVAILABLE", json!({ "error": error }));
                            break 'housekeeping;
                        }
                    };
                    for p in payments {
                        let PaymentKind::Onchain { ref txid, .. } = p.kind else {
                            continue;
                        };
                        let txid = txid.to_string();
                        if p.direction == PaymentDirection::Inbound {
                            if p.status == PaymentStatus::Succeeded {
                                if let Err(e) = db.complete_payment_by_txid(&txid) {
                                    audit_event(
                                        "ONCHAIN_DEPOSIT_COMPLETION_FAILED",
                                        json!({ "txid": txid, "error": e.to_string() }),
                                    );
                                }
                            }
                            if p.latest_update_timestamp >= thread_started_unix {
                                new_deposits.push((txid, p.amount_msat.unwrap_or(0), p.status));
                            }
                        } else if p.direction == PaymentDirection::Outbound
                            && p.status == PaymentStatus::Succeeded
                        {
                            if let Err(e) = db.update_payment_confirmations(&txid, 6, "completed") {
                                audit_event(
                                    "ONCHAIN_OUTBOUND_CONFIRMATION_FAILED",
                                    json!({ "txid": txid, "error": e.to_string() }),
                                );
                            }
                        }
                    }

                    let is_splicing = splice_flag.load(std::sync::atomic::Ordering::Relaxed);
                    if current_onchain > prev_onchain_sats && !is_splicing {
                        let deposit_sats = current_onchain - prev_onchain_sats;
                        // One row per LDK-reported deposit the websocket did not already
                        // record, with LDK's own amount and confirmation-derived status —
                        // an unconfirmed deposit is pending until the sweep above
                        // completes it.
                        let mut covered = false;
                        let mut persistence_failed = false;
                        // Node 0.8 lists newest first. Append older deposits first so the
                        // database's insertion order still puts the newest deposit on top.
                        for (txid, ldk_amount_msat, status) in new_deposits.iter().rev() {
                            match db.payment_txid_exists(txid) {
                                Ok(true) => {
                                    covered = true;
                                    continue;
                                }
                                Ok(false) => {}
                                Err(e) => {
                                    persistence_failed = true;
                                    audit_event(
                                        "ONCHAIN_DEPOSIT_PERSIST_FAILED",
                                        json!({ "txid": txid, "error": e.to_string() }),
                                    );
                                    continue;
                                }
                            }
                            let amount_msat = if *ldk_amount_msat > 0 {
                                *ldk_amount_msat
                            } else {
                                deposit_sats * 1000
                            };
                            let amount_usd = price.map(|value| {
                                amount_msat as f64 / 1000.0 / SATS_IN_BTC as f64 * value
                            });
                            let row_status = if *status == PaymentStatus::Succeeded {
                                "completed"
                            } else {
                                "pending"
                            };
                            match db.record_payment(
                                Some(&format!("onchain_receive_{txid}")),
                                "onchain",
                                "received",
                                amount_msat,
                                amount_usd,
                                price,
                                None,
                                row_status,
                                Some(txid),
                                None,
                            ) {
                                Ok(_) => covered = true,
                                Err(e) => {
                                    persistence_failed = true;
                                    audit_event(
                                        "ONCHAIN_DEPOSIT_PERSIST_FAILED",
                                        json!({ "txid": txid, "error": e.to_string() }),
                                    );
                                }
                            }
                        }
                        if persistence_failed {
                            audit_event(
                                "ONCHAIN_DEPOSIT_DEFERRED",
                                json!({
                                    "amount_sats": deposit_sats,
                                    "secs_waited": unexplained_since.map_or(0, |since| since.elapsed().as_secs()),
                                    "reason": "database_error",
                                }),
                            );
                        } else if covered {
                            unexplained_since = None;
                            audit_event(
                                "ONCHAIN_DEPOSIT_DETECTED",
                                json!({
                                    "amount_sats": deposit_sats,
                                    "prev_onchain": prev_onchain_sats,
                                    "new_onchain": current_onchain,
                                    "ldk_reported_deposits": new_deposits.len(),
                                }),
                            );
                            prev_onchain_sats = current_onchain;
                        } else if !record_unexplained_deposit_now(&mut unexplained_since, std::time::Instant::now()) {
                            // Nothing names this delta yet. Hold the watermark and retry:
                            // LDK's payment list usually surfaces the entry within a tick,
                            // at which point it records per-txid instead of as an
                            // anonymous aggregate.
                            audit_event(
                                "ONCHAIN_DEPOSIT_DEFERRED",
                                json!({
                                    "amount_sats": deposit_sats,
                                    "secs_waited": unexplained_since.map_or(0, |since| since.elapsed().as_secs()),
                                }),
                            );
                        } else {
                            // Bounded fallback (ANONYMOUS_DEPOSIT_GRACE_SECS): a balance rise LDK never names
                            // as a payment still gets recorded — txid-less and completed
                            // (pre-websocket behavior). It cannot be RBF-tracked without
                            // an identity.
                            let amount_usd =
                                price.map(|value| deposit_sats as f64 / 100_000_000.0 * value);
                            match db.record_payment(
                                None,
                                "onchain",
                                "received",
                                deposit_sats * 1000,
                                amount_usd,
                                price,
                                None,
                                "completed",
                                None,
                                None,
                            ) {
                                Ok(_) => {
                                    unexplained_since = None;
                                    audit_event(
                                        "ONCHAIN_DEPOSIT_DETECTED",
                                        json!({
                                            "amount_sats": deposit_sats,
                                            "prev_onchain": prev_onchain_sats,
                                            "new_onchain": current_onchain,
                                            "ldk_reported_deposits": new_deposits.len(),
                                            "anonymous_fallback": true,
                                        }),
                                    );
                                    prev_onchain_sats = current_onchain;
                                }
                                Err(e) => audit_event(
                                    "ONCHAIN_DEPOSIT_PERSIST_FAILED",
                                    json!({ "txid": null, "error": e.to_string() }),
                                ),
                            }
                        }
                    } else {
                        unexplained_since = None;
                        prev_onchain_sats = current_onchain;
                    }
                }

                // A wallet spend precedes channel lock when the peer requires confirmations.
                // Conversely, zero-conf lock can precede wallet sync. Require both observations.
                if splice_flag.load(std::sync::atomic::Ordering::Relaxed) {
                    let current = node_arc.list_balances().total_onchain_balance_sats;
                    let channels = node_arc.list_channels();
                    if let Ok(mut pending) = pending_splice.lock() {
                        if let Some(splice) = pending.as_ref() {
                            let live_channel = channels.iter()
                                .find(|ch| ch.user_channel_id.0 == splice.user_channel_id)
                                .and_then(|ch| ch.funding_txo.map(|funding| {
                                    (ch.user_channel_id.0, funding, ch.is_channel_ready)
                                }));
                            if splice.splice_in_complete(current, live_channel) {
                                audit_event(
                                    "AUTO_SPLICE_CONFIRMED",
                                    json!({
                                        "prev_onchain": splice.onchain_sats_at_start,
                                        "new_onchain": current,
                                        "funding_txo": splice.new_funding_txo.map(|o| o.to_string()),
                                    }),
                                );
                                *pending = None;
                                splice_onchain_start.store(0, std::sync::atomic::Ordering::Relaxed);
                                splice_flag.store(false, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                }

                std::thread::sleep(stable_channels::price_feeds::next_refresh_wait(BALANCE_UPDATE_INTERVAL_SECS));
            }
        });

        self.background_started = true;
    }

    fn get_jit_invoice(&mut self, ctx: &egui::Context, amount_sats: Option<u64>) {
        println!(
            "[DEBUG] get_jit_invoice called (amount_sats={:?})",
            amount_sats
        );
        let description = ldk_node::lightning_invoice::Bolt11InvoiceDescription::Direct(
            ldk_node::lightning_invoice::Description::new(
                "Stable Channel Wallet onboarding".to_string(),
            )
            .unwrap(),
        );

        let result = match amount_sats {
            Some(sats) => {
                let amount_msat = sats * 1000;
                self.node.bolt11_payment().receive_via_jit_channel(
                    amount_msat,
                    &description,
                    INVOICE_EXPIRY_SECS,
                )
            }
            None => self
                .node
                .bolt11_payment()
                .receive_variable_amount_via_jit_channel(
                    &description,
                    INVOICE_EXPIRY_SECS,
                ),
        };
        println!("[DEBUG] JIT invoice result: {:?}", result.is_ok());

        audit_event(
            "JIT_INVOICE_ATTEMPT",
            match amount_sats {
                Some(s) => json!({"type": "fixed_amount", "amount_sats": s}),
                None => json!({"type": "variable_amount"}),
            },
        );

        match result {
            Ok(invoice) => {
                self.invoice_result = invoice.to_string();
                audit_event(
                    "JIT_INVOICE_GENERATED",
                    json!({
                        "invoice": self.invoice_result,
                        "type": "variable_amount"
                    }),
                );
                self.qr_texture = Self::generate_qr_texture(&self.invoice_result, ctx, "qr_code");
                if self.qr_texture.is_some() {
                    self.status_message =
                        "Invoice generated. Pay it to create a JIT channel.".to_string();
                } else {
                    audit_event(
                        "QR_GENERATION_FAILED",
                        json!({
                            "context": "jit_onboarding",
                            "payload_len": self.invoice_result.len()
                        }),
                    );
                    self.status_message =
                        "Invoice generated, but its QR code could not be rendered.".to_string();
                    self.show_toast("QR code unavailable", "!");
                }
                self.waiting_for_payment = true;
            }
            Err(e) => {
                println!("[DEBUG] JIT invoice ERROR: {:?}", e);
                audit_event(
                    "JIT_INVOICE_FAILED",
                    json!({
                        "error": format!("{e}")
                    }),
                );
                self.invoice_result = format!("Error: {e:?}");
                self.status_message = format!("Failed to generate invoice: {}", e);
                self.show_toast("Invoice failed", "!");
            }
        }
    }

    pub fn generate_invoice(&mut self) -> bool {
        if let Ok(amount) = self.invoice_amount.parse::<u64>() {
            let msats = amount * 1000;
            match self.node.bolt11_payment().receive(
                msats,
                &ldk_node::lightning_invoice::Bolt11InvoiceDescription::Direct(
                    ldk_node::lightning_invoice::Description::new("Invoice".to_string()).unwrap(),
                ),
                INVOICE_EXPIRY_SECS,
            ) {
                Ok(invoice) => {
                    self.invoice_result = invoice.to_string();
                    self.status_message = "Invoice generated".to_string();
                    audit_event(
                        "INVOICE_GENERATED",
                        json!({
                            "amount_msats": msats,
                            "invoice": self.invoice_result
                        }),
                    );
                    true
                }
                Err(e) => {
                    self.status_message = format!("Error: {}", e);
                    audit_event(
                        "INVOICE_GENERATION_FAILED",
                        json!({
                            "amount_msats": msats,
                            "error": format!("{e}")
                        }),
                    );
                    false
                }
            }
        } else {
            self.status_message = "Invalid amount".to_string();
            audit_event(
                "INVOICE_INPUT_INVALID",
                json!({
                    "raw_input": self.invoice_amount
                }),
            );
            false
        }
    }

    /// Generate a Lightning invoice with QR code for the transfer modal
    fn generate_lightning_receive_invoice(&mut self, ctx: &egui::Context) {
        let btc_val = self.lightning_receive_amount.parse::<f64>().unwrap_or(0.0);
        if btc_val <= 0.0 {
            self.status_message = "Enter an amount in BTC".to_string();
            return;
        }
        let amount_sats = (btc_val * 100_000_000.0) as u64;

        let msats = amount_sats * 1000;
        match self.node.bolt11_payment().receive(
            msats,
            &ldk_node::lightning_invoice::Bolt11InvoiceDescription::Direct(
                ldk_node::lightning_invoice::Description::new("Lightning payment".to_string())
                    .unwrap(),
            ),
            INVOICE_EXPIRY_SECS,
        ) {
            Ok(invoice) => {
                self.lightning_receive_invoice = invoice.to_string();
                audit_event(
                    "LIGHTNING_RECEIVE_INVOICE",
                    json!({
                        "amount_sats": amount_sats,
                        "invoice": self.lightning_receive_invoice
                    }),
                );

                self.lightning_receive_qr = Self::generate_qr_texture(
                    &self.lightning_receive_invoice,
                    ctx,
                    "lightning_receive_qr",
                );
                if self.lightning_receive_qr.is_some() {
                    self.lightning_receive_error.clear();
                } else {
                    self.lightning_receive_error =
                        "Invoice ready, but its QR code could not be rendered.".to_string();
                    audit_event(
                        "QR_GENERATION_FAILED",
                        json!({
                            "context": "lightning_receive",
                            "payload_len": self.lightning_receive_invoice.len()
                        }),
                    );
                }
                self.show_lightning_receive = true;
            }
            Err(e) => {
                self.status_message = format!("Failed to generate invoice: {}", e);
                audit_event(
                    "LIGHTNING_RECEIVE_FAILED",
                    json!({
                        "error": format!("{e}")
                    }),
                );
            }
        }
    }

    fn generate_jit_ln_invoice(&mut self, ctx: &egui::Context, amount_sats: Option<u64>) {
        let description = ldk_node::lightning_invoice::Bolt11InvoiceDescription::Direct(
            ldk_node::lightning_invoice::Description::new("Stable Channel Wallet".to_string())
                .unwrap(),
        );
        let result = match amount_sats {
            Some(sats) => {
                let msats = sats * 1000;
                self.node.bolt11_payment().receive_via_jit_channel(
                    msats,
                    &description,
                    INVOICE_EXPIRY_SECS,
                )
            }
            None => self
                .node
                .bolt11_payment()
                .receive_variable_amount_via_jit_channel(
                    &description,
                    INVOICE_EXPIRY_SECS,
                ),
        };
        match result {
            Ok(invoice) => {
                self.lightning_receive_invoice = invoice.to_string();
                self.lightning_receive_qr = Self::generate_qr_texture(
                    &self.lightning_receive_invoice,
                    ctx,
                    "lightning_receive_qr",
                );
                if self.lightning_receive_qr.is_some() {
                    self.lightning_receive_error.clear();
                } else {
                    self.lightning_receive_error =
                        "Invoice ready, but its QR code could not be rendered.".to_string();
                    audit_event(
                        "QR_GENERATION_FAILED",
                        json!({
                            "context": "jit_receive",
                            "payload_len": self.lightning_receive_invoice.len()
                        }),
                    );
                }
                self.show_lightning_receive = true;
            }
            Err(e) => {
                self.lightning_receive_error = format!("Could not generate invoice: {}", e);
            }
        }
    }

    /// Block a spend that would consume an actionable stability surplus owed to the LSP.
    /// Spends covered by the native balance or by the stable target itself always pass;
    /// fails open when no trusted price is available, like the trade full-exit guard.
    fn ensure_no_unsettled_surplus(&self, amount_msat: u64) -> Result<(), String> {
        let sc = self.stable_channel.lock().unwrap();
        let price = get_fresh_cached_price_no_fetch();
        if stable::spend_consumes_lsp_surplus(&sc, price, amount_msat) {
            let owed_usd =
                sc.backing_sats as f64 / SATS_IN_BTC as f64 * price - sc.expected_usd.0;
            return Err(format!(
                "A stability payment of {} to the LSP is still settling — retry this payment shortly.",
                Self::format_price(owed_usd)
            ));
        }
        Ok(())
    }

    pub fn pay_invoice(&mut self) -> bool {
        match Bolt11Invoice::from_str(&self.invoice_to_pay) {
            Ok(invoice) => {
                if let Err(reason) = self
                    .ensure_no_unsettled_surplus(invoice.amount_milli_satoshis().unwrap_or(0))
                {
                    self.status_message = reason;
                    return false;
                }
                match self.node.bolt11_payment().send(&invoice, None) {
                    Ok(_payment_id) => {
                        let amount_text = invoice
                            .amount_milli_satoshis()
                            .map(|msat| {
                                if self.btc_price > 0.0 {
                                    let usd =
                                        msat as f64 / 1000.0 / SATS_IN_BTC as f64 * self.btc_price;
                                    format!("Payment sent: {}", Self::format_price(usd))
                                } else {
                                    format!("Payment sent: {}", Self::format_msats_as_btc(msat))
                                }
                            })
                            .unwrap_or_else(|| "Payment sent".to_string());
                        self.status_message = amount_text;
                        self.invoice_to_pay.clear();
                        self.update_balances();
                        true
                    }
                    Err(e) => {
                        self.status_message = format!("Payment error: {}", e);
                        false
                    }
                }
            }
            Err(e) => {
                self.status_message = format!("Invalid invoice: {}", e);
                false
            }
        }
    }

    /// Unified send: auto-detects bolt11, bolt12, or onchain address from self.send_input
    fn send_unified(&mut self) -> bool {
        let input = self.send_input.trim().to_string();
        if input.is_empty() {
            self.send_error = "Paste an address, invoice, or offer".to_string();
            return false;
        }

        let input = collapse_double_paste(input);

        let lower = input.to_lowercase();

        // Try Bolt11 invoice
        if lower.starts_with("lnbc") || lower.starts_with("lntb") || lower.starts_with("lightning:") || lower.starts_with("lightning://") {
            let invoice_str = if lower.starts_with("lightning://") {
                &input[12..]
            } else if lower.starts_with("lightning:") {
                &input[10..]
            } else {
                &input
            };
            match Bolt11Invoice::from_str(invoice_str) {
                Ok(invoice) => {
                    // Check if we have an active channel before attempting payment
                    let has_channel = self.node.list_channels().iter().any(|c| c.is_channel_ready);
                    if !has_channel {
                        self.send_error =
                            "No Lightning channel open. Fund your wallet first.".to_string();
                        return false;
                    }
                    let invoice_amount_msat = invoice.amount_milli_satoshis();
                    let amount_msat = if let Some(amount_msat) = invoice_amount_msat {
                        amount_msat
                    } else {
                        match btc_amount_to_msat(&self.send_amount) {
                            Some(amount_msat) => amount_msat,
                            None => {
                                self.send_error = "Enter an amount in BTC".to_string();
                                return false;
                            }
                        }
                    };
                    if let Err(reason) = self.ensure_no_unsettled_surplus(amount_msat) {
                        self.send_error = reason;
                        return false;
                    }
                    let result = if invoice_amount_msat.is_some() {
                        self.node.bolt11_payment().send(&invoice, None)
                    } else {
                        self.node
                            .bolt11_payment()
                            .send_using_amount(&invoice, amount_msat, None)
                    };
                    match result {
                        Ok(payment_id) => {
                            let (amount_usd, btc_price_opt) = history_valuation(amount_msat);
                            let payment_id_str = format!("{payment_id}");
                            if let Ok(db_id) = self.db.record_payment(
                                Some(&payment_id_str),
                                "lightning",
                                "sent",
                                amount_msat,
                                amount_usd,
                                btc_price_opt,
                                None,
                                "pending",
                                None,
                                None,
                            ) {
                                self.pending_payments.insert(
                                    payment_id,
                                    PendingPayment {
                                        payment_db_id: db_id,
                                        amount_msat,
                                        amount_usd,
                                    },
                                );
                            }
                            self.status_message = "Payment pending...".to_string();
                            self.send_input.clear();
                            self.send_amount.clear();
                            self.send_error.clear();
                            self.update_balances();
                            return true;
                        }
                        Err(e) => {
                            self.send_error = format!("Payment failed: {}", e);
                            return false;
                        }
                    }
                }
                Err(e) => {
                    self.send_error = format!("Invalid invoice: {}", e);
                    return false;
                }
            }
        }

        // Try Bolt12 offer
        if lower.starts_with("lno1") {
            let has_channel = self.node.list_channels().iter().any(|c| c.is_channel_ready);
            if !has_channel {
                self.send_error = "No Lightning channel open. Fund your wallet first.".to_string();
                return false;
            }
            match Offer::from_str(&input) {
                Ok(offer) => {
                    let amount_msat = match btc_amount_to_msat(&self.send_amount) {
                        Some(amount_msat) => amount_msat,
                        None => {
                            self.send_error = "Enter an amount in BTC".to_string();
                            return false;
                        }
                    };
                    if let Err(reason) = self.ensure_no_unsettled_surplus(amount_msat) {
                        self.send_error = reason;
                        return false;
                    }
                    match self.node.bolt12_payment().send_using_amount(
                        &offer,
                        amount_msat,
                        None,
                        None,
                        None,
                    ) {
                        Ok(payment_id) => {
                            let (amount_usd, btc_price_opt) = history_valuation(amount_msat);
                            let payment_id_str = format!("{payment_id}");
                            if let Ok(db_id) = self.db.record_payment(
                                Some(&payment_id_str),
                                "lightning",
                                "sent",
                                amount_msat,
                                amount_usd,
                                btc_price_opt,
                                None,
                                "pending",
                                None,
                                None,
                            ) {
                                self.pending_payments.insert(
                                    payment_id,
                                    PendingPayment {
                                        payment_db_id: db_id,
                                        amount_msat,
                                        amount_usd,
                                    },
                                );
                            }
                            self.status_message = "Payment pending...".to_string();
                            self.send_input.clear();
                            self.send_amount.clear();
                            self.send_error.clear();
                            self.update_balances();
                            return true;
                        }
                        Err(e) => {
                            self.send_error = format!("Bolt12 payment failed: {}", e);
                            return false;
                        }
                    }
                }
                Err(e) => {
                    self.send_error = format!("Invalid offer: {:?}", e);
                    return false;
                }
            }
        }

        // Try onchain address — route through splice_out when a channel exists
        let clean_input = input
            .lines()
            .find(|line| !line.trim().is_empty())
            .map(|line| line.replace('\u{00A0}', " "))
            .unwrap_or_else(|| input.clone());
        let clean_trimmed = clean_input.trim();
        if let Err(error) = validate_bitcoin_uri_requirements(clean_trimmed) {
            self.send_error = error;
            return false;
        }
        let onchain_candidate = if clean_trimmed.len() >= 10
            && clean_trimmed.get(..10).is_some_and(|p| p.eq_ignore_ascii_case("bitcoin://"))
        {
            let without_prefix = &clean_trimmed[10..];
            without_prefix
                .split('?')
                .next()
                .unwrap_or(without_prefix)
                .trim()
        } else if clean_trimmed.len() >= 8 && clean_trimmed.get(..8).is_some_and(|p| p.eq_ignore_ascii_case("bitcoin:")) {
            let without_prefix = &clean_trimmed[8..];
            without_prefix
                .split('?')
                .next()
                .unwrap_or(without_prefix)
                .trim()
        } else {
            clean_trimmed
        };

        let is_bech32 = (onchain_candidate.len() >= 3
            && (onchain_candidate.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("bc1"))
                || onchain_candidate.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("tb1"))))
            || (onchain_candidate.len() >= 5
                && onchain_candidate.get(..5).is_some_and(|p| p.eq_ignore_ascii_case("bcrt1")));
        let is_base58 = onchain_candidate.starts_with('1')
            || onchain_candidate.starts_with('3')
            || onchain_candidate.starts_with('2')
            || onchain_candidate.starts_with('m')
            || onchain_candidate.starts_with('n');

        if is_bech32 || is_base58 {
            let lower_owned;
            let normalized_addr = if is_bech32
                && onchain_candidate
                    .as_bytes()
                    .iter()
                    .any(|b| b.is_ascii_uppercase())
            {
                lower_owned = onchain_candidate.to_ascii_lowercase();
                lower_owned.as_str()
            } else {
                onchain_candidate
            };
            match ldk_node::bitcoin::Address::from_str(normalized_addr) {
                Ok(addr) => match addr.require_network(self.network) {
                    Ok(valid_addr) => {
                        // Check if we have a ready channel for splice_out
                        let ready_channel = self
                            .node
                            .list_channels()
                            .into_iter()
                            .find(|c| c.is_channel_ready);

                        if let Some(ch) = ready_channel {
                            // Block if a splice is already in flight (auto-splice or prior splice)
                            if self
                                .auto_splice_in_progress
                                .load(std::sync::atomic::Ordering::Relaxed)
                            {
                                self.send_error =
                                    "A splice is already in progress — try again shortly"
                                        .to_string();
                                return false;
                            }

                            // Splice-first: withdraw from channel via splice_out
                            let amount_sats = match self.send_amount.trim().parse::<f64>() {
                                Ok(btc) if btc > 0.0 => (btc * 100_000_000.0) as u64,
                                _ => {
                                    self.send_error = "Enter a valid amount in BTC".to_string();
                                    return false;
                                }
                            };

                            if let Err(reason) =
                                self.ensure_no_unsettled_surplus(amount_sats * 1000)
                            {
                                self.send_error = reason;
                                return false;
                            }

                            let Some(base_funding) = ch.funding_txo else {
                                self.send_error = "Channel funding is unavailable".to_string();
                                return false;
                            };
                            let amount_msat = amount_sats * 1000;
                            let (amount_usd, btc_price_opt) = history_valuation(amount_msat);
                            self.expire_stale_desktop_splices(&ch.user_channel_id.0.to_string());
                            let payment_row_id = match self.db.record_desktop_splice(
                                &ch.user_channel_id.0.to_string(), &base_funding.to_string(), "out",
                                amount_msat, amount_usd, btc_price_opt, Some(normalized_addr),
                            ) {
                                Ok(id) => id,
                                Err(error) => {
                                    self.send_error = format!("Unable to record splice: {error}");
                                    return false;
                                }
                            };
                            match self.node.splice_out(
                                &ch.user_channel_id,
                                ch.counterparty.node_id,
                                &valid_addr,
                                amount_sats,
                                None,
                            ) {
                                Ok(()) => {
                                    self.note_desktop_splice_submitted(payment_row_id);
                                    // Block auto-splice while this splice is in flight
                                    self.auto_splice_in_progress
                                        .store(true, std::sync::atomic::Ordering::Relaxed);
                                    let onchain_sats_at_start =
                                        self.node.list_balances().total_onchain_balance_sats;
                                    self.auto_splice_onchain_at_start.store(
                                        onchain_sats_at_start,
                                        std::sync::atomic::Ordering::Relaxed,
                                    );

                                    *self.pending_splice.lock().unwrap() = Some(PendingSplice {
                                        payment_row_id,
                                        user_channel_id: ch.user_channel_id.0,
                                        direction: "out".to_string(),
                                        amount_sats,
                                        address: Some(normalized_addr.to_string()),
                                        onchain_sats_at_start,
                                        channel_value_sats_at_start: ch.channel_value_sats,
                                        new_funding_txo: None,
                                        channel_ready_seen: false,
                                    });
                                    self.show_toast("Withdrawal started", "-");
                                    self.status_message = format!(
                                        "Splice-out: {:.8} BTC",
                                        amount_sats as f64 / 100_000_000.0
                                    );
                                    self.send_input.clear();
                                    self.send_amount.clear();
                                    self.send_error.clear();
                                    self.update_balances();
                                    return true;
                                }
                                Err(e) => {
                                    // Only this request ends: LDK may have refused it because it
                                    // still holds an earlier one that expired here.
                                    let _ = self.db.fail_desktop_splice_operation(payment_row_id);
                                    self.send_error = format!("Splice-out failed: {}", e);
                                    return false;
                                }
                            }
                        } else {
                            // No channel — fallback to regular onchain send
                            let balances = self.node.list_balances();
                            let (amount_sats, deducted_sats) = match self.send_amount.trim().parse::<f64>() {
                                Ok(btc) if btc > 0.0 => {
                                    let sats = (btc * 100_000_000.0) as u64;
                                    (sats, sats)
                                }
                                _ if self.send_all => {
                                    (
                                        balances.spendable_onchain_balance_sats,
                                        balances.total_onchain_balance_sats,
                                    )
                                }
                                _ => {
                                    self.send_error = "Enter a valid amount in BTC".to_string();
                                    return false;
                                }
                            };
                            let result = if self.send_all {
                                self.node.onchain_payment().send_all_to_address(
                                    &valid_addr,
                                    false,
                                    None,
                                )
                            } else if amount_sats > 0 {
                                self.node.onchain_payment().send_to_address(
                                    &valid_addr,
                                    amount_sats,
                                    None,
                                )
                            } else {
                                self.send_error = "Enter a valid amount in BTC".to_string();
                                return false;
                            };
                            match result {
                                Ok(txid) => {
                                    // Record onchain send in payment history
                                    let amount_msat = amount_sats * 1000;
                                    let (amount_usd, btc_price_opt) = history_valuation(amount_msat);
                                    let txid_str = txid.to_string();
                                    let _ = self.db.record_payment(
                                        Some(&txid_str),
                                        "onchain",
                                        "sent",
                                        amount_msat,
                                        amount_usd,
                                        btc_price_opt,
                                        None,
                                        "pending",
                                        Some(&txid_str),
                                        Some(normalized_addr),
                                    );
                                    self.show_toast("Sent!", "OK");
                                    self.status_message = format!("Onchain TX: {}", txid);
                                    self.send_input.clear();
                                    self.send_amount.clear();
                                    self.send_error.clear();
                                    self.pending_outbound_onchain_sats
                                        .fetch_add(deducted_sats, std::sync::atomic::Ordering::Relaxed);
                                    self.update_balances();
                                    let node_clone = Arc::clone(&self.node);
                                    let pending_clone = Arc::clone(&self.pending_outbound_onchain_sats);
                                    let txid_clone = txid_str.clone();
                                    std::thread::spawn(move || {
                                        // 1. Immediate sync retries
                                        for attempt in 0..3 {
                                            if node_clone.sync_wallets().is_ok() {
                                                let cur = pending_clone
                                                    .load(std::sync::atomic::Ordering::Relaxed);
                                                pending_clone.fetch_sub(
                                                    deducted_sats.min(cur),
                                                    std::sync::atomic::Ordering::Relaxed,
                                                );
                                                return;
                                            }
                                            std::thread::sleep(std::time::Duration::from_millis(
                                                500 * (attempt + 1),
                                            ));
                                        }

                                        // 2. Immediate sync attempts exhausted. Retain pending deduction!
                                        // A network, indexer, or node-sync failure does not undo the broadcast.
                                        // Fail closed and poll until wallet sync succeeds or the payment fails.
                                        // Initial burst: poll every 5s for the first 60 attempts (~5 mins).
                                        // If outage persists beyond 5 minutes, adaptively back off to polling every 60s
                                        // so we don't spin heavily (opus-5), while never abandoning reconciliation
                                        // which would leave desktop balance permanently understated (gpt-6-astra P1).
                                        let mut attempt: u32 = 0;
                                        loop {
                                            let delay = if attempt < 60 {
                                                std::time::Duration::from_secs(5)
                                            } else {
                                                std::time::Duration::from_secs(60)
                                            };
                                            std::thread::sleep(delay);
                                            attempt = attempt.saturating_add(1);

                                            let terminal_failed = crate::payment_history::list_all_payments(&node_clone).map(|payments| payments.iter().any(|p| {
                                                if let PaymentKind::Onchain { ref txid, .. } = p.kind {
                                                    txid.to_string() == txid_clone && p.status == PaymentStatus::Failed
                                                } else {
                                                    false
                                                }
                                            })).unwrap_or(false);
                                            let sync_ok = node_clone.sync_wallets().is_ok();
                                            let payment_status = if terminal_failed {
                                                Some(PaymentStatus::Failed)
                                            } else {
                                                None
                                            };

                                            if should_clear_pending_outbound(sync_ok, payment_status) {
                                                let cur = pending_clone
                                                    .load(std::sync::atomic::Ordering::Relaxed);
                                                pending_clone.fetch_sub(
                                                    deducted_sats.min(cur),
                                                    std::sync::atomic::Ordering::Relaxed,
                                                );
                                                return;
                                            }
                                        }
                                    });
                                    return true;
                                }
                                Err(e) => {
                                    self.send_error = format!("Send failed: {}", e);
                                    return false;
                                }
                            }
                        }
                    }
                    Err(_) => {
                        self.send_error = "Wrong network for this address".to_string();
                        return false;
                    }
                },
                Err(_) => {
                    self.send_error = "Invalid address".to_string();
                    return false;
                }
            }
        }

        self.send_error =
            "Unrecognized format. Paste a bitcoin address, bolt11 invoice, or bolt12 offer."
                .to_string();
        false
    }

    pub fn update_balances(&mut self) {
        // Use non-blocking price fetch to avoid UI lag
        let current_price = get_cached_price_no_fetch();
        if current_price > 0.0 {
            self.btc_price = current_price;
        }
        // The 1D chart records every 30s, and only a fresh price, so a pause doesn't draw the old one as current.
        let fresh_price = get_fresh_cached_price_no_fetch();
        if fresh_price > 0.0 && self.last_price_record.elapsed() >= Duration::from_secs(30) {
            let _ = self.db.record_price(fresh_price, Some("cached"));
            self.last_price_record = std::time::Instant::now();
        }

        let balances = self.node.list_balances();
        let current_channel_value_sats = self
            .node
            .list_channels()
            .iter()
            .find(|channel| channel.is_channel_ready)
            .map(|channel| channel.channel_value_sats)
            .unwrap_or(0);
        let pending_splice = self
            .pending_splice
            .lock()
            .ok()
            .and_then(|guard| guard.clone());
        let splice_overlap_sats = splice_in_overlap_sats(
            pending_splice.as_ref(),
            current_channel_value_sats,
            balances.total_onchain_balance_sats,
        );

        let pending_outbound = self
            .pending_outbound_onchain_sats
            .load(std::sync::atomic::Ordering::Relaxed);
        let total_onchain_sats = balances
            .total_onchain_balance_sats
            .saturating_sub(pending_outbound);

        // Detect incoming payment: total sats went up → trigger balance flash
        let total_sats_now = balances
            .total_lightning_balance_sats
            .saturating_add(total_onchain_sats)
            .saturating_sub(splice_overlap_sats);
        if self.last_known_total_sats > 0 && total_sats_now > self.last_known_total_sats {
            self.payment_flash_at = Some(std::time::Instant::now());
        }
        self.last_known_total_sats = total_sats_now;

        self.lightning_balance_btc = balances.total_lightning_balance_sats as f64 / 100_000_000.0;
        self.onchain_balance_btc = total_onchain_sats as f64 / 100_000_000.0;

        self.lightning_balance_usd = self.lightning_balance_btc * self.btc_price;
        self.onchain_balance_usd = self.onchain_balance_btc * self.btc_price;

        self.total_balance_btc = total_sats_now as f64 / 100_000_000.0;
        self.total_balance_usd = self.total_balance_btc * self.btc_price;

        // Clear syncing state once we have valid price AND stable_channel has been updated
        if self.is_syncing && current_price > 0.0 {
            let channels = self.node.list_channels();
            let sc = self.stable_channel.lock().unwrap();
            let sc_timestamp = sc.timestamp;
            drop(sc);

            // Ready to show main screen when:
            // 1. No channels (new user) - just need price
            // 2. Has channels AND stable_channel has been updated by background thread (timestamp > 0)
            if channels.is_empty() || sc_timestamp > 0 {
                self.is_syncing = false;
            }
        }
    }

    fn close_active_channel(&mut self) {
        let channels = self.node.list_channels();
        if let Some(ch) = channels.first() {
            if !ch.is_usable {
                self.show_toast("Close failed. Please try again in a few minutes.", "-");
                return;
            }
            match self
                .node
                .close_channel(&ch.user_channel_id, ch.counterparty.node_id)
            {
                Ok(_) => self.status_message = format!("Closing channel {}", ch.channel_id),
                Err(e) => {
                    self.show_toast("Close failed. Please try again in a few minutes.", "-");
                    self.status_message = format!("Error closing channel: {}", e);
                }
            }
        } else {
            self.status_message = "No channel to close".into();
        }
    }

    /// Mark a copy button as recently used. The UI checks `is_copied(key)` and
    /// renders "✓ Copied" for ~2 seconds before reverting to its normal label.
    fn copy_with_feedback(&mut self, key: &'static str, value: String, ctx: &egui::Context) {
        ctx.copy_text(value);
        self.copy_feedback.insert(key, std::time::Instant::now());
    }

    fn is_copied(&self, key: &'static str) -> bool {
        self.copy_feedback
            .get(key)
            .map(|t| t.elapsed() < Duration::from_secs(2))
            .unwrap_or(false)
    }

    /// A splice is recorded before LDK is asked for it, so a crash in between leaves an operation
    /// LDK never saw and will never report. Release it after the negotiation wait instead of
    /// holding the channel's splices until it closes; a late negotiation still finds it.
    fn expire_stale_desktop_splices(&self, user_channel_id: &str) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs() as i64)
            .unwrap_or(0);
        match self.db.expire_unnegotiated_desktop_splices(
            user_channel_id,
            now,
            db::DESKTOP_SPLICE_NEGOTIATION_TIMEOUT_SECS,
        ) {
            Ok(expired) => {
                for payment_row_id in expired {
                    audit_event(
                        "SPLICE_OPERATION_EXPIRED",
                        json!({
                            "user_channel_id": user_channel_id,
                            "payment_row_id": payment_row_id,
                            "reason": "no funding transaction was negotiated",
                        }),
                    );
                }
            }
            Err(error) => audit_event(
                "DB_WRITE_FAILED",
                json!({ "op": "expire_unnegotiated_desktop_splices", "error": error.to_string() }),
            ),
        }
    }

    /// LDK accepted the request. Only a submitted operation can be given a negotiation that
    /// arrives after it expired; one LDK never accepted cannot have negotiated anything.
    fn note_desktop_splice_submitted(&self, payment_row_id: i64) {
        if let Err(error) = self.db.mark_desktop_splice_submitted(payment_row_id) {
            audit_event(
                "DB_WRITE_FAILED",
                json!({ "op": "mark_desktop_splice_submitted", "error": error.to_string() }),
            );
        }
    }

    /// User-initiated splice-in: move spendable onchain BTC into the channel.
    /// Mirrors iOS `AppState.sweepToChannel` (pending the same rename on iOS / Android)
    /// — see decisions/cross-platform-consistency.
    pub fn splice_to_channel(&mut self) {
        if self
            .auto_splice_in_progress
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            self.status_message = "Splice already in progress".to_string();
            return;
        }

        let ch = match self
            .node
            .list_channels()
            .into_iter()
            .find(|c| c.is_channel_ready)
        {
            Some(c) => c,
            None => {
                self.status_message = "No ready channel".to_string();
                return;
            }
        };

        let balances = self.node.list_balances();
        let spendable = balances.spendable_onchain_balance_sats;
        if spendable == 0 {
            self.status_message = "Insufficient onchain balance".to_string();
            return;
        }
        let splice_amount = spendable;
        let (amount_usd, btc_price) = history_valuation(splice_amount * 1000);

        audit_event(
            "SWEEP_TO_CHANNEL",
            json!({
                "amount_sats": splice_amount,
                "mode": "splice_in_with_all",
            }),
        );

        let Some(base_funding) = ch.funding_txo else {
            self.status_message = "Channel funding is unavailable".to_string();
            return;
        };
        self.expire_stale_desktop_splices(&ch.user_channel_id.0.to_string());
        let payment_row_id = match self.db.record_desktop_splice(
            &ch.user_channel_id.0.to_string(), &base_funding.to_string(), "in",
            splice_amount * 1000, amount_usd, btc_price, None,
        ) {
            Ok(id) => id,
            Err(error) => {
                self.status_message = format!("Unable to record splice: {error}");
                return;
            }
        };
        match self
            .node
            .splice_in_with_all(&ch.user_channel_id, ch.counterparty.node_id, None)
        {
            Ok(()) => {
                self.note_desktop_splice_submitted(payment_row_id);
                self.auto_splice_in_progress
                    .store(true, std::sync::atomic::Ordering::Relaxed);
                self.auto_splice_onchain_at_start.store(
                    balances.total_onchain_balance_sats,
                    std::sync::atomic::Ordering::Relaxed,
                );
                *self.pending_splice.lock().unwrap() = Some(PendingSplice {
                    payment_row_id,
                    user_channel_id: ch.user_channel_id.0,
                    direction: "in".to_string(),
                    amount_sats: splice_amount,
                    address: None,
                    onchain_sats_at_start: balances.total_onchain_balance_sats,
                    channel_value_sats_at_start: ch.channel_value_sats,
                    new_funding_txo: None,
                    channel_ready_seen: false,
                });
                self.status_message = "Moving all onchain funds to channel...".to_string();
                self.show_toast("Splice started", "~");
            }
            Err(e) => {
                // Only this request ends: LDK may have refused it because it still holds an
                // earlier one that expired here.
                let _ = self.db.fail_desktop_splice_operation(payment_row_id);
                audit_event("SPLICE_FAILED", json!({ "error": format!("{e}") }));
                self.status_message = format!("Splice failed: {}", e);
            }
        }
    }

    pub fn get_address(&mut self) -> bool {
        match self.node.onchain_payment().new_address() {
            Ok(address) => {
                let previous = std::mem::replace(&mut self.on_chain_address, address.to_string());
                if !previous.is_empty() && previous != self.on_chain_address {
                    self.mempool_ws.untrack_address(&previous);
                }
                self.mempool_ws.track_address(&self.on_chain_address);
                self.status_message = "Address generated".to_string();
                true
            }
            Err(e) => {
                self.status_message = format!("Error: {}", e);
                false
            }
        }
    }

    fn generate_qr_texture(
        data: &str,
        ctx: &egui::Context,
        name: &str,
    ) -> Option<egui::TextureHandle> {
        let code = QrCode::new(data).ok()?;
        let bits = code.to_colors();
        let width = code.width();
        let scale = 4usize;
        let border = scale * 2;
        let img_size = (width * scale) as u32;
        let bordered_size = img_size + (border * 2) as u32;
        let mut imgbuf = GrayImage::from_pixel(bordered_size, bordered_size, Luma([255]));
        for y in 0..width {
            for x in 0..width {
                let color = if bits[y * width + x] == qrcode::Color::Dark {
                    0
                } else {
                    255
                };
                for dy in 0..scale {
                    for dx in 0..scale {
                        imgbuf.put_pixel(
                            (x * scale + dx) as u32 + border as u32,
                            (y * scale + dy) as u32 + border as u32,
                            Luma([color]),
                        );
                    }
                }
            }
        }
        let (w, h) = (imgbuf.width() as usize, imgbuf.height() as usize);
        let mut rgba = Vec::with_capacity(w * h * 4);
        for p in imgbuf.pixels() {
            let lum = p[0];
            rgba.extend_from_slice(&[lum, lum, lum, 255]);
        }
        Some(ctx.load_texture(
            name,
            egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba),
            TextureOptions::LINEAR,
        ))
    }

    // TODO - for onchain deposits ...
    // fn get_lsps1_channel(&mut self) {
    //     let lsp_balance_sat = 10_000;
    //     let client_balance_sat = 10_000;
    //     let lsps1 = self.node.lsps1_liquidity();
    //     match lsps1.request_channel(lsp_balance_sat, client_balance_sat, 2016, false) {
    //         Ok(status) => {
    //             self.status_message =
    //                 format!("LSPS1 channel order initiated! Status: {status:?}");
    //         }
    //         Err(e) => {
    //             self.status_message = format!("LSPS1 channel request failed: {e:?}");
    //         }
    //     }
    // }

    /// Send a trade message to the LSP with the new stabilized USD amount.
    /// The fee is sent as the keysend payment amount.
    /// Returns the PaymentId and wallet-derived backing allocation so the caller can track it.
    fn send_trade(
        &mut self,
        new_expected_usd: f64,
        fee_usd: f64,
        trade_action: &str,
        trade_price: f64,
        amount_usd: f64,
        amount_btc: f64,
    ) -> Option<(PaymentId, u64, i64)> {
        let new_expected_usd = stable::normalize_trade_expected_usd(new_expected_usd);
        // Refresh from this wallet's LDK node and derive the allocation this wallet will commit
        // after acceptance. The LSP independently derives its own allocation at its own price.
        let local_allocation = {
            let mut sc = self.stable_channel.lock().unwrap();
            let (balances_updated, _) = stable::update_balances(&self.node, &mut sc);
            if !balances_updated {
                Err(LocalTradeAllocationError::LiveBalanceUnavailable)
            } else {
                let channel = self.node.list_channels().into_iter().find(|ch| {
                    ch.user_channel_id.0 == sc.user_channel_id && ch.is_channel_ready
                });
                let snapshot = channel.map(|ch| stable_channels::stabilization::SellSnapshot {
                    receiver_sats: (ch.outbound_capacity_msat / 1000)
                        .saturating_add(ch.unspendable_punishment_reserve.unwrap_or(0)),
                    spendable_sats: ch.outbound_capacity_msat / 1000,
                    backing_sats: sc.backing_sats,
                    expected_usd: sc.expected_usd.0,
                    price: trade_price,
                });
                snapshot
                    .ok_or(LocalTradeAllocationError::LiveBalanceUnavailable)
                    .and_then(|snapshot| {
                        // Derive the fee from the signed target under the same state lock.
                        let fee_sats =
                            local_trade_fee_sats(sc.expected_usd.0, new_expected_usd, trade_price)?;
                        // Trade-entry only. Settlements and accepted syncs are uncapped.
                        if (trade_action == "sell" || new_expected_usd > sc.expected_usd.0)
                            && !snapshot.accepts(floor_usd_cents(amount_usd))
                        {
                            return Err(LocalTradeAllocationError::StabilizationLimit(
                                snapshot.max_order_cents(),
                            ));
                        }
                        let (post_fee_receiver_sats, backing_sats) = local_trade_backing_sats(
                            snapshot.receiver_sats,
                            fee_sats,
                            sc.backing_sats,
                            sc.expected_usd.0,
                            new_expected_usd,
                            trade_price,
                        )?;
                        // Check the actual prepared target too, not just the quoted order.
                        if new_expected_usd > sc.expected_usd.0
                            && snapshot
                                .spendable_sats
                                .checked_sub(fee_sats)
                                .and_then(stable_channels::stabilization::client_backing_limit)
                                .is_none_or(|limit| backing_sats > limit)
                        {
                            return Err(LocalTradeAllocationError::StabilizationLimit(
                                snapshot.max_order_cents(),
                            ));
                        }
                        Ok((
                            sc.channel_id.to_string(),
                            format!("{}", sc.user_channel_id),
                            sc.counterparty,
                            sc.expected_usd.0,
                            post_fee_receiver_sats,
                            backing_sats,
                            fee_sats,
                        ))
                    })
            }
        };
        let (
            channel_id_str,
            user_channel_id_str,
            counterparty,
            old_expected_usd,
            post_fee_receiver_sats,
            backing_sats,
            fee_sats,
        ) = match local_allocation {
            Ok(allocation) => allocation,
            Err(reason) => {
                self.trade_error = match reason {
                    LocalTradeAllocationError::StabilizationLimit(cents) => {
                        Self::stabilization_limit_message(cents)
                    }
                    LocalTradeAllocationError::SettlementRequired => {
                        "Settle the current stability adjustment, then retry this trade."
                            .to_string()
                    }
                    LocalTradeAllocationError::FeeUnavailable => {
                        "The trade fee could not be calculated. Refresh the price and try again."
                            .to_string()
                    }
                    LocalTradeAllocationError::FeeExceedsBalance => {
                        "Your balance cannot cover this trade and its fee. Reduce the amount."
                            .to_string()
                    }
                    LocalTradeAllocationError::TargetExceedsCapacity => {
                        "The trade target exceeds the wallet's local channel capacity.".to_string()
                    }
                    LocalTradeAllocationError::InvalidValues => {
                        "A fresh BTC/USD consensus is required before trading.".to_string()
                    }
                    LocalTradeAllocationError::LiveBalanceUnavailable => {
                        "This channel is not ready to trade yet.".to_string()
                    }
                    LocalTradeAllocationError::UnsafeAllocation => {
                        "This trade cannot preserve the current stability allocation safely."
                            .to_string()
                    }
                    LocalTradeAllocationError::TooSmall => format!(
                        "This trade is too small. Trade at least {}{}.",
                        Self::format_price(min_trade_usd(trade_price)),
                        // Buying BTC lowers the stable balance, so emptying it is always allowed.
                        if trade_action == "buy" { ", or your whole stable balance" } else { "" }
                    ),
                };
                self.status_message = self.trade_error.clone();
                audit_event(
                    "TRADE_LOCAL_ALLOCATION_REJECTED",
                    json!({
                        "reason": format!("{reason:?}"),
                        "new_expected_usd": new_expected_usd,
                        "quote_price": trade_price,
                    }),
                );
                return None;
            }
        };

        let amt_msat = fee_sats.saturating_mul(1000).max(1);

        if self
            .db
            .has_unresolved_trade_for_channel(&channel_id_str)
            .unwrap_or(true)
        {
            self.trade_error =
                "A previous trade on this channel is still awaiting its authoritative result."
                    .to_string();
            self.status_message = self.trade_error.clone();
            return None;
        }

        let ts = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let trade_id = hex::encode(rand::random::<[u8; 32]>());

        // The quote is signed as the user's slippage bound and fee input. backing_sats remains
        // local state; a peer-supplied allocation must never become authoritative.
        let payload = json!({
            "type": TRADE_MESSAGE_TYPE,
            "channel_id": channel_id_str,
            "user_channel_id": user_channel_id_str,
            "trade_id": trade_id,
            "expected_usd": new_expected_usd,
            "quote_price": trade_price,
            "ts": ts,
        });

        // Serialize payload and sign it with the node's key
        let payload_str = payload.to_string();
        let request_hash = stable_channels::trade::request_hash(payload_str.as_bytes());
        let signature = match self.node.sign_message(payload_str.as_bytes()) {
            Ok(signature) => signature,
            Err(error) => {
                audit_event("TRADE_SIGN_FAILED", json!({ "trade_id": trade_id, "error": error.to_string() }));
                self.trade_error = format!("Unable to sign trade: {error}");
                self.status_message = self.trade_error.clone();
                return None;
            }
        };

        // Envelope we actually send over the wire:
        // { "payload": "<JSON string above>", "signature": "<recoverable sig string>" }
        let signed_msg = json!({
            "payload": payload_str,
            "signature": signature,
        });

        let signed_str = signed_msg.to_string();

        let expires_at = ts
            .saturating_add(TRADE_RESULT_TIMEOUT_SECS)
            .min(i64::MAX as u64) as i64;
        let trade_db_id = match self.db.record_prepared_trade(
            &channel_id_str,
            &trade_id,
            &request_hash,
            &payload_str,
            trade_action,
            amount_usd,
            amount_btc,
            trade_price,
            fee_usd,
            amt_msat,
            new_expected_usd,
            backing_sats,
            expires_at,
        ) {
            Ok(id) => id,
            Err(error) => {
                self.trade_error =
                    "The trade intent could not be saved, so no fee was sent.".to_string();
                self.status_message = self.trade_error.clone();
                audit_event(
                    "TRADE_INTENT_PERSIST_FAILED",
                    json!({ "trade_id": trade_id, "error": error.to_string() }),
                );
                return None;
            }
        };

        // Build custom TLV record
        let custom_tlv = ldk_node::CustomTlvRecord {
            type_num: STABLE_CHANNEL_TLV_TYPE,
            value: signed_str.as_bytes().to_vec(),
        };

        match self.node.spontaneous_payment().send_with_custom_tlvs(
            amt_msat,
            counterparty,
            None,
            vec![custom_tlv],
        ) {
            Ok(payment_id) => {
                // Don't apply_trade yet — wait for PaymentSuccessful event.
                // Store pending info so we can finalize or revert later.
                let payment_id_str = format!("{payment_id}");
                if !self
                    .db
                    .attach_trade_payment_id(trade_db_id, &payment_id_str)
                    .unwrap_or(false)
                {
                    audit_event(
                        "TRADE_PAYMENT_ID_PERSIST_FAILED",
                        json!({
                            "trade_db_id": trade_db_id,
                            "trade_id": trade_id,
                            "payment_id": payment_id_str,
                        }),
                    );
                }

                self.status_message = format!("Order pending (fee: ${:.2})", fee_usd,);
                audit_event(
                    "TRADE_MESSAGE_SENT",
                    json!({
                        "payment_id": payment_id_str,
                        "trade_id": trade_id,
                        "request_hash": request_hash,
                        "user_channel_id": user_channel_id_str,
                        "action": trade_action,
                        "old_expected_usd": old_expected_usd,
                        "new_expected_usd": new_expected_usd,
                        "fee_usd": fee_usd,
                        "fee_msats": amt_msat,
                        "quote_price": trade_price,
                        "post_fee_receiver_sats": post_fee_receiver_sats,
                        "backing_sats": backing_sats,
                        "ts": ts,
                        "status": "pending",
                    }),
                );

                Some((payment_id, backing_sats, trade_db_id))
            }
            Err(e) => {
                let _ = self.db.mark_trade_send_failed(trade_db_id);
                self.status_message = format!("Failed to send order: {}", e);
                self.trade_error = self.status_message.clone();
                audit_event(
                    "TRADE_MESSAGE_FAILED",
                    json!({
                        "user_channel_id": user_channel_id_str,
                        "trade_id": trade_id,
                        "action": trade_action,
                        "new_expected_usd": new_expected_usd,
                        "error": format!("{e}"),
                    }),
                );
                None
            }
        }
    }

    fn handle_signed_stability_payment_received(
        &mut self,
        record: &ldk_node::CustomTlvRecord,
        amount_msat: u64,
        payment_hash: &str,
        ack: &mut bool,
    ) -> SignedStabilityHandling {
        if record.value.len() > MAX_SIGNED_STABILITY_TLV_VALUE_BYTES {
            audit_event(
                "STABILITY_PAYMENT_PAYLOAD_INVALID",
                json!({
                    "payment_hash": payment_hash,
                    "reason": "oversize",
                    "payload_len": record.value.len(),
                }),
            );
            return SignedStabilityHandling::Invalid;
        }
        let Ok(raw) = std::str::from_utf8(record.value.as_ref()) else {
            audit_event(
                "STABILITY_PAYMENT_PAYLOAD_INVALID",
                json!({ "payment_hash": payment_hash, "reason": "utf8" }),
            );
            return SignedStabilityHandling::Invalid;
        };
        let Some(envelope) = stable::parse_stability_signed_envelope(raw) else {
            audit_event(
                "STABILITY_PAYMENT_PAYLOAD_INVALID",
                json!({ "payment_hash": payment_hash, "reason": "envelope" }),
            );
            return SignedStabilityHandling::Invalid;
        };
        let Some(payload) = stable::parse_stability_payment_payload(&envelope.payload) else {
            audit_event(
                "STABILITY_PAYMENT_PAYLOAD_INVALID",
                json!({ "payment_hash": payment_hash, "reason": "fields" }),
            );
            return SignedStabilityHandling::Invalid;
        };
        let registration = match self.db.register_inbound_stability_settlement(
            &payload.settlement_id,
            payment_hash,
            &payload.channel_id,
            payload.amount_msat,
            "lsp_to_user",
            raw,
        ) {
            Ok(registration) => registration,
            Err(error) => {
                audit_event(
                    "STABILITY_PAYMENT_REPLAY_CONFLICT",
                    json!({
                        "settlement_id": payload.settlement_id,
                        "payment_hash": payment_hash,
                        "error": error.to_string(),
                    }),
                );
                return SignedStabilityHandling::Invalid;
            }
        };
        if registration == InboundStabilityRegistration::Applied {
            audit_event(
                "STABILITY_PAYMENT_REPLAY_IGNORED",
                json!({
                    "settlement_id": payload.settlement_id,
                    "payment_hash": payment_hash,
                }),
            );
            return SignedStabilityHandling::Applied;
        }
        if registration == InboundStabilityRegistration::Invalid {
            return SignedStabilityHandling::Invalid;
        }

        let invalidate = |reason: &str| {
            let _ = self.db.finish_inbound_stability_settlement(
                &payload.settlement_id,
                "invalid",
                Some(reason),
            );
        };
        if payload.direction != stable::StabilityPaymentDirection::LspToUser {
            invalidate("direction");
            audit_event(
                "STABILITY_PAYMENT_BINDING_INVALID",
                json!({
                    "settlement_id": payload.settlement_id,
                    "payment_hash": payment_hash,
                    "reason": "direction",
                }),
            );
            return SignedStabilityHandling::Invalid;
        }
        if payload.amount_msat != amount_msat {
            invalidate("amount");
            audit_event(
                "STABILITY_PAYMENT_AMOUNT_MISMATCH",
                json!({
                    "settlement_id": payload.settlement_id,
                    "payment_hash": payment_hash,
                    "signed_amount_msat": payload.amount_msat,
                    "received_amount_msat": amount_msat,
                }),
            );
            return SignedStabilityHandling::Invalid;
        }
        let received_at = match self
            .db
            .inbound_stability_settlement_received_at(&payload.settlement_id)
        {
            Ok(Some(received_at)) => received_at,
            Ok(None) => {
                *ack = false;
                return SignedStabilityHandling::Retry;
            }
            Err(error) => {
                *ack = false;
                audit_event(
                    "DB_READ_FAILED",
                    json!({
                        "op": "inbound_stability_settlement_received_at",
                        "settlement_id": payload.settlement_id,
                        "payment_hash": payment_hash,
                        "error": error.to_string(),
                    }),
                );
                return SignedStabilityHandling::Retry;
            }
        };
        if !stable::stability_payment_is_fresh(&payload, received_at) {
            invalidate("expired");
            audit_event(
                "STABILITY_PAYMENT_EXPIRED",
                json!({
                    "settlement_id": payload.settlement_id,
                    "payment_hash": payment_hash,
                    "created_at": payload.created_at,
                    "expires_at": payload.expires_at,
                    "received_at": received_at,
                }),
            );
            return SignedStabilityHandling::Invalid;
        }

        let (counterparty, wallet_channel_id, local_expected_usd) = {
            let sc = self.stable_channel.lock().unwrap();
            (
                sc.counterparty,
                sc.channel_id.to_string(),
                sc.expected_usd.0,
            )
        };
        if payload.channel_id != wallet_channel_id {
            invalidate("channel");
            audit_event(
                "STABILITY_PAYMENT_CHANNEL_MISMATCH",
                json!({
                    "settlement_id": payload.settlement_id,
                    "payment_hash": payment_hash,
                    "signed_channel_id": payload.channel_id,
                    "wallet_channel_id": wallet_channel_id,
                }),
            );
            return SignedStabilityHandling::Invalid;
        }
        if !self.node.verify_signature(
            envelope.payload.as_bytes(),
            &envelope.signature,
            &counterparty,
        ) {
            invalidate("signature");
            audit_event(
                "STABILITY_PAYMENT_SIGNATURE_INVALID",
                json!({
                    "settlement_id": payload.settlement_id,
                    "payment_hash": payment_hash,
                    "channel_id": payload.channel_id,
                }),
            );
            return SignedStabilityHandling::Invalid;
        }
        if payload.expected_usd.to_bits() != local_expected_usd.to_bits() {
            // expected_usd is independently maintained between SYNCs. The authenticated amount
            // and the wallet's local equilibrium determine the safe transition; retain the peer
            // value only as divergence telemetry.
            audit_event(
                "STABILITY_PAYMENT_STATE_DIVERGENCE",
                json!({
                    "settlement_id": payload.settlement_id,
                    "payment_hash": payment_hash,
                    "signed_expected_usd": payload.expected_usd,
                    "local_expected_usd": local_expected_usd,
                }),
            );
        }

        let amount_sats = amount_msat / 1000;
        let (
            price,
            user_channel_id,
            live_receiver_sats,
            mut backing_before,
            mut backing_after,
            mut native_after,
        ) = {
            let mut sc = self.stable_channel.lock().unwrap();
            update_balances(&self.node, &mut sc);
            if !sc.latest_price.is_finite() || sc.latest_price <= 0.0 {
                *ack = false;
                audit_event(
                    "STABILITY_PAYMENT_PRICE_UNAVAILABLE",
                    json!({
                        "settlement_id": payload.settlement_id,
                        "payment_hash": payment_hash,
                    }),
                );
                return SignedStabilityHandling::Retry;
            }
            let Some(backing_after) = stable::backing_after_lsp_to_user_stability(
                sc.backing_sats,
                sc.expected_usd.0,
                sc.latest_price,
                amount_sats,
                sc.stable_receiver_btc.sats,
            ) else {
                invalidate("allocation_capacity");
                audit_event(
                    "STABILITY_PAYMENT_ALLOCATION_INVALID",
                    json!({
                        "settlement_id": payload.settlement_id,
                        "payment_hash": payment_hash,
                        "backing_sats": sc.backing_sats,
                        "amount_sats": amount_sats,
                        "live_receiver_sats": sc.stable_receiver_btc.sats,
                    }),
                );
                return SignedStabilityHandling::Invalid;
            };
            (
                sc.latest_price,
                format!("{}", sc.user_channel_id),
                sc.stable_receiver_btc.sats,
                sc.backing_sats,
                backing_after,
                sc.stable_receiver_btc.sats.saturating_sub(backing_after),
            )
        };
        let (amount_usd, history_price) = history_valuation(amount_msat);
        let persist = |backing_sats_before, backing_sats_after, native_sats_after| {
            self.db
                .record_signed_stability_payment_and_update_allocation(
                    payment_hash,
                    &payload.settlement_id,
                    amount_msat,
                    amount_usd,
                    history_price,
                    &user_channel_id,
                    backing_sats_before,
                    backing_sats_after,
                    native_sats_after,
                )
        };
        let mut reloaded_expected_usd = None;
        let persisted = match persist(backing_before, backing_after, native_after) {
            Err(ref error) if db::is_stale_inbound_stability_allocation(error) => {
                let durable = match self.db.load_channel(&user_channel_id) {
                    Ok(Some(channel)) => channel,
                    Ok(None) => {
                        *ack = false;
                        return SignedStabilityHandling::Retry;
                    }
                    Err(error) => {
                        *ack = false;
                        audit_event(
                            "STABILITY_PAYMENT_PERSIST_FAILED",
                            json!({
                                "settlement_id": payload.settlement_id,
                                "payment_hash": payment_hash,
                                "stage": "reload_after_stale_allocation",
                                "error": error.to_string(),
                            }),
                        );
                        return SignedStabilityHandling::Retry;
                    }
                };
                let Some(reloaded_backing_after) = stable::backing_after_lsp_to_user_stability(
                    durable.backing_sats,
                    durable.expected_usd,
                    price,
                    amount_sats,
                    live_receiver_sats,
                ) else {
                    *ack = false;
                    audit_event(
                        "STABILITY_PAYMENT_ALLOCATION_RETRY_DEFERRED",
                        json!({
                            "settlement_id": payload.settlement_id,
                            "payment_hash": payment_hash,
                            "durable_backing_sats": durable.backing_sats,
                            "live_receiver_sats": live_receiver_sats,
                        }),
                    );
                    return SignedStabilityHandling::Retry;
                };
                backing_before = durable.backing_sats;
                backing_after = reloaded_backing_after;
                native_after = live_receiver_sats.saturating_sub(backing_after);
                reloaded_expected_usd = Some(durable.expected_usd);
                match persist(backing_before, backing_after, native_after) {
                    Ok(persisted) => persisted,
                    Err(error) => {
                        *ack = false;
                        audit_event(
                            "STABILITY_PAYMENT_PERSIST_FAILED",
                            json!({
                                "settlement_id": payload.settlement_id,
                                "payment_hash": payment_hash,
                                "stage": "retry_after_stale_allocation",
                                "error": error.to_string(),
                            }),
                        );
                        return SignedStabilityHandling::Retry;
                    }
                }
            }
            Err(ref error) if db::is_missing_channel_row(error) => {
                self.save_channel_settings();
                match persist(backing_before, backing_after, native_after) {
                    Ok(persisted) => persisted,
                    Err(error) => {
                        *ack = false;
                        audit_event(
                            "STABILITY_PAYMENT_PERSIST_FAILED",
                            json!({
                                "settlement_id": payload.settlement_id,
                                "payment_hash": payment_hash,
                                "error": error.to_string(),
                            }),
                        );
                        return SignedStabilityHandling::Retry;
                    }
                }
            }
            Ok(persisted) => persisted,
            Err(error) => {
                *ack = false;
                audit_event(
                    "STABILITY_PAYMENT_PERSIST_FAILED",
                    json!({
                        "settlement_id": payload.settlement_id,
                        "payment_hash": payment_hash,
                        "error": error.to_string(),
                    }),
                );
                return SignedStabilityHandling::Retry;
            }
        };
        if persisted.is_new {
            let mut sc = self.stable_channel.lock().unwrap();
            update_balances(&self.node, &mut sc);
            if let Some(expected_usd) = reloaded_expected_usd {
                sc.expected_usd = USD::from_f64(expected_usd);
            }
            sc.backing_sats = backing_after;
            sc.native_sats = native_after;
            stable::recompute_native(&mut sc);
        }
        self.update_balances();
        audit_event(
            "STABILITY_PAYMENT_V1_APPLIED",
            json!({
                "settlement_id": payload.settlement_id,
                "payment_hash": payment_hash,
                "channel_id": payload.channel_id,
                "amount_msat": amount_msat,
                "backing_sats_before": backing_before,
                "backing_sats_after": backing_after,
                "native_sats_after": native_after,
                "is_new": persisted.is_new,
                // The price the allocation used; the history row may carry a later one.
                "price": price,
            }),
        );
        SignedStabilityHandling::Applied
    }

    fn record_untrusted_signed_stability_as_lightning(
        &mut self,
        payment_hash: &str,
        amount_msat: u64,
        ack: &mut bool,
    ) {
        if amount_msat < 1000 {
            return;
        }
        let (amount_usd, price) = history_valuation(amount_msat);
        match self.db.record_payment_and_maybe_update_backing(
            Some(payment_hash),
            "lightning",
            "received",
            amount_msat,
            amount_usd,
            price,
            "completed",
            None,
            None,
        ) {
            Ok(_) => {
                let mut sc = self.stable_channel.lock().unwrap();
                update_balances(&self.node, &mut sc);
                stable::recompute_native(&mut sc);
                drop(sc);
                self.save_channel_settings_preserving_backing();
                self.update_balances();
            }
            Err(error) => {
                *ack = false;
                audit_event(
                    "PAYMENT_PERSIST_FAILED",
                    json!({
                        "payment_hash": payment_hash,
                        "reason": "invalid_signed_stability",
                        "error": error.to_string(),
                    }),
                );
            }
        }
    }

    /// Save user's stable channel to database
    fn save_channel_settings(&self) {
        let sc = self.stable_channel.lock().unwrap();

        // Only save if we have a valid channel
        if sc.user_channel_id == 0 {
            return;
        }

        let channel_id_str = sc.channel_id.to_string();
        let user_channel_id_str = format!("{}", sc.user_channel_id);
        let note_ref = sc.note.as_deref();

        if let Err(e) = self.db.save_channel(
            &channel_id_str,
            &user_channel_id_str,
            sc.expected_usd.0,
            sc.backing_sats,
            sc.native_sats,
            note_ref,
        ) {
            eprintln!("Failed to save channel: {}", e);
        }
    }

    /// Save user's stable channel to database without overwriting `stable_sats`.
    ///
    /// Used after `record_payment_and_maybe_update_backing` has already
    /// committed the authoritative backing value — a full `save_channel_settings`
    /// here would write the in-memory snapshot absolutely and could silently
    /// discard a concurrently committed delta. Falls back to the full save
    /// (which inserts) if no row exists yet.
    fn save_channel_settings_preserving_backing(&self) {
        let (channel_id_str, user_channel_id_str, expected_usd, native_sats, note) = {
            let sc = self.stable_channel.lock().unwrap();

            // Only save if we have a valid channel
            if sc.user_channel_id == 0 {
                return;
            }

            (
                sc.channel_id.to_string(),
                format!("{}", sc.user_channel_id),
                sc.expected_usd.0,
                sc.native_sats,
                sc.note.clone(),
            )
        };

        match self.db.save_channel_preserving_backing(
            &channel_id_str,
            &user_channel_id_str,
            expected_usd,
            native_sats,
            note.as_deref(),
        ) {
            Ok(true) => {}
            Ok(false) => {
                // No row yet — the full save inserts it (in-memory backing is
                // fine for a brand-new row).
                self.save_channel_settings();
            }
            Err(e) => eprintln!("Failed to save channel: {}", e),
        }
    }

    /// Load user's stable channel from database
    fn load_channel_settings(&mut self) {
        let user_channel_id_str = {
            let sc = self.stable_channel.lock().unwrap();
            format!("{}", sc.user_channel_id)
        };

        // Try to load from database by user_channel_id (stable across splices)
        if let Ok(Some(record)) = self.db.load_channel(&user_channel_id_str) {
            let repaired_snapshot = {
                let mut sc = self.stable_channel.lock().unwrap();
                sc.expected_usd = USD::from_f64(record.expected_usd);
                sc.backing_sats = record.backing_sats;
                sc.native_sats = record.native_sats;
                if record.note.is_some() {
                    sc.note = record.note;
                }
                stable::update_balances(&self.node, &mut sc);
                let price = sc.latest_price;
                stable::repair_overbacked_allocation_if_safe(&self.node, &mut sc, price).map(|_| {
                    (
                        sc.channel_id.to_string(),
                        format!("{}", sc.user_channel_id),
                        sc.expected_usd.0,
                        sc.backing_sats,
                        sc.native_sats,
                        sc.note.clone(),
                    )
                })
            };
            if let Some((channel_id, user_channel_id, expected, backing, native, note)) =
                repaired_snapshot
            {
                if let Err(e) = self.db.save_channel(
                    &channel_id,
                    &user_channel_id,
                    expected,
                    backing,
                    native,
                    note.as_deref(),
                ) {
                    audit_event(
                        "OVERBACKED_REPAIR_PERSIST_FAILED",
                        json!({
                            "user_channel_id": user_channel_id,
                            "error": e.to_string(),
                        }),
                    );
                }
            }
            return;
        }

        // Fallback: migrate from legacy JSON file if it exists
        self.migrate_from_json();
    }

    /// Migrate data from legacy stablechannels.json to SQLite
    fn migrate_from_json(&mut self) {
        let file_path = get_user_data_dir().join("stablechannels.json");

        if !file_path.exists() {
            return;
        }

        let contents = match std::fs::read_to_string(&file_path) {
            Ok(c) => c,
            Err(_) => return,
        };

        let entries: Vec<serde_json::Value> = match serde_json::from_str(&contents) {
            Ok(e) => e,
            Err(_) => return,
        };

        let mut sc = self.stable_channel.lock().unwrap();
        let channel_id_str = sc.channel_id.to_string();

        // Find matching entry and migrate
        if let Some(entry) = entries
            .iter()
            .find(|e| e.get("channel_id").and_then(|v| v.as_str()) == Some(&channel_id_str))
        {
            let mut expected_usd = 0.0;
            let note: Option<String> = entry
                .get("note")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());

            if let Some(exp) = entry.get("expected_usd").and_then(|v| v.as_f64()) {
                expected_usd = exp;
            }

            // Apply to current state
            sc.expected_usd = USD::from_f64(expected_usd);
            if note.is_some() {
                sc.note = note.clone();
            }

            // For migrated channels, calculate backing_sats if we have price
            // Otherwise default to 0 (will be set on next trade)
            let backing_sats = if sc.latest_price > 0.0 && expected_usd > 0.0 {
                let btc_amount = expected_usd / sc.latest_price;
                (btc_amount * 100_000_000.0) as u64
            } else {
                0
            };
            sc.backing_sats = backing_sats;

            // Save to database
            let uch_id = format!("{}", sc.user_channel_id);
            let _ = self.db.save_channel(
                &channel_id_str,
                &uch_id,
                expected_usd,
                backing_sats,
                0, // native_sats unknown during migration; derived on first stability check
                note.as_deref(),
            );

            println!("Migrated channel {} from JSON to SQLite", channel_id_str);
        }
    }

    fn handle_normal_payment_success(
        &mut self,
        payment_id: Option<PaymentId>,
        payment_hash: &str,
        fee_paid_msat: Option<u64>,
        ack: &mut bool,
    ) {
        {
            let mut sc = self.stable_channel.lock().unwrap();
            update_balances(&self.node, &mut sc);
        }
        // Accounting must not use `latest_price`: during quarantine or staleness it retains the
        // last positive value, which would price this deduction at a pre-move quote. The fresh
        // getter returns 0.0 in those states, routing into the deferral below until a new
        // consensus is admitted.
        let price = get_fresh_cached_price_no_fetch();
        let event_id = payment_id
            .map(|pid| format!("{pid}"))
            .unwrap_or_else(|| payment_hash.to_string());

        match self.db.is_stability_payment(&event_id) {
            Err(e) => {
                *ack = false;
                audit_event(
                    "OUTGOING_PAYMENT_CLASSIFICATION_FAILED",
                    json!({
                        "payment_hash": payment_hash,
                        "payment_id": event_id,
                        "error": e.to_string(),
                    }),
                );
                self.status_message =
                    "Payment confirmed but accounting could not be saved; retrying".to_string();
            }
            Ok(is_stability_payment) => {
                let needs_reconcile = !is_stability_payment;
                if needs_reconcile && price <= 0.0 {
                    *ack = false;
                    audit_event(
                        "OUTGOING_RECONCILE_DEFERRED_NO_PRICE",
                        json!({
                            "payment_hash": payment_hash,
                            "payment_id": event_id,
                        }),
                    );
                    return;
                }

                let pending = payment_id.and_then(|pid| self.pending_payments.get(&pid).cloned());
                let payment_sent_message = pending
                    .as_ref()
                    .map(|p| {
                        p.amount_usd
                            .map(|usd| format!("Payment sent: {}", Self::format_price(usd)))
                            .unwrap_or_else(|| {
                                format!(
                                    "Payment sent: {}",
                                    Self::format_msats_as_btc(p.amount_msat)
                                )
                            })
                    })
                    .unwrap_or_else(|| "Payment sent".to_string());
                if needs_reconcile {
                    audit_event(
                        "PAYMENT_SUCCESSFUL",
                        json!({
                            "payment_hash": payment_hash,
                            "payment_id": event_id,
                            "fee_paid_msat": fee_paid_msat,
                        }),
                    );
                    let persisted = {
                        let mut sc = self.stable_channel.lock().unwrap();
                        let before_reconcile = sc.clone();
                        let old_expected_usd = sc.expected_usd.0;
                        let usd_deducted = stable::reconcile_outgoing(&mut sc, price);
                        sc.native_sats =
                            sc.stable_receiver_btc.sats.saturating_sub(sc.backing_sats);
                        stable::recompute_native(&mut sc);

                        let result = self.db.persist_outgoing_reconciliation(
                            &event_id,
                            pending.as_ref().map(|p| p.payment_db_id),
                            fee_paid_msat,
                            &sc.channel_id.to_string(),
                            &format!("{}", sc.user_channel_id),
                            sc.expected_usd.0,
                            sc.backing_sats,
                            sc.native_sats,
                            sc.note.as_deref(),
                            Some(price),
                        );
                        match result {
                            Ok(true) => {
                                Ok((true, usd_deducted, old_expected_usd, sc.expected_usd.0))
                            }
                            Ok(false) => {
                                *sc = before_reconcile;
                                Ok((false, None, old_expected_usd, old_expected_usd))
                            }
                            Err(e) => {
                                *sc = before_reconcile;
                                Err(e)
                            }
                        }
                    };

                    match persisted {
                        Ok((applied, usd_deducted, old_expected_usd, new_expected_usd)) => {
                            if let Some(pid) = payment_id {
                                self.pending_payments.remove(&pid);
                            }
                            if let Some(usd_deducted) = usd_deducted {
                                audit_event(
                                    "OUTGOING_STABLE_DEDUCTED",
                                    json!({
                                        "payment_hash": payment_hash,
                                        "payment_id": event_id,
                                        "usd_deducted": usd_deducted,
                                        "old_expected_usd": old_expected_usd,
                                        "new_expected_usd": new_expected_usd,
                                        "btc_price": price,
                                    }),
                                );
                            }
                            audit_event(
                                if applied {
                                    "OUTGOING_RECONCILE_COMMITTED"
                                } else {
                                    "OUTGOING_RECONCILE_REPLAY"
                                },
                                json!({
                                    "payment_hash": payment_hash,
                                    "payment_id": event_id,
                                }),
                            );
                        }
                        Err(e) => {
                            *ack = false;
                            audit_event(
                                "OUTGOING_RECONCILE_PERSIST_FAILED",
                                json!({
                                    "payment_hash": payment_hash,
                                    "payment_id": event_id,
                                    "error": e.to_string(),
                                }),
                            );
                            self.status_message =
                                "Payment confirmed but accounting could not be saved; retrying"
                                    .to_string();
                        }
                    }
                } else {
                    match self.db.complete_pending_stability_payment(
                        &event_id,
                        payment_hash,
                        fee_paid_msat,
                    ) {
                        Ok(_) => {
                            if let Some(pid) = payment_id {
                                self.pending_payments.remove(&pid);
                            }
                        }
                        Err(error) => {
                            *ack = false;
                            audit_event(
                                "STABILITY_PAYMENT_SUCCESS_PERSIST_FAILED",
                                json!({
                                    "payment_hash": payment_hash,
                                    "payment_id": event_id,
                                    "error": error.to_string(),
                                }),
                            );
                            self.status_message =
                                "Stability payment settled but could not be saved; retrying"
                                    .to_string();
                        }
                    }
                }

                if *ack {
                    self.update_balances();
                    self.status_message = payment_sent_message.clone();
                    self.show_toast(&payment_sent_message, "-");
                }
            }
        }
    }

    fn process_events(&mut self) {
        while let Some(event) = self.node.next_event() {
            let mut ack = true;
            match event {
                Event::ChannelReady {
                    channel_id,
                    user_channel_id,
                    funding_txo,
                    ..
                } => {
                    // The event identifies the funding that locked. A replay must not be
                    // attributed to a newer funding transaction currently listed by the node.
                    let funding_txo = funding_txo.or_else(|| self.node.list_channels().iter()
                        .find(|ch| ch.channel_id == channel_id && ch.user_channel_id == user_channel_id && ch.is_channel_ready)
                        .and_then(|ch| ch.funding_txo));
                    let txid_str = funding_txo.as_ref()
                        .map(|outpoint| outpoint.txid.to_string())
                        .unwrap_or_else(|| "unknown".to_string());

                    // Splices keep the channel_id stable in current LDK, so a changed
                    // channel_id can't be the splice signal. Match the channel's actual
                    // funding txid against a recorded splice row instead; the update is
                    // exact-match and idempotent, so replayed events are no-ops.
                    let completed_operation = match funding_txo.map(|funding| self.db
                        .complete_desktop_splice(&user_channel_id.0.to_string(), &funding.to_string())).transpose() {
                        Ok(id) => id.flatten(),
                        Err(error) => {
                            audit_event("DB_WRITE_FAILED", json!({ "op": "complete_desktop_splice", "error": error.to_string() }));
                            break;
                        }
                    };
                    if let (Some(id), Some(funding)) = (completed_operation, funding_txo) {
                        if let Ok(mut pending) = self.pending_splice.lock() {
                            if let Some(splice) = pending.as_mut().filter(|splice| splice.payment_row_id == id) {
                                // An earlier candidate can win the confirmation race against RBF.
                                splice.note_negotiated_funding(user_channel_id.0, funding);
                            }
                        }
                        if self.pending_splice_deduction.as_ref().is_some_and(|pending| pending.txid != txid_str) {
                            self.pending_splice_deduction = None;
                        }
                    }
                    let completed_splice = completed_operation.is_some() || (txid_str != "unknown" && self
                            .db
                            .complete_latest_splice(Some(txid_str.as_str()))
                            .map(|rows| rows > 0)
                            .unwrap_or(false));
                    // If SpliceNegotiated's esplora deduction already reconciled this splice,
                    // ChannelReady must not reconcile again (persisted, so it survives a restart).
                    let splice_already_reconciled = txid_str != "unknown"
                        && self
                            .db
                            .is_splice_stable_reconciled(&txid_str)
                            .unwrap_or(false);
                    let pending_splice_direction =
                        self.pending_splice.lock().ok().and_then(|guard| {
                            guard.as_ref()
                                .filter(|splice| splice.matches_funding(user_channel_id.0, funding_txo))
                                .map(|splice| splice.direction.clone())
                        });
                    let splice_direction = pending_splice_direction.clone().or_else(|| {
                        (txid_str != "unknown")
                            .then(|| self.db.get_splice_direction(&txid_str).ok().flatten())
                            .flatten()
                    });
                    let funding_lookup_pending = self
                        .pending_splice_deduction
                        .as_ref()
                        .map(|pending| pending.txid == txid_str)
                        .unwrap_or(false);
                    let reconcile_action = splice_reconcile_action(
                        splice_direction.as_deref(),
                        splice_already_reconciled,
                        funding_lookup_pending,
                    );
                    let is_splice;
                    {
                        let mut sc = self.stable_channel.lock().unwrap();
                        let ours = sc.user_channel_id == user_channel_id.0;
                        let channel_id_changed = ours && sc.channel_id != channel_id;
                        if channel_id_changed {
                            audit_event(
                                "CHANNEL_ID_UPDATED_SPLICE",
                                json!({
                                    "old_channel_id": sc.channel_id.to_string(),
                                    "new_channel_id": channel_id.to_string(),
                                    "user_channel_id": format!("{}", user_channel_id.0),
                                }),
                            );
                            sc.channel_id = channel_id;
                        }
                        is_splice = ours
                            && (completed_splice
                                || channel_id_changed
                                || splice_direction.is_some());
                        update_balances(&self.node, &mut sc);

                        // After splice confirms, reconcile: if splice-out exceeded
                        // native BTC, the overflow eats into the stable position.
                        if is_splice {
                            match reconcile_action {
                                SpliceReconcileAction::AlreadyReconciled => {
                                    audit_event(
                                        "SPLICE_RECONCILE_SKIPPED_ALREADY_DEDUCTED",
                                        json!({ "txid": txid_str.clone() }),
                                    );
                                }
                                SpliceReconcileAction::NoOutgoingDeduction => {
                                    match self.db.persist_splice_reconciliation(
                                        &txid_str,
                                        &sc.channel_id.to_string(),
                                        &format!("{}", sc.user_channel_id),
                                        sc.expected_usd.0,
                                        sc.backing_sats,
                                        sc.native_sats,
                                        sc.note.as_deref(),
                                    ) {
                                        Ok(_) => audit_event(
                                            "SPLICE_IN_RECONCILED",
                                            json!({ "txid": txid_str.clone() }),
                                        ),
                                        Err(e) => {
                                            ack = false;
                                            audit_event(
                                                "DB_WRITE_FAILED",
                                                json!({
                                                    "op": "persist_splice_reconciliation",
                                                    "txid": txid_str.clone(),
                                                    "error": e.to_string(),
                                                }),
                                            );
                                        }
                                    }
                                }
                                SpliceReconcileAction::DeferToFundingLookup => {
                                    if let Some(pending) = self
                                        .pending_splice_deduction
                                        .as_mut()
                                        .filter(|pending| pending.txid == txid_str)
                                    {
                                        pending.channel_ready_seen = true;
                                    }
                                    audit_event(
                                        "SPLICE_OUT_RECONCILE_DEFERRED",
                                        json!({ "txid": txid_str.clone() }),
                                    );
                                    // Do not acknowledge ChannelReady until the exact funding-output
                                    // value and the accounting update are durable. LDK will replay the
                                    // event after a crash instead of leaving a completed-but-unreconciled
                                    // splice row with no startup work item.
                                    ack = false;
                                }
                                SpliceReconcileAction::ReconcileNow => {
                                    // Same constraint as outgoing reconciliation: a quarantined or
                                    // stale price must defer the deduction, not price it.
                                    let price = get_fresh_cached_price_no_fetch();
                                    if !price.is_finite() || price <= 0.0 {
                                        // Breaking out before the loop-tail ack check leaves the
                                        // event unacknowledged, so LDK redelivers ChannelReady and
                                        // this deduction retries once a fresh price is admitted.
                                        audit_event(
                                            "SPLICE_OUT_RECONCILE_DEFERRED_NO_PRICE",
                                            json!({
                                                "txid": txid_str.clone(),
                                                "source": "channel_ready_fallback",
                                            }),
                                        );
                                        break;
                                    }
                                    let mut reconciled = sc.clone();
                                    let usd_deducted =
                                        stable::reconcile_outgoing(&mut reconciled, price);
                                    match self.db.persist_splice_reconciliation(
                                        &txid_str,
                                        &reconciled.channel_id.to_string(),
                                        &format!("{}", reconciled.user_channel_id),
                                        reconciled.expected_usd.0,
                                        reconciled.backing_sats,
                                        reconciled.native_sats,
                                        reconciled.note.as_deref(),
                                    ) {
                                        Ok(true) => {
                                            *sc = reconciled;
                                            if let Some(usd_deducted) = usd_deducted {
                                                audit_event(
                                                    "SPLICE_OUT_STABLE_DEDUCTED",
                                                    json!({
                                                        "usd_deducted": usd_deducted,
                                                        "new_expected_usd": sc.expected_usd.0,
                                                        "btc_price": price,
                                                        "source": "channel_ready_fallback",
                                                    }),
                                                );
                                            }
                                        }
                                        Ok(false) => audit_event(
                                            "SPLICE_RECONCILE_SKIPPED_ALREADY_DEDUCTED",
                                            json!({ "txid": txid_str.clone() }),
                                        ),
                                        Err(e) => {
                                            ack = false;
                                            audit_event(
                                                "DB_WRITE_FAILED",
                                                json!({
                                                    "op": "persist_splice_reconciliation",
                                                    "txid": txid_str.clone(),
                                                    "error": e.to_string(),
                                                }),
                                            );
                                        }
                                    }
                                }
                            }
                            if ack {
                                let onchain = self.node.list_balances().total_onchain_balance_sats;
                                if let Ok(mut pending) = self.pending_splice.lock() {
                                    if let Some(splice) = pending.as_mut()
                                        .filter(|splice| splice.matches_funding(user_channel_id.0, funding_txo))
                                    {
                                        splice.note_channel_ready(user_channel_id.0, funding_txo);
                                        // If wallet sync came first, finish now. Otherwise keep
                                        // this exact lock proof until the wallet spend is visible.
                                        if splice.direction == "out" || splice.splice_in_complete(onchain, None) {
                                            *pending = None;
                                            self.auto_splice_onchain_at_start
                                                .store(0, std::sync::atomic::Ordering::Relaxed);
                                            self.auto_splice_in_progress
                                                .store(false, std::sync::atomic::Ordering::Relaxed);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if ack {
                        if !is_splice
                            || reconcile_action != SpliceReconcileAction::DeferToFundingLookup
                        {
                            self.save_channel_settings();
                        }
                        self.update_balances(); // Update UI immediately
                    }

                    // Splice rows were already completed above by exact txid match.
                    // Everything else with a
                    // known funding txid is a regular channel open.
                    if !completed_splice && splice_direction.is_none() && txid_str != "unknown" {
                        let _ = self
                            .db
                            .update_payment_confirmations(&txid_str, 1, "completed");
                    }

                    audit_event(
                        "CHANNEL_READY",
                        json!({
                            "channel_id": channel_id.to_string(),
                            "user_channel_id": format!("{}", user_channel_id.0)
                        }),
                    );
                    self.status_message =
                        format!("Channel {channel_id} is now ready\nTXID: {txid_str}");
                    self.show_onboarding = false;
                    self.waiting_for_payment = false;
                }

                Event::ChannelPending {
                    channel_id,
                    user_channel_id,
                    former_temporary_channel_id,
                    counterparty_node_id,
                    funding_txo,
                } => {
                    // stringify auxiliary fields without relying on `Serialize` impls
                    let temp_id_str = hex::encode(former_temporary_channel_id.0);

                    let funding_str = funding_txo.txid.to_string();

                    {
                        let mut sc = self.stable_channel.lock().unwrap();
                        sc.user_channel_id = user_channel_id.0;
                        update_balances(&self.node, &mut sc);
                    }
                    self.update_balances(); // Update UI immediately

                    audit_event(
                        "CHANNEL_PENDING",
                        json!({
                            "channel_id":            channel_id.to_string(),
                            "user_channel_id":       format!("{}", user_channel_id.0),
                            "temp_channel_id":       temp_id_str,
                            "counterparty_node_id":  counterparty_node_id.to_string(),
                            "funding_txo":           funding_str,
                        }),
                    );

                    self.status_message =
                        format!("Channel {channel_id} is now ready\nTXID: {funding_str}");
                }

                Event::PaymentReceived {
                    amount_msat,
                    payment_hash,
                    custom_records,
                    ..
                } => {
                    let payment_hash_str = format!("{payment_hash}");

                    let signed_stability = custom_records
                        .iter()
                        .find(|record| record.type_num == SIGNED_STABILITY_TLV_TYPE)
                        .map(|record| {
                            self.handle_signed_stability_payment_received(
                                record,
                                amount_msat,
                                &payment_hash_str,
                                &mut ack,
                            )
                        });
                    let handled_signed_stability = signed_stability.is_some();
                    if signed_stability == Some(SignedStabilityHandling::Invalid) {
                        self.record_untrusted_signed_stability_as_lightning(
                            &payment_hash_str,
                            amount_msat,
                            &mut ack,
                        );
                    }

                    // Check for an authenticated trade result or ordinary SYNC_V1 from the LSP.
                    let handled_sync = if handled_signed_stability {
                        false
                    } else {
                        'sync: {
                            for tlv in &custom_records {
                                if tlv.type_num != STABLE_CHANNEL_TLV_TYPE {
                                    continue;
                                }
                                let Ok(raw) = std::str::from_utf8(&tlv.value) else {
                                    continue;
                                };
                                let Ok(envelope) = serde_json::from_str::<serde_json::Value>(raw)
                                else {
                                    continue;
                                };
                                let Some(payload_str) =
                                    envelope.get("payload").and_then(|value| value.as_str())
                                else {
                                    continue;
                                };
                                let Some(signature) =
                                    envelope.get("signature").and_then(|value| value.as_str())
                                else {
                                    continue;
                                };
                                let Ok(payload) =
                                    serde_json::from_str::<serde_json::Value>(payload_str)
                                else {
                                    continue;
                                };
                                let kind = payload.get("type").and_then(|value| value.as_str());
                                if kind != Some(SYNC_MESSAGE_TYPE)
                                    && kind != Some(TRADE_REJECTED_MESSAGE_TYPE)
                                {
                                    continue;
                                }

                                let counterparty = self.stable_channel.lock().unwrap().counterparty;
                                if !self.node.verify_signature(
                                    payload_str.as_bytes(),
                                    signature,
                                    &counterparty,
                                ) {
                                    audit_event(
                                        "TRADE_RESULT_SIGNATURE_INVALID",
                                        json!({ "payment_hash": &payment_hash_str, "type": kind }),
                                    );
                                    continue;
                                }

                                if kind == Some(TRADE_REJECTED_MESSAGE_TYPE) {
                                    let Some(rejection) = parse_trade_rejection(payload_str) else {
                                        audit_event(
                                            "TRADE_REJECTED_V1_PAYLOAD_INVALID",
                                            json!({ "payment_hash": &payment_hash_str }),
                                        );
                                        break 'sync true;
                                    };
                                    let wallet_channel_id =
                                        self.stable_channel.lock().unwrap().channel_id.to_string();
                                    if amount_msat != 1 || rejection.channel_id != wallet_channel_id
                                    {
                                        audit_event(
                                            "TRADE_REJECTED_V1_CONTEXT_INVALID",
                                            json!({ "payment_hash": &payment_hash_str }),
                                        );
                                        break 'sync true;
                                    }
                                    let trade = match self.db.get_trade_by_correlation(
                                        &rejection.trade_id,
                                        &rejection.trade_payment_id,
                                        &rejection.request_hash,
                                    ) {
                                        Ok(Some(trade))
                                            if trade.channel_id == rejection.channel_id =>
                                        {
                                            trade
                                        }
                                        Ok(_) => {
                                            audit_event(
                                                "TRADE_REJECTED_V1_UNMATCHED",
                                                json!({ "payment_hash": &payment_hash_str }),
                                            );
                                            break 'sync true;
                                        }
                                        Err(error) => {
                                            audit_event(
                                                "DB_READ_FAILED",
                                                json!({ "op": "get_trade_by_correlation", "error": error.to_string() }),
                                            );
                                            ack = false;
                                            break 'sync true;
                                        }
                                    };
                                    match self.db.mark_trade_rejected(
                                        trade.id,
                                        &rejection.trade_payment_id,
                                        rejection.reason_code.as_str(),
                                        rejection.decided_at as i64,
                                    ) {
                                        Ok(true) => {
                                            self.pending_trade_payments.retain(|_, pending| {
                                                pending.trade_db_id != trade.id
                                            });
                                            self.status_message =
                                                rejection.reason_code.user_message().to_string();
                                            self.show_toast("Trade rejected", "X");
                                            audit_event(
                                                "TRADE_REJECTED_BY_LSP",
                                                json!({
                                                    "trade_id": rejection.trade_id,
                                                    "reason_code": rejection.reason_code.as_str(),
                                                    "decided_at": rejection.decided_at,
                                                }),
                                            );
                                        }
                                        Ok(false) => {}
                                        Err(error) => {
                                            audit_event(
                                                "DB_WRITE_FAILED",
                                                json!({ "op": "mark_trade_rejected", "error": error.to_string() }),
                                            );
                                            ack = false;
                                        }
                                    }
                                    break 'sync true;
                                }

                                let Some(sync) = parse_incoming_sync(&payload) else {
                                    audit_event(
                                        "SYNC_V1_PAYLOAD_INVALID",
                                        json!({ "payment_hash": &payment_hash_str }),
                                    );
                                    break 'sync true;
                                };
                                let correlation = sync
                                    .trade_id
                                    .as_deref()
                                    .zip(sync.trade_payment_id.as_deref())
                                    .zip(sync.request_hash.as_deref())
                                    .map(|((trade_id, payment_id), request_hash)| {
                                        (trade_id, payment_id, request_hash)
                                    });
                                if correlation.is_some() && amount_msat != 1 {
                                    audit_event(
                                        "SYNC_V1_CORRELATED_AMOUNT_INVALID",
                                        json!({ "payment_hash": &payment_hash_str, "amount_msat": amount_msat }),
                                    );
                                    break 'sync true;
                                }

                                let mut sc = self.stable_channel.lock().unwrap();
                                let wallet_channel_id = sc.channel_id.to_string();
                                if sync.channel_id != wallet_channel_id {
                                    audit_event(
                                        "SYNC_V1_CHANNEL_MISMATCH",
                                        json!({
                                            "payment_hash": &payment_hash_str,
                                            "payload_channel_id": sync.channel_id,
                                            "wallet_channel_id": wallet_channel_id,
                                            "sync_version": sync.sync_version,
                                        }),
                                    );
                                    break 'sync true;
                                }

                                let pending_trade = match correlation {
                                    Some((trade_id, payment_id, request_hash)) => {
                                        self.db.get_trade_by_correlation(
                                            trade_id,
                                            payment_id,
                                            request_hash,
                                        )
                                    }
                                    None => {
                                        self.db.get_pending_trade_by_expected_usd(sync.expected_usd)
                                    }
                                };
                                let pending_trade = match pending_trade {
                                    Ok(trade) => trade,
                                    Err(error) => {
                                        audit_event(
                                            "DB_READ_FAILED",
                                            json!({ "op": "find_trade_for_sync", "error": error.to_string() }),
                                        );
                                        ack = false;
                                        break 'sync true;
                                    }
                                };
                                if correlation.is_some()
                                    && !pending_trade.as_ref().is_some_and(|trade| {
                                        trade.channel_id == sync.channel_id
                                            && stable_channels::trade::target_matches(
                                                trade.new_expected_usd,
                                                sync.expected_usd,
                                            )
                                    })
                                {
                                    audit_event(
                                        "SYNC_V1_CORRELATION_INVALID",
                                        json!({ "payment_hash": &payment_hash_str }),
                                    );
                                    break 'sync true;
                                }

                                stable::update_balances(&self.node, &mut sc);
                                let price = sc.latest_price;
                                let old_expected = sc.expected_usd.0;
                                let live_receiver_sats = sc.stable_receiver_btc.sats;
                                let local_backing_sats = match local_sync_backing_sats(
                                    &sync,
                                    live_receiver_sats,
                                    price,
                                    old_expected,
                                    sc.backing_sats,
                                    pending_trade.as_ref(),
                                ) {
                                    Ok(backing_sats) => backing_sats,
                                    Err(reason) => {
                                        audit_event(
                                            "SYNC_V1_ALLOCATION_REJECTED",
                                            json!({ "payment_hash": &payment_hash_str, "reason": reason }),
                                        );
                                        // A correlated result can arrive while another outbound
                                        // HTLC temporarily lowers live capacity. Keep the local
                                        // LDK event queued for retry instead of consuming it after
                                        // the LSP has already observed successful delivery.
                                        if correlation.is_some() {
                                            ack = false;
                                        }
                                        break 'sync true;
                                    }
                                };
                                let native_sats =
                                    live_receiver_sats.saturating_sub(local_backing_sats);
                                let user_channel_id = format!("{}", sc.user_channel_id);

                                let persistence = if let Some((_, payment_id, _)) = correlation {
                                    self.db
                                        .apply_correlated_trade_acceptance(
                                            &user_channel_id,
                                            sync.sync_version,
                                            sync.expected_usd,
                                            local_backing_sats,
                                            native_sats,
                                            pending_trade.as_ref().unwrap().id,
                                            payment_id,
                                        )
                                        .map(|result| {
                                            (result.allocation_applied, result.trade_resolved)
                                        })
                                } else {
                                    self.db
                                        .apply_sync_if_newer_and_complete_trade(
                                            &user_channel_id,
                                            sync.sync_version,
                                            sync.expected_usd,
                                            local_backing_sats,
                                            native_sats,
                                            pending_trade.as_ref().map(|trade| trade.id),
                                        )
                                        .map(|applied| {
                                            (applied, applied && pending_trade.is_some())
                                        })
                                };
                                match persistence {
                                    Ok((allocation_applied, trade_resolved)) => {
                                        if allocation_applied {
                                            stable::apply_trade_allocation(
                                                &mut sc,
                                                sync.expected_usd,
                                                local_backing_sats,
                                            );
                                        }
                                        drop(sc);
                                        if trade_resolved {
                                            let trade = pending_trade.as_ref().unwrap();
                                            self.pending_trade_payments.retain(|_, pending| {
                                                pending.trade_db_id != trade.id
                                            });
                                            let verb = if trade.action == "buy" {
                                                "USD → BTC"
                                            } else {
                                                "BTC → USD"
                                            };
                                            self.show_toast(
                                                &format!("{} order confirmed", verb),
                                                "OK",
                                            );
                                        }
                                        audit_event(
                                            "SYNC_V1_PROCESSED",
                                            json!({
                                                "sync_version": sync.sync_version,
                                                "allocation_applied": allocation_applied,
                                                "trade_resolved": trade_resolved,
                                                "local_backing_sats": local_backing_sats,
                                                "peer_backing_sats": sync.backing_sats,
                                            }),
                                        );
                                    }
                                    Err(error) => {
                                        audit_event(
                                            "DB_WRITE_FAILED",
                                            json!({ "op": "apply_trade_sync", "error": error.to_string() }),
                                        );
                                        ack = false;
                                    }
                                }
                                break 'sync true;
                            }
                            false
                        }
                    };

                    if handled_signed_stability {
                        // Signed stability metadata takes precedence over the compatibility marker.
                        // Invalid signed records are recorded as ordinary Lightning receipts and
                        // can never downgrade to unsigned stability accounting.
                    } else if handled_sync {
                        // Sync message: update balances but don't record as a normal payment
                        {
                            let mut sc = self.stable_channel.lock().unwrap();
                            update_balances(&self.node, &mut sc);
                        }
                        self.update_balances();
                    } else {
                        let has_stable_control_message = custom_records.iter().any(|tlv| {
                            tlv.type_num == STABLE_CHANNEL_TLV_TYPE && tlv.value.as_slice() != [1u8]
                        });
                        let has_legacy_stability_marker = custom_records.iter().any(|tlv| {
                            tlv.type_num == STABLE_CHANNEL_TLV_TYPE && tlv.value.as_slice() == [1u8]
                        });
                        if has_legacy_stability_marker {
                            audit_event(
                                "LEGACY_STABILITY_MARKER_UNAUTHENTICATED",
                                json!({
                                    "payment_hash": payment_hash_str,
                                    "amount_msat": amount_msat,
                                }),
                            );
                        }
                        if has_stable_control_message || amount_msat < 1000 {
                            audit_event(
                                "PAYMENT_RECEIVED_IGNORED",
                                json!({
                                    "payment_hash": payment_hash_str,
                                    "amount_msat": amount_msat,
                                    "reason": if has_stable_control_message {
                                        "unhandled_stable_control"
                                    } else {
                                        "sub_sat_amount"
                                    },
                                }),
                            );
                        } else {
                            let (amount_usd, btc_price) = history_valuation(amount_msat);
                            // Desktop backing changes only through authenticated stability
                            // metadata. A legacy marker is retained for migration diagnostics but
                            // its settled value is ordinary Lightning.
                            let db_result = self.db.record_payment_and_maybe_update_backing(
                                Some(&payment_hash_str),
                                "lightning",
                                "received",
                                amount_msat,
                                amount_usd,
                                btc_price,
                                "completed",
                                None,
                                None,
                            );
                            match db_result {
                                Ok(persisted) => {
                                    {
                                        let mut sc = self.stable_channel.lock().unwrap();
                                        update_balances(&self.node, &mut sc);
                                        stable::reconcile_incoming(&mut sc);
                                    }
                                    if persisted.clamped {
                                        audit_event(
                                            "PAYMENT_BACKING_CLAMPED",
                                            json!({
                                                "payment_hash": payment_hash_str,
                                                "backing_delta_sats": null,
                                                "new_backing_sats": persisted.new_backing,
                                            }),
                                        );
                                    }
                                    // Persist without touching stable_sats — the
                                    // transaction above is authoritative for backing;
                                    // a full absolute save here could overwrite a
                                    // committed delta with a stale snapshot.
                                    self.save_channel_settings_preserving_backing();
                                    self.update_balances();

                                    if persisted.is_new {
                                        audit_event(
                                            "PAYMENT_RECEIVED",
                                            json!({
                                                "amount_msat": amount_msat,
                                                "payment_hash": payment_hash_str
                                            }),
                                        );
                                        let sats = amount_msat / 1000;
                                        let received_msg = if let Some(usd) = amount_usd {
                                            format!("Payment received: {}", Self::format_price(usd))
                                        } else {
                                            format!(
                                                "Payment received: {}",
                                                Self::format_sats_as_btc(sats)
                                            )
                                        };
                                        self.status_message = received_msg.clone();
                                        self.show_onboarding = false;
                                        self.waiting_for_payment = false;
                                        self.show_toast(&received_msg, "+");
                                    }
                                }
                                Err(e) => {
                                    ack = false;
                                    audit_event(
                                        "PAYMENT_PERSIST_FAILED",
                                        json!({
                                            "payment_hash": payment_hash_str,
                                            "error": e.to_string(),
                                        }),
                                    );
                                    self.status_message =
                                        "Payment received but could not be saved; retrying"
                                            .to_string();
                                }
                            }
                        }
                    }
                }

                Event::PaymentSuccessful {
                    payment_id,
                    payment_hash,
                    payment_preimage: _,
                    fee_paid_msat,
                    ..
                } => {
                    // Keep the shared reconciliation interface compatible with legacy DB rows.
                    let payment_id = Some(payment_id);
                    let payment_hash_str = format!("{payment_hash}");
                    if let Some(pid) = payment_id {
                        if let Err(error) = self.db.mark_trade_fee_paid(&format!("{pid}")) {
                            ack = false;
                            audit_event(
                                "TRADE_FEE_STATUS_PERSIST_FAILED",
                                json!({ "payment_id": format!("{pid}"), "error": error.to_string() }),
                            );
                        }
                    }

                    // Payment success proves that the fee reached the LSP, not that it accepted the
                    // trade. Keep it pending until the LSP's signed SYNC_V1 arrives.
                    let mut pending_trade =
                        payment_id.and_then(|pid| self.pending_trade_payments.get(&pid).cloned());
                    if pending_trade.is_none() {
                        if let Some(pid) = payment_id {
                            if let Some(row) = self
                                .db
                                .get_pending_trade_by_payment_id(&format!("{pid}"))
                                .ok()
                                .flatten()
                            {
                                pending_trade = Some(PendingTradePayment {
                                    new_expected_usd: row.new_expected_usd,
                                    backing_sats: row.new_backing_sats,
                                    trade_db_id: row.id,
                                    action: row.action,
                                });
                            }
                        }
                    }

                    if let Some(trade) = pending_trade {
                        audit_event(
                            "TRADE_FEE_CONFIRMED_AWAITING_SYNC",
                            json!({
                                "payment_hash": payment_hash_str,
                                "trade_id": trade.trade_db_id,
                                "action": trade.action,
                                "new_expected_usd": trade.new_expected_usd,
                                "backing_sats": trade.backing_sats,
                                "fee_paid_msat": fee_paid_msat,
                            }),
                        );
                        self.update_balances();
                        self.status_message =
                            "Trade fee confirmed; waiting for LSP acceptance".to_string();
                    } else if let Some(pid) = payment_id {
                        match self.db.is_trade_payment(&format!("{pid}")) {
                            Err(e) => {
                                ack = false;
                                audit_event(
                                    "TRADE_PAYMENT_CLASSIFICATION_FAILED",
                                    json!({
                                        "payment_hash": payment_hash_str,
                                        "payment_id": format!("{pid}"),
                                        "error": e.to_string(),
                                    }),
                                );
                            }
                            Ok(true) => {
                                // SYNC_V1 can arrive first and atomically complete the trade. Do not
                                // run ordinary outgoing reconciliation when LDK later reports its fee.
                                audit_event(
                                    "TRADE_FEE_CONFIRMED_AFTER_SYNC",
                                    json!({
                                        "payment_hash": payment_hash_str,
                                        "payment_id": format!("{pid}"),
                                        "fee_paid_msat": fee_paid_msat,
                                    }),
                                );
                            }
                            Ok(false) => {
                                self.handle_normal_payment_success(
                                    payment_id,
                                    &payment_hash_str,
                                    fee_paid_msat,
                                    &mut ack,
                                );
                            }
                        }
                    } else {
                        self.handle_normal_payment_success(
                            payment_id,
                            &payment_hash_str,
                            fee_paid_msat,
                            &mut ack,
                        );
                    }
                }

                Event::PaymentFailed {
                    payment_id,
                    payment_hash,
                    reason,
                } => {
                    let payment_id = Some(payment_id);
                    let mut handled_stability_failure = false;
                    if let Some(pid) = payment_id {
                        match self.db.fail_pending_stability_payment(&format!("{pid}")) {
                            Ok(Some(rollback)) => {
                                handled_stability_failure = true;
                                if rollback.restored {
                                    if let (Some(uid), Some(before), Some(after)) = (
                                        rollback.user_channel_id.as_deref(),
                                        rollback.backing_sats_before,
                                        rollback.backing_sats_after,
                                    ) {
                                        let mut sc = self.stable_channel.lock().unwrap();
                                        if format!("{}", sc.user_channel_id) == uid
                                            && sc.backing_sats == after
                                        {
                                            sc.backing_sats = before;
                                            sc.native_sats =
                                                sc.stable_receiver_btc.sats.saturating_sub(before);
                                            stable::recompute_native(&mut sc);
                                            sc.last_stability_payment = 0;
                                            sc.payment_made = false;
                                        }
                                    }
                                }
                                self.status_message = if rollback.restored {
                                    "Stability payment failed; allocation restored".to_string()
                                } else {
                                    "Stability payment failed; newer allocation preserved"
                                        .to_string()
                                };
                                self.show_toast("Stability payment failed", "X");
                            }
                            Ok(None) => {}
                            Err(e) => {
                                handled_stability_failure = true;
                                ack = false;
                                audit_event(
                                    "STABILITY_PAYMENT_FAILURE_PERSIST_FAILED",
                                    json!({
                                        "payment_id": format!("{pid}"),
                                        "error": e.to_string(),
                                    }),
                                );
                            }
                        }
                    }

                    if !handled_stability_failure {
                        let mut is_trade_payment = false;
                        let pending_trade = if let Some(pid) = payment_id {
                            self.pending_trade_payments.remove(&pid);
                            match self.db.mark_trade_payment_failed(&format!("{pid}")) {
                                Ok(Some(row)) => {
                                    is_trade_payment = true;
                                    Some(PendingTradePayment {
                                        new_expected_usd: row.new_expected_usd,
                                        backing_sats: row.new_backing_sats,
                                        trade_db_id: row.id,
                                        action: row.action,
                                    })
                                }
                                Ok(None) => match self.db.is_trade_payment(&format!("{pid}")) {
                                    Ok(found) => {
                                        is_trade_payment = found;
                                        None
                                    }
                                    Err(error) => {
                                        ack = false;
                                        audit_event(
                                            "TRADE_PAYMENT_CLASSIFICATION_FAILED",
                                            json!({ "payment_id": format!("{pid}"), "error": error.to_string() }),
                                        );
                                        None
                                    }
                                },
                                Err(error) => {
                                    ack = false;
                                    audit_event(
                                        "TRADE_PAYMENT_FAILURE_PERSIST_FAILED",
                                        json!({ "payment_id": format!("{pid}"), "error": error.to_string() }),
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        };

                        if let Some(trade) = pending_trade {
                            audit_event(
                                "TRADE_FAILED",
                                json!({
                                    "payment_hash": payment_hash.map(|h| format!("{h}")),
                                    "action": trade.action,
                                    "new_expected_usd": trade.new_expected_usd,
                                    "reason": format!("{:?}", reason),
                                }),
                            );

                            let verb = if trade.action == "buy" {
                                "USD → BTC"
                            } else {
                                "BTC → USD"
                            };
                            self.status_message = format!("{} order failed: {:?}", verb, reason);
                            self.show_toast(&format!("{} order failed", verb), "X");
                        } else if !is_trade_payment && ack {
                            // Check if this is a pending outgoing payment
                            let pending =
                                payment_id.and_then(|pid| self.pending_payments.remove(&pid));
                            if let Some(p) = pending {
                                let _ =
                                    self.db
                                        .update_payment_status(p.payment_db_id, "failed", None);
                            }

                            audit_event(
                                "PAYMENT_FAILED",
                                json!({
                                    "payment_hash": payment_hash.map(|h| format!("{h}")),
                                    "reason": format!("{:?}", reason),
                                }),
                            );

                            self.status_message = format!("Payment failed: {:?}", reason);
                            self.show_toast("Payment failed", "X");
                        }
                    }
                }

                Event::ChannelClosed {
                    channel_id,
                    user_channel_id,
                    counterparty_node_id,
                    reason,
                    ..
                } => {
                    audit_event(
                        "CHANNEL_CLOSED",
                        json!({
                            "channel_id": format!("{channel_id}"),
                            "user_channel_id": format!("{}", user_channel_id.0),
                            "counterparty_node_id": counterparty_node_id.to_string(),
                            "reason": closure_reason_to_json(&reason)
                        }),
                    );
                    self.status_message = format!("Channel {channel_id} has been closed");
                    self.show_toast("Channel closed", "-");

                    let _ = self.db.fail_desktop_splice(&user_channel_id.0.to_string());
                    if let Ok(mut pending) = self.pending_splice.lock() {
                        if pending.as_ref().is_some_and(|splice| splice.user_channel_id == user_channel_id.0) {
                            *pending = None;
                            self.pending_splice_deduction = None;
                            self.auto_splice_onchain_at_start
                                .store(0, std::sync::atomic::Ordering::Relaxed);
                            self.auto_splice_in_progress
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                        }
                    }

                    // Clear stable state so a new channel starts fresh
                    {
                        let mut sc = self.stable_channel.lock().unwrap();
                        // Always clear if this is our channel OR if no channels remain
                        if sc.user_channel_id == user_channel_id.0
                            || self.node.list_channels().is_empty()
                        {
                            let _ = self.db.delete_channel(&format!("{}", sc.user_channel_id));
                            sc.expected_usd = USD::from_f64(0.0);
                            sc.backing_sats = 0;
                            sc.native_sats = 0;
                            sc.native_channel_btc = Bitcoin::from_sats(0);
                            sc.stable_receiver_btc = Bitcoin::from_sats(0);
                            sc.stable_receiver_usd = USD::from_f64(0.0);
                            sc.channel_id =
                                ldk_node::lightning::ln::types::ChannelId::from_bytes([0; 32]);
                            sc.user_channel_id = 0;
                        }
                    }

                    // Don't show onboarding after close — the update() loop
                    // already checks for onchain/pending funds before deciding.
                    // Setting it here would flash the onboarding screen before
                    // the closed channel's funds appear onchain.
                    self.waiting_for_payment = false;
                }

                Event::SpliceNegotiated {
                    channel_id,
                    user_channel_id,
                    new_funding_txo,
                    ..
                } => {
                    // NOTE: Do NOT clear auto_splice_in_progress here!
                    // The onchain balance doesn't update until the splice tx confirms.
                    // Clearing the flag here allows the auto-splice to fire again on
                    // the same unspent UTXO, creating duplicate splice_in calls.

                    audit_event(
                        "SPLICE_PENDING",
                        json!({
                            "channel_id": format!("{channel_id}"),
                            "user_channel_id": format!("{}", user_channel_id.0),
                            "funding_txo": format!("{new_funding_txo}")
                        }),
                    );

                    let txid_str = new_funding_txo.txid.to_string();
                    let live_funding = self.node.list_channels().iter()
                        .find(|ch| ch.user_channel_id == user_channel_id && ch.channel_id == channel_id)
                        .and_then(|ch| ch.funding_txo).map(|outpoint| outpoint.to_string());
                    let association = match self.db.associate_desktop_splice_funding(
                        &user_channel_id.0.to_string(), live_funding.as_deref(),
                        &new_funding_txo.to_string(), &txid_str,
                    ) {
                        Ok(Some(association)) => Some(association),
                        Ok(None) => None,
                        Err(error) => {
                            audit_event("DB_WRITE_FAILED", json!({ "op": "associate_desktop_splice_funding", "txid": txid_str, "error": error.to_string() }));
                            break; // Preserve the event for a storage retry.
                        }
                    };
                    if association.as_ref().is_some_and(|operation| !operation.is_current) {
                        // A delayed old negotiation cannot roll a replacement backward.
                        let _ = self.node.event_handled();
                        continue;
                    }
                    let pending_direction = match association.as_ref() {
                        Some(operation) => Some(operation.direction.clone()),
                        // Legacy rows can only be identified by an already-known exact txid.
                        None => match self.db.get_splice_direction(&txid_str) {
                            Ok(direction) => direction,
                            Err(error) => {
                                audit_event("DB_WRITE_FAILED", json!({ "op": "get_splice_direction", "txid": txid_str, "error": error.to_string() }));
                                break; // Preserve the event for a storage retry.
                            }
                        },
                    };
                    if pending_direction.is_none() {
                        // No retry can supply an identity that was never recorded. LDK reports a
                        // negotiation after ChannelClosed when the channel closed with our funding
                        // signatures ready, and a pre-upgrade row may carry no transaction ID.
                        // Retaining the event would block every later payment and channel event,
                        // across restarts, so record it for reconciliation and move on.
                        //
                        // Nothing is attached: a legacy row stays pending and is named in the
                        // record, and no splice-out deduction is booked from a guess. If this
                        // was a withdrawal past the native balance, the over-backed repair
                        // lowers the stable claim to what the channel holds once it locks.
                        let legacy_rows = match self.db.legacy_pending_splices_without_txid() {
                            Ok(rows) => rows,
                            Err(error) => {
                                audit_event("DB_WRITE_FAILED", json!({ "op": "legacy_pending_splices_without_txid", "txid": txid_str, "error": error.to_string() }));
                                break; // Preserve the event for a storage retry.
                            }
                        };
                        audit_event(
                            "SPLICE_NEGOTIATED_UNMATCHED",
                            json!({
                                "channel_id": format!("{channel_id}"),
                                "user_channel_id": format!("{}", user_channel_id.0),
                                "funding_txo": format!("{new_funding_txo}"),
                                "channel_listed": live_funding.is_some(),
                                "stable_deduction": "not booked; left to the over-backed repair",
                                "legacy_rows_awaiting_reconciliation": legacy_rows.iter().map(|(id, kind, amount_msat)| json!({
                                    "payment_row_id": id, "payment_type": kind, "amount_msat": amount_msat,
                                })).collect::<Vec<_>>(),
                            }),
                        );
                        self.status_message = if legacy_rows.is_empty() {
                            "Splice transaction matches no recorded operation".to_string()
                        } else {
                            "Splice transaction matches no recorded operation; an earlier move needs reconciliation".to_string()
                        };
                        self.update_balances();
                        let _ = self.node.event_handled();
                        continue;
                    }
                    if let Some(operation) = association.as_ref() {
                        if let Ok(mut pending) = self.pending_splice.lock() {
                            if let Some(splice) = pending.as_mut().filter(|splice| splice.payment_row_id == operation.payment_row_id) {
                                splice.note_negotiated_funding(user_channel_id.0, new_funding_txo);
                            }
                        }
                    }
                    if self.pending_splice_deduction.as_ref().is_some_and(|pending| pending.txid != txid_str) {
                        // An obsolete lookup must not retry reconciliation against the old txid.
                        self.pending_splice_deduction = None;
                    }

                    let live_splice_out = pending_direction.as_deref() == Some("out")
                        && !self.db.is_splice_stable_reconciled(&txid_str).unwrap_or(true);

                    // Deduct stable balance if splice-out exceeded native BTC.
                    // Uses the same capacity-delta approach as the LSP (via bitcoind)
                    // so both sides compute identical expected_usd.
                    let txid_str = new_funding_txo.txid.to_string();
                    let vout = new_funding_txo.vout;

                    let old_channel_value_sats = self
                        .node
                        .list_channels()
                        .iter()
                        .find(|c| c.user_channel_id.0 == user_channel_id.0)
                        .map(|c| c.channel_value_sats);

                    if live_splice_out {
                        if let Some(old_value) = old_channel_value_sats {
                            let (receiver_sats_at_start, backing_sats_at_start) = {
                                let sc = self.stable_channel.lock().unwrap();
                                (sc.stable_receiver_btc.sats, sc.backing_sats)
                            };
                            // Run the esplora lookup off the UI thread; the deduction is applied in
                            // poll_pending_splice_deduction() when the result lands (never blocks).
                            let (tx, rx) = std::sync::mpsc::channel();
                            let txid_for_lookup = txid_str.clone();
                            std::thread::spawn(move || {
                                let _ = tx.send(Self::lookup_funding_output_sats_esplora(
                                    &txid_for_lookup,
                                    vout,
                                ));
                            });
                            self.pending_splice_deduction = Some(PendingSpliceDeduction {
                                old_value_sats: old_value,
                                receiver_sats_at_start,
                                backing_sats_at_start,
                                txid: txid_str.clone(),
                                vout,
                                channel_ready_seen: false,
                                rx: Some(rx),
                                resolved_new_value: None,
                                retry_after: None,
                            });
                        }
                    }

                    self.status_message = format!("Splice pending - tx: {}", new_funding_txo.txid);
                    self.show_toast("Splice pending", "~");
                    self.update_balances();
                }

                Event::SpliceNegotiationFailed {
                    channel_id,
                    user_channel_id,
                    ..
                } => {
                    // In Node 0.8 this also describes a failed fee-bump negotiation.
                    // It does not abandon an already negotiated funding transaction.
                    let negotiated = self.pending_splice.lock().ok().is_some_and(|pending|
                        pending.as_ref().is_some_and(|splice| splice.user_channel_id == user_channel_id.0 && splice.new_funding_txo.is_some()));
                    match self.db.desktop_splice_has_negotiated_funding(&user_channel_id.0.to_string()) {
                        Ok(durable_negotiated) if negotiated || durable_negotiated => {
                            self.status_message = "Splice negotiation failed; existing funding is still pending".to_string();
                            let _ = self.node.event_handled();
                            continue;
                        }
                        Err(error) => {
                            audit_event("DB_WRITE_FAILED", json!({ "op": "desktop_splice_has_negotiated_funding", "error": error.to_string() }));
                            break;
                        }
                        _ => {}
                    }
                    let _ = self.db.fail_desktop_splice(&user_channel_id.0.to_string());
                    if let Ok(mut pending) = self.pending_splice.lock() {
                        if pending.as_ref().is_some_and(|splice| splice.user_channel_id == user_channel_id.0) {
                            *pending = None;
                            self.auto_splice_onchain_at_start
                                .store(0, std::sync::atomic::Ordering::Relaxed);
                            self.auto_splice_in_progress
                                .store(false, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    audit_event(
                        "SPLICE_FAILED",
                        json!({
                            "channel_id": format!("{channel_id}"),
                            "user_channel_id": format!("{:?}", user_channel_id)
                        }),
                    );
                    self.status_message = "Splice failed".to_string();
                    self.show_toast("Splice failed", "!");
                }

                _ => {
                    audit_event(
                        "EVENT_IGNORED",
                        json!({
                            "event_type": format!("{:?}", event)
                        }),
                    );
                }
            }

            if ack {
                let _ = self.node.event_handled();
            } else {
                // LDK returns the same queue-front event until it is acknowledged.
                // Exit this processing pass so a transient DB failure cannot spin forever.
                break;
            }
        }
    }

    /// Apply a deferred splice-out deduction once its background esplora lookup lands.
    /// Non-blocking: returns immediately while the lookup is still in flight.
    fn poll_pending_splice_deduction(&mut self) {
        let (new_value_opt, newly_resolved) = match self.pending_splice_deduction.as_mut() {
            Some(pending) => {
                if pending
                    .retry_after
                    .is_some_and(|retry_after| std::time::Instant::now() < retry_after)
                {
                    return;
                }
                pending.retry_after = None;

                if let Some(new_value) = pending.resolved_new_value {
                    (new_value, false)
                } else {
                    let new_value = match pending.rx.as_ref() {
                        Some(recv) => match recv.try_recv() {
                            Ok(value) => value,
                            Err(std::sync::mpsc::TryRecvError::Empty) => return,
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => None,
                        },
                        None => {
                            audit_event(
                                "SPLICE_OUT_LOOKUP_STATE_INVALID",
                                json!({ "txid": pending.txid.clone() }),
                            );
                            None
                        }
                    };
                    pending.resolved_new_value = Some(new_value);
                    pending.rx = None;
                    (new_value, true)
                }
            }
            None => return,
        };
        let mut pending = self.pending_splice_deduction.take().unwrap();
        if self
            .db
            .is_splice_stable_reconciled(&pending.txid)
            .unwrap_or(false)
        {
            audit_event(
                "SPLICE_RECONCILE_SKIPPED_ALREADY_DEDUCTED",
                json!({ "txid": pending.txid.clone(), "source": "funding_lookup" }),
            );
            return;
        }

        let exact_splice_out_sats = match new_value_opt {
            Some(new_value) => {
                if newly_resolved {
                    audit_event(
                        "SPLICE_PENDING_LOOKUP",
                        json!({
                            "old_channel_sats": pending.old_value_sats,
                            "new_channel_sats": new_value,
                            "delta_sats": (new_value as i64) - (pending.old_value_sats as i64),
                        }),
                    );
                }
                (new_value < pending.old_value_sats).then_some(pending.old_value_sats - new_value)
            }
            None => {
                if newly_resolved {
                    println!(
                        "[SplicePending] Could not look up funding output {}:{}",
                        pending.txid, pending.vout
                    );
                    audit_event(
                        "SPLICE_PENDING_LOOKUP_FAILED",
                        json!({
                            "txid": pending.txid.clone(),
                            "vout": pending.vout,
                        }),
                    );
                }
                None
            }
        };

        // If ChannelReady has not arrived yet, a failed or inconsistent lookup can simply leave
        // reconciliation to that event's balance-based fallback.
        if exact_splice_out_sats.is_none() && !pending.channel_ready_seen {
            return;
        }

        let mut sc = self.stable_channel.lock().unwrap();
        update_balances(&self.node, &mut sc);
        let price = sc.latest_price;
        if !price.is_finite() || price <= 0.0 {
            drop(sc);
            pending.retry_after =
                Some(std::time::Instant::now() + Duration::from_secs(BALANCE_UPDATE_INTERVAL_SECS));
            self.pending_splice_deduction = Some(pending);
            audit_event(
                "SPLICE_OUT_RECONCILE_DEFERRED_NO_PRICE",
                json!({ "source": "funding_lookup" }),
            );
            return;
        }
        let mut reconciled = sc.clone();
        let (usd_deducted, source) = if let Some(splice_out_sats) = exact_splice_out_sats {
            (
                stable::deduct_outgoing_from_snapshot(
                    &mut reconciled,
                    pending.receiver_sats_at_start,
                    pending.backing_sats_at_start,
                    splice_out_sats,
                    price,
                ),
                "funding_lookup",
            )
        } else {
            (
                stable::reconcile_outgoing(&mut reconciled, price),
                "channel_ready_lookup_fallback",
            )
        };

        match self.db.persist_splice_reconciliation(
            &pending.txid,
            &reconciled.channel_id.to_string(),
            &format!("{}", reconciled.user_channel_id),
            reconciled.expected_usd.0,
            reconciled.backing_sats,
            reconciled.native_sats,
            reconciled.note.as_deref(),
        ) {
            Ok(true) => {
                *sc = reconciled;
                audit_event(
                    "SPLICE_OUT_STABLE_RECONCILED",
                    json!({
                        "txid": pending.txid.clone(),
                        "splice_out_sats": exact_splice_out_sats,
                        "usd_deducted": usd_deducted,
                        "new_expected_usd": sc.expected_usd.0,
                        "new_backing_sats": sc.backing_sats,
                        "btc_price": price,
                        "source": source,
                    }),
                );
            }
            Ok(false) => audit_event(
                "SPLICE_RECONCILE_SKIPPED_ALREADY_DEDUCTED",
                json!({ "txid": pending.txid.clone(), "source": source }),
            ),
            Err(e) => {
                audit_event(
                    "DB_WRITE_FAILED",
                    json!({
                        "op": "persist_splice_reconciliation",
                        "txid": pending.txid.clone(),
                        "error": e.to_string(),
                        "will_retry": true,
                    }),
                );
                drop(sc);
                pending.retry_after = Some(std::time::Instant::now() + Duration::from_secs(1));
                self.pending_splice_deduction = Some(pending);
            }
        }
    }

    /// Look up the value (in sats) of a specific transaction output via esplora.
    ///
    /// Queries `{esplora_url}/tx/{txid}` and extracts the output value at the given vout.
    /// Works for both confirmed and mempool transactions.
    ///
    /// Returns None if the lookup fails (tx not found, network error, etc.)
    fn lookup_funding_output_sats_esplora(txid: &str, vout: u32) -> Option<u64> {
        let url = format!("{}/tx/{}", DEFAULT_CHAIN_URL, txid);

        let response = stable_channels::price_feeds::bounded_agent()
            .get(&url)
            .call()
            .ok()?;

        let json: serde_json::Value = response.into_json().ok()?;
        let vouts = json["vout"].as_array()?;
        let output = vouts.get(vout as usize)?;
        let value_sats = output["value"].as_u64()?;

        Some(value_sats)
    }

    fn format_currency(v: f64) -> String {
        let s = format!("{:.2}", v); // "112226.70"
        let (int, frac) = s.split_once('.').unwrap();

        let int_with_commas = int
            .chars()
            .rev()
            .collect::<Vec<_>>()
            .chunks(3)
            .map(|c| c.iter().collect::<String>())
            .collect::<Vec<_>>()
            .join(",");

        let int_with_commas = int_with_commas.chars().rev().collect::<String>();
        format!("${}.{}", int_with_commas, frac)
    }

    fn format_time_ago(secs: u64) -> String {
        // Round to nearest 10 seconds
        let rounded = ((secs + 5) / 10) * 10;

        if rounded < 60 {
            format!("{}s ago", rounded)
        } else {
            let mins = rounded / 60;
            let remaining_secs = rounded % 60;
            if remaining_secs == 0 {
                format!("{}m ago", mins)
            } else {
                format!("{}m {}s ago", mins, remaining_secs)
            }
        }
    }

    /// Format a unix timestamp as a UTC datetime string
    fn format_timestamp(timestamp: i64) -> String {
        match Utc.timestamp_opt(timestamp, 0) {
            chrono::LocalResult::Single(dt) => dt.format("%Y-%m-%d %H:%M UTC").to_string(),
            _ => "Invalid time".to_string(),
        }
    }

    /// Short timestamp for compact tables (MM-DD HH:MM)
    #[allow(dead_code)]
    fn format_short_timestamp(timestamp: i64) -> String {
        match Utc.timestamp_opt(timestamp, 0) {
            chrono::LocalResult::Single(dt) => dt.format("%m-%d %H:%M").to_string(),
            _ => "—".to_string(),
        }
    }

    /// Relative timestamp: "just now", "5m ago", "3h ago", "2d ago", or "MM/DD" beyond a week.
    fn format_relative_timestamp(timestamp: i64) -> String {
        let now = Utc::now().timestamp();
        let diff = (now - timestamp).max(0);
        if diff < 60 {
            "just now".to_string()
        } else if diff < 3600 {
            format!("{}m ago", diff / 60)
        } else if diff < 86400 {
            format!("{}h ago", diff / 3600)
        } else if diff < 604800 {
            format!("{}d ago", diff / 86400)
        } else {
            match Utc.timestamp_opt(timestamp, 0) {
                chrono::LocalResult::Single(dt) => dt.format("%m/%d").to_string(),
                _ => "—".to_string(),
            }
        }
    }

    /// Paint a small hourglass icon (line art). Roughly mirrors iOS's
    /// `hourglass` SF Symbol — two triangles meeting at a pinch in the middle.
    fn paint_hourglass(painter: &egui::Painter, center: egui::Pos2, size: f32, color: Color32) {
        let w = size * 0.55;
        let h = size;
        let top = center.y - h / 2.0;
        let bot = center.y + h / 2.0;
        let left = center.x - w / 2.0;
        let right = center.x + w / 2.0;
        let stroke = egui::Stroke::new(1.2, color);
        // Top + bottom horizontal caps
        painter.line_segment([egui::pos2(left, top), egui::pos2(right, top)], stroke);
        painter.line_segment([egui::pos2(left, bot), egui::pos2(right, bot)], stroke);
        // X-cross meeting at center
        painter.line_segment([egui::pos2(left, top), egui::pos2(right, bot)], stroke);
        painter.line_segment([egui::pos2(right, top), egui::pos2(left, bot)], stroke);
    }

    /// Paint a "verified" badge — filled green circle with a white checkmark
    /// inside. Approximates iOS's `checkmark.shield.fill` at small sizes
    /// without needing SF Symbols or a vector glyph.
    fn paint_check_badge(painter: &egui::Painter, center: egui::Pos2, size: f32) {
        // Filled green circle.
        painter.circle_filled(center, size * 0.5, theme::SUCCESS);
        // White checkmark, two segments forming the ✓ shape.
        let stroke = egui::Stroke::new((size * 0.10).max(2.0), Color32::WHITE);
        let p1 = egui::pos2(center.x - size * 0.18, center.y + size * 0.02);
        let p2 = egui::pos2(center.x - size * 0.04, center.y + size * 0.16);
        let p3 = egui::pos2(center.x + size * 0.20, center.y - size * 0.13);
        painter.line_segment([p1, p2], stroke);
        painter.line_segment([p2, p3], stroke);
    }

    /// Paint an "external link" icon — a rounded square with an arrow pointing
    /// out the top-right corner. Roughly mirrors iOS's `arrow.up.right.square`.
    fn paint_explorer_arrow(
        painter: &egui::Painter,
        center: egui::Pos2,
        size: f32,
        color: Color32,
    ) {
        let stroke = egui::Stroke::new(1.2, color);
        // Square outline (slightly smaller than overall size so the arrow can extend out)
        let box_size = size * 0.7;
        let box_rect = egui::Rect::from_center_size(
            egui::pos2(center.x - size * 0.1, center.y + size * 0.1),
            egui::vec2(box_size, box_size),
        );
        painter.rect_stroke(
            box_rect,
            egui::CornerRadius::same(1),
            stroke,
            egui::StrokeKind::Outside,
        );
        // Arrow shaft from box's interior to upper-right (outside the box)
        let p1 = egui::pos2(center.x - size * 0.1, center.y + size * 0.1);
        let p2 = egui::pos2(center.x + size * 0.45, center.y - size * 0.45);
        painter.line_segment([p1, p2], stroke);
        // Arrowhead at p2: two short strokes forming a chevron
        let head = size * 0.25;
        painter.line_segment([p2, egui::pos2(p2.x - head, p2.y)], stroke);
        painter.line_segment([p2, egui::pos2(p2.x, p2.y + head)], stroke);
    }

    /// Pure mathematical point computation on the curve (Single Responsibility Principle).
    fn calculate_curve_point(
        pattern: CurvePattern,
        u: f32,
        detail_scale: f32,
        center: egui::Pos2,
        scale: f32,
    ) -> egui::Pos2 {
        let t = u * std::f32::consts::TAU;
        match pattern {
            CurvePattern::SixPetalSpiral => {
                let d = 3.0 + detail_scale * 0.25;
                let base_x = 5.0 * t.cos() + d * (5.0 * t).cos();
                let base_y = 5.0 * t.sin() - d * (5.0 * t).sin();
                let s = (2.2 + detail_scale * 0.45) * 1.85 * scale;
                egui::pos2(center.x + base_x * s, center.y + base_y * s)
            }
            CurvePattern::SpiralSearch => {
                let angle = t * 4.0;
                let radius = (8.0 + (1.0 - t.cos()) * (8.5 + detail_scale * 2.4)) * 1.4 * scale;
                egui::pos2(
                    center.x + angle.cos() * radius,
                    center.y + angle.sin() * radius,
                )
            }
        }
    }

    /// Paint mathematical curve progress indicator on an egui painter (Single Responsibility & Interface Segregation).
    fn paint_curve_on_painter(
        painter: &egui::Painter,
        rect: egui::Rect,
        pattern: CurvePattern,
        primary_color: Color32,
        glow_color: Color32,
        time: f64,
    ) {
        let center = rect.center();
        let scale = (rect.width().min(rect.height()) / 100.0).max(0.1);

        let pulse_duration = 4.2;
        let pulse_angle = ((time % pulse_duration) / pulse_duration) as f32 * std::f32::consts::TAU;
        let detail_scale = 0.52 + (((pulse_angle + 0.55).sin() + 1.0) / 2.0) * 0.48;

        let duration = 4.6;
        let progress = ((time % duration) / duration) as f32;

        let track_color = primary_color.gamma_multiply(0.14);
        let track_steps = 96;
        let mut prev_pt: Option<egui::Pos2> = None;
        for step in 0..=track_steps {
            let u = step as f32 / track_steps as f32;
            let pt = Self::calculate_curve_point(pattern, u, detail_scale, center, scale);
            if let Some(p0) = prev_pt {
                painter.line_segment([p0, pt], egui::Stroke::new(1.2 * scale, track_color));
            }
            prev_pt = Some(pt);
        }

        let trail_count = 36;
        let trail_span = if pattern == CurvePattern::SpiralSearch {
            0.28
        } else {
            0.34
        };

        for i in (0..trail_count).rev() {
            let offset_frac = i as f32 / (trail_count - 1) as f32;
            let mut u = progress - offset_frac * trail_span;
            if u < 0.0 {
                u += 1.0;
            }
            let pt = Self::calculate_curve_point(pattern, u, detail_scale, center, scale);

            let intensity = (1.0 - offset_frac).powf(0.56);
            let particle_radius = (1.0 + (1.0 - offset_frac) * 2.8) * scale;

            let t = 1.0 - offset_frac;
            let r = (glow_color.r() as f32 + (primary_color.r() as f32 - glow_color.r() as f32) * t)
                as u8;
            let g = (glow_color.g() as f32 + (primary_color.g() as f32 - glow_color.g() as f32) * t)
                as u8;
            let b = (glow_color.b() as f32 + (primary_color.b() as f32 - glow_color.b() as f32) * t)
                as u8;
            let alpha = (intensity * 0.85 * 255.0).clamp(0.0, 255.0) as u8;

            let color = egui::Color32::from_rgba_unmultiplied(r, g, b, alpha);
            painter.circle_filled(pt, particle_radius, color);
        }

        let head_pt = Self::calculate_curve_point(pattern, progress, detail_scale, center, scale);
        painter.circle_filled(head_pt, 6.5 * scale, primary_color.gamma_multiply(0.22));
        painter.circle_filled(head_pt, 4.0 * scale, glow_color.gamma_multiply(0.55));
        painter.circle_filled(head_pt, 2.2 * scale, egui::Color32::WHITE);
    }

    /// Animated progress indicator with mathematical curve particle trail (Single Responsibility).
    fn paint_curve_progress_indicator(
        ui: &mut egui::Ui,
        size: egui::Vec2,
        pattern: CurvePattern,
        primary_color: Color32,
        glow_color: Color32,
    ) -> egui::Response {
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            let time = ui.input(|i| i.time);
            ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
            Self::paint_curve_on_painter(
                ui.painter(),
                rect,
                pattern,
                primary_color,
                glow_color,
                time,
            );
        }
        response
    }

    /// Format BTC with iOS-style spaced digit groups: "0.00 039 094" (2/3/3
    /// digits separated by thin spaces). Matches iOS `btcSpacedFormatted`.
    fn format_btc_spaced(btc: f64) -> String {
        let raw = format!("{:.8}", btc);
        if let Some(dot_idx) = raw.find('.') {
            let whole = &raw[..dot_idx];
            let decimals: Vec<char> = raw[dot_idx + 1..].chars().collect();
            if decimals.len() >= 8 {
                let a: String = decimals[0..2].iter().collect();
                let b: String = decimals[2..5].iter().collect();
                let c: String = decimals[5..8].iter().collect();
                return format!("{}.{}\u{2009}{}\u{2009}{}", whole, a, b, c);
            }
        }
        raw
    }

    /// Canonical Bitcoin display: "0.00 100 000 BTC" for any sat value.
    fn format_sats_as_btc(sats: u64) -> String {
        format!(
            "{} BTC",
            Self::format_btc_spaced(sats as f64 / 100_000_000.0)
        )
    }

    /// Canonical Bitcoin display for msat values: same "0.00 000 001 BTC" shape.
    fn format_msats_as_btc(msats: u64) -> String {
        format!(
            "{} BTC",
            Self::format_btc_spaced(msats as f64 / 100_000_000_000.0)
        )
    }

    fn stable_trade_fee(amount_usd: f64) -> f64 {
        amount_usd * STABLE_CHANNEL_TRADE_FEE_RATE
    }

    fn stable_trade_fee_label() -> String {
        format!("Fee ({:.0}%)", STABLE_CHANNEL_TRADE_FEE_RATE * 100.0)
    }

    fn counterparty_forwarding_fee_params(&self) -> (u64, u64) {
        self.node
            .list_channels()
            .iter()
            .find(|c| c.is_channel_ready)
            .map(|channel| {
                (
                    channel
                        .counterparty.forwarding_info.as_ref()
                        .map(|info| u64::from(info.fee_base_msat))
                        .unwrap_or(LIGHTNING_DEFAULT_FORWARDING_FEE_BASE_MSAT),
                    channel
                        .counterparty.forwarding_info.as_ref()
                        .map(|info| u64::from(info.fee_proportional_millionths))
                        .unwrap_or(LIGHTNING_DEFAULT_FORWARDING_FEE_PROPORTIONAL_MILLIONTHS),
                )
            })
            .unwrap_or((
                LIGHTNING_DEFAULT_FORWARDING_FEE_BASE_MSAT,
                LIGHTNING_DEFAULT_FORWARDING_FEE_PROPORTIONAL_MILLIONTHS,
            ))
    }

    fn estimated_lightning_fee_sats(&self, amount_sats: u64) -> u64 {
        let (base_msat, proportional_millionths) = self.counterparty_forwarding_fee_params();
        let amount_msat = amount_sats.saturating_mul(1000);
        let proportional_msat = amount_msat.saturating_mul(proportional_millionths) / 1_000_000;
        base_msat
            .saturating_add(proportional_msat)
            .saturating_add(999)
            / 1000
    }

    fn lightning_fee_text(&self, amount_sats: u64) -> String {
        let fee_sats = self.estimated_lightning_fee_sats(amount_sats);
        if fee_sats == 0 {
            "Expected fee: none".to_string()
        } else {
            format!("Expected fee: ~{}", Self::format_sats_as_btc(fee_sats))
        }
    }

    /// Parse a USD amount. Tolerant of leading `$`, spaces, commas, and
    /// underscores so `$1,250.50` and `1250.50` both work.
    fn parse_usd(input: &str) -> Option<f64> {
        let cleaned: String = input
            .trim()
            .chars()
            .filter(|c| !c.is_whitespace() && *c != '$' && *c != ',' && *c != '_')
            .collect();
        if cleaned.is_empty() {
            return None;
        }
        let usd: f64 = cleaned.parse().ok()?;
        if !usd.is_finite() || usd < 0.0 {
            return None;
        }
        Some(usd)
    }

    /// Accept an amount typed as either BTC (contains a `.`) or sats (integer),
    /// returning the value in sats. Tolerant of spaces, thin spaces, commas,
    /// and an optional "BTC"/"btc" suffix so users can paste the canonical
    /// `0.00 025 000 BTC` display form back in. Returns `None` on malformed
    /// input or on values above the 21M BTC supply ceiling.
    #[allow(dead_code)] // kept for future input fields that may want BTC/sats parsing
    fn parse_btc_or_sats(input: &str) -> Option<u64> {
        let cleaned: String = input
            .trim()
            .trim_end_matches(|c: char| {
                c == 'C'
                    || c == 'c'
                    || c == 'T'
                    || c == 't'
                    || c == 'B'
                    || c == 'b'
                    || c.is_whitespace()
            })
            .chars()
            .filter(|c| !c.is_whitespace() && *c != ',' && *c != '_')
            .collect();
        if cleaned.is_empty() {
            return None;
        }
        if cleaned.contains('.') {
            let btc: f64 = cleaned.parse().ok()?;
            if !btc.is_finite() || btc < 0.0 || btc > 21_000_000.0 {
                return None;
            }
            Some((btc * 100_000_000.0).round() as u64)
        } else {
            cleaned.parse::<u64>().ok()
        }
    }

    /// Format a price with comma separators and 2 decimal places (e.g., 100000.50 -> "$100,000.50")
    fn format_price(price: f64) -> String {
        if !price.is_finite() {
            return "$0.00".to_string();
        }

        let total_cents = (price * 100.0).round() as i64;
        let sign = if total_cents < 0 { "-" } else { "" };
        let absolute_cents = total_cents.unsigned_abs();
        let dollars = absolute_cents / 100;
        let cents = absolute_cents % 100;
        let formatted = dollars
            .to_string()
            .as_bytes()
            .rchunks(3)
            .rev()
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect::<Vec<_>>()
            .join(",");
        format!("{sign}${formatted}.{cents:02}")
    }

    fn format_chart_price(price: f64) -> String {
        let price_int = price.round() as i64;
        let formatted = price_int
            .to_string()
            .as_bytes()
            .rchunks(3)
            .rev()
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect::<Vec<_>>()
            .join(",");
        format!("${}", formatted)
    }

    /// Seed historical price data into the database if not already present
    /// Kick off the 2013-present seed + recent Kraken daily/intraday backfill on a
    /// background thread, so a slow/hung feed can never block startup or the UI thread.
    /// The chart refreshes when it completes (polled in `update`).
    fn start_historical_backfill(&mut self) {
        if self.historical_backfill_receiver.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.historical_backfill_receiver = Some(rx);
        let db = self.db.clone();

        std::thread::spawn(move || {
            let agent = stable_channels::price_feeds::bounded_agent();

            // Seed the full 2013-present daily history once (local insert) if missing.
            let needs_seed = match db.get_oldest_daily_price_date() {
                Ok(Some(oldest)) => !oldest.starts_with("2013"),
                _ => true,
            };
            if needs_seed {
                let data: Vec<(String, f64, f64, f64, f64, Option<f64>)> = get_seed_prices()
                    .into_iter()
                    .map(|(date, o, h, l, c, v)| (date.to_string(), o, h, l, c, v))
                    .collect();
                if let Err(e) = db.bulk_insert_daily_prices(&data) {
                    eprintln!("[Chart] Failed to seed historical prices: {}", e);
                }
            }

            // Refresh recent daily OHLC from Kraken when seeding or when data is stale.
            let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
            let daily_stale =
                db.get_latest_daily_price_date().ok().flatten().as_deref() != Some(today.as_str());
            if needs_seed || daily_stale {
                match stable_channels::price_feeds::fetch_kraken_ohlc(&agent, None) {
                    Ok(prices) => {
                        for (date, open, high, low, close, volume) in prices {
                            let _ = db.record_daily_price(
                                &date,
                                open,
                                high,
                                low,
                                close,
                                volume,
                                Some("kraken"),
                            );
                        }
                    }
                    Err(e) => eprintln!("[Chart] Failed to fetch Kraken OHLC data: {}", e),
                }
            }

            // Backfill intraday (15-min) points for the 1D chart if sparse.
            let existing = db.get_price_history(24).unwrap_or_default();
            if existing.len() < 80 {
                match stable_channels::price_feeds::fetch_kraken_intraday(&agent) {
                    Ok(prices) => {
                        let existing_ts: std::collections::HashSet<i64> =
                            existing.iter().map(|p| p.timestamp / 60 * 60).collect();
                        for (ts, price) in &prices {
                            if !existing_ts.contains(&(ts / 60 * 60)) {
                                let _ = db.record_price_at(*price, *ts, Some("kraken"));
                            }
                        }
                    }
                    Err(e) => eprintln!("[Chart] Failed to backfill intraday prices: {}", e),
                }
            }

            let _ = tx.send(true);
        });
    }

    /// Load chart data based on current period selection
    fn load_chart_data(&mut self) {
        let days = self.chart_period.days();

        // For 1D chart, use intraday price_history table
        if self.chart_period == ChartPeriod::Day1 {
            if let Ok(prices) = self.db.get_price_history(24) {
                self.intraday_prices = prices.into_iter().map(|p| (p.timestamp, p.price)).collect();
                println!(
                    "[Chart] Loaded {} intraday prices for 1D",
                    self.intraday_prices.len()
                );
            }
        } else {
            // For longer periods, use daily_prices table
            match self.db.get_daily_prices(days) {
                Ok(prices) => {
                    println!(
                        "[Chart] Loaded {} daily prices for {} (days={})",
                        prices.len(),
                        self.chart_period.label(),
                        days
                    );
                    if let (Some(first), Some(last)) = (prices.first(), prices.last()) {
                        println!("[Chart] Date range: {} to {}", first.date, last.date);
                    }
                    self.chart_prices = prices;
                }
                Err(e) => {
                    eprintln!("[Chart] Failed to load daily prices: {}", e);
                }
            }
        }
        self.chart_last_update = std::time::Instant::now();
    }

    /// Update daily prices from API (called periodically, rate-limited).
    /// Network fetch runs on a background thread to avoid blocking the UI.
    fn update_daily_prices(&mut self) {
        // Already fetching — nothing to do
        if self.daily_prices_receiver.is_some() {
            return;
        }

        // Only update once per hour to avoid rate limits
        let now = std::time::Instant::now();
        if now.duration_since(self.chart_last_update).as_secs() < 3600 {
            return;
        }

        // Prune old intraday price history (keep last 2 days) — fast local DB op
        let _ = self.db.prune_price_history(2);

        // Get the latest date we have — fast local DB op
        let latest_date = self.db.get_latest_daily_price_date().ok().flatten();
        let today = chrono::Utc::now().format("%Y-%m-%d").to_string();

        // If we already have today's data, skip
        if let Some(ref date) = latest_date {
            if date == &today {
                return;
            }
        }

        let since = latest_date
            .as_ref()
            .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
            .map(|d| d.and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp());

        let (tx, rx) = std::sync::mpsc::channel();
        self.daily_prices_receiver = Some(rx);
        let db = self.db.clone();

        std::thread::spawn(move || {
            let agent = stable_channels::price_feeds::bounded_agent();
            match stable_channels::price_feeds::fetch_kraken_ohlc(&agent, since) {
                Ok(prices) => {
                    for (date, open, high, low, close, volume) in prices {
                        let _ = db.record_daily_price(
                            &date,
                            open,
                            high,
                            low,
                            close,
                            volume,
                            Some("kraken"),
                        );
                    }
                    println!("[Chart] Updated daily prices");
                    let _ = tx.send(true);
                }
                Err(e) => {
                    eprintln!("[Chart] Failed to fetch OHLC data: {}", e);
                    let _ = tx.send(false);
                }
            }
        });
    }

    /// Check if user clicked outside the modal area. Returns true if so.
    fn check_click_outside_modal(&self, ctx: &egui::Context) -> bool {
        // Debounce: ignore the click that opened the modal
        if self.modal_opened_at.elapsed() < Duration::from_millis(300) {
            return false;
        }
        // Check if clicked outside modal (modal windows are ~340px wide, centered)
        let screen_rect = ctx.screen_rect();
        let modal_rect =
            egui::Rect::from_center_size(screen_rect.center(), egui::vec2(360.0, 550.0));
        ctx.input(|i| {
            if let Some(pos) = i.pointer.interact_pos() {
                i.pointer.any_released() && !modal_rect.contains(pos)
            } else {
                false
            }
        })
    }

    /// Show a toast notification
    fn show_toast(&mut self, message: &str, emoji: &str) {
        self.toasts.push(Toast::new(message, emoji, 6.0));
    }

    /// Render toast notifications
    fn render_toasts(&mut self, ctx: &egui::Context) {
        // Remove expired toasts
        self.toasts.retain(|t| !t.is_expired());

        if self.toasts.is_empty() {
            return;
        }

        // Request repaint for animation
        ctx.request_repaint();

        let screen_rect = ctx.screen_rect();
        let toast_width = 280.0;
        let toast_height = 60.0;
        let margin = 20.0;
        let spacing = 10.0;

        for (i, toast) in self.toasts.iter().enumerate() {
            let y_offset = margin + (i as f32 * (toast_height + spacing));
            let progress = toast.progress();

            // Fade in/out animation
            let alpha = if progress < 0.1 {
                (progress / 0.1).min(1.0)
            } else if progress > 0.8 {
                ((1.0 - progress) / 0.2).max(0.0)
            } else {
                1.0
            };

            let bg_color =
                egui::Color32::from_rgba_unmultiplied(16, 150, 105, (220.0 * alpha) as u8);
            let text_color =
                egui::Color32::from_rgba_unmultiplied(255, 255, 255, (255.0 * alpha) as u8);

            egui::Area::new(egui::Id::new(format!("toast_{}", i)))
                .fixed_pos(egui::pos2(
                    screen_rect.right() - toast_width - margin,
                    screen_rect.top() + y_offset,
                ))
                .order(egui::Order::Foreground)
                .show(ctx, |ui| {
                    egui::Frame::NONE
                        .fill(bg_color)
                        .corner_radius(theme::RADIUS_MD)
                        .inner_margin(egui::Margin::symmetric(16, 12))
                        .shadow(egui::epaint::Shadow {
                            offset: [0, 2],
                            blur: 8,
                            spread: 0,
                            color: egui::Color32::from_black_alpha(60),
                        })
                        .show(ui, |ui| {
                            ui.set_min_width(toast_width - 32.0);
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(&toast.emoji).size(24.0));
                                ui.add_space(8.0);
                                ui.vertical(|ui| {
                                    ui.label(
                                        egui::RichText::new(&toast.message)
                                            .size(14.0)
                                            .color(text_color)
                                            .strong(),
                                    );
                                });
                            });
                        });
                });
        }
    }

    fn show_price_info(&self, ui: &mut egui::Ui) {
        let (price, timestamp) = {
            let sc = self.stable_channel.lock().unwrap();
            (sc.latest_price, sc.timestamp)
        };

        let price_ok = price.is_finite() && price > 0.0;

        ui.vertical_centered(|ui| {
            if price_ok {
                ui.label(
                    egui::RichText::new(format!("BTC/USD: {}", Self::format_currency(price)))
                        .size(14.0)
                        .color(egui::Color32::DARK_GRAY),
                );

                if timestamp > 0 {
                    let secs = SystemTime::now()
                        .duration_since(
                            UNIX_EPOCH + std::time::Duration::from_secs(timestamp as u64),
                        )
                        .map(|d| d.as_secs())
                        .unwrap_or(0);

                    ui.label(
                        egui::RichText::new(Self::format_time_ago(secs))
                            .size(11.0)
                            .color(egui::Color32::GRAY),
                    );
                }
            } else {
                ui.label(
                    egui::RichText::new("BTC/USD: Loading...")
                        .italics()
                        .color(egui::Color32::GRAY)
                        .size(14.0),
                );
            }
        });
    }

    fn show_waiting_for_payment_modal(&mut self, ctx: &egui::Context) {
        egui::Window::new("Fund Your Wallet")
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(Color32::WHITE)
                    .corner_radius(theme::RADIUS_LG),
            )
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                ui.add_space(15.0);

                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new("Fund Your Wallet")
                            .size(22.0)
                            .strong()
                            .color(egui::Color32::BLACK),
                    );
                    ui.add_space(3.0);
                    ui.label(
                        egui::RichText::new("Get started for free")
                            .size(14.0)
                            .color(theme::SUCCESS),
                    );
                    ui.add_space(12.0);

                    // Tab bar
                    ui.columns(2, |cols| {
                        let lightning_selected = self.fund_tab == FundTab::Lightning;
                        let onchain_selected = self.fund_tab == FundTab::Onchain;

                        cols[0].vertical_centered(|ui| {
                            let lightning_btn = egui::Button::new(
                                egui::RichText::new("Lightning").size(14.0).color(
                                    if lightning_selected {
                                        Color32::WHITE
                                    } else {
                                        Color32::BLACK
                                    },
                                ),
                            )
                            .fill(if lightning_selected {
                                theme::PRIMARY
                            } else {
                                theme::SELECTED_BG
                            })
                            .corner_radius(theme::RADIUS_SM)
                            .min_size(egui::vec2(130.0, 34.0));

                            if ui.add(lightning_btn).clicked() {
                                self.fund_tab = FundTab::Lightning;
                            }
                        });

                        cols[1].vertical_centered(|ui| {
                            let onchain_btn =
                                egui::Button::new(egui::RichText::new("Onchain").size(14.0).color(
                                    if onchain_selected {
                                        Color32::WHITE
                                    } else {
                                        Color32::BLACK
                                    },
                                ))
                                .fill(if onchain_selected {
                                    theme::PRIMARY
                                } else {
                                    theme::SELECTED_BG
                                })
                                .corner_radius(theme::RADIUS_SM)
                                .min_size(egui::vec2(130.0, 34.0));

                            if ui.add(onchain_btn).clicked() {
                                self.fund_tab = FundTab::Onchain;
                                if self.on_chain_address.is_empty() {
                                    self.get_address();
                                }
                                if self.onchain_qr_texture.is_none()
                                    && !self.on_chain_address.is_empty()
                                {
                                    self.onchain_qr_texture = Self::generate_qr_texture(
                                        &self.on_chain_address,
                                        ctx,
                                        "onchain_qr",
                                    );
                                }
                            }
                        });
                    });

                    ui.add_space(12.0);

                    match self.fund_tab {
                        FundTab::Lightning => {
                            // If the invoice carries a fixed amount, show it as
                            // both BTC and USD; otherwise hint that the sender
                            // chooses.
                            let invoice_amount_msat: Option<u64> =
                                Bolt11Invoice::from_str(&self.invoice_result)
                                    .ok()
                                    .and_then(|inv| inv.amount_milli_satoshis());

                            let subtitle = if invoice_amount_msat.is_some() {
                                "Lightning invoice".to_string()
                            } else {
                                "Send any amount of bitcoin via Lightning".to_string()
                            };
                            ui.label(
                                egui::RichText::new(subtitle)
                                    .size(12.0)
                                    .color(egui::Color32::DARK_GRAY),
                            );
                            ui.add_space(10.0);

                            if let Some(ref qr) = self.qr_texture {
                                let img = egui::Image::from_texture(qr)
                                    .max_size(egui::vec2(200.0, 200.0));
                                ui.add(img);
                            } else {
                                ui.label("Loading QR...");
                            }

                            // Show the amount below the QR if the invoice is for
                            // a specific amount.
                            if let Some(msat) = invoice_amount_msat {
                                let sats = msat / 1000;
                                ui.add_space(8.0);
                                if self.btc_price > 0.0 {
                                    let usd = sats as f64 * self.btc_price / 100_000_000.0;
                                    ui.label(
                                        egui::RichText::new(Self::format_price(usd))
                                            .size(20.0)
                                            .strong()
                                            .color(egui::Color32::BLACK),
                                    );
                                    ui.add_space(2.0);
                                }
                                ui.label(
                                    egui::RichText::new(Self::format_sats_as_btc(sats))
                                        .size(12.0)
                                        .color(egui::Color32::DARK_GRAY),
                                );
                            }

                            ui.add_space(10.0);

                            let invoice_display = if self.invoice_result.len() > 40 {
                                format!("{}...", &self.invoice_result[..40])
                            } else {
                                self.invoice_result.clone()
                            };
                            ui.label(
                                egui::RichText::new(invoice_display)
                                    .monospace()
                                    .size(10.0)
                                    .color(egui::Color32::DARK_GRAY),
                            );

                            ui.add_space(15.0);

                            let copy_btn = egui::Button::new(
                                egui::RichText::new("Copy Invoice")
                                    .color(egui::Color32::WHITE)
                                    .size(15.0),
                            )
                            .min_size(egui::vec2(200.0, 42.0))
                            .fill(egui::Color32::BLACK)
                            .corner_radius(21.0);

                            if ui.add(copy_btn).clicked() {
                                ui.ctx().copy_text(self.invoice_result.clone());
                                self.show_toast("Copied!", "OK");
                            }
                        }
                        FundTab::Onchain => {
                            let has_channel =
                                self.node.list_channels().iter().any(|c| c.is_channel_ready);
                            let label = if has_channel {
                                "Send bitcoin here — it will be deposited automatically"
                            } else {
                                "Send bitcoin to this onchain address"
                            };
                            ui.label(
                                egui::RichText::new(label)
                                    .size(12.0)
                                    .color(egui::Color32::DARK_GRAY),
                            );
                            ui.add_space(10.0);

                            if !self.on_chain_address.is_empty() {
                                // Generate QR if not yet created
                                if self.onchain_qr_texture.is_none() {
                                    self.onchain_qr_texture = Self::generate_qr_texture(
                                        &self.on_chain_address,
                                        ctx,
                                        "onchain_qr",
                                    );
                                }

                                if let Some(ref qr) = self.onchain_qr_texture {
                                    let img = egui::Image::from_texture(qr)
                                        .max_size(egui::vec2(200.0, 200.0));
                                    ui.add(img);
                                }

                                ui.add_space(10.0);

                                let addr_display = if self.on_chain_address.len() > 40 {
                                    format!("{}...", &self.on_chain_address[..40])
                                } else {
                                    self.on_chain_address.clone()
                                };
                                ui.label(
                                    egui::RichText::new(addr_display)
                                        .monospace()
                                        .size(10.0)
                                        .color(egui::Color32::DARK_GRAY),
                                );

                                ui.add_space(15.0);

                                let copy_btn = egui::Button::new(
                                    egui::RichText::new("Copy Address")
                                        .color(egui::Color32::WHITE)
                                        .size(15.0),
                                )
                                .min_size(egui::vec2(200.0, 42.0))
                                .fill(egui::Color32::BLACK)
                                .corner_radius(21.0);

                                if ui.add(copy_btn).clicked() {
                                    ui.ctx().copy_text(self.on_chain_address.clone());
                                    self.show_toast("Copied!", "OK");
                                }
                            } else {
                                Self::paint_curve_progress_indicator(
                                    ui,
                                    egui::vec2(60.0, 34.0),
                                    CurvePattern::SixPetalSpiral,
                                    theme::IOS_BLUE,
                                    theme::IOS_ORANGE,
                                );
                            }
                        }
                    }

                    ui.add_space(8.0);
                });

                // Footer row: Done (left), Specify amount (right).
                ui.horizontal(|ui| {
                    ui.add_space(16.0);
                    if ui
                        .link(
                            egui::RichText::new("Done")
                                .size(14.0)
                                .color(Color32::DARK_GRAY),
                        )
                        .clicked()
                    {
                        self.waiting_for_payment = false;
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add_space(16.0);
                        let specify_btn = egui::Button::new(
                            egui::RichText::new("Specify amount")
                                .color(egui::Color32::BLACK)
                                .size(14.0),
                        )
                        .min_size(egui::vec2(150.0, 38.0))
                        .fill(theme::SUBTLE_BG)
                        .corner_radius(theme::RADIUS_PILL);
                        if ui.add(specify_btn).clicked() {
                            self.waiting_for_payment = false;
                            self.jit_choice_open = true;
                            self.jit_fixed_mode = true;
                            self.jit_amount_input.clear();
                        }
                    });
                });

                ui.add_space(10.0);
            });

        // Close if clicked outside
        if self.check_click_outside_modal(ctx) {
            self.waiting_for_payment = false;
        }
    }

    fn show_jit_choice_modal(&mut self, ctx: &egui::Context) {
        const JIT_MIN_SATS: u64 = 1_000;
        egui::Window::new("Receive Bitcoin")
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(Color32::WHITE)
                    .corner_radius(theme::RADIUS_LG),
            )
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                ui.add_space(18.0);

                if !self.jit_fixed_mode {
                    // Variable-amount default state: one big Receive button creates
                    // an "any amount" invoice. "Specify amount" in the bottom-right
                    // switches to fixed-amount entry.
                    ui.vertical_centered(|ui| {
                        ui.label(
                            egui::RichText::new("Receive Bitcoin")
                                .size(20.0)
                                .strong()
                                .color(egui::Color32::BLACK),
                        );
                        ui.add_space(4.0);
                        ui.label(
                            egui::RichText::new("Sender chooses the amount")
                                .size(13.0)
                                .color(egui::Color32::DARK_GRAY),
                        );
                        ui.add_space(20.0);

                        let var_btn = egui::Button::new(
                            egui::RichText::new("Receive")
                                .color(egui::Color32::WHITE)
                                .strong()
                                .size(16.0),
                        )
                        .min_size(egui::vec2(240.0, 48.0))
                        .fill(egui::Color32::BLACK)
                        .corner_radius(theme::RADIUS_PILL);
                        if ui.add(var_btn).clicked() {
                            self.status_message = "Creating your wallet...".to_string();
                            self.get_jit_invoice(ctx, None);
                            self.jit_choice_open = false;
                            self.jit_fixed_mode = false;
                        }
                    });

                    ui.add_space(16.0);

                    // Footer row: Done left, "Specify amount" right.
                    ui.horizontal(|ui| {
                        if ui
                            .link(
                                egui::RichText::new("Done")
                                    .size(13.0)
                                    .color(egui::Color32::DARK_GRAY),
                            )
                            .clicked()
                        {
                            self.jit_choice_open = false;
                            self.jit_fixed_mode = false;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let specify_btn = egui::Button::new(
                                egui::RichText::new("Specify amount")
                                    .size(13.0)
                                    .color(egui::Color32::BLACK),
                            )
                            .fill(theme::SUBTLE_BG)
                            .corner_radius(theme::RADIUS_PILL);
                            if ui.add(specify_btn).clicked() {
                                self.jit_fixed_mode = true;
                                self.jit_amount_input.clear();
                            }
                        });
                    });
                } else {
                    // Fixed-amount entry, denominated in USD.
                    let price = self.btc_price;
                    let min_usd = if price > 0.0 {
                        JIT_MIN_SATS as f64 * price / 100_000_000.0
                    } else {
                        0.0
                    };

                    ui.vertical_centered(|ui| {
                        ui.label(
                            egui::RichText::new("Receive Bitcoin")
                                .size(20.0)
                                .strong()
                                .color(egui::Color32::BLACK),
                        );
                        ui.add_space(4.0);
                        let subtitle = if price > 0.0 {
                            format!("Minimum {}", Self::format_price(min_usd))
                        } else {
                            "Loading price…".to_string()
                        };
                        ui.label(
                            egui::RichText::new(subtitle)
                                .size(12.0)
                                .color(egui::Color32::DARK_GRAY),
                        );
                        ui.add_space(16.0);

                        let amt_edit = egui::TextEdit::singleline(&mut self.jit_amount_input)
                            .hint_text("e.g. $25.00")
                            .desired_width(240.0);
                        ui.add(amt_edit);
                        ui.add_space(16.0);

                        let receive_enabled = price > 0.0;
                        let gen_btn = egui::Button::new(
                            egui::RichText::new("Receive")
                                .color(egui::Color32::WHITE)
                                .strong()
                                .size(16.0),
                        )
                        .min_size(egui::vec2(240.0, 48.0))
                        .fill(egui::Color32::BLACK)
                        .corner_radius(theme::RADIUS_PILL);
                        if ui.add_enabled(receive_enabled, gen_btn).clicked() {
                            match Self::parse_usd(&self.jit_amount_input) {
                                Some(usd) if usd > 0.0 => {
                                    let sats = (usd * 100_000_000.0 / price).round() as u64;
                                    if sats >= JIT_MIN_SATS {
                                        self.status_message = format!(
                                            "Creating invoice for {}...",
                                            Self::format_price(usd)
                                        );
                                        self.get_jit_invoice(ctx, Some(sats));
                                        self.jit_choice_open = false;
                                        self.jit_fixed_mode = false;
                                    } else {
                                        self.status_message = format!(
                                            "Amount must be at least {}",
                                            Self::format_price(min_usd)
                                        );
                                    }
                                }
                                _ => {
                                    self.status_message = "Enter a positive amount".to_string();
                                }
                            }
                        }
                    });

                    ui.add_space(16.0);

                    // Footer row: Done left, Back-to-variable right.
                    ui.horizontal(|ui| {
                        if ui
                            .link(
                                egui::RichText::new("Done")
                                    .size(13.0)
                                    .color(egui::Color32::DARK_GRAY),
                            )
                            .clicked()
                        {
                            self.jit_choice_open = false;
                            self.jit_fixed_mode = false;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .link(
                                    egui::RichText::new("Any amount")
                                        .size(13.0)
                                        .color(egui::Color32::DARK_GRAY),
                                )
                                .clicked()
                            {
                                self.jit_fixed_mode = false;
                            }
                        });
                    });
                }
                ui.add_space(18.0);
            });

        if self.check_click_outside_modal(ctx) {
            self.jit_choice_open = false;
            self.jit_fixed_mode = false;
        }
    }

    fn show_syncing_screen(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::WHITE))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(ui.available_height() / 3.0);

                    ui.label(
                        RichText::new("Syncing...")
                            .size(28.0)
                            .color(Color32::BLACK)
                            .strong(),
                    );
                    ui.add_space(15.0);
                    ui.label(
                        RichText::new("Fetching latest prices")
                            .size(16.0)
                            .color(Color32::DARK_GRAY),
                    );
                    ui.add_space(20.0);
                    ui.spinner();
                });
            });

        // Request repaint to keep checking for sync completion
        ctx.request_repaint();
    }

    fn show_onboarding_screen(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(Color32::WHITE))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(40.0);

                    // Main headline
                    ui.label(
                        egui::RichText::new("Everything you need.")
                            .size(28.0)
                            .strong()
                            .color(egui::Color32::BLACK),
                    );
                    ui.label(
                        egui::RichText::new("Bitcoin only.")
                            .size(28.0)
                            .strong()
                            .color(egui::Color32::BLACK),
                    );

                    ui.add_space(15.0);

                    // One-liner explanation
                    ui.label(
                        egui::RichText::new("Send, receive, save, and stabilize")
                            .size(16.0)
                            .color(egui::Color32::DARK_GRAY),
                    );
                    ui.label(
                        egui::RichText::new("your bitcoin in one place.")
                            .size(16.0)
                            .color(egui::Color32::DARK_GRAY),
                    );

                    ui.add_space(40.0);

                    // Simple steps
                    ui.label(
                        egui::RichText::new("1. Fund your wallet with bitcoin")
                            .size(18.0)
                            .color(egui::Color32::BLACK),
                    );
                    ui.add_space(12.0);
                    ui.label(
                        egui::RichText::new("2. Convert into a stable dollar balance")
                            .size(18.0)
                            .color(egui::Color32::BLACK),
                    );
                    ui.add_space(12.0);
                    ui.label(
                        egui::RichText::new("3. Convert out and withdraw anytime")
                            .size(18.0)
                            .color(egui::Color32::BLACK),
                    );

                    ui.add_space(40.0);

                    ui.add_space(50.0);

                    let btn = egui::Button::new(
                        egui::RichText::new("Add Bitcoin")
                            .color(egui::Color32::WHITE)
                            .strong()
                            .size(18.0),
                    )
                    .min_size(egui::vec2(200.0, 55.0))
                    .fill(egui::Color32::BLACK)
                    .corner_radius(theme::RADIUS_PILL);
                    if ui.add(btn).clicked() {
                        // Original UX: Add Bitcoin → variable-amount invoice
                        // immediately. The Fund Your Wallet modal then has a
                        // "Specify amount" button in the bottom-right for users
                        // who want a fixed-amount invoice instead.
                        self.status_message = "Creating your wallet...".to_string();
                        self.get_jit_invoice(ctx, None);
                        self.jit_choice_open = false;
                        self.jit_fixed_mode = false;
                    }

                    // Show transfer option if user has onchain funds
                    let onchain_sats = self.node.list_balances().total_onchain_balance_sats;
                    if onchain_sats > 0 {
                        ui.add_space(20.0);
                        ui.label(
                            egui::RichText::new(format!(
                                "You have {} available",
                                Self::format_sats_as_btc(onchain_sats)
                            ))
                            .size(14.0)
                            .color(egui::Color32::DARK_GRAY),
                        );
                        ui.add_space(8.0);
                        let transfer_btn = egui::Button::new(
                            egui::RichText::new("Send Bitcoin")
                                .color(egui::Color32::BLACK)
                                .size(14.0),
                        )
                        .min_size(egui::vec2(120.0, 35.0))
                        .fill(theme::SUBTLE_BG)
                        .corner_radius(theme::RADIUS_SM);

                        if ui.add(transfer_btn).clicked() {
                            self.send_input.clear();
                            self.send_error.clear();
                            self.show_transfer_modal = true;
                            self.modal_opened_at = std::time::Instant::now();
                        }
                    }

                    ui.add_space(20.0);
                    self.show_price_info(ui);
                    ui.add_space(30.0);

                    ui.label(
                        egui::RichText::new("100% self-custody bitcoin.")
                            .size(14.0)
                            .italics()
                            .color(egui::Color32::DARK_GRAY),
                    );

                    ui.add_space(5.0);

                    let resp = ui
                        .add(
                            egui::Label::new(
                                egui::RichText::new("Learn more")
                                    .underline()
                                    .color(egui::Color32::from_rgb(59, 130, 246)),
                            )
                            .sense(Sense::click()),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand);

                    if resp.clicked() {
                        ui.ctx().open_url(OpenUrl {
                            url: "https://www.stablechannels.com".to_owned(),
                            new_tab: true,
                        });
                    }

                    ui.add_space(30.0);

                    ui.horizontal(|ui| {
                        ui.label("Wallet ID: ");
                        let wallet_id = self.node.node_id().to_string();
                        ui.monospace(&wallet_id[..7.min(wallet_id.len())]);
                        if ui.small_button("Copy").clicked() {
                            ui.ctx().copy_text(wallet_id);
                        }
                    });

                    // Show "History" link if there are any payment records
                    if let Ok(payments) = self.db.get_recent_payments(1) {
                        if !payments.is_empty() {
                            ui.add_space(12.0);
                            let resp = ui
                                .add(
                                    egui::Label::new(
                                        RichText::new("View history")
                                            .underline()
                                            .size(13.0)
                                            .color(Color32::from_rgb(59, 130, 246)),
                                    )
                                    .sense(Sense::click()),
                                )
                                .on_hover_cursor(CursorIcon::PointingHand);
                            if resp.clicked() {
                                self.current_tab = Tab::History;
                                self.show_onboarding = false;
                            }
                        }
                    }
                });
            });
    }

    fn show_main_screen(&mut self, ctx: &egui::Context) {
        // Bottom navigation bar
        egui::TopBottomPanel::bottom("bottom_nav")
            .exact_height(60.0)
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::symmetric(0, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal_centered(|ui| {
                    let available_width = ui.available_width();
                    let button_width = available_width / 3.0;

                    // Home tab
                    let home_selected = self.current_tab == Tab::Home;
                    let home_color = if home_selected {
                        Color32::BLACK
                    } else {
                        Color32::GRAY
                    };
                    ui.allocate_ui_with_layout(
                        egui::vec2(button_width, 44.0),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Home").size(14.0).color(home_color),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                self.current_tab = Tab::Home;
                            }
                        },
                    );

                    // Settings tab
                    let settings_selected = self.current_tab == Tab::Settings;
                    let settings_color = if settings_selected {
                        Color32::BLACK
                    } else {
                        Color32::GRAY
                    };
                    ui.allocate_ui_with_layout(
                        egui::vec2(button_width, 44.0),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("Settings").size(14.0).color(settings_color),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                self.current_tab = Tab::Settings;
                            }
                        },
                    );

                    // History tab
                    let history_selected = self.current_tab == Tab::History;
                    let history_color = if history_selected {
                        Color32::BLACK
                    } else {
                        Color32::GRAY
                    };
                    ui.allocate_ui_with_layout(
                        egui::vec2(button_width, 44.0),
                        egui::Layout::top_down(egui::Align::Center),
                        |ui| {
                            if ui
                                .add(
                                    egui::Button::new(
                                        RichText::new("History").size(14.0).color(history_color),
                                    )
                                    .frame(false),
                                )
                                .clicked()
                            {
                                self.current_tab = Tab::History;
                            }
                        },
                    );
                });
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::WHITE)
                    .inner_margin(egui::Margin::same(20)),
            )
            .show(ctx, |ui| match self.current_tab {
                Tab::Home => self.show_home_tab(ui),
                Tab::Settings => self.show_settings_tab(ui),
                Tab::History => self.show_history_tab(ui),
            });

        // Modals are rendered in `update` so they draw on top of all screens

        // Close channel confirmation popup
        if self.confirm_close_popup {
            self.show_close_channel_popup(ctx);
        }
    }

    fn show_home_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            // Check if we have an active, ready channel (not just pending)
            let channels = self.node.list_channels();
            let active_channel = channels.iter().find(|channel| channel.is_channel_ready);
            let has_active_channel = active_channel.is_some();
            let current_channel_value_sats = active_channel
                .map(|channel| channel.channel_value_sats)
                .unwrap_or(0);

            // Get fresh balances
            let balances = self.node.list_balances();

            // Pending sweep: count PendingBroadcast and BroadcastAwaitingConfirmation
            // These funds are NOT yet in total_onchain_balance_sats
            // AwaitingThresholdConfirmations IS included in total_onchain_balance_sats
            let pending_sweep_sats: u64 = balances
                .pending_balances_from_channel_closures
                .iter()
                .map(|p| match p {
                    ldk_node::PendingSweepBalance::PendingBroadcast {
                        amount_satoshis, ..
                    } => *amount_satoshis,
                    ldk_node::PendingSweepBalance::BroadcastAwaitingConfirmation {
                        amount_satoshis,
                        ..
                    } => *amount_satoshis,
                    _ => 0, // AwaitingThresholdConfirmations: already in onchain balance
                })
                .sum();
            // pending_sweep_sats is folded into the onchain card below.

            // NOTE: lightning_balances (claimable) intentionally not displayed —
            // LDK reports stale entries long after sweep confirms and funds are spent.

            // Total onchain balance (includes confirmed + AwaitingThresholdConfirmations)
            let pending_outbound = self
                .pending_outbound_onchain_sats
                .load(std::sync::atomic::Ordering::Relaxed);
            let total_onchain_sats = balances
                .total_onchain_balance_sats
                .saturating_sub(pending_outbound);
            let spendable_onchain_sats = balances
                .spendable_onchain_balance_sats
                .saturating_sub(pending_outbound);

            // Get balance info
            let (btc_price, last_update, expected_usd, backing_sats) = {
                let sc = self.stable_channel.lock().unwrap();
                (
                    sc.latest_price,
                    sc.timestamp,
                    sc.expected_usd.0,
                    sc.backing_sats,
                )
            };

            // The green bucket is the user's fixed USD claim. Collateral's live market value can
            // temporarily drift while a stability payment is pending, but that must not make the
            // displayed peg move with BTC. The top total remains the real-time sat valuation.
            let stabilized_usd = if has_active_channel {
                expected_usd.max(0.0)
            } else {
                0.0
            };
            // Total balance calculation:
            // - Before splice-in promotion, Lightning and on-chain are independent.
            // - After promotion but before BDK removes the spent input, subtract the
            //   recorded pre-splice on-chain balance exactly once.
            // - Outside that overlap window, add Lightning and on-chain normally.
            // - No channel: pending_sweep + onchain (lightning_balances
            //   overlaps with pending_sweep/onchain after close).
            let pending_splice = self
                .pending_splice
                .lock()
                .ok()
                .and_then(|guard| guard.clone());
            let splice_overlap_sats = splice_in_overlap_sats(
                pending_splice.as_ref(),
                current_channel_value_sats,
                total_onchain_sats,
            );
            let total_sats = if has_active_channel {
                balances
                    .total_lightning_balance_sats
                    .saturating_add(total_onchain_sats)
                    .saturating_sub(splice_overlap_sats)
            } else {
                pending_sweep_sats + total_onchain_sats
            };
            let total_btc = total_sats as f64 / 100_000_000.0;
            let total_usd = total_btc * btc_price;
            let (stable_sats, native_sats, native_usd) = channel_balance_split(
                balances.total_lightning_balance_sats,
                backing_sats,
                expected_usd,
                btc_price,
            );
            let buy_available_usd = floor_usd_cents(stabilized_usd) as f64 / 100.0;
            let sell_available_usd = self.maximum_sell_cents(btc_price) as f64
                / 100.0;

            // Header row: "Total Balance" (click to toggle USD↔BTC) + refresh button
            ui.horizontal(|ui| {
                let header_resp = ui
                    .add(
                        egui::Label::new(
                            RichText::new("Total Balance")
                                .size(24.0)
                                .color(Color32::BLACK)
                                .strong(),
                        )
                        .sense(Sense::click()),
                    )
                    .on_hover_cursor(CursorIcon::PointingHand);
                if header_resp.clicked() {
                    self.bar_chart_show_btc = !self.bar_chart_show_btc;
                    self.bar_chart_anim = 1.0;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let refresh_btn =
                        egui::Button::new(RichText::new("↻").size(18.0).color(theme::MUTED))
                            .frame(false);
                    if ui
                        .add(refresh_btn)
                        .on_hover_text("Refresh balances + price")
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .clicked()
                    {
                        // Force a fresh price fetch in the background, then
                        // refresh balances from LDK + recompute USD values.
                        std::thread::spawn(|| {
                            let _ = stable_channels::price_feeds::refresh_cached_price();
                        });
                        self.update_balances();
                        self.show_toast("Refreshing…", "~");
                    }
                });
            });
            ui.add_space(4.0);

            // Large primary display + smaller secondary line. The whole area is
            // tappable to toggle USD↔BTC (same as the header click).
            //
            // While syncing: show em-dashes so users don't confuse $0 with no balance.
            // On incoming payment: flash the primary amount green for 2 seconds.
            let balance_color = if let Some(flash_at) = self.payment_flash_at {
                let t = flash_at.elapsed().as_secs_f32();
                if t < 2.0 {
                    ui.ctx().request_repaint();
                    let fade = (1.0 - t / 2.0).powi(2);
                    let g = theme::SUCCESS;
                    Color32::from_rgb(
                        ((1.0 - fade) * Color32::BLACK.r() as f32 + fade * g.r() as f32) as u8,
                        ((1.0 - fade) * Color32::BLACK.g() as f32 + fade * g.g() as f32) as u8,
                        ((1.0 - fade) * Color32::BLACK.b() as f32 + fade * g.b() as f32) as u8,
                    )
                } else {
                    self.payment_flash_at = None;
                    Color32::BLACK
                }
            } else {
                Color32::BLACK
            };

            let mut balance_toggle_clicked = false;
            if self.bar_chart_show_btc {
                let primary_str = if self.is_syncing {
                    "— BTC".to_string()
                } else {
                    format!("{} BTC", Self::format_btc_spaced(total_btc))
                };
                let secondary_str = if self.is_syncing {
                    "—".to_string()
                } else {
                    Self::format_price(total_usd)
                };
                let primary = ui.add(
                    egui::Label::new(
                        RichText::new(primary_str)
                            .size(38.0)
                            .color(balance_color)
                            .strong(),
                    )
                    .sense(Sense::click()),
                );
                let secondary = ui.add(
                    egui::Label::new(
                        RichText::new(secondary_str)
                            .size(14.0)
                            .color(Color32::DARK_GRAY),
                    )
                    .sense(Sense::click()),
                );
                if primary.clicked() || secondary.clicked() {
                    balance_toggle_clicked = true;
                }
                primary.on_hover_cursor(CursorIcon::PointingHand);
                secondary.on_hover_cursor(CursorIcon::PointingHand);
            } else {
                let primary_str = if self.is_syncing {
                    "—".to_string()
                } else {
                    Self::format_price(total_usd)
                };
                let secondary_str = if self.is_syncing {
                    "— BTC".to_string()
                } else {
                    format!("{} BTC", Self::format_btc_spaced(total_btc))
                };
                let primary = ui.add(
                    egui::Label::new(
                        RichText::new(primary_str)
                            .size(42.0)
                            .color(balance_color)
                            .strong(),
                    )
                    .sense(Sense::click()),
                );
                let secondary = ui.add(
                    egui::Label::new(
                        RichText::new(secondary_str)
                            .size(14.0)
                            .color(Color32::DARK_GRAY),
                    )
                    .sense(Sense::click()),
                );
                if primary.clicked() || secondary.clicked() {
                    balance_toggle_clicked = true;
                }
                primary.on_hover_cursor(CursorIcon::PointingHand);
                secondary.on_hover_cursor(CursorIcon::PointingHand);
            }

            if balance_toggle_clicked {
                self.bar_chart_show_btc = !self.bar_chart_show_btc;
                self.bar_chart_anim = 1.0;
            }

            ui.add_space(12.0);

            // Bar chart: | Stable $XX | BTC $XX |  (iOS systemGreen / systemOrange)
            let synth_color = Color32::from_rgb(52, 199, 89);
            let btc_color = Color32::from_rgb(255, 149, 0);

            if has_active_channel && total_usd > 0.01 {
                let bar_total_usd = stabilized_usd + native_usd;
                let synth_ratio = if bar_total_usd > 0.0 {
                    (stabilized_usd / bar_total_usd).clamp(0.0, 1.0) as f32
                } else {
                    0.0
                };

                // Draggable balance slider — drag thumb left to BUY BTC, drag
                // right to SELL. Releases past the min-trade threshold prefill
                // the trade amount and open the appropriate modal.
                let bar_height = 20.0_f32;
                let thumb_radius = 14.0_f32;
                // Inset the bar by `thumb_radius` so the thumb at the extremes
                // doesn't overflow the row.
                let row_width = ui.available_width() - 16.0;
                let bar_width = (row_width - thumb_radius * 2.0).max(0.0);
                let row_height = bar_height.max(thumb_radius * 2.0);
                let (row_rect, response) = ui.allocate_exact_size(
                    egui::vec2(row_width, row_height),
                    Sense::click_and_drag(),
                );
                let rect = egui::Rect::from_min_size(
                    egui::pos2(
                        row_rect.min.x + thumb_radius,
                        row_rect.center().y - bar_height / 2.0,
                    ),
                    egui::vec2(bar_width, bar_height),
                );

                let base_x_local = rect.width() * synth_ratio;
                let base_x = rect.min.x + base_x_local;
                let min_trade_usd = 1.0_f64;
                let max_buy_drag_offset = if bar_total_usd > 0.0 {
                    ((buy_available_usd / bar_total_usd) as f32 * rect.width()).min(base_x_local)
                } else {
                    0.0
                };
                let max_sell_drag_offset = if bar_total_usd > 0.0 {
                    ((sell_available_usd / bar_total_usd) as f32 * rect.width())
                        .min(rect.width() - base_x_local)
                } else {
                    0.0
                };

                // Begin drag if pointer started near the thumb.
                if response.drag_started() {
                    if let Some(p) = response.interact_pointer_pos() {
                        if (p.x - base_x).abs() < thumb_radius * 1.8 {
                            self.bar_slider_dragging = true;
                            self.bar_slider_at_sell_limit = false;
                            self.bar_slider_drag_offset = 0.0;
                            self.bar_slider_release_at = None;
                        }
                    }
                }

                if response.dragged() && self.bar_slider_dragging {
                    let proposed_offset = self.bar_slider_drag_offset + response.drag_delta().x;
                    self.bar_slider_at_sell_limit = proposed_offset > max_sell_drag_offset;
                    self.bar_slider_drag_offset =
                        proposed_offset.clamp(-max_buy_drag_offset, max_sell_drag_offset);
                }

                if response.drag_stopped() && self.bar_slider_dragging {
                    let fraction = if rect.width() > 0.0 {
                        (self.bar_slider_drag_offset / rect.width()) as f64
                    } else {
                        0.0
                    };
                    let trade_usd = fraction.abs() * bar_total_usd;
                    if trade_usd >= min_trade_usd {
                        if self.bar_slider_drag_offset > 0.0 {
                            // Drag right → SELL native BTC, grow USD position.
                            let clamped = trade_usd.min(sell_available_usd).max(0.0);
                            if clamped >= min_trade_usd {
                                self.trade_amount_input = format!("{:.2}", clamped);
                                self.trade_error.clear();
                                self.show_sell_modal = true;
                                self.modal_opened_at = std::time::Instant::now();
                            }
                        } else {
                            // Drag left → BUY BTC, shrink USD position.
                            let clamped = trade_usd.min(buy_available_usd).max(0.0);
                            if clamped >= min_trade_usd {
                                self.trade_amount_input = format!("{:.2}", clamped);
                                self.trade_error.clear();
                                self.show_buy_modal = true;
                                self.modal_opened_at = std::time::Instant::now();
                            }
                        }
                    }
                    self.bar_slider_dragging = false;
                    self.bar_slider_release_at = Some(std::time::Instant::now());
                }

                // Snap-back animation after release (matches iOS 600ms hold + 400ms ease).
                if let Some(t) = self.bar_slider_release_at {
                    let elapsed = t.elapsed().as_secs_f32();
                    if elapsed > 0.6 {
                        let decay = (1.0 - (elapsed - 0.6) / 0.4).max(0.0);
                        self.bar_slider_drag_offset *= decay;
                        if decay <= 0.0 {
                            self.bar_slider_drag_offset = 0.0;
                            self.bar_slider_release_at = None;
                        } else {
                            ui.ctx().request_repaint();
                        }
                    } else {
                        ui.ctx().request_repaint();
                    }
                }

                // Hover cursor (grab / grabbing) when near thumb.
                if response.hovered() {
                    let pointer_x = ui.ctx().input(|i| i.pointer.hover_pos().map(|p| p.x));
                    if let Some(px) = pointer_x {
                        if (px - base_x).abs() < thumb_radius * 1.8 {
                            response
                                .clone()
                                .on_hover_cursor(if self.bar_slider_dragging {
                                    CursorIcon::Grabbing
                                } else {
                                    CursorIcon::Grab
                                });
                        }
                    }
                }

                // Visible split moves with the drag.
                let thumb_x_local =
                    (base_x_local + self.bar_slider_drag_offset).clamp(0.0, rect.width());
                let thumb_x = rect.min.x + thumb_x_local;
                let synth_w = thumb_x_local;
                let btc_w = rect.width() - synth_w;

                let painter = ui.painter();
                if synth_w > 0.5 {
                    let synth_rect =
                        egui::Rect::from_min_size(rect.min, egui::vec2(synth_w, bar_height));
                    let rounding = if btc_w < 0.5 {
                        egui::CornerRadius::same(6)
                    } else {
                        egui::CornerRadius {
                            nw: 6,
                            sw: 6,
                            ne: 0,
                            se: 0,
                        }
                    };
                    painter.rect_filled(synth_rect, rounding, synth_color);
                }
                if btc_w > 0.5 {
                    let btc_rect = egui::Rect::from_min_size(
                        egui::pos2(rect.min.x + synth_w, rect.min.y),
                        egui::vec2(btc_w, bar_height),
                    );
                    let rounding = if synth_w < 0.5 {
                        egui::CornerRadius::same(6)
                    } else {
                        egui::CornerRadius {
                            nw: 0,
                            sw: 0,
                            ne: 6,
                            se: 6,
                        }
                    };
                    painter.rect_filled(btc_rect, rounding, btc_color);
                }

                // Draggable thumb — subtle and integrated. White disc with a
                // hairline border, very soft shadow. Subtle scale-up while
                // dragging; no grip dots (the bar context makes draggability
                // obvious enough without them).
                let pulse = if self.bar_slider_dragging { 1.12 } else { 1.0 };
                if self.bar_slider_dragging {
                    ui.ctx().request_repaint();
                }
                let thumb_center = egui::pos2(thumb_x, rect.center().y);
                let r = thumb_radius * pulse;
                painter.circle_filled(
                    thumb_center + egui::vec2(0.0, 1.0),
                    r,
                    Color32::from_black_alpha(18),
                );
                painter.circle(
                    thumb_center,
                    r,
                    Color32::WHITE,
                    egui::Stroke::new(0.75, theme::BORDER),
                );

                // Tooltip while dragging: "X% USD  Y% BTC"
                if self.bar_slider_dragging {
                    let vis_frac = (thumb_x_local / rect.width()).clamp(0.0, 1.0);
                    let usd_pct = (vis_frac * 100.0).round() as i32;
                    let btc_pct = 100 - usd_pct;
                    let label = if self.bar_slider_at_sell_limit {
                        Self::stabilization_limit_message(floor_usd_cents(sell_available_usd))
                    } else {
                        format!("{}% USD  {}% BTC", usd_pct, btc_pct)
                    };
                    let tooltip_font = egui::FontId::new(12.0, egui::FontFamily::Proportional);
                    let galley =
                        painter.layout_no_wrap(label.clone(), tooltip_font.clone(), Color32::BLACK);
                    let pad = egui::vec2(8.0, 4.0);
                    let bubble_size = galley.size() + pad * 2.0;
                    let bubble_center = egui::pos2(
                        if bubble_size.x >= rect.width() {
                            rect.center().x
                        } else {
                            thumb_x.clamp(
                                rect.min.x + bubble_size.x / 2.0,
                                rect.max.x - bubble_size.x / 2.0,
                            )
                        },
                        rect.min.y - bubble_size.y / 2.0 - 6.0,
                    );
                    let bubble_rect = egui::Rect::from_center_size(bubble_center, bubble_size);
                    painter.rect_filled(
                        bubble_rect,
                        egui::CornerRadius::same(10),
                        theme::SUBTLE_BG,
                    );
                    painter.rect_stroke(
                        bubble_rect,
                        egui::CornerRadius::same(10),
                        egui::Stroke::new(1.0, theme::BORDER),
                        egui::StrokeKind::Outside,
                    );
                    painter.galley(
                        bubble_rect.center() - galley.size() / 2.0,
                        galley,
                        Color32::BLACK,
                    );
                }

                // Label row below the bar — USD chip + amount (left) and BTC chip
                // + amount (right). Mirrors iOS HomeView balanceBarSection layout.
                ui.add_space(2.0);
                let label_row = ui.scope(|ui| {
                    ui.columns(2, |columns| {
                        columns[0].vertical(|ui| {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("USD").size(13.0).color(synth_color).strong(),
                                );
                            });
                            let stable_text = if self.bar_chart_show_btc {
                                let synth_btc = stable_sats as f64 / 100_000_000.0;
                                format!("{} BTC", Self::format_btc_spaced(synth_btc))
                            } else {
                                Self::format_price(stabilized_usd)
                            };
                            ui.label(
                                RichText::new(stable_text)
                                    .size(16.0)
                                    .color(theme::ON_SURFACE)
                                    .strong(),
                            );
                        });
                        columns[1].with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                            ui.horizontal(|ui| {
                                ui.label(RichText::new("BTC").size(13.0).color(btc_color).strong());
                            });
                            let native_text = if self.bar_chart_show_btc {
                                let native_btc = native_sats as f64 / 100_000_000.0;
                                format!("{} BTC", Self::format_btc_spaced(native_btc))
                            } else {
                                Self::format_price(floor_usd_cents(native_usd) as f64 / 100.0)
                            };
                            ui.label(
                                RichText::new(native_text)
                                    .size(16.0)
                                    .color(theme::ON_SURFACE)
                                    .strong(),
                            );
                        });
                    });
                });
                // Tap the label row to toggle USD ↔ BTC display (iOS parity).
                if label_row.response.interact(Sense::click()).clicked() {
                    self.bar_chart_show_btc = !self.bar_chart_show_btc;
                    self.bar_chart_anim = 1.0;
                }
            }

            // On-chain section — single light-grey card covering all states:
            // confirmed funds, unconfirmed deposits, and pending channel-close
            // sweeps. Folds in what used to be a separate "Bitcoin (pending)"
            // section. Matches iOS savingsSection 4-state layout.
            let splicing = self
                .auto_splice_in_progress
                .load(std::sync::atomic::Ordering::Relaxed);
            let accounted_onchain_sats = total_onchain_sats.saturating_sub(splice_overlap_sats);
            let has_any_onchain_activity =
                accounted_onchain_sats > 0 || pending_sweep_sats > 0 || splicing;
            if has_any_onchain_activity {
                let has_ready_channel =
                    self.node.list_channels().iter().any(|c| c.is_channel_ready);
                let total_visible_sats = accounted_onchain_sats + pending_sweep_sats;
                let total_visible_btc = total_visible_sats as f64 / 100_000_000.0;

                ui.add_space(8.0);

                egui::Frame::default()
                    .fill(Color32::from_rgb(245, 247, 250))
                    .stroke(egui::Stroke::new(0.5, theme::BORDER))
                    .shadow(egui::epaint::Shadow {
                        offset: [0, 1],
                        blur: 3,
                        spread: 0,
                        color: Color32::from_black_alpha(10),
                    })
                    .inner_margin(egui::Margin::same(10))
                    .corner_radius(theme::RADIUS_MD)
                    .show(ui, |ui| {
                        // Header row: "Onchain Account" + amount (toggleable USD↔BTC).
                        // Amount is total = confirmed + unconfirmed + pending sweep.
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Onchain Account")
                                    .size(11.0)
                                    .color(theme::MUTED)
                                    .strong(),
                            );
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let amount_text = if self.bar_chart_show_btc {
                                        format!(
                                            "{} BTC",
                                            Self::format_btc_spaced(total_visible_btc)
                                        )
                                    } else {
                                        Self::format_price(total_visible_btc * btc_price)
                                    };
                                    ui.label(
                                        RichText::new(amount_text).size(11.0).color(theme::MUTED),
                                    );
                                },
                            );
                        });

                        ui.add_space(6.0);

                        // Pull `latest_spending_txid` from ldk-node when a channel
                        // closure is currently in flight. Per ldk-node, this is the
                        // most recent transaction it knows about that spends the
                        // output being swept from a close — which means:
                        //   - cooperative close → typically the close commit tx itself
                        //     (coop-close output pays the user directly, no separate
                        //     sweep needed),
                        //   - force / unilateral close → the close commit first, then
                        //     a later sweep tx (after CSV, HTLC claims, etc.) once
                        //     ldk-node has built and broadcast the claim package.
                        // Either way it's the correct onchain target for "what is
                        // this closing channel doing right now."
                        //
                        // The previous behaviour fell straight through to the DB and
                        // picked the most recent splice_in/onchain payment, which is
                        // almost always the channel-FUNDING tx — confusing for users
                        // clicking through after a close.
                        let close_related_txid: Option<String> = self
                            .node
                            .list_balances()
                            .pending_balances_from_channel_closures
                            .iter()
                            .find_map(|p| match p {
                                ldk_node::PendingSweepBalance::BroadcastAwaitingConfirmation {
                                    latest_spending_txid,
                                    ..
                                }
                                | ldk_node::PendingSweepBalance::AwaitingThresholdConfirmations {
                                    latest_spending_txid,
                                    ..
                                } => Some(latest_spending_txid.to_string()),
                                // PendingBroadcast: ldk-node hasn't built / broadcast
                                // a spending tx yet, so there's no txid to point at.
                                ldk_node::PendingSweepBalance::PendingBroadcast { .. } => None,
                            });

                        // Live ldk-node lookup for the most recent inbound onchain tx.
                        // The deposit-detection thread (L763) tries to capture the txid
                        // at the moment the onchain balance jumps, but ldk-node's
                        // payment list can lag the balance update by a tick. When that
                        // race loses, the DB row gets written with txid = NULL and the
                        // DB-heuristic fallback below skips it and walks straight to the
                        // channel-funding tx — wrong, and a real bug visible in the
                        // "Deposit confirming…" state. Asking ldk-node live at click
                        // time avoids the race entirely: by the time the user taps
                        // "View on explorer," the payment list is caught up.
                        let explorer_node = Arc::clone(&self.node);

                        // Helper: a "View on explorer ↗" link. Priority order:
                        //   1. close-related sweep / commit tx (channel closing)
                        //   2. DB splice_in tx (swap-pending; SplicePending handler
                        //      writes the splice txid here)
                        //   3. live ldk-node inbound onchain tx (deposit confirming;
                        //      bypasses the DB-NULL race described above)
                        //   4. any DB onchain row with a txid (last-resort fallback;
                        //      covers ldk-node-forgot-but-DB-remembers edge case)
                        let open_explorer = |db: &Database, ctx: &egui::Context| {
                            // 1.
                            if let Some(txid) = close_related_txid.as_deref() {
                                ctx.open_url(egui::OpenUrl::new_tab(format!(
                                    "https://mempool.space/tx/{}",
                                    txid
                                )));
                                return true;
                            }
                            // 2.
                            if let Ok(payments) = db.get_recent_payments(10) {
                                if let Some(p) = payments
                                    .iter()
                                    .find(|p| p.payment_type == "splice_in" && p.txid.is_some())
                                {
                                    if let Some(txid) = p.txid.as_ref() {
                                        ctx.open_url(egui::OpenUrl::new_tab(format!(
                                            "https://mempool.space/tx/{}",
                                            txid
                                        )));
                                        return true;
                                    }
                                }
                            }
                            // 3.
                            // Paging reads storage in Node 0.8; do it on click, not every frame.
                            let live_inbound_onchain_txid =
                                crate::payment_history::list_all_payments(&explorer_node).ok()
                                    .and_then(|payments| crate::payment_history::latest_inbound_onchain_txid(&payments));
                            if let Some(txid) = live_inbound_onchain_txid.as_deref() {
                                ctx.open_url(egui::OpenUrl::new_tab(format!(
                                    "https://mempool.space/tx/{}",
                                    txid
                                )));
                                return true;
                            }
                            // 4.
                            if let Ok(payments) = db.get_recent_payments(10) {
                                let pick = payments
                                    .iter()
                                    .find(|p| p.payment_type == "onchain" && p.txid.is_some())
                                    .cloned();
                                if let Some(p) = pick {
                                    if let Some(txid) = p.txid.as_ref() {
                                        ctx.open_url(egui::OpenUrl::new_tab(format!(
                                            "https://mempool.space/tx/{}",
                                            txid
                                        )));
                                        return true;
                                    }
                                }
                            }
                            false
                        };

                        if splicing {
                            // State 1: user-initiated splice-in in flight.
                            ui.horizontal(|ui| {
                                let (icon_rect, _) =
                                    ui.allocate_exact_size(egui::vec2(13.0, 13.0), Sense::hover());
                                Self::paint_hourglass(
                                    ui.painter(),
                                    icon_rect.center(),
                                    11.0,
                                    theme::WARNING,
                                );
                                ui.label(
                                    RichText::new("Move pending...")
                                        .size(11.0)
                                        .color(theme::MUTED),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let (arrow_rect, _) = ui.allocate_exact_size(
                                            egui::vec2(13.0, 13.0),
                                            Sense::hover(),
                                        );
                                        Self::paint_explorer_arrow(
                                            ui.painter(),
                                            arrow_rect.center(),
                                            12.0,
                                            theme::IOS_BLUE,
                                        );
                                        if ui
                                            .add(
                                                egui::Label::new(
                                                    RichText::new("View on explorer")
                                                        .size(11.0)
                                                        .color(theme::IOS_BLUE),
                                                )
                                                .sense(Sense::click()),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            let _ = open_explorer(&self.db, ui.ctx());
                                        }
                                    },
                                );
                            });
                        } else if has_ready_channel && spendable_onchain_sats > 0 {
                            // State 2: confirmed funds + channel ready — offer Move.
                            ui.horizontal(|ui| {
                                ui.vertical(|ui| {
                                    ui.label(
                                        RichText::new("Move to Lightning Account")
                                            .size(11.0)
                                            .color(theme::MUTED),
                                    );
                                });
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        // iOS-style: light blue capsule + blue text
                                        let swap_btn = egui::Button::new(
                                            RichText::new("Move")
                                                .size(11.0)
                                                .color(theme::IOS_BLUE)
                                                .strong(),
                                        )
                                        .fill(Color32::from_rgb(229, 242, 255))
                                        .stroke(egui::Stroke::NONE)
                                        .corner_radius(theme::RADIUS_PILL)
                                        .min_size(egui::vec2(64.0, 26.0));
                                        if ui.add(swap_btn).clicked() {
                                            self.splice_to_channel();
                                        }
                                    },
                                );
                            });
                        } else if spendable_onchain_sats == 0 {
                            // State 3: nothing spendable yet — deposit or channel-close
                            // sweep awaiting confirmation. Show "Deposit confirming…"
                            // with explorer link, plus the "Receive over Lightning…"
                            // hint when there's no channel yet.
                            ui.horizontal(|ui| {
                                let (icon_rect, _) =
                                    ui.allocate_exact_size(egui::vec2(13.0, 13.0), Sense::hover());
                                Self::paint_hourglass(
                                    ui.painter(),
                                    icon_rect.center(),
                                    11.0,
                                    theme::WARNING,
                                );
                                ui.label(
                                    RichText::new("Deposit confirming...")
                                        .size(11.0)
                                        .color(theme::MUTED),
                                );
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let (arrow_rect, _) = ui.allocate_exact_size(
                                            egui::vec2(13.0, 13.0),
                                            Sense::hover(),
                                        );
                                        Self::paint_explorer_arrow(
                                            ui.painter(),
                                            arrow_rect.center(),
                                            12.0,
                                            theme::IOS_BLUE,
                                        );
                                        if ui
                                            .add(
                                                egui::Label::new(
                                                    RichText::new("View on explorer")
                                                        .size(11.0)
                                                        .color(theme::IOS_BLUE),
                                                )
                                                .sense(Sense::click()),
                                            )
                                            .on_hover_cursor(CursorIcon::PointingHand)
                                            .clicked()
                                        {
                                            let _ = open_explorer(&self.db, ui.ctx());
                                        }
                                    },
                                );
                            });
                            if !has_ready_channel {
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new(
                                        "Get your first payment over Lightning to activate your account",
                                    )
                                    .size(11.0)
                                    .color(theme::MUTED),
                                );
                            }
                        } else {
                            // State 4: confirmed funds but no channel — need a
                            // Lightning receive to open one.
                            ui.label(
                                RichText::new("Get your first payment over Lightning to activate your account")
                                    .size(11.0)
                                    .color(theme::MUTED),
                            );
                        }
                    });
            }

            ui.add_space(12.0);

            // BTC Price
            ui.label(
                RichText::new(format!("BTC Price: {}", Self::format_price(btc_price)))
                    .size(13.0)
                    .color(Color32::DARK_GRAY),
            );

            // Last updated
            if last_update > 0 {
                let secs = std::time::SystemTime::now()
                    .duration_since(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(last_update as u64),
                    )
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                ui.label(
                    RichText::new(format!("Updated {}", Self::format_time_ago(secs)))
                        .size(11.0)
                        .color(Color32::GRAY),
                );
            }

            // Check if we have an active channel (needed for layout decisions)
            let has_channel = !self.node.list_channels().is_empty();
            let balances_for_check = self.node.list_balances();
            // Only consider truly pending funds (not AwaitingThresholdConfirmations which are already confirmed)
            let has_pending_funds = balances_for_check
                .pending_balances_from_channel_closures
                .iter()
                .any(|p| {
                    matches!(
                        p,
                        ldk_node::PendingSweepBalance::PendingBroadcast { .. }
                            | ldk_node::PendingSweepBalance::BroadcastAwaitingConfirmation { .. }
                    )
                })
                || balances_for_check.lightning_balances.iter().any(|b| {
                    !matches!(
                        b,
                        ldk_node::LightningBalance::ClaimableOnChannelClose { .. }
                    )
                });

            // If no channel but has any funds (pending, awaiting confirmations, or onchain), show compact layout
            let has_onchain_balance = balances_for_check.total_onchain_balance_sats > 0;
            let has_any_pending = !balances_for_check
                .pending_balances_from_channel_closures
                .is_empty()
                || !balances_for_check.lightning_balances.is_empty();
            if !has_channel && (has_pending_funds || has_onchain_balance || has_any_pending) {
                ui.add_space(15.0);

                if has_pending_funds || has_any_pending {
                    ui.label(
                        RichText::new("Please wait while your funds are confirmed onchain.")
                            .size(14.0)
                            .color(theme::WARNING),
                    );
                    ui.add_space(10.0);
                }

                // Compact pending funds summary
                // Only count truly pending sweeps (not yet broadcast, or awaiting first confirmation)
                // AwaitingThresholdConfirmations means the sweep tx IS confirmed - those funds
                // should already be in the onchain balance (or were already spent)
                let total_pending: u64 = balances_for_check
                    .pending_balances_from_channel_closures
                    .iter()
                    .map(|p| match p {
                        ldk_node::PendingSweepBalance::PendingBroadcast {
                            amount_satoshis, ..
                        } => *amount_satoshis,
                        ldk_node::PendingSweepBalance::BroadcastAwaitingConfirmation {
                            amount_satoshis,
                            ..
                        } => *amount_satoshis,
                        ldk_node::PendingSweepBalance::AwaitingThresholdConfirmations {
                            ..
                        } => 0, // Already confirmed, skip
                    })
                    .sum();

                let mut total_claimable: u64 = 0;
                let mut claimable_height: Option<u32> = None;
                for b in &balances_for_check.lightning_balances {
                    match b {
                        ldk_node::LightningBalance::ClaimableAwaitingConfirmations {
                            amount_satoshis,
                            confirmation_height,
                            ..
                        } => {
                            total_claimable += amount_satoshis;
                            let h = *confirmation_height;
                            claimable_height =
                                Some(claimable_height.map_or(h, |prev: u32| prev.min(h)));
                        }
                        ldk_node::LightningBalance::ContentiousClaimable {
                            amount_satoshis,
                            timeout_height,
                            ..
                        } => {
                            total_claimable += amount_satoshis;
                            let h = *timeout_height;
                            claimable_height =
                                Some(claimable_height.map_or(h, |prev: u32| prev.min(h)));
                        }
                        ldk_node::LightningBalance::MaybeTimeoutClaimableHTLC {
                            amount_satoshis,
                            claimable_height: ch,
                            ..
                        } => {
                            total_claimable += amount_satoshis;
                            let h = *ch;
                            claimable_height =
                                Some(claimable_height.map_or(h, |prev: u32| prev.min(h)));
                        }
                        ldk_node::LightningBalance::MaybePreimageClaimableHTLC {
                            amount_satoshis,
                            ..
                        } => {
                            total_claimable += amount_satoshis;
                        }
                        ldk_node::LightningBalance::CounterpartyRevokedOutputClaimable {
                            amount_satoshis,
                            ..
                        } => {
                            total_claimable += amount_satoshis;
                        }
                        _ => {}
                    }
                }

                // Also check pending sweep confirmation heights
                let mut sweep_height: Option<u32> = None;
                for p in &balances_for_check.pending_balances_from_channel_closures {
                    if let ldk_node::PendingSweepBalance::AwaitingThresholdConfirmations {
                        confirmation_height,
                        ..
                    } = p
                    {
                        let h = *confirmation_height;
                        sweep_height = Some(sweep_height.map_or(h, |prev: u32| prev.min(h)));
                    }
                }

                // Earliest block at which any funds become available
                let earliest_height = match (claimable_height, sweep_height) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (Some(a), None) => Some(a),
                    (None, Some(b)) => Some(b),
                    (None, None) => None,
                };

                if total_pending > 0 {
                    ui.group(|ui| {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("⏳").size(14.0));
                            ui.label(
                                RichText::new("Funds recovering from channel closure")
                                    .size(13.0)
                                    .color(theme::WARNING),
                            );
                        });
                        ui.add_space(4.0);
                        if total_pending > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "{} pending sweep",
                                    Self::format_sats_as_btc(total_pending)
                                ))
                                .size(12.0)
                                .color(Color32::DARK_GRAY),
                            );
                        }
                        if total_claimable > 0 {
                            ui.label(
                                RichText::new(format!(
                                    "{} awaiting confirmation",
                                    Self::format_sats_as_btc(total_claimable)
                                ))
                                .size(12.0)
                                .color(Color32::DARK_GRAY),
                            );
                        }
                        if let Some(height) = earliest_height {
                            ui.label(
                                RichText::new(format!("Recoverable at block {}", height))
                                    .size(12.0)
                                    .color(Color32::from_rgb(59, 130, 246)),
                            );
                        }
                    });
                }

                ui.add_space(20.0);

                // Big "Fund Your Wallet" button
                ui.vertical_centered(|ui| {
                    let fund_btn = egui::Button::new(
                        RichText::new("Fund Your Wallet")
                            .size(18.0)
                            .color(Color32::WHITE)
                            .strong(),
                    )
                    .fill(theme::SUCCESS)
                    .corner_radius(theme::RADIUS_PILL)
                    .min_size(egui::vec2(280.0, 55.0));
                    if ui.add(fund_btn).clicked() {
                        println!("[DEBUG] Fund Your Wallet button clicked");
                        self.trigger_fund_wallet = true;
                    }

                    // Show "Send Bitcoin" if there's onchain balance
                    let onchain_sats = balances_for_check.total_onchain_balance_sats;
                    if onchain_sats > 0 {
                        ui.add_space(15.0);
                        let send_btn = egui::Button::new(
                            RichText::new("Send Bitcoin")
                                .size(14.0)
                                .color(Color32::BLACK),
                        )
                        .fill(theme::SUBTLE_BG)
                        .corner_radius(theme::RADIUS_SM)
                        .min_size(egui::vec2(140.0, 40.0));
                        if ui.add(send_btn).clicked() {
                            self.send_input.clear();
                            self.send_error.clear();
                            self.show_transfer_modal = true;
                            self.modal_opened_at = std::time::Instant::now();
                        }
                    }
                });

                ui.add_space(20.0);

                // Smaller chart when no channel
                let chart_height = 100.0;
                let chart_width = ui.available_width();
                let (rect, _response) =
                    ui.allocate_exact_size(egui::vec2(chart_width, chart_height), Sense::hover());

                let painter = ui.painter();

                if self.chart_period == ChartPeriod::Day1 {
                    // Time-based 1D mini chart
                    let now_ts = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_secs() as i64;
                    let t_start = now_ts - 24 * 3600;
                    let pts: Vec<(f64, f64)> = self
                        .intraday_prices
                        .iter()
                        .filter(|(ts, _)| *ts >= t_start)
                        .map(|(ts, p)| (*ts as f64, *p))
                        .collect();
                    if pts.len() >= 2 {
                        let min_p = pts.iter().map(|(_, p)| *p).fold(f64::INFINITY, f64::min);
                        let max_p = pts
                            .iter()
                            .map(|(_, p)| *p)
                            .fold(f64::NEG_INFINITY, f64::max);
                        let range = max_p - min_p;
                        let is_up = pts.last().unwrap().1 >= pts.first().unwrap().1;
                        let color = if is_up {
                            Color32::from_rgb(34, 197, 94)
                        } else {
                            Color32::from_rgb(239, 68, 68)
                        };
                        let points: Vec<egui::Pos2> = pts
                            .iter()
                            .map(|(ts, p)| {
                                let x_frac = ((*ts - t_start as f64) / (24.0 * 3600.0))
                                    .clamp(0.0, 1.0)
                                    as f32;
                                let y_frac = if range > 0.0 {
                                    ((*p - min_p) / range) as f32
                                } else {
                                    0.5
                                };
                                egui::Pos2::new(
                                    rect.left() + x_frac * rect.width(),
                                    rect.bottom() - y_frac * (chart_height - 20.0) - 10.0,
                                )
                            })
                            .collect();
                        for i in 0..points.len().saturating_sub(1) {
                            painter.line_segment(
                                [points[i], points[i + 1]],
                                egui::Stroke::new(2.0, color),
                            );
                        }
                    } else {
                        let time = ui.input(|i| i.time);
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
                        let loader_rect = egui::Rect::from_center_size(
                            rect.center() - egui::vec2(0.0, 10.0),
                            egui::vec2(44.0, 44.0),
                        );
                        Self::paint_curve_on_painter(
                            painter,
                            loader_rect,
                            CurvePattern::SpiralSearch,
                            theme::IOS_BLUE,
                            theme::IOS_ORANGE,
                            time,
                        );
                        painter.text(
                            rect.center() + egui::vec2(0.0, 22.0),
                            egui::Align2::CENTER_CENTER,
                            "Collecting price data...",
                            egui::FontId::proportional(11.0),
                            Color32::GRAY,
                        );
                    }
                } else {
                    let prices: Vec<f64> = self.chart_prices.iter().map(|p| p.close).collect();
                    if prices.len() >= 2 {
                        let min_price = prices.iter().cloned().fold(f64::INFINITY, f64::min);
                        let max_price = prices.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                        let price_range = max_price - min_price;
                        let is_up = prices.last().unwrap_or(&0.0) >= prices.first().unwrap_or(&0.0);
                        let chart_color = if is_up {
                            Color32::from_rgb(34, 197, 94)
                        } else {
                            Color32::from_rgb(239, 68, 68)
                        };
                        let points: Vec<egui::Pos2> = prices
                            .iter()
                            .enumerate()
                            .map(|(i, price)| {
                                let x = rect.left()
                                    + (i as f32 / (prices.len() - 1).max(1) as f32) * rect.width();
                                let normalized = if price_range > 0.0 {
                                    (price - min_price) / price_range
                                } else {
                                    0.5
                                };
                                let y = rect.bottom()
                                    - (normalized as f32 * (chart_height - 20.0))
                                    - 10.0;
                                egui::Pos2::new(x, y)
                            })
                            .collect();
                        for i in 0..points.len().saturating_sub(1) {
                            painter.line_segment(
                                [points[i], points[i + 1]],
                                egui::Stroke::new(2.0, chart_color),
                            );
                        }
                    } else {
                        let time = ui.input(|i| i.time);
                        ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
                        let loader_rect = egui::Rect::from_center_size(
                            rect.center() - egui::vec2(0.0, 10.0),
                            egui::vec2(44.0, 44.0),
                        );
                        Self::paint_curve_on_painter(
                            painter,
                            loader_rect,
                            CurvePattern::SpiralSearch,
                            theme::IOS_BLUE,
                            theme::IOS_ORANGE,
                            time,
                        );
                        painter.text(
                            rect.center() + egui::vec2(0.0, 22.0),
                            egui::Align2::CENTER_CENTER,
                            "Collecting price data...",
                            egui::FontId::proportional(11.0),
                            Color32::GRAY,
                        );
                    }
                }

                return; // Skip the rest of the normal layout
            }

            ui.add_space(30.0);

            // Chart with real data
            let chart_height = 200.0;
            let chart_width = ui.available_width();
            let (rect, _response) =
                ui.allocate_exact_size(egui::vec2(chart_width, chart_height), Sense::hover());

            let painter = ui.painter();

            // Grey border around the chart
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(8),
                egui::Stroke::new(1.0, Color32::from_rgb(200, 200, 200)),
                egui::StrokeKind::Outside,
            );

            // Inner drawing area with padding
            let inner = rect.shrink2(egui::vec2(12.0, 14.0));

            if self.chart_period == ChartPeriod::Day1 {
                // ── 1D chart: time-based x-axis ──────────────────────────
                let now_ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64;
                let window_secs: i64 = 24 * 3600;
                let t_start = now_ts - window_secs;

                let pts: Vec<(f64, f64)> = self
                    .intraday_prices
                    .iter()
                    .filter(|(ts, _)| *ts >= t_start)
                    .map(|(ts, p)| (*ts as f64, *p))
                    .collect();

                if pts.len() >= 2 {
                    let min_price = pts.iter().map(|(_, p)| *p).fold(f64::INFINITY, f64::min);
                    let max_price = pts
                        .iter()
                        .map(|(_, p)| *p)
                        .fold(f64::NEG_INFINITY, f64::max);
                    let price_range = max_price - min_price;

                    let is_up = pts.last().unwrap().1 >= pts.first().unwrap().1;
                    let chart_color = if is_up {
                        Color32::from_rgb(34, 197, 94)
                    } else {
                        Color32::from_rgb(239, 68, 68)
                    };

                    let chart_top = inner.top();
                    let chart_bottom = inner.bottom() - 14.0; // room for time labels
                    let chart_h = chart_bottom - chart_top;

                    let to_pos = |ts: f64, price: f64| -> egui::Pos2 {
                        let x_frac =
                            ((ts - t_start as f64) / window_secs as f64).clamp(0.0, 1.0) as f32;
                        let x = inner.left() + x_frac * inner.width();
                        let y_frac = if price_range > 0.0 {
                            ((price - min_price) / price_range) as f32
                        } else {
                            0.5
                        };
                        let y = chart_bottom - y_frac * chart_h;
                        egui::Pos2::new(x, y)
                    };

                    let points: Vec<egui::Pos2> =
                        pts.iter().map(|(ts, p)| to_pos(*ts, *p)).collect();

                    for i in 0..points.len().saturating_sub(1) {
                        painter.line_segment(
                            [points[i], points[i + 1]],
                            egui::Stroke::new(2.5, chart_color),
                        );
                    }

                    // Price labels
                    let label_color = Color32::GRAY;
                    painter.text(
                        egui::pos2(inner.left(), chart_top),
                        egui::Align2::LEFT_TOP,
                        Self::format_chart_price(max_price),
                        egui::FontId::proportional(10.0),
                        label_color,
                    );
                    painter.text(
                        egui::pos2(inner.left(), chart_bottom + 1.0),
                        egui::Align2::LEFT_TOP,
                        Self::format_chart_price(min_price),
                        egui::FontId::proportional(10.0),
                        label_color,
                    );

                    // Time labels along x-axis (every 6 hours)
                    for h_offset in &[0, 6, 12, 18, 24] {
                        let label_ts = t_start + (*h_offset as i64) * 3600;
                        let x_frac = (*h_offset as f32) / 24.0;
                        let x = inner.left() + x_frac * inner.width();

                        // Format as local hour
                        let dt = chrono::DateTime::from_timestamp(label_ts, 0);
                        let label = if let Some(dt) = dt {
                            let local = dt.with_timezone(&chrono::Local);
                            local.format("%-I%P").to_string()
                        } else {
                            format!("{}h", h_offset)
                        };

                        let align = if *h_offset == 0 {
                            egui::Align2::LEFT_TOP
                        } else if *h_offset == 24 {
                            egui::Align2::RIGHT_TOP
                        } else {
                            egui::Align2::CENTER_TOP
                        };
                        painter.text(
                            egui::pos2(x, inner.bottom() - 2.0),
                            align,
                            label,
                            egui::FontId::proportional(9.0),
                            Color32::GRAY,
                        );
                    }
                } else {
                    let time = ui.input(|i| i.time);
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
                    let loader_rect = egui::Rect::from_center_size(
                        inner.center() - egui::vec2(0.0, 16.0),
                        egui::vec2(68.0, 68.0),
                    );
                    Self::paint_curve_on_painter(
                        painter,
                        loader_rect,
                        CurvePattern::SpiralSearch,
                        theme::IOS_BLUE,
                        theme::IOS_ORANGE,
                        time,
                    );
                    painter.text(
                        inner.center() + egui::vec2(0.0, 36.0),
                        egui::Align2::CENTER_CENTER,
                        "Collecting price data...",
                        egui::FontId::proportional(13.0),
                        Color32::GRAY,
                    );
                }
            } else {
                // ── Longer periods: index-based x-axis ───────────────────
                let prices: Vec<f64> = self.chart_prices.iter().map(|p| p.close).collect();

                if prices.len() >= 2 {
                    let min_price = prices.iter().cloned().fold(f64::INFINITY, f64::min);
                    let max_price = prices.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
                    let price_range = max_price - min_price;

                    let is_up = prices.last().unwrap_or(&0.0) >= prices.first().unwrap_or(&0.0);
                    let chart_color = if is_up {
                        Color32::from_rgb(34, 197, 94)
                    } else {
                        Color32::from_rgb(239, 68, 68)
                    };

                    let points: Vec<egui::Pos2> = prices
                        .iter()
                        .enumerate()
                        .map(|(i, price)| {
                            let x = inner.left()
                                + (i as f32 / (prices.len() - 1).max(1) as f32) * inner.width();
                            let normalized = if price_range > 0.0 {
                                (price - min_price) / price_range
                            } else {
                                0.5
                            };
                            let y = inner.bottom() - normalized as f32 * inner.height();
                            egui::Pos2::new(x, y)
                        })
                        .collect();

                    for i in 0..points.len().saturating_sub(1) {
                        painter.line_segment(
                            [points[i], points[i + 1]],
                            egui::Stroke::new(2.5, chart_color),
                        );
                    }

                    let label_color = Color32::GRAY;
                    painter.text(
                        egui::pos2(inner.left(), inner.top()),
                        egui::Align2::LEFT_TOP,
                        Self::format_chart_price(max_price),
                        egui::FontId::proportional(10.0),
                        label_color,
                    );
                    painter.text(
                        egui::pos2(inner.left(), inner.bottom() - 12.0),
                        egui::Align2::LEFT_TOP,
                        Self::format_chart_price(min_price),
                        egui::FontId::proportional(10.0),
                        label_color,
                    );
                } else {
                    let time = ui.input(|i| i.time);
                    ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
                    let loader_rect = egui::Rect::from_center_size(
                        inner.center() - egui::vec2(0.0, 16.0),
                        egui::vec2(68.0, 68.0),
                    );
                    Self::paint_curve_on_painter(
                        painter,
                        loader_rect,
                        CurvePattern::SpiralSearch,
                        theme::IOS_BLUE,
                        theme::IOS_ORANGE,
                        time,
                    );
                    painter.text(
                        inner.center() + egui::vec2(0.0, 36.0),
                        egui::Align2::CENTER_CENTER,
                        "Collecting price data...",
                        egui::FontId::proportional(13.0),
                        Color32::GRAY,
                    );
                }
            }

            ui.add_space(20.0);

            // Time period buttons
            let periods = [
                ChartPeriod::Day1,
                ChartPeriod::Week1,
                ChartPeriod::Month1,
                ChartPeriod::Year1,
                ChartPeriod::Year3,
                ChartPeriod::All,
            ];
            ui.horizontal(|ui| {
                ui.add_space((ui.available_width() - 336.0) / 2.0);
                for period in &periods {
                    let is_selected = *period == self.chart_period;
                    let bg_color = if is_selected {
                        theme::SELECTED_BG
                    } else {
                        theme::SUBTLE_BG
                    };
                    let btn = egui::Button::new(
                        RichText::new(period.label())
                            .size(13.0)
                            .color(Color32::BLACK),
                    )
                    .fill(bg_color)
                    .corner_radius(theme::RADIUS_LG)
                    .min_size(egui::vec2(48.0, 32.0));
                    if ui.add(btn).clicked() {
                        self.chart_period = period.clone();
                        self.load_chart_data();
                    }
                }
            });

            ui.add_space(30.0);

            // Hint text when no channel — sits just above the action buttons (iOS parity)
            if !has_active_channel {
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("Get your first payment over Lightning to activate your account")
                            .size(12.0)
                            .color(theme::MUTED),
                    );
                });
                ui.add_space(8.0);
            }

            // Action buttons — iOS-style 2x2 grid with matching colors:
            //   Row 1: Send (blue ↑)        | Receive (green ↓, pulses when no channel)
            //   Row 2: USD → BTC (orange ↗) | BTC → USD (red ↘)
            let btn_height = 50.0_f32;
            let row_gap = 10.0_f32;
            let btn_width = (ui.available_width() - row_gap - 16.0) / 2.0;
            let make_action_btn = |label: &str, fill: Color32| {
                egui::Button::new(
                    RichText::new(label)
                        .size(16.0)
                        .color(Color32::WHITE)
                        .strong(),
                )
                .fill(fill)
                .corner_radius(theme::RADIUS_PILL)
                .min_size(egui::vec2(btn_width, btn_height))
            };

            // Compute pulsating green for the Receive button when no channel is open.
            let receive_fill = if !has_active_channel {
                let t = ui.ctx().input(|i| i.time);
                let pulse = (0.5 + 0.5 * (t * std::f64::consts::PI / 1.2).sin()) as f32;
                // 10fps is enough for this slow color pulse; an uncapped repaint
                // here forces the whole UI to render at display refresh rate.
                ui.ctx().request_repaint_after(Duration::from_millis(100));
                let g = theme::IOS_GREEN;
                let lighter = Color32::from_rgb(
                    (g.r() as f32 + (255.0 - g.r() as f32) * 0.35) as u8,
                    (g.g() as f32 + (255.0 - g.g() as f32) * 0.35) as u8,
                    (g.b() as f32 + (255.0 - g.b() as f32) * 0.35) as u8,
                );
                Color32::from_rgb(
                    (g.r() as f32 * (1.0 - pulse) + lighter.r() as f32 * pulse) as u8,
                    (g.g() as f32 * (1.0 - pulse) + lighter.g() as f32 * pulse) as u8,
                    (g.b() as f32 * (1.0 - pulse) + lighter.b() as f32 * pulse) as u8,
                )
            } else {
                theme::IOS_GREEN
            };

            // Row 1: Send | Receive
            ui.horizontal(|ui| {
                if ui
                    .add(make_action_btn("↑  Send", theme::IOS_BLUE))
                    .clicked()
                {
                    self.send_input.clear();
                    self.send_error.clear();
                    self.transfer_tab = TransferTab::Send;
                    self.show_transfer_modal = true;
                    self.modal_opened_at = std::time::Instant::now();
                }
                ui.add_space(row_gap);
                if ui
                    .add(make_action_btn("↓  Receive", receive_fill))
                    .clicked()
                {
                    self.send_input.clear();
                    self.send_error.clear();
                    self.transfer_tab = TransferTab::Receive;
                    self.show_transfer_modal = true;
                    self.modal_opened_at = std::time::Instant::now();
                }
            });

            ui.add_space(row_gap);

            // Row 2: Buy BTC | Sell BTC
            ui.horizontal(|ui| {
                if ui
                    .add(make_action_btn("USD → BTC", theme::IOS_ORANGE))
                    .clicked()
                {
                    self.trade_amount_input.clear();
                    self.trade_error.clear();
                    self.pending_trade = None;
                    self.show_confirm_trade = false;
                    self.trade_success = None;
                    self.show_buy_modal = true;
                    self.modal_opened_at = std::time::Instant::now();
                }
                ui.add_space(row_gap);
                if ui
                    .add(make_action_btn("BTC → USD", theme::IOS_RED))
                    .clicked()
                {
                    self.trade_amount_input.clear();
                    self.trade_error.clear();
                    self.pending_trade = None;
                    self.show_confirm_trade = false;
                    self.trade_success = None;
                    self.show_sell_modal = true;
                    self.modal_opened_at = std::time::Instant::now();
                }
            });

            ui.add_space(20.0);
        });
    }

    fn show_settings_tab(&mut self, ui: &mut egui::Ui) {
        // Helper: draw an iOS-style icon badge (colored rounded square + centered symbol).
        let icon_badge = |ui: &mut egui::Ui, symbol: &str, color: Color32| {
            let (rect, _) = ui.allocate_exact_size(egui::vec2(30.0, 30.0), Sense::hover());
            ui.painter().rect_filled(
                rect,
                egui::CornerRadius::same(8),
                color.gamma_multiply(0.15),
            );
            ui.painter().text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                symbol,
                egui::FontId::proportional(15.0),
                color,
            );
        };

        // Helper: section header label (colored, small-caps feel).
        let section_header = |ui: &mut egui::Ui, title: &str, color: Color32| {
            ui.add_space(8.0);
            ui.label(RichText::new(title).size(11.5).strong().color(color));
            ui.add_space(4.0);
        };

        // Helper: card frame used for every section.
        let card = egui::Frame::new()
            .fill(theme::CARD_FILL)
            .corner_radius(egui::CornerRadius::same(theme::RADIUS_MD as u8))
            .stroke(egui::Stroke::new(1.0, theme::CARD_STROKE))
            .inner_margin(egui::Margin {
                left: 14,
                right: 14,
                top: 12,
                bottom: 12,
            });

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading(RichText::new("Settings").color(Color32::BLACK));
            ui.add_space(16.0);

            // ── Self-custody banner ──────────────────────────────────────
            egui::Frame::default()
                .fill(theme::SUBTLE_BG)
                .stroke(egui::Stroke::new(1.5, theme::SUCCESS))
                .corner_radius(theme::RADIUS_LG)
                .inner_margin(egui::Margin::symmetric(16, 14))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let badge_size = 44.0;
                        let (badge_rect, _) = ui.allocate_exact_size(egui::vec2(badge_size, badge_size), Sense::hover());
                        Self::paint_check_badge(ui.painter(), badge_rect.center(), badge_size);
                        ui.add_space(12.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("Your keys, your coins.").size(15.0).strong().color(theme::ON_SURFACE));
                            ui.add_space(2.0);
                            ui.label(RichText::new(
                                "Stable Channels is a self-custodial wallet. You control your \
                                 private keys. Third parties do not custody, access, or freeze your funds."
                            ).size(12.0).color(theme::MUTED));
                        });
                    });
                });

            ui.add_space(20.0);

            // ── WALLET section ───────────────────────────────────────────
            section_header(ui, "WALLET", theme::SUCCESS);
            card.show(ui, |ui| {
                // Row: Channel Details
                let green = Color32::from_rgb(52, 199, 89);
                let blue  = Color32::from_rgb(59, 130, 246);
                let orange = Color32::from_rgb(251, 146, 60);

                if let Some(ch) = self.node.list_channels().first().cloned() {
                    let btc_price = { let sc = self.stable_channel.lock().unwrap(); sc.latest_price };
                    let total_sats = ch.channel_value_sats;
                    let our_sats = ch.outbound_capacity_msat / 1000 + ch.unspendable_punishment_reserve.unwrap_or(0);
                    let lsp_sats = total_sats.saturating_sub(our_sats);
                    let our_ratio = if total_sats > 0 { our_sats as f32 / total_sats as f32 } else { 0.5 };

                    // Icon row header
                    ui.horizontal(|ui| {
                        icon_badge(ui, "⛓", green);
                        ui.add_space(8.0);
                        ui.label(RichText::new("Channel Balance").size(13.5).strong().color(Color32::BLACK));
                    });
                    ui.add_space(10.0);

                    // Balance bar
                    let bar_height = 18.0;
                    let bar_width = ui.available_width() - 4.0;
                    let (rect, _) = ui.allocate_exact_size(egui::vec2(bar_width, bar_height), Sense::hover());
                    let our_w = rect.width() * our_ratio;
                    let r = egui::CornerRadius::same(6);
                    if our_w > 1.0 {
                        let our_rect = egui::Rect::from_min_size(rect.min, egui::vec2(our_w, bar_height));
                        ui.painter().rect_filled(our_rect, r, blue);
                    }
                    if our_w < rect.width() {
                        let lsp_rect = egui::Rect::from_min_size(egui::pos2(rect.min.x + our_w, rect.min.y), egui::vec2(rect.width() - our_w, bar_height));
                        ui.painter().rect_filled(lsp_rect, r, orange);
                    }
                    ui.add_space(6.0);

                    // Labels (click to toggle sats/USD)
                    let mut toggled = false;
                    let (our_label, lsp_label) = if self.settings_show_sats {
                        (format!("You: {} BTC", &format!("{:.6}", our_sats as f64 / 1e8)),
                         format!("LSP: {} BTC", &format!("{:.6}", lsp_sats as f64 / 1e8)))
                    } else if btc_price > 0.0 {
                        (format!("You: ${:.2}", our_sats as f64 / 1e8 * btc_price),
                         format!("LSP: ${:.2}", lsp_sats as f64 / 1e8 * btc_price))
                    } else {
                        (format!("You: {} sats", our_sats), format!("LSP: {} sats", lsp_sats))
                    };
                    ui.horizontal(|ui| {
                        if ui.add(egui::Label::new(RichText::new(&our_label).size(11.0).color(blue)).sense(Sense::click())).clicked() { toggled = true; }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add(egui::Label::new(RichText::new(&lsp_label).size(11.0).color(orange)).sense(Sense::click())).clicked() { toggled = true; }
                        });
                    });
                    if toggled { self.settings_show_sats = !self.settings_show_sats; }
                    ui.add_space(2.0);
                    let unit_hint = if self.settings_show_sats { "Click to show USD" } else { "Click to show BTC" };
                    ui.label(RichText::new(unit_hint).size(10.0).color(theme::DISABLED_TEXT));

                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(12.0);
                }

                // Row: Backup
                ui.horizontal(|ui| {
                    icon_badge(ui, "🔐", orange);
                    ui.add_space(8.0);
                    ui.label(RichText::new("Backup").size(13.5).strong().color(Color32::BLACK));
                });
                ui.add_space(8.0);
                ui.label(RichText::new("Save a full backup of your wallet data.").size(12.0).color(theme::MUTED));
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    let backup_in_progress = self.backup_receiver.is_some();
                    let backup_label = if backup_in_progress {
                        "Creating Backup..."
                    } else {
                        "Download Backup"
                    };
                    let backup_btn = egui::Button::new(
                        RichText::new(backup_label)
                            .size(12.0)
                            .color(Color32::WHITE),
                    )
                    .fill(blue)
                    .corner_radius(theme::RADIUS_PILL);
                    if ui.add_enabled(!backup_in_progress, backup_btn).clicked() {
                        self.start_backup();
                    }
                });
                ui.add_space(4.0);
                ui.label(RichText::new("Saved to your Downloads folder.").size(10.0).color(theme::DISABLED_TEXT));

                ui.add_space(10.0);

                let seed_label = if self.show_seed_words { "Hide Seed Words" } else { "Show Seed Words" };
                let seed_btn = egui::Button::new(RichText::new(seed_label).size(12.0).color(blue))
                    .fill(blue.gamma_multiply(0.12))
                    .corner_radius(theme::RADIUS_PILL)
                    .stroke(egui::Stroke::NONE);
                if ui.add(seed_btn).clicked() {
                    self.show_seed_words = !self.show_seed_words;
                }

                if self.show_seed_words {
                    ui.add_space(10.0);
                    egui::Frame::new()
                        .fill(Color32::from_rgb(255, 247, 237))
                        .corner_radius(egui::CornerRadius::same(10))
                        .inner_margin(egui::Margin { left: 12, right: 12, top: 10, bottom: 10 })
                        .show(ui, |ui| {
                            ui.label(RichText::new("⚠  Write these words on paper. Never share them. Anyone with these words can access your funds.").size(11.0).color(theme::WARNING));
                            ui.add_space(8.0);
                            if let Some(ref words) = self.saved_mnemonic.clone() {
                                let words_vec: Vec<&str> = words.split_whitespace().collect();
                                let half = (words_vec.len() + 1) / 2;
                                ui.horizontal(|ui| {
                                    ui.vertical(|ui| {
                                        for (i, word) in words_vec.iter().take(half).enumerate() {
                                            ui.label(RichText::new(format!("{:2}. {}", i + 1, word)).size(12.0).color(Color32::BLACK).monospace());
                                        }
                                    });
                                    ui.add_space(16.0);
                                    ui.vertical(|ui| {
                                        for (i, word) in words_vec.iter().skip(half).enumerate() {
                                            ui.label(RichText::new(format!("{:2}. {}", i + half + 1, word)).size(12.0).color(Color32::BLACK).monospace());
                                        }
                                    });
                                });
                            } else {
                                ui.label(RichText::new("Seed phrase not available.").size(12.0).color(Color32::GRAY));
                            }
                        });
                }

                ui.add_space(10.0);
                let restore_btn = egui::Button::new(RichText::new("Restore from Seed Words").size(12.0).color(theme::DANGER))
                    .fill(theme::DANGER.gamma_multiply(0.10))
                    .corner_radius(theme::RADIUS_PILL)
                    .stroke(egui::Stroke::NONE);
                if ui.add(restore_btn).clicked() {
                    self.show_restore_modal = true;
                    self.restore_seed_input.clear();
                    self.restore_error.clear();
                }
                ui.add_space(4.0);
                ui.label(RichText::new("Replace this wallet with a different seed phrase.").size(10.0).color(theme::DISABLED_TEXT));

                // Pending balances — only shown when present
                let balances = self.node.list_balances();
                if !balances.pending_balances_from_channel_closures.is_empty() {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        icon_badge(ui, "⏳", orange);
                        ui.add_space(8.0);
                        ui.label(RichText::new("Pending from Closures").size(13.5).strong().color(orange));
                    });
                    ui.add_space(8.0);
                    let mut total_pending: u64 = 0;
                    for pending in &balances.pending_balances_from_channel_closures {
                        let (status, amount) = match pending {
                            ldk_node::PendingSweepBalance::PendingBroadcast { amount_satoshis, .. } =>
                                ("Pending broadcast", *amount_satoshis),
                            ldk_node::PendingSweepBalance::BroadcastAwaitingConfirmation { amount_satoshis, latest_spending_txid, .. } => {
                                let s = format!("Awaiting confirmation ({}…)", &latest_spending_txid.to_string()[..8]);
                                (s.leak() as &str, *amount_satoshis)
                            },
                            ldk_node::PendingSweepBalance::AwaitingThresholdConfirmations { amount_satoshis, confirmation_height, .. } => {
                                let s = format!("Confirming (height {})", confirmation_height);
                                (s.leak() as &str, *amount_satoshis)
                            },
                        };
                        total_pending += amount;
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(Self::format_sats_as_btc(amount)).size(12.0).strong().color(Color32::BLACK));
                            ui.label(RichText::new(format!("— {}", status)).size(11.0).color(theme::MUTED));
                        });
                    }
                    if balances.pending_balances_from_channel_closures.len() > 1 {
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Total:").size(12.0).color(theme::MUTED));
                            ui.label(RichText::new(Self::format_sats_as_btc(total_pending)).size(12.0).strong().color(Color32::BLACK));
                        });
                    }
                }

                // Claimable lightning balances — only shown when present
                let has_claimable = balances.lightning_balances.iter().any(|b| {
                    !matches!(b, ldk_node::LightningBalance::ClaimableOnChannelClose { .. })
                });
                if has_claimable {
                    ui.add_space(12.0);
                    ui.separator();
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        icon_badge(ui, "⚡", blue);
                        ui.add_space(8.0);
                        ui.label(RichText::new("Claimable Balances").size(13.5).strong().color(blue));
                    });
                    ui.add_space(8.0);
                    for balance in &balances.lightning_balances {
                        match balance {
                            ldk_node::LightningBalance::ClaimableAwaitingConfirmations { amount_satoshis, confirmation_height, .. } => {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(Self::format_sats_as_btc(*amount_satoshis)).size(12.0).strong().color(Color32::BLACK));
                                    ui.label(RichText::new(format!("— claimable at block {}", confirmation_height)).size(11.0).color(theme::MUTED));
                                });
                            },
                            ldk_node::LightningBalance::ContentiousClaimable { amount_satoshis, timeout_height, .. } => {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(Self::format_sats_as_btc(*amount_satoshis)).size(12.0).strong().color(Color32::BLACK));
                                    ui.label(RichText::new(format!("— claimable at height {}", timeout_height)).size(11.0).color(theme::MUTED));
                                });
                            },
                            ldk_node::LightningBalance::MaybeTimeoutClaimableHTLC { amount_satoshis, claimable_height, .. } => {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(Self::format_sats_as_btc(*amount_satoshis)).size(12.0).strong().color(Color32::BLACK));
                                    ui.label(RichText::new(format!("— HTLC claimable at {}", claimable_height)).size(11.0).color(theme::MUTED));
                                });
                            },
                            ldk_node::LightningBalance::MaybePreimageClaimableHTLC { amount_satoshis, expiry_height, .. } => {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(Self::format_sats_as_btc(*amount_satoshis)).size(12.0).strong().color(Color32::BLACK));
                                    ui.label(RichText::new(format!("— needs preimage, expires {}", expiry_height)).size(11.0).color(theme::MUTED));
                                });
                            },
                            ldk_node::LightningBalance::CounterpartyRevokedOutputClaimable { amount_satoshis, .. } => {
                                ui.horizontal(|ui| {
                                    ui.label(RichText::new(Self::format_sats_as_btc(*amount_satoshis)).size(12.0).strong().color(Color32::BLACK));
                                    ui.label(RichText::new("— revoked output (justice tx)").size(11.0).color(theme::DANGER_HOVER));
                                });
                            },
                            _ => {}
                        }
                    }
                }
            });

            ui.add_space(20.0);

            // ── NODE & NETWORK section ───────────────────────────────────
            let teal = Color32::from_rgb(0, 150, 136);
            section_header(ui, "NODE & NETWORK", teal);
            card.show(ui, |ui| {
                // Wallet ID row
                let wallet_id = self.node.node_id().to_string();
                let wallet_short = format!("{}…{}", &wallet_id[..6], &wallet_id[wallet_id.len()-4..]);
                ui.horizontal(|ui| {
                    icon_badge(ui, "🔑", teal);
                    ui.add_space(8.0);
                    ui.label(RichText::new("Wallet ID").size(13.0).color(Color32::BLACK));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let copied = self.is_copied("settings_wallet_id");
                        let btn = egui::Button::new(RichText::new(if copied { "✓" } else { "Copy" }).size(11.0).color(if copied { theme::SUCCESS } else { teal }))
                            .fill(teal.gamma_multiply(0.1)).stroke(egui::Stroke::NONE).corner_radius(theme::RADIUS_PILL);
                        if ui.add(btn).clicked() {
                            self.copy_feedback.insert("settings_wallet_id", std::time::Instant::now());
                            ui.ctx().copy_text(wallet_id.clone());
                        }
                        ui.add_space(4.0);
                        ui.label(RichText::new(&wallet_short).monospace().size(11.0).color(theme::MUTED));
                    });
                });

                if let Some(ch) = self.node.list_channels().first().cloned() {
                    ui.add_space(8.0);
                    ui.separator();
                    ui.add_space(8.0);

                    // Channel ID row
                    let ch_id = format!("{}", ch.user_channel_id.0);
                    let ch_short = format!("{}…", &ch_id[..6.min(ch_id.len())]);
                    ui.horizontal(|ui| {
                        icon_badge(ui, "↔", teal);
                        ui.add_space(8.0);
                        ui.label(RichText::new("Channel ID").size(13.0).color(Color32::BLACK));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let copied = self.is_copied("settings_channel_id");
                            let btn = egui::Button::new(RichText::new(if copied { "✓" } else { "Copy" }).size(11.0).color(if copied { theme::SUCCESS } else { teal }))
                                .fill(teal.gamma_multiply(0.1)).stroke(egui::Stroke::NONE).corner_radius(theme::RADIUS_PILL);
                            if ui.add(btn).clicked() {
                                self.copy_feedback.insert("settings_channel_id", std::time::Instant::now());
                                ui.ctx().copy_text(ch_id.clone());
                            }
                            ui.add_space(4.0);
                            ui.label(RichText::new(&ch_short).monospace().size(11.0).color(theme::MUTED));
                        });
                    });

                    if let Some(funding_txo) = &ch.funding_txo {
                        let txid = funding_txo.txid.to_string();
                        let txid_short = format!("{}…{}", &txid[..6], &txid[txid.len()-4..]);
                        let mempool_base = match self.network {
                            Network::Signet => "https://mempool.space/signet",
                            Network::Testnet => "https://mempool.space/testnet",
                            Network::Testnet4 => "https://mempool.space/testnet4",
                            _ => "https://mempool.space",
                        };
                        let url = format!("{}/tx/{}", mempool_base, txid);

                        ui.add_space(8.0);
                        ui.separator();
                        ui.add_space(8.0);

                        ui.horizontal(|ui| {
                            icon_badge(ui, "📡", teal);
                            ui.add_space(8.0);
                            ui.label(RichText::new("Funding Tx").size(13.0).color(Color32::BLACK));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let view_btn = egui::Button::new(RichText::new("View ↗").size(11.0).color(Color32::from_rgb(59, 130, 246)))
                                    .fill(Color32::from_rgb(59, 130, 246).gamma_multiply(0.1)).stroke(egui::Stroke::NONE).corner_radius(theme::RADIUS_PILL);
                                if ui.add(view_btn).clicked() {
                                    ui.ctx().open_url(egui::OpenUrl::new_tab(&url));
                                }
                                ui.add_space(4.0);
                                let copied = self.is_copied("settings_funding_tx");
                                let copy_btn = egui::Button::new(RichText::new(if copied { "✓" } else { "Copy" }).size(11.0).color(if copied { theme::SUCCESS } else { teal }))
                                    .fill(teal.gamma_multiply(0.1)).stroke(egui::Stroke::NONE).corner_radius(theme::RADIUS_PILL);
                                if ui.add(copy_btn).clicked() {
                                    self.copy_feedback.insert("settings_funding_tx", std::time::Instant::now());
                                    ui.ctx().copy_text(txid.clone());
                                }
                                ui.add_space(4.0);
                                ui.label(RichText::new(&txid_short).monospace().size(11.0).color(theme::MUTED));
                            });
                        });
                    }
                }

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // Debug row
                let gray = Color32::from_rgb(107, 114, 128);
                ui.horizontal(|ui| {
                    icon_badge(ui, "🐛", gray);
                    ui.add_space(8.0);
                    ui.label(RichText::new("Debug").size(13.0).color(Color32::BLACK));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let log_btn = egui::Button::new(RichText::new("View Logs").size(11.0).color(gray))
                            .fill(gray.gamma_multiply(0.12)).stroke(egui::Stroke::NONE).corner_radius(theme::RADIUS_PILL);
                        if ui.add(log_btn).clicked() {
                            self.show_log_window = true;
                        }
                    });
                });
            });

            ui.add_space(20.0);

            // ── SUPPORT section ─────────────────────────────
            let support_color = Color32::from_rgb(76, 175, 80); // Green to match Phoenix
            section_header(ui, "SUPPORT", support_color);
            egui::Frame::new()
                .fill(theme::CARD_FILL)
                .corner_radius(egui::CornerRadius::same(theme::RADIUS_MD as u8))
                .stroke(egui::Stroke::new(1.0, theme::CARD_STROKE))
                .inner_margin(egui::Margin { left: 14, right: 14, top: 12, bottom: 12 })
                .show(ui, |ui| {
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            icon_badge(ui, "🩺", support_color);
                            ui.add_space(8.0);
                            ui.label(RichText::new("Logs & Diagnostics").size(13.0).color(Color32::BLACK));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                let btn = egui::Button::new(RichText::new("View").size(11.0).color(support_color))
                                    .fill(support_color.gamma_multiply(0.12)).stroke(egui::Stroke::NONE).corner_radius(theme::RADIUS_PILL);
                                if ui.add(btn).clicked() {
                                    self.show_diagnostics_window = true;
                                }
                            });
                        });
                    });
                });

            ui.add_space(20.0);

            // ── DANGER ZONE section ──────────────────────────────────────
            let danger = theme::DANGER_HOVER;
            section_header(ui, "DANGER ZONE", danger);
            egui::Frame::new()
                .fill(Color32::from_rgb(255, 245, 245))
                .corner_radius(egui::CornerRadius::same(theme::RADIUS_MD as u8))
                .stroke(egui::Stroke::new(1.0, Color32::from_rgb(254, 202, 202)))
                .inner_margin(egui::Margin { left: 14, right: 14, top: 12, bottom: 12 })
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        icon_badge(ui, "⚠", danger);
                        ui.add_space(8.0);
                        ui.vertical(|ui| {
                            ui.label(RichText::new("Close channel").size(13.5).strong().color(danger));
                            ui.add_space(2.0);
                            ui.label(RichText::new(
                                "This will cooperatively close the channel and return your funds to your onchain wallet after confirmation."
                            ).size(11.5).color(theme::MUTED));
                            ui.add_space(8.0);
                            let close_btn = egui::Button::new(RichText::new("Close channel").size(13.0).color(danger).strong())
                                .fill(Color32::from_rgb(255, 241, 242))
                                .stroke(egui::Stroke::new(1.0, Color32::from_rgb(252, 165, 165)))
                                .corner_radius(theme::RADIUS_PILL);
                            if ui.add(close_btn).clicked() {
                                self.confirm_close_popup = true;
                            }
                        });
                    });
                });

            ui.add_space(24.0);
        });
    }

    fn show_history_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading(RichText::new("History").color(Color32::BLACK));
            ui.add_space(20.0);

            // Order History
            ui.label(
                RichText::new("Order History")
                    .size(16.0)
                    .strong()
                    .color(Color32::BLACK),
            );
            ui.add_space(10.0);

            match self.db.get_recent_trades(100) {
                Ok(trades) if trades.is_empty() => {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("⇅").size(48.0).color(theme::BORDER));
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("No orders yet")
                                .size(15.0)
                                .color(theme::MUTED)
                                .strong(),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new("Convert BTC to see orders here")
                                .size(12.0)
                                .color(theme::DISABLED_TEXT),
                        );
                    });
                }
                Ok(trades) => {
                    let show_btc = self.history_show_btc;
                    let amt_header = if show_btc {
                        "Amt (BTC) <>"
                    } else {
                        "Amt (USD) <>"
                    };

                    // Header row — click Amt header to toggle BTC/USD
                    let mut toggled = false;
                    ui.horizontal(|ui| {
                        ui.allocate_exact_size(egui::vec2(18.0, 18.0), Sense::hover()); // match "i" button width
                        ui.add_sized(
                            [30.0, 18.0],
                            egui::Label::new(
                                RichText::new("Type")
                                    .size(11.0)
                                    .color(Color32::DARK_GRAY)
                                    .strong(),
                            ),
                        );
                        let amt_resp = ui.add_sized(
                            [72.0, 18.0],
                            egui::Label::new(
                                RichText::new(amt_header)
                                    .size(11.0)
                                    .color(Color32::from_rgb(79, 70, 229))
                                    .strong(),
                            )
                            .sense(Sense::click()),
                        );
                        if amt_resp.clicked() {
                            toggled = true;
                        }
                        ui.add_sized(
                            [58.0, 18.0],
                            egui::Label::new(
                                RichText::new("Status")
                                    .size(11.0)
                                    .color(Color32::DARK_GRAY)
                                    .strong(),
                            ),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new("Date")
                                    .size(11.0)
                                    .color(Color32::DARK_GRAY)
                                    .strong(),
                            );
                        });
                    });
                    if toggled {
                        self.history_show_btc = !self.history_show_btc;
                    }
                    ui.separator();

                    let mut clicked_trade: Option<TradeRecord> = None;
                    egui::ScrollArea::vertical()
                        .id_salt("trade_history_scroll")
                        .max_height(200.0)
                        .show(ui, |ui| {
                            for trade in trades.iter() {
                                ui.horizontal(|ui| {
                                    // Circle "i" info button
                                    let (info_rect, info_resp) = ui.allocate_exact_size(
                                        egui::vec2(18.0, 18.0),
                                        Sense::click(),
                                    );
                                    let painter = ui.painter();
                                    let center = info_rect.center();
                                    painter.circle_stroke(
                                        center,
                                        7.0,
                                        egui::Stroke::new(1.0, Color32::GRAY),
                                    );
                                    painter.text(
                                        center,
                                        egui::Align2::CENTER_CENTER,
                                        "i",
                                        egui::FontId::proportional(11.0),
                                        Color32::GRAY,
                                    );
                                    if info_resp.clicked() {
                                        clicked_trade = Some(trade.clone());
                                    }

                                    let (color, label) = if trade.action == "buy" {
                                        (theme::SUCCESS, "USD → BTC")
                                    } else {
                                        (theme::DANGER, "BTC → USD")
                                    };
                                    ui.add_sized(
                                        [30.0, 18.0],
                                        egui::Label::new(
                                            RichText::new(label).color(color).strong(),
                                        ),
                                    );

                                    let amt_str = if show_btc {
                                        format!("{:.6}", trade.amount_btc)
                                    } else {
                                        format!("${:.2}", trade.amount_usd)
                                    };
                                    ui.add_sized(
                                        [72.0, 18.0],
                                        egui::Label::new(
                                            RichText::new(amt_str).color(Color32::BLACK),
                                        ),
                                    );

                                    let (status_label, status_color) = match trade.status.as_str() {
                                        "completed" | "accepted" => ("Confirmed", theme::SUCCESS),
                                        "pending" | "sending" | "awaiting_result" => {
                                            ("Pending", Color32::from_rgb(234, 179, 8))
                                        }
                                        "outcome_unknown" => ("Unknown", theme::WARNING),
                                        "rejected" => ("Rejected", theme::DANGER_HOVER),
                                        "failed" | "payment_failed" => {
                                            ("Failed", theme::DANGER_HOVER)
                                        }
                                        _ => (&*trade.status, Color32::DARK_GRAY),
                                    };
                                    let (badge_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(58.0, 18.0),
                                        Sense::hover(),
                                    );
                                    let pill = badge_rect.shrink2(egui::vec2(0.0, 3.0));
                                    ui.painter().rect_filled(
                                        pill,
                                        egui::CornerRadius::same(4),
                                        status_color.gamma_multiply(0.15),
                                    );
                                    ui.painter().text(
                                        badge_rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        status_label,
                                        egui::FontId::proportional(10.0),
                                        status_color,
                                    );

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(Self::format_relative_timestamp(
                                                    trade.created_at,
                                                ))
                                                .size(11.0)
                                                .color(Color32::GRAY),
                                            );
                                        },
                                    );
                                });
                                ui.add_space(6.0);
                            }
                        });
                    if let Some(t) = clicked_trade {
                        self.selected_trade = Some(t);
                        self.modal_opened_at = std::time::Instant::now();
                    }
                }
                Err(_) => {
                    ui.label(RichText::new("Error loading orders").color(theme::DANGER_HOVER));
                }
            }

            ui.add_space(20.0);

            // Payment History
            ui.label(
                RichText::new("Payment History")
                    .size(16.0)
                    .strong()
                    .color(Color32::BLACK),
            );
            ui.add_space(10.0);

            match self.db.get_recent_payments(100) {
                Ok(payments) if payments.is_empty() => {
                    ui.add_space(40.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new("⚡").size(48.0).color(theme::BORDER));
                        ui.add_space(8.0);
                        ui.label(
                            RichText::new("No payments yet")
                                .size(15.0)
                                .color(theme::MUTED)
                                .strong(),
                        );
                        ui.add_space(2.0);
                        ui.label(
                            RichText::new("Send or receive to see history here")
                                .size(12.0)
                                .color(theme::DISABLED_TEXT),
                        );
                    });
                }
                Ok(payments) => {
                    let show_btc = self.history_show_btc;
                    let fallback_btc_price = self.btc_price;
                    let amt_header = if show_btc {
                        "Amt (BTC) <>"
                    } else {
                        "Amt (USD) <>"
                    };

                    // Header row — click Amt header to toggle BTC/USD
                    let mut toggled = false;
                    ui.horizontal(|ui| {
                        ui.allocate_exact_size(egui::vec2(18.0, 18.0), Sense::hover()); // match "i" button width
                        ui.add_sized(
                            [24.0, 18.0],
                            egui::Label::new(
                                RichText::new("Dir")
                                    .size(11.0)
                                    .color(Color32::DARK_GRAY)
                                    .strong(),
                            ),
                        );
                        ui.add_sized(
                            [56.0, 18.0],
                            egui::Label::new(
                                RichText::new("Type")
                                    .size(11.0)
                                    .color(Color32::DARK_GRAY)
                                    .strong(),
                            ),
                        );
                        let amt_resp = ui.add_sized(
                            [72.0, 18.0],
                            egui::Label::new(
                                RichText::new(amt_header)
                                    .size(11.0)
                                    .color(Color32::from_rgb(79, 70, 229))
                                    .strong(),
                            )
                            .sense(Sense::click()),
                        );
                        if amt_resp.clicked() {
                            toggled = true;
                        }
                        ui.add_sized(
                            [58.0, 18.0],
                            egui::Label::new(
                                RichText::new("Status")
                                    .size(11.0)
                                    .color(Color32::DARK_GRAY)
                                    .strong(),
                            ),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(
                                RichText::new("Date")
                                    .size(11.0)
                                    .color(Color32::DARK_GRAY)
                                    .strong(),
                            );
                        });
                    });
                    if toggled {
                        self.history_show_btc = !self.history_show_btc;
                    }
                    ui.separator();

                    let mut clicked_payment: Option<PaymentRecord> = None;
                    egui::ScrollArea::vertical()
                        .id_salt("payment_history_scroll")
                        .max_height(200.0)
                        .show(ui, |ui| {
                            for payment in payments.iter() {
                                ui.horizontal(|ui| {
                                    // Circle "i" info button
                                    let (info_rect, info_resp) = ui.allocate_exact_size(
                                        egui::vec2(18.0, 18.0),
                                        Sense::click(),
                                    );
                                    let painter = ui.painter();
                                    let center = info_rect.center();
                                    painter.circle_stroke(
                                        center,
                                        7.0,
                                        egui::Stroke::new(1.0, Color32::GRAY),
                                    );
                                    painter.text(
                                        center,
                                        egui::Align2::CENTER_CENTER,
                                        "i",
                                        egui::FontId::proportional(11.0),
                                        Color32::GRAY,
                                    );
                                    if info_resp.clicked() {
                                        clicked_payment = Some(payment.clone());
                                    }

                                    let (color, label) = if payment.direction == "received" {
                                        (theme::SUCCESS, "↓")
                                    } else {
                                        (theme::MUTED, "↑")
                                    };
                                    ui.add_sized(
                                        [24.0, 18.0],
                                        egui::Label::new(
                                            RichText::new(label).size(14.0).color(color).strong(),
                                        ),
                                    );

                                    let (type_label, type_color) =
                                        match payment.payment_type.as_str() {
                                            "stability" => {
                                                ("Settlement", Color32::from_rgb(96, 165, 250))
                                            }
                                            "splice_in" => ("Deposit", theme::SUCCESS),
                                            "splice_out" => ("Withdraw", theme::WARNING),
                                            "onchain" => ("Onchain", theme::SUCCESS),
                                            "lightning" => {
                                                ("Lightning", Color32::from_rgb(234, 179, 8))
                                            }
                                            _ => ("Manual", Color32::DARK_GRAY),
                                        };
                                    ui.add_sized(
                                        [56.0, 18.0],
                                        egui::Label::new(
                                            RichText::new(type_label).size(11.0).color(type_color),
                                        ),
                                    );

                                    let amt_str = if show_btc {
                                        format!(
                                            "{:.6}",
                                            payment.amount_msat as f64 / 100_000_000_000.0
                                        )
                                    } else {
                                        let display_usd = payment.amount_usd.or_else(|| {
                                            let price = payment
                                                .btc_price
                                                .filter(|p| *p > 0.0)
                                                .or_else(|| {
                                                    (fallback_btc_price > 0.0)
                                                        .then_some(fallback_btc_price)
                                                });
                                            price.map(|p| {
                                                (payment.amount_msat as f64 / 100_000_000_000.0) * p
                                            })
                                        });
                                        display_usd
                                            .map(|u| format!("${:.2}", u))
                                            .unwrap_or_else(|| "—".to_string())
                                    };
                                    ui.add_sized(
                                        [72.0, 18.0],
                                        egui::Label::new(
                                            RichText::new(amt_str).color(Color32::BLACK),
                                        ),
                                    );

                                    let (status_label, status_color) = payment_status_display(
                                        &payment.status,
                                        &payment.payment_type,
                                        &payment.direction,
                                        payment.confirmations,
                                    );
                                    let (badge_rect, _) = ui.allocate_exact_size(
                                        egui::vec2(58.0, 18.0),
                                        Sense::hover(),
                                    );
                                    let pill = badge_rect.shrink2(egui::vec2(0.0, 3.0));
                                    ui.painter().rect_filled(
                                        pill,
                                        egui::CornerRadius::same(4),
                                        status_color.gamma_multiply(0.15),
                                    );
                                    ui.painter().text(
                                        badge_rect.center(),
                                        egui::Align2::CENTER_CENTER,
                                        &status_label,
                                        egui::FontId::proportional(10.0),
                                        status_color,
                                    );

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            ui.label(
                                                RichText::new(Self::format_relative_timestamp(
                                                    payment.created_at,
                                                ))
                                                .size(11.0)
                                                .color(Color32::GRAY),
                                            );
                                        },
                                    );
                                });
                                if payment.payment_type == "onchain" {
                                    if let Some(ref txid) = payment.txid {
                                        let short = if txid.len() > 16 {
                                            format!("{}...{}", &txid[..8], &txid[txid.len() - 8..])
                                        } else {
                                            txid.clone()
                                        };
                                        ui.horizontal(|ui| {
                                            ui.add_space(20.0);
                                            let copied = self.is_copied("payment_txid");
                                            let txid_label = if copied {
                                                "✓ Copied".to_string()
                                            } else {
                                                format!("txid: {}", short)
                                            };
                                            let resp = ui.add(
                                                egui::Label::new(
                                                    RichText::new(txid_label)
                                                        .size(10.0)
                                                        .color(if copied {
                                                            theme::SUCCESS
                                                        } else {
                                                            Color32::GRAY
                                                        })
                                                        .monospace(),
                                                )
                                                .sense(Sense::click()),
                                            );
                                            if resp.clicked() {
                                                self.copy_feedback.insert(
                                                    "payment_txid",
                                                    std::time::Instant::now(),
                                                );
                                                ui.ctx().copy_text(txid.clone());
                                            }
                                            if resp.hovered() && !copied {
                                                resp.on_hover_text("Click to copy full txid");
                                            }
                                        });
                                    }
                                }
                                ui.add_space(6.0);
                            }
                        });
                    if let Some(p) = clicked_payment {
                        self.selected_payment = Some(p);
                        self.modal_opened_at = std::time::Instant::now();
                    }
                }
                Err(_) => {
                    ui.label(RichText::new("Error loading payments").color(theme::DANGER_HOVER));
                }
            }
        });
    }

    fn show_trade_detail_modal(&mut self, ctx: &egui::Context) {
        let trade = match &self.selected_trade {
            Some(t) => t.clone(),
            None => return,
        };
        egui::Window::new("Order Details")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(Color32::WHITE)
                    .corner_radius(theme::RADIUS_MD),
            )
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                ui.add_space(8.0);

                let row = |ui: &mut egui::Ui, label: &str, value: &str| {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [90.0, 18.0],
                            egui::Label::new(RichText::new(label).size(12.0).color(Color32::GRAY)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new(value).size(12.0).color(Color32::BLACK));
                        });
                    });
                    ui.add_space(2.0);
                };
                let wrapped_row = |ui: &mut egui::Ui, label: &str, value: &str| {
                    ui.label(RichText::new(label).size(12.0).color(Color32::GRAY));
                    ui.add(
                        egui::Label::new(RichText::new(value).size(12.0).color(Color32::BLACK))
                            .wrap(),
                    );
                    ui.add_space(6.0);
                };

                let action = if trade.action == "buy" {
                    "USD → BTC"
                } else {
                    "BTC → USD"
                };
                row(ui, "Type", action);
                row(ui, "Amount (USD)", &format!("${:.2}", trade.amount_usd));
                row(ui, "Amount (BTC)", &format!("{:.8}", trade.amount_btc));
                row(ui, "Fee (USD)", &format!("${:.2}", trade.fee_usd));
                if trade.btc_price > 0.0 {
                    let fee_btc = trade.fee_usd / trade.btc_price;
                    row(ui, "Fee (BTC)", &format!("{:.8}", fee_btc));
                }
                row(ui, "BTC Price", &Self::format_price(trade.btc_price));

                let (status_label, status_color) = match trade.status.as_str() {
                    "completed" | "accepted" => ("Confirmed", theme::SUCCESS),
                    "pending" | "sending" | "awaiting_result" => {
                        ("Pending", Color32::from_rgb(234, 179, 8))
                    }
                    "outcome_unknown" => ("Unknown", theme::WARNING),
                    "rejected" => ("Rejected", theme::DANGER_HOVER),
                    "failed" | "payment_failed" => ("Failed", theme::DANGER_HOVER),
                    _ => (&*trade.status, Color32::DARK_GRAY),
                };
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [90.0, 18.0],
                        egui::Label::new(RichText::new("Status").size(12.0).color(Color32::GRAY)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(status_label)
                                .size(12.0)
                                .color(status_color)
                                .strong(),
                        );
                    });
                });
                ui.add_space(2.0);

                if trade.status == "rejected" {
                    if let Some(message) = trade
                        .failure_code
                        .as_deref()
                        .and_then(stable_channels::trade::TradeRejectionReason::from_code)
                        .map(|reason| reason.user_message())
                    {
                        wrapped_row(ui, "Reason", message);
                    }
                } else if trade.status == "outcome_unknown" {
                    wrapped_row(
                        ui,
                        "Result",
                        "Still awaiting the provider; another trade is blocked.",
                    );
                }

                row(ui, "Date", &Self::format_timestamp(trade.created_at));

                if let Some(ref pid) = trade.payment_id {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Order ID").size(11.0).color(Color32::GRAY));
                    ui.label(
                        RichText::new(pid)
                            .size(10.0)
                            .color(Color32::DARK_GRAY)
                            .monospace(),
                    );
                }

                ui.add_space(14.0);
                ui.vertical_centered(|ui| {
                    let cancel_btn = egui::Button::new(
                        RichText::new("Cancel")
                            .size(15.0)
                            .color(theme::MUTED)
                            .strong(),
                    )
                    .fill(theme::SUBTLE_BG)
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(theme::RADIUS_PILL)
                    .min_size(egui::vec2(280.0, 40.0));
                    if ui.add(cancel_btn).clicked() {
                        self.selected_trade = None;
                    }
                });
                ui.add_space(12.0);
            });
    }

    fn show_payment_detail_modal(&mut self, ctx: &egui::Context) {
        let payment = match &self.selected_payment {
            Some(p) => p.clone(),
            None => return,
        };
        egui::Window::new("Payment Details")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(Color32::WHITE)
                    .corner_radius(theme::RADIUS_MD),
            )
            .show(ctx, |ui| {
                ui.set_min_width(320.0);
                ui.add_space(8.0);

                let row = |ui: &mut egui::Ui, label: &str, value: &str| {
                    ui.horizontal(|ui| {
                        ui.add_sized(
                            [90.0, 18.0],
                            egui::Label::new(RichText::new(label).size(12.0).color(Color32::GRAY)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.label(RichText::new(value).size(12.0).color(Color32::BLACK));
                        });
                    });
                    ui.add_space(2.0);
                };

                let dir = if payment.direction == "received" {
                    "Received"
                } else {
                    "Sent"
                };
                row(ui, "Direction", dir);

                let type_label = match payment.payment_type.as_str() {
                    "stability" => "Settlement",
                    "lightning" => "Lightning",
                    "splice_in" => "Deposit",
                    "splice_out" => "Withdraw",
                    "onchain" => "Onchain",
                    _ => "Manual",
                };
                row(ui, "Type", type_label);

                let btc_val = payment.amount_msat as f64 / 100_000_000_000.0;
                let display_btc_price = payment
                    .btc_price
                    .filter(|p| *p > 0.0)
                    .or_else(|| (self.btc_price > 0.0).then_some(self.btc_price));
                let display_usd = payment
                    .amount_usd
                    .or_else(|| display_btc_price.map(|price| btc_val * price));
                row(ui, "Amount (BTC)", &format!("{:.8}", btc_val));
                if let Some(usd) = display_usd {
                    row(ui, "Amount (USD)", &format!("${:.2}", usd));
                }

                if payment.fee_msat > 0 {
                    let fee_btc = payment.fee_msat as f64 / 100_000_000_000.0;
                    row(ui, "Fee (BTC)", &format!("{:.8}", fee_btc));
                    if let Some(price) = display_btc_price {
                        row(ui, "Fee (USD)", &format!("${:.4}", fee_btc * price));
                    }
                }

                if let Some(price) = display_btc_price {
                    row(ui, "BTC Price", &Self::format_price(price));
                }

                let (status_label, status_color) = payment_status_display(
                    &payment.status,
                    &payment.payment_type,
                    &payment.direction,
                    payment.confirmations,
                );
                ui.horizontal(|ui| {
                    ui.add_sized(
                        [90.0, 18.0],
                        egui::Label::new(RichText::new("Status").size(12.0).color(Color32::GRAY)),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(&status_label)
                                .size(12.0)
                                .color(status_color)
                                .strong(),
                        );
                    });
                });
                let threshold = required_confirmations_for_payment(
                    &payment.payment_type,
                    &payment.direction,
                );
                if threshold > 0 {
                    let conf_str = format!("{}/{}", payment.confirmations, threshold);
                    row(ui, "Confirmations", &conf_str);
                } else if payment.confirmations > 0 {
                    row(ui, "Confirmations", &payment.confirmations.to_string());
                }
                ui.add_space(2.0);

                row(ui, "Date", &Self::format_timestamp(payment.created_at));

                if let Some(ref pid) = payment.payment_id {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Payment ID").size(11.0).color(Color32::GRAY));
                    ui.label(
                        RichText::new(pid)
                            .size(10.0)
                            .color(Color32::DARK_GRAY)
                            .monospace(),
                    );
                }
                if let Some(ref cp) = payment.counterparty {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Counterparty")
                            .size(11.0)
                            .color(Color32::GRAY),
                    );
                    ui.label(
                        RichText::new(cp)
                            .size(10.0)
                            .color(Color32::DARK_GRAY)
                            .monospace(),
                    );
                }

                if let Some(ref txid) = payment.txid {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new("Transaction ID")
                            .size(11.0)
                            .color(Color32::GRAY),
                    );
                    ui.label(
                        RichText::new(txid)
                            .size(10.0)
                            .color(Color32::DARK_GRAY)
                            .monospace(),
                    );
                }
                if let Some(ref addr) = payment.address {
                    ui.add_space(4.0);
                    ui.label(RichText::new("Address").size(11.0).color(Color32::GRAY));
                    ui.label(
                        RichText::new(addr)
                            .size(10.0)
                            .color(Color32::DARK_GRAY)
                            .monospace(),
                    );
                }

                ui.add_space(10.0);
                ui.vertical_centered(|ui| {
                    if ui.button("Close").clicked() {
                        self.selected_payment = None;
                    }
                });
                ui.add_space(4.0);
            });
    }

    fn show_transfer_modal_ui(&mut self, ctx: &egui::Context) {
        egui::Window::new("Transfer")
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(Color32::WHITE)
                    .corner_radius(theme::RADIUS_LG),
            )
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.add_space(20.0);

                // Tab bar
                ui.horizontal(|ui| {
                    let tabs = [
                        (TransferTab::Send, "Send"),
                        (TransferTab::Receive, "Receive"),
                    ];
                    for (tab, label) in &tabs {
                        let is_selected = self.transfer_tab == *tab;
                        let btn = if is_selected {
                            egui::Button::new(
                                RichText::new(*label)
                                    .size(15.0)
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(theme::PRIMARY)
                            .corner_radius(theme::RADIUS_SM)
                        } else {
                            egui::Button::new(RichText::new(*label).size(15.0).color(theme::MUTED))
                                .fill(theme::SUBTLE_BG)
                                .corner_radius(theme::RADIUS_SM)
                        };
                        if ui.add(btn).clicked() {
                            self.transfer_tab = tab.clone();
                        }
                    }
                });

                ui.add_space(15.0);

                match self.transfer_tab {
                    TransferTab::Send => self.show_send_tab(ui),
                    TransferTab::Receive => self.show_receive_tab(ui, ctx),
                }

                ui.add_space(22.0);

                ui.vertical_centered(|ui| {
                    let close_btn = egui::Button::new(
                        RichText::new("Close")
                            .size(15.0)
                            .color(theme::MUTED)
                            .strong(),
                    )
                    .fill(theme::SUBTLE_BG)
                    .stroke(egui::Stroke::NONE)
                    .corner_radius(theme::RADIUS_PILL)
                    .min_size(egui::vec2(280.0, 40.0));
                    if ui.add(close_btn).clicked() {
                        self.show_transfer_modal = false;
                        self.show_lightning_receive = false;
                        self.lightning_receive_invoice.clear();
                        self.lightning_receive_qr = None;
                        self.lightning_receive_error.clear();
                        self.lightning_receive_amount.clear();
                        self.lightning_receive_amount_usd.clear();
                        self.jit_specify_amount = false;
                        self.send_error.clear();
                    }
                });

                ui.add_space(20.0);
            });
    }

    fn show_send_tab(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("To").size(12.0).color(theme::MUTED));
        ui.add_space(10.0);

        let input_edit = egui::TextEdit::multiline(&mut self.send_input)
            .hint_text("Invoice or onchain address")
            .font(egui::FontId::monospace(11.0))
            .desired_width(300.0)
            .desired_rows(3);
        ui.add(input_edit);

        ui.add_space(10.0);

        // Auto-detect indicator
        let input_lower = self.send_input.trim().to_lowercase();
        if !input_lower.is_empty() {
            let detected = if input_lower.starts_with("lnbc")
                || input_lower.starts_with("lntb")
                || input_lower.starts_with("lightning:")
            {
                "Bolt11 Invoice"
            } else if input_lower.starts_with("lno1") {
                "Bolt12 Offer"
            } else if input_lower.starts_with("bc1")
                || input_lower.starts_with("tb1")
                || input_lower.starts_with("1")
                || input_lower.starts_with("3")
                || input_lower.starts_with("bcrt1")
            {
                "Onchain Address"
            } else {
                "Unknown"
            };
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Detected:")
                        .size(11.0)
                        .color(Color32::DARK_GRAY),
                );
                let color = if detected == "Unknown" {
                    theme::DANGER
                } else {
                    theme::SUCCESS
                };
                ui.label(RichText::new(detected).size(11.0).color(color).strong());
            });
            ui.add_space(8.0);
        }

        // Show "Send all" checkbox for onchain addresses
        let is_onchain = {
            let l = self.send_input.trim().to_lowercase();
            l.starts_with("bc1")
                || l.starts_with("tb1")
                || l.starts_with("1")
                || l.starts_with("3")
                || l.starts_with("bcrt1")
        };
        let is_bolt11 = input_lower.starts_with("lnbc")
            || input_lower.starts_with("lntb")
            || input_lower.starts_with("lightning:");
        let is_bolt12 = input_lower.starts_with("lno1");

        if is_onchain {
            let price = self.stable_channel.lock().unwrap().latest_price;
            ui.add_space(6.0);

            // USD amount field
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Amount (USD):")
                        .size(12.0)
                        .color(Color32::DARK_GRAY),
                );
                let prev_usd = self.send_amount_usd.clone();
                let usd_resp = amount_field(ui, &mut self.send_amount_usd, "e.g. 10.00", 120.0);
                if usd_resp.has_focus() {
                    self.send_amount_editing = false;
                }
                if !self.send_amount_editing && self.send_amount_usd != prev_usd {
                    self.send_all = false;
                    if let Ok(usd_val) = self.send_amount_usd.trim().parse::<f64>() {
                        if price > 0.0 && usd_val >= 0.0 {
                            self.send_amount = format!("{:.8}", usd_val / price);
                        }
                    }
                }
            });

            // BTC amount field
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Amount (BTC):")
                        .size(12.0)
                        .color(Color32::DARK_GRAY),
                );
                let prev_amount = self.send_amount.clone();
                let btc_resp = amount_field(ui, &mut self.send_amount, "e.g. 0.0005", 120.0);
                if btc_resp.has_focus() {
                    self.send_amount_editing = true;
                }
                if self.send_amount_editing && self.send_amount != prev_amount {
                    self.send_all = false;
                    if let Ok(btc_val) = self.send_amount.trim().parse::<f64>() {
                        if price > 0.0 && btc_val >= 0.0 {
                            self.send_amount_usd = format!("{:.2}", btc_val * price);
                        }
                    }
                }
                let max_btn = egui::Button::new(
                    RichText::new("Max")
                        .size(12.0)
                        .color(Color32::from_rgb(79, 70, 229)),
                )
                .fill(Color32::from_rgb(238, 242, 255))
                .corner_radius(6.0);
                if ui.add(max_btn).clicked() {
                    let balances = self.node.list_balances();
                    let max_sats = if let Some(ch) = self
                        .node
                        .list_channels()
                        .iter()
                        .find(|c| c.is_channel_ready)
                    {
                        (ch.outbound_capacity_msat / 1000).max(balances.total_onchain_balance_sats)
                    } else {
                        balances.total_onchain_balance_sats
                    };
                    let max_btc = max_sats as f64 / 100_000_000.0;
                    self.send_amount = format!("{:.8}", max_btc);
                    if price > 0.0 {
                        self.send_amount_usd = format!("{:.2}", max_btc * price);
                    }
                    self.send_all = true;
                }
            });
            ui.add_space(8.0);
        }

        // Amount field for Lightning (Bolt12 always needs it; Bolt11 for variable-amount invoices)
        let needs_ln_amount = if is_bolt12 {
            true
        } else if is_bolt11 {
            let inv_str = if input_lower.starts_with("lightning:") {
                &self.send_input.trim()[10..]
            } else {
                self.send_input.trim()
            };
            Bolt11Invoice::from_str(inv_str)
                .map(|inv| inv.amount_milli_satoshis().is_none())
                .unwrap_or(false)
        } else {
            false
        };

        if needs_ln_amount {
            let price = self.stable_channel.lock().unwrap().latest_price;
            ui.add_space(4.0);

            // USD amount field
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Amount (USD):")
                        .size(12.0)
                        .color(Color32::DARK_GRAY),
                );
                let prev_usd = self.send_amount_usd.clone();
                let usd_resp = amount_field(ui, &mut self.send_amount_usd, "e.g. 10.00", 140.0);
                if usd_resp.has_focus() {
                    self.send_amount_editing = false;
                }
                if !self.send_amount_editing && self.send_amount_usd != prev_usd {
                    if let Ok(usd_val) = self.send_amount_usd.trim().parse::<f64>() {
                        if price > 0.0 && usd_val >= 0.0 {
                            self.send_amount = format!("{:.8}", usd_val / price);
                        }
                    }
                }
            });

            // BTC amount field
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Amount (BTC):")
                        .size(12.0)
                        .color(Color32::DARK_GRAY),
                );
                let prev_btc = self.send_amount.clone();
                let btc_resp = amount_field(ui, &mut self.send_amount, "e.g. 0.0005", 140.0);
                if btc_resp.has_focus() {
                    self.send_amount_editing = true;
                }
                if self.send_amount_editing && self.send_amount != prev_btc {
                    if let Ok(btc_val) = self.send_amount.trim().parse::<f64>() {
                        if price > 0.0 && btc_val >= 0.0 {
                            self.send_amount_usd = format!("{:.2}", btc_val * price);
                        }
                    }
                }
            });
            ui.add_space(8.0);
        }

        // Fee estimation
        if !input_lower.is_empty() && (is_onchain || is_bolt11 || is_bolt12) {
            if self.cached_fee_rate.is_none() {
                self.fetch_fee_rate();
            }

            let fee_text = if is_onchain {
                let vbytes: u64 = if self.send_all {
                    ESTIMATED_ONCHAIN_SEND_ALL_VBYTES
                } else {
                    ESTIMATED_ONCHAIN_SEND_VBYTES
                };
                match self.cached_fee_rate {
                    Some(rate) => {
                        let estimated_fee = rate * vbytes;
                        format!(
                            "Expected network fee: ~{} ({} sat/vB)",
                            Self::format_sats_as_btc(estimated_fee),
                            rate
                        )
                    }
                    None => "Estimating fee...".to_string(),
                }
            } else if is_bolt11 {
                // Try to parse invoice and show amount + routing fee estimate
                let invoice_str = if input_lower.starts_with("lightning:") {
                    &self.send_input.trim()[10..]
                } else {
                    self.send_input.trim()
                };
                match Bolt11Invoice::from_str(invoice_str) {
                    Ok(invoice) => {
                        if let Some(amount_msat) = invoice.amount_milli_satoshis() {
                            let amount_sats = amount_msat.saturating_add(999) / 1000;
                            let amount_btc = amount_sats as f64 / SATS_IN_BTC as f64;
                            let price = self.stable_channel.lock().unwrap().latest_price;
                            let usd_str = if price > 0.0 {
                                format!(" (${:.2})", amount_btc * price)
                            } else {
                                String::new()
                            };
                            format!(
                                "Amount: {}{}; {}",
                                Self::format_sats_as_btc(amount_sats),
                                usd_str,
                                self.lightning_fee_text(amount_sats)
                            )
                        } else {
                            if let Ok(amount_btc) = self.send_amount.trim().parse::<f64>() {
                                let amount_sats = (amount_btc * SATS_IN_BTC as f64) as u64;
                                if amount_sats > 0 {
                                    self.lightning_fee_text(amount_sats)
                                } else {
                                    "Expected fee: depends on amount".to_string()
                                }
                            } else {
                                "Expected fee: depends on amount".to_string()
                            }
                        }
                    }
                    Err(_) => String::new(),
                }
            } else {
                if let Ok(amount_btc) = self.send_amount.trim().parse::<f64>() {
                    let amount_sats = (amount_btc * SATS_IN_BTC as f64) as u64;
                    if amount_sats > 0 {
                        self.lightning_fee_text(amount_sats)
                    } else {
                        "Expected fee: depends on amount".to_string()
                    }
                } else {
                    "Expected fee: depends on amount".to_string()
                }
            };

            if !fee_text.is_empty() {
                ui.label(
                    RichText::new(&fee_text)
                        .size(11.0)
                        .color(Color32::DARK_GRAY),
                );
                ui.add_space(8.0);
            }
        }

        // Warn if funds are pending and not yet spendable
        let balances_check = self.node.list_balances();
        let has_pending = !balances_check
            .pending_balances_from_channel_closures
            .is_empty();
        let spendable = balances_check.spendable_onchain_balance_sats;
        let has_channel = self.node.list_channels().iter().any(|c| c.is_channel_ready);
        if has_pending && spendable == 0 && !has_channel {
            ui.label(
                RichText::new("Funds are pending onchain confirmation and can't be sent yet.")
                    .size(12.0)
                    .color(theme::WARNING),
            );
            ui.add_space(8.0);
        }

        ui.vertical_centered(|ui| {
            let send_btn = egui::Button::new(
                RichText::new("Send")
                    .size(14.0)
                    .color(Color32::WHITE)
                    .strong(),
            )
            .fill(theme::PRIMARY)
            .corner_radius(theme::RADIUS_MD)
            .min_size(egui::vec2(200.0, 38.0));
            if ui.add(send_btn).clicked() && self.send_unified() {
                self.show_toast("Payment pending...", "OK");
                self.show_transfer_modal = false;
            }
        });

        if !self.send_error.is_empty() {
            ui.add_space(8.0);
            ui.label(
                RichText::new(&self.send_error)
                    .size(12.0)
                    .color(theme::DANGER_HOVER),
            );
        }
    }

    fn show_receive_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let has_ready_channel = self.node.list_channels().iter().any(|c| c.is_channel_ready);

        // When no channel exists, auto-generate a variable-amount JIT invoice on open
        // unless the user has switched to the specify-amount form.
        if !has_ready_channel
            && !self.jit_specify_amount
            && self.lightning_receive_invoice.is_empty()
            && self.lightning_receive_error.is_empty()
        {
            self.generate_jit_ln_invoice(ctx, None);
        }

        // On-chain address
        ui.group(|ui| {
            ui.label(
                RichText::new("Onchain Address")
                    .strong()
                    .color(Color32::BLACK),
            );
            ui.add_space(6.0);

            if ui.button("Generate Address").clicked() {
                self.get_address();
                self.show_toast("Address ready!", "OK");
            }

            if !self.on_chain_address.is_empty() {
                ui.add_space(5.0);
                ui.label(
                    RichText::new(&self.on_chain_address)
                        .monospace()
                        .size(10.0)
                        .color(Color32::DARK_GRAY),
                );
                let copy_label = if self.is_copied("onchain_address_receive") {
                    "✓ Copied"
                } else {
                    "Copy"
                };
                if ui.small_button(copy_label).clicked() {
                    let addr = self.on_chain_address.clone();
                    self.copy_with_feedback("onchain_address_receive", addr, ui.ctx());
                }
            }
        });

        ui.add_space(10.0);

        // Bolt11 invoice
        ui.group(|ui| {
            ui.label(
                RichText::new("Lightning Invoice (Bolt11)")
                    .strong()
                    .color(Color32::BLACK),
            );
            ui.add_space(6.0);

            if self.show_lightning_receive && !self.lightning_receive_invoice.is_empty() {
                ui.vertical_centered(|ui| {
                    if !has_ready_channel {
                        ui.label(
                            RichText::new(
                                "Get your first payment over Lightning to activate your account",
                            )
                            .size(11.0)
                            .color(theme::MUTED)
                            .italics(),
                        );
                        ui.add_space(6.0);
                    }
                    if let Some(ref qr) = self.lightning_receive_qr {
                        let img = egui::Image::from_texture(qr).max_size(egui::vec2(180.0, 180.0));
                        ui.add(img);
                    }
                    if !self.lightning_receive_error.is_empty() {
                        ui.label(
                            RichText::new(&self.lightning_receive_error)
                                .size(12.0)
                                .color(theme::DANGER_HOVER),
                        );
                    }
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(
                            &self.lightning_receive_invoice
                                [..40.min(self.lightning_receive_invoice.len())],
                        )
                        .monospace()
                        .size(10.0)
                        .color(Color32::DARK_GRAY),
                    );
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        let copy_label = if self.is_copied("lightning_invoice") {
                            "✓ Copied"
                        } else {
                            "Copy Invoice"
                        };
                        if ui.button(copy_label).clicked() {
                            let invoice = self.lightning_receive_invoice.clone();
                            self.copy_with_feedback("lightning_invoice", invoice, ui.ctx());
                        }
                        if ui.button("Done").clicked() {
                            self.show_lightning_receive = false;
                            self.lightning_receive_invoice.clear();
                            self.lightning_receive_qr = None;
                            self.lightning_receive_error.clear();
                            self.jit_specify_amount = false;
                        }
                    });

                    // Small "Specify amount" toggle for JIT invoices (no channel)
                    if !has_ready_channel {
                        ui.add_space(6.0);
                        let specify_label = if self.jit_specify_amount {
                            "← Any amount"
                        } else {
                            "Specify amount →"
                        };
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new(specify_label)
                                        .size(11.0)
                                        .color(theme::IOS_BLUE),
                                )
                                .fill(Color32::TRANSPARENT)
                                .stroke(egui::Stroke::NONE),
                            )
                            .on_hover_cursor(CursorIcon::PointingHand)
                            .clicked()
                        {
                            self.jit_specify_amount = !self.jit_specify_amount;
                            // Clear invoice so the new mode generates fresh
                            self.show_lightning_receive = false;
                            self.lightning_receive_invoice.clear();
                            self.lightning_receive_qr = None;
                            self.lightning_receive_error.clear();
                            self.lightning_receive_amount.clear();
                            self.lightning_receive_amount_usd.clear();
                        }
                    }
                });
            } else if !has_ready_channel && self.jit_specify_amount {
                // JIT specify-amount form
                let price = self.btc_price;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Amount (USD):").color(Color32::DARK_GRAY));
                    let prev_usd = self.lightning_receive_amount_usd.clone();
                    let usd_resp = amount_field(
                        ui,
                        &mut self.lightning_receive_amount_usd,
                        "e.g. 10.00",
                        100.0,
                    );
                    if usd_resp.has_focus() {
                        self.lightning_receive_editing_btc = false;
                    }
                    if !self.lightning_receive_editing_btc
                        && self.lightning_receive_amount_usd != prev_usd
                    {
                        if let Ok(v) = self.lightning_receive_amount_usd.trim().parse::<f64>() {
                            if price > 0.0 {
                                self.lightning_receive_amount = format!("{:.8}", v / price);
                            }
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Amount (BTC):").color(Color32::DARK_GRAY));
                    let prev_btc = self.lightning_receive_amount.clone();
                    let btc_resp =
                        amount_field(ui, &mut self.lightning_receive_amount, "e.g. 0.0001", 100.0);
                    if btc_resp.has_focus() {
                        self.lightning_receive_editing_btc = true;
                    }
                    if self.lightning_receive_editing_btc
                        && self.lightning_receive_amount != prev_btc
                    {
                        if let Ok(v) = self.lightning_receive_amount.trim().parse::<f64>() {
                            if price > 0.0 {
                                self.lightning_receive_amount_usd = format!("{:.2}", v * price);
                            }
                        }
                    }
                });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Generate").clicked() {
                        let btc_val = self
                            .lightning_receive_amount
                            .trim()
                            .parse::<f64>()
                            .unwrap_or(0.0);
                        if btc_val <= 0.0 {
                            self.lightning_receive_error = "Please enter an amount.".to_string();
                        } else {
                            self.lightning_receive_error.clear();
                            let sats = (btc_val * 100_000_000.0) as u64;
                            self.generate_jit_ln_invoice(ctx, Some(sats));
                        }
                    }
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new("← Any amount")
                                    .size(11.0)
                                    .color(theme::IOS_BLUE),
                            )
                            .fill(Color32::TRANSPARENT)
                            .stroke(egui::Stroke::NONE),
                        )
                        .on_hover_cursor(CursorIcon::PointingHand)
                        .clicked()
                    {
                        self.jit_specify_amount = false;
                        self.lightning_receive_amount.clear();
                        self.lightning_receive_amount_usd.clear();
                        self.lightning_receive_error.clear();
                    }
                });
                if !self.lightning_receive_error.is_empty() {
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(&self.lightning_receive_error).color(theme::DANGER_HOVER),
                    );
                }
            } else {
                // Has-channel: standard fixed-amount invoice form
                let price = self.btc_price;
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Amount (USD):").color(Color32::DARK_GRAY));
                    let prev_usd = self.lightning_receive_amount_usd.clone();
                    let usd_resp = amount_field(
                        ui,
                        &mut self.lightning_receive_amount_usd,
                        "e.g. 10.00",
                        100.0,
                    );
                    if usd_resp.has_focus() {
                        self.lightning_receive_editing_btc = false;
                    }
                    if !self.lightning_receive_editing_btc
                        && self.lightning_receive_amount_usd != prev_usd
                    {
                        if let Ok(usd_val) = self.lightning_receive_amount_usd.trim().parse::<f64>()
                        {
                            if price > 0.0 && usd_val >= 0.0 {
                                self.lightning_receive_amount = format!("{:.8}", usd_val / price);
                            }
                        }
                    }
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Amount (BTC):").color(Color32::DARK_GRAY));
                    let prev_btc = self.lightning_receive_amount.clone();
                    let btc_resp =
                        amount_field(ui, &mut self.lightning_receive_amount, "e.g. 0.0001", 100.0);
                    if btc_resp.has_focus() {
                        self.lightning_receive_editing_btc = true;
                    }
                    if self.lightning_receive_editing_btc
                        && self.lightning_receive_amount != prev_btc
                    {
                        if let Ok(btc_val) = self.lightning_receive_amount.trim().parse::<f64>() {
                            if price > 0.0 && btc_val >= 0.0 {
                                self.lightning_receive_amount_usd =
                                    format!("{:.2}", btc_val * price);
                            }
                        }
                    }
                });
                ui.add_space(8.0);
                if ui.button("Generate Invoice").clicked() {
                    let amount = self.lightning_receive_amount.trim();
                    if amount.is_empty()
                        || amount == "0"
                        || amount.parse::<f64>().unwrap_or(0.0) <= 0.0
                    {
                        self.lightning_receive_error = "Please enter an amount.".to_string();
                    } else {
                        self.lightning_receive_error.clear();
                        self.generate_lightning_receive_invoice(ctx);
                    }
                }
                if !self.lightning_receive_error.is_empty() {
                    ui.add_space(5.0);
                    ui.label(
                        RichText::new(&self.lightning_receive_error).color(theme::DANGER_HOVER),
                    );
                }
            }
        });

        ui.add_space(10.0);

        // Bolt12 offer
        ui.group(|ui| {
            ui.label(
                RichText::new("Lightning Offer (Bolt12)")
                    .strong()
                    .color(Color32::BLACK),
            );
            ui.add_space(6.0);

            if !self.bolt12_offer.is_empty() {
                ui.label(
                    RichText::new(&self.bolt12_offer[..60.min(self.bolt12_offer.len())])
                        .monospace()
                        .size(10.0)
                        .color(Color32::DARK_GRAY),
                );
                ui.add_space(5.0);
                ui.horizontal(|ui| {
                    let copy_label = if self.is_copied("bolt12_offer") {
                        "✓ Copied"
                    } else {
                        "Copy Offer"
                    };
                    if ui.button(copy_label).clicked() {
                        let offer = self.bolt12_offer.clone();
                        self.copy_with_feedback("bolt12_offer", offer, ui.ctx());
                    }
                    if ui.button("Done").clicked() {
                        self.bolt12_offer.clear();
                    }
                });
            } else {
                let has_ready_channel =
                    self.node.list_channels().iter().any(|c| c.is_channel_ready);
                if !has_ready_channel {
                    ui.label(
                        RichText::new(
                            "Channel not ready — offer creation requires an active channel",
                        )
                        .size(11.0)
                        .color(theme::WARNING),
                    );
                } else {
                    ui.label(
                        RichText::new("Reusable, no amount required from sender")
                            .size(11.0)
                            .italics()
                            .color(theme::MUTED),
                    );
                    ui.add_space(6.0);
                    if ui.button("Generate Offer").clicked() {
                        match self
                            .node
                            .bolt12_payment()
                            .receive_variable_amount("Stable Channels", None)
                        {
                            Ok(offer) => {
                                self.bolt12_offer = offer.to_string();
                                self.show_toast("Offer ready!", "OK");
                            }
                            Err(e) => {
                                self.show_toast("Offer failed", "!");
                                self.status_message = format!("Bolt12 error: {}", e);
                            }
                        }
                    }
                }
            }
        });
    }

    fn show_buy_modal_ui(&mut self, ctx: &egui::Context) {
        egui::Window::new("USD → BTC")
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(Color32::WHITE)
                    .corner_radius(theme::RADIUS_LG),
            )
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.add_space(28.0);

                if self.trade_success.is_some() {
                    self.show_trade_success_screen(ui);
                } else if self.show_confirm_trade && self.pending_trade.is_some() {
                    self.show_buy_confirm_screen(ui);
                } else {
                    self.show_buy_amount_screen(ui);
                }

                ui.add_space(10.0);
            });
    }

    fn show_buy_amount_screen(&mut self, ui: &mut egui::Ui) {
        // Header
        ui.label(
            RichText::new("How much USD to convert to BTC?")
                .size(28.0)
                .color(Color32::BLACK)
                .strong(),
        );
        ui.add_space(5.0);

        // Show available USD balance (the stabilized amount)
        let available_usd_cents = {
            let sc = self.stable_channel.lock().unwrap();
            floor_usd_cents(sc.expected_usd.0)
        };
        let available_usd = available_usd_cents as f64 / 100.0;
        ui.label(
            RichText::new(format!("Available: {}", Self::format_price(available_usd)))
                .size(14.0)
                .color(Color32::DARK_GRAY),
        );
        ui.add_space(20.0);

        // Centered USD amount input — iOS-style rounded field
        ui.vertical_centered(|ui| {
            egui::Frame::new()
                .fill(Color32::from_rgb(242, 242, 247))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin {
                    left: 16,
                    right: 16,
                    top: 10,
                    bottom: 10,
                })
                .stroke(egui::Stroke::new(0.5, Color32::from_rgb(210, 210, 215)))
                .show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.trade_amount_input)
                            .frame(false)
                            .hint_text("0.00")
                            .font(egui::FontId::proportional(40.0))
                            .horizontal_align(egui::Align::Center)
                            .desired_width(228.0),
                    );
                });

            // BTC equivalent below input
            if let Some(amount_cents) = parse_trade_usd_cents(&self.trade_amount_input) {
                if amount_cents > 0 {
                    let amount = amount_cents as f64 / 100.0;
                    let net_amount = amount - Self::stable_trade_fee(amount);
                    let btc_price = get_cached_price_no_fetch();
                    if btc_price > 0.0 {
                        let btc = net_amount / btc_price;
                        ui.add_space(4.0);
                        ui.label(
                            RichText::new(format!("\u{2248} {:.8} BTC", btc))
                                .size(12.0)
                                .color(theme::MUTED),
                        );
                    }
                }
            }
        });

        if !self.trade_error.is_empty() {
            ui.add_space(5.0);
            ui.label(
                RichText::new(&self.trade_error)
                    .color(theme::DANGER_HOVER)
                    .size(12.0),
            );
        }

        ui.add_space(20.0);

        // Next button — enabled when amount is a positive number
        let has_amount = parse_trade_usd_cents(&self.trade_amount_input)
            .map(|v| v > 0)
            .unwrap_or(false);
        let btn_color = if has_amount {
            theme::PRIMARY
        } else {
            theme::BORDER
        };
        let text_color = if has_amount {
            Color32::WHITE
        } else {
            theme::DISABLED_TEXT
        };

        let mut should_process = false;
        ui.vertical_centered(|ui| {
            let next_btn =
                egui::Button::new(RichText::new("Next").size(16.0).color(text_color).strong())
                    .fill(btn_color)
                    .corner_radius(theme::RADIUS_PILL)
                    .min_size(egui::vec2(280.0, 50.0));
            if ui.add(next_btn).clicked() && has_amount {
                should_process = true;
            }
        });

        if should_process {
            if let Some(amount_cents) = parse_trade_usd_cents(&self.trade_amount_input) {
                let amount = amount_cents as f64 / 100.0;
                // Validate user has enough USD
                if amount_cents > available_usd_cents {
                    self.trade_error = format!(
                        "Insufficient balance. You have {} available.",
                        Self::format_price(available_usd)
                    );
                } else {
                    // Money movement requires a fresh, non-quarantined consensus.
                    let btc_price = get_fresh_cached_price_no_fetch();
                    if btc_price < 1.0 || !btc_price.is_finite() {
                        self.trade_error = "A fresh BTC/USD consensus is required".to_string();
                        return;
                    }
                    let fee_usd = Self::stable_trade_fee(amount);
                    let net_amount = amount - fee_usd;
                    let btc_amount = net_amount / btc_price;
                    let btc_sats = (btc_amount * SATS_IN_BTC as f64).floor() as u64;

                    self.pending_trade = Some(PendingTrade {
                        action: TradeAction::BuyBtc,
                        amount_usd: amount,
                        btc_price,
                        fee_usd,
                        btc_amount,
                        btc_sats,
                        net_amount_usd: net_amount,
                        is_full_peg: false,
                    });
                    self.show_confirm_trade = true;
                    self.trade_error.clear();
                }
            } else {
                self.trade_error = "Invalid amount".to_string();
            }
        }

        ui.add_space(8.0);

        // Disclaimer
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("Exchange rate may differ slightly at execution.")
                    .size(11.0)
                    .color(Color32::GRAY),
            );
        });

        ui.add_space(14.0);

        // Cancel button — secondary pill style, matches Close on Transfer modal.
        ui.vertical_centered(|ui| {
            let cancel_btn = egui::Button::new(
                RichText::new("Cancel")
                    .size(15.0)
                    .color(theme::MUTED)
                    .strong(),
            )
            .fill(theme::SUBTLE_BG)
            .stroke(egui::Stroke::NONE)
            .corner_radius(theme::RADIUS_PILL)
            .min_size(egui::vec2(280.0, 40.0));
            if ui.add(cancel_btn).clicked() {
                self.show_buy_modal = false;
                self.trade_amount_input.clear();
                self.trade_error.clear();
                self.pending_trade = None;
                self.show_confirm_trade = false;
                self.trade_success = None;
            }
        });
    }

    fn show_buy_confirm_screen(&mut self, ui: &mut egui::Ui) {
        let trade = self.pending_trade.as_ref().unwrap();
        let amount_usd = trade.amount_usd;
        let btc_price = trade.btc_price;
        let fee_usd = trade.fee_usd;
        let btc_amount = trade.btc_amount;
        let net_amount = trade.net_amount_usd;

        // Header
        ui.label(
            RichText::new("Review USD -> BTC")
                .size(28.0)
                .color(Color32::BLACK)
                .strong(),
        );
        ui.add_space(20.0);

        // Order summary
        egui::Frame::new()
            .fill(theme::CARD_FILL)
            .corner_radius(egui::CornerRadius::same(theme::RADIUS_MD as u8))
            .stroke(egui::Stroke::new(1.0, theme::CARD_STROKE))
            .inner_margin(egui::Margin {
                left: 16,
                right: 16,
                top: 14,
                bottom: 14,
            })
            .show(ui, |ui| {
                ui.set_min_width(260.0);

                // Amount
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Amount").color(Color32::DARK_GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("${:.2}", amount_usd))
                                .color(Color32::BLACK)
                                .strong(),
                        );
                    });
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // BTC Price
                ui.horizontal(|ui| {
                    ui.label(RichText::new("BTC Price").color(Color32::DARK_GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(Self::format_price(btc_price)).color(Color32::BLACK),
                        );
                    });
                });

                ui.add_space(8.0);

                // Stable-channel trade fee
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(Self::stable_trade_fee_label()).color(Color32::DARK_GRAY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("-{}", Self::format_price(fee_usd)))
                                .color(theme::DANGER),
                        );
                    });
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // You receive
                ui.horizontal(|ui| {
                    ui.label(RichText::new("You receive").color(Color32::DARK_GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{} BTC", Self::format_btc_spaced(btc_amount)))
                                .color(Color32::BLACK)
                                .strong(),
                        );
                    });
                });

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("").color(Color32::DARK_GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("(${:.2})", net_amount))
                                .color(Color32::GRAY)
                                .size(12.0),
                        );
                    });
                });
            });

        let confirmation_blocked = !self.trade_error.is_empty();
        if confirmation_blocked {
            ui.add_space(12.0);
            ui.label(
                RichText::new(&self.trade_error)
                    .color(theme::DANGER_HOVER)
                    .size(12.0),
            );
            ui.add_space(8.0);
        } else {
            ui.add_space(20.0);
        }

        // Confirm button
        let mut should_confirm = false;
        ui.vertical_centered(|ui| {
            let confirm_btn = egui::Button::new(
                RichText::new("Confirm Order")
                    .size(16.0)
                    .color(Color32::WHITE)
                    .strong(),
            )
            .fill(theme::IOS_BLUE)
            .corner_radius(theme::RADIUS_PILL)
            .min_size(egui::vec2(280.0, 50.0));
            if ui.add_enabled(!confirmation_blocked, confirm_btn).clicked() {
                should_confirm = true;
            }
        });
        if should_confirm {
            self.execute_buy(amount_usd, btc_price);
            if self.trade_error.is_empty() {
                self.trade_success = Some(TradeAction::BuyBtc);
                self.pending_trade = None;
                self.show_confirm_trade = false;
                self.trade_amount_input.clear();
            }
        }

        ui.add_space(10.0);

        // Back button
        ui.vertical_centered(|ui| {
            if ui
                .add(egui::Button::new(RichText::new("Back").color(Color32::GRAY)).frame(false))
                .clicked()
            {
                self.show_confirm_trade = false;
            }
        });
    }

    fn show_sell_modal_ui(&mut self, ctx: &egui::Context) {
        egui::Window::new("BTC → USD")
            .collapsible(false)
            .resizable(false)
            .title_bar(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(
                egui::Frame::window(&ctx.style())
                    .fill(Color32::WHITE)
                    .corner_radius(theme::RADIUS_LG),
            )
            .show(ctx, |ui| {
                ui.set_min_width(420.0);
                ui.add_space(28.0);

                if self.trade_success.is_some() {
                    self.show_trade_success_screen(ui);
                } else if self.show_confirm_trade && self.pending_trade.is_some() {
                    self.show_sell_confirm_screen(ui);
                } else {
                    self.show_sell_amount_screen(ui);
                }

                ui.add_space(10.0);
            });
    }

    fn maximum_sell_cents(&self, price: f64) -> u64 {
        let sc = self.stable_channel.lock().unwrap();
        self.node
            .list_channels()
            .into_iter()
            .find(|ch| ch.user_channel_id.0 == sc.user_channel_id && ch.is_channel_ready)
            .map(|ch| {
                max_sell_trade_usd_cents(
                    (ch.outbound_capacity_msat / 1000)
                        .saturating_add(ch.unspendable_punishment_reserve.unwrap_or(0)),
                    ch.outbound_capacity_msat / 1000,
                    sc.backing_sats,
                    sc.expected_usd.0,
                    price,
                )
            })
            .unwrap_or(0)
    }

    fn stabilization_limit_message(cents: u64) -> String {
        format!(
            "Maximum additional trade: ${:.2}\nKeeps a small BTC reserve in the channel.",
            cents as f64 / 100.0,
        )
    }

    fn show_sell_amount_screen(&mut self, ui: &mut egui::Ui) {
        // Header
        ui.label(
            RichText::new("How much BTC to convert to USD?")
                .size(28.0)
                .color(Color32::BLACK)
                .strong(),
        );
        ui.add_space(5.0);

        // Show the native allocation valued in USD. A price quote changes its value, not which
        // sats belong to it.
        let btc_price = get_fresh_cached_price_no_fetch();
        let native_sats = {
            let sc = self.stable_channel.lock().unwrap();
            let (_, native_sats, _) = channel_balance_split(
                sc.stable_receiver_btc.sats,
                sc.backing_sats,
                sc.expected_usd.0,
                btc_price,
            );
            native_sats
        };
        // Native BTC can be worth more than the channel's remaining stable-target capacity when
        // the current backing has drifted below its USD target. Show the largest cent-denominated
        // order that passes the same post-fee allocation check used when the order is submitted.
        let available_btc_usd_cents = self.maximum_sell_cents(btc_price);
        let available_btc_usd = available_btc_usd_cents as f64 / 100.0;
        ui.label(
            RichText::new(format!(
                "Maximum additional trade: {}",
                Self::format_price(available_btc_usd)
            ))
            .size(14.0)
            .color(Color32::DARK_GRAY),
        );
        if ui.button("Max").clicked() {
            self.trade_amount_input = format!("{:.2}", available_btc_usd);
            self.trade_error.clear();
        }
        ui.add_space(20.0);

        // Centered USD amount input — iOS-style rounded field
        ui.vertical_centered(|ui| {
            egui::Frame::new()
                .fill(Color32::from_rgb(242, 242, 247))
                .corner_radius(egui::CornerRadius::same(14))
                .inner_margin(egui::Margin {
                    left: 16,
                    right: 16,
                    top: 10,
                    bottom: 10,
                })
                .stroke(egui::Stroke::new(0.5, Color32::from_rgb(210, 210, 215)))
                .show(ui, |ui| {
                    let amount_response = ui.add(
                        egui::TextEdit::singleline(&mut self.trade_amount_input)
                            .frame(false)
                            .hint_text("0.00")
                            .font(egui::FontId::proportional(40.0))
                            .horizontal_align(egui::Align::Center)
                            .desired_width(228.0),
                    );
                    if amount_response.changed() {
                        self.trade_error.clear();
                    }
                });

            // BTC equivalent below input
            if let Some(amount_cents) = parse_trade_usd_cents(&self.trade_amount_input) {
                if amount_cents > 0 && btc_price > 0.0 {
                    let btc = amount_cents as f64 / 100.0 / btc_price;
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!("\u{2248} {:.8} BTC", btc))
                            .size(12.0)
                            .color(theme::MUTED),
                    );
                }
            }
        });

        if !self.trade_error.is_empty() {
            ui.add_space(5.0);
            ui.label(
                RichText::new(&self.trade_error)
                    .color(theme::DANGER_HOVER)
                    .size(12.0),
            );
        }

        ui.add_space(20.0);

        // Next button — enabled when amount is a positive number
        let has_amount = parse_trade_usd_cents(&self.trade_amount_input)
            .map(|v| v > 0)
            .unwrap_or(false);
        let btn_color = if has_amount {
            theme::PRIMARY
        } else {
            theme::BORDER
        };
        let text_color = if has_amount {
            Color32::WHITE
        } else {
            theme::DISABLED_TEXT
        };

        let mut should_process = false;
        ui.vertical_centered(|ui| {
            let next_btn =
                egui::Button::new(RichText::new("Next").size(16.0).color(text_color).strong())
                    .fill(btn_color)
                    .corner_radius(theme::RADIUS_PILL)
                    .min_size(egui::vec2(280.0, 50.0));
            if ui.add(next_btn).clicked() && has_amount {
                should_process = true;
            }
        });

        if should_process {
            if let Some(amount_cents) = parse_trade_usd_cents(&self.trade_amount_input) {
                let amount = amount_cents as f64 / 100.0;
                // Validate user has enough BTC to sell
                if btc_price < 1.0 || !btc_price.is_finite() {
                    self.trade_error = "A fresh BTC/USD consensus is required".to_string();
                } else if amount_cents > available_btc_usd_cents {
                    self.trade_error = Self::stabilization_limit_message(available_btc_usd_cents);
                } else {
                    // Calculate trade details
                    let fee_usd = Self::stable_trade_fee(amount);
                    let net_amount = amount - fee_usd;
                    let btc_sats = sats_for_usd_cents(amount_cents, btc_price).unwrap_or(0);
                    if btc_sats == 0 || btc_sats > native_sats {
                        self.trade_error = "Amount exceeds the available BTC sats".to_string();
                        return;
                    }
                    let btc_amount = btc_sats as f64 / SATS_IN_BTC as f64;

                    self.pending_trade = Some(PendingTrade {
                        action: TradeAction::SellBtc,
                        amount_usd: amount,
                        btc_price,
                        fee_usd,
                        btc_amount,
                        btc_sats,
                        net_amount_usd: net_amount,
                        is_full_peg: amount_cents == available_btc_usd_cents,
                    });
                    self.show_confirm_trade = true;
                    self.trade_error.clear();
                }
            } else {
                self.trade_error = "Invalid amount".to_string();
            }
        }

        ui.add_space(8.0);

        // Disclaimer
        ui.vertical_centered(|ui| {
            ui.label(
                RichText::new("Exchange rate may differ slightly at execution.")
                    .size(11.0)
                    .color(Color32::GRAY),
            );
        });

        ui.add_space(14.0);

        // Cancel button — secondary pill style, matches Close on Transfer modal.
        ui.vertical_centered(|ui| {
            let cancel_btn = egui::Button::new(
                RichText::new("Cancel")
                    .size(15.0)
                    .color(theme::MUTED)
                    .strong(),
            )
            .fill(theme::SUBTLE_BG)
            .stroke(egui::Stroke::NONE)
            .corner_radius(theme::RADIUS_PILL)
            .min_size(egui::vec2(280.0, 40.0));
            if ui.add(cancel_btn).clicked() {
                self.show_sell_modal = false;
                self.trade_amount_input.clear();
                self.trade_error.clear();
                self.pending_trade = None;
                self.show_confirm_trade = false;
                self.trade_success = None;
            }
        });
    }

    fn show_sell_confirm_screen(&mut self, ui: &mut egui::Ui) {
        let trade = self.pending_trade.as_ref().unwrap();
        let amount_usd = trade.amount_usd;
        let btc_price = trade.btc_price;
        let fee_usd = trade.fee_usd;
        let btc_amount = trade.btc_amount;
        let btc_sats = trade.btc_sats;
        let net_amount = trade.net_amount_usd;

        // Header
        ui.label(
            RichText::new("Review BTC -> USD")
                .size(28.0)
                .color(Color32::BLACK)
                .strong(),
        );
        ui.add_space(20.0);

        // Order summary
        egui::Frame::new()
            .fill(theme::CARD_FILL)
            .corner_radius(egui::CornerRadius::same(theme::RADIUS_MD as u8))
            .stroke(egui::Stroke::new(1.0, theme::CARD_STROKE))
            .inner_margin(egui::Margin {
                left: 16,
                right: 16,
                top: 14,
                bottom: 14,
            })
            .show(ui, |ui| {
                ui.set_min_width(260.0);

                // You're selling
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Converting").color(Color32::DARK_GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("{} BTC", Self::format_btc_spaced(btc_amount)))
                                .color(Color32::BLACK)
                                .strong(),
                        );
                    });
                });

                ui.add_space(4.0);

                ui.horizontal(|ui| {
                    ui.label(RichText::new("").color(Color32::DARK_GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("(${:.2})", amount_usd))
                                .color(Color32::GRAY)
                                .size(12.0),
                        );
                    });
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // BTC Price
                ui.horizontal(|ui| {
                    ui.label(RichText::new("BTC Price").color(Color32::DARK_GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(Self::format_price(btc_price)).color(Color32::BLACK),
                        );
                    });
                });

                ui.add_space(8.0);

                // Stable-channel trade fee
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(Self::stable_trade_fee_label()).color(Color32::DARK_GRAY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(format!("-{}", Self::format_price(fee_usd)))
                                .color(theme::DANGER),
                        );
                    });
                });

                ui.add_space(8.0);
                ui.separator();
                ui.add_space(8.0);

                // You receive
                ui.horizontal(|ui| {
                    ui.label(RichText::new("You receive").color(Color32::DARK_GRAY));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new(Self::format_price(net_amount))
                                .color(Color32::BLACK)
                                .strong(),
                        );
                    });
                });
            });

        let confirmation_blocked = !self.trade_error.is_empty();
        if confirmation_blocked {
            ui.add_space(12.0);
            ui.label(
                RichText::new(&self.trade_error)
                    .color(theme::DANGER_HOVER)
                    .size(12.0),
            );
            ui.add_space(8.0);
        } else {
            ui.add_space(20.0);
        }

        // Confirm button
        let mut should_confirm = false;
        ui.vertical_centered(|ui| {
            let confirm_btn = egui::Button::new(
                RichText::new("Confirm Order")
                    .size(16.0)
                    .color(Color32::WHITE)
                    .strong(),
            )
            .fill(theme::IOS_BLUE)
            .corner_radius(theme::RADIUS_PILL)
            .min_size(egui::vec2(280.0, 50.0));
            if ui.add_enabled(!confirmation_blocked, confirm_btn).clicked() {
                should_confirm = true;
            }
        });
        if should_confirm {
            self.execute_sell(amount_usd, btc_price, btc_sats);
            if self.trade_error.is_empty() {
                self.trade_success = Some(TradeAction::SellBtc);
                self.pending_trade = None;
                self.show_confirm_trade = false;
                self.trade_amount_input.clear();
            }
        }

        ui.add_space(10.0);

        // Back button
        ui.vertical_centered(|ui| {
            if ui
                .add(egui::Button::new(RichText::new("Back").color(Color32::GRAY)).frame(false))
                .clicked()
            {
                self.show_confirm_trade = false;
            }
        });
    }

    fn show_trade_success_screen(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(16.0);
            // Big green checkmark badge
            let (rect, _) = ui.allocate_exact_size(egui::vec2(80.0, 80.0), Sense::hover());
            Self::paint_check_badge(ui.painter(), rect.center(), 80.0);
            ui.add_space(20.0);
            ui.label(
                RichText::new("Order Submitted")
                    .size(24.0)
                    .color(Color32::BLACK)
                    .strong(),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new("Your order is pending confirmation.")
                    .size(13.0)
                    .color(theme::MUTED),
            );
            ui.add_space(32.0);
            let done_btn = egui::Button::new(
                RichText::new("Done")
                    .size(16.0)
                    .color(Color32::WHITE)
                    .strong(),
            )
            .fill(theme::IOS_GREEN)
            .corner_radius(theme::RADIUS_PILL)
            .min_size(egui::vec2(280.0, 50.0));
            if ui.add(done_btn).clicked() {
                self.show_buy_modal = false;
                self.show_sell_modal = false;
                self.trade_success = None;
                self.trade_amount_input.clear();
                self.trade_error.clear();
            }
        });
    }

    fn show_close_channel_popup(&mut self, ctx: &egui::Context) {
        let mut clicked_yes = false;
        let mut clicked_cancel = false;

        // Fetch fee rate if not cached
        if self.cached_fee_rate.is_none() {
            self.fetch_fee_rate();
        }

        egui::Window::new("Close channel")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .frame(egui::Frame::window(&ctx.style()).fill(Color32::WHITE).corner_radius(theme::RADIUS_LG))
                .show(ctx, |ui| {
                    ui.label(RichText::new("This will cooperatively close the channel and return your funds to your onchain wallet after confirmation.").size(12.0).color(Color32::DARK_GRAY));
                    ui.add_space(10.0);

                    // Show balance that will be received
                    let total_sats = self.node.list_balances().total_lightning_balance_sats;
                    if total_sats > 0 {
                        ui.horizontal(|ui| {
                            ui.label(RichText::new("Balance:").size(12.0).color(Color32::DARK_GRAY));
                            ui.label(RichText::new(Self::format_sats_as_btc(total_sats)).size(12.0).color(Color32::BLACK).strong());
                        });
                        ui.add_space(5.0);
                    }

                    // Show expected network fee
                    let fee_text = match self.cached_fee_rate {
                        Some(rate) => {
                            let estimated_fee = rate * ESTIMATED_CHANNEL_CLOSE_VBYTES;
                            format!(
                                "Expected network fee: ~{} ({} sat/vB)",
                                Self::format_sats_as_btc(estimated_fee),
                                rate
                            )
                        }
                        None => "Fetching fee rate...".to_string(),
                    };
                    ui.label(RichText::new(fee_text).size(12.0).color(theme::MUTED));

                    ui.add_space(15.0);
                    ui.horizontal(|ui| {
                        let yes_btn = egui::Button::new(RichText::new("Close channel").color(Color32::WHITE))
                            .fill(theme::DANGER_HOVER)
                            .corner_radius(theme::RADIUS_SM);
                        if ui.add(yes_btn).clicked() {
                            clicked_yes = true;
                        }
                        ui.add_space(8.0);
                        if ui.button("Cancel").clicked() {
                            clicked_cancel = true;
                        }
                    });
                });

        if clicked_yes {
            self.close_active_channel();
            self.confirm_close_popup = false;
            self.cached_fee_rate = None;
            self.fee_rate_receiver = None;
        } else if clicked_cancel {
            self.confirm_close_popup = false;
            self.cached_fee_rate = None;
            self.fee_rate_receiver = None;
        }
    }

    fn show_restore_wallet_modal_ui(&mut self, ctx: &egui::Context) {
        let mut do_restore = false;
        let mut do_cancel = false;

        let word_count = self
            .restore_seed_input
            .split_whitespace()
            .filter(|w| !w.is_empty())
            .count();
        let valid_count = word_count == 12 || word_count == 24;

        egui::Window::new("Restore Wallet")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .frame(egui::Frame::window(&ctx.style()).fill(Color32::WHITE).corner_radius(theme::RADIUS_LG))
            .show(ctx, |ui| {
                ui.set_min_width(320.0);

                egui::Frame::new()
                    .fill(theme::DANGER.gamma_multiply(0.08))
                    .corner_radius(egui::CornerRadius::same(8))
                    .inner_margin(egui::Margin { left: 10, right: 10, top: 8, bottom: 8 })
                    .show(ui, |ui| {
                        ui.label(RichText::new("⚠  This will replace your current wallet. Make sure you have backed up your existing seed words first.").size(12.0).color(theme::DANGER));
                    });

                ui.add_space(12.0);
                ui.label(RichText::new("Paste your 12 or 24 seed words:").size(12.0).color(Color32::BLACK));
                ui.add_space(6.0);

                egui::Frame::new()
                    .fill(Color32::from_rgb(242, 242, 247))
                    .corner_radius(egui::CornerRadius::same(10))
                    .inner_margin(egui::Margin { left: 10, right: 10, top: 8, bottom: 8 })
                    .stroke(egui::Stroke::new(0.5, Color32::from_rgb(210, 210, 215)))
                    .show(ui, |ui| {
                        ui.add(
                            egui::TextEdit::multiline(&mut self.restore_seed_input)
                                .frame(false)
                                .hint_text("word1 word2 word3 …")
                                .desired_width(300.0)
                                .desired_rows(4),
                        );
                    });

                ui.add_space(4.0);
                let count_color = if valid_count { theme::SUCCESS } else { theme::MUTED };
                ui.label(RichText::new(format!("{} words", word_count)).size(11.0).color(count_color));

                if !self.restore_error.is_empty() {
                    ui.add_space(4.0);
                    ui.label(RichText::new(&self.restore_error).size(11.0).color(theme::DANGER));
                }

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let restore_btn = egui::Button::new(RichText::new("Restore Wallet").color(Color32::WHITE).size(13.0))
                        .fill(if valid_count { theme::DANGER_HOVER } else { theme::DANGER.gamma_multiply(0.4) })
                        .corner_radius(theme::RADIUS_SM)
                        .min_size(egui::vec2(130.0, 32.0));
                    if ui.add(restore_btn).clicked() && valid_count {
                        do_restore = true;
                    }
                    ui.add_space(8.0);
                    if ui.button("Cancel").clicked() {
                        do_cancel = true;
                    }
                });
            });

        if do_cancel {
            self.show_restore_modal = false;
            self.restore_seed_input.clear();
            self.restore_error.clear();
        } else if do_restore {
            let mnemonic_str = self
                .restore_seed_input
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            match ldk_node::bip39::Mnemonic::from_str(&mnemonic_str) {
                Err(e) => {
                    self.restore_error = format!("Invalid seed phrase: {}", e);
                }
                Ok(_) => {
                    let data_dir = get_user_data_dir();
                    let _ = self.node.stop();
                    for name in [
                        "ldk_node_data.sqlite",
                        "ldk_node_data.sqlite-wal",
                        "ldk_node_data.sqlite-shm",
                    ] {
                        std::fs::remove_file(data_dir.join(name)).ok();
                    }
                    if let Err(e) = write_secret_file(&data_dir.join("seed_phrase"), &mnemonic_str)
                    {
                        self.restore_error = format!("Failed to save seed: {}", e);
                        return;
                    }
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).spawn();
                    }
                    std::process::exit(0);
                }
            }
        }
    }

    fn fetch_fee_rate(&mut self) {
        // Already cached or already fetching — nothing to do
        if self.cached_fee_rate.is_some() || self.fee_rate_receiver.is_some() {
            return;
        }

        let (tx, rx) = std::sync::mpsc::channel();
        self.fee_rate_receiver = Some(rx);

        std::thread::spawn(move || {
            let agent = stable_channels::price_feeds::bounded_agent();
            let url = format!("{}/fee-estimates", DEFAULT_CHAIN_URL);
            if let Ok(response) = agent.get(&url).call() {
                if let Ok(json) = response.into_json::<serde_json::Value>() {
                    if let Some(fee) = json.get("6").and_then(|v| v.as_f64()) {
                        let _ = tx.send(fee.round() as u64);
                    }
                }
            }
            // If anything fails, tx is dropped and try_recv returns Disconnected
        });
    }

    /// If the live quote drifted beyond the trade band from the price shown on the review
    /// screen, ask the user to review again rather than silently repricing the order (which
    /// would move a different number of sats than they consented to).
    fn quote_moved_error(displayed_btc_price: f64, live_btc_price: f64) -> Option<String> {
        if !displayed_btc_price.is_finite() || displayed_btc_price < 1.0 {
            return None; // no meaningful reviewed price to compare against
        }
        let deviation = (live_btc_price - displayed_btc_price).abs() / displayed_btc_price;
        if deviation > MAX_TRADE_QUOTE_DEVIATION_PERCENT / 100.0 {
            Some(format!(
                "Price moved (${:.2} → ${:.2}) — please review the order again.",
                displayed_btc_price, live_btc_price
            ))
        } else {
            None
        }
    }

    fn execute_buy(&mut self, amount_usd: f64, displayed_btc_price: f64) {
        self.trade_error.clear();
        let fee_usd = Self::stable_trade_fee(amount_usd);
        let net_amount = amount_usd - fee_usd;
        let btc_price = get_fresh_cached_price_no_fetch();

        let current_expected_usd = {
            let sc = self.stable_channel.lock().unwrap();
            sc.expected_usd.0
        };

        if btc_price < 1.0 || !btc_price.is_finite() {
            self.trade_error = "A fresh BTC/USD consensus is required".to_string();
            return;
        }

        if let Some(err) = Self::quote_moved_error(displayed_btc_price, btc_price) {
            self.trade_error = err;
            return;
        }

        // A zero or malformed amount previously slipped past the exceeds-balance check below
        // (0 > expected is false) and went on to prepare a no-op trade. Refuse it by name,
        // like the mobile apps do (issue #272).
        if !amount_usd.is_finite() || amount_usd <= 0.0 {
            self.trade_error = "Enter a valid amount and try again.".to_string();
            return;
        }

        // Buying BTC means reducing the stabilized USD amount
        // Subtract full amount (fee comes out of the trade)
        let remaining_usd = (current_expected_usd - amount_usd).max(0.0);
        let new_expected_usd = if remaining_usd < 0.01 {
            0.0
        } else {
            remaining_usd
        };

        if floor_usd_cents(amount_usd) > floor_usd_cents(current_expected_usd) {
            self.trade_error =
                "That is more than your stabilized balance. Reduce the amount.".to_string();
            return;
        }

        let btc_amount = if btc_price > 0.0 {
            net_amount / btc_price
        } else {
            0.0
        };
        if let Some((payment_id, backing_sats, trade_db_id)) = self.send_trade(
            new_expected_usd,
            fee_usd,
            "buy",
            btc_price,
            amount_usd,
            btc_amount,
        ) {
            self.pending_trade_payments.insert(
                payment_id,
                PendingTradePayment {
                    new_expected_usd,
                    backing_sats: Some(backing_sats),
                    trade_db_id,
                    action: "buy".to_string(),
                },
            );
            self.show_toast(
                &format!("USD → BTC order pending (${:.2})...", net_amount),
                "...",
            );
        }
    }

    fn execute_sell(
        &mut self,
        amount_usd: f64,
        displayed_btc_price: f64,
        _displayed_btc_sats: u64,
    ) {
        self.trade_error.clear();
        let fee_usd = Self::stable_trade_fee(amount_usd);
        let net_amount = amount_usd - fee_usd;
        let btc_price = get_fresh_cached_price_no_fetch();

        if btc_price < 1.0 || !btc_price.is_finite() {
            self.trade_error = "A fresh BTC/USD consensus is required".to_string();
            return;
        }

        if let Some(err) = Self::quote_moved_error(displayed_btc_price, btc_price) {
            self.trade_error = err;
            return;
        }

        let max_cents = self.maximum_sell_cents(btc_price);
        if !amount_usd.is_finite() || amount_usd <= 0.0 {
            self.trade_error = "Enter a valid amount and try again.".to_string();
            return;
        }
        if floor_usd_cents(amount_usd) > max_cents {
            self.trade_error = Self::stabilization_limit_message(max_cents);
            return;
        }

        let Some(btc_sats) = sats_for_usd_cents(floor_usd_cents(amount_usd), btc_price) else {
            self.trade_error = "The current BTC/USD quote cannot represent this amount".to_string();
            return;
        };

        let (current_expected_usd, native_sats) = {
            let sc = self.stable_channel.lock().unwrap();
            let (_, native_sats, _) = channel_balance_split(
                sc.stable_receiver_btc.sats,
                sc.backing_sats,
                sc.expected_usd.0,
                btc_price,
            );
            (sc.expected_usd.0, native_sats)
        };

        // Re-price at submission so a confirmation screen left open cannot move money using an
        // expired quote. The order remains denominated in the whole-cent USD amount the user chose.
        if btc_sats == 0 || btc_sats > native_sats {
            self.trade_error = format!("BTC balance changed ({} sats available)", native_sats);
            return;
        }

        // Selling BTC means increasing the stabilized USD amount
        // Add net amount (after fee) to stable
        let new_expected_usd = current_expected_usd + net_amount;

        let btc_amount = btc_sats as f64 / SATS_IN_BTC as f64;
        if let Some((payment_id, backing_sats, trade_db_id)) = self.send_trade(
            new_expected_usd,
            fee_usd,
            "sell",
            btc_price,
            amount_usd,
            btc_amount,
        ) {
            self.pending_trade_payments.insert(
                payment_id,
                PendingTradePayment {
                    new_expected_usd,
                    backing_sats: Some(backing_sats),
                    trade_db_id,
                    action: "sell".to_string(),
                },
            );
            self.show_toast(
                &format!("BTC → USD order pending (${:.2})...", net_amount),
                "...",
            );
        }
    }

    fn show_diagnostics_window_if_open(&mut self, ctx: &egui::Context) {
        if !self.show_diagnostics_window {
            return;
        }

        let mut is_open = self.show_diagnostics_window;
        let mut do_export = false;

        egui::Window::new("Logs & Diagnostics")
            .resizable(false)
            .collapsible(false)
            .open(&mut is_open)
            .show(ctx, |ui| {
                let icon_badge = |ui: &mut egui::Ui, symbol: &str, color: Color32| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, 4.0, color.gamma_multiply(0.12));
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        symbol,
                        egui::FontId::proportional(14.0),
                        color,
                    );
                };
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("Save app logs to a file for debugging and support.")
                            .size(12.0)
                            .color(Color32::DARK_GRAY),
                    );

                    ui.add_space(12.0);
                    let support_color = Color32::from_rgb(76, 175, 80);

                    ui.horizontal(|ui| {
                        icon_badge(ui, "📤", support_color);
                        ui.add_space(8.0);
                        if ui
                            .add(
                                egui::Button::new(
                                    RichText::new("Download logs")
                                        .size(14.0)
                                        .color(support_color),
                                )
                                .fill(Color32::TRANSPARENT)
                                .frame(false),
                            )
                            .clicked()
                        {
                            do_export = true;
                        }
                    });
                });
            });

        self.show_diagnostics_window = is_open;
        if do_export {
            if export_logs_to_zip() {
                self.show_toast("Exported to Downloads!", "✅");
            } else {
                self.show_toast("Export failed", "❌");
            }
        }
    }

    fn show_log_window_if_open(&mut self, ctx: &egui::Context) {
        if !self.show_log_window {
            return;
        }

        if self.log_last_read.elapsed() > Duration::from_millis(500) {
            self.log_contents = std::fs::read_to_string(&self.audit_log_path)
                .unwrap_or_else(|_| "Log file not found.".to_string());
            self.log_last_read = std::time::Instant::now();
        }

        egui::Window::new("Audit Log")
            .resizable(true)
            .vscroll(true)
            .open(&mut self.show_log_window)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    ui.add(
                        egui::TextEdit::multiline(&mut self.log_contents)
                            .font(egui::TextStyle::Monospace)
                            .code_editor()
                            .desired_rows(20)
                            .lock_focus(true)
                            .desired_width(f32::INFINITY)
                            .interactive(false),
                    );
                });
            });
    }

    fn start_backup(&mut self) {
        if self.backup_receiver.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        self.backup_receiver = Some(rx);
        std::thread::spawn(move || {
            let _ = tx.send(Self::create_backup());
        });
    }

    /// Create a backup zip of the data directory and save to Downloads.
    /// This performs blocking I/O and must only be called from a worker thread.
    fn create_backup() -> Result<String, String> {
        let data_dir = get_user_data_dir();

        let downloads_dir =
            dirs::download_dir().ok_or_else(|| "Could not find Downloads folder".to_string())?;

        Self::create_backup_archive(&data_dir, &downloads_dir)
    }

    fn create_backup_archive(data_dir: &Path, output_dir: &Path) -> Result<String, String> {
        std::fs::create_dir_all(output_dir)
            .map_err(|e| format!("Failed to create backup directory: {}", e))?;
        let snapshot_dir = BackupSnapshotDir::create()?;

        // Build under a non-zip name and publish only after every snapshot verifies.
        let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S_%3f");
        let backup_filename = format!("stable_channels_backup_{}.zip", timestamp);
        let backup_path = output_dir.join(&backup_filename);
        let partial_path = output_dir.join(format!(
            ".{}.{}.partial",
            backup_filename,
            std::process::id()
        ));

        let archive_result = (|| -> Result<(), String> {
            let mut file_options = OpenOptions::new();
            file_options.write(true).create_new(true);
            #[cfg(unix)]
            file_options.mode(0o600);
            let file = file_options
                .open(&partial_path)
                .map_err(|e| format!("Failed to create backup file: {}", e))?;
            let mut zip = zip::ZipWriter::new(file);

            let options = zip::write::FileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);

            // SQLite databases are snapshotted into a private temporary directory.
            // Their live WAL/journal files must never be copied independently.
            let mut snapshot_index = 0u64;
            Self::add_dir_to_zip(
                &mut zip,
                data_dir,
                data_dir,
                snapshot_dir.path(),
                &mut snapshot_index,
                &options,
            )?;

            zip.finish()
                .map_err(|e| format!("Failed to finalize zip: {}", e))?;
            Ok(())
        })();

        if let Err(e) = archive_result {
            let _ = std::fs::remove_file(&partial_path);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&partial_path, &backup_path) {
            let _ = std::fs::remove_file(&partial_path);
            return Err(format!("Failed to publish backup file: {}", e));
        }

        Ok(backup_path.to_string_lossy().to_string())
    }

    fn add_dir_to_zip(
        zip: &mut zip::ZipWriter<File>,
        dir: &Path,
        base: &Path,
        snapshot_dir: &Path,
        snapshot_index: &mut u64,
        options: &zip::write::FileOptions,
    ) -> Result<(), String> {
        if !dir.exists() {
            return Ok(());
        }

        let entries =
            std::fs::read_dir(dir).map_err(|e| format!("Failed to read directory: {}", e))?;

        for entry in entries {
            let entry = entry.map_err(|e| format!("Failed to read entry: {}", e))?;
            let path = entry.path();
            let name = path
                .strip_prefix(base)
                .map_err(|e| format!("Failed to strip prefix: {}", e))?
                .to_string_lossy()
                .to_string();

            if path.is_dir() {
                // Add directory entry
                zip.add_directory(&name, *options)
                    .map_err(|e| format!("Failed to add directory: {}", e))?;
                // Recursively add contents
                Self::add_dir_to_zip(zip, &path, base, snapshot_dir, snapshot_index, options)?;
            } else if is_sqlite_sidecar(&path) {
                continue;
            } else {
                let snapshot_path;
                let archive_source = if is_sqlite_database(&path) {
                    snapshot_path =
                        snapshot_dir.join(format!("database-snapshot-{}.sqlite", *snapshot_index));
                    *snapshot_index += 1;
                    snapshot_sqlite_database(&path, &snapshot_path)?;
                    snapshot_path.as_path()
                } else {
                    path.as_path()
                };

                // Add file
                zip.start_file(&name, *options)
                    .map_err(|e| format!("Failed to start file: {}", e))?;

                let mut file = File::open(archive_source)
                    .map_err(|e| format!("Failed to open {} for backup: {}", path.display(), e))?;
                std::io::copy(&mut file, zip)
                    .map_err(|e| format!("Failed to archive {}: {}", path.display(), e))?;
            }
        }

        Ok(())
    }
}

impl App for UserApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut Frame) {
        // Set light/white background
        let mut visuals = egui::Visuals::light();
        visuals.window_fill = egui::Color32::WHITE;
        visuals.panel_fill = egui::Color32::WHITE;
        visuals.widgets.noninteractive.bg_fill = egui::Color32::WHITE;
        ctx.set_visuals(visuals);

        self.process_events();

        // Poll backup worker without blocking rendering.
        if let Some(rx) = self.backup_receiver.take() {
            match rx.try_recv() {
                Ok(Ok(path)) => {
                    self.status_message = format!("Backup saved to {}", path);
                    self.show_toast("Backup saved!", "OK");
                }
                Ok(Err(e)) => {
                    self.status_message = format!("Backup failed: {}", e);
                    self.show_toast("Backup failed", "!");
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    self.backup_receiver = Some(rx);
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.status_message = "Backup worker stopped unexpectedly".to_string();
                    self.show_toast("Backup failed", "!");
                }
            }
        }

        // Poll background fee rate fetch
        if let Some(ref rx) = self.fee_rate_receiver {
            match rx.try_recv() {
                Ok(rate) => {
                    self.cached_fee_rate = Some(rate);
                    self.fee_rate_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    // Thread finished without sending (fetch failed)
                    self.fee_rate_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {} // Still fetching
            }
        }

        // Poll background daily prices fetch
        if let Some(ref rx) = self.daily_prices_receiver {
            match rx.try_recv() {
                Ok(true) => {
                    self.load_chart_data();
                    self.daily_prices_receiver = None;
                }
                Ok(false) => {
                    // Fetch failed
                    self.daily_prices_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.daily_prices_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {} // Still fetching
            }
        }

        // Poll background historical/intraday backfill; refresh the chart when it lands.
        if let Some(ref rx) = self.historical_backfill_receiver {
            match rx.try_recv() {
                Ok(_) => {
                    self.load_chart_data();
                    self.historical_backfill_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.historical_backfill_receiver = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }

        // Apply a deferred splice-out deduction once its esplora lookup completes.
        self.poll_pending_splice_deduction();

        self.show_onboarding = false;

        self.start_background_if_needed();

        if self.balance_last_update.elapsed() >= Duration::from_secs(2) {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                .min(i64::MAX as u64) as i64;
            let _ = self.db.mark_unresolved_trades_unknown(now);
            self.update_balances();
            self.balance_last_update = std::time::Instant::now();
        }

        // Auto-refresh 1D chart data every 30s so new price points appear in real-time
        if self.chart_period == ChartPeriod::Day1
            && self.chart_last_update.elapsed() >= Duration::from_secs(30)
        {
            self.load_chart_data();
        }

        // Update daily price data periodically (rate-limited internally)
        self.update_daily_prices();

        // Handle trigger_fund_wallet flag from "Fund Your Wallet" button
        if self.trigger_fund_wallet {
            self.trigger_fund_wallet = false;
            let has_channel = self.node.list_channels().iter().any(|c| c.is_channel_ready);
            if has_channel {
                // Channel exists — show onchain deposit address (auto-splice handles the rest)
                self.fund_tab = FundTab::Onchain;
                if self.on_chain_address.is_empty() {
                    self.get_address();
                }
                if self.onchain_qr_texture.is_none() && !self.on_chain_address.is_empty() {
                    self.onchain_qr_texture =
                        Self::generate_qr_texture(&self.on_chain_address, ctx, "onchain_qr");
                }
                self.waiting_for_payment = true;
            } else {
                // No channel — JIT invoice to open one
                println!("[DEBUG] Fund wallet triggered, calling get_jit_invoice");
                self.status_message = "Getting JIT channel invoice...".to_string();
                self.get_jit_invoice(ctx, None);
            }
        }

        // Show the appropriate base screen
        if self.show_onboarding {
            self.show_onboarding_screen(ctx);
        } else if self.is_syncing {
            self.show_syncing_screen(ctx);
        } else {
            self.show_main_screen(ctx);
        }

        // Modals - show on top of any screen
        if self.show_transfer_modal {
            self.show_transfer_modal_ui(ctx);
            if self.check_click_outside_modal(ctx) {
                self.show_transfer_modal = false;
            }
        }
        if self.show_buy_modal {
            self.show_buy_modal_ui(ctx);
            if self.check_click_outside_modal(ctx) {
                self.show_buy_modal = false;
                self.show_confirm_trade = false;
                self.pending_trade = None;
                self.trade_amount_input.clear();
                self.trade_error.clear();
            }
        }
        if self.show_sell_modal {
            self.show_sell_modal_ui(ctx);
            if self.check_click_outside_modal(ctx) {
                self.show_sell_modal = false;
                self.show_confirm_trade = false;
                self.pending_trade = None;
                self.trade_amount_input.clear();
                self.trade_error.clear();
            }
        }

        if self.show_restore_modal {
            self.show_restore_wallet_modal_ui(ctx);
        }

        // Detail modals for history rows
        if self.selected_trade.is_some() {
            self.show_trade_detail_modal(ctx);
            if self.check_click_outside_modal(ctx) {
                self.selected_trade = None;
            }
        }
        if self.selected_payment.is_some() {
            self.show_payment_detail_modal(ctx);
            if self.check_click_outside_modal(ctx) {
                self.selected_payment = None;
            }
        }

        // Show payment modal on top if waiting for payment
        if self.waiting_for_payment {
            self.show_waiting_for_payment_modal(ctx);
        }
        // Show JIT receive choice modal on top when triggered
        if self.jit_choice_open {
            self.show_jit_choice_modal(ctx);
        }
        self.show_log_window_if_open(ctx);
        self.show_diagnostics_window_if_open(ctx);

        // Render toast notifications on top
        self.render_toasts(ctx);

        // Keep the fast cadence only while something animates or polls for
        // completion; when idle, 1s is enough (prices refresh every few
        // seconds, and input events trigger immediate repaints regardless).
        let needs_fast_repaint = self.is_syncing
            || self.waiting_for_payment
            || self.jit_choice_open
            || self.show_transfer_modal
            || self.show_buy_modal
            || self.show_sell_modal
            || self.show_restore_modal
            || !self.toasts.is_empty();
        let idle_cadence = if needs_fast_repaint {
            Duration::from_millis(100)
        } else {
            Duration::from_secs(1)
        };
        ctx.request_repaint_after(idle_cadence);
    }
}

pub fn run() {
    println!("Starting User Interface...");
    // Load app icon from embedded PNG and apply a macOS-style rounded-corner
    // (squircle-ish) mask so it sits in the dock like Chrome / Telegram /
    // Android Studio instead of as a hard-cornered square.
    let icon_data = {
        let icon_bytes = include_bytes!("../photos/sc-icon-egui.png");
        let img = image::load_from_memory(icon_bytes).expect("Failed to load icon");
        let mut rgba = img.into_rgba8();
        let (w, h) = rgba.dimensions();

        // macOS dock icon corner radius is roughly 22.5% of the icon edge.
        let radius = (w.min(h) as f32 * 0.225) as i32;
        let r2 = (radius as f32) * (radius as f32);
        let wi = w as i32;
        let hi = h as i32;

        for y in 0..hi {
            for x in 0..wi {
                // Distance from the corresponding rounded-corner center, if
                // the pixel falls inside one of the four corner regions.
                let dx_left = (radius - x) as f32;
                let dx_right = (x - (wi - 1 - radius)) as f32;
                let dy_top = (radius - y) as f32;
                let dy_bottom = (y - (hi - 1 - radius)) as f32;

                let in_corner_dist2 = if x < radius && y < radius {
                    Some(dx_left * dx_left + dy_top * dy_top)
                } else if x > wi - 1 - radius && y < radius {
                    Some(dx_right * dx_right + dy_top * dy_top)
                } else if x < radius && y > hi - 1 - radius {
                    Some(dx_left * dx_left + dy_bottom * dy_bottom)
                } else if x > wi - 1 - radius && y > hi - 1 - radius {
                    Some(dx_right * dx_right + dy_bottom * dy_bottom)
                } else {
                    None
                };

                if let Some(d2) = in_corner_dist2 {
                    let dist = d2.sqrt();
                    // 1-pixel anti-aliased edge: full alpha inside the radius,
                    // fades to 0 at the boundary.
                    let edge_factor = (radius as f32 + 0.5 - dist).clamp(0.0, 1.0);
                    let px = rgba.get_pixel_mut(x as u32, y as u32);
                    px[3] = (px[3] as f32 * edge_factor) as u8;
                }
                // Silence the unused-variable warning for r2 (we keep it as a
                // documentation aid for the corner-radius check geometry).
                let _ = r2;
            }
        }

        egui::IconData {
            rgba: rgba.into_raw(),
            width: w,
            height: h,
        }
    };

    let native_options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            // Slightly wider than a phone, short enough that the whole home
            // tab fits comfortably on a typical laptop screen.
            .with_inner_size([500.0, 820.0])
            .with_min_inner_size([460.0, 600.0])
            .with_decorations(true)
            .with_transparent(false)
            .with_icon(std::sync::Arc::new(icon_data)),
        ..Default::default()
    };

    let app_result = UserApp::new();
    match app_result {
        Ok(app) => {
            eframe::run_native(
                "Stable Channels Wallet",
                native_options,
                Box::new(|cc| {
                    // Custom font: Inter, embedded in the binary. A cwd-relative
                    // fs::read breaks in release bundles (Finder launches with "/"
                    // as cwd), silently falling back to fonts that lack the ↑ ↓ →
                    // glyphs the action buttons use.
                    let mut fonts = egui::FontDefinitions::default();
                    fonts.font_data.insert(
                        "inter".to_owned(),
                        std::sync::Arc::new(egui::FontData::from_static(include_bytes!(
                            "../assets/fonts/Inter-Regular.ttf"
                        ))),
                    );
                    if let Some(prop) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
                        prop.insert(0, "inter".to_owned());
                    }
                    cc.egui_ctx.set_fonts(fonts);

                    // Visuals: light theme with themed surfaces + subtle hover/active
                    // backgrounds. Filled-button color overrides still win; this just
                    // makes default-styled controls look more polished.
                    let mut visuals = egui::Visuals::light();
                    visuals.window_fill = theme::SURFACE;
                    visuals.panel_fill = theme::SURFACE;
                    // Global rounding — all windows, popups, groups get rounder corners
                    visuals.window_corner_radius = egui::CornerRadius::same(theme::RADIUS_LG as u8);
                    // Groups: soft fill + nearly invisible border instead of the hard gray box
                    visuals.widgets.noninteractive.bg_fill = theme::CARD_FILL;
                    visuals.widgets.noninteractive.bg_stroke =
                        egui::Stroke::new(1.0, theme::CARD_STROKE);
                    visuals.widgets.noninteractive.corner_radius =
                        egui::CornerRadius::same(theme::RADIUS_MD as u8);
                    visuals.widgets.inactive.bg_fill = theme::SUBTLE_BG;
                    visuals.widgets.inactive.weak_bg_fill = theme::SUBTLE_BG;
                    visuals.widgets.inactive.corner_radius =
                        egui::CornerRadius::same(theme::RADIUS_MD as u8);
                    visuals.widgets.hovered.bg_fill = theme::SELECTED_BG;
                    visuals.widgets.hovered.weak_bg_fill = theme::SELECTED_BG;
                    visuals.widgets.hovered.corner_radius =
                        egui::CornerRadius::same(theme::RADIUS_MD as u8);
                    visuals.widgets.active.bg_fill = theme::BORDER;
                    visuals.widgets.active.weak_bg_fill = theme::BORDER;
                    visuals.widgets.active.corner_radius =
                        egui::CornerRadius::same(theme::RADIUS_MD as u8);
                    visuals.widgets.open.corner_radius =
                        egui::CornerRadius::same(theme::RADIUS_MD as u8);
                    visuals.selection.bg_fill = theme::PRIMARY;
                    visuals.selection.stroke.color = theme::TEXT_ON_PRIMARY;
                    // Soften popup shadow
                    visuals.popup_shadow = egui::epaint::Shadow {
                        offset: [0, 4],
                        blur: 20,
                        spread: 0,
                        color: Color32::from_black_alpha(28),
                    };
                    visuals.window_shadow = egui::epaint::Shadow {
                        offset: [0, 8],
                        blur: 32,
                        spread: 0,
                        color: Color32::from_black_alpha(32),
                    };
                    cc.egui_ctx.set_visuals(visuals);

                    // Tighten the default spacing for a more refined feel.
                    let mut style = (*cc.egui_ctx.style()).clone();
                    style.spacing.item_spacing = egui::vec2(8.0, 6.0);
                    style.spacing.button_padding = egui::vec2(10.0, 6.0);
                    cc.egui_ctx.set_style(style);

                    Ok(Box::new(app))
                }),
            )
            .unwrap();
        }
        Err(e) => {
            eprintln!("Failed to initialize app: {}", e);
            std::process::exit(1);
        }
    }
}

/// A history row's USD value and price, only at a fresh price; the price loop fills an unpriced row at the next one.
fn history_valuation(amount_msat: u64) -> (Option<f64>, Option<f64>) {
    valuation_at_price(amount_msat, get_fresh_cached_price_no_fetch())
}

fn valuation_at_price(amount_msat: u64, price: f64) -> (Option<f64>, Option<f64>) {
    if !(price > 0.0 && price.is_finite()) {
        return (None, None);
    }
    (Some(amount_msat as f64 / 1000.0 / SATS_IN_BTC as f64 * price), Some(price))
}

/// How long a balance rise no txid explains waits before it is recorded as one anonymous deposit.
const ANONYMOUS_DEPOSIT_GRACE_SECS: u64 = 3 * BALANCE_UPDATE_INTERVAL_SECS;

/// One loop tick's call on a balance rise no txid explains: its wait starts at the first tick that sees it and is counted in time, not ticks, since the loop ticks faster while its first price waits to be confirmed.
fn record_unexplained_deposit_now(
    unexplained_since: &mut Option<std::time::Instant>,
    now: std::time::Instant,
) -> bool {
    let since = *unexplained_since.get_or_insert(now);
    now.saturating_duration_since(since) >= Duration::from_secs(ANONYMOUS_DEPOSIT_GRACE_SECS)
}

/// Parse a user-entered USD trade amount into its exact cent representation. Trades are quoted
/// and validated in cents, so values with more than two decimal places are intentionally rejected.
fn parse_trade_usd_cents(input: &str) -> Option<u64> {
    let cleaned: String = input
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '$' && *c != ',' && *c != '_')
        .collect();
    if cleaned.is_empty() {
        return None;
    }

    let mut parts = cleaned.split('.');
    let whole = parts.next()?;
    let fraction = parts.next().unwrap_or("");
    if parts.next().is_some()
        || fraction.len() > 2
        || (!whole.is_empty() && !whole.bytes().all(|b| b.is_ascii_digit()))
        || (!fraction.is_empty() && !fraction.bytes().all(|b| b.is_ascii_digit()))
        || (whole.is_empty() && fraction.is_empty())
    {
        return None;
    }

    let whole_cents = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().ok()?.checked_mul(100)?
    };
    let fraction_cents = match fraction.len() {
        0 => 0,
        1 => fraction.parse::<u64>().ok()?.checked_mul(10)?,
        2 => fraction.parse::<u64>().ok()?,
        _ => return None,
    };
    whole_cents.checked_add(fraction_cents)
}

/// Return only whole spendable cents. A hard maximum must be rounded down, never up like a
/// presentation-only currency value.
fn floor_usd_cents(usd: f64) -> u64 {
    if !usd.is_finite() || usd <= 0.0 {
        return 0;
    }
    let cents = usd * 100.0;
    if cents >= u64::MAX as f64 {
        u64::MAX
    } else {
        (cents + 1e-9).floor() as u64
    }
}

/// Sats required to cover an exact cent-denominated USD amount at a fixed quote. Round up so the
/// order can never claim more USD than the selected sats are worth.
fn sats_for_usd_cents(cents: u64, price: f64) -> Option<u64> {
    if cents == 0 || !price.is_finite() || price <= 0.0 {
        return None;
    }
    let sats = cents as f64 / 100.0 / price * SATS_IN_BTC as f64;
    if !sats.is_finite() || sats > u64::MAX as f64 {
        None
    } else {
        Some(sats.ceil() as u64)
    }
}

/// Split the live channel using its persisted sat allocation. Price values the native bucket but
/// never moves sats between buckets; stable + native therefore always equals the live balance.
fn channel_balance_split(
    lightning_sats: u64,
    backing_sats: u64,
    expected_usd: f64,
    price: f64,
) -> (u64, u64, f64) {
    let normalized_backing =
        stable::normalize_backing_sats(lightning_sats, backing_sats, expected_usd, price);
    let stable_sats = normalized_backing.min(lightning_sats);
    let native_sats = lightning_sats.saturating_sub(stable_sats);
    let native_usd = if price > 0.0 {
        native_sats as f64 / 100_000_000.0 * price
    } else {
        0.0
    };
    (stable_sats, native_sats, native_usd)
}

/// During a zero-conf splice-in, LDK can expose the increased channel value before its on-chain
/// wallet has removed the spent input. Subtract only that known overlap, and only after channel
/// promotion; before promotion both balances are still independent and must both be counted.
fn splice_in_overlap_sats(
    pending: Option<&PendingSplice>,
    current_channel_value_sats: u64,
    current_onchain_sats: u64,
) -> u64 {
    let Some(pending) = pending.filter(|pending| pending.direction == "in") else {
        return 0;
    };
    if current_channel_value_sats > pending.channel_value_sats_at_start
        && current_onchain_sats >= pending.onchain_sats_at_start
    {
        pending.onchain_sats_at_start
    } else {
        0
    }
}

fn collapse_double_paste(input: String) -> String {
    let len = input.len();
    let midpoint = len / 2;
    if len > 60 && len.is_multiple_of(2) && input.is_char_boundary(midpoint) {
        let (first, second) = input.split_at(midpoint);
        if first == second {
            return first.to_string();
        }
    }
    input
}

fn is_sqlite_database(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "db" | "sqlite" | "sqlite3"
            )
        })
        .unwrap_or(false)
}

fn is_sqlite_sidecar(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| {
            let name = name.to_ascii_lowercase();
            name.ends_with("-wal") || name.ends_with("-shm") || name.ends_with("-journal")
        })
        .unwrap_or(false)
}

fn snapshot_sqlite_database(source: &Path, destination: &Path) -> Result<(), String> {
    let source_conn =
        rusqlite::Connection::open_with_flags(source, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(|e| format!("Failed to open SQLite database {}: {}", source.display(), e))?;
    source_conn
        .busy_timeout(Duration::from_secs(15))
        .map_err(|e| format!("Failed to configure SQLite backup timeout: {}", e))?;

    let destination_string = destination.to_string_lossy().into_owned();
    source_conn
        .execute("VACUUM INTO ?1", rusqlite::params![destination_string])
        .map_err(|e| {
            format!(
                "Failed to create consistent snapshot of {}: {}",
                source.display(),
                e
            )
        })?;

    let snapshot_conn = rusqlite::Connection::open_with_flags(
        destination,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .map_err(|e| format!("Failed to open SQLite snapshot for verification: {}", e))?;
    let integrity: String = snapshot_conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(|e| format!("Failed to verify SQLite snapshot: {}", e))?;
    if integrity != "ok" {
        return Err(format!(
            "SQLite snapshot of {} failed integrity check: {}",
            source.display(),
            integrity
        ));
    }

    Ok(())
}

fn parse_incoming_sync(payload: &serde_json::Value) -> Option<IncomingSync> {
    if payload.get("type").and_then(|value| value.as_str()) != Some(SYNC_MESSAGE_TYPE) {
        return None;
    }
    let channel_id = payload.get("channel_id")?.as_str()?;
    if !stable_channels::trade::is_channel_id(channel_id) {
        return None;
    }
    let channel_id = channel_id.to_string();
    let expected_usd = stable::normalize_trade_expected_usd(payload.get("expected_usd")?.as_f64()?);
    let backing_sats = payload.get("backing_sats")?.as_u64()?;
    let sync_version = payload.get("sync_version")?.as_u64()?;
    if !expected_usd.is_finite()
        || expected_usd < 0.0
        || sync_version == 0
        || sync_version > i64::MAX as u64
        || backing_sats > i64::MAX as u64
    {
        return None;
    }
    let correlation = match (
        payload.get("trade_id"),
        payload.get("trade_payment_id"),
        payload.get("request_hash"),
    ) {
        (None, None, None) => None,
        (Some(trade_id), Some(payment_id), Some(request_hash)) => {
            let trade_id = trade_id.as_str()?;
            let payment_id = payment_id.as_str()?;
            let request_hash = request_hash.as_str()?;
            if !stable_channels::trade::is_trade_id(trade_id)
                || !stable_channels::trade::is_payment_id(payment_id)
                || !stable_channels::trade::is_request_hash(request_hash)
            {
                return None;
            }
            Some((
                trade_id.to_string(),
                payment_id.to_string(),
                request_hash.to_string(),
            ))
        }
        _ => return None,
    };
    let (trade_id, trade_payment_id, request_hash) = correlation
        .map(|(trade_id, payment_id, request_hash)| {
            (Some(trade_id), Some(payment_id), Some(request_hash))
        })
        .unwrap_or((None, None, None));
    Some(IncomingSync {
        channel_id,
        expected_usd,
        backing_sats,
        sync_version,
        trade_id,
        trade_payment_id,
        request_hash,
    })
}

fn parse_trade_rejection(payload: &str) -> Option<stable_channels::trade::TradeRejectedV1> {
    let rejection: stable_channels::trade::TradeRejectedV1 = serde_json::from_str(payload).ok()?;
    if rejection.kind != TRADE_REJECTED_MESSAGE_TYPE
        || !stable_channels::trade::is_channel_id(&rejection.channel_id)
        || !stable_channels::trade::is_trade_id(&rejection.trade_id)
        || !stable_channels::trade::is_payment_id(&rejection.trade_payment_id)
        || !stable_channels::trade::is_request_hash(&rejection.request_hash)
        || rejection.decided_at > i64::MAX as u64
    {
        return None;
    }
    Some(rejection)
}

fn trade_reduction_exhausts_backing(
    current_backing_sats: u64,
    current_expected_usd: f64,
    new_expected_usd: f64,
    current_price: f64,
) -> bool {
    if new_expected_usd >= current_expected_usd || new_expected_usd == 0.0 {
        return false;
    }
    let current_target = current_expected_usd / current_price * SATS_IN_BTC as f64;
    let new_target = new_expected_usd / current_price * SATS_IN_BTC as f64;
    if !current_target.is_finite()
        || !new_target.is_finite()
        || current_target >= u64::MAX as f64
        || new_target >= u64::MAX as f64
    {
        return false;
    }
    let reduction = (current_target.floor() as u64).saturating_sub(new_target.floor() as u64);
    reduction >= current_backing_sats
}

/// Calculate the allocation the wallet must persist before it sends the trade fee.
fn local_trade_backing_sats(
    live_receiver_sats: u64,
    fee_sats: u64,
    current_backing_sats: u64,
    current_expected_usd: f64,
    new_expected_usd: f64,
    current_price: f64,
) -> Result<(u64, u64), LocalTradeAllocationError> {
    let new_expected_usd = stable::normalize_trade_expected_usd(new_expected_usd);
    if !current_expected_usd.is_finite()
        || current_expected_usd < 0.0
        || !new_expected_usd.is_finite()
        || new_expected_usd < 0.0
        || !current_price.is_finite()
        || current_price <= 0.0
    {
        return Err(LocalTradeAllocationError::InvalidValues);
    }
    let post_fee_receiver_sats = live_receiver_sats
        .checked_sub(fee_sats)
        .ok_or(LocalTradeAllocationError::FeeExceedsBalance)?;
    let receiver_usd = post_fee_receiver_sats as f64 / SATS_IN_BTC as f64 * current_price;
    if new_expected_usd > receiver_usd {
        return Err(LocalTradeAllocationError::TargetExceedsCapacity);
    }
    let backing_sats = stable::trade_backing_after_delta(
        post_fee_receiver_sats,
        current_backing_sats,
        current_expected_usd,
        new_expected_usd,
        current_price,
    )
    .ok_or(
        if new_expected_usd == 0.0
            || trade_reduction_exhausts_backing(
                current_backing_sats,
                current_expected_usd,
                new_expected_usd,
                current_price,
            )
        {
            LocalTradeAllocationError::SettlementRequired
        } else {
            LocalTradeAllocationError::UnsafeAllocation
        },
    )?;
    Ok((post_fee_receiver_sats, backing_sats))
}

/// Largest whole-cent BTC-to-USD order that fits both the native sat allocation and the wallet's
/// post-fee channel allocation. The predicate is monotonic for an increasing stable target, so a
/// binary search keeps this cheap even for large channels.
fn max_sell_trade_usd_cents(
    live_receiver_sats: u64,
    spendable_sats: u64,
    current_backing_sats: u64,
    current_expected_usd: f64,
    current_price: f64,
) -> u64 {
    stable_channels::stabilization::SellSnapshot {
        receiver_sats: live_receiver_sats,
        spendable_sats,
        backing_sats: current_backing_sats,
        expected_usd: current_expected_usd,
        price: current_price,
    }
    .max_order_cents()
}

/// Derive the allocation this wallet will commit for an authenticated sync. The peer's
/// `backing_sats` is intentionally not an input: a pending trade uses the allocation this wallet
/// stored when it created the trade; other syncs preserve the wallet's existing allocation
/// (unchanged target) or shift it by the target delta valued at the wallet's own price. The full
/// position is never repriced, so accrued-but-unsettled stability drift survives a sync. The one
/// exception is the zero boundary: there the peer's signed backing is taken as an upper bound, so
/// a wallet that still holds a pre-exit allocation converges to an LSP that already booked the
/// close instead of paying the whole position away as phantom surplus. If an authenticated,
/// uncorrelated sync lands just outside the wallet's local capacity, reconcile it to the live
/// balance instead of consuming the event while leaving the expected target stale.
fn local_sync_backing_sats(
    sync: &IncomingSync,
    live_receiver_sats: u64,
    current_price: f64,
    current_expected_usd: f64,
    current_backing_sats: u64,
    pending_trade: Option<&db::PendingTradeRow>,
) -> Result<u64, &'static str> {
    let expected_usd = stable::normalize_trade_expected_usd(sync.expected_usd);
    if let Some(stored_backing) = pending_trade.and_then(|trade| trade.new_backing_sats) {
        return if stored_backing <= live_receiver_sats {
            Ok(stored_backing)
        } else {
            Err("stored trade allocation exceeds the live balance")
        };
    }
    if expected_usd == 0.0 {
        return Ok(current_backing_sats
            .min(sync.backing_sats)
            .min(live_receiver_sats));
    }
    let target_delta_usd = expected_usd - current_expected_usd;
    if current_backing_sats > 0 && target_delta_usd == 0.0 {
        return Ok(current_backing_sats.min(live_receiver_sats));
    }
    if !current_price.is_finite() || current_price <= 0.0 {
        return Err("no trusted wallet price available");
    }
    if let Some(backing_sats) = stable::trade_backing_after_delta(
        live_receiver_sats,
        current_backing_sats,
        current_expected_usd,
        expected_usd,
        current_price,
    ) {
        return Ok(backing_sats);
    }

    // This is reconciliation of an already authenticated LSP decision, not capacity admission
    // for a new trade. Preserve the same cumulative-floor delta and bound it by the live balance
    // so a hairline feed disagreement cannot leave the wallet permanently on an older target.
    let current_target = current_expected_usd / current_price * SATS_IN_BTC as f64;
    let new_target = expected_usd / current_price * SATS_IN_BTC as f64;
    if !current_target.is_finite()
        || !new_target.is_finite()
        || current_target < 0.0
        || new_target < 0.0
        || current_target >= u64::MAX as f64
        || new_target >= u64::MAX as f64
    {
        return Err("sync target cannot be represented at the wallet's local price");
    }
    let current_target_sats = current_target.floor() as u64;
    let new_target_sats = new_target.floor() as u64;
    let backing_sats = if expected_usd >= current_expected_usd {
        current_backing_sats
            .saturating_add(new_target_sats.saturating_sub(current_target_sats))
            .min(live_receiver_sats)
    } else {
        current_backing_sats
            .saturating_sub(current_target_sats.saturating_sub(new_target_sats))
            .min(live_receiver_sats)
    };
    (backing_sats > 0)
        .then_some(backing_sats)
        .ok_or("nonzero sync target has no locally derived backing")
}

fn write_secret_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    options.mode(0o600);

    let mut file = options.open(path)?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()
}

fn restrict_secret_file_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

fn btc_amount_to_msat(input: &str) -> Option<u64> {
    let btc = input.trim().parse::<f64>().ok()?;
    if !btc.is_finite() || btc <= 0.0 || btc > 21_000_000.0 {
        return None;
    }

    let amount_msat = (btc * SATS_IN_BTC as f64 * 1000.0).round();
    if !amount_msat.is_finite() || amount_msat < 1.0 || amount_msat > u64::MAX as f64 {
        return None;
    }
    Some(amount_msat as u64)
}

#[cfg(test)]
mod tests {
    use super::{
        btc_amount_to_msat, channel_balance_split, collapse_double_paste, floor_usd_cents,
        local_sync_backing_sats, local_trade_backing_sats, max_sell_trade_usd_cents,
        parse_incoming_sync, parse_trade_rejection, parse_trade_usd_cents,
        restrict_secret_file_permissions, sats_for_usd_cents, splice_in_overlap_sats,
        splice_reconcile_action, local_trade_fee_sats, min_trade_usd, valuation_at_price,
        write_secret_file, IncomingSync, LocalTradeAllocationError, PendingSplice,
        SpliceReconcileAction, UserApp,
    };
    use stable_channels::db::PendingTradeRow;

    #[test]
    fn node_upgrade_preserves_trust_and_caps_all_jit_fees() {
        let peer = crate::constants::DEFAULT_LSP_PUBKEY.parse().unwrap();
        let config = super::wallet_node_config(peer);
        assert_eq!(config.anchor_channels_config.trusted_peers_no_reserve, vec![peer]);
        assert_eq!(config.anchor_channels_config.per_channel_reserve_sats, 25_000);
        assert!(!config.anchor_channels_config.enable_zero_fee_commitments);
        assert_eq!(config.lsps2_max_total_lsp_fee_limit_msat, Some(20_000_000));
    }

    #[test]
    fn wallet_network_keeps_test_networks_distinct_and_rejects_unknown_names() {
        assert_eq!(super::wallet_network("bitcoin").unwrap(), ldk_node::bitcoin::Network::Bitcoin);
        assert_eq!(super::wallet_network("testnet").unwrap(), ldk_node::bitcoin::Network::Testnet);
        assert_eq!(super::wallet_network("testnet4").unwrap(), ldk_node::bitcoin::Network::Testnet4);
        assert_eq!(super::wallet_network("regtest").unwrap(), ldk_node::bitcoin::Network::Regtest);
        assert!(super::wallet_network("unknown").is_err());
    }

    #[test]
    fn required_bitcoin_uri_methods_cannot_be_downgraded_to_address_spends() {
        for uri in [
            "bitcoin:bc1address?req-tark=other-method",
            "BITCOIN://bc1address?amount=1&req-creq=request",
            "bitcoin:bc1address?%72eq%2Dtark=other-method",
            "bitcoin:bc1address?req-unknown=1",
            "bitcoin:bc1address?req-%ZZ=1",
        ] {
            assert!(super::validate_bitcoin_uri_requirements(uri).is_err(), "{uri}");
        }
        for uri in ["bitcoin:bc1address?amount=1&label=deposit", "bc1address", "bitcoin:bc1address"] {
            assert!(super::validate_bitcoin_uri_requirements(uri).is_ok(), "{uri}");
        }
    }

    #[test]
    fn a_trade_whose_fee_rounds_to_nothing_is_not_sent_unless_it_exits() {
        // At $100,000 a $0.09 change is 90 sats (no fee), $0.11 is 110 sats (1 sat); a full exit always goes.
        for (from, to, fee) in [
            (50.0, 50.09, Err(LocalTradeAllocationError::TooSmall)),
            (50.0, 49.91, Err(LocalTradeAllocationError::TooSmall)),
            (50.0, 50.11, Ok(1)),
            (0.05, 0.0, Ok(0)),
        ] {
            let target = crate::stable::normalize_trade_expected_usd(to);
            assert_eq!(local_trade_fee_sats(from, target, 100_000.0), fee, "{from} -> {to}");
        }
        assert_eq!(local_trade_fee_sats(50.0, 60.0, 0.0), Err(LocalTradeAllocationError::FeeUnavailable));
    }

    #[test]
    fn the_too_small_message_names_an_order_the_lsp_accepts() {
        assert_eq!(min_trade_usd(100_000.0), 0.11);
        // 98,506 and 108,357 sit just under a cent step; at 256,113 the order lands on 100 sats exactly.
        for price in [60_000.0, 98_506.0, 99_000.0, 99_500.0, 100_000.0, 100_400.0, 108_357.0, 123_456.0, 198_000.0, 256_113.0] {
            let order = min_trade_usd(price);
            // A buy moves the target by the whole order, a sell by the order less its 1% fee; the LSP's price can be the wallet's ÷ 0.995.
            for change in [order, order * 0.99] {
                for target in [50.0 + change, 50.0 - change] {
                    let target = crate::stable::normalize_trade_expected_usd(target);
                    assert!(local_trade_fee_sats(50.0, target, price).is_ok(), "{price}");
                    assert!((target - 50.0).abs() / (price / 0.995) * 100_000_000.0 > 100.0, "{price}");
                }
            }
        }
    }

    #[test]
    fn trade_usd_input_is_exactly_cent_denominated() {
        assert_eq!(parse_trade_usd_cents("10.61"), Some(1_061));
        assert_eq!(parse_trade_usd_cents("$1,000.5"), Some(100_050));
        assert_eq!(parse_trade_usd_cents(".09"), Some(9));
        assert_eq!(parse_trade_usd_cents("10.611"), None);
        assert_eq!(parse_trade_usd_cents("-1.00"), None);
    }

    #[test]
    fn spendable_usd_limit_is_floored_not_rounded() {
        assert_eq!(floor_usd_cents(10.6099), 1_060);
        assert_eq!(floor_usd_cents(10.61), 1_061);
        assert_eq!(floor_usd_cents(f64::NAN), 0);
    }

    #[test]
    fn displayed_native_limit_always_fits_available_sats() {
        let native_sats = 15_978;
        let price = 66_395.1;
        let available_usd = native_sats as f64 / 100_000_000.0 * price;
        let available_cents = floor_usd_cents(available_usd);
        let required_sats = sats_for_usd_cents(available_cents, price).unwrap();

        assert_eq!(available_cents, 1_060);
        assert!(required_sats <= native_sats);
    }

    #[test]
    fn sell_limit_feedback_explains_the_reserve() {
        assert_eq!(
            UserApp::stabilization_limit_message(123),
            "Maximum additional trade: $1.23\nKeeps a small BTC reserve in the channel.",
        );
    }

    #[test]
    fn sell_limit_accounts_for_stable_target_drift_and_trade_fee() {
        // Production-shaped drift, additionally constrained by the 99% cap and 50-sat
        // client margin. The maximum must satisfy both constraints, not just raw native USD.
        assert_eq!(
            max_sell_trade_usd_cents(51_984, 51_984, 39_810, 25.407, 63_304.40),
            734,
        );
        assert_eq!(
            max_sell_trade_usd_cents(51_984, 51_984, 39_810, 25.407, 63_321.94),
            734,
        );
        assert_eq!(
            max_sell_trade_usd_cents(51_984, 51_984, 39_810, 25.407, 63_425.91),
            736,
        );
    }

    #[test]
    fn sell_maximum_fits_actual_prepared_allocation() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/stabilization-limits.json"))
                .unwrap();
        for v in vectors.as_array().unwrap() {
            let receiver = v["receiver_sats"].as_u64().unwrap();
            let spendable = v["spendable_sats"].as_u64().unwrap();
            let backing = v["backing_sats"].as_u64().unwrap();
            let expected = v["expected_usd"].as_f64().unwrap();
            let price = v["price"].as_f64().unwrap();
            let maximum = max_sell_trade_usd_cents(receiver, spendable, backing, expected, price);
            if maximum == 0 {
                continue;
            }
            let amount = maximum as f64 / 100.0;
            let target = crate::stable::normalize_trade_expected_usd(
                expected + (amount - amount * crate::constants::STABLE_CHANNEL_TRADE_FEE_RATE),
            );
            let fee =
                stable_channels::stabilization::trade_fee_sats(expected, target, price).unwrap();
            let (_, actual_backing) =
                local_trade_backing_sats(receiver, fee, backing, expected, target, price).unwrap();
            let limit =
                stable_channels::stabilization::client_backing_limit(spendable - fee).unwrap();
            assert!(actual_backing <= limit, "{v}");
        }
    }

    #[test]
    fn sell_limit_preserves_native_reserve_even_when_target_is_fully_backed() {
        assert_eq!(
            max_sell_trade_usd_cents(150_000, 150_000, 100_000, 100.0, 100_000.0),
            4_845,
        );
        assert_eq!(
            max_sell_trade_usd_cents(150_000, 150_000, 100_000, 100.0, f64::NAN),
            0,
        );
    }

    #[test]
    fn balance_split_uses_backing_not_current_price() {
        let at_trade_price = channel_balance_split(150_000, 100_000, 100.0, 100_000.0);
        let after_price_move = channel_balance_split(150_000, 100_000, 100.0, 120_000.0);
        assert_eq!(at_trade_price.0, 100_000);
        assert_eq!(at_trade_price.1, 50_000);
        assert_eq!(after_price_move.0, 100_000);
        assert_eq!(after_price_move.1, 50_000);
        assert!(after_price_move.2 > at_trade_price.2);
    }

    #[test]
    fn balance_split_over_peg() {
        let (stable, native, usd) = channel_balance_split(150_000, 100_000, 100.0, 100_000.0);
        assert_eq!(stable, 100_000);
        assert_eq!(native, 50_000);
        assert!((usd - 50.0).abs() < 1e-6);
    }

    #[test]
    fn balance_split_exactly_pegged() {
        let (stable, native, usd) = channel_balance_split(100_000, 100_000, 100.0, 100_000.0);
        assert_eq!(stable, 100_000);
        assert_eq!(native, 0);
        assert!((usd - 0.0).abs() < 1e-9);
    }

    #[test]
    fn balance_split_zero_price_preserves_sats() {
        let (stable, native, usd) = channel_balance_split(150_000, 100_000, 100.0, 0.0);
        assert_eq!(stable, 100_000);
        assert_eq!(native, 50_000);
        assert_eq!(usd, 0.0);
    }

    #[test]
    fn balance_split_backing_above_live_clamps_to_live() {
        let (stable, native, usd) = channel_balance_split(95_000, 100_000, 100.0, 100_000.0);
        assert_eq!(stable, 95_000);
        assert_eq!(native, 0);
        assert_eq!(usd, 0.0);
    }

    #[test]
    fn balance_split_absorbs_sub_cent_trade_dust() {
        let (stable, native, usd) = channel_balance_split(57_444, 57_441, 38.055, 66_250.21);
        assert_eq!(stable, 57_444);
        assert_eq!(native, 0);
        assert_eq!(usd, 0.0);
    }

    #[test]
    fn wallet_trade_preflight_rejects_before_unsafe_fee_send() {
        assert_eq!(
            local_trade_backing_sats(200_000, 500, 100_000, 100.0, 0.0, 110_000.0),
            Err(LocalTradeAllocationError::SettlementRequired),
        );
        assert_eq!(
            local_trade_backing_sats(100_000, 0, 0, 0.0, 100.001, 100_000.0),
            Err(LocalTradeAllocationError::TargetExceedsCapacity),
        );
        assert_eq!(
            local_trade_backing_sats(100, 101, 0, 0.0, 0.01, 100_000.0),
            Err(LocalTradeAllocationError::FeeExceedsBalance),
        );
        assert_eq!(
            local_trade_backing_sats(200_000, 0, 10, 100.0, 99.0, 100_000.0),
            Err(LocalTradeAllocationError::SettlementRequired),
        );
        assert_eq!(
            local_trade_backing_sats(10_000, 0, 500, 1.0, 0.5, 100_000.0),
            Err(LocalTradeAllocationError::SettlementRequired),
            "a live target cannot consume the final initialized backing sat",
        );
        assert_eq!(
            local_trade_backing_sats(100_000, 0, 0, 0.0, 99.51, 100_000.0),
            Ok((100_000, 99_510)),
            "the LSP may reject a near-capacity target priced outside its safe capacity",
        );
        assert_eq!(
            local_trade_backing_sats(200_000, 0, 501, 1.0, 0.5, 100_000.0),
            Ok((200_000, 1)),
            "the wallet validates reductions only at its own trusted price",
        );
        assert_eq!(
            local_trade_backing_sats(200_000, 0, 100_000, 100.0, 0.0, 100_000.0),
            Ok((200_000, 0)),
            "the wallet validates a full exit only at its own trusted price",
        );
    }

    #[test]
    fn wallet_trade_preflight_preserves_drift_and_allows_safe_exit() {
        assert_eq!(
            local_trade_backing_sats(100_000, 0, 0, 0.0, 99.50, 100_000.0),
            Ok((100_000, 99_500)),
            "a locally safe near-capacity target remains available",
        );
        assert_eq!(
            local_trade_backing_sats(200_000, 100, 100_000, 100.0, 100.01, 110_000.0),
            Ok((199_900, 100_009)),
        );
        assert_eq!(
            local_trade_backing_sats(20_000, 50, 10_000, 10.0, 0.0, 100_001.0),
            Ok((19_950, 0)),
        );
        assert_eq!(
            local_trade_backing_sats(20_000, 50, 10_000, 10.0, 0.009, 100_001.0),
            Ok((19_950, 0)),
            "a sub-cent target follows the same guarded full-exit path",
        );
        assert_eq!(
            local_trade_backing_sats(2_000, 0, 1_000, 1.0, 0.5, 100_000.0),
            Ok((2_000, 500)),
            "ordinary reductions remain available when locally safe",
        );
    }

    #[test]
    fn incoming_sync_preserves_or_shifts_wallet_allocation() {
        let sync = IncomingSync {
            channel_id: "00".repeat(32),
            expected_usd: 60.0,
            backing_sats: 99_999,
            sync_version: 1,
            trade_id: None,
            trade_payment_id: None,
            request_hash: None,
        };
        assert_eq!(
            local_sync_backing_sats(&sync, 100_000, 100_000.0, 0.0, 0, None),
            Ok(59_999),
            "a restore with no local allocation derives at the wallet's price, not the peer's",
        );

        assert_eq!(
            local_sync_backing_sats(&sync, 100_000, 0.0, 60.0, 55_000, None),
            Ok(55_000),
            "an unchanged-target sync preserves the existing allocation and needs no price",
        );

        assert_eq!(
            local_sync_backing_sats(&sync, 100_000, 100_000.0, 70.0, 65_000, None),
            Ok(54_999),
            "a target change moves backing by the delta at the wallet's price, never the whole position",
        );

        assert_eq!(
            local_sync_backing_sats(&sync, 58_000, 100_000.0, 50.0, 55_000, None),
            Ok(58_000),
            "an authenticated sync clamps to the live balance instead of leaving stale state",
        );

        let pending = PendingTradeRow {
            id: 1,
            channel_id: "00".repeat(32),
            trade_id: None,
            payment_id: None,
            request_hash: None,
            fee_msat: 0,
            new_expected_usd: 60.0,
            btc_price: 100_500.0,
            new_backing_sats: Some(59_701),
            action: "sell".to_owned(),
            status: "pending".to_owned(),
        };
        assert_eq!(
            local_sync_backing_sats(&sync, 100_000, 0.0, 50.0, 50_000, Some(&pending)),
            Ok(59_701),
            "a trade acknowledgment uses the wallet's stored trade-time allocation",
        );
        let temporarily_over_capacity = PendingTradeRow {
            new_backing_sats: Some(100_001),
            ..pending.clone()
        };
        assert_eq!(
            local_sync_backing_sats(
                &sync,
                100_000,
                0.0,
                50.0,
                50_000,
                Some(&temporarily_over_capacity),
            ),
            Err("stored trade allocation exceeds the live balance"),
            "a correlated result must be retried while live capacity is temporarily reduced",
        );

        let over_capacity = IncomingSync {
            expected_usd: 100.001,
            ..sync.clone()
        };
        assert_eq!(
            local_sync_backing_sats(&over_capacity, 100_000, 100_000.0, 0.0, 0, None),
            Ok(100_000),
            "sync reconciliation cannot admit capacity but must converge authenticated state",
        );

        let closed = IncomingSync {
            expected_usd: 0.0,
            ..sync
        };
        assert_eq!(
            local_sync_backing_sats(&closed, 100_000, 0.0, 60.0, 60_000, None),
            Ok(60_000),
            "a zero-target sync preserves residual backing for settlement and needs no local price",
        );
        assert_eq!(
            local_sync_backing_sats(&closed, 50_000, 0.0, 60.0, 60_000, None),
            Ok(50_000),
            "the preserved residue is clamped to the live balance",
        );
        assert_eq!(
            local_sync_backing_sats(&closed, 100_000, 100_001.0, 60.0, 59_999, None,),
            Ok(59_999),
            "a full exit keeps even insignificant residue allocated until settlement",
        );
        assert_eq!(
            local_sync_backing_sats(&closed, 100_000, 90_000.0, 60.0, 60_000, None),
            Ok(60_000),
            "a signed LSP decision is reconciled rather than silently dropped",
        );
        assert_eq!(
            local_sync_backing_sats(&closed, 100_000, 0.0, 60.0, 0, None),
            Ok(0),
            "a fully settled exit leaves no residue",
        );

        let closed_settled = IncomingSync {
            backing_sats: 0,
            ..closed.clone()
        };
        assert_eq!(
            local_sync_backing_sats(&closed_settled, 100_000, 0.0, 60.0, 60_000, None),
            Ok(0),
            "a zero-target sync the LSP books as closed releases the pre-exit allocation",
        );
        let closed_residue = IncomingSync {
            backing_sats: 500,
            ..closed.clone()
        };
        assert_eq!(
            local_sync_backing_sats(&closed_residue, 100_000, 0.0, 60.0, 60_000, None),
            Ok(500),
            "the LSP's signed residue, not the wallet's stale allocation, survives the sync",
        );

        let exit_trade = PendingTradeRow {
            new_expected_usd: 0.0,
            new_backing_sats: Some(0),
            ..pending.clone()
        };
        assert_eq!(
            local_sync_backing_sats(&closed, 100_000, 100_000.0, 60.0, 60_000, Some(&exit_trade)),
            Ok(0),
            "a wallet-initiated full-exit trade acknowledgment keeps its stored allocation",
        );
    }

    #[test]
    fn splice_in_overlap_is_counted_exactly_once_after_channel_promotion() {
        let pending = PendingSplice {
            payment_row_id: 1,
            user_channel_id: 7,
            direction: "in".to_string(),
            amount_sats: 60_598,
            address: None,
            onchain_sats_at_start: 60_598,
            channel_value_sats_at_start: 102_345,
            new_funding_txo: None,
            channel_ready_seen: false,
        };

        // Negotiation has started, but the channel still has its old value.
        assert_eq!(splice_in_overlap_sats(Some(&pending), 102_345, 60_598), 0);

        // LDK promoted the splice while BDK still reports the spent on-chain input.
        let overlap = splice_in_overlap_sats(Some(&pending), 162_719, 60_598);
        assert_eq!(overlap, 60_598);
        assert_eq!(62_400u64 + 60_598 - overlap, 62_400);
        assert_eq!(60_598u64.saturating_sub(overlap), 0);

        // Once BDK observes the spend, there is no overlap left to subtract.
        assert_eq!(splice_in_overlap_sats(Some(&pending), 162_719, 0), 0);
    }

    #[test]
    fn splice_out_never_suppresses_onchain_balance() {
        let pending = PendingSplice {
            payment_row_id: 1,
            user_channel_id: 7,
            direction: "out".to_string(),
            amount_sats: 20_000,
            address: Some("tb1qexample".to_string()),
            onchain_sats_at_start: 10_000,
            channel_value_sats_at_start: 100_000,
            new_funding_txo: None,
            channel_ready_seen: false,
        };
        assert_eq!(splice_in_overlap_sats(Some(&pending), 80_000, 30_000), 0);
    }

    fn pending_splice_in() -> PendingSplice {
        PendingSplice {
            payment_row_id: 1,
            user_channel_id: 7,
            direction: "in".to_string(),
            amount_sats: 60_000,
            address: None,
            onchain_sats_at_start: 60_000,
            channel_value_sats_at_start: 100_000,
            new_funding_txo: None,
            channel_ready_seen: false,
        }
    }

    fn splice_funding(byte: u8) -> ldk_node::bitcoin::OutPoint {
        use ldk_node::bitcoin::hashes::Hash;
        ldk_node::bitcoin::OutPoint {
            txid: ldk_node::bitcoin::Txid::from_byte_array([byte; 32]),
            vout: 0,
        }
    }

    #[test]
    fn wallet_spend_waits_for_exact_new_channel_funding_to_lock() {
        let old = splice_funding(1);
        let new = splice_funding(2);
        let mut pending = pending_splice_in();
        assert!(!pending.splice_in_complete(0, Some((7, old, true))));
        pending.note_negotiated_funding(7, new);
        assert!(!pending.splice_in_complete(0, Some((7, old, true))));
        assert!(!pending.splice_in_complete(0, Some((7, new, false))));
        assert!(!pending.splice_in_complete(0, Some((8, new, true))));
        let other_output = ldk_node::bitcoin::OutPoint { vout: 1, ..new };
        assert!(!pending.splice_in_complete(0, Some((7, other_output, true))));
        assert!(pending.splice_in_complete(0, Some((7, new, true))));
        // Even an active new output cannot finish while BDK still counts its inputs.
        assert!(!pending.splice_in_complete(60_000, Some((7, new, true))));
        pending.direction = "out".to_string();
        assert!(!pending.splice_in_complete(0, Some((7, new, true))));
    }

    #[test]
    fn channel_ready_before_wallet_sync_retains_proof_until_inputs_are_spent() {
        let funding = splice_funding(2);
        let mut pending = pending_splice_in();
        pending.note_negotiated_funding(7, funding);
        pending.note_channel_ready(7, Some(funding));
        assert!(!pending.splice_in_complete(60_000, None));
        assert!(pending.splice_in_complete(0, None));
    }

    #[test]
    fn wallet_sync_before_channel_ready_does_not_release_hold_for_an_old_event() {
        let funding = splice_funding(2);
        let mut pending = pending_splice_in();
        pending.note_negotiated_funding(7, funding);
        assert!(!pending.splice_in_complete(0, None));
        pending.note_channel_ready(8, Some(funding));
        pending.note_channel_ready(7, Some(splice_funding(1)));
        pending.note_channel_ready(7, None);
        assert!(!pending.splice_in_complete(0, None));
        pending.note_channel_ready(7, Some(funding));
        assert!(pending.splice_in_complete(0, None));
    }

    #[test]
    fn replacement_splice_funding_needs_its_own_lock_proof() {
        let original = splice_funding(2);
        let replacement = splice_funding(3);
        let mut pending = pending_splice_in();
        pending.note_negotiated_funding(7, original);
        pending.note_channel_ready(7, Some(original));
        // Repeated negotiation and an unrelated channel cannot erase valid proof.
        pending.note_negotiated_funding(7, original);
        pending.note_negotiated_funding(8, replacement);
        assert!(pending.splice_in_complete(0, None));
        pending.note_negotiated_funding(7, replacement);
        pending.note_channel_ready(7, Some(original));
        assert!(!pending.splice_in_complete(0, Some((7, original, true))));
        pending.note_channel_ready(7, Some(replacement));
        assert!(pending.splice_in_complete(0, None));
    }

    #[test]
    fn splice_reconciliation_has_one_authoritative_path() {
        assert_eq!(
            splice_reconcile_action(Some("out"), false, true),
            SpliceReconcileAction::DeferToFundingLookup
        );
        assert_eq!(
            splice_reconcile_action(Some("out"), false, false),
            SpliceReconcileAction::ReconcileNow
        );
        assert_eq!(
            splice_reconcile_action(Some("in"), false, true),
            SpliceReconcileAction::NoOutgoingDeduction
        );
        assert_eq!(
            splice_reconcile_action(Some("out"), true, true),
            SpliceReconcileAction::AlreadyReconciled
        );
    }

    #[test]
    fn an_unexplained_deposit_waits_90_seconds_however_fast_the_loop_ticks() {
        let start = std::time::Instant::now();
        let at = |secs| start + std::time::Duration::from_secs(secs);
        let mut since = None;
        // Five-second ticks before the first price must not cut the wait short, and a later tick must not restart it.
        for secs in [0, 5, 10, 15, 45, 75, 89] {
            assert!(!super::record_unexplained_deposit_now(&mut since, at(secs)), "{secs}");
        }
        assert_eq!(since, Some(start));
        assert!(super::record_unexplained_deposit_now(&mut since, at(90)));
        // A rise first seen at 30 s waits until 120 s.
        let mut since = None;
        assert!(!super::record_unexplained_deposit_now(&mut since, at(30)));
        assert!(!super::record_unexplained_deposit_now(&mut since, at(119)));
        assert!(super::record_unexplained_deposit_now(&mut since, at(120)));
        // A clock reading earlier than the start counts as no wait.
        let mut since = Some(at(5));
        assert!(!super::record_unexplained_deposit_now(&mut since, start));
    }

    #[test]
    fn a_history_row_takes_no_price_without_a_fresh_one() {
        // 1,000,000 sats at $72,000.
        assert_eq!(valuation_at_price(1_000_000_000, 72_000.0), (Some(720.0), Some(72_000.0)));
        for no_price in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(valuation_at_price(1_000_000_000, no_price), (None, None), "{no_price}");
        }
    }

    #[test]
    fn double_paste_is_collapsed() {
        let invoice = "lnbc".repeat(20);
        assert_eq!(
            collapse_double_paste(format!("{invoice}{invoice}")),
            invoice
        );
    }

    #[test]
    fn double_paste_check_handles_utf8_midpoint() {
        let input = format!("{}\u{20ac}{}", "a".repeat(30), "a".repeat(31));
        assert_eq!(input.len(), 64);
        assert!(!input.is_char_boundary(input.len() / 2));
        assert_eq!(collapse_double_paste(input.clone()), input);
    }

    #[test]
    fn oversized_qr_payload_is_rejected_without_panicking() {
        let ctx = eframe::egui::Context::default();
        assert!(UserApp::generate_qr_texture(&"x".repeat(10_000), &ctx, "test_qr").is_none());
    }

    #[test]
    fn variable_invoice_amount_uses_btc_units_once() {
        assert_eq!(btc_amount_to_msat("0.0001"), Some(10_000_000));
        assert_eq!(btc_amount_to_msat("1"), Some(100_000_000_000));
        assert_eq!(btc_amount_to_msat("NaN"), None);
        assert_eq!(btc_amount_to_msat("inf"), None);
        assert_eq!(btc_amount_to_msat("0"), None);
    }

    #[test]
    fn price_formatting_carries_rounded_cents() {
        assert_eq!(UserApp::format_price(99.999), "$100.00");
        assert_eq!(UserApp::format_price(1_234.5), "$1,234.50");
        assert_eq!(UserApp::format_price(-0.005), "-$0.01");
        assert_eq!(UserApp::format_price(f64::NAN), "$0.00");
    }

    #[test]
    fn sync_payload_requires_shared_channel_and_monotonic_version() {
        let channel_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let payload = serde_json::json!({
            "type": "SYNC_V1",
            "channel_id": channel_id,
            "user_channel_id": "different-node-local-id-is-ignored",
            "expected_usd": 25.0,
            "backing_sats": 31_250,
            "sync_version": 4,
        });
        assert_eq!(
            parse_incoming_sync(&payload),
            Some(IncomingSync {
                channel_id: channel_id.to_string(),
                expected_usd: 25.0,
                backing_sats: 31_250,
                sync_version: 4,
                trade_id: None,
                trade_payment_id: None,
                request_hash: None,
            })
        );

        let mut sub_cent = payload.clone();
        sub_cent["expected_usd"] = serde_json::json!(0.009);
        assert_eq!(parse_incoming_sync(&sub_cent).unwrap().expected_usd, 0.0);

        let mut missing_version = payload.clone();
        missing_version
            .as_object_mut()
            .unwrap()
            .remove("sync_version");
        assert_eq!(parse_incoming_sync(&missing_version), None);

        let mut zero_version = payload;
        zero_version["sync_version"] = serde_json::json!(0);
        assert_eq!(parse_incoming_sync(&zero_version), None);

        let oversized_balance = serde_json::json!({
            "type": "SYNC_V1",
            "channel_id": channel_id,
            "expected_usd": 25.0,
            "backing_sats": u64::MAX,
            "sync_version": 5,
        });
        assert_eq!(parse_incoming_sync(&oversized_balance), None);

        let malformed_channel = serde_json::json!({
            "type": "SYNC_V1",
            "channel_id": "not-a-channel",
            "expected_usd": 25.0,
            "backing_sats": 31_250,
            "sync_version": 5,
        });
        assert_eq!(parse_incoming_sync(&malformed_channel), None);
    }

    #[test]
    fn correlated_sync_requires_all_strict_identifiers() {
        let identifier = "ab".repeat(32);
        let mut payload = serde_json::json!({
            "type": "SYNC_V1",
            "channel_id": identifier,
            "expected_usd": 25.0,
            "backing_sats": 31_250,
            "sync_version": 4,
            "trade_id": identifier,
            "trade_payment_id": identifier,
            "request_hash": identifier,
        });
        assert!(parse_incoming_sync(&payload).unwrap().trade_id.is_some());
        payload.as_object_mut().unwrap().remove("request_hash");
        assert_eq!(parse_incoming_sync(&payload), None);
        payload["request_hash"] = serde_json::json!("AB".repeat(32));
        assert_eq!(parse_incoming_sync(&payload), None);
    }

    #[test]
    fn rejection_parser_is_closed_and_strict() {
        let identifier = "cd".repeat(32);
        let payload = serde_json::json!({
            "type": "TRADE_REJECTED_V1",
            "channel_id": identifier,
            "trade_id": identifier,
            "trade_payment_id": identifier,
            "request_hash": identifier,
            "reason_code": "insufficient_capacity",
            "decided_at": 1_786_310_000u64,
        });
        assert_eq!(
            parse_trade_rejection(&payload.to_string())
                .unwrap()
                .reason_code,
            stable_channels::trade::TradeRejectionReason::InsufficientCapacity
        );
        let mut unknown_reason = payload.clone();
        unknown_reason["reason_code"] = serde_json::json!("peer_text");
        assert_eq!(parse_trade_rejection(&unknown_reason.to_string()), None);
        let mut extra = payload;
        extra["message"] = serde_json::json!("render me");
        assert_eq!(parse_trade_rejection(&extra.to_string()), None);
    }

    #[cfg(unix)]
    #[test]
    fn seed_file_is_written_and_repaired_as_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed_phrase");
        write_secret_file(&path, "test seed").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        restrict_secret_file_permissions(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn backup_archive_can_be_created_off_thread() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("wallet.dat"), b"wallet state").unwrap();

        let source_path = source.path().to_path_buf();
        let output_path = output.path().to_path_buf();
        let archive =
            std::thread::spawn(move || UserApp::create_backup_archive(&source_path, &output_path))
                .join()
                .unwrap()
                .unwrap();
        assert!(std::path::Path::new(&archive).exists());
    }

    #[test]
    fn backup_snapshots_live_sqlite_and_excludes_sidecars() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        let database_path = source.path().join("ldk_node_data.sqlite");
        let mut connection = rusqlite::Connection::open(&database_path).unwrap();
        connection
            .pragma_update(None, "journal_mode", "WAL")
            .unwrap();
        connection
            .execute("CREATE TABLE wallet_state (value INTEGER NOT NULL)", [])
            .unwrap();
        connection
            .execute("INSERT INTO wallet_state VALUES (1)", [])
            .unwrap();

        let transaction = connection.transaction().unwrap();
        transaction
            .execute("INSERT INTO wallet_state VALUES (2)", [])
            .unwrap();
        std::fs::write(source.path().join("orphan.db-journal"), b"stale journal").unwrap();

        let source_path = source.path().to_path_buf();
        let output_path = output.path().to_path_buf();
        let backup_worker =
            std::thread::spawn(move || UserApp::create_backup_archive(&source_path, &output_path));
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(transaction);

        let archive_path = backup_worker.join().unwrap().unwrap();
        let archive_file = std::fs::File::open(archive_path).unwrap();
        let mut archive = zip::ZipArchive::new(archive_file).unwrap();
        assert!(archive.by_name("ldk_node_data.sqlite-wal").is_err());
        assert!(archive.by_name("ldk_node_data.sqlite-shm").is_err());
        assert!(archive.by_name("orphan.db-journal").is_err());

        let extracted_path = output.path().join("snapshot.sqlite");
        {
            let mut archived_database = archive.by_name("ldk_node_data.sqlite").unwrap();
            let mut extracted = std::fs::File::create(&extracted_path).unwrap();
            std::io::copy(&mut archived_database, &mut extracted).unwrap();
        }
        let snapshot = rusqlite::Connection::open(extracted_path).unwrap();
        let row_count: i64 = snapshot
            .query_row("SELECT COUNT(*) FROM wallet_state", [], |row| row.get(0))
            .unwrap();
        assert_eq!(row_count, 1, "uncommitted writes must not enter a backup");
    }

    #[test]
    fn failed_database_snapshot_leaves_no_backup_file() {
        let source = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("corrupt.db"), b"not sqlite").unwrap();

        assert!(UserApp::create_backup_archive(source.path(), output.path()).is_err());
        assert_eq!(std::fs::read_dir(output.path()).unwrap().count(), 0);
    }

    #[test]
    fn closure_reason_counterparty_force_close_captures_peer_msg() {
        use ldk_node::lightning::events::ClosureReason;
        use ldk_node::lightning::types::string::UntrustedString;

        let reason = Some(ClosureReason::CounterpartyForceClosed {
            peer_msg: UntrustedString("commitment tx confirmed".to_string()),
        });
        let v = super::closure_reason_to_json(&reason);
        assert_eq!(v["kind"], "COUNTERPARTY_FORCE_CLOSED");
        assert_eq!(v["peer_msg"], "commitment tx confirmed");
    }

    #[test]
    fn closure_reason_structured_variants_and_unknown() {
        use ldk_node::lightning::events::ClosureReason;

        let pe = Some(ClosureReason::ProcessingError {
            err: "bad htlc".to_string(),
        });
        let v = super::closure_reason_to_json(&pe);
        assert_eq!(v["kind"], "PROCESSING_ERROR");
        assert_eq!(v["err"], "bad htlc");

        let holder = Some(ClosureReason::HolderForceClosed {
            broadcasted_latest_txn: Some(true),
            message: "user force close".to_string(),
        });
        let v = super::closure_reason_to_json(&holder);
        assert_eq!(v["kind"], "HOLDER_FORCE_CLOSED");
        assert_eq!(v["broadcasted_latest_txn"], true);
        assert_eq!(v["message"], "user force close");

        let coop = Some(ClosureReason::LocallyInitiatedCooperativeClosure);
        assert_eq!(
            super::closure_reason_to_json(&coop)["kind"],
            "LOCALLY_INITIATED_COOPERATIVE_CLOSURE"
        );

        let none: Option<ClosureReason> = None;
        assert_eq!(super::closure_reason_to_json(&none)["kind"], "UNKNOWN");
    }

    #[test]
    fn test_required_confirmations_for_payment() {
        assert_eq!(super::required_confirmations_for_payment("splice_in", "inbound"), 0);
        assert_eq!(super::required_confirmations_for_payment("splice_out", "outbound"), 0);
        assert_eq!(super::required_confirmations_for_payment("onchain", "inbound"), 6);
        assert_eq!(super::required_confirmations_for_payment("onchain", "outbound"), 6);
        assert_eq!(super::required_confirmations_for_payment("channel_close", "inbound"), 6);
        assert_eq!(super::required_confirmations_for_payment("channel_close", "outbound"), 6);
        assert_eq!(super::required_confirmations_for_payment("lightning", "inbound"), 0);
        assert_eq!(super::required_confirmations_for_payment("lightning", "outbound"), 0);
        assert_eq!(super::required_confirmations_for_payment("unknown", "outbound"), 0);
    }

    #[test]
    fn test_payment_status_display() {
        let (label, color) = super::payment_status_display("completed", "onchain", "inbound", 6);
        assert_eq!(label, "Confirmed");
        assert_eq!(color, super::theme::SUCCESS);

        for (kind, direction) in [("splice_in", "inbound"), ("splice_out", "outbound")] {
            for confirmations in [0, 1, 6, 100] {
                let (label, color) = super::payment_status_display("pending", kind, direction, confirmations);
                assert_eq!(label, "Waiting for channel lock");
                assert_eq!(color, super::theme::WARNING);
            }
        }

        let (label, _) = super::payment_status_display("pending", "onchain", "inbound", 3);
        assert_eq!(label, "3/6");

        let (label, _) = super::payment_status_display("pending", "lightning", "inbound", 0);
        assert_eq!(label, "Pending");

        let (label, color) = super::payment_status_display("failed", "onchain", "outbound", 0);
        assert_eq!(label, "Failed");
        assert_eq!(color, super::theme::DANGER_HOVER);
    }

    #[test]
    fn test_pending_outbound_onchain_deduction() {
        let live_onchain_sats: u64 = 50_000;
        let send_amount_sats: u64 = 20_000;

        // Immediately after broadcast:
        let pending_outbound = send_amount_sats;
        let displayed_onchain = live_onchain_sats.saturating_sub(pending_outbound);
        assert_eq!(displayed_onchain, 30_000);

        // Send max / full balance broadcast:
        // Even if spendable is lower than total due to anchor reserve (e.g. 48k vs 50k),
        // send_all sets deducted_sats to total_onchain_balance_sats (50k) so display hits 0:
        let send_max_pending = live_onchain_sats;
        let displayed_send_max = live_onchain_sats.saturating_sub(send_max_pending);
        assert_eq!(displayed_send_max, 0);

        // Over-deduction edge case safely saturates at 0:
        let over_deduction = 60_000;
        assert_eq!(live_onchain_sats.saturating_sub(over_deduction), 0);

        // Test store-before-spawn thread lifecycle:
        let atomic_pending = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        // Main thread stores deduction BEFORE spawning sync thread:
        atomic_pending.fetch_add(send_amount_sats, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(atomic_pending.load(std::sync::atomic::Ordering::Relaxed), 20_000);

        // Background thread clears after sync:
        let atomic_clone = std::sync::Arc::clone(&atomic_pending);
        let handle = std::thread::spawn(move || {
            let cur = atomic_clone.load(std::sync::atomic::Ordering::Relaxed);
            atomic_clone.fetch_sub(
                send_amount_sats.min(cur),
                std::sync::atomic::Ordering::Relaxed,
            );
        });
        handle.join().unwrap();
        assert_eq!(atomic_pending.load(std::sync::atomic::Ordering::Relaxed), 0);

        // Consecutive sends accumulate incrementally and clear independently:
        let multi_pending = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        multi_pending.fetch_add(20_000, std::sync::atomic::Ordering::Relaxed);
        multi_pending.fetch_add(10_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(multi_pending.load(std::sync::atomic::Ordering::Relaxed), 30_000);

        let m_clone1 = std::sync::Arc::clone(&multi_pending);
        let h1 = std::thread::spawn(move || {
            let cur = m_clone1.load(std::sync::atomic::Ordering::Relaxed);
            m_clone1.fetch_sub(20_000_u64.min(cur), std::sync::atomic::Ordering::Relaxed);
        });
        h1.join().unwrap();
        assert_eq!(multi_pending.load(std::sync::atomic::Ordering::Relaxed), 10_000);

        let m_clone2 = std::sync::Arc::clone(&multi_pending);
        let h2 = std::thread::spawn(move || {
            let cur = m_clone2.load(std::sync::atomic::Ordering::Relaxed);
            m_clone2.fetch_sub(10_000_u64.min(cur), std::sync::atomic::Ordering::Relaxed);
        });
        h2.join().unwrap();
        assert_eq!(multi_pending.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn test_pending_outbound_prolonged_outage_recovery() {
        // Simulates recovery after extended outage (past 60 iterations):
        // Deduction remains active during outage, but is cleared when sync eventually recovers.
        let atomic_pending = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        atomic_pending.fetch_add(30_000, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(atomic_pending.load(std::sync::atomic::Ordering::Relaxed), 30_000);

        let atomic_clone = std::sync::Arc::clone(&atomic_pending);
        let handle = std::thread::spawn(move || {
            let mut sync_attempts = 0;
            loop {
                sync_attempts += 1;
                // Simulate 65 failed sync attempts during outage, then success on attempt 66
                let sync_ok = sync_attempts > 65;
                if super::should_clear_pending_outbound(sync_ok, None) {
                    let cur = atomic_clone.load(std::sync::atomic::Ordering::Relaxed);
                    atomic_clone.fetch_sub(30_000_u64.min(cur), std::sync::atomic::Ordering::Relaxed);
                    return;
                }
            }
        });
        handle.join().unwrap();
        assert_eq!(atomic_pending.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    #[test]
    fn test_should_clear_pending_outbound() {
        use ldk_node::payment::PaymentStatus;

        // Sync success always clears pending deduction
        assert!(super::should_clear_pending_outbound(true, None));
        assert!(super::should_clear_pending_outbound(
            true,
            Some(PaymentStatus::Pending)
        ));
        assert!(super::should_clear_pending_outbound(
            true,
            Some(PaymentStatus::Succeeded)
        ));

        // Sync failure with terminal payment failure clears deduction (inputs safely spendable)
        assert!(super::should_clear_pending_outbound(
            false,
            Some(PaymentStatus::Failed)
        ));

        // Sync failure during outage / pending payment FAILS CLOSED (retains deduction)
        assert!(!super::should_clear_pending_outbound(false, None));
        assert!(!super::should_clear_pending_outbound(
            false,
            Some(PaymentStatus::Pending)
        ));
        assert!(!super::should_clear_pending_outbound(
            false,
            Some(PaymentStatus::Succeeded)
        ));
    }
}

/// Convert an LDK `ClosureReason` into a structured JSON object for the audit log so a channel
/// close records *why* it happened (peer message, processing error, timed-out HTLC, etc.) instead
/// of an opaque `Debug` string. Mirrors the structured fields the LSP records server-side.
fn closure_reason_to_json(
    reason: &Option<ldk_node::lightning::events::ClosureReason>,
) -> serde_json::Value {
    use ldk_node::lightning::events::ClosureReason as CR;
    let reason = match reason {
        Some(r) => r,
        None => return json!({ "kind": "UNKNOWN" }),
    };
    match reason {
        CR::CounterpartyForceClosed { peer_msg } => {
            json!({ "kind": "COUNTERPARTY_FORCE_CLOSED", "peer_msg": peer_msg.to_string() })
        }
        CR::HolderForceClosed {
            broadcasted_latest_txn,
            message,
        } => json!({
            "kind": "HOLDER_FORCE_CLOSED",
            "broadcasted_latest_txn": broadcasted_latest_txn,
            "message": message,
        }),
        CR::LegacyCooperativeClosure => json!({ "kind": "LEGACY_COOPERATIVE_CLOSURE" }),
        CR::CounterpartyInitiatedCooperativeClosure => {
            json!({ "kind": "COUNTERPARTY_INITIATED_COOPERATIVE_CLOSURE" })
        }
        CR::LocallyInitiatedCooperativeClosure => {
            json!({ "kind": "LOCALLY_INITIATED_COOPERATIVE_CLOSURE" })
        }
        CR::CommitmentTxConfirmed => json!({ "kind": "COMMITMENT_TX_CONFIRMED" }),
        CR::FundingTimedOut => json!({ "kind": "FUNDING_TIMED_OUT" }),
        CR::ProcessingError { err } => json!({ "kind": "PROCESSING_ERROR", "err": err }),
        CR::DisconnectedPeer => json!({ "kind": "DISCONNECTED_PEER" }),
        CR::OutdatedChannelManager => json!({ "kind": "OUTDATED_CHANNEL_MANAGER" }),
        CR::CounterpartyCoopClosedUnfundedChannel => {
            json!({ "kind": "COUNTERPARTY_COOP_CLOSED_UNFUNDED_CHANNEL" })
        }
        CR::LocallyCoopClosedUnfundedChannel => {
            json!({ "kind": "LOCALLY_COOP_CLOSED_UNFUNDED_CHANNEL" })
        }
        CR::FundingBatchClosure => json!({ "kind": "FUNDING_BATCH_CLOSURE" }),
        CR::HTLCsTimedOut { payment_hash } => json!({
            "kind": "HTLCS_TIMED_OUT",
            "payment_hash": payment_hash.as_ref().map(|h| hex::encode(h.0)),
        }),
        CR::PeerFeerateTooLow {
            peer_feerate_sat_per_kw,
            required_feerate_sat_per_kw,
        } => json!({
            "kind": "PEER_FEERATE_TOO_LOW",
            "peer_feerate_sat_per_kw": peer_feerate_sat_per_kw,
            "required_feerate_sat_per_kw": required_feerate_sat_per_kw,
        }),
    }
}

fn export_logs_to_zip() -> bool {
    let data_dir = crate::constants::get_user_data_dir();
    let out_dir = dirs::download_dir().unwrap_or_else(|| data_dir.clone());
    let zip_path = out_dir.join("stable_channels_logs.zip");
    if let Ok(file) = std::fs::File::create(&zip_path) {
        let mut zip = zip::ZipWriter::new(file);
        let options =
            zip::write::FileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        // ldk-node's default filesystem logger writes to `ldk_node.log`; keep the hyphenated
        // name as a fallback in case a custom logger path is configured.
        for filename in &["audit_log.txt", "ldk_node.log", "ldk-node.log"] {
            let file_path = data_dir.join(filename);
            if let Ok(mut src) = std::fs::File::open(&file_path) {
                let _ = zip.start_file(*filename, options);
                let _ = std::io::copy(&mut src, &mut zip);
            }
        }
        let _ = zip.finish();
        true
    } else {
        false
    }
}
