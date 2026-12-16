//! In-memory stable-channel manager, backed by the shared sqlite channels table.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use ldk_server_client::error::{LdkServerError, LdkServerErrorCode};
use ldk_server_client::ldk_server_grpc::api::{
    GetBalancesRequest, GetBalancesResponse, GetChannelForwardingStatsRequest, GetChannelForwardingStatsResponse,
    GetForwardedPaymentTrackingModeRequest, GetForwardedPaymentTrackingModeResponse, GetNodeInfoRequest, GetNodeInfoResponse,
    GetPaymentDetailsRequest, GetPaymentDetailsResponse,
    ListChannelForwardingStatsRequest, ListChannelForwardingStatsResponse, ListChannelsRequest, ListChannelsResponse, ListForwardedPaymentsRequest,
    ListForwardedPaymentsResponse, ListPeersRequest, ListPeersResponse, ListPaymentsRequest,
    ListPaymentsResponse, SignMessageRequest, SignMessageResponse, SpliceInRequest,
    SpliceInResponse, SpontaneousSendRequest, SpontaneousSendResponse, VerifySignatureRequest,
    VerifySignatureResponse,
};
use ldk_server_client::ldk_server_grpc::events::ChannelStateChangeReason;
use ldk_server_client::ldk_server_grpc::types::{Channel, CustomTlvRecord, PaymentStatus};
use stable_channels::constants::{
    MAX_TRADE_QUOTE_DEVIATION_PERCENT, SIGNED_STABILITY_TLV_TYPE,
    STABILITY_PAYMENT_AUTH_TTL_SECS,
};
use stable_channels::db::{
    BookChange, BookOutcome, BookReason, CheckState, Database, ForwardCursor, ForwardSeen, GapDirection, InboundStabilityRegistration, OrderPass, OrderSide,
    OrderSides, PendingTradeResponse, Seen,
};
use stable_channels::stable::StabilityPaymentDirection;
use stable_channels::trade::TradeRejectionReason;
use stable_channels::types::{Bitcoin, StableChannel, USD};
use tracing::{error, info};

/// Ordinary SYNC retries back off per accepted-then-failed attempt since the last delivery.
pub(crate) const SYNC_RETRY_BACKOFF_BASE_SECS: u64 = 60;
pub(crate) const SYNC_RETRY_BACKOFF_MAX_SECS: u64 = 3600;
/// Consecutive undelivered attempts after which retries stop until a SYNC is delivered.
pub(crate) const SYNC_RETRY_MAX_ATTEMPTS: u64 = 10;
/// An accepted SYNC with no terminal outcome after this long is treated as failed.
pub(crate) const SYNC_PENDING_TIMEOUT_SECS: u64 = 3600;
/// A trade must move the target by at least this many sats at the LSP's price, so its 1% fee is at least a sat.
const MIN_TRADE_CHANGE_SATS: f64 = 100.0;
/// Every trade but a full exit pays at least a whole sat of fee.
const MIN_TRADE_FEE_MSAT: u64 = 1000;

/// The first retry is immediate; later ones double from the base until the cap.
fn sync_retry_delay_secs(attempts: u64) -> u64 {
    if attempts < 2 {
        return 0;
    }
    let doublings = attempts - 2;
    if doublings >= 32 {
        return SYNC_RETRY_BACKOFF_MAX_SECS;
    }
    (SYNC_RETRY_BACKOFF_BASE_SECS << doublings).min(SYNC_RETRY_BACKOFF_MAX_SECS)
}

/// Return each peer's own spendable-plus-reserve balance from the fields LDK exposes for that
/// peer. `channel_value - local_balance` is not the remote balance: on outbound channels it also
/// assigns the funder's current commitment fee to the remote peer.
pub(crate) fn channel_peer_balances(channel: &Channel) -> (u64, u64) {
    let local_sats = (channel.outbound_capacity_msat / 1000)
        .saturating_add(channel.unspendable_punishment_reserve.unwrap_or(0));
    let remote_sats = (channel.inbound_capacity_msat / 1000)
        .saturating_add(channel.counterparty_unspendable_punishment_reserve);
    (local_sats, remote_sats)
}

/// Msat per channel id in payments from the user that have not resolved, as the node's channel monitors list them: an entry with the whole sats of each HTLC, and the sub-sat parts and dust HTLCs in the channel's rounded total.
fn unresolved_user_payments_msat(
    balances: &[ldk_server_client::ldk_server_grpc::types::LightningBalance],
) -> std::collections::HashMap<String, u64> {
    use ldk_server_client::ldk_server_grpc::types::lightning_balance::BalanceType;
    let mut held: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for balance in balances {
        let (channel_id, msat) = match balance.balance_type.as_ref() {
            Some(BalanceType::MaybePreimageClaimableHtlc(htlc)) => (&htlc.channel_id, htlc.amount_satoshis.saturating_mul(1000)),
            Some(BalanceType::ClaimableOnChannelClose(open)) => (&open.channel_id, open.inbound_htlc_rounded_msat),
            _ => continue,
        };
        let total = held.entry(channel_id.clone()).or_insert(0);
        *total = total.saturating_add(msat);
    }
    held
}

/// Msat per channel id in payments to the user that have not resolved, the LSP's own and forwarded alike, as the node's channel monitors list them: an entry with the whole sats of each HTLC, and the sub-sat parts and dust HTLCs in the channel's rounded totals.
fn unresolved_payments_to_user_msat(
    balances: &[ldk_server_client::ldk_server_grpc::types::LightningBalance],
) -> std::collections::HashMap<String, u64> {
    use ldk_server_client::ldk_server_grpc::types::lightning_balance::BalanceType;
    let mut paying: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for balance in balances {
        let (channel_id, msat) = match balance.balance_type.as_ref() {
            Some(BalanceType::MaybeTimeoutClaimableHtlc(htlc)) => (&htlc.channel_id, htlc.amount_satoshis.saturating_mul(1000)),
            Some(BalanceType::ClaimableOnChannelClose(open)) => {
                (&open.channel_id, open.outbound_payment_htlc_rounded_msat.saturating_add(open.outbound_forwarded_htlc_rounded_msat))
            }
            _ => continue,
        };
        let total = paying.entry(channel_id.clone()).or_insert(0);
        *total = total.saturating_add(msat);
    }
    paying
}

/// Trade-entry backstop only. Inbound capacity is the user's post-payment spendable balance;
/// neither the LSP's reserve nor the fee may be subtracted from it again.
fn max_stabilization_rejected(
    enforced: bool,
    channel: &Channel,
    old_expected: f64,
    new_expected: f64,
    new_backing_sats: u64,
    source: &str,
) -> bool {
    if new_expected <= old_expected {
        return false;
    }
    let spendable = channel.inbound_capacity_msat / 1000;
    let cap = stable_channels::stabilization::backing_cap(spendable);
    let exceeds = cap.is_none_or(|cap| new_backing_sats > cap);
    if exceeds {
        stable_channels::audit::audit_event(
            "MAX_STABILIZATION_REJECTED",
            serde_json::json!({
                "enforced": enforced, "source": source, "channel_id": channel.channel_id,
                "user_channel_id": channel.user_channel_id, "post_fee_spendable_sats": spendable,
                "cap_sats": cap, "new_backing_sats": new_backing_sats,
                "current_expected_usd": old_expected, "new_expected_usd": new_expected,
            }),
        );
    }
    enforced && exceeds
}

/// `detail` with the channel's id added, when the caller knows it.
fn with_channel_id(mut detail: serde_json::Value, channel_id: &str) -> serde_json::Value {
    if !channel_id.is_empty() {
        detail["channel_id"] = channel_id.into();
    }
    detail
}

/// An event inbox the books cannot read; each place that reads it keeps one record a day, and the books skip what needed it.
fn inbox_unreadable(context: &str, error: &dyn std::fmt::Display) {
    tracing::warn!("[books] {}: event inbox unreadable: {}", context, error);
    let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
    stable_channels::audit::audit_event(
        "DB_READ_FAILED",
        serde_json::json!({ "op": "event_inbox", "context": context, "error": error.to_string(), "dedup_key": format!("lsp:inbox-unreadable:{context}:{day}") }),
    );
}

/// A books read or write that failed; the key changes once a day, so a lasting failure keeps one record a day, and the books skip it.
fn books_db_failed(read: bool, op: &str, uid: u128, channel_id: &str, error: &rusqlite::Error) {
    tracing::error!("[stable] books: {} failed for {}: {}", op, uid, error);
    let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
    let detail = with_channel_id(
        serde_json::json!({
            "op": op, "context": "books", "user_channel_id": uid.to_string(),
            "error": error.to_string(), "dedup_key": format!("lsp:books-db:{op}:{uid}:{day}"),
        }),
        channel_id,
    );
    if read {
        stable_channels::audit::audit_event("DB_READ_FAILED", detail);
    } else {
        stable_channels::audit::audit_event("DB_WRITE_FAILED", detail);
    }
}

/// An order-question read or write that failed beside the books, which went ahead without it; the key changes once a day, so a lasting failure keeps one record a day.
fn books_order_failed(read: bool, op: &str, error: &rusqlite::Error) {
    tracing::warn!("[stable] books: {} failed: {}", op, error);
    let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
    let detail = serde_json::json!({ "op": op, "context": "books", "error": error.to_string(), "dedup_key": format!("lsp:books-db:{op}:node:{day}") });
    stable_channels::audit::audit_event(if read { "DB_READ_FAILED" } else { "DB_WRITE_FAILED" }, detail);
}

/// A node-wide read the books need that failed; the key changes once a day, so each read keeps one record a day, and the books skip what needed it.
fn books_node_read_failed(op: &str, error: &rusqlite::Error) {
    tracing::warn!("[stable] books: {} failed: {}", op, error);
    let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
    stable_channels::audit::audit_event(
        "DB_READ_FAILED",
        serde_json::json!({ "op": op, "context": "books", "error": error.to_string(), "dedup_key": format!("lsp:books-db:{op}:{day}") }),
    );
}

/// A read the books pass asked of LDK that failed; the key changes once a day, so the ledger keeps one record a day for each read and not one per tick.
fn books_read_unanswered(op: &str, key: &str, error: &LdkServerError) {
    stable_channels::audit::audit_event(
        "LDK_CALL_FAILED",
        serde_json::json!({
            "op": op, "context": "books", "error": error.to_string(),
            "dedup_key": format!("lsp:books-{key}:{}", StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS),
        }),
    )
}

/// A books change left unmade, with why; the key changes once a day, so each reason keeps one record a day for each `scope`, and the books check shows the gap it leaves.
fn books_skipped(context: &str, reason: &str, scope: &str, mut detail: serde_json::Value) {
    tracing::warn!("[stable] books: {} for {} skipped: {}", context, scope, reason);
    let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
    detail["context"] = context.into();
    detail["reason"] = reason.into();
    detail["dedup_key"] = format!("lsp:books-skipped:{context}:{reason}:{scope}:{day}").into();
    stable_channels::audit::audit_event("BOOKED_BALANCE_SKIPPED", detail);
}

/// How many channels in `channels` the node `counterparty` has with the LSP.
fn peer_channel_count<'a>(channels: impl IntoIterator<Item = &'a Channel>, counterparty: &str) -> u64 {
    channels.into_iter().filter(|c| c.counterparty_node_id.eq_ignore_ascii_case(counterparty)).count() as u64
}

/// The funding a locked splice moved the channel to: the lock's own, else the listing's, which shows the new funding too once the splice has locked.
fn splice_funding(funding_txo: Option<&str>, c: &Channel) -> String {
    funding_txo
        .map(str::to_owned)
        .or_else(|| c.funding_txo.as_ref().map(|outpoint| format!("{}:{}", outpoint.txid, outpoint.vout)))
        .unwrap_or_default()
}

/// A books read that failed where only the uid is known; the channel's id comes from its saved row when that still reads.
fn books_read_failed(db: &Database, uid: u128, error: &rusqlite::Error) {
    let channel_id = db.load_channel(&uid.to_string()).ok().flatten().map(|row| row.channel_id).unwrap_or_default();
    books_db_failed(true, "booked_balance", uid, &channel_id, error);
}

/// A locked splice's booking.
enum SpliceBooking {
    Booked(BookOutcome),
    /// No open books, nothing changed, or a read or the write failed.
    Nothing,
    /// A drop no record names, which needs a weighing it did not get.
    Unweighed,
}

/// The booking of money a stable user paid the LSP over their channel.
fn paid_to_lsp_change(uid: u128, reason: BookReason, evidence: &str, amount_msat: u64, detail: serde_json::Value) -> BookChange {
    BookChange {
        user_channel_id: uid,
        delta_msat: -(amount_msat.min(i64::MAX as u64) as i64),
        reason,
        evidence: evidence.to_owned(),
        cursor: None,
        channel_value_sats: None,
        detail,
    }
}

fn splice_balance_change(before_sats: u64, after_sats: u64) -> (&'static str, u64) {
    if after_sats > before_sats {
        ("in", after_sats - before_sats)
    } else if after_sats < before_sats {
        ("out", before_sats - after_sats)
    } else {
        ("unchanged", 0)
    }
}

/// Reproduce the wallet's trade-fee calculation from the allocation transition. Buys reduce the
/// target by the gross amount. Sells increase it by the net amount, so the gross amount must be
/// recovered before applying the one-percent fee. The wallet pays whole sats, with a one-msat
/// minimum for a zero-sat fee.
fn expected_trade_fee_msat(
    old_expected_usd: f64,
    new_expected_usd: f64,
    quote_price: f64,
) -> Option<u64> {
    let fee_rate = stable_channels::constants::STABLE_CHANNEL_TRADE_FEE_RATE;
    if !old_expected_usd.is_finite()
        || old_expected_usd < 0.0
        || !new_expected_usd.is_finite()
        || new_expected_usd < 0.0
        || !quote_price.is_finite()
        || quote_price <= 0.0
        || !fee_rate.is_finite()
        || !(0.0..1.0).contains(&fee_rate)
    {
        return None;
    }

    let target_delta = (new_expected_usd - old_expected_usd).abs();
    let gross_usd = if new_expected_usd > old_expected_usd {
        target_delta / (1.0 - fee_rate)
    } else {
        target_delta
    };
    let fee_sats = gross_usd * fee_rate / quote_price * 100_000_000.0;
    if !fee_sats.is_finite() || fee_sats < 0.0 || fee_sats > (u64::MAX / 1000) as f64 {
        return None;
    }

    Some((fee_sats as u64).saturating_mul(1000).max(1))
}

/// The wallet floors its fee to whole sats, so rebuilding a sell's gross amount can land one sat off.
const TRADE_FEE_TOLERANCE_MSAT: u64 = 1000;

fn trade_reduction_exhausts_backing(
    current_backing_sats: u64,
    current_expected_usd: f64,
    new_expected_usd: f64,
    price: f64,
) -> bool {
    if new_expected_usd >= current_expected_usd || new_expected_usd == 0.0 || price <= 0.0 {
        return false;
    }
    let old_target = current_expected_usd / price * 100_000_000.0;
    let new_target = new_expected_usd / price * 100_000_000.0;
    if !old_target.is_finite()
        || !new_target.is_finite()
        || old_target < 0.0
        || new_target < 0.0
        || old_target >= u64::MAX as f64
        || new_target >= u64::MAX as f64
    {
        return false;
    }
    (old_target.floor() as u64).saturating_sub(new_target.floor() as u64)
        >= current_backing_sats
}

/// Tiny trait of the gRPC methods the manager calls, so run_tick and handlers can be unit-tested with a fake.
#[async_trait]
pub trait LdkServerCalls: Send + Sync {
    async fn list_channels(
        &self,
        req: ListChannelsRequest,
    ) -> Result<ListChannelsResponse, LdkServerError>;
    async fn spontaneous_send(
        &self,
        req: SpontaneousSendRequest,
    ) -> Result<SpontaneousSendResponse, LdkServerError>;
    async fn sign_message(
        &self,
        req: SignMessageRequest,
    ) -> Result<SignMessageResponse, LdkServerError>;
    async fn verify_signature(
        &self,
        req: VerifySignatureRequest,
    ) -> Result<VerifySignatureResponse, LdkServerError>;
    async fn list_forwarded_payments(
        &self,
        _req: ListForwardedPaymentsRequest,
    ) -> Result<ListForwardedPaymentsResponse, LdkServerError> {
        Ok(ListForwardedPaymentsResponse::default())
    }
    async fn get_balances(
        &self,
        _req: GetBalancesRequest,
    ) -> Result<GetBalancesResponse, LdkServerError> {
        Ok(GetBalancesResponse::default())
    }
    async fn list_peers(
        &self,
        _req: ListPeersRequest,
    ) -> Result<ListPeersResponse, LdkServerError> {
        Ok(ListPeersResponse::default())
    }
    async fn list_payments(
        &self,
        _req: ListPaymentsRequest,
    ) -> Result<ListPaymentsResponse, LdkServerError> {
        Ok(ListPaymentsResponse::default())
    }
    async fn get_payment_details(
        &self,
        _req: GetPaymentDetailsRequest,
    ) -> Result<GetPaymentDetailsResponse, LdkServerError> {
        Ok(GetPaymentDetailsResponse::default())
    }
    async fn get_forwarded_payment_tracking_mode(
        &self,
        _req: GetForwardedPaymentTrackingModeRequest,
    ) -> Result<GetForwardedPaymentTrackingModeResponse, LdkServerError> {
        Ok(GetForwardedPaymentTrackingModeResponse::default())
    }
    async fn get_node_info(
        &self,
        _req: GetNodeInfoRequest,
    ) -> Result<GetNodeInfoResponse, LdkServerError> {
        Ok(GetNodeInfoResponse::default())
    }
    /// Splice on-chain funds into a channel. The node answers once it has sent `splice_init`; the negotiation itself reports through events.
    async fn splice_in(
        &self,
        _req: SpliceInRequest,
    ) -> Result<SpliceInResponse, LdkServerError> {
        Err(LdkServerError::new(LdkServerErrorCode::InternalError, "splice_in is not available on this node client"))
    }
    async fn get_channel_forwarding_stats(
        &self,
        _req: GetChannelForwardingStatsRequest,
    ) -> Result<GetChannelForwardingStatsResponse, LdkServerError> {
        Err(LdkServerError::new(LdkServerErrorCode::InternalError, "get_channel_forwarding_stats is not available on this node client"))
    }
    async fn list_channel_forwarding_stats(
        &self,
        _req: ListChannelForwardingStatsRequest,
    ) -> Result<ListChannelForwardingStatsResponse, LdkServerError> {
        Err(LdkServerError::new(LdkServerErrorCode::InternalError, "list_channel_forwarding_stats is not available on this node client"))
    }
}

#[async_trait]
impl LdkServerCalls for crate::ldk_client::LdkClient {
    async fn list_channels(
        &self,
        req: ListChannelsRequest,
    ) -> Result<ListChannelsResponse, LdkServerError> {
        crate::ldk_client::LdkClient::list_channels(self, req).await
    }
    async fn spontaneous_send(
        &self,
        req: SpontaneousSendRequest,
    ) -> Result<SpontaneousSendResponse, LdkServerError> {
        crate::ldk_client::LdkClient::spontaneous_send(self, req).await
    }
    async fn sign_message(
        &self,
        req: SignMessageRequest,
    ) -> Result<SignMessageResponse, LdkServerError> {
        crate::ldk_client::LdkClient::sign_message(self, req).await
    }
    async fn verify_signature(
        &self,
        req: VerifySignatureRequest,
    ) -> Result<VerifySignatureResponse, LdkServerError> {
        crate::ldk_client::LdkClient::verify_signature(self, req).await
    }
    async fn get_node_info(
        &self,
        req: GetNodeInfoRequest,
    ) -> Result<GetNodeInfoResponse, LdkServerError> {
        crate::ldk_client::LdkClient::get_node_info(self, req).await
    }
    async fn list_forwarded_payments(
        &self,
        req: ListForwardedPaymentsRequest,
    ) -> Result<ListForwardedPaymentsResponse, LdkServerError> {
        crate::ldk_client::LdkClient::list_forwarded_payments(self, req).await
    }
    async fn get_balances(
        &self,
        req: GetBalancesRequest,
    ) -> Result<GetBalancesResponse, LdkServerError> {
        crate::ldk_client::LdkClient::get_balances(self, req).await
    }
    async fn list_peers(
        &self,
        req: ListPeersRequest,
    ) -> Result<ListPeersResponse, LdkServerError> {
        crate::ldk_client::LdkClient::list_peers(self, req).await
    }
    async fn list_payments(
        &self,
        req: ListPaymentsRequest,
    ) -> Result<ListPaymentsResponse, LdkServerError> {
        crate::ldk_client::LdkClient::list_payments(self, req).await
    }
    async fn get_payment_details(
        &self,
        req: GetPaymentDetailsRequest,
    ) -> Result<GetPaymentDetailsResponse, LdkServerError> {
        crate::ldk_client::LdkClient::get_payment_details(self, req).await
    }
    async fn get_forwarded_payment_tracking_mode(
        &self,
        req: GetForwardedPaymentTrackingModeRequest,
    ) -> Result<GetForwardedPaymentTrackingModeResponse, LdkServerError> {
        crate::ldk_client::LdkClient::get_forwarded_payment_tracking_mode(self, req).await
    }
    async fn splice_in(&self, req: SpliceInRequest) -> Result<SpliceInResponse, LdkServerError> {
        crate::ldk_client::LdkClient::splice_in(self, req).await
    }
    async fn get_channel_forwarding_stats(
        &self,
        req: GetChannelForwardingStatsRequest,
    ) -> Result<GetChannelForwardingStatsResponse, LdkServerError> {
        crate::ldk_client::LdkClient::get_channel_forwarding_stats(self, req).await
    }
    async fn list_channel_forwarding_stats(
        &self,
        req: ListChannelForwardingStatsRequest,
    ) -> Result<ListChannelForwardingStatsResponse, LdkServerError> {
        crate::ldk_client::LdkClient::list_channel_forwarding_stats(self, req).await
    }
}

/// A correction already calculated from an observed balance. Preserve it across save failures:
/// recalculating after another payment can erase the original deduction.
#[derive(Clone)]
struct PendingBookUpdate {
    channel_id: String,
    proposed: StableChannel,
    context: &'static str,
    audits: Vec<(&'static str, serde_json::Value)>,
    needs_sync: bool,
}

/// Msat still in flight from and to each user, by channel id, as the tick's balance report reads them.
type InFlightMsat<'a> = (&'a std::collections::HashMap<String, u64>, &'a std::collections::HashMap<String, u64>);

/// What a splice no record names is weighed with, besides the listing that shows it.
struct SpliceWeighing {
    /// Msat on their way into or out of the user's side that the listing leaves out and the books do not hold yet: payments in flight either way and pay-backs still to be applied.
    on_the_way_msat: u64,
    /// The part of `on_the_way_msat` on its way to the user.
    to_user_msat: u64,
    /// LDK's forwarding totals for the channel.
    totals: ForwardCursor,
    /// Forwards on the channel still waiting in the event inbox that LDK counts in its totals.
    queued: ForwardCursor,
}

/// A run of regular ticks that found a stable channel's balance below its backing.
#[derive(Debug, Default)]
struct SpendCheck {
    /// Ticks whose balance report showed the shortfall; a tick without the report leaves the count as it is.
    sightings: u8,
    /// The shortfall the first of them showed, so a payment started after it is not charged on the next one.
    seen_sats: u64,
    /// Msat the user received into the channel since the check opened, which cannot cover a spend made before.
    received_msat: u64,
}

/// The user's balance on `channel` with `held_msat` of their unresolved payments returned and without the msat they received during an open spend check.
fn user_sats_without_received(channel: &Channel, held_msat: u64, received_msat: u64) -> u64 {
    (channel.inbound_capacity_msat.saturating_add(held_msat).saturating_sub(received_msat) / 1000)
        .saturating_add(channel.counterparty_unspendable_punishment_reserve)
}

/// Whether `handle_payment_received` would take these records to the correlated trade path: no signed stability record, and a trade request with a trade id within the handler's size limit.
pub(crate) fn carries_correlated_trade_request(custom_records: &[CustomTlvRecord]) -> bool {
    if custom_records.iter().any(|record| record.type_num == SIGNED_STABILITY_TLV_TYPE) {
        return false;
    }
    custom_records
        .iter()
        .find(|record| record.type_num == stable_channels::constants::STABLE_CHANNEL_TLV_TYPE)
        .filter(|record| record.value.len() <= crate::messages::MAX_TLV_VALUE_BYTES)
        .and_then(|record| std::str::from_utf8(record.value.as_ref()).ok())
        .and_then(crate::messages::parse_envelope)
        .and_then(|envelope| crate::messages::parse_trade_payload(&envelope.payload))
        .is_some_and(|payload| payload.kind == stable_channels::constants::TRADE_MESSAGE_TYPE && payload.trade_id.is_some())
}

/// Ends the spend check on a channel whose balance, without what the user received during it, covers the backing again.
fn close_spend_check_if_covered(
    checks: &mut std::collections::HashMap<u128, SpendCheck>,
    uid: u128,
    channel: &Channel,
    backing_sats: u64,
) {
    let received_msat = checks.get(&uid).map_or(0, |check| check.received_msat);
    if user_sats_without_received(channel, 0, received_msat) >= backing_sats {
        checks.remove(&uid);
    }
}

/// A top-up with no outcome for longer than this is reported; it still waits for its outcome.
const STABILITY_TOP_UP_STALE_SECS: i64 = 3600;
/// Fourteen days, well past a top-up's own expiry (about four days of blocks) even when blocks are slow: one sent longer ago can no longer be in flight, and only then may it be released as not arrived or despite a failing lookup.
const TOP_UP_MAX_IN_FLIGHT_SECS: i64 = 14 * 86_400;
/// How long a top-up alarm stays quiet before it is raised again while its cause lasts.
const STABILITY_TOP_UP_ALARM_REPEAT_SECS: i64 = 86_400;
/// Regular ticks a tracked channel may go without books before its daily alarm.
const BOOKS_NOT_STARTED_TICKS: u32 = 60;
/// How many times an event waits a second for the node to answer about a top-up before it is handled anyway.
const TOP_UP_LOOKUP_ATTEMPTS: u32 = 3;

/// A fresh keysend preimage and the id LDK Node gives the payment, which is the preimage's SHA-256. None if the system gives no randomness.
fn new_keysend_preimage() -> Option<(String, String)> {
    use bitcoin_hashes::{sha256, Hash};
    use ring::rand::SecureRandom;
    let mut preimage = [0u8; 32];
    ring::rand::SystemRandom::new().fill(&mut preimage).ok()?;
    Some((hex::encode(preimage), sha256::Hash::hash(&preimage).to_string()))
}

/// What a claim did with a payment: it was not a top-up on the way, it was booked, or its channel row was not found and it stays on the way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopUpSettlement {
    NotOnTheWay,
    Booked,
    ChannelMissing,
}

/// Whether a received payment is dealt with, or must be handled again because LDK Server didn't answer a call its decision needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Handled {
    Done,
    Retry,
}

/// A successfully dispatched wake notification and the channel snapshot that triggered it.
/// `user_channel_id` is the stable logical identity; `channel_id` is retained for audit context.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WakeSettlementRequest {
    pub user_channel_id: u128,
    pub channel_id: String,
    pub counterparty: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct WakeNotificationRequest {
    pub node_id: String,
    pub direction: String,
    pub settlement: Option<WakeSettlementRequest>,
}

#[derive(Default)]
pub(crate) struct StabilityTickPlan {
    pub notifications: Vec<WakeNotificationRequest>,
}

/// Which channels a stability pass covers.
#[derive(Clone, Copy)]
pub(crate) enum TickScope<'a> {
    /// The regular 60s tick over every stable channel.
    All,
    /// A settlement-only pass for a peer that just reconnected after a wake push.
    WokenPeer(&'a str),
}

/// In-memory list of stable channels plus a handle to the shared sqlite channels table.
pub struct StableChannelManager {
    pub stable_channels: Vec<StableChannel>,
    /// Shadow mode by default; this flag never changes settlement/reconciliation behavior.
    pub enforce_max_stabilization: bool,
    db: Arc<Database>,
    data_dir: PathBuf,
    /// The durable event inbox, for forwards still waiting in it.
    event_inbox: Option<Arc<crate::event_inbox::Inbox>>,
    /// Splice events still awaiting a usable snapshot or a committed correction.
    pending_splices: std::collections::HashMap<u128, Option<String>>,
    /// Daily counts of records of channels that never became usable, and of connection changes.
    pub(crate) record_limits: crate::record_limits::RecordLimits,
    /// Listed channels, not ready yet, whose confirmed funding is known to have an opening record.
    openings_on_record: std::collections::HashSet<String>,
    pending_book_updates: std::collections::HashMap<u128, PendingBookUpdate>,
    /// Per-channel last logged stability outcome + value, so run_tick only audits on state-change.
    stability_throttle: std::collections::HashMap<u128, (String, f64)>,
    /// Per-channel open balance check for the balance-truth backstop debounce (ignores transient in-flight HTLCs).
    spend_debounce: std::collections::HashMap<u128, SpendCheck>,
    /// Per-channel categories the books pass last logged, so a disagreement is logged once until it changes.
    books_log_throttle: std::collections::HashMap<u128, String>,
    /// Per-channel sats by which native from the books last differed from the stored native, so it is logged once until it changes.
    books_native_throttle: std::collections::HashMap<u128, u64>,
    /// The settled reading each channel without books had on the last books pass; the next pass anchors only if it reads the same.
    books_anchor_candidates: std::collections::HashMap<u128, (u64, ForwardCursor)>,
    /// Regular ticks each tracked channel has gone without books, for the alarm when they never start.
    books_waiting_ticks: std::collections::HashMap<u128, u32>,
    /// The books' LDK reads and whether one ran out since a tick's read last succeeded.
    books_reads: crate::books::BooksReads,
    /// Set by a regular tick's plan that ran through, and taken by the books' part of that tick.
    books_due: bool,
    /// When each alarm for a top-up that keeps waiting was last raised, by (payment id, alarm), so it repeats daily and not every tick.
    top_up_alarms: std::collections::HashMap<(String, &'static str), i64>,
    /// Whether the last pass over the top-ups on the way could not read them or could not ask the node about one of them.
    top_up_lookup_failed: bool,
    /// Top-ups the last pass could not ask the node about or could not book, as (payment id, channel).
    top_ups_unresolved: Vec<(String, String)>,
    /// Whether the unreadable list of top-ups has been reported for the current episode.
    top_ups_unreadable_reported: bool,
    /// Channels awaiting a startup SYNC or retry. Accepted attempts and terminal outcomes are
    /// persisted in settlement_payments; this set also covers failures before an ID is recorded.
    startup_sync_pending: std::collections::HashSet<u128>,
    startup_sync_initialized: bool,
    /// Channels whose failure-driven SYNC retries stopped at the cap, audited once each.
    sync_retry_exhausted: std::collections::HashSet<u128>,
    /// Usable channels that cannot carry a 1 msat SYNC, by block reason; audited once per (channel, reason).
    sync_retry_blocked_reported: std::collections::HashSet<(u128, &'static str)>,
    /// Whether the channel list has been loaded from the database and the node since start; until then no event, tick or edit acts on it.
    hydrated: bool,
    /// A ready channel could not be registered or its row could not be read, so the next tick loads the list again.
    reconcile_wanted: bool,
}

/// Outcome of a `release_stability_payment` call. `needs_acknowledgement` means nothing was done yet: `status` holds the channel's figures and what the answer would do, for the operator to confirm.
#[derive(Debug, PartialEq)]
pub struct ReleaseOutcome {
    pub ok: bool,
    pub status: String,
    pub needs_acknowledgement: bool,
}

/// Outcome of an `edit_stable_channel` call.
#[derive(Debug, PartialEq)]
pub struct EditOutcome {
    pub ok: bool,
    pub status: String,
}

impl StableChannelManager {
    /// Keep the next event with its caller until earlier corrections commit. Return the lock
    /// itself so a tick or settings edit cannot overtake the event after the check.
    pub(crate) async fn lock_for_event<'a>(
        manager: &'a tokio::sync::Mutex<Self>,
        ldk: &dyn LdkServerCalls,
    ) -> tokio::sync::MutexGuard<'a, Self> {
        let mut load_retry = std::time::Duration::from_secs(1);
        loop {
            let mut mgr = manager.lock().await;
            let price = stable_channels::price_feeds::get_fresh_cached_price_no_fetch();
            if !mgr.hydrated {
                // An event handled against a list that is not loaded could register a tracked channel again at $0.
                mgr.reconcile_from_grpc(ldk, price).await;
            }
            if mgr.hydrated && mgr.retry_pending_reconciliations(ldk, price).await {
                return mgr;
            }
            let wait = if mgr.hydrated {
                std::time::Duration::from_secs(1)
            } else {
                let wait = load_retry;
                load_retry = (load_retry * 2).min(std::time::Duration::from_secs(30));
                wait
            };
            drop(mgr);
            tokio::time::sleep(wait).await;
        }
    }

    /// lock_for_event, then book any top-up whose outcome event was missed, so the handler does not read its sats as spare balance. A node that cannot be asked is retried briefly before the event is handled anyway.
    pub(crate) async fn lock_for_event_with_top_ups_resolved<'a>(
        manager: &'a tokio::sync::Mutex<Self>,
        ldk: &dyn LdkServerCalls,
    ) -> tokio::sync::MutexGuard<'a, Self> {
        let mut attempt = 1;
        loop {
            let mut mgr = Self::lock_for_event(manager, ldk).await;
            mgr.resolve_top_ups_in_flight(ldk).await;
            if !mgr.top_up_lookup_failed {
                return mgr;
            }
            if attempt >= TOP_UP_LOOKUP_ATTEMPTS {
                mgr.report_top_ups_unresolved_at_event();
                return mgr;
            }
            attempt += 1;
            drop(mgr);
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }
    }

    fn persist_pending_book_update(&mut self, uid: u128) -> bool {
        let Some(pending) = self.pending_book_updates.get(&uid).cloned() else {
            return true;
        };
        let Some(idx) = self
            .stable_channels
            .iter()
            .position(|sc| sc.user_channel_id == uid)
        else {
            self.pending_book_updates.remove(&uid);
            self.pending_splices.remove(&uid);
            return true;
        };
        let sc = &pending.proposed;
        if let Err(error) = self.db.save_channel(
            &pending.channel_id,
            &uid.to_string(),
            sc.expected_usd.0,
            sc.backing_sats,
            sc.native_sats,
            sc.note.as_deref(),
        ) {
            tracing::error!(
                "[stable] pending {} save failed: {}",
                pending.context,
                error
            );
            stable_channels::audit::audit_event(
                "DB_WRITE_FAILED",
                serde_json::json!({
                    "op": "save_channel", "context": pending.context,
                    "channel_id": pending.channel_id, "user_channel_id": uid.to_string(),
                    "error": error.to_string(),
                }),
            );
            return false;
        }
        self.stable_channels[idx] = pending.proposed;
        self.pending_book_updates.remove(&uid);
        self.pending_splices.remove(&uid);
        // The backstop already left its check as the saved books need it.
        if pending.context != "backstop" {
            self.spend_debounce.remove(&uid);
        }
        for (event, data) in pending.audits {
            stable_channels::audit::audit_event(event, data);
        }
        if pending.needs_sync {
            self.startup_sync_pending.insert(uid);
        }
        true
    }

    async fn retry_pending_reconciliations(
        &mut self,
        ldk: &dyn LdkServerCalls,
        price: f64,
    ) -> bool {
        if self.pending_book_updates.is_empty() && self.pending_splices.is_empty() {
            return true;
        }
        let updates: Vec<_> = self.pending_book_updates.keys().copied().collect();
        for uid in updates {
            self.persist_pending_book_update(uid);
        }
        let splices = self.pending_splices.clone();
        for (uid, funding_txo) in splices {
            if !self.pending_book_updates.contains_key(&uid) {
                self.handle_channel_ready_splice(uid, funding_txo.as_deref(), ldk, price)
                    .await;
            }
        }
        self.retry_startup_sync(ldk).await;
        // Only a calculated correction is an ordering barrier. A splice with no snapshot
        // must not hold the event stream: a later ChannelClosed may be what removes it.
        self.pending_book_updates.is_empty()
    }

    pub fn data_dir(&self) -> &std::path::Path {
        &self.data_dir
    }

    pub(crate) fn unix_time_secs() -> i64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
            .min(i64::MAX as u64) as i64
    }

    async fn send_pending_trade_response(
        db: &Database,
        ldk: &dyn LdkServerCalls,
        response: &PendingTradeResponse,
    ) {
        let now = Self::unix_time_secs();
        match db.reserve_trade_response_attempt(
            &response.inbound_payment_id,
            response.attempts,
            now,
        ) {
            Ok(true) => {}
            Ok(false) => return,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "DB_WRITE_FAILED",
                    serde_json::json!({
                        "op": "reserve_trade_response_attempt",
                        "trade_payment_id": response.inbound_payment_id,
                        "error": error.to_string(),
                    }),
                );
                return;
            }
        }
        let send = ldk
            .spontaneous_send(SpontaneousSendRequest {
                amount_msat: 1,
                node_id: response.counterparty.clone(),
                route_parameters: None,
                preimage: None,
                custom_tlvs: vec![CustomTlvRecord {
                    type_num: stable_channels::constants::STABLE_CHANNEL_TLV_TYPE,
                    value: response.response_envelope.clone().into_bytes().into(),
                }],
            })
            .await;
        match send {
            Ok(sent) if !sent.payment_id.is_empty() => {
                match db.mark_trade_response_in_flight(
                    &response.inbound_payment_id,
                    &sent.payment_id,
                ) {
                    Ok(true) => stable_channels::audit::audit_event(
                        "TRADE_RESPONSE_SENT",
                        serde_json::json!({
                            "trade_payment_id": response.inbound_payment_id,
                            "response_payment_id": sent.payment_id,
                            "attempt": response.attempts.saturating_add(1),
                        }),
                    ),
                    Ok(false) | Err(_) => stable_channels::audit::audit_event(
                        "TRADE_RESPONSE_PAYMENT_ID_PERSIST_FAILED",
                        serde_json::json!({
                            "trade_payment_id": response.inbound_payment_id,
                            "response_payment_id": sent.payment_id,
                        }),
                    ),
                }
            }
            result => stable_channels::audit::audit_event(
                "TRADE_RESPONSE_SEND_FAILED",
                serde_json::json!({
                    "trade_payment_id": response.inbound_payment_id,
                    "attempt": response.attempts.saturating_add(1),
                    "error": result.err().map(|error| error.to_string()),
                }),
            ),
        }
    }

    /// Reconcile uncertain sends, expire 14-day obligations, prune 30-day response bytes, and
    /// deliver all currently due decisions. Every send is reserved durably first.
    pub async fn retry_pending_trade_responses(db: &Database, ldk: &dyn LdkServerCalls) {
        let in_flight = db
            .in_flight_trade_response_payment_ids()
            .unwrap_or_default();
        for payment_id in in_flight {
            let payment = ldk
                .get_payment_details(GetPaymentDetailsRequest {
                    payment_id: payment_id.clone(),
                })
                .await
                .ok()
                .and_then(|response| response.payment);
            match payment.as_ref().map(|payment| payment.status) {
                Some(status) if status == PaymentStatus::Succeeded as i32 => {
                    let _ = db.mark_trade_response_delivered(
                        &payment_id,
                        Self::unix_time_secs(),
                    );
                    // A response whose event was missed reaches the books as its event would have booked it.
                    Self::book_lsp_payment(db, &payment_id, payment.and_then(|payment| payment.amount_msat));
                }
                Some(status) if status == PaymentStatus::Failed as i32 => {
                    let _ = db.mark_trade_response_failed(&payment_id, Self::unix_time_secs());
                }
                _ => {}
            }
        }
        let now = Self::unix_time_secs();
        let _ = db.abandon_expired_trade_responses(now);
        let _ = db.prune_trade_response_details(now);
        let responses = match db.due_trade_responses(now, 32) {
            Ok(responses) => responses,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "DB_READ_FAILED",
                    serde_json::json!({
                        "op": "due_trade_responses",
                        "error": error.to_string(),
                    }),
                );
                return;
            }
        };
        for response in responses {
            Self::send_pending_trade_response(db, ldk, &response).await;
        }
    }

    /// The identifier a client correlates a trade result by: the payment hash of its own keysend.
    /// ldk-node >= 0.8 gives inbound payments an id distinct from the hash (older versions used
    /// the hash itself), so the LDK id stays our internal key and the hash goes on the wire.
    /// Fails only when LDK Server didn't answer, since the id it would fall back to is one the wallet can't match.
    async fn correlation_payment_id(ldk: &dyn LdkServerCalls, inbound_payment_id: &str) -> Result<String, LdkServerError> {
        use ldk_server_client::ldk_server_grpc::types::payment_kind::Kind;
        let details = match ldk.get_payment_details(GetPaymentDetailsRequest { payment_id: inbound_payment_id.to_string() }).await {
            Err(e) if crate::ldk_client::unanswered(&e) => return Err(e),
            details => details.ok(),
        };
        Ok(details
            .and_then(|response| response.payment)
            .and_then(|payment| payment.kind)
            .and_then(|kind| kind.kind)
            .and_then(|kind| match kind {
                Kind::Bolt11(bolt11) => Some(bolt11.hash),
                Kind::Spontaneous(spontaneous) => Some(spontaneous.hash),
                Kind::Bolt12Offer(offer) => offer.hash,
                _ => None,
            })
            .filter(|hash| stable_channels::trade::is_payment_id(hash))
            .unwrap_or_else(|| inbound_payment_id.to_string()))
    }

    #[allow(clippy::too_many_arguments)]
    async fn reject_correlated_trade(
        &self,
        ldk: &dyn LdkServerCalls,
        inbound_payment_id: &str,
        correlation_payment_id: &str,
        trade_id: &str,
        request_hash: &str,
        channel_id: &str,
        user_channel_id: &str,
        counterparty: &str,
        reason: TradeRejectionReason,
    ) -> Handled {
        let decided_at = Self::unix_time_secs();
        let payload = crate::messages::build_trade_rejected_payload(
            channel_id,
            trade_id,
            correlation_payment_id,
            request_hash,
            reason,
            decided_at as u64,
        );
        let signature = match ldk
            .sign_message(SignMessageRequest {
                message: payload.as_bytes().to_vec().into(),
            })
            .await
        {
            Ok(response) => response.signature,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "TRADE_REJECTION_SIGN_FAILED",
                    serde_json::json!({
                        "trade_id": trade_id,
                        "reason_code": reason.as_str(),
                        "error": error.to_string(),
                    }),
                );
                // Nothing is decided yet, so the request can be handled again once LDK Server answers.
                return if crate::ldk_client::unanswered(&error) { Handled::Retry } else { Handled::Done };
            }
        };
        let envelope = crate::messages::build_envelope(payload, signature);
        match self.db.persist_trade_rejection(
            inbound_payment_id,
            trade_id,
            request_hash,
            channel_id,
            user_channel_id,
            counterparty,
            reason.as_str(),
            decided_at,
            &envelope,
        ) {
            Ok(true) => stable_channels::audit::audit_event(
                "TRADE_REJECTION_QUEUED",
                serde_json::json!({
                    "protocol_path": "hardened",
                    "user_channel_id": user_channel_id,
                    "channel_id": channel_id,
                    "trade_id": trade_id,
                    "trade_payment_id": inbound_payment_id,
                    "request_hash": request_hash,
                    "reason_code": reason.as_str(),
                }),
            ),
            Ok(false) => {}
            Err(error) => stable_channels::audit::audit_event(
                "DB_WRITE_FAILED",
                serde_json::json!({
                    "op": "persist_trade_rejection",
                    "trade_id": trade_id,
                    "error": error.to_string(),
                }),
            ),
        }
        Handled::Done
    }

    /// Book a claimed top-up: the database marks it settled and adds its sats in one transaction, then the cache follows.
    pub fn settle_stability_top_up(
        &mut self,
        payment_id: &str,
        amount_msat: Option<u64>,
        fee_paid_msat: Option<u64>,
    ) -> rusqlite::Result<TopUpSettlement> {
        let Some(claim) = self.db.claim_stability_top_up(payment_id, amount_msat, fee_paid_msat)? else {
            return Ok(TopUpSettlement::NotOnTheWay);
        };
        if claim.backing_sats_after.is_none() {
            // Nothing was written, so the top-up stays on the way and keeps a second one from being sent.
            if let Some(day) = self.top_up_alarm_due(payment_id, "channel_missing") {
                stable_channels::audit::audit_event(
                    "STABILITY_TOP_UP_BOOKING_FAILED",
                    serde_json::json!({
                        "payment_id": payment_id,
                        "user_channel_id": claim.user_channel_id,
                        "top_up_sats": claim.top_up_sats,
                        "reason": "channel_row_not_found",
                        "dedup_key": format!("lsp:stability-top-up-booking-failed:{payment_id}:{day}"),
                    }),
                );
            }
            return Ok(TopUpSettlement::ChannelMissing);
        }
        self.top_up_alarms.retain(|(id, _), _| id != payment_id);
        if claim.after_release {
            // Its sats did reach the user, so they are booked; whatever was paid in its place since is now above par.
            stable_channels::audit::audit_event(
                "STABILITY_TOP_UP_RELEASE_CONFLICT",
                serde_json::json!({
                    "payment_id": payment_id,
                    "user_channel_id": claim.user_channel_id,
                    "top_up_sats": claim.top_up_sats,
                    "released_as": "not_arrived",
                    "node_reports": "claimed",
                    "dedup_key": format!("lsp:stability-top-up-release-conflict:{payment_id}"),
                }),
            );
        }
        let uid = parse_user_channel_id(&claim.user_channel_id);
        if let Some(sc) = self.stable_channels.iter_mut().find(|sc| uid == Some(sc.user_channel_id)) {
            sc.backing_sats = sc.backing_sats.saturating_add(claim.booked_sats);
            // The cooldown counts from when the top-up was sent, so one claimed long afterwards can be followed up at once.
            sc.last_stability_payment = sc.last_stability_payment.max(claim.sent_at);
        }
        Ok(TopUpSettlement::Booked)
    }

    /// A failed top-up never reached the books, so it is only marked failed and the next tick decides afresh. Returns its channel, or None when the payment is not a top-up on the way.
    pub fn fail_stability_top_up(&mut self, payment_id: &str) -> rusqlite::Result<Option<String>> {
        let Some(user_channel_id) = self.db.fail_stability_top_up(payment_id)? else {
            return Ok(None);
        };
        self.top_up_alarms.retain(|(id, _), _| id != payment_id);
        if let Some(uid) = parse_user_channel_id(&user_channel_id) {
            self.stability_throttle.remove(&uid);
        }
        Ok(Some(user_channel_id))
    }

    /// The node reports a failure for a top-up already booked as claimed. Undoing it could deduct twice from books that have moved on, so it is only recorded for an operator.
    pub fn note_failure_of_booked_top_up(&mut self, payment_id: &str) {
        if let Ok(Some((user_channel_id, top_up_sats))) = self.db.booked_stability_top_up(payment_id) {
            stable_channels::audit::audit_event(
                "STABILITY_TOP_UP_FAILED_AFTER_BOOKING",
                serde_json::json!({
                    "payment_id": payment_id,
                    "user_channel_id": user_channel_id,
                    "top_up_sats": top_up_sats,
                    "dedup_key": format!("lsp:stability-top-up-failed-after-booking:{payment_id}"),
                }),
            );
        }
    }

    /// Whether this alarm for this top-up is due: never raised, or last raised a full repeat interval ago. Returns the day it is raised on, which keeps each repeat a separate record.
    fn top_up_alarm_due(&mut self, payment_id: &str, alarm: &'static str) -> Option<i64> {
        let now = Self::unix_time_secs();
        let last = self.top_up_alarms.entry((payment_id.to_owned(), alarm)).or_insert(i64::MIN);
        if now.saturating_sub(*last) < STABILITY_TOP_UP_ALARM_REPEAT_SECS {
            return None;
        }
        *last = now;
        Some(now / STABILITY_TOP_UP_ALARM_REPEAT_SECS)
    }

    /// An event is about to be handled without knowing these top-ups' outcomes, which can misstate their channels' books; record each so it is never silent.
    fn report_top_ups_unresolved_at_event(&mut self) {
        for (payment_id, user_channel_id) in std::mem::take(&mut self.top_ups_unresolved) {
            if let Some(day) = self.top_up_alarm_due(&payment_id, "lookup_failed") {
                stable_channels::audit::audit_event(
                    "STABILITY_TOP_UP_LOOKUP_FAILED",
                    serde_json::json!({
                        "payment_id": payment_id,
                        "user_channel_id": user_channel_id,
                        "attempts": TOP_UP_LOOKUP_ATTEMPTS,
                        "dedup_key": format!("lsp:stability-top-up-lookup-failed:{payment_id}:{day}"),
                    }),
                );
            }
        }
    }

    /// Whether a calculated correction for this channel is still unsaved; saving it later replaces the whole books, so nothing else may be booked first. A splice with no snapshot holds no books and is no barrier.
    fn correction_pending(&self, user_channel_id: &str) -> bool {
        parse_user_channel_id(user_channel_id).is_some_and(|uid| self.pending_book_updates.contains_key(&uid))
    }

    /// Whether a stability payment from the LSP to this channel still has no outcome; an unreadable answer counts as yes.
    fn stability_payment_pending(&self, uid: u128) -> bool {
        match self.db.channels_with_pending_stability_payment() {
            Ok(pending) => pending.iter().any(|id| parse_user_channel_id(id) == Some(uid)),
            Err(e) => {
                error!("[stable] pending stability payment lookup failed: {}", e);
                true
            }
        }
    }

    /// Record that a top-up keeps waiting, again each day it lasts. `needs_release` means the node will not report on it: it has no record of it, or still cannot be asked once the payment is too old to be in flight.
    fn report_waiting_top_up(&mut self, payment_id: &str, user_channel_id: &str, needs_release: bool, age_secs: i64) {
        if needs_release {
            if let Some(day) = self.top_up_alarm_due(payment_id, "outcome_unknown") {
                // No outcome will come from the node, so an operator's release ends the wait; with a lost record the payment itself may still be in the channel.
                stable_channels::audit::audit_event(
                    "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN",
                    serde_json::json!({
                        "payment_id": payment_id,
                        "user_channel_id": user_channel_id,
                        "age_secs": age_secs,
                        "dedup_key": format!("lsp:stability-top-up-outcome-unknown:{payment_id}:{day}"),
                    }),
                );
            }
        } else if age_secs > STABILITY_TOP_UP_STALE_SECS {
            if let Some(day) = self.top_up_alarm_due(payment_id, "still_pending") {
                // Waiting is still right, since it may yet be claimed or fail, but the channel gets no other top-up meanwhile and an operator should know.
                stable_channels::audit::audit_event(
                    "STABILITY_TOP_UP_DEFERRED_STILL_PENDING",
                    serde_json::json!({
                        "payment_id": payment_id,
                        "user_channel_id": user_channel_id,
                        "age_secs": age_secs,
                        "dedup_key": format!("lsp:stability-top-up-still-pending:{payment_id}:{day}"),
                    }),
                );
            }
        }
    }

    /// Ask the node about every top-up still on the way and book the ones it reports claimed or failed. Returns the channels that still have one outstanding, or None when that cannot be established.
    pub(crate) async fn resolve_top_ups_in_flight(
        &mut self,
        ldk: &dyn LdkServerCalls,
    ) -> Option<std::collections::HashSet<u128>> {
        self.top_up_lookup_failed = false;
        self.top_ups_unresolved.clear();
        let top_ups = match self.db.stability_top_ups_in_flight() {
            Ok(top_ups) => top_ups,
            Err(error) => {
                tracing::error!("[stable] failed to list top-ups in flight: {}", error);
                self.top_up_lookup_failed = true;
                if !std::mem::replace(&mut self.top_ups_unreadable_reported, true) {
                    // Until the list can be read no top-up is sent or booked for any channel.
                    stable_channels::audit::audit_event(
                        "STABILITY_TOP_UP_LOOKUP_FAILED",
                        serde_json::json!({ "reason": "top_ups_unreadable", "error": error.to_string() }),
                    );
                }
                return None;
            }
        };
        self.top_ups_unreadable_reported = false;
        let now = Self::unix_time_secs();
        let mut outstanding = std::collections::HashSet::new();
        for top_up in top_ups {
            let payment_id = top_up.payment_id.as_str();
            if self.correction_pending(&top_up.user_channel_id) {
                outstanding.extend(parse_user_channel_id(&top_up.user_channel_id));
                continue;
            }
            let payment = match ldk
                .get_payment_details(GetPaymentDetailsRequest { payment_id: payment_id.to_owned() })
                .await
            {
                Ok(response) => response.payment,
                Err(error) => {
                    tracing::warn!("[stable] top-up lookup failed for {}: {}", payment_id, error);
                    self.top_up_lookup_failed = true;
                    self.top_ups_unresolved.push((payment_id.to_owned(), top_up.user_channel_id.clone()));
                    outstanding.extend(parse_user_channel_id(&top_up.user_channel_id));
                    // A node that cannot be asked may still hold the payment; only once it is too old to be in flight does waiting lead nowhere.
                    let age_secs = now.saturating_sub(top_up.recorded_at);
                    self.report_waiting_top_up(payment_id, &top_up.user_channel_id, age_secs > TOP_UP_MAX_IN_FLIGHT_SECS, age_secs);
                    continue;
                }
            };
            let status = payment.as_ref().map(|payment| payment.status);
            let resolved = if status == Some(PaymentStatus::Succeeded as i32) {
                let payment = payment.unwrap_or_default();
                self.settle_stability_top_up(payment_id, payment.amount_msat, payment.fee_paid_msat)
                    .map(|settlement| settlement != TopUpSettlement::ChannelMissing)
            } else if status == Some(PaymentStatus::Failed as i32) {
                self.fail_stability_top_up(payment_id).map(|_| true)
            } else {
                self.report_waiting_top_up(payment_id, &top_up.user_channel_id, status.is_none(), now.saturating_sub(top_up.recorded_at));
                Ok(false)
            };
            match resolved {
                Ok(true) => {}
                Ok(false) => outstanding.extend(parse_user_channel_id(&top_up.user_channel_id)),
                Err(error) => {
                    stable_channels::audit::audit_event(
                        "DB_WRITE_FAILED",
                        serde_json::json!({ "op": "resolve_stability_top_up", "payment_id": payment_id, "user_channel_id": top_up.user_channel_id, "error": error.to_string() }),
                    );
                    // The outcome is known but not booked: an event must wait for it like for a failed lookup.
                    self.top_up_lookup_failed = true;
                    self.top_ups_unresolved.push((payment_id.to_owned(), top_up.user_channel_id.clone()));
                    outstanding.extend(parse_user_channel_id(&top_up.user_channel_id));
                }
            }
        }
        self.resolve_legacy_stability_payments(ldk).await;
        Some(outstanding)
    }

    /// Apply a missed outcome to top-ups an older daemon booked when it sent them, the way their events would have, so such a row cannot stay pending forever.
    async fn resolve_legacy_stability_payments(&mut self, ldk: &dyn LdkServerCalls) {
        let pending = match self.db.legacy_stability_payments_pending() {
            Ok(pending) => pending,
            Err(error) => {
                tracing::error!("[stable] failed to list legacy stability payments: {}", error);
                return;
            }
        };
        let now = Self::unix_time_secs();
        for (payment_id, user_channel_id, recorded_at) in pending {
            if self.correction_pending(&user_channel_id) {
                continue;
            }
            let payment = match ldk
                .get_payment_details(GetPaymentDetailsRequest { payment_id: payment_id.clone() })
                .await
            {
                Ok(response) => response.payment,
                Err(error) => {
                    tracing::warn!("[stable] stability payment lookup failed for {}: {}", payment_id, error);
                    self.top_up_lookup_failed = true;
                    self.top_ups_unresolved.push((payment_id.clone(), user_channel_id.clone()));
                    let age_secs = now.saturating_sub(recorded_at);
                    self.report_waiting_top_up(&payment_id, &user_channel_id, age_secs > TOP_UP_MAX_IN_FLIGHT_SECS, age_secs);
                    continue;
                }
            };
            let Some(payment) = payment else {
                self.report_waiting_top_up(&payment_id, &user_channel_id, true, now.saturating_sub(recorded_at));
                continue;
            };
            if payment.status == PaymentStatus::Failed as i32 {
                self.handle_failed_stability_payment(&payment_id);
            } else if payment.status == PaymentStatus::Succeeded as i32 {
                if let Err(error) = self.db.mark_settlement_succeeded(&payment_id, payment.amount_msat, payment.fee_paid_msat, Some("outbound")) {
                    stable_channels::audit::audit_event(
                        "DB_WRITE_FAILED",
                        serde_json::json!({ "op": "mark_settlement_succeeded", "payment_id": payment_id, "user_channel_id": user_channel_id, "error": error.to_string() }),
                    );
                }
                // The node says it arrived, so the books take it as its event would have.
                Self::book_lsp_payment(&self.db, &payment_id, payment.amount_msat);
            } else {
                self.report_waiting_top_up(&payment_id, &user_channel_id, false, now.saturating_sub(recorded_at));
            }
        }
    }

    /// Undo a failed top-up that an older daemon booked when it was sent. The database does the compare-and-swap; the cache is restored only while it still holds that exact state.
    pub fn handle_failed_stability_payment(
        &mut self,
        payment_id: &str,
    ) -> Option<stable_channels::db::StabilityRollback> {
        let rollback = match self.db.rollback_failed_stability_settlement(payment_id) {
            Ok(value) => value?,
            Err(error) => {
                tracing::error!(
                    "[stable] failed-payment rollback lookup failed for {}: {}",
                    payment_id,
                    error
                );
                stable_channels::audit::audit_event(
                    "DB_WRITE_FAILED",
                    serde_json::json!({
                        "op": "rollback_failed_stability_settlement",
                        "payment_id": payment_id,
                        "error": error.to_string(),
                    }),
                );
                return None;
            }
        };

        if rollback.applied {
            let rollback_user_channel_id = parse_user_channel_id(&rollback.user_channel_id);
            if let Some(sc) = self
                .stable_channels
                .iter_mut()
                .find(|sc| rollback_user_channel_id == Some(sc.user_channel_id))
            {
                if sc.backing_sats == rollback.backing_sats_after
                    && sc.native_sats == rollback.native_sats_before
                    && sc.expected_usd.0 == rollback.expected_usd
                {
                    sc.backing_sats = rollback.backing_sats_before;
                    sc.native_sats = rollback.native_sats_before;
                    sc.native_channel_btc = Bitcoin::from_sats(sc.native_sats);
                    sc.last_stability_payment = rollback.last_stability_payment_before;
                }
            }
            self.stability_throttle
                .remove(&rollback_user_channel_id.unwrap_or_default());
        }

        Some(rollback)
    }

    pub fn new(db: Arc<Database>, data_dir: PathBuf) -> Self {
        Self {
            stable_channels: Vec::new(),
            enforce_max_stabilization: false,
            db,
            data_dir,
            event_inbox: None,
            pending_splices: std::collections::HashMap::new(),
            record_limits: crate::record_limits::RecordLimits::default(),
            openings_on_record: std::collections::HashSet::new(),
            pending_book_updates: std::collections::HashMap::new(),
            stability_throttle: std::collections::HashMap::new(),
            spend_debounce: std::collections::HashMap::new(),
            books_log_throttle: std::collections::HashMap::new(),
            books_native_throttle: std::collections::HashMap::new(),
            books_anchor_candidates: std::collections::HashMap::new(),
            books_waiting_ticks: std::collections::HashMap::new(),
            books_reads: crate::books::BooksReads::default(),
            books_due: false,
            top_up_alarms: std::collections::HashMap::new(),
            top_up_lookup_failed: false,
            top_ups_unresolved: Vec::new(),
            top_ups_unreadable_reported: false,
            startup_sync_pending: std::collections::HashSet::new(),
            startup_sync_initialized: false,
            sync_retry_exhausted: std::collections::HashSet::new(),
            sync_retry_blocked_reported: std::collections::HashSet::new(),
            hydrated: false,
            reconcile_wanted: false,
        }
    }

    /// Lets the books count forwards still waiting in the durable event inbox.
    pub(crate) fn attach_event_inbox(&mut self, inbox: Arc<crate::event_inbox::Inbox>) {
        self.event_inbox = Some(inbox);
    }

    #[cfg(test)]
    pub(crate) fn has_event_inbox(&self) -> bool {
        self.event_inbox.is_some()
    }

    /// Whether the channel list has been loaded since start.
    pub fn is_hydrated(&self) -> bool {
        self.hydrated
    }

    /// The node ids, in lowercase hex, of every peer with a loaded channel; None until the list has loaded.
    pub fn channel_peer_ids(&self) -> Option<std::collections::HashSet<String>> {
        self.hydrated.then(|| self.stable_channels.iter().map(|sc| sc.counterparty.to_string().to_ascii_lowercase()).collect())
    }

    /// Validate, patch expected_usd/note (Some sets, None keeps prior, both-None-no-prior rejected), persist, and update the cache.
    pub async fn edit_stable_channel(
        &mut self,
        channel_id: &str,
        expected_usd_in: Option<f64>,
        note_in: Option<String>,
        ldk_server: &dyn LdkServerCalls,
        btc_price: f64,
    ) -> EditOutcome {
        if expected_usd_in.is_some_and(|usd| !usd.is_finite() || usd < 0.0) {
            return EditOutcome {
                ok: false,
                status: "The target must be a number of dollars, zero or more".to_owned(),
            };
        }
        if !self.hydrated {
            return EditOutcome {
                ok: false,
                status: "Channels are still loading; retry the edit shortly".to_owned(),
            };
        }
        if !self.retry_pending_reconciliations(ldk_server, btc_price).await {
            return EditOutcome {
                ok: false,
                status: "Balance correction is pending; retry the edit after it is saved".to_owned(),
            };
        }
        let channels_resp = match ldk_server.list_channels(ListChannelsRequest {}).await {
            Ok(r) => r,
            Err(e) => {
                error!("[stable] list_channels gRPC failed: {}", e);
                return EditOutcome {
                    ok: false,
                    status: format!("list_channels failed: {}", e),
                };
            }
        };

        let Some(channel) = channels_resp
            .channels
            .into_iter()
            .find(|c| c.channel_id == channel_id)
        else {
            return EditOutcome {
                ok: false,
                status: format!("No channel matching: {}", channel_id),
            };
        };

        // Snapshot of any existing record for patch fallback.
        let user_channel_id_str = channel.user_channel_id.clone();
        let prior = self
            .stable_channels
            .iter()
            .find(|sc| format!("{}", sc.user_channel_id) == user_channel_id_str);
        // A channel missing from memory keeps its saved target, note and books.
        let saved = match prior {
            Some(_) => None,
            None => match self.db.load_channel_any_notation(&user_channel_id_str) {
                Ok(saved) => saved,
                Err(e) => {
                    return EditOutcome {
                        ok: false,
                        status: format!("DB read failed: {}", e),
                    };
                }
            },
        };

        let prior_target = prior.map(|p| p.expected_usd.0).or(saved.as_ref().map(|r| r.expected_usd));
        let prior_note = prior.and_then(|p| p.note.clone()).or_else(|| saved.as_ref().and_then(|r| r.note.clone()));
        let prior_books = prior.map(|p| (p.backing_sats, p.native_sats)).or(saved.as_ref().map(|r| (r.backing_sats, r.native_sats)));

        if expected_usd_in.is_some() {
            if btc_price <= 0.0 {
                return EditOutcome {
                    ok: false,
                    status: "BTC price is unavailable; retry the target edit shortly".to_owned(),
                };
            }
            // A target edit re-derives backing from the price, which would count a top-up still on the way as already received.
            let payment_pending = parse_user_channel_id(&user_channel_id_str).is_some_and(|uid| self.stability_payment_pending(uid));
            if payment_pending {
                return EditOutcome {
                    ok: false,
                    status: "A stability payment to this channel is still on the way; retry the target edit once it settles".to_owned(),
                };
            }
        }

        let expected_usd_f = match (expected_usd_in, prior_target) {
            (Some(v), _) => v,
            (None, Some(prev)) => prev,
            (None, None) => 0.0,
        };
        let note = match (note_in.clone(), prior_note) {
            (Some(s), _) => Some(s),
            (None, Some(prev)) => Some(prev),
            (None, None) => None,
        };

        if expected_usd_in.is_none() && note_in.is_none() && prior.is_none() && saved.is_none() {
            return EditOutcome {
                ok: false,
                status: "No changes provided".to_string(),
            };
        }

        let expected_usd = USD::from_f64(expected_usd_f);
        let expected_btc = Bitcoin::from_usd(expected_usd, btc_price);

        let (our_balance_sats, their_balance_sats) = channel_peer_balances(&channel);

        let stable_provider_btc = Bitcoin::from_sats(our_balance_sats);
        let stable_receiver_btc = Bitcoin::from_sats(their_balance_sats);
        let stable_provider_usd = USD::from_bitcoin(stable_provider_btc, btc_price);
        let stable_receiver_usd = USD::from_bitcoin(stable_receiver_btc, btc_price);

        let (backing_sats, native_sats) = match (expected_usd_in, prior_books) {
            // A note says nothing about the allocation, so the books stay as they are.
            (None, Some(books)) => books,
            _ => {
                let backing_sats = if btc_price > 0.0 {
                    ((expected_usd_f / btc_price) * 100_000_000.0) as u64
                } else {
                    0
                };
                (backing_sats, their_balance_sats.saturating_sub(backing_sats))
            }
        };

        // Manual target increases are trade-entry too. Notes/reductions and settlement
        // reconciliation must remain possible for a drift-inflated position.
        if expected_usd_in.is_some()
            && max_stabilization_rejected(
                self.enforce_max_stabilization,
                &channel,
                prior_target.unwrap_or(0.0),
                expected_usd_f,
                backing_sats,
                "edit",
            )
        {
            return EditOutcome {
                ok: false,
                status: TradeRejectionReason::InsufficientCapacity
                    .user_message()
                    .to_string(),
            };
        }

        let user_channel_id_u128 = parse_user_channel_id(&user_channel_id_str).unwrap_or(0);

        let new_sc = build_stable_channel(
            &channel,
            user_channel_id_u128,
            expected_usd,
            expected_btc,
            stable_provider_btc,
            stable_receiver_btc,
            stable_provider_usd,
            stable_receiver_usd,
            backing_sats,
            native_sats,
            note.clone(),
            btc_price,
            self.data_dir.clone(),
        );

        if let Err(e) = self.db.save_channel(
            &channel.channel_id,
            &user_channel_id_str,
            expected_usd_f,
            backing_sats,
            native_sats,
            note.as_deref(),
        ) {
            return EditOutcome {
                ok: false,
                status: format!("DB write failed: {}", e),
            };
        }

        self.stable_channels
            .retain(|sc| format!("{}", sc.user_channel_id) != user_channel_id_str);
        self.stable_channels.push(new_sc);
        if expected_usd_in.is_some() {
            // New books set from the live balance start any open spend check over.
            self.spend_debounce.remove(&user_channel_id_u128);
        }

        info!(
            "[stable] edited channel={} user_channel_id={} expected_usd={}",
            channel_id, user_channel_id_str, expected_usd_f
        );

        stable_channels::audit::audit_event(
            "STABLE_EDITED",
            serde_json::json!({
                "channel_id": channel_id,
                "user_channel_id": user_channel_id_str,
                "target_usd": expected_usd_f,
                "note": note,
            }),
        );

        EditOutcome {
            ok: true,
            status: format!("Set expected_usd={} on channel {}", expected_usd_f, channel_id),
        }
    }

    /// Operator action for a stability payment the node will not report on: count it as arrived, or as not arrived once it is too old to still be in flight. Whatever the node does report is applied first, a payment it holds is left alone, one it cannot be asked about is left alone until it is that old, and a call without `acknowledged` only returns the figures.
    pub async fn release_stability_payment(
        &mut self,
        payment_id: &str,
        arrived: bool,
        acknowledged: bool,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) -> ReleaseOutcome {
        let refused = |status: String| ReleaseOutcome { ok: false, status, needs_acknowledgement: false };
        if !self.hydrated {
            return refused("Channels are still loading; retry the release shortly".to_owned());
        }
        if !self.retry_pending_reconciliations(ldk, btc_price).await {
            return refused("Balance correction is pending; retry the release after it is saved".to_owned());
        }
        // Nothing is released without a node that answers; its channel list also gives the live balance the operator is shown.
        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(response) => response.channels,
            Err(e) => return refused(format!("list_channels failed: {}", e)),
        };
        self.resolve_top_ups_in_flight(ldk).await;
        let waiting = self.db.stability_top_ups_in_flight().and_then(|top_ups| {
            let legacy = self.db.legacy_stability_payments_pending()?;
            Ok(top_ups
                .into_iter()
                .find(|top_up| top_up.payment_id == payment_id)
                .map(|top_up| (top_up.user_channel_id, Some(top_up.top_up_sats.saturating_sub(top_up.offset_sats)), top_up.recorded_at))
                .or_else(|| legacy.into_iter().find(|(id, _, _)| id == payment_id).map(|(_, user_channel_id, recorded_at)| (user_channel_id, None, recorded_at))))
        });
        let (user_channel_id, top_up_sats, recorded_at) = match waiting {
            Ok(Some(found)) => found,
            Ok(None) => return refused("No stability payment with that id is waiting for an outcome".to_owned()),
            Err(e) => return refused(format!("DB read failed: {}", e)),
        };
        if self.correction_pending(&user_channel_id) {
            return refused("Balance correction is pending; retry the release after it is saved".to_owned());
        }
        // Seconds the payment could still be in flight; negative once it is too old to be.
        let in_flight_secs_left = TOP_UP_MAX_IN_FLIGHT_SECS.saturating_sub(Self::unix_time_secs().saturating_sub(recorded_at));
        // A payment the node holds can still land, so it is never released. Only its answer that it has no record goes on, or a failed lookup once the payment is too old to be in flight.
        let node_answer = match ldk.get_payment_details(GetPaymentDetailsRequest { payment_id: payment_id.to_owned() }).await {
            Ok(response) => match response.payment.map(|payment| payment.status) {
                None => "no_record",
                Some(status) if status == PaymentStatus::Succeeded as i32 => {
                    return refused("The node reports this payment claimed, so it is not released; the next stability check books it, or it is booked once its channel record can be found".to_owned());
                }
                Some(status) if status == PaymentStatus::Failed as i32 => {
                    return refused("The node reports this payment failed, so it is not released; the next stability check drops it".to_owned());
                }
                Some(_) => {
                    return refused("The node still holds this payment; it is booked or dropped by itself once the node reports its outcome".to_owned());
                }
            },
            // A failed lookup says nothing about a payment the node may still hold; one too old to be in flight can no longer land, so the operator decides as for a lost record.
            Err(e) if in_flight_secs_left >= 0 => {
                return refused(format!("The node could not be asked about this payment ({}), so it may still hold it; it can be released once the node answers that it has no record of it, or once the payment is 14 days old", e));
            }
            Err(_) => "lookup_failed",
        };
        // No record means the node lost it, not that the payment is gone: it can sit in the channel until it expires, and replacing it before then could pay twice.
        if !arrived && in_flight_secs_left >= 0 {
            return refused(format!(
                "This payment may still be in flight, so it can be counted as not arrived only once it is 14 days old, in about {} day(s); it can be counted as arrived as soon as the channel's balance shows it",
                ((in_flight_secs_left + 86_399) / 86_400).max(1),
            ));
        }
        let uid = parse_user_channel_id(&user_channel_id);
        let channel = channels.iter().find(|c| uid.is_some() && parse_user_channel_id(&c.user_channel_id) == uid);
        let their_sats = channel.map(|c| channel_peer_balances(c).1);
        // Sats in neither side's balance: where a payment still in flight would be, along with the channel's fees.
        let unallocated_sats = channel.map(|c| {
            let (our_sats, their_sats) = channel_peer_balances(c);
            c.channel_value_sats.saturating_sub(our_sats.saturating_add(their_sats))
        });
        let books = self.stable_channels.iter().find(|sc| uid == Some(sc.user_channel_id)).map(|sc| (sc.backing_sats, sc.native_sats));
        let backing_sats = books.map(|(backing, _)| backing);
        // Backing once the payment counts as arrived: a top-up booked on claim comes on top, one booked when it was sent is in backing already.
        let backing_if_arrived = backing_sats.map(|backing| backing.saturating_add(top_up_sats.unwrap_or(0)));
        if arrived && (their_sats.is_none() || books.is_none()) {
            return refused("The channel is not open or has no books loaded, so the payment cannot be counted as arrived".to_owned());
        }
        if !acknowledged {
            // The balance cannot tell an arrived top-up from the user's own sats, or a missing one from a spend, so it is shown and the answer confirmed, never judged here.
            let in_neither = unallocated_sats.unwrap_or(0);
            let lead = if node_answer == "no_record" {
                "The node has no record of this payment"
            } else {
                "The node cannot be asked about this payment, which was sent over 14 days ago"
            };
            let figures = match (their_sats, books) {
                (Some(held), Some((backing, native))) => format!("{lead}. The channel holds {held} sats for the user, with {in_neither} sats in neither side's balance (payments in flight and channel fees); the books have {backing} sats of backing and {native} spare sats"),
                (Some(held), None) => format!("{lead}. The channel holds {held} sats for the user, with {in_neither} sats in neither side's balance, and has no books loaded"),
                (None, _) => format!("{lead}. The channel is not open"),
            };
            let payment = match top_up_sats {
                Some(sats) => format!("{sats} sats of this payment are not in the books yet"),
                None => "This payment was added to backing when it was sent".to_owned(),
            };
            // Sats by which backing would exceed the live balance once the payment counts as arrived; unknown without an open channel and books.
            let short_sats = their_sats.zip(backing_if_arrived).map(|(held, needed)| needed.saturating_sub(held));
            let effect = match (arrived, top_up_sats.is_some(), short_sats) {
                (true, true, Some(0)) => "Counting it as arrived adds it to backing: right only if the user's balance includes it".to_owned(),
                (true, false, Some(0)) => "Counting it as arrived leaves the books as they are".to_owned(),
                (true, _, short) => format!("Counting it as arrived leaves backing {} sats above what the channel holds, and the balance check will take that out of the user's target as a spend: right only if the user spent after the payment arrived", short.unwrap_or(0)),
                (false, true, Some(0)) => "It was sent over 14 days ago, longer than a payment stays in flight. Counting it as not arrived drops it and the next stability check pays what is still owed. The channel holds enough for it to have arrived: if it did, the user is paid twice".to_owned(),
                (false, true, Some(_)) => "It was sent over 14 days ago, longer than a payment stays in flight. Counting it as not arrived drops it and the next stability check pays what is still owed. If it did arrive and the user has spent since, the user is paid twice".to_owned(),
                (false, true, None) => "Counting it as not arrived drops it; with no open channel nothing more is paid".to_owned(),
                (false, false, _) => "Counting it as not arrived takes it back out of backing where the books still allow it".to_owned(),
            };
            return ReleaseOutcome { ok: false, status: format!("{figures}. {payment}. {effect}. Check the channel's history since it was sent, then confirm"), needs_acknowledgement: true };
        }
        let record = serde_json::json!({
            "payment_id": payment_id,
            "user_channel_id": user_channel_id,
            "unbooked_sats": top_up_sats,
            "decision": if arrived { "arrived" } else { "not_arrived" },
            "node_answer": node_answer,
            "sent_at": recorded_at,
            "live_receiver_sats": their_sats,
            "unallocated_sats": unallocated_sats,
            "backing_sats_before": backing_sats,
            "native_sats_before": books.map(|(_, native)| native),
            "dedup_key": format!("lsp:stability-top-up-released:{payment_id}"),
        });
        let applied = match (arrived, top_up_sats) {
            (true, Some(_)) => self
                .settle_stability_top_up(payment_id, None, None)
                .map(|settlement| (settlement == TopUpSettlement::Booked).then_some("Counted as arrived: its sats are in the books")),
            (true, None) => self
                .db
                .mark_settlement_succeeded(payment_id, None, None, Some("outbound"))
                .map(|marked| marked.then_some("Counted as arrived: its sats were already in the books")),
            (false, Some(_)) => self.db.release_stability_top_up(payment_id, &record).map(|channel| {
                channel.map(|_| "Counted as not arrived: the next stability check pays whatever is still owed")
            }),
            (false, None) => Ok(self.handle_failed_stability_payment(payment_id).map(|rollback| {
                if rollback.applied {
                    "Counted as not arrived: its sats were taken back out of the books"
                } else {
                    "Counted as not arrived: the books had changed since it was sent, so they were left as they are; compare the target with the wallet's balance"
                }
            })),
        };
        let status = match applied {
            Ok(Some(status)) => status,
            Ok(None) => return refused("The payment could not be released; its channel record was not found or its outcome was just recorded".to_owned()),
            Err(e) => return refused(format!("DB write failed: {}", e)),
        };
        if arrived && top_up_sats.is_none() {
            // A top-up an older daemon sent, counted as arrived, reaches the books as its event would have booked it.
            Self::book_lsp_payment(&self.db, payment_id, None);
        }
        self.top_up_alarms.retain(|(id, _), _| id != payment_id);
        if let Some(uid) = uid {
            self.stability_throttle.remove(&uid);
        }
        // A release as not arrived already wrote this record with the row; the same key keeps this one from doubling it.
        stable_channels::audit::audit_event("STABILITY_TOP_UP_RELEASED", record);
        ReleaseOutcome { ok: true, status: status.to_owned(), needs_acknowledgement: false }
    }

    /// Remove the stable_channel record from in-memory state when a channel closes, and soft-close the DB row (preserved for forensics, excluded from future reconcile/tick reads).
    pub fn handle_channel_closed(
        &mut self,
        channel_id: String,
        user_channel_id: String,
        counterparty_node_id: Option<String>,
        funding_txo: Option<String>,
        closure_initiator: i32,
        reason: Option<ChannelStateChangeReason>,
    ) {
        let target = parse_user_channel_id(&user_channel_id);
        let tracked_before = self.stable_channels.len();
        self.stable_channels.retain(|sc| {
            if let Some(t) = target {
                sc.user_channel_id != t
            } else {
                format!("{}", sc.user_channel_id) != user_channel_id
            }
        });
        // Reconnect reconciliation can remove a previously usable channel before
        // its buffered close arrives. Its persisted row survives the soft-close.
        let was_usable = self.stable_channels.len() < tracked_before
            || match self.db.load_channel_any_notation(&user_channel_id) {
                Ok(saved) => saved.is_some(),
                Err(e) => {
                    stable_channels::audit::audit_event(
                        "DB_READ_FAILED",
                        serde_json::json!({ "op": "load_channel", "context": "handle_channel_closed", "user_channel_id": user_channel_id, "channel_id": channel_id, "error": e.to_string() }),
                    );
                    // Preserve the close reason when history cannot be checked.
                    true
                },
            };
        if let Some(t) = target {
            self.pending_splices.remove(&t);
            self.pending_book_updates.remove(&t);
            self.stability_throttle.remove(&t);
            self.spend_debounce.remove(&t);
        }
        if let Err(e) = self.db.mark_channel_closed(&user_channel_id) {
            tracing::error!(
                "[stable] handle_channel_closed: db.mark_channel_closed failed for {}: {}",
                user_channel_id, e
            );
            stable_channels::audit::audit_event(
                "DB_WRITE_FAILED",
                serde_json::json!({ "op": "mark_channel_closed", "user_channel_id": user_channel_id, "channel_id": channel_id, "error": e.to_string() }),
            );
        }
        let peer = counterparty_node_id.as_deref().unwrap_or_default();
        if !was_usable && !self.record_limits.allow(peer, crate::record_limits::RecordKind::NeverUsable, crate::revenue::now_secs()) {
            return;
        }
        stable_channels::audit::audit_event(
            "CHANNEL_CLOSED",
            crate::channel_close::close_audit_data(
                &channel_id,
                &user_channel_id,
                counterparty_node_id.as_deref(),
                funding_txo.as_deref(),
                closure_initiator,
                reason.as_ref(),
            ),
        );
    }

    /// Record the opening of a channel whose funding confirmed before it became ready, if the peers' daily limit held it back: a wallet restored after a close before ready finds it only there, and a confirmed funding costs its opener a transaction.
    pub(crate) fn record_confirmed_openings(&mut self, channels: &[Channel]) {
        let not_ready: std::collections::HashSet<&str> = channels.iter().filter(|c| !c.is_channel_ready).map(|c| c.channel_id.as_str()).collect();
        self.openings_on_record.retain(|id| not_ready.contains(id.as_str()));
        // LDK also reports a channel that is shutting down as not ready, so only one never shut down counts as an opening.
        let not_shutting_down = |c: &Channel| c.channel_shutdown_state.map_or(true, |s| s == ldk_server_client::ldk_server_grpc::types::ChannelShutdownState::NotShuttingDown as i32);
        for c in channels.iter().filter(|c| !c.is_channel_ready && not_shutting_down(c) && c.confirmations.unwrap_or(0) > 0) {
            let Some(txo) = c.funding_txo.as_ref() else { continue };
            if self.openings_on_record.contains(&c.channel_id) {
                continue;
            }
            let on_record = match self.db.ledger_channel_rows_by_ref("channel_id", &c.channel_id, &["CHANNEL_PENDING"]) {
                Ok(rows) => rows.iter().any(|row| row.funding_txo.is_some()),
                Err(e) => {
                    tracing::warn!("[stable] reading the opening record of {} failed: {}", c.channel_id, e);
                    continue;
                }
            };
            if !on_record {
                let mut data = crate::channel_audit::pending_audit_data(
                    &c.channel_id,
                    &c.user_channel_id,
                    Some(&c.counterparty_node_id),
                    Some(&format!("{}:{}", txo.txid, txo.vout)),
                    None,
                );
                data["source"] = serde_json::json!("funding_confirmed");
                if let Err(e) = stable_channels::audit::record_event("CHANNEL_PENDING", data) {
                    tracing::warn!("[stable] recording the opening of {} failed: {}", c.channel_id, e);
                    continue;
                }
            }
            self.openings_on_record.insert(c.channel_id.clone());
        }
    }

    /// Counterparties and user_channel_ids of the channels that became usable.
    pub(crate) fn usable_channels(&self) -> (std::collections::HashSet<String>, std::collections::HashSet<String>) {
        let peers = self.stable_channels.iter().map(|sc| sc.counterparty.to_string()).collect();
        let channels = self.stable_channels.iter().map(|sc| sc.user_channel_id.to_string()).collect();
        (peers, channels)
    }

    /// Rebuild the in-memory stable-channel list at startup from sqlite joined with the live snapshot, dropping vanished channels.
    pub async fn reconcile_from_grpc(
        &mut self,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        if !self.retry_pending_reconciliations(ldk, btc_price).await {
            return;
        }
        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(r) => r.channels,
            Err(e) => {
                tracing::error!("[stable] reconcile: list_channels failed: {}", e);
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({ "op": "list_channels", "context": "reconcile", "error": e.to_string() }),
                );
                return;
            }
        };

        // Map from u128 user_channel_id (parsed from decimal) -> Channel snapshot.
        let mut by_user_channel_id: std::collections::HashMap<u128, Channel> =
            std::collections::HashMap::new();
        for c in &channels {
            if let Some(uid) = parse_user_channel_id(&c.user_channel_id) {
                by_user_channel_id.insert(uid, c.clone());
            }
        }

        // Load persisted stable-channel records from sqlite.
        let records = match self.db.load_all_channels() {
            Ok(r) => r,
            Err(e) => {
                tracing::error!("[stable] reconcile: db.load_all_channels failed: {}", e);
                stable_channels::audit::audit_event(
                    "DB_READ_FAILED",
                    serde_json::json!({ "op": "load_all_channels", "context": "reconcile", "error": e.to_string() }),
                );
                return;
            }
        };

        // Rebuild the in-memory Vec from the persisted records joined with the live snapshot.
        let mut rebuilt: Vec<StableChannel> = Vec::new();
        for record in &records {
            // Parse user_channel_id the same (decimal) way for db records and live channels so they match.
            let live = parse_user_channel_id(&record.user_channel_id)
                .and_then(|uid| by_user_channel_id.get(&uid).map(|c| (uid, c)));

            let Some((user_channel_id_u128, c)) = live else {
                // Channel not in current live snapshot — soft-close in DB so
                // forensics survive a transient gRPC blip. If the channel
                // comes back on a future reconcile or save_channel call,
                // closed_at is cleared automatically.
                if let Err(e) = self.db.mark_unlisted_channel_closed(&record.user_channel_id) {
                    tracing::error!(
                        "[stable] reconcile: db.mark_unlisted_channel_closed({}) failed: {}",
                        record.user_channel_id, e
                    );
                    stable_channels::audit::audit_event(
                        "DB_WRITE_FAILED",
                        serde_json::json!({ "op": "mark_channel_closed", "context": "reconcile", "user_channel_id": record.user_channel_id, "error": e.to_string() }),
                    );
                }
                stable_channels::audit::audit_event(
                    "CHANNEL_MARKED_CLOSED_AT_STARTUP",
                    serde_json::json!({ "user_channel_id": record.user_channel_id }),
                );
                continue;
            };

            // Balances come from the live channel. expected_usd/backing/native/note are the persisted intent.
            let (our_sats, their_sats) = channel_peer_balances(c);

            let stable_provider_btc = Bitcoin::from_sats(our_sats);
            let stable_receiver_btc = Bitcoin::from_sats(their_sats);
            let stable_provider_usd = USD::from_bitcoin(stable_provider_btc, btc_price);
            let stable_receiver_usd = USD::from_bitcoin(stable_receiver_btc, btc_price);

            let expected_usd = USD::from_f64(record.expected_usd);
            // The books need no price; what is derived from one waits for the first tick that has it.
            let expected_btc = if btc_price > 0.0 { Bitcoin::from_usd(expected_usd, btc_price) } else { Bitcoin::from_sats(0) };

            let mut sc = build_stable_channel(
                c,
                user_channel_id_u128,
                expected_usd,
                expected_btc,
                stable_provider_btc,
                stable_receiver_btc,
                stable_provider_usd,
                stable_receiver_usd,
                record.backing_sats,
                record.native_sats,
                record.note.clone(),
                btc_price,
                self.data_dir.clone(),
            );
            stable_channels::stable::recompute_native(&mut sc);
            rebuilt.push(sc);
        }

        // A ready channel with no row missed its ready event; one with a row, open or closed, keeps it.
        let mut reconcile_wanted = false;
        for c in channels.iter().filter(|c| c.is_channel_ready) {
            let Some(uid) = parse_user_channel_id(&c.user_channel_id) else { continue };
            if rebuilt.iter().any(|sc| sc.user_channel_id == uid) {
                continue;
            }
            let (_, their_sats) = channel_peer_balances(c);
            match self.db.insert_channel_if_absent(&c.channel_id, &uid.to_string(), their_sats) {
                Ok(true) => {
                    rebuilt.push(new_untracked_channel(c, uid, btc_price, &self.data_dir));
                    let mut detail = serde_json::json!({
                        "channel_id": c.channel_id,
                        "user_channel_id": c.user_channel_id,
                        "funding_txo": c.funding_txo.as_ref().map(|outpoint| format!("{}:{}", outpoint.txid, outpoint.vout)),
                        "source": "reconcile",
                    });
                    if let Some(fields) = detail.as_object_mut() {
                        fields.extend(crate::channel_audit::channel_snapshot_fields(c));
                    }
                    stable_channels::audit::audit_event("CHANNEL_READY_TRACKED", detail);
                },
                Ok(false) => {},
                Err(e) => {
                    reconcile_wanted = true;
                    stable_channels::audit::audit_event(
                        "DB_WRITE_FAILED",
                        serde_json::json!({ "op": "insert_channel_if_absent", "context": "reconcile", "channel_id": c.channel_id, "user_channel_id": c.user_channel_id, "error": e.to_string() }),
                    );
                },
            }
        }

        self.stable_channels = rebuilt;
        self.hydrated = true;
        self.reconcile_wanted = reconcile_wanted;
        info!(
            "[stable] reconciled {} stable channel(s) from sqlite",
            self.stable_channels.len()
        );

        if !self.startup_sync_initialized && !self.stable_channels.is_empty() {
            // Only books with a stable position need republishing; routing peers have none.
            self.startup_sync_pending.extend(
                self.stable_channels.iter().filter(|sc| sc.expected_usd.0 > 0.0).map(|sc| sc.user_channel_id),
            );
            self.startup_sync_initialized = true;
        }
        self.retry_startup_sync(ldk).await;
    }

    async fn retry_startup_sync(&mut self, ldk: &dyn LdkServerCalls) {
        // Poll accepted sends as well as handling live events: a terminal event can be missed
        // during an event-stream gap. Only a known failure permits a replacement attempt.
        if let Err(error) = self.reconcile_sync_outcomes(ldk).await {
            tracing::warn!("[stable] SYNC outcome reconciliation failed: {}", error);
        }
        match self.db.list_failed_sync_channels() {
            Ok(channels) => self.queue_due_sync_retries(&channels),
            Err(error) => {
                tracing::error!("[stable] failed to load SYNC retries: {}", error);
                return;
            }
        }
        if self.startup_sync_pending.is_empty() {
            return;
        }
        let live_ids: std::collections::HashSet<u128> = self
            .stable_channels
            .iter()
            .map(|sc| sc.user_channel_id)
            .collect();
        self.startup_sync_pending
            .retain(|uid| live_ids.contains(uid));

        let syncs: Vec<_> = self
            .stable_channels
            .iter()
            .filter(|sc| {
                self.startup_sync_pending.contains(&sc.user_channel_id) && !self.sync_held(sc.user_channel_id)
            })
            .map(|sc| {
                (
                    sc.user_channel_id,
                    sc.channel_id.to_string(),
                    sc.stable_receiver_btc.sats,
                    sc.counterparty.to_string(),
                )
            })
            .collect();
        if syncs.is_empty() {
            return;
        }
        // An offline peer, or a channel the LSP cannot send 1 msat over, cannot take the keysend: keep it queued, consume no version.
        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(response) => response.channels,
            Err(error) => {
                tracing::warn!("[stable] SYNC retry skipped, list_channels failed: {}", error);
                return;
            }
        };
        let usable: std::collections::HashSet<u128> = channels
            .iter()
            .filter(|c| carries_sync(c))
            .filter_map(|c| parse_user_channel_id(&c.user_channel_id))
            .collect();
        // A usable channel that cannot carry the 1 msat keysend silently blocks every SYNC: say so once per reason, not every minute.
        let blocked: std::collections::HashMap<u128, (String, &'static str, &'static str, u64)> = channels
            .iter()
            .filter(|c| c.is_usable)
            .filter_map(|c| {
                let (reason, field, value) = if c.next_outbound_htlc_minimum_msat > 1 {
                    ("htlc_minimum_above_1_msat", "next_outbound_htlc_minimum_msat", c.next_outbound_htlc_minimum_msat)
                } else if c.next_outbound_htlc_limit_msat < 1 {
                    ("no_outbound_liquidity", "next_outbound_htlc_limit_msat", c.next_outbound_htlc_limit_msat)
                } else {
                    return None;
                };
                parse_user_channel_id(&c.user_channel_id).map(|uid| (uid, (c.channel_id.clone(), reason, field, value)))
            })
            .collect();
        self.sync_retry_blocked_reported
            .retain(|(uid, reason)| blocked.get(uid).is_some_and(|b| b.1 == *reason));
        for (uid, (channel_id, reason, field, value)) in &blocked {
            if syncs.iter().any(|(queued, ..)| queued == uid) && self.sync_retry_blocked_reported.insert((*uid, *reason)) {
                let mut detail = serde_json::json!({
                    "user_channel_id": uid.to_string(),
                    "channel_id": channel_id,
                    "reason": reason,
                });
                detail[*field] = (*value).into();
                stable_channels::audit::audit_event("SYNC_RETRY_BLOCKED", detail);
            }
        }
        for (uid, channel_id, live_sats, counterparty) in syncs {
            if !usable.contains(&uid) {
                continue;
            }
            self.send_saved_sync(ldk, uid, &channel_id, live_sats, &counterparty).await;
        }
    }

    /// A splice or an unsaved book update holds a channel's SYNC until its books settle.
    fn sync_held(&self, uid: u128) -> bool {
        self.pending_splices.contains_key(&uid) || self.pending_book_updates.contains_key(&uid)
    }

    /// Sends a queued channel's SYNC from its saved books; one whose live balance is under the saved backing keeps waiting.
    async fn send_saved_sync(&mut self, ldk: &dyn LdkServerCalls, uid: u128, channel_id: &str, live_sats: u64, counterparty: &str) {
        // Rebuild the correction from committed books, never from the failed payload or
        // an in-memory allocation whose database save may have failed.
        let record = match self.db.load_channel(&uid.to_string()) {
            Ok(Some(record))
                if record.channel_id == channel_id && live_sats >= record.backing_sats => record,
            Ok(_) => return,
            Err(error) => {
                tracing::error!("[stable] failed to load SYNC books for {}: {}", uid, error);
                return;
            }
        };
        // send_sync_message clears the queued retry only after recording its replacement.
        self.send_sync_message(ldk, uid, channel_id, record.expected_usd, record.backing_sats, counterparty).await;
    }

    /// Queue a failed channel's retry once its backoff has elapsed. Past the attempt cap the
    /// channel waits for a delivered SYNC from any path, audited once rather than every tick.
    fn queue_due_sync_retries(&mut self, failed: &[String]) {
        let now = Self::unix_time_secs();
        let mut exhausted = std::collections::HashSet::new();
        for user_channel_id in failed {
            let Some(uid) = parse_user_channel_id(user_channel_id) else { continue };
            let (attempts, last_attempt_at) = match self.db.sync_retry_attempts(user_channel_id) {
                Ok(state) => state,
                Err(error) => {
                    tracing::error!("[stable] failed to load SYNC attempts for {}: {}", uid, error);
                    continue;
                }
            };
            if attempts >= SYNC_RETRY_MAX_ATTEMPTS {
                if !self.sync_retry_exhausted.contains(&uid) {
                    stable_channels::audit::audit_event(
                        "SYNC_RETRY_EXHAUSTED",
                        serde_json::json!({ "user_channel_id": user_channel_id, "attempts": attempts }),
                    );
                }
                exhausted.insert(uid);
                continue;
            }
            let due_at = last_attempt_at.saturating_add(sync_retry_delay_secs(attempts) as i64);
            if now >= due_at {
                self.startup_sync_pending.insert(uid);
            }
        }
        self.sync_retry_exhausted = exhausted;
    }

    async fn reconcile_sync_outcomes(&self, ldk: &dyn LdkServerCalls) -> anyhow::Result<()> {
        let now = Self::unix_time_secs();
        for (payment_id, recorded_at) in self.db.list_pending_sync_payments()? {
            let response = match ldk
                .get_payment_details(GetPaymentDetailsRequest {
                    payment_id: payment_id.clone(),
                })
                .await
            {
                Ok(response) => response,
                Err(error) => {
                    tracing::warn!("[stable] SYNC payment lookup failed for {}: {}", payment_id, error);
                    continue;
                }
            };
            let status = response.payment.as_ref().map(|payment| payment.status);
            if status == Some(PaymentStatus::Failed as i32) {
                self.db.mark_sync_payment_failed(&payment_id)?;
            } else if status == Some(PaymentStatus::Succeeded as i32) {
                let payment = response.payment.unwrap_or_default();
                self.db.mark_settlement_succeeded(
                    &payment_id,
                    payment.amount_msat,
                    payment.fee_paid_msat,
                    Some("outbound"),
                )?;
                // A SYNC whose event was missed reaches the books as its event would have booked it.
                Self::book_lsp_payment(&self.db, &payment_id, payment.amount_msat);
            } else if now.saturating_sub(recorded_at) > SYNC_PENDING_TIMEOUT_SECS as i64 {
                // No outcome after the timeout: LDK lost the payment or its HTLC is stuck. Replace it.
                self.db.mark_sync_payment_failed(&payment_id)?;
                stable_channels::audit::audit_event(
                    "SYNC_PENDING_ABANDONED",
                    serde_json::json!({
                        "payment_id": payment_id,
                        "age_secs": now.saturating_sub(recorded_at),
                        "ldk_status": status,
                    }),
                );
            }
        }
        Ok(())
    }

    /// Load the channel list until it has loaded once, and again after a ready channel could not be registered; a loaded list is otherwise left as it is.
    pub async fn reconcile_unless_hydrated(&mut self, ldk: &dyn LdkServerCalls, btc_price: f64) {
        // run_tick owns retries here and skips settlement on a tick that commits a correction.
        if !self.pending_book_updates.is_empty() || !self.pending_splices.is_empty() {
            return;
        }
        if !self.hydrated || self.reconcile_wanted {
            self.reconcile_from_grpc(ldk, btc_price).await;
        } else {
            self.retry_startup_sync(ldk).await;
        }
    }

    /// On ChannelStateChanged Ready, auto-register the channel as stable at expected_usd=0 if untracked (operator sets a target via EditStableChannel).
    pub async fn handle_channel_ready(
        &mut self,
        channel_id: String,
        user_channel_id: String,
        funding_txo: Option<String>,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        let Some(target_uid) = parse_user_channel_id(&user_channel_id) else {
            stable_channels::audit::audit_event(
                "CHANNEL_READY_UID_UNPARSEABLE",
                serde_json::json!({
                    "channel_id": channel_id,
                    "user_channel_id": user_channel_id,
                }),
            );
            return;
        };
        if self
            .stable_channels
            .iter()
            .any(|sc| sc.user_channel_id == target_uid)
        {
            self.handle_channel_ready_splice(
                target_uid,
                funding_txo.as_deref(),
                ldk,
                btc_price,
            )
                .await;
            return;
        }
        // A channel missing from memory may still have a row, which only its own books may replace.
        let saved = match self.db.load_channel_any_notation(&user_channel_id) {
            Ok(saved) => saved,
            Err(e) => {
                self.reconcile_wanted = true;
                stable_channels::audit::audit_event(
                    "DB_READ_FAILED",
                    serde_json::json!({ "op": "load_channel", "context": "handle_channel_ready", "user_channel_id": user_channel_id, "channel_id": channel_id, "error": e.to_string() }),
                );
                return;
            }
        };

        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(r) => r.channels,
            Err(e) => {
                tracing::error!(
                    "[stable] handle_channel_ready: list_channels failed: {}",
                    e
                );
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({ "op": "list_channels", "context": "handle_channel_ready", "user_channel_id": user_channel_id, "channel_id": channel_id, "error": e.to_string() }),
                );
                self.reconcile_wanted = true;
                return;
            }
        };
        let Some(c) = channels.into_iter().find(|c| c.channel_id == channel_id) else {
            tracing::warn!(
                "[stable] handle_channel_ready: channel {} not found in list_channels",
                channel_id
            );
            self.reconcile_wanted = true;
            return;
        };

        if let Some(record) = saved {
            // Its books as saved, with the balance they were saved at as the one before this event.
            let (our_sats, _) = channel_peer_balances(&c);
            let saved_receiver = Bitcoin::from_sats(record.backing_sats.saturating_add(record.native_sats));
            let expected_usd = USD::from_f64(record.expected_usd);
            let mut sc = build_stable_channel(
                &c,
                target_uid,
                expected_usd,
                if btc_price > 0.0 { Bitcoin::from_usd(expected_usd, btc_price) } else { Bitcoin::from_sats(0) },
                Bitcoin::from_sats(our_sats),
                saved_receiver,
                USD::from_bitcoin(Bitcoin::from_sats(our_sats), btc_price),
                USD::from_bitcoin(saved_receiver, btc_price),
                record.backing_sats,
                record.native_sats,
                record.note.clone(),
                btc_price,
                self.data_dir.clone(),
            );
            stable_channels::stable::recompute_native(&mut sc);
            self.stable_channels.push(sc);
            self.handle_channel_ready_splice(target_uid, funding_txo.as_deref(), ldk, btc_price).await;
            return;
        }

        let (_, their_sats) = channel_peer_balances(&c);
        match self.db.insert_channel_if_absent(&c.channel_id, &format!("{}", target_uid), their_sats) {
            Ok(true) => {},
            Ok(false) => {
                // A row for this channel already exists under another key; it is never replaced here, and a load picks it up if it is open.
                self.reconcile_wanted = true;
                return;
            },
            Err(e) => {
                tracing::error!(
                    "[stable] handle_channel_ready: db.insert_channel_if_absent failed: {}",
                    e
                );
                stable_channels::audit::audit_event(
                    "DB_WRITE_FAILED",
                    serde_json::json!({ "op": "insert_channel_if_absent", "context": "handle_channel_ready", "channel_id": channel_id, "user_channel_id": user_channel_id, "error": e.to_string() }),
                );
                self.reconcile_wanted = true;
                return;
            },
        }
        self.stable_channels.push(new_untracked_channel(&c, target_uid, btc_price, &self.data_dir));
        let mut ready_detail = serde_json::json!({
            "channel_id": channel_id,
            "user_channel_id": user_channel_id,
            "funding_txo": funding_txo,
        });
        if let Some(detail) = ready_detail.as_object_mut() {
            detail.extend(crate::channel_audit::channel_snapshot_fields(&c));
        }
        stable_channels::audit::audit_event("CHANNEL_READY_TRACKED", ready_detail);
    }

    /// On PaymentReceived, route a STABLE_CHANNEL_TLV to the trade handler. A plain payment (no
    /// such TLV) is left to run_tick + reconcile_from_grpc to catch up.
    pub async fn handle_payment_received(
        &mut self,
        custom_records: Vec<CustomTlvRecord>,
        payment_id: Option<String>,
        amount_msat: Option<u64>,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) -> Handled {
        if let Some(record) = custom_records
            .iter()
            .find(|record| record.type_num == SIGNED_STABILITY_TLV_TYPE)
        {
            self.handle_signed_stability_payment(
                record,
                payment_id.as_deref(),
                amount_msat,
                ldk,
                btc_price,
            )
            .await;
            // A malformed signed record must never downgrade to the unsigned marker included for
            // older mobile clients.
            return Handled::Done;
        }

        for rec in &custom_records {
            if rec.type_num != stable_channels::constants::STABLE_CHANNEL_TLV_TYPE {
                continue;
            }
            if rec.value.len() > crate::messages::MAX_TLV_VALUE_BYTES {
                stable_channels::audit::audit_event(
                    "TRADE_PARSE_SIGNED_FAILED",
                    serde_json::json!({ "reason": "oversize", "len": rec.value.len() }),
                );
                return Handled::Done;
            }
            let Ok(raw) = std::str::from_utf8(rec.value.as_ref()) else {
                stable_channels::audit::audit_event(
                    "TRADE_PARSE_SIGNED_FAILED",
                    serde_json::json!({ "reason": "utf8" }),
                );
                return Handled::Done;
            };
            stable_channels::audit::audit_event(
                "MESSAGE_RECEIVED",
                serde_json::json!({ "tlv": stable_channels::constants::STABLE_CHANNEL_TLV_TYPE, "payment_id": payment_id.clone() }),
            );
            let raw = raw.to_string();
            if let Some(_envelope) = crate::messages::parse_envelope(&raw) {
                // An envelope is a control message, even when its inner type is unknown or
                // malformed. Let the trade handler audit/drop it; never reinterpret it as a
                // stability payment. The trade settlement is recorded INSIDE the handler, only
                // after the signature verifies — a forged or unsigned envelope from any peer no
                // longer writes a settlement row before it is authenticated.
                return self
                    .handle_trade_payment(&raw, payment_id.as_deref(), amount_msat, ldk, btc_price)
                    .await;
            } else if rec.value.as_ref() == [1u8] {
                if let Some(pid) = payment_id.as_deref() {
                    if let Err(e) = self.db.record_settlement(pid, "stability") {
                        tracing::error!("[stable] record_settlement (inbound stability) failed: {}", e);
                        stable_channels::audit::audit_event(
                            "DB_WRITE_FAILED",
                            serde_json::json!({ "op": "record_settlement", "kind": "stability", "payment_id": pid, "error": e.to_string() }),
                        );
                    }
                }
                // Tagged-but-not-envelope = a user's stability payment. Reconcile the
                // books NOW: with stale backing_sats the channel still reads above par
                // (double-charge risk) and the balance-truth backstop would misread the
                // user's payment as an unreconciled spend and deduct expected_usd.
                self.reconcile_incoming_stability(payment_id.as_deref(), amount_msat, ldk, btc_price)
                    .await;
            } else {
                stable_channels::audit::audit_event(
                    "LEGACY_STABILITY_MARKER_INVALID",
                    serde_json::json!({
                        "payment_id": payment_id,
                        "amount_msat": amount_msat,
                        "payload_len": rec.value.len(),
                    }),
                );
            }
            return Handled::Done;
        }
        // No stable TLV: plain receipt — emit audit so it's visible in the log.
        stable_channels::audit::audit_event(
            "PAYMENT_RECEIVED",
            serde_json::json!({ "payment_id": payment_id, "amount_msat": amount_msat }),
        );
        Handled::Done
    }

    async fn handle_signed_stability_payment(
        &mut self,
        record: &CustomTlvRecord,
        payment_id: Option<&str>,
        amount_msat: Option<u64>,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        if record.value.len()
            > stable_channels::constants::MAX_SIGNED_STABILITY_TLV_VALUE_BYTES
        {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_PAYLOAD_INVALID",
                serde_json::json!({
                    "payment_id": payment_id,
                    "reason": "oversize",
                    "payload_len": record.value.len(),
                }),
            );
            return;
        }
        let Ok(raw) = std::str::from_utf8(record.value.as_ref()) else {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_PAYLOAD_INVALID",
                serde_json::json!({ "payment_id": payment_id, "reason": "utf8" }),
            );
            return;
        };
        let Some(envelope) = stable_channels::stable::parse_stability_signed_envelope(raw) else {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_PAYLOAD_INVALID",
                serde_json::json!({ "payment_id": payment_id, "reason": "envelope" }),
            );
            return;
        };
        let Some(payload) =
            stable_channels::stable::parse_stability_payment_payload(&envelope.payload)
        else {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_PAYLOAD_INVALID",
                serde_json::json!({ "payment_id": payment_id, "reason": "fields" }),
            );
            return;
        };
        let (Some(payment_id), Some(received_msat)) = (payment_id, amount_msat) else {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_BINDING_INVALID",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                    "amount_msat": amount_msat,
                    "reason": "missing_payment_details",
                }),
            );
            return;
        };
        if payload.direction != StabilityPaymentDirection::UserToLsp {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_BINDING_INVALID",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                    "reason": "direction",
                }),
            );
            return;
        }
        if payload.amount_msat != received_msat {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_AMOUNT_MISMATCH",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                    "signed_amount_msat": payload.amount_msat,
                    "received_amount_msat": received_msat,
                }),
            );
            return;
        }
        let registration = match self.db.register_inbound_stability_settlement(
            &payload.settlement_id,
            payment_id,
            &payload.channel_id,
            payload.amount_msat,
            "user_to_lsp",
            raw,
        ) {
            Ok(registration) => registration,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "STABILITY_PAYMENT_REPLAY_CONFLICT",
                    serde_json::json!({
                        "settlement_id": payload.settlement_id,
                        "payment_id": payment_id,
                        "error": error.to_string(),
                    }),
                );
                return;
            }
        };
        if registration == InboundStabilityRegistration::Applied {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_REPLAY_IGNORED",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                }),
            );
            return;
        }
        if registration == InboundStabilityRegistration::Invalid {
            return;
        }

        let invalidate = |reason: &str| {
            let _ = self.db.finish_inbound_stability_settlement(
                &payload.settlement_id,
                "invalid",
                Some(reason),
            );
        };
        let received_at = match self
            .db
            .inbound_stability_settlement_received_at(&payload.settlement_id)
        {
            Ok(Some(received_at)) => received_at,
            Ok(None) => return,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "DB_READ_FAILED",
                    serde_json::json!({
                        "op": "inbound_stability_settlement_received_at",
                        "settlement_id": payload.settlement_id,
                        "payment_id": payment_id,
                        "error": error.to_string(),
                    }),
                );
                return;
            }
        };
        // Evaluate expiry at the durable first-receipt time. A transient failure may be retried
        // later without turning an on-time, already-settled Lightning payment into an invalid one.
        if !stable_channels::stable::stability_payment_is_fresh(&payload, received_at) {
            invalidate("expired");
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_EXPIRED",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                    "created_at": payload.created_at,
                    "expires_at": payload.expires_at,
                    "received_at": received_at,
                }),
            );
            // Refused, but the money arrived: open books take it once its channel and signature are proven; a check that fails or is skipped is logged and the books check shows the gap.
            if !self.books_open_for(&payload.channel_id) {
                return;
            }
            if let Some((uid, peer_channels)) = Self::signed_pay_back_channel(ldk, &self.books_reads, &envelope, &payload.channel_id, payment_id).await {
                let detail = serde_json::json!({ "amount_msat": received_msat, "settlement_id": payload.settlement_id });
                self.book_paid_to_lsp(uid, &payload.channel_id, BookReason::SignedPayBack, payment_id, received_msat, peer_channels, detail);
            }
            return;
        }

        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(response) => response.channels,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "STABILITY_PAYMENT_CHANNEL_LOOKUP_FAILED",
                    serde_json::json!({
                        "settlement_id": payload.settlement_id,
                        "payment_id": payment_id,
                        "error": error.to_string(),
                    }),
                );
                return;
            }
        };
        let Some(channel) = channels
            .iter()
            .find(|channel| channel.channel_id.eq_ignore_ascii_case(&payload.channel_id))
            .cloned()
        else {
            invalidate("channel");
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_CHANNEL_MISMATCH",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                    "channel_id": payload.channel_id,
                }),
            );
            return;
        };
        let Some(user_channel_id) = parse_user_channel_id(&channel.user_channel_id) else {
            invalidate("user_channel_id");
            return;
        };
        let canonical_user_channel_id = format!("{}", user_channel_id);
        let Some(idx) = self
            .stable_channels
            .iter()
            .position(|stable| stable.user_channel_id == user_channel_id)
        else {
            let known_stable_channel = match self
                .db
                .get_active_user_channel_id_by_channel_id(&payload.channel_id)
            {
                Ok(channel_id) => channel_id.is_some(),
                Err(error) => {
                    stable_channels::audit::audit_event(
                        "DB_READ_FAILED",
                        serde_json::json!({
                            "op": "get_active_user_channel_id_by_channel_id",
                            "settlement_id": payload.settlement_id,
                            "payment_id": payment_id,
                            "error": error.to_string(),
                        }),
                    );
                    return;
                }
            };
            if !known_stable_channel {
                invalidate("channel_not_stable");
            }
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_CHANNEL_UNAVAILABLE",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                    "channel_id": payload.channel_id,
                    "will_retry": known_stable_channel,
                }),
            );
            return;
        };
        let signature_valid = match ldk
            .verify_signature(VerifySignatureRequest {
                message: envelope.payload.as_bytes().to_vec().into(),
                signature: envelope.signature,
                public_key: channel.counterparty_node_id.clone(),
            })
            .await
        {
            Ok(response) => response.valid,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "STABILITY_PAYMENT_SIGNATURE_CHECK_FAILED",
                    serde_json::json!({
                        "settlement_id": payload.settlement_id,
                        "payment_id": payment_id,
                        "error": error.to_string(),
                    }),
                );
                return;
            }
        };
        if !signature_valid {
            invalidate("signature");
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_SIGNATURE_INVALID",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                    "channel_id": payload.channel_id,
                }),
            );
            return;
        }
        // The money arrived whatever the checks below decide, so it is booked now that the signature proves its sender, if that peer has no other channel it could have come on.
        let detail = serde_json::json!({ "amount_msat": received_msat, "settlement_id": payload.settlement_id });
        let peer_channels = peer_channel_count(&channels, &channel.counterparty_node_id);
        self.book_paid_to_lsp(user_channel_id, &channel.channel_id, BookReason::SignedPayBack, payment_id, received_msat, peer_channels, detail);
        if payload.expected_usd.to_bits()
            != self.stable_channels[idx].expected_usd.0.to_bits()
        {
            // The signed amount and local equilibrium bound the economic transition. A target
            // difference between independent peers is useful telemetry, but is not a reason to
            // discard an already-settled authenticated payment.
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_STATE_DIVERGENCE",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                    "signed_expected_usd": payload.expected_usd,
                    "local_expected_usd": self.stable_channels[idx].expected_usd.0,
                }),
            );
        }
        if btc_price <= 0.0 {
            stable_channels::audit::audit_event(
                "STABILITY_PAYMENT_PRICE_UNAVAILABLE",
                serde_json::json!({
                    "settlement_id": payload.settlement_id,
                    "payment_id": payment_id,
                }),
            );
            return;
        }

        let (_, their_sats) = channel_peer_balances(&channel);
        let amount_sats = received_msat / 1000;
        let mut allocation_expected_usd = self.stable_channels[idx].expected_usd.0;
        let mut backing_before = self.stable_channels[idx].backing_sats;
        let Some(mut backing_after) =
            stable_channels::stable::backing_after_user_to_lsp_stability(
                backing_before,
                allocation_expected_usd,
                btc_price,
                amount_sats,
                their_sats,
            )
        else {
            invalidate("allocation");
            return;
        };
        let mut native_after = their_sats.saturating_sub(backing_after);
        let amount_usd = amount_sats as f64
            / stable_channels::constants::SATS_IN_BTC as f64
            * btc_price;
        let persist = |backing_sats_before, backing_sats_after, native_sats_after| {
            self.db.record_signed_stability_payment_and_update_allocation(
                payment_id,
                &payload.settlement_id,
                received_msat,
                Some(amount_usd),
                Some(btc_price),
                &canonical_user_channel_id,
                backing_sats_before,
                backing_sats_after,
                native_sats_after,
            )
        };
        let persisted = match persist(backing_before, backing_after, native_after) {
            Err(ref error)
                if stable_channels::db::is_stale_inbound_stability_allocation(error) =>
            {
                let durable = match self.db.load_channel(&canonical_user_channel_id) {
                    Ok(Some(channel)) => channel,
                    Ok(None) => return,
                    Err(error) => {
                        stable_channels::audit::audit_event(
                            "STABILITY_PAYMENT_PERSIST_FAILED",
                            serde_json::json!({
                                "settlement_id": payload.settlement_id,
                                "payment_id": payment_id,
                                "stage": "reload_after_stale_allocation",
                                "error": error.to_string(),
                            }),
                        );
                        return;
                    }
                };
                let Some(reloaded_backing_after) =
                    stable_channels::stable::backing_after_user_to_lsp_stability(
                        durable.backing_sats,
                        durable.expected_usd,
                        btc_price,
                        amount_sats,
                        their_sats,
                    )
                else {
                    return;
                };
                allocation_expected_usd = durable.expected_usd;
                backing_before = durable.backing_sats;
                backing_after = reloaded_backing_after;
                native_after = their_sats.saturating_sub(backing_after);
                match persist(backing_before, backing_after, native_after) {
                    Ok(persisted) => persisted,
                    Err(error) => {
                        stable_channels::audit::audit_event(
                            "STABILITY_PAYMENT_PERSIST_FAILED",
                            serde_json::json!({
                                "settlement_id": payload.settlement_id,
                                "payment_id": payment_id,
                                "stage": "retry_after_stale_allocation",
                                "error": error.to_string(),
                            }),
                        );
                        return;
                    }
                }
            }
            Err(ref error) if stable_channels::db::is_missing_channel_row(error) => {
                if let Err(error) = self.db.save_channel(
                    &payload.channel_id,
                    &canonical_user_channel_id,
                    allocation_expected_usd,
                    backing_before,
                    their_sats.saturating_sub(backing_before),
                    self.stable_channels[idx].note.as_deref(),
                ) {
                    stable_channels::audit::audit_event(
                        "STABILITY_PAYMENT_PERSIST_FAILED",
                        serde_json::json!({
                            "settlement_id": payload.settlement_id,
                            "payment_id": payment_id,
                            "stage": "canonicalize_channel_row",
                            "error": error.to_string(),
                        }),
                    );
                    return;
                }
                match persist(backing_before, backing_after, native_after) {
                    Ok(persisted) => persisted,
                    Err(error) => {
                        stable_channels::audit::audit_event(
                            "STABILITY_PAYMENT_PERSIST_FAILED",
                            serde_json::json!({
                                "settlement_id": payload.settlement_id,
                                "payment_id": payment_id,
                                "stage": "retry_after_channel_canonicalization",
                                "error": error.to_string(),
                            }),
                        );
                        return;
                    }
                }
            }
            Ok(persisted) => persisted,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "STABILITY_PAYMENT_PERSIST_FAILED",
                    serde_json::json!({
                        "settlement_id": payload.settlement_id,
                        "payment_id": payment_id,
                        "error": error.to_string(),
                    }),
                );
                return;
            }
        };
        if persisted.is_new {
            let stable = &mut self.stable_channels[idx];
            stable.expected_usd = USD::from_f64(allocation_expected_usd);
            stable.latest_price = btc_price;
            stable.stable_receiver_btc = Bitcoin::from_sats(their_sats);
            stable.stable_receiver_usd = USD::from_bitcoin(stable.stable_receiver_btc, btc_price);
            stable.backing_sats = backing_after;
            stable.native_sats = native_after;
            stable_channels::stable::recompute_native(stable);
            // A gap this payment left behind is still the backstop's to count.
            close_spend_check_if_covered(&mut self.spend_debounce, stable.user_channel_id, &channel, backing_after);
        }
        stable_channels::audit::audit_event(
            "STABILITY_PAYMENT_V1_APPLIED",
            serde_json::json!({
                "user_channel_id": canonical_user_channel_id,
                "settlement_id": payload.settlement_id,
                "payment_id": payment_id,
                "channel_id": payload.channel_id,
                "amount_msat": received_msat,
                "backing_sats_before": backing_before,
                "backing_sats_after": backing_after,
                "native_sats_after": native_after,
                "is_new": persisted.is_new,
            }),
        );
    }

    async fn retry_pending_signed_stability(
        &mut self,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        if !btc_price.is_finite() || btc_price <= 0.0 {
            return;
        }
        let pending = match self.db.pending_inbound_stability_settlements(32) {
            Ok(pending) => pending,
            Err(error) => {
                stable_channels::audit::audit_event(
                    "DB_READ_FAILED",
                    serde_json::json!({
                        "op": "pending_inbound_stability_settlements",
                        "error": error.to_string(),
                    }),
                );
                return;
            }
        };
        for settlement in pending {
            let record = CustomTlvRecord {
                type_num: SIGNED_STABILITY_TLV_TYPE,
                value: settlement.envelope.into_bytes().into(),
            };
            self.handle_signed_stability_payment(
                &record,
                Some(&settlement.payment_id),
                Some(settlement.amount_msat),
                ldk,
                btc_price,
            )
            .await;
        }
    }

    /// Settle the books for an inbound stability payment (user above par paid the LSP).
    ///
    /// The user's side of the channel just dropped by the payment amount, so their
    /// stable value is back at par — reset `backing_sats` to equilibrium
    /// (expected_usd at the current price), exactly mirroring the reset done after
    /// the LSP *sends* a stability payment. `native_sats` is the remainder, so the
    /// user's non-stable sats are untouched by the settlement.
    ///
    /// The event carries no channel id, so the channel is attributed by amount:
    /// the tracked channel whose live user-side balance dropped by the payment
    /// amount (±1 sat for msat rounding) since the last tick snapshot. If the match
    /// is not unique, nothing is mutated and the miss is audited — the tick +
    /// backstop path then handles it as before, but visibly.
    async fn reconcile_incoming_stability(
        &mut self,
        payment_id: Option<&str>,
        amount_msat: Option<u64>,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        let amount_sats = amount_msat.unwrap_or(0) / 1000;
        if amount_sats == 0 {
            // Sub-sat keysends are control traffic (sync/trade carriers), not settlements.
            return;
        }
        if btc_price <= 0.0 {
            stable_channels::audit::audit_event(
                "STABILITY_RECEIVE_UNATTRIBUTED",
                serde_json::json!({ "payment_id": payment_id, "amount_msat": amount_msat, "reason": "price_cold" }),
            );
            return;
        }
        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(r) => r.channels,
            Err(e) => {
                stable_channels::audit::audit_event(
                    "STABILITY_RECEIVE_UNATTRIBUTED",
                    serde_json::json!({ "payment_id": payment_id, "amount_msat": amount_msat, "reason": "list_channels_failed", "error": e.to_string() }),
                );
                return;
            }
        };

        // Attribute by balance drop: (index, live channel, live user-side sats).
        let mut matches: Vec<(usize, &Channel, u64)> = Vec::new();
        for (i, sc) in self.stable_channels.iter().enumerate() {
            if sc.expected_usd.0 < 0.01 && sc.backing_sats == 0 {
                continue;
            }
            let Some(c) = channels.iter().find(|c| {
                parse_user_channel_id(&c.user_channel_id) == Some(sc.user_channel_id)
            }) else {
                continue;
            };
            let (_, their_sats) = channel_peer_balances(c);
            let drop = sc.stable_receiver_btc.sats.saturating_sub(their_sats);
            if drop > 0 && drop.abs_diff(amount_sats) <= 1 {
                matches.push((i, c, their_sats));
            }
        }

        if matches.len() != 1 {
            stable_channels::audit::audit_event(
                "STABILITY_RECEIVE_UNATTRIBUTED",
                serde_json::json!({
                    "payment_id": payment_id,
                    "amount_msat": amount_msat,
                    "reason": "no_unique_match",
                    "candidates": matches.len(),
                }),
            );
            return;
        }
        let (idx, live, their_sats) = matches[0];
        let channel_id = live.channel_id.clone();
        let peer_channels = peer_channel_count(&channels, &live.counterparty_node_id);
        let sc = &mut self.stable_channels[idx];
        let uid = sc.user_channel_id;

        sc.latest_price = btc_price;
        sc.stable_receiver_btc = Bitcoin::from_sats(their_sats);
        sc.stable_receiver_usd = USD::from_bitcoin(sc.stable_receiver_btc, btc_price);
        // Amount-proportional settlement. Reduce the stable backing by exactly the sats
        // received — never blindly to equilibrium. The stability marker is unsigned and
        // carries no proof of the amount owed, so a token 1-sat payment must settle only
        // 1 sat of drift, not erase the entire above-par surplus and reclassify it as the
        // user's own native BTC. Floor at equilibrium so a (rounding) overpayment cannot
        // drive backing below the peg; clamp to the live balance only for the drop this payment explains.
        let Some(settled_backing) = stable_channels::stable::backing_after_user_to_lsp_stability(
            sc.backing_sats,
            sc.expected_usd.0,
            btc_price,
            amount_sats,
            their_sats,
        ) else {
            stable_channels::audit::audit_event(
                "STABILITY_RECEIVE_UNATTRIBUTED",
                serde_json::json!({
                    "payment_id": payment_id,
                    "amount_msat": amount_msat,
                    "reason": "invalid_allocation_inputs",
                }),
            );
            return;
        };
        // Paid sats that backing does not give up are taken off a pending top-up, where they come from when it arrived without being booked yet.
        let unabsorbed_sats = amount_sats.saturating_sub(sc.backing_sats.saturating_sub(settled_backing));
        sc.backing_sats = settled_backing;
        sc.native_sats = their_sats.saturating_sub(sc.backing_sats);
        stable_channels::stable::recompute_native(sc);
        // Once the drop is settled the backstop forgets any ticks it counted. A gap left behind keeps its count.
        close_spend_check_if_covered(&mut self.spend_debounce, uid, live, settled_backing);

        if let Err(e) = self.db.save_channel(
            &channel_id,
            &format!("{}", uid),
            self.stable_channels[idx].expected_usd.0,
            self.stable_channels[idx].backing_sats,
            self.stable_channels[idx].native_sats,
            self.stable_channels[idx].note.as_deref(),
        ) {
            tracing::error!("[stable] reconcile_incoming save_channel failed: {}", e);
            stable_channels::audit::audit_event(
                "DB_WRITE_FAILED",
                serde_json::json!({ "op": "save_channel", "context": "reconcile_incoming", "user_channel_id": format!("{}", uid), "channel_id": channel_id, "error": e.to_string() }),
            );
        } else if let Err(e) = self.db.offset_stability_top_up_on_the_way(&format!("{}", uid), unabsorbed_sats) {
            stable_channels::audit::audit_event(
                "DB_WRITE_FAILED",
                serde_json::json!({ "op": "offset_stability_top_up", "context": "reconcile_incoming", "user_channel_id": format!("{}", uid), "channel_id": channel_id, "error": e.to_string() }),
            );
        }
        // Settled on this channel by its amount match alone, so the row says the channel was inferred; the money arrived whether or not the channel's row saved.
        let paid_msat = amount_msat.unwrap_or(0);
        match payment_id {
            Some(payment_id) => {
                let detail = serde_json::json!({ "amount_msat": paid_msat, "inferred": true });
                self.book_paid_to_lsp(uid, &channel_id, BookReason::InferredPayBack, payment_id, paid_msat, peer_channels, detail);
            }
            // With no payment id a replay could not be told apart, so nothing is booked.
            None if self.books_open_for(&channel_id) => {
                let detail = serde_json::json!({ "channel_id": channel_id, "user_channel_id": uid.to_string(), "amount_msat": paid_msat });
                books_skipped("inferred_pay_back", "payment_id_missing", &channel_id, detail);
            }
            None => {}
        }
        stable_channels::audit::audit_event(
            "STABILITY_RECEIVED_RECONCILED",
            serde_json::json!({
                "channel_id": channel_id,
                "user_channel_id": format!("{}", uid),
                "payment_id": payment_id,
                "amount_msat": amount_msat,
                "new_backing_sats": self.stable_channels[idx].backing_sats,
                "new_native_sats": self.stable_channels[idx].native_sats,
            }),
        );
    }

    /// 60s tick: per stable channel, skip below threshold/cooldown/zero-target, then SpontaneousSend a connected peer or push an offline one.
    #[cfg(test)]
    pub async fn run_tick(
        &mut self,
        ldk: &dyn LdkServerCalls,
        push: &std::sync::Arc<tokio::sync::Mutex<crate::push::PushService>>,
        btc_price: f64,
    ) -> Vec<crate::stability_tick::PeerWake> {
        let plan = self.run_tick_plan(ldk, btc_price, TickScope::All).await;
        let wakes = crate::stability_tick::dispatch_wakes(push, plan.notifications).await;
        // The books follow the wakes, as in a regular tick.
        self.run_books_tick(ldk).await;
        wakes
    }

    /// Runs one stability pass and returns the wake notifications it wants sent, so the caller can push after releasing the manager lock. Sending a top-up changes no books; a channel with one on the way gets no second one.
    pub(crate) async fn run_tick_plan(
        &mut self,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
        scope: TickScope<'_>,
    ) -> StabilityTickPlan {
        let mut plan = StabilityTickPlan::default();
        if !self.hydrated {
            return plan;
        }
        let had_pending = !self.pending_book_updates.is_empty() || !self.pending_splices.is_empty();
        if !self.retry_pending_reconciliations(ldk, btc_price).await || had_pending {
            // Give the event loop a chance to process the events held behind this correction
            // before considering another balance-based deduction or stability payment.
            return plan;
        }
        // LDK Server's event stream is not replayable. Finish any receive that was durably
        // registered before a transient channel/signature/DB failure.
        self.retry_pending_signed_stability(ldk, btc_price).await;
        // A missed outcome event is recovered here, before any channel is considered for a new top-up.
        let top_ups_in_flight = self.resolve_top_ups_in_flight(ldk).await;
        if btc_price <= 0.0 {
            return plan;
        }
        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(r) => r.channels,
            Err(e) => {
                tracing::warn!("[stable] run_tick: list_channels failed: {}", e);
                return plan;
            }
        };
        // One snapshot per logical channel: LDK draws user_channel_id at random per channel, and a splice keeps the same channel entry.
        let mut by_user_channel_id: std::collections::HashMap<u128, Channel> =
            std::collections::HashMap::new();
        for c in &channels {
            if let Some(uid) = parse_user_channel_id(&c.user_channel_id) {
                by_user_channel_id.insert(uid, c.clone());
            }
        }
        // Payments from the user that the node still lists as unresolved. None when it cannot say.
        let held_msat = match ldk.get_balances(GetBalancesRequest {}).await {
            Ok(r) => Some(unresolved_user_payments_msat(&r.lightning_balances)),
            Err(e) => {
                tracing::warn!("[stable] run_tick: get_balances failed: {}", e);
                None
            }
        };

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        let percent_threshold = stable_channels::constants::STABILITY_THRESHOLD_PERCENT;
        let dollar_threshold = stable_channels::constants::STABILITY_THRESHOLD_USD;
        let cooldown = stable_channels::constants::STABILITY_PAYMENT_COOLDOWN_SECS as i64;

        // Accepted USD and sat allocations for backstop SYNCs sent after the iter_mut borrow ends.
        let mut backstop_syncs: Vec<(u128, String, f64, u64, String)> = Vec::new();
        // Wakes are collected and returned, not sent here: the push cooldown is node-scoped, so the caller picks one push per peer.
        let mut deferred_user_wakes: Vec<String> = Vec::new();
        let mut deferred_lsp_wakes: Vec<WakeSettlementRequest> = Vec::new();
        const BACKSTOP_DEBOUNCE_TICKS: u8 = 2;

        for sc in self.stable_channels.iter_mut() {
            if let TickScope::WokenPeer(peer) = scope {
                if sc.counterparty.to_string() != peer {
                    continue;
                }
            }
            if self.pending_splices.contains_key(&sc.user_channel_id) {
                // A failed splice save must finish before a tick can change these books.
                continue;
            }
            if sc.expected_usd.0 < 0.01 && sc.backing_sats == 0 {
                continue;
            }
            let Some(c) = by_user_channel_id.get(&sc.user_channel_id) else { continue; };

            let (our_sats, their_sats) = channel_peer_balances(c);
            let mut proposed = sc.clone();
            proposed.stable_provider_btc = Bitcoin::from_sats(our_sats);
            proposed.stable_receiver_btc = Bitcoin::from_sats(their_sats);
            proposed.stable_provider_usd = USD::from_bitcoin(proposed.stable_provider_btc, btc_price);
            proposed.stable_receiver_usd = USD::from_bitcoin(proposed.stable_receiver_btc, btc_price);
            proposed.latest_price = btc_price;

            // Balance-truth backstop: live balance below backing means a spend went unreconciled (no PaymentForwarded) — deduct + SYNC. Debounced so a forward's own event can deduct first, and so a payment the node has not listed yet is not read as a spend.
            let uid = sc.user_channel_id;
            // None when the read failed or the report leaves this channel out, which a node does not do to an open channel.
            let channel_held_msat = held_msat.as_ref().and_then(|held| held.get(&c.channel_id).copied());
            // Sats in a payment the user sent that has not resolved may come back, so only a balance they could not restore counts as a spend. Sats received while a check is open cannot cover it.
            let received_msat = self.spend_debounce.get(&uid).map_or(0, |check| check.received_msat);
            let recoverable_sats = user_sats_without_received(c, channel_held_msat.unwrap_or(0), received_msat);
            if matches!(scope, TickScope::WokenPeer(_)) {
                // The debounce counts regular ticks 60s apart, so a wake pass must not advance it; nor may it top up a channel whose possible spend is still unreconciled.
                if recoverable_sats < sc.backing_sats {
                    continue;
                }
                self.spend_debounce.remove(&uid);
            } else if recoverable_sats < sc.backing_sats {
                // Without the node's report on this channel a held payment cannot be told from a spend: note the live balance, then leave the channel and its count to a tick that has it.
                if channel_held_msat.is_none() {
                    // The key changes once a day, so the ledger keeps one record a day and not one per tick.
                    stable_channels::audit::audit_event(
                        "LDK_CALL_FAILED",
                        serde_json::json!({
                            "op": "get_balances", "context": "run_tick",
                            "channel_id": c.channel_id, "user_channel_id": uid.to_string(),
                            "error": if held_msat.is_none() { "read_failed" } else { "channel_not_in_report" },
                            "dedup_key": format!("lsp:balance-report-missing:{uid}:{}", Self::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS),
                        }),
                    );
                    *sc = proposed;
                    continue;
                }
                let shortfall_sats = sc.backing_sats - recoverable_sats;
                let (count, seen_sats) = {
                    let check = self.spend_debounce.entry(uid).or_default();
                    check.sightings = check.sightings.saturating_add(1);
                    if check.sightings == 1 {
                        check.seen_sats = shortfall_sats;
                    }
                    (check.sightings, check.seen_sats)
                };
                if count >= BACKSTOP_DEBOUNCE_TICKS {
                    // Deduct the smaller shortfall the two ticks saw, with every unresolved payment returned, then put the live balance back.
                    proposed.stable_receiver_btc = Bitcoin::from_sats(sc.backing_sats - shortfall_sats.min(seen_sats));
                    let usd_deducted = stable_channels::stable::reconcile_outgoing(&mut proposed, btc_price);
                    proposed.stable_receiver_btc = Bitcoin::from_sats(their_sats);
                    // Sats received during the check stay native.
                    proposed.native_sats = their_sats.saturating_sub(proposed.backing_sats);
                    stable_channels::stable::recompute_native(&mut proposed);
                    // Any gap left is what this tick saw beyond the first sighting: a first sighting of its own, which receives before this tick may have covered.
                    let unseen_sats = proposed.backing_sats.saturating_sub(user_sats_without_received(c, channel_held_msat.unwrap_or(0), 0));
                    if unseen_sats > 0 {
                        self.spend_debounce.insert(uid, SpendCheck { sightings: 1, seen_sats: unseen_sats, received_msat: 0 });
                    } else {
                        self.spend_debounce.remove(&uid);
                    }
                    if let Some(usd_deducted) = usd_deducted {
                        if let Err(e) = self.db.save_channel(
                            &c.channel_id,
                            &format!("{}", uid),
                            proposed.expected_usd.0,
                            proposed.backing_sats,
                            proposed.native_sats,
                            proposed.note.as_deref(),
                        ) {
                            tracing::error!("[stable] backstop save_channel failed: {}", e);
                            stable_channels::audit::audit_event(
                                "DB_WRITE_FAILED",
                                serde_json::json!({ "op": "save_channel", "context": "backstop", "user_channel_id": format!("{}", uid), "channel_id": c.channel_id, "error": e.to_string() }),
                            );
                            let data = serde_json::json!({
                                "channel_id": c.channel_id, "user_channel_id": uid.to_string(),
                                "their_sats": their_sats, "received_msat": received_msat, "usd_deducted": usd_deducted,
                                "new_expected_usd": proposed.expected_usd.0,
                                "new_backing_sats": proposed.backing_sats,
                            });
                            self.pending_book_updates.insert(uid, PendingBookUpdate {
                                channel_id: c.channel_id.clone(), proposed,
                                context: "backstop",
                                audits: vec![("BACKSTOP_STABLE_DEDUCTED", data)],
                                needs_sync: true,
                            });
                            // Preserve the exact failed correction and leave published books intact.
                            continue;
                        }
                        stable_channels::audit::audit_event(
                            "BACKSTOP_STABLE_DEDUCTED",
                            serde_json::json!({
                                "channel_id": c.channel_id,
                                "user_channel_id": format!("{}", uid),
                                "their_sats": their_sats,
                                "received_msat": received_msat,
                                "usd_deducted": usd_deducted,
                                "new_expected_usd": proposed.expected_usd.0,
                                "new_backing_sats": proposed.backing_sats,
                            }),
                        );
                        if proposed.backing_sats <= their_sats {
                            backstop_syncs.push((
                                uid,
                                c.channel_id.clone(),
                                proposed.expected_usd.0,
                                proposed.backing_sats,
                                proposed.counterparty.to_string(),
                            ));
                        } else {
                            // Backing above the live balance still holds an unresolved payment. Publish once the books match it.
                            self.startup_sync_pending.insert(uid);
                        }
                    }
                }
            } else {
                self.spend_debounce.remove(&uid);
            }
            *sc = proposed;

            let stable_usd_value = if sc.backing_sats > 0 {
                (sc.backing_sats as f64 / 100_000_000.0) * btc_price
            } else {
                sc.stable_receiver_usd.0
            };
            let target = sc.expected_usd.0;
            let percent_from_par =
                (((stable_usd_value - target) / target.max(0.01)) * 100.0).abs();
            let dollars_from_par = (stable_usd_value - target).abs();

            if percent_from_par < percent_threshold
                || dollars_from_par < dollar_threshold
            {
                continue;
            }
            if sc.risk_level > stable_channels::constants::MAX_RISK_LEVEL {
                let (lo, lv) = self.stability_throttle.get(&sc.user_channel_id).cloned().unwrap_or_default();
                if stability_should_log(&lo, "high_risk", lv, stable_usd_value, target, dollar_threshold, percent_threshold, false) {
                    stable_channels::audit::audit_event(
                        "STABILITY_SKIP_HIGH_RISK",
                        serde_json::json!({
                            "channel_id": sc.channel_id.to_string(),
                            "user_channel_id": format!("{}", sc.user_channel_id),
                            "risk_level": sc.risk_level,
                        }),
                    );
                    self.stability_throttle.insert(sc.user_channel_id, ("high_risk".to_string(), stable_usd_value));
                }
                continue;
            }
            if now - sc.last_stability_payment < cooldown {
                let (lo, lv) = self.stability_throttle.get(&sc.user_channel_id).cloned().unwrap_or_default();
                if stability_should_log(&lo, "cooldown", lv, stable_usd_value, target, dollar_threshold, percent_threshold, false) {
                    stable_channels::audit::audit_event(
                        "STABILITY_COOLDOWN",
                        serde_json::json!({
                            "channel_id": sc.channel_id.to_string(),
                            "user_channel_id": format!("{}", sc.user_channel_id),
                            "seconds_since_last": now - sc.last_stability_payment,
                            "cooldown_secs": cooldown,
                        }),
                    );
                    self.stability_throttle.insert(sc.user_channel_id, ("cooldown".to_string(), stable_usd_value));
                }
                continue;
            }

            let is_receiver_below_expected = stable_usd_value < target;
            let direction = if is_receiver_below_expected {
                "lsp_to_user"
            } else {
                "user_to_lsp"
            };
            let equilibrium_sats = ((target / btc_price) * 100_000_000.0) as u64;
            let amount_sats = if is_receiver_below_expected {
                // Pay exactly the sats that reach equilibrium; a separately rounded amount can land one sat short and leave the balance below backing for good.
                let held_sats = if sc.backing_sats > 0 { sc.backing_sats } else { their_sats };
                equilibrium_sats.saturating_sub(held_sats)
            } else {
                ((dollars_from_par / btc_price) * 100_000_000.0) as u64
            };
            let amount_msat = amount_sats.saturating_mul(1000);

            if c.is_usable {
                if is_receiver_below_expected {
                    if top_ups_in_flight.as_ref().is_none_or(|channels| channels.contains(&sc.user_channel_id)) {
                        // The top-up already on the way covers this drift; another would pay it twice.
                        continue;
                    }
                    if sc.backing_sats == 0 {
                        // No backing was ever recorded: book the sats already held first, so the claim's "add what was sent" lands on equilibrium.
                        let held_sats = their_sats.min(equilibrium_sats);
                        if let Err(e) = self.db.save_channel(
                            &c.channel_id,
                            &c.user_channel_id,
                            sc.expected_usd.0,
                            held_sats,
                            their_sats - held_sats,
                            sc.note.as_deref(),
                        ) {
                            stable_channels::audit::audit_event(
                                "DB_WRITE_FAILED",
                                serde_json::json!({ "op": "save_channel", "context": "record_held_backing", "user_channel_id": c.user_channel_id.clone(), "channel_id": c.channel_id, "error": e.to_string() }),
                            );
                            continue;
                        }
                        sc.backing_sats = held_sats;
                        sc.native_sats = their_sats - held_sats;
                        stable_channels::stable::recompute_native(sc);
                    }
                    let settlement_id = stable_channels::stable::new_stability_settlement_id();
                    let created_at = now.max(0) as u64;
                    let expires_at = created_at.saturating_add(STABILITY_PAYMENT_AUTH_TTL_SECS);
                    let payload = match stable_channels::stable::build_stability_payment_payload(
                        &settlement_id,
                        &c.channel_id,
                        amount_msat,
                        StabilityPaymentDirection::LspToUser,
                        sc.expected_usd.0,
                        created_at,
                        expires_at,
                    ) {
                        Ok(payload) => payload,
                        Err(error) => {
                            stable_channels::audit::audit_event(
                                "STABILITY_PAYMENT_SERIALIZE_FAILED",
                                serde_json::json!({
                                    "channel_id": c.channel_id,
                                    "user_channel_id": format!("{}", sc.user_channel_id),
                                    "settlement_id": settlement_id,
                                    "amount_msat": amount_msat,
                                    "error": error.to_string(),
                                }),
                            );
                            continue;
                        }
                    };
                    let signature = match ldk
                        .sign_message(SignMessageRequest {
                            message: payload.as_bytes().to_vec().into(),
                        })
                        .await
                    {
                        Ok(response) if !response.signature.is_empty() => response.signature,
                        Ok(_) => {
                            stable_channels::audit::audit_event(
                                "STABILITY_PAYMENT_SIGN_FAILED",
                                serde_json::json!({
                                    "channel_id": c.channel_id,
                                    "user_channel_id": format!("{}", sc.user_channel_id),
                                    "settlement_id": settlement_id,
                                    "reason": "empty_signature",
                                }),
                            );
                            continue;
                        }
                        Err(error) => {
                            stable_channels::audit::audit_event(
                                "STABILITY_PAYMENT_SIGN_FAILED",
                                serde_json::json!({
                                    "channel_id": c.channel_id,
                                    "user_channel_id": format!("{}", sc.user_channel_id),
                                    "settlement_id": settlement_id,
                                    "error": error.to_string(),
                                }),
                            );
                            continue;
                        }
                    };
                    let envelope = match stable_channels::stable::build_stability_signed_envelope(
                        payload,
                        signature,
                    ) {
                        Ok(envelope) => envelope,
                        Err(error) => {
                            stable_channels::audit::audit_event(
                                "STABILITY_PAYMENT_SERIALIZE_FAILED",
                                serde_json::json!({
                                    "channel_id": c.channel_id,
                                    "user_channel_id": format!("{}", sc.user_channel_id),
                                    "settlement_id": settlement_id,
                                    "stage": "envelope",
                                    "error": error.to_string(),
                                }),
                            );
                            continue;
                        }
                    };
                    let Some((preimage, payment_id)) = new_keysend_preimage() else {
                        stable_channels::audit::audit_event(
                            "STABILITY_PAYMENT_SERIALIZE_FAILED",
                            serde_json::json!({
                                "channel_id": c.channel_id,
                                "user_channel_id": format!("{}", sc.user_channel_id),
                                "settlement_id": settlement_id,
                                "stage": "preimage",
                            }),
                        );
                        continue;
                    };
                    let send_req = SpontaneousSendRequest {
                        amount_msat,
                        node_id: sc.counterparty.to_string(),
                        route_parameters: None,
                        // Fixes the payment id before the send, so the record can be written first and a send with an unknown outcome is looked up by it.
                        preimage: Some(preimage),
                        // Keep the marker during the mobile rollout. Upgraded receivers must
                        // prefer and validate the signed record whenever both are present.
                        custom_tlvs: vec![
                            CustomTlvRecord {
                                type_num: stable_channels::constants::STABLE_CHANNEL_TLV_TYPE,
                                value: vec![1u8].into(),
                            },
                            CustomTlvRecord {
                                type_num: SIGNED_STABILITY_TLV_TYPE,
                                value: envelope.into_bytes().into(),
                            },
                        ],
                    };
                    // Recorded before it is sent: a top-up whose record fails is never paid, and one whose send fails keeps its channel from a second until the node or an operator says whether it left.
                    match self.db.record_stability_top_up_in_flight(
                        &payment_id,
                        &c.user_channel_id,
                        &c.channel_id,
                        amount_sats,
                        sc.expected_usd.0,
                        sc.backing_sats,
                        sc.native_sats,
                        amount_msat,
                        direction,
                        &sc.counterparty.to_string(),
                    ) {
                        Ok(true) => {},
                        Ok(false) => {
                            stable_channels::audit::audit_event(
                                "DB_WRITE_FAILED",
                                serde_json::json!({ "op": "record_stability_top_up_in_flight", "kind": "stability", "payment_id": payment_id, "user_channel_id": c.user_channel_id.clone(), "channel_id": c.channel_id.clone(), "error": if amount_sats == 0 { "zero amount, nothing to record" } else { "payment id already recorded" } }),
                            );
                            continue;
                        },
                        Err(e) => {
                            tracing::error!(
                                "[stable] record_settlement (stability) failed: {}",
                                e
                            );
                            stable_channels::audit::audit_event(
                                "DB_WRITE_FAILED",
                                serde_json::json!({ "op": "record_stability_top_up_in_flight", "kind": "stability", "payment_id": payment_id, "user_channel_id": c.user_channel_id.clone(), "channel_id": c.channel_id.clone(), "error": e.to_string() }),
                            );
                            self.stability_throttle.insert(sc.user_channel_id, ("payment_persist_failed".to_string(), stable_usd_value));
                            continue;
                        },
                    }
                    match ldk.spontaneous_send(send_req).await {
                        Ok(resp) => {
                            stable_channels::audit::audit_event(
                                "STABILITY_PAYMENT_V1_SENT",
                                serde_json::json!({
                                    "payment_id": resp.payment_id,
                                    "settlement_id": settlement_id,
                                    "channel_id": c.channel_id,
                                    "user_channel_id": c.user_channel_id,
                                    "amount_msat": amount_msat,
                                    "direction": "lsp_to_user",
                                }),
                            );
                            if !resp.payment_id.is_empty() && resp.payment_id != payment_id {
                                // LDK Node derives the id from the preimage, so only a node that ignores it gives another; its outcome events carry that one.
                                tracing::warn!("[stable] node gave top-up {} the id {}", payment_id, resp.payment_id);
                                if let Err(e) = self.db.rekey_stability_top_up(&payment_id, &resp.payment_id) {
                                    stable_channels::audit::audit_event(
                                        "DB_WRITE_FAILED",
                                        serde_json::json!({ "op": "rekey_stability_top_up", "payment_id": payment_id, "node_payment_id": resp.payment_id, "user_channel_id": c.user_channel_id.clone(), "error": e.to_string() }),
                                    );
                                }
                            }
                            self.stability_throttle.insert(sc.user_channel_id, ("payment_sent".to_string(), stable_usd_value));
                        },
                        Err(e) => {
                            tracing::warn!(
                                "[stable] run_tick: spontaneous_send failed: {}",
                                e
                            );
                            stable_channels::audit::audit_event(
                                "STABILITY_PAYMENT_FAILED",
                                serde_json::json!({
                                    "channel_id": c.channel_id,
                                    "user_channel_id": c.user_channel_id.clone(),
                                    "direction": direction,
                                    "error": e.to_string(),
                                }),
                            );
                            self.stability_throttle.insert(sc.user_channel_id, ("payment_failed".to_string(), stable_usd_value));
                            // An error can follow a send that went out, so it is never sent again: the node's record of its payment id, or an operator, decides.
                        },
                    }
                } else {
                    // User above par: CHECK_ONLY. The LSP can only push value, not pull, so do nothing here (no cooldown bump).
                    let (lo, lv) = self.stability_throttle.get(&sc.user_channel_id).cloned().unwrap_or_default();
                    if stability_should_log(&lo, "check_only", lv, stable_usd_value, target, dollar_threshold, percent_threshold, true) {
                        stable_channels::audit::audit_event(
                            "STABILITY_CHECK_ONLY",
                            serde_json::json!({
                                "channel_id": c.channel_id,
                                "user_channel_id": c.user_channel_id.clone(),
                                "direction": direction,
                                "stable_usd_value": stable_usd_value,
                                "expected_usd": target,
                            }),
                        );
                        self.stability_throttle.insert(sc.user_channel_id, ("check_only".to_string(), stable_usd_value));
                    }
                }
            } else {
                let counterparty = sc.counterparty.to_string();
                if direction == "lsp_to_user" {
                    deferred_lsp_wakes.push(WakeSettlementRequest {
                        user_channel_id: sc.user_channel_id,
                        channel_id: c.channel_id.clone(),
                        counterparty: counterparty.clone(),
                    });
                } else {
                    deferred_user_wakes.push(counterparty.clone());
                }
                let key = format!("push_queued:{}", direction);
                let (lo, lv) = self.stability_throttle.get(&sc.user_channel_id).cloned().unwrap_or_default();
                if stability_should_log(&lo, &key, lv, stable_usd_value, target, dollar_threshold, percent_threshold, true) {
                    stable_channels::audit::audit_event(
                        "STABILITY_PUSH_QUEUED",
                        serde_json::json!({
                            "channel_id": c.channel_id,
                            "user_channel_id": c.user_channel_id.clone(),
                            "node_id": sc.counterparty.to_string(),
                            "direction": direction,
                            "stable_usd_value": stable_usd_value,
                            "expected_usd": target,
                        }),
                    );
                    self.stability_throttle.insert(sc.user_channel_id, (key, stable_usd_value));
                }
            }
        }

        for counterparty in deferred_user_wakes {
            plan.notifications.push(WakeNotificationRequest {
                node_id: counterparty,
                direction: "user_to_lsp".to_string(),
                settlement: None,
            });
        }

        for request in deferred_lsp_wakes {
            plan.notifications.push(WakeNotificationRequest {
                node_id: request.counterparty.clone(),
                direction: "lsp_to_user".to_string(),
                settlement: Some(request),
            });
        }

        for (uid, channel_id, expected_usd, backing_sats, counterparty) in backstop_syncs {
            let sent = self
                .send_sync_message(
                    ldk,
                    uid,
                    &channel_id,
                    expected_usd,
                    backing_sats,
                    &counterparty,
                )
                .await;
            if !sent {
                self.startup_sync_pending.insert(uid);
            }
        }
        // The books run once this plan is handed back, and only after a tick that got this far.
        if matches!(scope, TickScope::All) {
            self.books_due = true;
        }
        plan
    }

    /// The books' part of a regular tick, run once its plan is handed back so neither the lock's release nor its wakes wait on it: its own channel and balance reads, then LDK's totals, within one budget.
    pub(crate) async fn run_books_tick(&mut self, ldk: &dyn LdkServerCalls) {
        if !std::mem::take(&mut self.books_due) {
            return;
        }
        // The ledger's last row, read before anything else, bounds where the forwards of a later catch-up can be.
        let tick_event_id = self.db.ledger_last_event_id().map_err(|e| books_order_failed(true, "order_position", &e)).ok();
        let mut pass = OrderPass { tick_event_id, ..Default::default() };
        self.books_tick_reads(ldk, &mut pass).await;
        // Order questions settle on every regular tick, whatever the pass could read.
        if let Err(e) = self.db.settle_order_questions(&pass) {
            books_order_failed(false, "order_settle", &e);
        }
    }

    /// The reads `run_books_tick` makes before its pass, which notes in `pass` what it read.
    async fn books_tick_reads(&mut self, ldk: &dyn LdkServerCalls, pass: &mut OrderPass) {
        // With no channel tracked there are no books to anchor, catch up or check, so the inbox and LDK are not read.
        if self.stable_channels.is_empty() {
            self.books_anchor_candidates.clear();
            self.books_waiting_ticks.clear();
            return;
        }
        let deadline = self.books_reads.deadline();
        let channels: std::collections::HashMap<u128, Channel> = match self.books_reads.within(deadline, ldk.list_channels(ListChannelsRequest {})).await {
            Ok(r) => r.channels.into_iter().filter_map(|c| parse_user_channel_id(&c.user_channel_id).map(|uid| (uid, c))).collect(),
            Err(e) => return books_read_unanswered("list_channels", "channels", &e),
        };
        // Every listing keeps each peer's channel count, even on a tick whose pass cannot run.
        self.save_books_peer_channels(&channels);
        // An event held since the plan leaves the books to the next tick, as one held before it does, with a record each day it lasts.
        if let Some(uid) = self.pending_book_updates.keys().chain(self.pending_splices.keys()).next() {
            let reason = if self.pending_book_updates.is_empty() { "splice_unsaved" } else { "correction_unsaved" };
            return books_skipped("books_pass", reason, "node", serde_json::json!({ "user_channel_id": uid.to_string() }));
        }
        // Payments from the user, and to them, that the node still lists as unresolved. None when it cannot say.
        let in_flight = match self.books_reads.within(deadline, ldk.get_balances(GetBalancesRequest {})).await {
            Ok(r) => Some((unresolved_user_payments_msat(&r.lightning_balances), unresolved_payments_to_user_msat(&r.lightning_balances))),
            // A failed balance read is LDK_CALL_FAILED only for a channel the tick holds back for it, so the books record what they skip.
            Err(e) => {
                books_skipped("books_pass", "balances_unread", "node", serde_json::json!({ "error": e.to_string() }));
                None
            }
        };
        // Top-ups the node has not reported on yet, as stored now, since one may have gone out since the plan.
        let top_ups_in_flight: Option<std::collections::HashSet<u128>> = match self.db.stability_top_ups_in_flight() {
            Ok(top_ups) => Some(top_ups.iter().filter_map(|top_up| parse_user_channel_id(&top_up.user_channel_id)).collect()),
            Err(e) => {
                books_node_read_failed("stability_top_ups_in_flight", &e);
                None
            }
        };
        let held_msat = in_flight.as_ref().map(|(held, paying)| (held, paying));
        self.run_books_pass(ldk, deadline, &channels, held_msat, top_ups_in_flight.as_ref(), pass).await;
    }

    /// Anchors, catches up and checks each stable channel's books against the channel reads just made and logs where they disagree; it writes books rows and log lines only and moves no money. LDK's totals are read after those reads, by `deadline`.
    async fn run_books_pass(
        &mut self,
        ldk: &dyn LdkServerCalls,
        deadline: tokio::time::Instant,
        channels: &std::collections::HashMap<u128, Channel>,
        held_msat: Option<InFlightMsat<'_>>,
        top_ups_in_flight: Option<&std::collections::HashSet<u128>>,
        pass: &mut OrderPass,
    ) {
        // A candidate only counts on the next pass, so one this pass does not record again is dropped.
        let candidates = std::mem::take(&mut self.books_anchor_candidates);
        // Without a readable inbox a forward still waiting in it cannot be told apart from one the books missed, so nothing is anchored, caught up or checked.
        let Some(inbox) = self.event_inbox.as_ref() else {
            return self.note_books_blocked(channels, "inbox_unavailable");
        };
        let read = crate::event_loop::off_worker(inbox, |inbox| (inbox.waiting_forwards(crate::books::BOOKS_INBOX_ROWS_LIMIT), inbox.is_empty())).await;
        let (queued_forwards, inbox_empty) = match read {
            (Ok(Some(queued)), Ok(empty)) => (queued, empty),
            (Ok(None), _) => return self.note_books_blocked(channels, "events_backlog"),
            (Err(e), _) | (_, Err(e)) => {
                inbox_unreadable("books_pass", &e);
                return self.note_books_blocked(channels, "inbox_unreadable");
            }
        };
        let totals_after = match self.books_reads.within(deadline, crate::books::forwarding_totals(ldk)).await {
            Ok(totals) => {
                self.books_reads.tick_read_succeeded();
                totals
            }
            Err(e) => {
                books_read_unanswered("list_channel_forwarding_stats", "stats", &e);
                return self.note_books_blocked(channels, "stats_unavailable");
            }
        };
        pass.full = true;
        pass.clean = inbox_empty;
        // Pay-backs still to be applied: paid, and booked only once their signature is checked.
        let settling = self.pay_backs_to_apply_msat();
        // A payment to the user whose outcome is still to come books money the anchor may already hold; after the hour a SYNC is given up in, a row no longer counts.
        let paying = match self.db.channels_awaiting_lsp_payment(Self::unix_time_secs().saturating_sub(SYNC_PENDING_TIMEOUT_SECS as i64)) {
            Ok(paying) => Some(paying),
            Err(e) => {
                books_node_read_failed("channels_awaiting_lsp_payment", &e);
                None
            }
        };
        let events_waiting = !inbox_empty;
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(i64::MAX as u128) as i64;
        let tracked: Vec<u128> = self.stable_channels.iter().map(|sc| sc.user_channel_id).collect();
        self.books_waiting_ticks.retain(|uid, _| tracked.contains(uid));
        // A pay-back explains a gap only for as long as a payment is waited for.
        let settling_recent = match self.db.channels_with_inbound_stability_settlements_since(Self::unix_time_secs().saturating_sub(SYNC_PENDING_TIMEOUT_SECS as i64)) {
            Ok(recent) => Some(recent),
            Err(e) => {
                books_node_read_failed("channels_with_inbound_stability_settlements_since", &e);
                None
            }
        };
        // A top-up an older daemon added to backing when it sent it explains backing above the books for as long as a payment is waited for.
        let legacy_top_ups_recent: Option<std::collections::HashSet<u128>> = match self.db.legacy_stability_payments_pending() {
            Ok(pending) => {
                let since = Self::unix_time_secs().saturating_sub(SYNC_PENDING_TIMEOUT_SECS as i64);
                Some(pending.into_iter().filter(|(_, _, recorded_at)| *recorded_at >= since).filter_map(|(_, uid, _)| parse_user_channel_id(&uid)).collect())
            }
            Err(e) => {
                books_node_read_failed("legacy_stability_payments_pending", &e);
                None
            }
        };
        for uid in tracked {
            let Some(c) = channels.get(&uid) else { continue };
            let books = match self.db.booked_balance(uid) {
                Ok(Some(books)) if books.closed_at.is_some() => continue,
                Ok(books) => books,
                Err(e) => {
                    books_db_failed(true, "booked_balance", uid, &c.channel_id, &e);
                    continue;
                }
            };
            let totals = totals_after.get(&c.channel_id).copied();
            let Some(books) = books else {
                // Anchor only from a balance with nothing on the way into or out of it, and no forward between the reads.
                let channel_key = c.channel_id.to_ascii_lowercase();
                let blocking: Vec<&'static str> = [
                    (!inbox_empty, "events_waiting"),
                    (top_ups_in_flight.is_none_or(|in_flight| in_flight.contains(&uid)), "top_up_on_the_way"),
                    (settling.as_ref().is_none_or(|settling| settling.contains_key(&channel_key)), "settlement_pending"),
                    (paying.as_ref().is_none_or(|paying| paying.contains(&uid)), "lsp_payment_pending"),
                    (held_msat.is_none(), "balances_unread"),
                    (held_msat.is_some_and(|(held, _)| held.get(&c.channel_id) != Some(&0)), "held_payment"),
                    (c.inbound_capacity_msat == 0, "reserve_hidden"),
                    (crate::books::splice_suspected(c, 0, 0), "splice_suspected"),
                ]
                .into_iter()
                .filter_map(|(blocks, name)| blocks.then_some(name))
                .collect();
                if !blocking.is_empty() {
                    self.note_books_waiting(uid, &c.channel_id, &blocking);
                    continue;
                }
                let user_msat = c.inbound_capacity_msat.saturating_add(c.counterparty_unspendable_punishment_reserve.saturating_mul(1000));
                let reading = (user_msat, totals.unwrap_or_default());
                // A payment still landing can leave one reading settled but not the next, so the books start from two in a row; the same totals read after both show no forward was counted around this tick's channel read.
                if candidates.get(&uid) != Some(&reading) {
                    self.books_anchor_candidates.insert(uid, reading);
                    self.note_books_waiting(uid, &c.channel_id, &["reading_changed"]);
                    continue;
                }
                let detail = serde_json::json!({ "source": "tick" });
                // A payment whose channel comes from a record is booked only while its peer has this one channel with the LSP.
                let peer_channels = peer_channel_count(channels.values(), &c.counterparty_node_id);
                if let Err(e) = self.db.anchor_booked_balance(uid, &c.channel_id, user_msat, c.channel_value_sats, peer_channels, reading.1, detail) {
                    books_db_failed(false, "anchor_booked_balance", uid, &c.channel_id, &e);
                    self.books_anchor_candidates.insert(uid, reading);
                    self.note_books_waiting(uid, &c.channel_id, &["anchor_write_failed"]);
                } else {
                    self.books_waiting_ticks.remove(&uid);
                    // Books anchored from this pass's totals hold every forward counted before it.
                    pass.finished.insert(uid);
                }
                continue;
            };
            self.books_waiting_ticks.remove(&uid);
            // Forwards LDK counts that wait in the inbox have already left or reached the live balance, and their events book them.
            let queued = queued_forwards.get(&c.channel_id).copied().unwrap_or_default();
            if queued != ForwardCursor::default() {
                pass.queued.insert(uid, OrderSides { spent_msat: queued.spent_msat, received_msat: queued.received_msat });
            }
            // LDK lists a channel only once it counts a forward on it, so a missing entry reads as zero totals: caught up only for books that start from zero, like any totals behind the cursor.
            let mut finished = !crate::books::totals_behind_cursor(books.cursor, totals);
            let mut booked_msat = books.booked_user_msat;
            let mut caught_up = false;
            // Forwards LDK counted beyond the cursor whose events never came are booked as their sum; their order moves no money while the books only log.
            if let Some(caught) = crate::books::catch_up(books.cursor, totals.unwrap_or(books.cursor), queued) {
                let next = caught.cursor;
                let change = BookChange {
                    user_channel_id: uid,
                    delta_msat: caught.net_msat,
                    reason: BookReason::ForwardCatchUp,
                    evidence: format!("{}:{}:{}:{}", next.spent_count, next.received_count, next.spent_msat, next.received_msat),
                    cursor: Some(next),
                    channel_value_sats: None,
                    detail: serde_json::json!({ "spent_msat": caught.spent_msat, "received_msat": caught.received_msat }),
                };
                let caught_sides = OrderSides { spent_msat: caught.spent_msat, received_msat: caught.received_msat };
                match self.db.book_catch_up(&change, caught_sides) {
                    Ok((outcome, order_error)) => {
                        if let BookOutcome::Applied { after_msat, .. } = outcome {
                            booked_msat = after_msat;
                            caught_up = true;
                            pass.caught_up.insert(uid);
                        }
                        // The catch-up is booked either way; only its order question is missing, so its loss stays after the channel's pass mark.
                        if let Some(e) = order_error {
                            finished = false;
                            books_db_failed(false, "order_record", uid, &c.channel_id, &e);
                        }
                    }
                    Err(e) => {
                        // Books behind the live balance by a write that failed are no evidence of a gap.
                        books_db_failed(false, "book", uid, &c.channel_id, &e);
                        continue;
                    }
                }
            }
            // Only a channel that finished here moves its pass mark; one the pass skipped or did not list keeps it.
            if finished {
                pass.finished.insert(uid);
            }
            // A balance read that failed is no evidence, so the books are not checked against it.
            let Some((held_msat, paying_user_msat)) = held_msat else { continue };
            // A channel the report leaves out may have payments in flight it does not show, so it is not checked either.
            let Some(held) = held_msat.get(&c.channel_id).copied() else { continue };
            let paying_user = paying_user_msat.get(&c.channel_id).copied().unwrap_or(0);
            let splice_suspected = crate::books::splice_suspected(c, held, paying_user);
            // A splice that locked while the daemon was away has no Ready event to book it, so the first check whose listing shows the new value does.
            let value_changed = c.channel_value_sats != books.channel_value_sats;
            let mut splice_booked = false;
            if value_changed {
                // A list of pay-backs that cannot be read may hold one, so a drop no record names is left to the next check.
                let weighing = settling.as_ref().map(|settling| SpliceWeighing {
                    on_the_way_msat: held.saturating_add(paying_user).saturating_add(settling.get(&c.channel_id.to_ascii_lowercase()).copied().unwrap_or(0)),
                    to_user_msat: paying_user,
                    totals: totals.unwrap_or(books.cursor),
                    queued,
                });
                match self.book_splice(uid, None, c, weighing) {
                    SpliceBooking::Booked(BookOutcome::Applied { after_msat, .. }) => {
                        booked_msat = after_msat;
                        splice_booked = true;
                    }
                    SpliceBooking::Booked(_) => {}
                    // Books left on the old value by a read or write that failed are no evidence of a gap.
                    SpliceBooking::Nothing | SpliceBooking::Unweighed => continue,
                }
            }
            let Some((backing_sats, native_sats)) =
                self.stable_channels.iter().find(|sc| sc.user_channel_id == uid).map(|sc| (sc.backing_sats, sc.native_sats))
            else {
                continue;
            };
            // The pass runs only with no correction left to save, so the stored backing is current.
            let backing_msat = backing_sats.saturating_mul(1000);
            let live = crate::books::live_user_balance(c, held);
            let channel_key = c.channel_id.to_ascii_lowercase();
            let settlement_pending = settling.as_ref().is_some_and(|settling| settling.contains_key(&channel_key));
            let top_up_on_the_way = top_ups_in_flight.is_some_and(|in_flight| in_flight.contains(&uid));
            // A payment still to land or leave explains a gap for this tick, and a list that cannot be read may hold one.
            let settling_or_unknown = settling_recent.as_ref().is_none_or(|settling| settling.contains(&channel_key));
            // A listed value the books have not taken yet is a splice still to be booked, not a receipt.
            let value_unbooked = value_changed && !splice_booked;
            let legacy_top_up_or_unknown = legacy_top_ups_recent.as_ref().is_none_or(|pending| pending.contains(&uid));
            // Forwards caught up from totals read after this tick's balance may not show in it yet, so a gap they leave is not counted this tick.
            let explained = crate::books::Explained {
                below: caught_up || events_waiting || settling_or_unknown || legacy_top_up_or_unknown,
                above: caught_up
                    || events_waiting
                    || settling_or_unknown
                    || value_unbooked
                    || top_ups_in_flight.is_none_or(|in_flight| in_flight.contains(&uid))
                    || paying.as_ref().is_none_or(|paying| paying.contains(&uid)),
            };
            // Money above the books that nothing pending explains is logged once it lasts, never booked: only a payment id or splice proves what it is.
            let checked_msat = crate::books::booked_with_queued(booked_msat, queued);
            let (check, transition) = crate::books::check_books(checked_msat, live, backing_msat, explained, &books.check, now_ms);
            let (books_above_live, backing_above_books) =
                crate::books::gaps_below(checked_msat, live, books.check.accepted_gap_msat, books.check.accepted_backing_gap_msat, backing_msat);
            let mut figures = serde_json::json!({
                "booked_msat": booked_msat, "queued_spent_msat": queued.spent_msat, "queued_received_msat": queued.received_msat,
                "live_low_msat": live.low_msat, "live_high_msat": live.high_msat,
            });
            if backing_above_books {
                figures["backing_msat"] = serde_json::json!(backing_msat);
                figures["backing_gap_msat"] = serde_json::json!(backing_msat.saturating_sub(checked_msat.max(live.high_msat)));
            }
            let seen = crate::books::DisagreementContext {
                top_up_on_the_way,
                splice_suspected,
                settlement_pending,
                events_waiting,
                totals_behind_cursor: crate::books::totals_behind_cursor(books.cursor, totals),
                backing_above_books,
                live_covers_books: !books_above_live,
            };
            let categories = crate::books::disagreement_categories(&check, c, held, &seen);
            let row_figures = crate::books::with_figures(serde_json::json!({ "categories": categories }), &figures);
            let row = crate::books::transition_row(transition, &check, &row_figures);
            // A splice-out waiting to confirm has left the live balance but not yet the books, which move at the lock; once the listing shows a new value the gap is checked as any other.
            let held_for_splice = splice_suspected && !value_changed && check.direction == Some(GapDirection::Below);
            // A check that changed nothing but its time is not written again, so a channel that agrees costs no write a tick.
            let unchanged = row.is_none()
                && transition.is_none()
                && books.check.checked_at_ms.is_some()
                && stable_channels::db::BooksCheck { checked_at_ms: books.check.checked_at_ms, ..check.clone() } == books.check;
            if !held_for_splice && !unchanged {
                if let Err(e) = self.db.save_books_check(uid, &check, row) {
                    books_db_failed(false, "save_books_check", uid, &c.channel_id, &e);
                }
            }
            // Today's stored native lags receipts and the splices it covers, so it has its own line, logged when the difference changes.
            match crate::books::native_difference(booked_msat, backing_sats, native_sats) {
                Some((booked_native_sats, difference_sats)) => {
                    if self.books_native_throttle.insert(uid, difference_sats) != Some(difference_sats) {
                        stable_channels::audit::audit_event(
                            "BOOKED_BALANCE_NATIVE_DIFFERS",
                            serde_json::json!({
                                "channel_id": c.channel_id, "user_channel_id": uid.to_string(), "booked_native_sats": booked_native_sats,
                                "native_sats": native_sats, "backing_sats": backing_sats, "difference_sats": difference_sats,
                                "splice_suspected": splice_suspected, "settlement_pending": settlement_pending, "events_waiting": events_waiting,
                            }),
                        );
                    }
                }
                None => {
                    self.books_native_throttle.remove(&uid);
                }
            }
            if held_for_splice {
                continue;
            }
            if categories.is_empty() {
                self.books_log_throttle.remove(&uid);
                continue;
            }
            let logged = categories.join(",");
            if self.books_log_throttle.get(&uid) == Some(&logged) {
                continue;
            }
            stable_channels::audit::audit_event(
                "BOOKED_BALANCE_DISAGREES",
                crate::books::with_figures(
                    serde_json::json!({
                        "channel_id": c.channel_id, "user_channel_id": uid.to_string(), "categories": categories,
                        "held_msat": held, "backing_sats": backing_sats, "native_sats": native_sats,
                    }),
                    &figures,
                ),
            );
            self.books_log_throttle.insert(uid, logged);
        }
    }

    /// Keeps, on each tracked channel's open books, how many channels its peer has in `channels`; a write that fails is logged and the stored count stays.
    fn save_books_peer_channels(&self, channels: &std::collections::HashMap<u128, Channel>) {
        for sc in &self.stable_channels {
            let Some(c) = channels.get(&sc.user_channel_id) else { continue };
            if let Err(e) = self.db.save_books_peer_channels(sc.user_channel_id, peer_channel_count(channels.values(), &c.counterparty_node_id)) {
                books_db_failed(false, "peer_channels", sc.user_channel_id, &c.channel_id, &e);
            }
        }
    }

    /// Counts a waiting tick for each tracked channel still without books when the books pass cannot run for `blocking`, as the pass itself does.
    fn note_books_blocked(&mut self, channels: &std::collections::HashMap<u128, Channel>, blocking: &'static str) {
        let tracked: Vec<u128> = self.stable_channels.iter().map(|sc| sc.user_channel_id).collect();
        self.books_waiting_ticks.retain(|uid, _| tracked.contains(uid));
        for uid in tracked {
            let Some(c) = channels.get(&uid) else { continue };
            // Open or closed books are not waited for, and books that cannot be read are not counted.
            if !matches!(self.db.booked_balance(uid), Ok(None)) {
                continue;
            }
            let reasons = if c.inbound_capacity_msat == 0 { vec![blocking, "reserve_hidden"] } else { vec![blocking] };
            self.note_books_waiting(uid, &c.channel_id, &reasons);
        }
    }

    /// Counts the regular ticks a channel with a target or backing has gone without books, and once it has waited long raises a daily alarm naming what keeps them from starting; a balance that sits inside the reserve is never anchored, so it raises none.
    fn note_books_waiting(&mut self, uid: u128, channel_id: &str, blocking: &[&'static str]) {
        if !self.stable_channels.iter().any(|sc| sc.user_channel_id == uid && (sc.expected_usd.0 > 0.0 || sc.backing_sats > 0)) {
            return;
        }
        // Whatever else coincides, a balance inside the reserve can never anchor, so its wait is not counted.
        if blocking.contains(&"reserve_hidden") {
            self.books_waiting_ticks.remove(&uid);
            return;
        }
        let ticks = self.books_waiting_ticks.entry(uid).or_insert(0);
        *ticks = ticks.saturating_add(1);
        let ticks = *ticks;
        if ticks < BOOKS_NOT_STARTED_TICKS {
            return;
        }
        let day = Self::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
        stable_channels::audit::audit_event(
            "BOOKED_BALANCE_NOT_STARTED",
            serde_json::json!({
                "channel_id": channel_id, "user_channel_id": uid.to_string(), "ticks_waiting": ticks, "blocking": blocking,
                "dedup_key": format!("lsp:books-not-started:{uid}:{day}"),
            }),
        );
    }

    /// Sign a SYNC_V1 payload and keysend it (1 msat) to the counterparty in custom TLV 13377331.
    /// Returns true only after the accepted payment ID and version are saved for outcome tracking.
    /// Acceptance is not delivery: later failures are retried from the latest committed books.
    /// Allocation state is unchanged, while the version is durably reserved before signing.
    pub async fn send_sync_message(
        &mut self,
        ldk: &dyn LdkServerCalls,
        user_channel_id: u128,
        channel_id: &str,
        expected_usd: f64,
        backing_sats: u64,
        counterparty: &str,
    ) -> bool {
        let sync_version = match self.db.next_sync_version(&format!("{}", user_channel_id)) {
            Ok(version) => version,
            Err(e) => {
                stable_channels::audit::audit_event(
                    "SYNC_MESSAGE_FAILED",
                    serde_json::json!({
                        "user_channel_id": format!("{}", user_channel_id),
                        "channel_id": channel_id,
                        "stage": "reserve_version",
                        "error": e.to_string(),
                    }),
                );
                return false;
            }
        };
        let payload = crate::messages::build_sync_payload(
            channel_id,
            &format!("{}", user_channel_id),
            expected_usd,
            backing_sats,
            sync_version,
        );
        let signature = match ldk
            .sign_message(SignMessageRequest {
                message: payload.as_bytes().to_vec().into(),
            })
            .await
        {
            Ok(r) => r.signature,
            Err(e) => {
                stable_channels::audit::audit_event(
                    "SYNC_MESSAGE_FAILED",
                    serde_json::json!({
                        "user_channel_id": format!("{}", user_channel_id),
                        "channel_id": channel_id,
                        "stage": "sign",
                        "error": e.to_string(),
                    }),
                );
                return false;
            }
        };
        let envelope = crate::messages::build_envelope(payload, signature);
        let req = SpontaneousSendRequest {
            amount_msat: 1,
            node_id: counterparty.to_string(),
            route_parameters: None,
            preimage: None,
            custom_tlvs: vec![CustomTlvRecord {
                type_num: stable_channels::constants::STABLE_CHANNEL_TLV_TYPE,
                value: envelope.into_bytes().into(),
            }],
        };
        match ldk.spontaneous_send(req).await {
            Ok(resp) => {
                if let Err(e) = self.db.record_sync_payment(
                    &resp.payment_id,
                    &user_channel_id.to_string(),
                    sync_version,
                ) {
                    stable_channels::audit::audit_event(
                        "SYNC_MESSAGE_FAILED",
                        serde_json::json!({ "stage": "record_payment", "payment_id": resp.payment_id, "user_channel_id": user_channel_id.to_string(), "error": e.to_string() }),
                    );
                    return false;
                }
                self.startup_sync_pending.remove(&user_channel_id);
                stable_channels::audit::audit_event(
                    "SYNC_MESSAGE_SENT",
                    serde_json::json!({
                        "user_channel_id": format!("{}", user_channel_id),
                        "channel_id": channel_id,
                        "expected_usd": expected_usd,
                        "backing_sats": backing_sats,
                        "sync_version": sync_version,
                        "payment_id": resp.payment_id,
                    }),
                );
                true
            },
            Err(e) => {
                stable_channels::audit::audit_event(
                    "SYNC_MESSAGE_FAILED",
                    serde_json::json!({
                        "user_channel_id": format!("{}", user_channel_id),
                        "channel_id": channel_id,
                        "stage": "send",
                        "error": e.to_string(),
                    }),
                );
                // A refused send counts as a failed attempt, so the retry queue backs off and caps it.
                match self.db.record_refused_sync_attempt(&user_channel_id.to_string(), sync_version) {
                    Ok(()) => {
                        self.startup_sync_pending.remove(&user_channel_id);
                    },
                    Err(error) => tracing::error!("[stable] failed to record refused SYNC for {}: {}", user_channel_id, error),
                }
                false
            }
        }
    }

    /// One side of a forward LDK counts, booked from its own amounts and capped by LDK's totals so a handled event books nothing new; no change when there is nothing to book, and when the books or the totals cannot be read, which is logged and left to the catch-up. Beside it, what the event showed for the order questions.
    async fn forward_booking(
        &self,
        ldk: &dyn LdkServerCalls,
        deadline: tokio::time::Instant,
        user_channel_id: &str,
        channel_id: &str,
        side: crate::books::ForwardSide,
        amount_msat: u64,
    ) -> (Option<BookChange>, Option<(u128, Seen)>) {
        let Some(uid) = parse_user_channel_id(user_channel_id) else { return (None, None) };
        let skipped = (None, Some((uid, Seen::Skipped(amount_msat))));
        let books = match self.db.booked_balance(uid) {
            Ok(Some(books)) if books.closed_at.is_none() => books,
            Ok(_) => return (None, None),
            Err(e) => {
                books_db_failed(true, "booked_balance", uid, channel_id, &e);
                return skipped;
            }
        };
        // After a books read ran out, the tick's catch-up books this forward from the totals once its read succeeds.
        if self.books_reads.stalled() {
            return skipped;
        }
        let totals = match self.books_reads.within(deadline, ldk.get_channel_forwarding_stats(GetChannelForwardingStatsRequest { channel_id: books.channel_id.clone() })).await {
            Ok(r) => r.stats.as_ref().map(crate::books::cursor_from_stats),
            Err(e) => {
                // The key changes once a day, so the ledger keeps one record a day for each channel and not one per forward.
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({
                        "op": "get_channel_forwarding_stats", "context": "book_forward", "user_channel_id": user_channel_id, "channel_id": books.channel_id, "error": e.to_string(),
                        "dedup_key": format!("lsp:books-forward-read:{uid}:{}", Self::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS),
                    }),
                );
                return skipped;
            }
        };
        let cursor = books.cursor;
        let (booked_msat, after) = crate::books::book_forward_event(cursor, totals, side, amount_msat);
        // What the totals counted past the cursor before this event was booked by a catch-up; totals missing or behind the cursor on this side show nothing.
        let ahead = totals.is_some_and(|t| match side {
            crate::books::ForwardSide::OutOfUser => t.spent_msat >= cursor.spent_msat && t.spent_count >= cursor.spent_count,
            crate::books::ForwardSide::IntoUser => t.received_msat >= cursor.received_msat && t.received_count >= cursor.received_count,
        });
        let covered = amount_msat.saturating_sub(booked_msat);
        let seen = (ahead && covered > 0).then_some((uid, Seen::Covered(covered)));
        if booked_msat == 0 && after == cursor {
            return (None, seen);
        }
        let (reason, delta_msat) = match side {
            crate::books::ForwardSide::OutOfUser => (BookReason::ForwardOut, -(booked_msat.min(i64::MAX as u64) as i64)),
            crate::books::ForwardSide::IntoUser => (BookReason::ForwardIn, booked_msat.min(i64::MAX as u64) as i64),
        };
        let change = BookChange {
            user_channel_id: uid,
            delta_msat,
            reason,
            evidence: format!("{}:{}:{}:{}", after.spent_count, after.received_count, after.spent_msat, after.received_msat),
            cursor: Some(after),
            channel_value_sats: None,
            detail: serde_json::json!({ "amount_msat": amount_msat }),
        };
        (Some(change), seen)
    }

    /// Books a payment the LSP sent to a stable user once it succeeded, wherever its success is learned, on the channel the LSP's own record of the send names; the payment id makes it once, and a read or write that fails is logged and skipped.
    pub(crate) fn book_lsp_payment(db: &Database, payment_id: &str, amount_msat: Option<u64>) {
        let uid = match db.lsp_payment_channel(payment_id) {
            Ok(Some(uid)) => uid,
            Ok(None) => return,
            Err(e) => {
                tracing::error!("[stable] books: lsp_payment_channel failed for payment {}: {}", payment_id, e);
                // The key changes once a day, so the ledger keeps one record a day and not one per payment.
                let day = Self::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
                stable_channels::audit::audit_event(
                    "DB_READ_FAILED",
                    serde_json::json!({
                        "op": "lsp_payment_channel", "context": "books", "payment_id": payment_id, "error": e.to_string(),
                        "dedup_key": format!("lsp:books-db:lsp_payment_channel:{day}"),
                    }),
                );
                return;
            }
        };
        let books = match db.booked_balance(uid) {
            Ok(Some(books)) if books.closed_at.is_none() => books,
            Ok(_) => return,
            Err(e) => {
                books_read_failed(db, uid, &e);
                return;
            }
        };
        // A top-up an older daemon sent added its whole amount to backing, so its row still tells the amount an outcome without one leaves out.
        let amount_msat = match amount_msat.map_or_else(|| db.legacy_top_up_msat(payment_id), |amount_msat| Ok(Some(amount_msat))) {
            Ok(amount_msat) => amount_msat,
            Err(e) => {
                books_read_failed(db, uid, &e);
                return;
            }
        };
        let Some(amount_msat) = amount_msat else {
            let detail = serde_json::json!({ "channel_id": books.channel_id, "user_channel_id": uid.to_string(), "payment_id": payment_id });
            books_skipped("lsp_payment", "amount_unknown", &books.channel_id, detail);
            return;
        };
        let change = BookChange {
            user_channel_id: uid,
            delta_msat: amount_msat.min(i64::MAX as u64) as i64,
            reason: BookReason::LspPayment,
            evidence: payment_id.to_owned(),
            cursor: None,
            channel_value_sats: None,
            detail: serde_json::json!({ "amount_msat": amount_msat }),
        };
        match db.book(&change) {
            // The send names no channel, so a peer with other channels may have been paid on another.
            Ok(BookOutcome::ChannelAmbiguous) => {
                let detail = serde_json::json!({ "channel_id": books.channel_id, "user_channel_id": uid.to_string(), "payment_id": payment_id, "amount_msat": amount_msat });
                books_skipped("lsp_payment", "channel_ambiguous", &books.channel_id, detail);
            }
            Ok(_) => {}
            Err(e) => books_db_failed(false, "book", uid, &books.channel_id, &e),
        }
    }

    /// Books a payment from the user to the LSP on its own; a write that fails is logged and skipped. A channel without open books books nothing, nor does one whose peer has other channels with the LSP, by `peer_channels` from a fresh listing, kept first.
    #[allow(clippy::too_many_arguments)]
    fn book_paid_to_lsp(&self, uid: u128, channel_id: &str, reason: BookReason, evidence: &str, amount_msat: u64, peer_channels: u64, detail: serde_json::Value) {
        if let Err(e) = self.db.save_books_peer_channels(uid, peer_channels) {
            books_db_failed(false, "peer_channels", uid, channel_id, &e);
            return;
        }
        let change = paid_to_lsp_change(uid, reason, evidence, amount_msat, detail.clone());
        match self.db.book(&change) {
            Ok(BookOutcome::ChannelAmbiguous) => books_skipped(reason.as_str(), "channel_ambiguous", channel_id, detail),
            Ok(_) => {}
            Err(e) => books_db_failed(false, "book", uid, channel_id, &e),
        }
    }

    /// Books a locked splice on the user's side: the whole change in channel value when the user made it, nothing when the LSP did; a change no record gives the LSP is the user's only when their side in `c`, weighed with what `weighing` names, moved by about as much the same way, and Unweighed without `weighing`.
    fn book_splice(&self, uid: u128, funding_txo: Option<&str>, c: &Channel, weighing: Option<SpliceWeighing>) -> SpliceBooking {
        let books = match self.db.booked_balance(uid) {
            Ok(Some(books)) if books.closed_at.is_none() => books,
            Ok(_) => return SpliceBooking::Nothing,
            Err(e) => {
                books_db_failed(true, "booked_balance", uid, &c.channel_id, &e);
                return SpliceBooking::Nothing;
            }
        };
        let (before, after) = (books.channel_value_sats, c.channel_value_sats);
        if before == after {
            return SpliceBooking::Nothing;
        }
        let funding = splice_funding(funding_txo, c);
        let lsp_made = match self.db.lsp_made_splice(uid, &funding, before, after) {
            Ok(lsp_made) => lsp_made,
            Err(e) => {
                books_db_failed(true, "lsp_made_splice", uid, &c.channel_id, &e);
                return SpliceBooking::Nothing;
            }
        };
        // The listing decides whose a change with no record is, never how much is booked; a rise it cannot give the user stays off the books, and the check reads it as a lasting gap.
        let counted = if lsp_made {
            None
        } else {
            let Some(weighing) = weighing else { return SpliceBooking::Unweighed };
            // Forwards out of the user that LDK counted or the inbox holds have left the listing but not yet the books; forwards into the user have reached it. The books never take a forward LDK does not count, so it is not weighed.
            let unbooked_spent_msat = weighing.totals.spent_msat.saturating_sub(books.cursor.spent_msat).max(weighing.queued.spent_msat);
            let unbooked_received_msat = weighing.totals.received_msat.saturating_sub(books.cursor.received_msat).max(weighing.queued.received_msat);
            let live_msat = if after < before {
                crate::books::live_user_balance(c, weighing.on_the_way_msat.saturating_add(unbooked_spent_msat)).high_msat.saturating_sub(unbooked_received_msat)
            } else {
                // The lowest the user's side can be, so money on its way to them never passes for their splice-in.
                let held_msat = weighing.on_the_way_msat.saturating_sub(weighing.to_user_msat).saturating_add(unbooked_spent_msat);
                crate::books::live_user_balance(c, held_msat).low_msat.saturating_sub(unbooked_received_msat)
            };
            Some((live_msat, weighing.on_the_way_msat, unbooked_spent_msat, unbooked_received_msat))
        };
        // The books are weighed without the gap the operator kept, and with money the check last read above them, so the user's side is weighed at what the channel held.
        let weighed_msat = match books.check.direction {
            Some(GapDirection::Above) => books.booked_user_msat.saturating_add(books.check.gap_msat),
            _ => books.booked_user_msat.saturating_sub(books.check.accepted_gap_msat),
        };
        // While the check reads a lasting gap below, or one whose side is unknown, a change no record names is left with it.
        let paused_below = books.check.state == CheckState::Paused && books.check.direction != Some(GapDirection::Above);
        let change_msat = before.abs_diff(after).saturating_mul(1000);
        let user_made = !lsp_made
            && counted.is_none_or(|(live_msat, _, _, _)| {
                !paused_below
                    && if after < before { crate::books::user_side_fell_by(weighed_msat, live_msat, change_msat) } else { crate::books::user_side_rose_by(weighed_msat, live_msat, change_msat) }
            });
        let delta_msat = if user_made {
            ((i128::from(after) - i128::from(before)) * 1000).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
        } else {
            0
        };
        let evidence = if funding.is_empty() { format!("value:{after}") } else { funding };
        let mut detail = serde_json::json!({ "made_by": if user_made { "user" } else if lsp_made { "lsp" } else { "unattributed" }, "value_before": before, "value_after": after });
        if let Some((live_msat, on_the_way_msat, unbooked_spent_msat, unbooked_received_msat)) = counted {
            detail["listed_user_msat"] = serde_json::json!(live_msat);
            detail["on_the_way_msat"] = serde_json::json!(on_the_way_msat);
            detail["unbooked_spent_msat"] = serde_json::json!(unbooked_spent_msat);
            detail["unbooked_received_msat"] = serde_json::json!(unbooked_received_msat);
        }
        let change = BookChange {
            user_channel_id: uid,
            delta_msat,
            reason: BookReason::Splice,
            evidence,
            cursor: None,
            channel_value_sats: Some(after),
            detail,
        };
        match self.db.book(&change) {
            Ok(outcome) => SpliceBooking::Booked(outcome),
            Err(e) => {
                books_db_failed(false, "book", uid, &c.channel_id, &e);
                SpliceBooking::Nothing
            }
        }
    }

    /// The user channel a signed pay-back names, with how many channels its peer has with the LSP, once LDK lists that channel and confirms its peer signed the payload; None when it does not, or when LDK is not asked or did not answer, each but a refused signature recorded.
    async fn signed_pay_back_channel(
        ldk: &dyn LdkServerCalls,
        reads: &crate::books::BooksReads,
        envelope: &stable_channels::stable::StabilitySignedEnvelope,
        channel_id: &str,
        payment_id: &str,
    ) -> Option<(u128, u64)> {
        // After a books read ran out, LDK is not asked until a tick's read succeeds.
        if reads.stalled() {
            books_skipped("pay_back", "books_read_ran_out", channel_id, serde_json::json!({ "channel_id": channel_id, "payment_id": payment_id }));
            return None;
        }
        // The key changes once a day, so the ledger keeps one record a day for each channel, or for the node while the channel is not known yet.
        let failed = |op: &str, scope: &str, error: &LdkServerError| {
            stable_channels::audit::audit_event(
                "LDK_CALL_FAILED",
                serde_json::json!({
                    "op": op, "context": "book_pay_back", "channel_id": channel_id, "payment_id": payment_id, "error": error.to_string(),
                    "dedup_key": format!("lsp:books-pay-back-read:{op}:{scope}:{}", Self::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS),
                }),
            );
        };
        let deadline = reads.deadline();
        let channels = match reads.within(deadline, ldk.list_channels(ListChannelsRequest {})).await {
            Ok(response) => response.channels,
            Err(e) => {
                failed("list_channels", "node", &e);
                return None;
            }
        };
        let listed = channels.iter().find(|c| c.channel_id.eq_ignore_ascii_case(channel_id));
        let Some((channel, uid)) = listed.and_then(|c| parse_user_channel_id(&c.user_channel_id).map(|uid| (c, uid))) else {
            books_skipped("pay_back", "channel_not_listed", channel_id, serde_json::json!({ "channel_id": channel_id, "payment_id": payment_id }));
            return None;
        };
        let verify = ldk.verify_signature(VerifySignatureRequest {
            message: envelope.payload.as_bytes().to_vec().into(),
            signature: envelope.signature.clone(),
            public_key: channel.counterparty_node_id.clone(),
        });
        let peer_channels = peer_channel_count(&channels, &channel.counterparty_node_id);
        match reads.within(deadline, verify).await {
            Ok(response) => response.valid.then_some((uid, peer_channels)),
            Err(e) => {
                failed("verify_signature", &uid.to_string(), &e);
                None
            }
        }
    }

    /// Whether the stable channel `channel_id` names has open books; a read that fails is logged and counts as none.
    fn books_open_for(&self, channel_id: &str) -> bool {
        let Some(uid) = self.stable_channels.iter().find(|sc| sc.channel_id.to_string().eq_ignore_ascii_case(channel_id)).map(|sc| sc.user_channel_id) else {
            return false;
        };
        match self.db.booked_balance(uid) {
            Ok(books) => books.is_some_and(|books| books.closed_at.is_none()),
            Err(e) => {
                books_db_failed(true, "booked_balance", uid, channel_id, &e);
                false
            }
        }
    }

    /// Msat per channel id, in lower case, in pay-backs still to be applied; None when they cannot be read, or are more than the books add up.
    fn pay_backs_to_apply_msat(&self) -> Option<std::collections::HashMap<String, u64>> {
        match self.db.pending_inbound_stability_settlements(crate::books::PAY_BACKS_TO_APPLY_LIMIT + 1) {
            Ok(pending) if pending.len() > crate::books::PAY_BACKS_TO_APPLY_LIMIT => {
                books_skipped("pay_backs_to_apply", "over_limit", "node", serde_json::json!({ "limit": crate::books::PAY_BACKS_TO_APPLY_LIMIT }));
                None
            }
            Ok(pending) => {
                let mut settling: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
                for settlement in pending {
                    let total = settling.entry(settlement.channel_id.to_ascii_lowercase()).or_insert(0);
                    *total = total.saturating_add(settlement.amount_msat);
                }
                Some(settling)
            }
            Err(e) => {
                books_node_read_failed("pending_inbound_stability_settlements", &e);
                None
            }
        }
    }

    /// What a splice on `c` that no record names is weighed with at its lock: payments in flight either way and pay-backs still to be applied, LDK's forwarding totals and the forwards still waiting in the inbox; None when any of it cannot be read, the inbox isn't open yet, or the balance report leaves the channel out, which leaves the splice to the books pass.
    async fn splice_weighing_at_lock(&self, ldk: &dyn LdkServerCalls, c: &Channel) -> Option<SpliceWeighing> {
        // After a books read ran out, the books pass weighs the splice once a tick's read succeeds.
        if self.books_reads.stalled() {
            return None;
        }
        let Some(inbox) = self.event_inbox.as_ref() else {
            books_skipped("splice_weighing", "inbox_unavailable", &c.channel_id, serde_json::json!({ "channel_id": c.channel_id }));
            return None;
        };
        let queued = match crate::event_loop::off_worker(inbox, |inbox| inbox.waiting_forwards(crate::books::BOOKS_INBOX_ROWS_LIMIT)).await {
            Ok(None) => {
                books_skipped("splice_weighing", "events_backlog", &c.channel_id, serde_json::json!({ "channel_id": c.channel_id }));
                return None;
            }
            Ok(Some(queued)) => queued.get(&c.channel_id).copied().unwrap_or_default(),
            Err(e) => {
                inbox_unreadable("splice_weighing", &e);
                return None;
            }
        };
        let settling = self.pay_backs_to_apply_msat()?.get(&c.channel_id.to_ascii_lowercase()).copied().unwrap_or(0);
        let deadline = self.books_reads.deadline();
        let totals = match self.books_reads.within(deadline, ldk.get_channel_forwarding_stats(GetChannelForwardingStatsRequest { channel_id: c.channel_id.clone() })).await {
            Ok(response) => response.stats.as_ref().map(crate::books::cursor_from_stats).unwrap_or_default(),
            Err(e) => {
                tracing::warn!("[splice] get_channel_forwarding_stats failed, a splice no record names waits for it: {}", e);
                books_read_unanswered("get_channel_forwarding_stats", "splice-stats", &e);
                return None;
            }
        };
        let balances = match self.books_reads.within(deadline, ldk.get_balances(GetBalancesRequest {})).await {
            Ok(response) => response.lightning_balances,
            Err(e) => {
                books_skipped("splice_weighing", "balances_unread", &c.channel_id, serde_json::json!({ "channel_id": c.channel_id, "error": e.to_string() }));
                return None;
            }
        };
        // A channel the report leaves out may have payments in flight it does not show, and may be closing, so the books pass weighs it.
        let from_user = unresolved_user_payments_msat(&balances).get(&c.channel_id).copied()?;
        let to_user = unresolved_payments_to_user_msat(&balances).get(&c.channel_id).copied().unwrap_or(0);
        Some(SpliceWeighing { on_the_way_msat: from_user.saturating_add(to_user).saturating_add(settling), to_user_msat: to_user, totals, queued })
    }

    /// As `handle_payment_forwarded_at`, for a forward dated when it's handled.
    #[cfg(test)]
    pub async fn handle_payment_forwarded(
        &mut self,
        prev_user_channel_id: String,
        next_user_channel_id: Option<String>,
        prev_channel_id: String,
        next_channel_id: String,
        prev_node_id: String,
        next_node_id: String,
        outbound_amount_forwarded_msat: u64,
        fee_msat: Option<u64>,
        skimmed_fee_msat: Option<u64>,
        counted_by_ldk: bool,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        self.handle_payment_forwarded_at(
            prev_user_channel_id, next_user_channel_id, prev_channel_id, next_channel_id, prev_node_id, next_node_id,
            outbound_amount_forwarded_msat, fee_msat, skimmed_fee_msat, None, counted_by_ldk, ldk, btc_price,
        )
        .await
    }

    /// On a forward, reconcile a spend out of a stable channel as before the books, then, for a forward LDK counts in its totals, book the spend and the receiving side in one write; a books read or write that fails is logged and skipped. `received_ms`, when known, is when the daemon received it, and dates its ledger row.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_payment_forwarded_at(
        &mut self,
        prev_user_channel_id: String,
        next_user_channel_id: Option<String>,
        prev_channel_id: String,
        next_channel_id: String,
        prev_node_id: String,
        next_node_id: String,
        outbound_amount_forwarded_msat: u64,
        fee_msat: Option<u64>,
        skimmed_fee_msat: Option<u64>,
        received_ms: Option<i64>,
        counted_by_ldk: bool,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        // The spend is reconciled from the live balance first, as before the books, so booking never delays it.
        self.deduct_forwarded_spend(
            prev_user_channel_id.clone(),
            next_user_channel_id.clone(),
            prev_channel_id.clone(),
            next_channel_id.clone(),
            prev_node_id,
            next_node_id,
            outbound_amount_forwarded_msat,
            fee_msat.unwrap_or(0),
            skimmed_fee_msat,
            received_ms,
            ldk,
            btc_price,
        )
        .await;
        // LDK may report a forward it leaves out of its totals more than once and gives it no id, so neither side is booked: the books check logs the gap either one leaves.
        if !counted_by_ldk {
            return;
        }
        let total_msat = outbound_amount_forwarded_msat.saturating_add(fee_msat.unwrap_or(0));
        let deadline = self.books_reads.deadline();
        let (out, out_seen) = self.forward_booking(ldk, deadline, &prev_user_channel_id, &prev_channel_id, crate::books::ForwardSide::OutOfUser, total_msat).await;
        let (mut into, into_seen) = match next_user_channel_id.as_deref() {
            Some(next) => self.forward_booking(ldk, deadline, next, &next_channel_id, crate::books::ForwardSide::IntoUser, outbound_amount_forwarded_msat).await,
            None => (None, None),
        };
        // Both sides were read from the same books, so a forward back over the user's own channel gives its receiving side the spending side's cursor.
        if let (Some(spent), Some(received)) = (&out, &mut into) {
            if let (true, Some(after_spend), Some(cursor)) = (spent.user_channel_id == received.user_channel_id, spent.cursor, received.cursor.as_mut()) {
                cursor.spent_msat = after_spend.spent_msat;
                cursor.spent_count = after_spend.spent_count;
            }
        }
        let sides = [(&out, prev_channel_id.as_str()), (&into, next_channel_id.as_str())];
        let changes: Vec<&BookChange> = sides.iter().filter_map(|(side, _)| side.as_ref()).collect();
        let received_ms = received_ms.unwrap_or_else(|| Self::unix_time_secs().saturating_mul(1000));
        let seen_of = |seen: Option<(u128, Seen)>, side: OrderSide| seen.map(|(user_channel_id, seen)| ForwardSeen { user_channel_id, side, seen, received_ms });
        let seen: Vec<ForwardSeen> = [seen_of(out_seen, OrderSide::Spent), seen_of(into_seen, OrderSide::Received)].into_iter().flatten().collect();
        if changes.is_empty() && seen.is_empty() {
            return;
        }
        let order_error = match self.db.book_forward(&changes, &seen) {
            Ok(order_error) => order_error,
            Err(e) => {
                for (side, channel_id) in sides {
                    if let Some(change) = side {
                        books_db_failed(false, "book", change.user_channel_id, channel_id, &e);
                    }
                }
                // What the event showed is still written, and what the failed write meant to book is noted as skipped, so the catch-up that books it asks nothing.
                let mut redo = seen.clone();
                redo.extend([(&out, OrderSide::Spent), (&into, OrderSide::Received)].into_iter().filter_map(|(change, side)| {
                    change.as_ref().map(|c| ForwardSeen { user_channel_id: c.user_channel_id, side, seen: Seen::Skipped(c.delta_msat.unsigned_abs()), received_ms })
                }));
                if redo.is_empty() {
                    return;
                }
                match self.db.book_forward(&[], &redo) {
                    Ok(order_error) => order_error,
                    Err(e) => Some(e),
                }
            }
        };
        if let Some(e) = order_error {
            // The order part writes for every channel the event showed or booked; each is logged once a day.
            let uids: std::collections::BTreeSet<u128> = seen.iter().map(|s| s.user_channel_id).chain(changes.iter().map(|c| c.user_channel_id)).collect();
            for uid in uids {
                books_db_failed(false, "order_claim", uid, "", &e);
            }
        }
    }

    /// On a forward out of a stable channel, reconcile the spend: native BTC first, overflow reduces `expected_usd`. `received_ms`, when known, is when the daemon received it, and dates its ledger row.
    async fn deduct_forwarded_spend(
        &mut self,
        prev_user_channel_id: String,
        next_user_channel_id: Option<String>,
        prev_channel_id: String,
        next_channel_id: String,
        prev_node_id: String,
        next_node_id: String,
        outbound_amount_forwarded_msat: u64,
        fee_msat: u64,
        skimmed_fee_msat: Option<u64>,
        received_ms: Option<i64>,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        let total_msat = outbound_amount_forwarded_msat.saturating_add(fee_msat);
        let total_sats = total_msat / 1000;
        // A fractional sat still comes off the floored live balance, so the books charge it. The charge never exceeds what that balance shows.
        let spend_sats = total_msat.div_ceil(1000);
        let mut forward_detail = serde_json::json!({
            "prev_user_channel_id": prev_user_channel_id,
            "next_user_channel_id": next_user_channel_id,
            "prev_channel_id": prev_channel_id,
            "next_channel_id": next_channel_id,
            "prev_node_id": prev_node_id,
            "next_node_id": next_node_id,
            "forwarded_msat": outbound_amount_forwarded_msat,
            "fee_msat": fee_msat,
            "skimmed_fee_msat": skimmed_fee_msat,
            "total_sats": total_sats,
        });
        if let Some(at) = received_ms {
            // A saved forward handled after a restart keeps the time it arrived, so it pairs with LDK Server's record of it.
            forward_detail["occurred_at_ms"] = at.into();
        }
        let draft = stable_channels::ledger::LedgerEventDraft::from_audit_event(
            "PAYMENT_FORWARDED",
            forward_detail,
        );
        if let Err(error) = self
            .db
            .append_observed_forward(&draft)
        {
            stable_channels::audit::audit_event(
                "DB_WRITE_FAILED",
                serde_json::json!({
                    "op": "append_observed_forward",
                    "error": error.to_string(),
                }),
            );
        }

        // A payment to a user with an open spend check cannot cover a spend made before it.
        if let Some(check) = next_user_channel_id
            .as_deref()
            .and_then(parse_user_channel_id)
            .and_then(|uid| self.spend_debounce.get_mut(&uid))
        {
            check.received_msat = check.received_msat.saturating_add(outbound_amount_forwarded_msat);
        }

        let Some(target_uid) = parse_user_channel_id(&prev_user_channel_id) else {
            return;
        };
        if !self
            .stable_channels
            .iter()
            .any(|sc| sc.user_channel_id == target_uid)
        {
            return; // forward was not on a stable channel
        }
        if let Some(check) = self.spend_debounce.get_mut(&target_uid) {
            // Sats received during the check are native, so a spend uses them first, even one this handler cannot book.
            check.received_msat = check.received_msat.saturating_sub(total_msat);
        }

        // gRPC ForwardedPayment carries no balance, so reconstruct the pre-forward balance as live-post + total.
        let live = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(r) => r,
            Err(e) => {
                error!("[forwarded] list_channels gRPC failed: {}", e);
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({ "op": "list_channels", "context": "handle_payment_forwarded", "user_channel_id": prev_user_channel_id.clone(), "error": e.to_string() }),
                );
                return;
            }
        };
        let Some(chan) = live
            .channels
            .into_iter()
            .find(|c| parse_user_channel_id(&c.user_channel_id) == Some(target_uid))
        else {
            return; // channel vanished from the server
        };
        let (_, post_user_sats) = channel_peer_balances(&chan);
        let channel_id_hex = chan.channel_id.clone();

        let persisted = {
            let Some(sc) = self
                .stable_channels
                .iter_mut()
                .find(|sc| sc.user_channel_id == target_uid)
            else {
                return;
            };
            if (sc.expected_usd.0 <= 0.0 && sc.backing_sats == 0) || btc_price <= 0.0 {
                return;
            }

            // Refresh tracked balance to the live value so native_channel_btc stays consistent with native_sats.
            sc.stable_receiver_btc = Bitcoin::from_sats(post_user_sats);
            sc.stable_receiver_usd = USD::from_bitcoin(sc.stable_receiver_btc, btc_price);

            let backing_before = sc.backing_sats;
            let old_expected = sc.expected_usd.0;
            let user_sats_before = post_user_sats.saturating_add(spend_sats);
            let counterparty_hex = sc.counterparty.to_string();

            let deducted = if let Some(usd_deducted) = stable_channels::stable::reconcile_forwarded(
                sc,
                user_sats_before,
                spend_sats,
                btc_price,
            ) {
                // Report the split this forward was actually charged, not the last saved native allocation.
                let stable_sats_spent = backing_before.saturating_sub(sc.backing_sats).min(spend_sats);
                let native_sats_spent = spend_sats - stable_sats_spent;
                stable_channels::audit::audit_event(
                    "STABLE_SPEND_DEDUCTED",
                    serde_json::json!({
                        "channel_id": channel_id_hex,
                        "user_channel_id": format!("{}", sc.user_channel_id),
                        "total_sats_spent": spend_sats,
                        "native_sats_spent": native_sats_spent,
                        "stable_sats_spent": stable_sats_spent,
                        "usd_deducted": usd_deducted,
                        "old_expected_usd": old_expected,
                        "new_expected_usd": sc.expected_usd.0,
                        "btc_price": btc_price,
                    }),
                );
                info!(
                    "[forwarded] channel user_id={} spent {} sats ({} native, {} stable), expected_usd ${:.2} -> ${:.2}",
                    sc.user_channel_id, spend_sats, native_sats_spent, stable_sats_spent,
                    old_expected, sc.expected_usd.0
                );
                true
            } else {
                // Fully covered by native BTC: reflect the spend in the buffer.
                sc.native_sats = post_user_sats.saturating_sub(sc.backing_sats);
                stable_channels::stable::recompute_native(sc);
                false
            };

            (
                format!("{}", sc.user_channel_id),
                sc.expected_usd.0,
                sc.backing_sats,
                sc.native_sats,
                sc.note.clone(),
                counterparty_hex,
                deducted,
            )
        };

        let (ucid_str, expected_usd_f, backing_sats, native_sats, note, counterparty_hex, deducted) =
            persisted;
        // A top-up still in flight must stay undoable after this spend.
        if let Err(e) = self.db.save_channel_after_spend(
            &channel_id_hex,
            &ucid_str,
            expected_usd_f,
            backing_sats,
            native_sats,
            note.as_deref(),
        ) {
            error!("[forwarded] db.save_channel failed: {}", e);
            stable_channels::audit::audit_event(
                "DB_WRITE_FAILED",
                serde_json::json!({ "op": "save_channel", "channel_id": channel_id_hex, "context": "handle_payment_forwarded", "user_channel_id": ucid_str, "error": e.to_string() }),
            );
        }
        // A forward that explains the shortfall a tick saw ends its check.
        close_spend_check_if_covered(&mut self.spend_debounce, target_uid, &chan, backing_sats);
        if deducted {
            // Backing above the live balance still holds an unreconciled spend. Publish once the books match it.
            let sent = backing_sats <= post_user_sats
                && self
                    .send_sync_message(
                        ldk,
                        target_uid,
                        &channel_id_hex,
                        expected_usd_f,
                        backing_sats,
                        &counterparty_hex,
                    )
                    .await;
            if !sent {
                self.startup_sync_pending.insert(target_uid);
            }
        }
    }

    /// Post-confirmation splice reconcile: refresh the new balance, infer any stable-spend overflow
    /// via reconcile_outgoing, persist, and SYNC the wallet if stable value was deducted.
    async fn handle_channel_ready_splice(
        &mut self,
        uid: u128,
        funding_txo: Option<&str>,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) {
        if self.pending_book_updates.contains_key(&uid) {
            if self.persist_pending_book_update(uid) {
                self.retry_startup_sync(ldk).await;
            }
            return;
        }
        let Some(idx) = self
            .stable_channels
            .iter()
            .position(|sc| sc.user_channel_id == uid)
        else {
            self.pending_splices.remove(&uid);
            return;
        };
        self.pending_splices
            .insert(uid, funding_txo.map(str::to_owned));
        if btc_price <= 0.0 {
            return;
        }
        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(r) => r.channels,
            Err(e) => {
                error!("[splice] list_channels gRPC failed: {}", e);
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({ "op": "list_channels", "context": "handle_channel_ready_splice", "user_channel_id": format!("{}", uid), "error": e.to_string() }),
                );
                return;
            }
        };
        let Some(c) = channels
            .into_iter()
            .find(|c| parse_user_channel_id(&c.user_channel_id) == Some(uid))
        else {
            return;
        };
        let (our_sats, their_sats) = channel_peer_balances(&c);
        let channel_id_hex = c.channel_id.clone();
        let new_channel_id_bytes = parse_channel_id_hex(&c.channel_id);

        // Reconcile a copy so a failed save also preserves the old channel id and cooldown.
        let mut proposed = self.stable_channels[idx].clone();
        let before_receiver_sats = proposed.stable_receiver_btc.sats;
        let (splice_direction, splice_amount_sats) =
            splice_balance_change(before_receiver_sats, their_sats);
        proposed.channel_id =
            ldk_node::lightning::ln::types::ChannelId::from_bytes(new_channel_id_bytes);
        proposed.stable_provider_btc = Bitcoin::from_sats(our_sats);
        proposed.stable_receiver_btc = Bitcoin::from_sats(their_sats);
        proposed.stable_provider_usd = USD::from_bitcoin(proposed.stable_provider_btc, btc_price);
        proposed.stable_receiver_usd = USD::from_bitcoin(proposed.stable_receiver_btc, btc_price);
        proposed.latest_price = btc_price;
        stable_channels::stable::recompute_native(&mut proposed);
        let usd_deducted = stable_channels::stable::reconcile_outgoing(&mut proposed, btc_price);
        let ucid_str = uid.to_string();
        let mut audits = Vec::new();
        if let Some(d) = usd_deducted {
            audits.push((
                "SPLICE_OUT_STABLE_DEDUCTED",
                serde_json::json!({
                    "channel_id": channel_id_hex,
                    "user_channel_id": ucid_str,
                    "usd_deducted": d,
                    "new_expected_usd": proposed.expected_usd.0,
                }),
            ));
        }
        audits.push((
            "CHANNEL_READY_SPLICE",
            serde_json::json!({
                "channel_id": channel_id_hex,
                "user_channel_id": ucid_str,
                "funding_txo": funding_txo,
                "dedup_key": funding_txo.map(|outpoint| format!("lsp:channel-ready-splice:{ucid_str}:{outpoint}")),
                "direction": splice_direction,
                "amount_sats": splice_amount_sats,
                "before_live_receiver_sats": before_receiver_sats,
                "after_live_receiver_sats": their_sats,
                "before_btc_price": btc_price,
                "btc_price": btc_price,
                "deducted": usd_deducted.is_some(),
            }),
        ));
        self.pending_book_updates.insert(
            uid,
            PendingBookUpdate {
                channel_id: channel_id_hex,
                proposed,
                context: "handle_channel_ready_splice",
                audits,
                needs_sync: usd_deducted.is_some(),
            },
        );
        if self.persist_pending_book_update(uid) {
            self.retry_startup_sync(ldk).await;
        }
        // Once the reconcile above is done, open books take the splice from the same listing, weighed when no record names it; a figure that cannot be read leaves it to the books pass.
        match self.db.booked_balance(uid) {
            Ok(Some(books)) if books.closed_at.is_none() && books.channel_value_sats != c.channel_value_sats => {
                let lsp_made = self.db.lsp_made_splice(uid, &splice_funding(funding_txo, &c), books.channel_value_sats, c.channel_value_sats).unwrap_or(false);
                let weighing = if lsp_made { None } else { self.splice_weighing_at_lock(ldk, &c).await };
                self.book_splice(uid, funding_txo, &c, weighing);
            }
            Ok(_) => {}
            Err(e) => books_db_failed(true, "booked_balance", uid, &c.channel_id, &e),
        }
    }

    /// Parse a TRADE_V1 envelope, verify it against the channel counterparty, validate against
    /// balance, and apply the new USD target. Drops (with an audit line) on any failure.
    pub async fn handle_trade_payment(
        &mut self,
        raw: &str,
        inbound_payment_id: Option<&str>,
        amount_msat: Option<u64>,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
    ) -> Handled {
        let mut handled = Handled::Done;
        self.decide_trade(raw, inbound_payment_id, amount_msat, ldk, btc_price, &mut handled).await;
        handled
    }

    /// Sets `handled` to Retry, deciding nothing, when LDK Server didn't answer a read the decision needs.
    async fn decide_trade(
        &mut self,
        raw: &str,
        inbound_payment_id: Option<&str>,
        amount_msat: Option<u64>,
        ldk: &dyn LdkServerCalls,
        btc_price: f64,
        handled: &mut Handled,
    ) {
        let Some(envelope) = crate::messages::parse_envelope(raw) else {
            stable_channels::audit::audit_event("TRADE_PARSE_SIGNED_FAILED", serde_json::json!({}));
            return;
        };
        let Some(payload) = crate::messages::parse_trade_payload(&envelope.payload) else {
            stable_channels::audit::audit_event("TRADE_PARSE_PAYLOAD_FAILED", serde_json::json!({}));
            return;
        };
        if payload.kind != stable_channels::constants::TRADE_MESSAGE_TYPE {
            stable_channels::audit::audit_event(
                "TRADE_UNHANDLED_TYPE",
                serde_json::json!({ "type": payload.kind, "user_channel_id": payload.user_channel_id.clone() }),
            );
            return;
        }
        stable_channels::audit::audit_event(
            "TRADE_PARSED_PAYLOAD_OK",
            serde_json::json!({
                "expected_usd": payload.expected_usd,
                "quote_price": payload.quote_price,
                "user_channel_id": payload.user_channel_id.clone(),
                "channel_id": payload.channel_id.clone(),
            }),
        );

        let channels = match ldk.list_channels(ListChannelsRequest {}).await {
            Ok(r) => r.channels,
            Err(e) => {
                error!("[trade] list_channels gRPC failed: {}", e);
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({ "op": "list_channels", "context": "decide_trade", "user_channel_id": payload.user_channel_id.clone(), "channel_id": payload.channel_id.clone(), "error": e.to_string() }),
                );
                if crate::ldk_client::unanswered(&e) {
                    *handled = Handled::Retry;
                }
                return;
            }
        };
        // channel_id is authoritative when present; only requests that omit it may use the
        // legacy node-local user_channel_id fallback.
        let chan = channels.iter().find(|c| match payload.channel_id.as_deref() {
            Some(channel_id) => c.channel_id == channel_id,
            None => payload.user_channel_id.as_deref().is_some_and(|user_channel_id| {
                let wanted = parse_user_channel_id(user_channel_id);
                wanted.is_some() && wanted == parse_user_channel_id(&c.user_channel_id)
            }),
        }).cloned();
        let Some(chan) = chan else {
            stable_channels::audit::audit_event(
                "TRADE_CHANNEL_NOT_FOUND",
                serde_json::json!({
                    "channel_id": payload.channel_id,
                    "user_channel_id": payload.user_channel_id,
                }),
            );
            return;
        };

        let verify = ldk
            .verify_signature(VerifySignatureRequest {
                message: envelope.payload.as_bytes().to_vec().into(),
                signature: envelope.signature.clone(),
                public_key: chan.counterparty_node_id.clone(),
            })
            .await;
        let valid = match verify {
            Ok(response) => response.valid,
            Err(e) if crate::ldk_client::unanswered(&e) => {
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({ "op": "verify_signature", "context": "decide_trade", "user_channel_id": chan.user_channel_id.clone(), "channel_id": chan.channel_id.clone(), "error": e.to_string() }),
                );
                *handled = Handled::Retry;
                return;
            },
            Err(_) => false,
        };
        if !valid {
            stable_channels::audit::audit_event(
                "TRADE_SIGNATURE_INVALID",
                serde_json::json!({ "channel_id": chan.channel_id, "user_channel_id": chan.user_channel_id.clone() }),
            );
            return;
        }
        stable_channels::audit::audit_event(
            "TRADE_SIGNATURE_VALID",
            serde_json::json!({ "channel_id": chan.channel_id, "user_channel_id": chan.user_channel_id.clone() }),
        );

        // Verify-then-write: the settlement row is recorded only now that the envelope's
        // signature is verified against the channel counterparty. An unauthenticated peer's
        // forged TLV is dropped above without ever touching the settlements table.
        if let Some(pid) = inbound_payment_id {
            if let Err(e) = self.db.record_settlement(pid, "trade") {
                tracing::error!("[stable] record_settlement (inbound trade) failed: {}", e);
                stable_channels::audit::audit_event(
                    "DB_WRITE_FAILED",
                    serde_json::json!({ "op": "record_settlement", "kind": "trade", "payment_id": pid, "error": e.to_string() }),
                );
            }
        }
        // The fee arrived whatever the trade's decision, old format included; the signature proves its sender, not the channel it came on, so a peer with other channels books nothing.
        let fee_payment_id = inbound_payment_id.filter(|payment_id| stable_channels::trade::is_payment_id(payment_id));
        match (parse_user_channel_id(&chan.user_channel_id), fee_payment_id, amount_msat) {
            (Some(uid), Some(payment_id), Some(fee_msat)) => {
                let detail = serde_json::json!({ "amount_msat": fee_msat, "trade_id": payload.trade_id });
                let peer_channels = peer_channel_count(&channels, &chan.counterparty_node_id);
                self.book_paid_to_lsp(uid, &chan.channel_id, BookReason::TradeFee, payment_id, fee_msat, peer_channels, detail);
            }
            (Some(_), fee_payment_id, _) if self.books_open_for(&chan.channel_id) => {
                let reason = if fee_payment_id.is_none() { "payment_id_invalid" } else { "amount_unknown" };
                let detail = serde_json::json!({ "channel_id": chan.channel_id, "user_channel_id": chan.user_channel_id, "payment_id": inbound_payment_id, "trade_id": payload.trade_id });
                books_skipped("trade_fee", reason, &chan.channel_id, detail);
            }
            _ => {}
        }

        let Some(trade_id) = payload.trade_id.as_deref() else {
            let request_hash = stable_channels::trade::request_hash(envelope.payload.as_bytes());
            self.refuse_old_format_trade(ldk, &chan, inbound_payment_id, amount_msat, &request_hash).await;
            return;
        };
        if !stable_channels::trade::is_trade_id(trade_id)
            || !payload
                .channel_id
                .as_deref()
                .is_some_and(stable_channels::trade::is_channel_id)
        {
            stable_channels::audit::audit_event(
                "TRADE_CORRELATION_INVALID",
                serde_json::json!({ "channel_id": chan.channel_id }),
            );
            return;
        }
        let Some(inbound_payment_id) = inbound_payment_id
            .filter(|payment_id| stable_channels::trade::is_payment_id(payment_id))
        else {
            stable_channels::audit::audit_event(
                "TRADE_PAYMENT_UNATTRIBUTABLE",
                serde_json::json!({ "channel_id": chan.channel_id }),
            );
            return;
        };
        let Some(received_msat) = amount_msat else {
            stable_channels::audit::audit_event(
                "TRADE_PAYMENT_UNATTRIBUTABLE",
                serde_json::json!({ "channel_id": chan.channel_id }),
            );
            return;
        };
        let request_hash = stable_channels::trade::request_hash(envelope.payload.as_bytes());
        let now = Self::unix_time_secs();
        let correlation_payment_id = match Self::correlation_payment_id(ldk, inbound_payment_id).await {
            Ok(id) => id,
            Err(e) => {
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({ "op": "get_payment_details", "context": "decide_trade", "payment_id": inbound_payment_id, "channel_id": chan.channel_id.clone(), "error": e.to_string() }),
                );
                *handled = Handled::Retry;
                return;
            }
        };

        match self.db.trade_decision_by_payment(inbound_payment_id) {
            Ok(Some(decision)) => {
                if decision.trade_id == trade_id && decision.request_hash == request_hash {
                    let _ = self.db.requeue_exact_trade_response(
                        inbound_payment_id,
                        trade_id,
                        &request_hash,
                        now,
                    );
                }
                return;
            }
            Ok(None) => {}
            Err(_) => {
                *handled = self.reject_correlated_trade(
                    ldk,
                    inbound_payment_id,
                    &correlation_payment_id,
                    trade_id,
                    &request_hash,
                    &chan.channel_id,
                    &chan.user_channel_id,
                    &chan.counterparty_node_id,
                    TradeRejectionReason::InternalFailure,
                )
                .await;
                return;
            }
        }
        match self.db.trade_decision_by_trade_id(trade_id) {
            Ok(Some(_)) => {
                stable_channels::audit::audit_event(
                    "TRADE_ID_REUSED",
                    serde_json::json!({ "trade_id": trade_id }),
                );
                return;
            }
            Ok(None) => {}
            Err(_) => {
                *handled = self.reject_correlated_trade(
                    ldk,
                    inbound_payment_id,
                    &correlation_payment_id,
                    trade_id,
                    &request_hash,
                    &chan.channel_id,
                    &chan.user_channel_id,
                    &chan.counterparty_node_id,
                    TradeRejectionReason::InternalFailure,
                )
                .await;
                return;
            }
        }

        macro_rules! reject_correlated {
            ($reason:expr) => {{
                *handled = self.reject_correlated_trade(
                    ldk,
                    inbound_payment_id,
                    &correlation_payment_id,
                    trade_id,
                    &request_hash,
                    &chan.channel_id,
                    &chan.user_channel_id,
                    &chan.counterparty_node_id,
                    $reason,
                )
                .await;
                return;
            }};
        }

        if !payload.expected_usd.is_finite() || payload.expected_usd < 0.0 {
            reject_correlated!(TradeRejectionReason::InvalidAmount);
        }
        let timestamp_valid = payload.ts != 0
            && now >= 0
            && (now as u64).abs_diff(payload.ts)
                <= stable_channels::constants::TRADE_RESULT_TIMEOUT_SECS;
        if !timestamp_valid {
            reject_correlated!(TradeRejectionReason::StaleRequest);
        }
        let Some(target_uid) = parse_user_channel_id(&chan.user_channel_id) else {
            reject_correlated!(TradeRejectionReason::InternalFailure);
        };
        let Some(current) = self
            .stable_channels
            .iter()
            .find(|channel| channel.user_channel_id == target_uid)
            .cloned()
        else {
            reject_correlated!(TradeRejectionReason::InternalFailure);
        };
        let new_expected =
            stable_channels::stable::normalize_trade_expected_usd(payload.expected_usd);
        if stable_channels::trade::target_matches(current.expected_usd.0, new_expected) {
            reject_correlated!(TradeRejectionReason::InvalidAmount);
        }
        let Some(quote_price) = payload.quote_price else {
            reject_correlated!(TradeRejectionReason::InvalidQuote);
        };
        if !quote_price.is_finite()
            || quote_price <= 0.0
            || !btc_price.is_finite()
            || btc_price <= 0.0
        {
            reject_correlated!(TradeRejectionReason::InvalidQuote);
        }
        // Measured at the LSP's price, never the quote, less a millisat since f64 puts 100.1 - 100.0 under 0.1; a full exit is always allowed.
        if new_expected != 0.0
            && (new_expected - current.expected_usd.0).abs() / btc_price * 100_000_000.0
                < MIN_TRADE_CHANGE_SATS - 0.001
        {
            reject_correlated!(TradeRejectionReason::InvalidAmount);
        }
        let Some(expected_fee_msat) = expected_trade_fee_msat(
            current.expected_usd.0,
            new_expected,
            quote_price,
        ) else {
            reject_correlated!(TradeRejectionReason::InvalidFee);
        };
        if received_msat.abs_diff(expected_fee_msat) > TRADE_FEE_TOLERANCE_MSAT {
            reject_correlated!(TradeRejectionReason::InvalidFee);
        }
        if new_expected != 0.0 && received_msat < MIN_TRADE_FEE_MSAT {
            // Under a sat of fee at the wallet's own quote, the trade is too small rather than underpaid.
            reject_correlated!(if expected_fee_msat < MIN_TRADE_FEE_MSAT {
                TradeRejectionReason::InvalidAmount
            } else {
                TradeRejectionReason::InvalidFee
            });
        }
        let quote_deviation_percent =
            ((quote_price - btc_price) / btc_price * 100.0).abs();
        if quote_deviation_percent > MAX_TRADE_QUOTE_DEVIATION_PERCENT {
            reject_correlated!(TradeRejectionReason::QuoteDeviation);
        }
        let (our_sats, their_sats) = channel_peer_balances(&chan);
        let receiver_usd = USD::from_bitcoin(Bitcoin::from_sats(their_sats), btc_price).0;
        if new_expected > receiver_usd {
            reject_correlated!(TradeRejectionReason::InsufficientCapacity);
        }

        if new_expected < 0.01 && self.stability_payment_pending(target_uid) {
            // A full exit would close the books before the top-up on the way reaches them, leaving its sats with no target.
            reject_correlated!(TradeRejectionReason::SettlementRequired);
        }

        let mut updated = current.clone();
        updated.stable_provider_btc = Bitcoin::from_sats(our_sats);
        updated.stable_receiver_btc = Bitcoin::from_sats(their_sats);
        updated.stable_provider_usd =
            USD::from_bitcoin(updated.stable_provider_btc, btc_price);
        updated.stable_receiver_usd =
            USD::from_bitcoin(updated.stable_receiver_btc, btc_price);
        updated.latest_price = btc_price;
        if !stable_channels::stable::apply_trade(&mut updated, new_expected, btc_price) {
            let reason = if new_expected < current.expected_usd.0
                && (new_expected == 0.0
                    || trade_reduction_exhausts_backing(
                        current.backing_sats,
                        current.expected_usd.0,
                        new_expected,
                        btc_price,
                    ))
            {
                TradeRejectionReason::SettlementRequired
            } else {
                TradeRejectionReason::UnsafeAllocation
            };
            reject_correlated!(reason);
        }
        // Trade-entry only: never apply the cap in settlement/reconciliation.
        if max_stabilization_rejected(self.enforce_max_stabilization, &chan,
            current.expected_usd.0, new_expected, updated.backing_sats, "correlated")
        {
            reject_correlated!(TradeRejectionReason::InsufficientCapacity);
        }
        let sync_version = match self
            .db
            .candidate_sync_version(&format!("{}", target_uid))
        {
            Ok(version) => version,
            Err(_) => reject_correlated!(TradeRejectionReason::InternalFailure),
        };
        let response_user_channel_id = payload
            .user_channel_id
            .as_deref()
            .unwrap_or(&chan.user_channel_id);
        let acceptance_payload = crate::messages::build_trade_sync_payload(
            &chan.channel_id,
            response_user_channel_id,
            updated.expected_usd.0,
            updated.backing_sats,
            sync_version,
            trade_id,
            &correlation_payment_id,
            &request_hash,
        );
        let signature = match ldk
            .sign_message(SignMessageRequest {
                message: acceptance_payload.as_bytes().to_vec().into(),
            })
            .await
        {
            Ok(response) => response.signature,
            Err(e) if crate::ldk_client::unanswered(&e) => {
                stable_channels::audit::audit_event(
                    "LDK_CALL_FAILED",
                    serde_json::json!({ "op": "sign_message", "context": "decide_trade", "payment_id": inbound_payment_id, "channel_id": chan.channel_id.clone(), "error": e.to_string() }),
                );
                *handled = Handled::Retry;
                return;
            },
            Err(_) => reject_correlated!(TradeRejectionReason::InternalFailure),
        };
        let response_envelope =
            crate::messages::build_envelope(acceptance_payload, signature);
        let native_sats = their_sats.saturating_sub(updated.backing_sats);
        match self.db.persist_trade_acceptance(
            inbound_payment_id,
            trade_id,
            &request_hash,
            &chan.channel_id,
            &format!("{}", target_uid),
            &chan.counterparty_node_id,
            updated.expected_usd.0,
            updated.backing_sats,
            native_sats,
            sync_version,
            now,
            &response_envelope,
        ) {
            Ok(true) => {
                updated.native_sats = native_sats;
                updated.native_channel_btc = Bitcoin::from_sats(native_sats);
                if let Some(in_memory) = self
                    .stable_channels
                    .iter_mut()
                    .find(|channel| channel.user_channel_id == target_uid)
                {
                    *in_memory = updated.clone();
                }
                // A trade can move received sats into backing, so an open spend check starts over.
                self.spend_debounce.remove(&target_uid);
                stable_channels::audit::audit_event(
                    "TRADE_ACCEPTED",
                    serde_json::json!({
                        "protocol_path": "hardened",
                        "user_channel_id": chan.user_channel_id,
                        "channel_id": chan.channel_id,
                        "trade_id": trade_id,
                        "trade_payment_id": inbound_payment_id,
                        "correlation_payment_id": correlation_payment_id,
                        "request_hash": request_hash,
                        "expected_usd": updated.expected_usd.0,
                        "backing_sats": updated.backing_sats,
                        "sync_version": sync_version,
                    }),
                );
            }
            Ok(false) | Err(_) => {
                reject_correlated!(TradeRejectionReason::InternalFailure);
            }
        }
    }

    /// Refuses a signed trade without a trade id, saves it as rejected so its fee can be refunded, and queues a SYNC of the LSP's books, so a wallet that applied it goes back.
    async fn refuse_old_format_trade(
        &mut self,
        ldk: &dyn LdkServerCalls,
        chan: &Channel,
        inbound_payment_id: Option<&str>,
        amount_msat: Option<u64>,
        request_hash: &str,
    ) {
        if let Some(payment_id) = inbound_payment_id.filter(|id| stable_channels::trade::is_payment_id(id)) {
            let saved = self.db.record_old_format_trade_refusal(
                payment_id,
                request_hash,
                &chan.channel_id,
                &chan.user_channel_id,
                &chan.counterparty_node_id,
                Self::unix_time_secs(),
            );
            if let Err(e) = saved {
                stable_channels::audit::audit_event(
                    "DB_WRITE_FAILED",
                    serde_json::json!({ "op": "record_old_format_trade_refusal", "payment_id": payment_id, "channel_id": chan.channel_id.clone(), "user_channel_id": chan.user_channel_id.clone(), "error": e.to_string() }),
                );
            }
        }
        stable_channels::audit::audit_event(
            "TRADE_LEGACY_REFUSED",
            serde_json::json!({
                "channel_id": chan.channel_id,
                "user_channel_id": chan.user_channel_id.clone(),
                "counterparty_node_id": chan.counterparty_node_id,
                "payment_id": inbound_payment_id,
                "amount_msat": amount_msat,
                "reason_code": "legacy_format",
            }),
        );
        let Some(uid) = parse_user_channel_id(&chan.user_channel_id) else {
            return;
        };
        let Some(live_sats) = self
            .stable_channels
            .iter()
            .find(|sc| sc.user_channel_id == uid)
            .map(|sc| sc.stable_receiver_btc.sats)
        else {
            return;
        };
        // Queued like any SYNC: a held or unusable channel waits for the retry queue, and only saved books are sent.
        self.startup_sync_pending.insert(uid);
        if !self.sync_held(uid) && carries_sync(chan) {
            self.send_saved_sync(ldk, uid, &chan.channel_id, live_sats, &chan.counterparty_node_id).await;
        }
    }
}

/// A channel the LSP can send the 1 msat SYNC keysend over.
fn carries_sync(c: &Channel) -> bool {
    c.is_usable && c.next_outbound_htlc_minimum_msat <= 1 && c.next_outbound_htlc_limit_msat >= 1
}

/// A ready channel seen for the first time: a $0 target with all its sats native.
fn new_untracked_channel(c: &Channel, user_channel_id: u128, btc_price: f64, sc_dir: &std::path::Path) -> StableChannel {
    let (our_sats, their_sats) = channel_peer_balances(c);
    StableChannel {
        channel_id: ldk_node::lightning::ln::types::ChannelId::from_bytes(parse_channel_id_hex(&c.channel_id)),
        user_channel_id,
        counterparty: parse_pubkey_hex(&c.counterparty_node_id),
        is_stable_receiver: false,
        expected_usd: USD::from_f64(0.0),
        expected_btc: Bitcoin::from_sats(0),
        stable_receiver_btc: Bitcoin::from_sats(their_sats),
        stable_receiver_usd: USD::from_bitcoin(Bitcoin::from_sats(their_sats), btc_price),
        stable_provider_btc: Bitcoin::from_sats(our_sats),
        stable_provider_usd: USD::from_bitcoin(Bitcoin::from_sats(our_sats), btc_price),
        latest_price: btc_price,
        risk_level: 0,
        payment_made: false,
        timestamp: 0,
        formatted_datetime: String::new(),
        sc_dir: sc_dir.to_string_lossy().to_string(),
        prices: String::new(),
        onchain_btc: Bitcoin::from_sats(0),
        onchain_usd: USD(0.0),
        note: None,
        native_channel_btc: Bitcoin::from_sats(0),
        backing_sats: 0,
        native_sats: their_sats,
        last_stability_payment: 0,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_stable_channel(
    channel: &Channel,
    user_channel_id: u128,
    expected_usd: USD,
    expected_btc: Bitcoin,
    stable_provider_btc: Bitcoin,
    stable_receiver_btc: Bitcoin,
    stable_provider_usd: USD,
    stable_receiver_usd: USD,
    backing_sats: u64,
    native_sats: u64,
    note: Option<String>,
    btc_price: f64,
    sc_dir: PathBuf,
) -> StableChannel {
    let channel_id_bytes = parse_channel_id_hex(&channel.channel_id);
    let counterparty = parse_pubkey_hex(&channel.counterparty_node_id);

    StableChannel {
        channel_id: ldk_node::lightning::ln::types::ChannelId::from_bytes(channel_id_bytes),
        user_channel_id,
        counterparty,
        is_stable_receiver: false,
        expected_usd,
        expected_btc,
        stable_receiver_btc,
        stable_receiver_usd,
        stable_provider_btc,
        stable_provider_usd,
        latest_price: btc_price,
        risk_level: 0,
        payment_made: false,
        timestamp: 0,
        formatted_datetime: String::new(),
        sc_dir: sc_dir.to_string_lossy().to_string(),
        prices: String::new(),
        onchain_btc: Bitcoin::from_sats(0),
        onchain_usd: USD(0.0),
        note,
        native_channel_btc: Bitcoin::from_sats(0),
        backing_sats,
        native_sats,
        last_stability_payment: 0,
    }
}

/// Parse an LDK Server user_channel_id (decimal u128::to_string) to u128, with a hex fallback for legacy values.
pub(crate) fn parse_user_channel_id(s: &str) -> Option<u128> {
    s.parse::<u128>()
        .ok()
        .or_else(|| u128::from_str_radix(s.trim_start_matches("0x"), 16).ok())
}

/// Whether a throttled stability event should log this tick: on outcome change, or (if tracking value) a significant value move.
pub(crate) fn stability_should_log(
    last_outcome: &str, outcome: &str,
    last_value: f64, value: f64, target: f64,
    usd_threshold: f64, pct_threshold: f64,
    track_value: bool,
) -> bool {
    if last_outcome != outcome { return true; }
    if !track_value { return false; }
    let d = (value - last_value).abs();
    d > usd_threshold && (d / target * 100.0) > pct_threshold
}

fn parse_channel_id_hex(s: &str) -> [u8; 32] {
    let mut buf = [0u8; 32];
    if let Ok(bytes) = hex::decode(s) {
        let n = bytes.len().min(32);
        buf[..n].copy_from_slice(&bytes[..n]);
    }
    buf
}

fn parse_pubkey_hex(s: &str) -> ldk_node::bitcoin::secp256k1::PublicKey {
    use std::str::FromStr;
    ldk_node::bitcoin::secp256k1::PublicKey::from_str(s).unwrap_or_else(|_| {
        let mut buf = [2u8; 33];
        buf[1] = 0;
        ldk_node::bitcoin::secp256k1::PublicKey::from_slice(&buf)
            .expect("static dummy pubkey is valid")
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ldk_server_client::error::LdkServerErrorCode;
    use ldk_server_client::ldk_server_grpc::api::{
        GetBalancesRequest, GetBalancesResponse, GetPaymentDetailsRequest,
        GetPaymentDetailsResponse, ListForwardedPaymentsRequest, ListForwardedPaymentsResponse,
        ListPaymentsRequest, ListPaymentsResponse, ListPeersRequest, ListPeersResponse,
    };
    use ldk_server_client::ldk_server_grpc::types::{
        Channel as GrpcChannel, ForwardedPayment as GrpcForwardedPayment, HtlcLocator,
        LightningBalance as GrpcLightningBalance, Payment as GrpcPayment, PaymentStatus,
        PendingSweepBalance as GrpcPendingSweepBalance, Peer as GrpcPeer,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex as StdMutex;
    use tempfile::tempdir;

    pub(crate) static AUDIT_TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    pub struct FakeLdkServer {
        pub channels: StdMutex<Vec<GrpcChannel>>,
        /// What every listing after the next one returns: a change that lands between one listing and the next.
        pub channels_after_listing: StdMutex<Option<Vec<GrpcChannel>>>,
        pub sends: StdMutex<Vec<SpontaneousSendRequest>>,
        pub send_should_fail: bool,
        pub verify_should_pass: bool,
        /// What signature checks fail with, if anything.
        pub verify_failure: StdMutex<Option<LdkServerErrorCode>>,
        /// How many more signings fail.
        pub sign_failures: AtomicUsize,
        /// What a failing channel list, payment lookup or signing returns.
        pub failure_code: StdMutex<LdkServerErrorCode>,
        pub signature: String,
        pub sign_calls: StdMutex<Vec<Vec<u8>>>,
        pub verify_calls: StdMutex<Vec<VerifySignatureRequest>>,
        pub forwarded: StdMutex<Vec<GrpcForwardedPayment>>,
        pub forward_next_page_token: StdMutex<Option<String>>,
        pub forward_calls: AtomicUsize,
        pub sweeps: StdMutex<Vec<GrpcPendingSweepBalance>>,
        pub peers: StdMutex<Vec<GrpcPeer>>,
        pub payments: StdMutex<Vec<GrpcPayment>>,
        pub tracking_mode: StdMutex<i32>,
        pub tracking_mode_fails: bool,
        /// How many more payment lookups fail before they work again.
        pub payment_lookup_failures: AtomicUsize,
        /// Runs once inside the next payment lookup that fails: something that happens before its caller hears of the failure.
        pub failed_lookup_hook: StdMutex<Option<Box<dyn FnOnce() + Send>>>,
        /// Whether listing channels fails, as it does when the node is down.
        pub list_channels_fails: std::sync::atomic::AtomicBool,
        pub payments_page_size: StdMutex<Option<usize>>,
        /// What the node's channel monitors report, with the payments still pending on each channel.
        pub lightning_balances: StdMutex<Vec<GrpcLightningBalance>>,
        /// Whether reading balances fails.
        pub balances_fail: std::sync::atomic::AtomicBool,
        /// What the node's per-channel forwarding totals report.
        pub forwarding_stats: StdMutex<Vec<ldk_server_client::ldk_server_grpc::types::ChannelForwardingStats>>,
        /// How many totals one page holds; all of them when unset.
        pub stats_page_size: StdMutex<Option<usize>>,
        /// Whether reading forwarding totals fails.
        pub stats_fail: std::sync::atomic::AtomicBool,
        /// The next page token every totals page answers with, given the token it was asked with, in place of the real one.
        #[allow(clippy::type_complexity)]
        pub stats_next_token: StdMutex<Option<fn(usize) -> String>>,
        /// How many totals pages were asked for.
        pub stats_calls: AtomicUsize,
        /// Channel listings, balance reads, sends and totals reads, in the order they were asked for.
        pub calls: StdMutex<Vec<&'static str>>,
        /// How long every totals read takes, when set.
        pub stats_delay: StdMutex<Option<std::time::Duration>>,
        /// Whether the report leaves out a channel no entry was set for, which a real node never does to an open channel.
        pub balances_incomplete: std::sync::atomic::AtomicBool,
        /// Every send asked of the node, including ones that fail.
        pub send_calls: AtomicUsize,
        /// Whether a send with a preimage acts as LDK Node's does: its id is the preimage's SHA-256 and the node records it.
        pub like_ldk_node: bool,
        /// How many more sends are lost before they reach the node: the call fails and the node has no record.
        pub sends_lost: AtomicUsize,
        /// How many more sends the node refuses, as LDK Node does when it finds no route: the call fails and the payment is recorded as failed.
        pub sends_refused: AtomicUsize,
        /// How many more sends go out but their answer is lost: the call fails with no answer from the node.
        pub sends_unanswered: AtomicUsize,
        /// How many more sends go out but the node fails to store their record, as LDK Node does when its store write fails after the dispatch.
        pub sends_unrecorded: AtomicUsize,
        /// Every splice-in the node accepted.
        pub splice_ins: StdMutex<Vec<SpliceInRequest>>,
        /// The error the node answers every splice-in with, when set.
        pub splice_in_error: StdMutex<Option<(LdkServerErrorCode, String)>>,
        /// Confirmed on-chain sats the node reports as spendable.
        pub spendable_onchain_sats: std::sync::atomic::AtomicU64,
        /// Runs once inside the next balance read: something that happens while a caller is away from its tables.
        pub balances_hook: StdMutex<Option<Box<dyn FnOnce() + Send>>>,
        /// When the node last synced its on-chain wallet; by default later than any test's clock.
        pub onchain_synced_at: StdMutex<Option<u64>>,
        /// Whether reading the node's info fails.
        pub node_info_fails: std::sync::atomic::AtomicBool,
    }

    /// Use up one of a counter's remaining failures; false once none are left.
    fn take_one(counter: &AtomicUsize) -> bool {
        counter.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| left.checked_sub(1)).is_ok()
    }

    impl FakeLdkServer {
        pub fn new(channels: Vec<GrpcChannel>) -> Self {
            Self {
                channels: StdMutex::new(channels),
                channels_after_listing: StdMutex::new(None),
                sends: StdMutex::new(Vec::new()),
                send_should_fail: false,
                verify_should_pass: true,
                verify_failure: StdMutex::new(None),
                sign_failures: AtomicUsize::new(0),
                failure_code: StdMutex::new(LdkServerErrorCode::InternalServerError),
                signature: "fake-sig".to_string(),
                sign_calls: StdMutex::new(Vec::new()),
                verify_calls: StdMutex::new(Vec::new()),
                forwarded: StdMutex::new(Vec::new()),
                forward_next_page_token: StdMutex::new(None),
                forward_calls: AtomicUsize::new(0),
                sweeps: StdMutex::new(Vec::new()),
                peers: StdMutex::new(Vec::new()),
                payments: StdMutex::new(Vec::new()),
                tracking_mode: StdMutex::new(0),
                tracking_mode_fails: false,
                payment_lookup_failures: AtomicUsize::new(0),
                failed_lookup_hook: StdMutex::new(None),
                list_channels_fails: std::sync::atomic::AtomicBool::new(false),
                payments_page_size: StdMutex::new(None),
                lightning_balances: StdMutex::new(Vec::new()),
                balances_fail: std::sync::atomic::AtomicBool::new(false),
                forwarding_stats: StdMutex::new(Vec::new()),
                stats_page_size: StdMutex::new(None),
                stats_fail: std::sync::atomic::AtomicBool::new(false),
                stats_next_token: StdMutex::new(None),
                stats_calls: AtomicUsize::new(0),
                calls: StdMutex::new(Vec::new()),
                stats_delay: StdMutex::new(None),
                balances_incomplete: std::sync::atomic::AtomicBool::new(false),
                send_calls: AtomicUsize::new(0),
                like_ldk_node: false,
                sends_lost: AtomicUsize::new(0),
                sends_refused: AtomicUsize::new(0),
                sends_unanswered: AtomicUsize::new(0),
                sends_unrecorded: AtomicUsize::new(0),
                splice_ins: StdMutex::new(Vec::new()),
                splice_in_error: StdMutex::new(None),
                spendable_onchain_sats: std::sync::atomic::AtomicU64::new(0),
                balances_hook: StdMutex::new(None),
                onchain_synced_at: StdMutex::new(Some(i64::MAX as u64)),
                node_info_fails: std::sync::atomic::AtomicBool::new(false),
            }
        }
        pub fn like_ldk_node(mut self) -> Self {
            self.like_ldk_node = true;
            self
        }
        pub fn with_send_failure(mut self) -> Self {
            self.send_should_fail = true;
            self
        }
        pub fn with_verify_failure(mut self) -> Self {
            self.verify_should_pass = false;
            self
        }
        pub fn with_forwarded(self, f: Vec<GrpcForwardedPayment>) -> Self { *self.forwarded.lock().unwrap() = f; self }
        pub fn with_forward_cursor(self, token: String) -> Self {
            *self.forward_next_page_token.lock().unwrap() = Some(token);
            self
        }
        pub fn with_sweeps(self, s: Vec<GrpcPendingSweepBalance>) -> Self { *self.sweeps.lock().unwrap() = s; self }
        pub fn with_peers(self, p: Vec<GrpcPeer>) -> Self { *self.peers.lock().unwrap() = p; self }
        pub fn with_payments(self, p: Vec<GrpcPayment>) -> Self { *self.payments.lock().unwrap() = p; self }
        pub fn with_tracking_mode(self, mode: ldk_server_client::ldk_server_grpc::types::ForwardedPaymentTrackingMode) -> Self {
            *self.tracking_mode.lock().unwrap() = mode as i32;
            self
        }
        pub fn with_payments_page_size(self, size: usize) -> Self { *self.payments_page_size.lock().unwrap() = Some(size); self }
        pub fn with_forwarding_stats(self, s: Vec<ldk_server_client::ldk_server_grpc::types::ChannelForwardingStats>) -> Self { *self.forwarding_stats.lock().unwrap() = s; self }
        pub fn with_stats_page_size(self, size: usize) -> Self { *self.stats_page_size.lock().unwrap() = Some(size); self }
    }

    #[async_trait]
    impl LdkServerCalls for FakeLdkServer {
        async fn list_channels(
            &self,
            _req: ListChannelsRequest,
        ) -> Result<ListChannelsResponse, LdkServerError> {
            self.calls.lock().unwrap().push("list_channels");
            if self.list_channels_fails.load(Ordering::SeqCst) {
                return Err(LdkServerError::new(self.failure_code.lock().unwrap().clone(), "node unavailable"));
            }
            let listed = self.channels.lock().unwrap().clone();
            if let Some(next) = self.channels_after_listing.lock().unwrap().take() {
                *self.channels.lock().unwrap() = next;
            }
            Ok(ListChannelsResponse { channels: listed })
        }
        async fn get_channel_forwarding_stats(
            &self,
            req: GetChannelForwardingStatsRequest,
        ) -> Result<GetChannelForwardingStatsResponse, LdkServerError> {
            self.calls.lock().unwrap().push("get_channel_forwarding_stats");
            let delay = *self.stats_delay.lock().unwrap();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            if self.stats_fail.load(Ordering::SeqCst) {
                return Err(LdkServerError::new(self.failure_code.lock().unwrap().clone(), "node unavailable"));
            }
            let stats = self.forwarding_stats.lock().unwrap().iter().find(|s| s.channel_id == req.channel_id).cloned();
            Ok(GetChannelForwardingStatsResponse { stats })
        }
        async fn list_channel_forwarding_stats(
            &self,
            req: ListChannelForwardingStatsRequest,
        ) -> Result<ListChannelForwardingStatsResponse, LdkServerError> {
            self.calls.lock().unwrap().push("list_channel_forwarding_stats");
            let delay = *self.stats_delay.lock().unwrap();
            if let Some(delay) = delay {
                tokio::time::sleep(delay).await;
            }
            if self.stats_fail.load(Ordering::SeqCst) {
                return Err(LdkServerError::new(self.failure_code.lock().unwrap().clone(), "node unavailable"));
            }
            self.stats_calls.fetch_add(1, Ordering::SeqCst);
            let all = self.forwarding_stats.lock().unwrap().clone();
            let requested: usize = req.page_token.as_deref().map(|t| t.parse().unwrap()).unwrap_or(0);
            let start = requested.min(all.len());
            let size = self.stats_page_size.lock().unwrap().unwrap_or(all.len().max(1));
            let end = (start + size).min(all.len());
            let next_page_token = match *self.stats_next_token.lock().unwrap() {
                Some(token) => Some(token(requested)),
                None => (end < all.len()).then(|| end.to_string()),
            };
            Ok(ListChannelForwardingStatsResponse { stats: all[start..end].to_vec(), next_page_token })
        }
        async fn splice_in(&self, req: SpliceInRequest) -> Result<SpliceInResponse, LdkServerError> {
            if let Some((code, message)) = self.splice_in_error.lock().unwrap().clone() {
                return Err(LdkServerError::new(code, message));
            }
            self.splice_ins.lock().unwrap().push(req);
            Ok(SpliceInResponse {})
        }
        async fn get_node_info(&self, _req: GetNodeInfoRequest) -> Result<GetNodeInfoResponse, LdkServerError> {
            if self.node_info_fails.load(Ordering::SeqCst) {
                return Err(LdkServerError::new(LdkServerErrorCode::InternalServerError, "node unavailable"));
            }
            Ok(GetNodeInfoResponse {
                latest_onchain_wallet_sync_timestamp: *self.onchain_synced_at.lock().unwrap(),
                ..Default::default()
            })
        }
        async fn spontaneous_send(
            &self,
            req: SpontaneousSendRequest,
        ) -> Result<SpontaneousSendResponse, LdkServerError> {
            self.calls.lock().unwrap().push("spontaneous_send");
            self.send_calls.fetch_add(1, Ordering::SeqCst);
            if self.send_should_fail {
                return Err(LdkServerError::new(
                    LdkServerErrorCode::LightningError,
                    "fake send failure".to_string(),
                ));
            }
            if take_one(&self.sends_lost) {
                return Err(LdkServerError::new(LdkServerErrorCode::InternalError, "gRPC request failed: connection reset"));
            }
            if let Some(preimage) = req.preimage.clone().filter(|_| self.like_ldk_node) {
                use bitcoin_hashes::{sha256, Hash};
                let payment_id = sha256::Hash::hash(&hex::decode(preimage).unwrap()).to_string();
                let refused = take_one(&self.sends_refused);
                let unrecorded = !refused && take_one(&self.sends_unrecorded);
                if !unrecorded {
                    let mut payments = self.payments.lock().unwrap();
                    payments.retain(|payment| payment.payment_id != payment_id);
                    payments.push(GrpcPayment {
                        payment_id: payment_id.clone(),
                        amount_msat: Some(req.amount_msat),
                        direction: 1,
                        status: if refused { PaymentStatus::Failed } else { PaymentStatus::Pending } as i32,
                        ..Default::default()
                    });
                }
                if refused {
                    return Err(LdkServerError::new(LdkServerErrorCode::LightningError, "Failed to send the given payment."));
                }
                self.sends.lock().unwrap().push(req);
                if take_one(&self.sends_unanswered) {
                    return Err(LdkServerError::new(LdkServerErrorCode::InternalError, "gRPC request failed: connection reset"));
                }
                if unrecorded {
                    return Err(LdkServerError::new(LdkServerErrorCode::InternalServerError, "Failed to persist data."));
                }
                return Ok(SpontaneousSendResponse { payment_id });
            }
            let mut sends = self.sends.lock().unwrap();
            sends.push(req);
            Ok(SpontaneousSendResponse {
                payment_id: if sends.len() == 1 {
                    "fake-payment-id".to_string()
                } else {
                    format!("fake-payment-id-{}", sends.len())
                },
            })
        }
        async fn sign_message(
            &self,
            req: SignMessageRequest,
        ) -> Result<SignMessageResponse, LdkServerError> {
            self.sign_calls.lock().unwrap().push(req.message.to_vec());
            if take_one(&self.sign_failures) {
                return Err(LdkServerError::new(self.failure_code.lock().unwrap().clone(), "signing failed"));
            }
            Ok(SignMessageResponse {
                signature: self.signature.clone(),
            })
        }
        async fn verify_signature(
            &self,
            req: VerifySignatureRequest,
        ) -> Result<VerifySignatureResponse, LdkServerError> {
            self.verify_calls.lock().unwrap().push(req);
            if let Some(code) = self.verify_failure.lock().unwrap().clone() {
                return Err(LdkServerError::new(code, "signature check failed"));
            }
            Ok(VerifySignatureResponse {
                valid: self.verify_should_pass,
            })
        }
        async fn list_forwarded_payments(&self, _req: ListForwardedPaymentsRequest)
            -> Result<ListForwardedPaymentsResponse, LdkServerError> {
            self.forward_calls.fetch_add(1, Ordering::SeqCst);
            Ok(ListForwardedPaymentsResponse {
                forwarded_payments: self.forwarded.lock().unwrap().clone(),
                next_page_token: self.forward_next_page_token.lock().unwrap().clone(),
            })
        }
        async fn get_balances(&self, _req: GetBalancesRequest)
            -> Result<GetBalancesResponse, LdkServerError> {
            self.calls.lock().unwrap().push("get_balances");
            if self.balances_fail.load(Ordering::SeqCst) {
                return Err(LdkServerError::new(LdkServerErrorCode::InternalServerError, "node unavailable"));
            }
            if let Some(hook) = self.balances_hook.lock().unwrap().take() {
                hook();
            }
            use ldk_server_client::ldk_server_grpc::types::{lightning_balance::BalanceType, ClaimableOnChannelClose};
            let mut lightning_balances = self.lightning_balances.lock().unwrap().clone();
            if !self.balances_incomplete.load(Ordering::SeqCst) {
                // A node lists every open channel, so each one gets its own entry even when a test set none.
                for channel in self.channels.lock().unwrap().iter() {
                    let listed = lightning_balances.iter().any(|balance| matches!(&balance.balance_type, Some(BalanceType::ClaimableOnChannelClose(open)) if open.channel_id == channel.channel_id));
                    if !listed {
                        lightning_balances.push(GrpcLightningBalance { balance_type: Some(BalanceType::ClaimableOnChannelClose(ClaimableOnChannelClose {
                            channel_id: channel.channel_id.clone(), amount_satoshis: channel.outbound_capacity_msat / 1000, ..Default::default()
                        })) });
                    }
                }
            }
            Ok(GetBalancesResponse {
                pending_balances_from_channel_closures: self.sweeps.lock().unwrap().clone(),
                lightning_balances,
                spendable_onchain_balance_sats: self.spendable_onchain_sats.load(Ordering::SeqCst),
                ..Default::default()
            })
        }
        async fn list_peers(&self, _req: ListPeersRequest)
            -> Result<ListPeersResponse, LdkServerError> {
            Ok(ListPeersResponse { peers: self.peers.lock().unwrap().clone() })
        }
        async fn list_payments(&self, _req: ListPaymentsRequest)
            -> Result<ListPaymentsResponse, LdkServerError> {
            // Newest first, like LDK Node; a page size cuts the list and signals that more pages exist.
            let payments = self.payments.lock().unwrap().clone();
            match *self.payments_page_size.lock().unwrap() {
                Some(size) if payments.len() > size => Ok(ListPaymentsResponse {
                    payments: payments.into_iter().take(size).collect(),
                    next_page_token: Some("next-page".into()),
                }),
                _ => Ok(ListPaymentsResponse { payments, next_page_token: None }),
            }
        }
        async fn get_payment_details(&self, req: GetPaymentDetailsRequest)
            -> Result<GetPaymentDetailsResponse, LdkServerError> {
            if self.payment_lookup_failures.load(Ordering::SeqCst) > 0 {
                self.payment_lookup_failures.fetch_sub(1, Ordering::SeqCst);
                let hook = self.failed_lookup_hook.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook();
                }
                return Err(LdkServerError::new(self.failure_code.lock().unwrap().clone(), "payment lookup unavailable"));
            }
            Ok(GetPaymentDetailsResponse {
                payment: self
                    .payments
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|payment| payment.payment_id == req.payment_id)
                    .cloned(),
            })
        }
        async fn get_forwarded_payment_tracking_mode(&self, _req: GetForwardedPaymentTrackingModeRequest)
            -> Result<GetForwardedPaymentTrackingModeResponse, LdkServerError> {
            if self.tracking_mode_fails {
                return Err(LdkServerError::new(LdkServerErrorCode::InternalServerError, "tracking mode unavailable"));
            }
            Ok(GetForwardedPaymentTrackingModeResponse { mode: *self.tracking_mode.lock().unwrap() })
        }
    }

    #[tokio::test]
    async fn fake_serves_forwarded_and_peers_fixtures() {
        let fake = FakeLdkServer::new(vec![]).with_peers(vec![GrpcPeer {
            node_id: "02aa".into(),
            address: "1.2.3.4:9735".into(),
            is_persisted: true,
            is_connected: true,
        }]);
        let peers = fake.list_peers(ListPeersRequest {}).await.unwrap().peers;
        assert_eq!(peers.len(), 1);
        assert_eq!(peers[0].node_id, "02aa");
        let fwd = fake.list_forwarded_payments(ListForwardedPaymentsRequest { page_token: None })
            .await.unwrap().forwarded_payments;
        assert!(fwd.is_empty());
    }

    pub fn make_channel(
        channel_id: &str,
        user_channel_id: &str,
        counterparty: &str,
        value_sats: u64,
        outbound_msat: u64,
        is_usable: bool,
    ) -> GrpcChannel {
        let remote_sats = value_sats.saturating_sub(outbound_msat / 1000);
        GrpcChannel {
            channel_id: channel_id.to_string(),
            counterparty_node_id: counterparty.to_string(),
            user_channel_id: user_channel_id.to_string(),
            unspendable_punishment_reserve: Some(0),
            counterparty_unspendable_punishment_reserve: 0,
            channel_value_sats: value_sats,
            outbound_capacity_msat: outbound_msat,
            next_outbound_htlc_limit_msat: outbound_msat,
            inbound_capacity_msat: remote_sats.saturating_mul(1000),
            is_usable,
            is_channel_ready: true,
            is_outbound: true,
            ..Default::default()
        }
    }

    pub fn make_manager() -> StableChannelManager {
        let dir = tempdir().unwrap();
        let db_path = dir.path().to_path_buf();
        // Keep the temp dir alive for the test process so sqlite isn't backed by a deleted directory.
        std::mem::forget(dir);
        let db = stable_channels::db::Database::open(&db_path).unwrap();
        let mut mgr = StableChannelManager::new(std::sync::Arc::new(db), db_path);
        // A running daemon whose channel list has loaded; restart tests build their own.
        mgr.hydrated = true;
        mgr
    }

    pub const COUNTERPARTY_HEX: &str =
        "02465ed5be53d04fde66c9418ff14a5f2267723810176c9212b722e542dc1afb1b";
    pub const USER_CHANNEL_ID_HEX: &str = "00000000000000000000000000000001";
    // A realistic 39-digit decimal user_channel_id. Parsed as hex it overflows u128 (the bug this guards).
    pub const USER_CHANNEL_ID_DECIMAL: &str = "189476124653200987495269098788434301048";
    pub const CHANNEL_ID_HEX: &str =
        "f9634c603646c60b0df9f07c3011708652125915c80300a9bb8fb37c9c0de05b";

    const OTHER_USER_CHANNEL_ID_DECIMAL: &str = "274877906944000000000000000000000000017";

    /// A daemon restarted on the database of `mgr`, before it has loaded its channel list.
    fn restarted(mgr: &StableChannelManager) -> StableChannelManager {
        StableChannelManager::new(mgr.db.clone(), mgr.data_dir.clone())
    }

    /// A $50 channel backed by 50,000 sats at $100k, saved by a daemon that then restarts.
    async fn fifty_dollars_then_restart() -> (StableChannelManager, FakeLdkServer) {
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        assert!(mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await.ok);
        (restarted(&mgr), ldk)
    }

    fn saved_target_and_backing(mgr: &StableChannelManager, user_channel_id: &str) -> (f64, u64) {
        let record = mgr.db.load_channel(user_channel_id).unwrap().unwrap();
        (record.expected_usd, record.backing_sats)
    }

    #[tokio::test]
    async fn channel_ready_before_the_list_is_loaded_keeps_the_target() {
        let (mgr, ldk) = fifty_dollars_then_restart().await;
        let manager = tokio::sync::Mutex::new(mgr);
        // The tracked channel's splice locks while the price cache is still cold.
        let mut mgr = StableChannelManager::lock_for_event(&manager, &ldk as &dyn LdkServerCalls).await;
        assert!(mgr.hydrated, "an event is handled only against a loaded list");
        mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), None, &ldk as &dyn LdkServerCalls, 0.0).await;

        assert_eq!(saved_target_and_backing(&mgr, USER_CHANNEL_ID_DECIMAL), (50.0, 50_000));
        assert_eq!(mgr.stable_channels.len(), 1);
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 50.0);
    }

    /// After a restart the tracked $50 channel's splice-out locks, leaving the user 30,000 sats; it is deducted once, whatever the price at the event.
    async fn splice_locked_after_a_restart_is_deducted_once(price_at_event: f64) {
        let (mgr, ldk) = fifty_dollars_then_restart().await;
        *ldk.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 80_000, 50_000_000, true,
        )];
        let manager = tokio::sync::Mutex::new(mgr);
        let mut mgr = StableChannelManager::lock_for_event(&manager, &ldk as &dyn LdkServerCalls).await;
        mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), Some(SPLICE_TXO.into()), &ldk as &dyn LdkServerCalls, price_at_event).await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        for _ in 0..5 {
            mgr.stable_channels[0].last_stability_payment = 0;
            mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 100_000.0).await;
        }

        let saved = mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
        assert_eq!((saved.expected_usd, saved.backing_sats, saved.native_sats), (30.0, 30_000, 0), "the $20 that left is deducted once");
        assert_eq!(ldk.sends.lock().unwrap().len(), 1, "one SYNC and no top-up");
        assert_eq!(sent_sync_payload(&ldk, 0)["expected_usd"], 30.0);
    }

    #[tokio::test]
    async fn splice_locked_after_a_restart_on_a_cold_price_is_deducted_once() {
        splice_locked_after_a_restart_is_deducted_once(0.0).await;
    }

    #[tokio::test]
    async fn splice_locked_after_a_restart_on_a_warm_price_is_deducted_once() {
        splice_locked_after_a_restart_is_deducted_once(100_000.0).await;
    }

    #[tokio::test]
    async fn channel_ready_for_a_saved_channel_not_in_memory_keeps_its_books() {
        let (mut mgr, ldk) = fifty_dollars_then_restart().await;
        // A loaded list that lacks this channel, as after it was missing from one snapshot.
        mgr.hydrated = true;
        mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;

        assert_eq!(saved_target_and_backing(&mgr, USER_CHANNEL_ID_DECIMAL), (50.0, 50_000), "a saved channel is never registered again at $0");
        assert_eq!(mgr.stable_channels.len(), 1);
        assert_eq!((mgr.stable_channels[0].expected_usd.0, mgr.stable_channels[0].backing_sats), (50.0, 50_000));
    }

    #[tokio::test]
    async fn a_new_channel_does_not_keep_saved_channels_from_loading() {
        let (mut mgr, ldk) = fifty_dollars_then_restart().await;
        // Another peer's channel becomes ready first and is the only one in memory.
        ldk.channels.lock().unwrap().push(make_channel(
            ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_PEER_HEX, 100_000, 100_000_000, true,
        ));
        mgr.handle_channel_ready(ROUTING_CHANNEL_HEX.into(), OTHER_USER_CHANNEL_ID_DECIMAL.into(), None, &ldk as &dyn LdkServerCalls, 0.0).await;
        assert_eq!(mgr.stable_channels.len(), 1);

        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert!(mgr.hydrated);
        assert_eq!(mgr.stable_channels.len(), 2, "a list that is not empty is not proof it was loaded");
        assert!(mgr.stable_channels.iter().any(|sc| sc.expected_usd.0 == 50.0 && sc.backing_sats == 50_000));
    }

    #[tokio::test]
    async fn channel_peers_are_known_only_once_the_list_has_loaded() {
        let (mut mgr, ldk) = fifty_dollars_then_restart().await;
        assert_eq!(mgr.channel_peer_ids(), None, "an unloaded list says nothing about who has a channel");
        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 0.0).await;
        assert_eq!(mgr.channel_peer_ids(), Some(std::collections::HashSet::from([COUNTERPARTY_HEX.to_owned()])));
    }

    #[tokio::test]
    async fn the_channel_peers_reach_the_push_registrations_once_the_list_has_loaded() {
        let (mut mgr, ldk) = fifty_dollars_then_restart().await;
        let dir = tempfile::tempdir().unwrap();
        let registrations = std::sync::Arc::new(crate::push::registrations::Registrations::new(dir.path()));
        registrations.register("tok", "ios", COUNTERPARTY_HEX, "").await;
        assert!(crate::stability_tick::share_channel_peers(&registrations, mgr.channel_peer_ids()).is_none(), "nothing is shared before the list loads");
        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 0.0).await;
        crate::stability_tick::share_channel_peers(&registrations, mgr.channel_peer_ids()).expect("the loaded list is shared").await.unwrap();
        let stored = crate::push::tokens::load_token_for_node(&dir.path().to_string_lossy(), COUNTERPARTY_HEX);
        assert_eq!(stored.map(|info| info.token).as_deref(), Some("tok"), "a held registration is stored once its channel is known");
    }

    #[tokio::test]
    async fn the_list_loads_without_a_price() {
        let (mut mgr, ldk) = fifty_dollars_then_restart().await;
        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 0.0).await;

        assert!(mgr.hydrated, "the saved books need no price");
        assert_eq!(mgr.stable_channels.len(), 1);
        assert_eq!((mgr.stable_channels[0].expected_usd.0, mgr.stable_channels[0].backing_sats), (50.0, 50_000));
        assert_eq!(mgr.stable_channels[0].expected_btc.sats, 0, "nothing is derived from a price it does not have");
    }

    #[tokio::test]
    async fn edits_and_releases_wait_until_the_list_is_loaded() {
        let (mut mgr, ldk) = fifty_dollars_then_restart().await;
        let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, None, Some("vip".into()), &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert!(!edit.ok);
        assert_eq!(saved_target_and_backing(&mgr, USER_CHANNEL_ID_DECIMAL), (50.0, 50_000));
        assert!(!mgr.release_stability_payment("payment", false, true, &ldk as &dyn LdkServerCalls, 100_000.0).await.ok);

        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert!(mgr.edit_stable_channel(CHANNEL_ID_HEX, None, Some("vip".into()), &ldk as &dyn LdkServerCalls, 100_000.0).await.ok);
    }

    #[tokio::test]
    async fn note_edit_for_a_saved_channel_not_in_memory_keeps_its_books() {
        let (mut mgr, ldk) = fifty_dollars_then_restart().await;
        mgr.hydrated = true;
        let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, None, Some("vip".into()), &ldk as &dyn LdkServerCalls, 100_000.0).await;

        assert!(edit.ok, "{}", edit.status);
        assert_eq!(saved_target_and_backing(&mgr, USER_CHANNEL_ID_DECIMAL), (50.0, 50_000), "a note says nothing about the target");
        assert_eq!(mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap().note.as_deref(), Some("vip"));
    }

    #[tokio::test]
    async fn a_ready_channel_with_no_row_is_registered_when_the_list_loads() {
        let mut mgr = restarted(&make_manager());
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_000_000, true,
        )]);
        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 0.0).await;

        assert_eq!(mgr.stable_channels.len(), 1, "its ready event was missed, so the load registers it");
        let record = mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
        assert_eq!((record.expected_usd, record.backing_sats, record.native_sats), (0.0, 0, 40_000));
    }

    #[tokio::test]
    async fn a_channel_registered_by_the_load_records_its_funding_outpoint() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = restarted(&make_manager());
        let mut channel = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_000_000, true);
        channel.funding_txo = Some(ldk_server_client::ldk_server_grpc::types::OutPoint { txid: "ab".repeat(32), vout: 1 });
        let ldk = FakeLdkServer::new(vec![channel]);
        stable_channels::audit::enable_test_capture();
        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 0.0).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        let tracked = events.iter().find(|(name, _)| name == "CHANNEL_READY_TRACKED").expect("the registration is recorded");
        assert_eq!(tracked.1["funding_txo"], format!("{}:1", "ab".repeat(32)), "revenue takes a channel's first funding txid from it");
    }

    #[tokio::test]
    async fn closes_of_channels_never_in_use_are_recorded_within_the_peers_daily_limit() {
        use crate::record_limits::NEVER_USABLE_RECORDS_PER_PEER;
        const OTHER_PEER: &str = "0380ba01cf1f8232298198ce1c6da12a7bd159656e79cbc22a5dfbea62ab1aef4b";
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_000_000, true)]);
        mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert_eq!(mgr.stable_channels.len(), 1);
        stable_channels::audit::enable_test_capture();
        for n in 0..NEVER_USABLE_RECORDS_PER_PEER + 2 {
            let uid = (u128::from(n) * 1_000_003 + 274_877_906_944).to_string();
            mgr.handle_channel_closed(format!("{n:064x}"), uid, Some(COUNTERPARTY_HEX.into()), None, 0, None);
        }
        mgr.handle_channel_closed(format!("{:064x}", 99), OTHER_USER_CHANNEL_ID_DECIMAL.into(), Some(OTHER_PEER.into()), None, 0, None);
        // The channel that was in use is recorded past the limit.
        mgr.handle_channel_closed(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), Some(COUNTERPARTY_HEX.into()), None, 0, None);
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        let closes = |peer: &str| events.iter().filter(|(name, data)| name == "CHANNEL_CLOSED" && data["counterparty_node_id"] == peer).count();
        assert_eq!(closes(COUNTERPARTY_HEX), NEVER_USABLE_RECORDS_PER_PEER as usize + 1);
        assert_eq!(closes(OTHER_PEER), 1, "another peer has its own limit");
        assert!(events.iter().any(|(name, data)| name == "CHANNEL_CLOSED" && data["user_channel_id"] == USER_CHANNEL_ID_DECIMAL));
        assert!(mgr.stable_channels.is_empty());
    }

    const OPENING_TXID: &str = "a2a93969722ff1335da9b6b2c029a1f754cfd4ccfea0740a0bf0a41c641a3e86";

    /// A channel the node lists before it is ready, its funding at `confirmations`.
    fn opening(confirmations: Option<u32>) -> GrpcChannel {
        GrpcChannel {
            is_channel_ready: false,
            confirmations,
            funding_txo: Some(ldk_server_client::ldk_server_grpc::types::OutPoint { txid: OPENING_TXID.into(), vout: 1 }),
            ..make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 0, false)
        }
    }

    fn openings_recorded(events: &[(String, serde_json::Value)]) -> Vec<serde_json::Value> {
        events.iter().filter(|(name, _)| name == "CHANNEL_PENDING").map(|(_, data)| data.clone()).collect()
    }

    #[test]
    fn an_opening_the_daily_limit_held_back_is_recorded_once_its_funding_confirms() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        // A ledger whose directory is gone refuses every write.
        let gone = tempdir().unwrap();
        let broken = stable_channels::db::Database::open(gone.path()).unwrap();
        drop(gone);
        stable_channels::audit::set_audit_ledger(broken);
        stable_channels::audit::enable_test_capture();
        // An unconfirmed funding costs its opener nothing, so it stays held back.
        for unconfirmed in [None, Some(0)] {
            mgr.record_confirmed_openings(&[opening(unconfirmed)]);
        }
        assert!(openings_recorded(&stable_channels::audit::drain_test_capture()).is_empty());
        // The write fails, so the next tick tries again; once written, it is not written again.
        mgr.record_confirmed_openings(&[opening(Some(1))]);
        stable_channels::audit::set_audit_ledger((*mgr.db).clone());
        for _ in 0..2 {
            mgr.record_confirmed_openings(&[opening(Some(1))]);
        }
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        let tried = openings_recorded(&events);
        assert_eq!(tried.len(), 2, "one failed write, one written: {tried:?}");
        assert_eq!(tried[1]["funding_txo"], format!("{OPENING_TXID}:1"));
        assert_eq!(tried[1]["counterparty_node_id"], COUNTERPARTY_HEX);
        assert_eq!(tried[1]["user_channel_id"], USER_CHANNEL_ID_DECIMAL);
        assert_eq!(tried[1]["source"], "funding_confirmed");
        // The row the funding outpoints route reads, by the node it names.
        let rows = mgr.db.ledger_channel_rows_by_ref("node_id", COUNTERPARTY_HEX, &["CHANNEL_PENDING"]).unwrap();
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert_eq!(rows[0].funding_txo.as_deref(), Some(format!("{OPENING_TXID}:1").as_str()));
        // Only channels that aren't ready yet are remembered.
        assert_eq!(mgr.openings_on_record.len(), 1);
        mgr.record_confirmed_openings(&[GrpcChannel { is_channel_ready: true, ..opening(Some(6)) }]);
        assert!(mgr.openings_on_record.is_empty());
    }

    #[test]
    fn an_opening_already_on_record_or_a_ready_channel_is_not_recorded_again() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        // The CHANNEL_PENDING the event wrote while the limit allowed it, read back after a restart.
        let data = crate::channel_audit::pending_audit_data(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, Some(COUNTERPARTY_HEX), Some(&format!("{OPENING_TXID}:1")), None);
        mgr.db.append_ledger_event(&stable_channels::ledger::LedgerEventDraft::from_audit_event("CHANNEL_PENDING", data)).unwrap();
        let ready = GrpcChannel {
            confirmations: Some(6),
            funding_txo: opening(None).funding_txo,
            ..make_channel(&format!("{:064x}", 7), OTHER_USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 0, true)
        };
        // LDK reports a channel that is shutting down as not ready; it is not an opening.
        let closing = GrpcChannel {
            channel_shutdown_state: Some(ldk_server_client::ldk_server_grpc::types::ChannelShutdownState::ShutdownInitiated as i32),
            confirmations: Some(400),
            ..opening(None)
        };
        let closing = GrpcChannel { channel_id: format!("{:064x}", 9), user_channel_id: OTHER_USER_CHANNEL_ID_DECIMAL.into(), ..closing };
        stable_channels::audit::enable_test_capture();
        mgr.record_confirmed_openings(&[opening(Some(3)), ready, closing.clone()]);
        let events = stable_channels::audit::drain_test_capture();
        assert!(openings_recorded(&events).is_empty(), "{events:?}");
        // The same channel before its shutdown is recorded.
        let not_shutting_down = ldk_server_client::ldk_server_grpc::types::ChannelShutdownState::NotShuttingDown as i32;
        mgr.record_confirmed_openings(&[GrpcChannel { channel_shutdown_state: Some(not_shutting_down), ..closing }]);
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(openings_recorded(&events).len(), 1, "{events:?}");
    }

    #[tokio::test]
    async fn previously_usable_close_survives_reconcile_past_daily_limits() {
        use crate::record_limits::{RecordKind, NEVER_USABLE_RECORDS_PER_DAY, NEVER_USABLE_RECORDS_PER_PEER};
        use ldk_server_client::ldk_server_grpc::events::ChannelStateChangeReasonKind;
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for all_peers in [false, true] {
            let mut mgr = make_manager();
            let ldk = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_000_000, true)]);
            mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), None, &ldk, 100_000.0).await;
            assert_eq!(mgr.stable_channels.len(), 1);

            // Reconnect reconciliation runs before buffered close events. The node
            // already omits the closed channel, leaving only its soft-closed row.
            ldk.channels.lock().unwrap().clear();
            mgr.reconcile_from_grpc(&ldk, 100_000.0).await;
            assert!(mgr.stable_channels.is_empty());
            assert!(mgr.db.load_all_channels().unwrap().is_empty());
            assert!(mgr.db.load_channel_any_notation(USER_CHANNEL_ID_DECIMAL).unwrap().is_some());

            let now = crate::revenue::now_secs();
            let limit = if all_peers { NEVER_USABLE_RECORDS_PER_DAY } else { NEVER_USABLE_RECORDS_PER_PEER };
            for n in 0..limit {
                let peer = if all_peers { format!("02{n:064x}") } else { COUNTERPARTY_HEX.to_string() };
                assert!(mgr.record_limits.allow(&peer, RecordKind::NeverUsable, now));
            }
            stable_channels::audit::enable_test_capture();
            mgr.handle_channel_closed(
                CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), Some(COUNTERPARTY_HEX.into()), None, 0,
                Some(ChannelStateChangeReason {
                    kind: ChannelStateChangeReasonKind::CounterpartyForceClosed as i32,
                    message: "peer closed during reconnect".into(),
                    details: None,
                }),
            );
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            let close = events.iter().find(|(name, _)| name == "CHANNEL_CLOSED")
                .expect("a previously usable channel keeps its close record past either daily limit");
            assert_eq!(close.1["user_channel_id"], USER_CHANNEL_ID_DECIMAL);
            assert_eq!(close.1["reason_message"], "peer closed during reconnect");
        }
    }

    #[test]
    fn close_is_preserved_when_channel_history_cannot_be_read() {
        use crate::record_limits::{RecordKind, NEVER_USABLE_RECORDS_PER_PEER};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let now = crate::revenue::now_secs();
        for _ in 0..NEVER_USABLE_RECORDS_PER_PEER {
            assert!(mgr.record_limits.allow(COUNTERPARTY_HEX, RecordKind::NeverUsable, now));
        }
        let conn = rusqlite::Connection::open(mgr.data_dir().join(stable_channels::db::DB_FILENAME)).unwrap();
        conn.execute_batch("DROP TABLE channels").unwrap();

        stable_channels::audit::enable_test_capture();
        mgr.handle_channel_closed(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), Some(COUNTERPARTY_HEX.into()), None, 0, None);
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(events.iter().any(|(name, data)| name == "DB_READ_FAILED" && data["context"] == "handle_channel_closed"));
        assert!(events.iter().any(|(name, data)| name == "CHANNEL_CLOSED" && data["user_channel_id"] == USER_CHANNEL_ID_DECIMAL));
    }

    #[tokio::test]
    async fn a_tracked_channels_stages_and_connections_are_kept_past_the_all_peers_limit() {
        use crate::record_limits::{RecordKind, NEVER_USABLE_RECORDS_PER_DAY};
        use ldk_server_client::ldk_server_grpc::types::ChannelShutdownState;
        const NOON: i64 = 1_761_652_800;
        let mut mgr = make_manager();
        let channel = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_000_000, true);
        let ldk = FakeLdkServer::new(vec![channel.clone()]);
        mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        for n in 0..NEVER_USABLE_RECORDS_PER_DAY {
            assert!(mgr.record_limits.allow(&format!("02{n:064x}"), RecordKind::NeverUsable, NOON));
        }
        // Ids as LDK Server reports them in the channel and peer lists.
        let closing = GrpcChannel { channel_shutdown_state: Some(ChannelShutdownState::ShutdownInitiated as i32), ..channel };
        let (shutdowns, _) = crate::observability::shutdown_audit_data(&std::collections::HashMap::new(), &[closing]);
        let kept = crate::observability::keep_observed_records(&mut mgr, vec![(COUNTERPARTY_HEX.to_string(), false)], shutdowns, NOON);
        assert_eq!((kept.shutdowns.len(), kept.connections.len()), (1, 1));
    }

    #[tokio::test]
    async fn a_ready_channel_the_node_does_not_list_yet_is_registered_at_the_next_tick() {
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![]);
        mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert!(mgr.stable_channels.is_empty());

        *ldk.channels.lock().unwrap() = vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_000_000, true)];
        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert_eq!(mgr.stable_channels.len(), 1);
    }

    #[tokio::test]
    async fn a_closed_row_is_never_registered_again_at_zero() {
        let (mut mgr, ldk) = fifty_dollars_then_restart().await;
        mgr.db.mark_channel_closed(USER_CHANNEL_ID_DECIMAL).unwrap();
        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 100_000.0).await;

        assert_eq!(saved_target_and_backing(&mgr, USER_CHANNEL_ID_DECIMAL), (50.0, 50_000));
        assert!(mgr.stable_channels.iter().all(|sc| sc.expected_usd.0 != 0.0), "no $0 entry stands in for it");
    }

    #[tokio::test]
    async fn a_channel_that_could_not_be_registered_is_registered_at_the_next_tick() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_000_000, true,
        )]);
        ldk.list_channels_fails.store(true, Ordering::SeqCst);
        mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert!(mgr.stable_channels.is_empty());

        ldk.list_channels_fails.store(false, Ordering::SeqCst);
        mgr.reconcile_unless_hydrated(&ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert_eq!(mgr.stable_channels.len(), 1);
        assert!(mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().is_some());
    }

    #[tokio::test]
    async fn an_event_waits_until_the_list_loads() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mgr, ldk) = fifty_dollars_then_restart().await;
        ldk.list_channels_fails.store(true, Ordering::SeqCst);
        let manager = std::sync::Arc::new(tokio::sync::Mutex::new(mgr));
        let ldk = std::sync::Arc::new(ldk);
        let waiting = {
            let (manager, ldk) = (manager.clone(), ldk.clone());
            tokio::spawn(async move {
                let mgr = StableChannelManager::lock_for_event(&manager, ldk.as_ref() as &dyn LdkServerCalls).await;
                mgr.stable_channels.len()
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!waiting.is_finished(), "nothing is handled while the list cannot load");

        ldk.list_channels_fails.store(false, Ordering::SeqCst);
        let loaded = tokio::time::timeout(std::time::Duration::from_secs(10), waiting).await.unwrap().unwrap();
        assert_eq!(loaded, 1);
    }

    #[tokio::test]
    async fn handle_channel_closed_removes_record() {
        let mut mgr = make_manager();
        // Seed an existing record so handle_channel_closed has something to remove.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(10.0), Some("note".to_string()),
            &fake as &dyn LdkServerCalls, 100_000.0,
        ).await;
        assert_eq!(mgr.stable_channels.len(), 1);

        mgr.handle_channel_closed("".to_string(), USER_CHANNEL_ID_HEX.to_string(), None, None, 0, None);
        assert_eq!(mgr.stable_channels.len(), 0);
    }

    #[tokio::test]
    async fn reconcile_drops_channels_no_longer_on_server() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(10.0), None,
            &fake as &dyn LdkServerCalls, 100_000.0,
        ).await;
        assert_eq!(mgr.stable_channels.len(), 1);

        // LDK Server no longer reports the channel.
        let empty_server = FakeLdkServer::new(vec![]);
        mgr.reconcile_from_grpc(&empty_server as &dyn LdkServerCalls, 100_000.0).await;
        assert_eq!(mgr.stable_channels.len(), 0);
    }

    #[tokio::test]
    async fn reconcile_refreshes_known_channel() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(10.0), None,
            &fake as &dyn LdkServerCalls, 100_000.0,
        ).await;

        // Same channel, different balance: outbound drops from 50_000 to 30_000 sats.
        let fake2 = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 30_000_000, true,
        )]);
        mgr.reconcile_from_grpc(&fake2 as &dyn LdkServerCalls, 100_000.0).await;
        assert_eq!(mgr.stable_channels.len(), 1);
        // outbound dropped from 50_000 to 30_000 sats; receiver got 20_000 more.
        assert_eq!(mgr.stable_channels[0].stable_receiver_btc.sats, 70_000);
    }

    #[tokio::test]
    async fn reconcile_hydrates_fresh_manager_from_db() {
        // Simulate a restart: empty in-memory Vec but a persisted stable channel row in sqlite.
        let mut mgr = make_manager();
        // Persist a row directly (bypass the in-memory Vec) to mimic a prior session.
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                25.0,
                40_000,
                10_000,
                Some("persisted"),
            )
            .unwrap();
        assert_eq!(mgr.stable_channels.len(), 0, "fresh manager starts empty");

        // The live LDK Server still reports the channel.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.reconcile_from_grpc(&fake as &dyn LdkServerCalls, 100_000.0).await;

        assert_eq!(mgr.stable_channels.len(), 1, "channel must be hydrated from db");
        let sc = &mgr.stable_channels[0];
        assert_eq!(sc.expected_usd.0, 25.0, "persisted expected_usd preserved");
        assert_eq!(sc.backing_sats, 40_000, "persisted backing_sats preserved");
        assert_eq!(sc.note.as_deref(), Some("persisted"), "persisted note preserved");
        assert_eq!(sc.counterparty.to_string(), COUNTERPARTY_HEX, "counterparty resolved from live channel");
        assert_eq!(
            fake.sends.lock().unwrap().len(),
            1,
            "startup hydration must resync persisted allocation"
        );
        assert!(mgr.startup_sync_pending.is_empty());
    }

    #[tokio::test]
    async fn startup_reconcile_retries_failed_sync() {
        let mut mgr = make_manager();
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                25.0,
                40_000,
                10_000,
                None,
            )
            .unwrap();
        let channels = vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_000_000,
            true,
        )];

        let failing = FakeLdkServer::new(channels.clone()).with_send_failure();
        mgr.reconcile_from_grpc(&failing as &dyn LdkServerCalls, 100_000.0)
            .await;
        // The refused send is now a durable failed attempt that the retry queue owns.
        assert_eq!(mgr.db.list_failed_sync_channels().unwrap(), vec![USER_CHANNEL_ID_DECIMAL.to_string()]);

        let restored = FakeLdkServer::new(channels);
        mgr.reconcile_from_grpc(&restored as &dyn LdkServerCalls, 100_000.0)
            .await;
        assert_eq!(restored.sends.lock().unwrap().len(), 1);
        assert!(mgr.startup_sync_pending.is_empty());

        mgr.reconcile_from_grpc(&restored as &dyn LdkServerCalls, 100_000.0)
            .await;
        assert_eq!(
            restored.sends.lock().unwrap().len(),
            1,
            "successful startup sync is sent only once"
        );
    }

    #[tokio::test]
    async fn startup_reconcile_defers_sync_when_live_balance_is_below_backing() {
        let mut mgr = make_manager();
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                25.0,
                60_000,
                0,
                None,
            )
            .unwrap();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_000_000,
            true,
        )]);

        mgr.reconcile_from_grpc(&fake as &dyn LdkServerCalls, 100_000.0)
            .await;

        assert!(fake.sends.lock().unwrap().is_empty());
        assert!(!mgr.startup_sync_pending.is_empty());
    }

    #[tokio::test]
    async fn startup_reconcile_syncs_coherent_channels_independently() {
        let mut mgr = make_manager();
        let second_channel_id = "22".repeat(32);
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                25.0,
                60_000,
                0,
                None,
            )
            .unwrap();
        mgr.db
            .save_channel(&second_channel_id, "2", 20.0, 40_000, 10_000, None)
            .unwrap();
        let fake = FakeLdkServer::new(vec![
            make_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                true,
            ),
            make_channel(
                &second_channel_id,
                "2",
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                true,
            ),
        ]);

        mgr.reconcile_from_grpc(&fake as &dyn LdkServerCalls, 100_000.0)
            .await;

        assert_eq!(fake.sends.lock().unwrap().len(), 1);
        assert!(mgr
            .startup_sync_pending
            .contains(&USER_CHANNEL_ID_DECIMAL.parse::<u128>().unwrap()));
        assert!(!mgr.startup_sync_pending.contains(&2));
    }

    #[tokio::test]
    async fn reconcile_unless_hydrated_hydrates_then_leaves_populated_untouched() {
        // Simulate the cold-start skip: a list not loaded yet, persisted row, live channel present.
        let mut mgr = restarted(&make_manager());
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, 25.0, 40_000, 10_000, Some("persisted")).unwrap();
        assert_eq!(mgr.stable_channels.len(), 0, "fresh manager starts empty");

        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        // Empty vec -> self-heal repopulates from truth.
        mgr.reconcile_unless_hydrated(&fake as &dyn LdkServerCalls, 100_000.0).await;
        assert_eq!(mgr.stable_channels.len(), 1, "empty list is hydrated");

        // Populated vec -> guard skips reconcile, so a transient empty snapshot can't wipe it.
        let empty_server = FakeLdkServer::new(vec![]);
        mgr.reconcile_unless_hydrated(&empty_server as &dyn LdkServerCalls, 100_000.0).await;
        assert_eq!(mgr.stable_channels.len(), 1, "populated list is left untouched");
    }

    #[tokio::test]
    async fn handle_channel_ready_auto_registers_new_channel() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_string(),
            USER_CHANNEL_ID_HEX.to_string(),
            None,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        ).await;
        assert_eq!(mgr.stable_channels.len(), 1);
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 0.0);
    }

    #[tokio::test]
    async fn handle_channel_ready_is_idempotent() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_string(),
            USER_CHANNEL_ID_HEX.to_string(),
            None,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        ).await;
        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_string(),
            USER_CHANNEL_ID_HEX.to_string(),
            None,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        ).await;
        assert_eq!(mgr.stable_channels.len(), 1);
    }

    #[test]
    fn only_a_request_with_a_trade_id_counts_as_correlated() {
        let tlv = |type_num: u64, value: String| CustomTlvRecord { type_num, value: value.into_bytes().into() };
        let stable = stable_channels::constants::STABLE_CHANNEL_TLV_TYPE;
        let correlated = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &"b".repeat(64), 60.0, 100_000.0);
        assert!(carries_correlated_trade_request(&[tlv(stable, correlated.clone())]));
        assert!(!carries_correlated_trade_request(&[tlv(stable, legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 60.0, None))]), "a legacy request");
        assert!(!carries_correlated_trade_request(&[tlv(SIGNED_STABILITY_TLV_TYPE, "{}".into()), tlv(stable, correlated.clone())]), "a signed stability record is handled first");
        assert!(!carries_correlated_trade_request(&[]));
        // Still valid JSON, but past the size the handler accepts, so the handler would refuse it.
        let oversize = format!("{correlated}{}", " ".repeat(crate::messages::MAX_TLV_VALUE_BYTES));
        assert!(!carries_correlated_trade_request(&[tlv(stable, oversize)]), "an oversize request");
    }

    #[tokio::test]
    async fn payment_received_trade_tlv_applies() {
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 8.0, 100_000.0);
        let records = vec![CustomTlvRecord {
            type_num: stable_channels::constants::STABLE_CHANNEL_TLV_TYPE,
            value: env.into_bytes().into(),
        }];
        let fee_msat = expected_trade_fee_msat(0.0, 8.0, 100_000.0).unwrap();
        let payment_id = fresh_hex_id();
        mgr.handle_payment_received(
            records,
            Some(payment_id.clone()),
            Some(fee_msat),
            &fake as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;

        assert!((mgr.stable_channels[0].expected_usd.0 - 8.0).abs() < 1e-6);
        assert_eq!(mgr.db.list_settlements().unwrap(), vec![(payment_id, "trade".to_string())]);
    }

    #[tokio::test]
    async fn payment_received_no_tlv_is_noop() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![]);
        seed_channel(&mut mgr, 1u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 5.0, 5_000, 45_000, 50_000, 100_000.0);

        mgr.handle_payment_received(vec![], None, None, &fake as &dyn LdkServerCalls, 100_000.0).await;

        assert!((mgr.stable_channels[0].expected_usd.0 - 5.0).abs() < 1e-6); // untouched
        assert!(mgr.db.list_settlements().unwrap().is_empty());
    }

    #[tokio::test]
    async fn payment_received_marker_records_settlement() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 0.0, 0, 50_000, 50_000, 100_000.0);

        let records = vec![CustomTlvRecord {
            type_num: stable_channels::constants::STABLE_CHANNEL_TLV_TYPE,
            value: vec![1u8].into(),
        }];
        let before = mgr.stable_channels[0].expected_usd.0;
        mgr.handle_payment_received(records, Some("pay_settlement_1".to_string()), None, &fake as &dyn LdkServerCalls, 100_000.0).await;

        // the 1-byte marker is not an envelope, so it records stability and applies no trade
        assert_eq!(
            mgr.db.list_settlements().unwrap(),
            vec![("pay_settlement_1".to_string(), "stability".to_string())]
        );
        assert_eq!(mgr.stable_channels[0].expected_usd.0, before);
    }

    // Seed a stable channel: 100k value, 50k user side, $10 at $100k/BTC, giving backing 10k + native 40k.
    async fn seed_forwarded_fixture() -> (StableChannelManager, FakeLdkServer) {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(10.0), None,
            &fake as &dyn LdkServerCalls, 100_000.0,
        ).await;
        assert_eq!(mgr.stable_channels.len(), 1);
        assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);
        assert_eq!(mgr.stable_channels[0].native_sats, 40_000);
        (mgr, fake)
    }

    #[tokio::test]
    async fn handle_payment_forwarded_deducts_stable_when_spend_exceeds_native() {
        let (mut mgr, fake) = seed_forwarded_fixture().await;
        // Forward 45k out: 40k native + 5k stable. Post-forward user side = 5_000 (LSP 95_000).
        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX,
            100_000, 95_000_000, true,
        )];

        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.to_string(),
            Some("next-ucid-1".to_string()),
            "prev-chan-1".to_string(),
            "next-chan-1".to_string(),
            "prev-node-1".to_string(),
            "next-node-1".to_string(),
            45_000_000, // outbound_amount_forwarded_msat
            Some(0),    // fee_msat
            None,       // skimmed_fee_msat
            true,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        ).await;

        // 5_000 overflow sats * $100k / 1e8 = $5.00 deducted: $10 -> $5.
        let exp = mgr.stable_channels[0].expected_usd.0;
        assert!((exp - 5.0).abs() < 0.01, "expected_usd should drop to ~5.0, got {}", exp);
        // native_sats and native_channel_btc must agree after reconcile.
        assert_eq!(
            mgr.stable_channels[0].native_channel_btc.sats,
            mgr.stable_channels[0].native_sats,
            "native_channel_btc must match native_sats after a forward",
        );
    }

    #[tokio::test]
    async fn forwarded_overflow_uses_remote_capacity_not_commitment_fee_residual() {
        let mut mgr = make_manager();
        let uid = 189476124653200987495269098788434301048u128;
        // Exact production regression: the 151,958-sat funding output has 659 sats reserved for
        // the funder's commitment fee. After the forward, the remote user owns 67,595 sats and
        // the LSP owns 83,704; channel_value - LSP would incorrectly report 68,254 for the user.
        let mut channel = make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            151_958,
            83_704_000,
            true,
        );
        channel.inbound_capacity_msat = 67_595_000;
        let fake = FakeLdkServer::new(vec![channel]);
        seed_channel(
            &mut mgr,
            uid,
            COUNTERPARTY_HEX,
            CHANNEL_ID_HEX,
            46.4,
            70_433,
            4_740,
            75_173,
            65_877.7,
        );

        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.to_string(),
            Some("next-ucid-production-regression".to_string()),
            CHANNEL_ID_HEX.to_string(),
            "next-channel".to_string(),
            COUNTERPARTY_HEX.to_string(),
            "next-node".to_string(),
            7_578_000,
            Some(0),
            None,
            true,
            &fake as &dyn LdkServerCalls,
            66_000.96,
        )
        .await;

        let expected = 46.4 - (2_838.0 / 100_000_000.0 * 66_000.96);
        let sc = &mgr.stable_channels[0];
        assert!((sc.expected_usd.0 - expected).abs() < 1e-9);
        assert_eq!(sc.stable_receiver_btc.sats, 67_595);
    }

    #[tokio::test]
    async fn handle_payment_forwarded_covered_by_native_keeps_expected_usd() {
        let (mut mgr, fake) = seed_forwarded_fixture().await;
        // Forward 20k out, fully covered by the 40k native buffer. Post-forward user side = 30_000 (LSP 70_000).
        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX,
            100_000, 70_000_000, true,
        )];

        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.to_string(),
            Some("next-ucid-2".to_string()),
            "prev-chan-2".to_string(),
            "next-chan-2".to_string(),
            "prev-node-2".to_string(),
            "next-node-2".to_string(),
            20_000_000,
            Some(0),
            None,
            true,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        ).await;

        let exp = mgr.stable_channels[0].expected_usd.0;
        assert!((exp - 10.0).abs() < 0.01, "expected_usd must stay ~10.0, got {}", exp);
        // Native buffer shrank by the spend: 40_000 - 20_000 = 20_000.
        assert_eq!(mgr.stable_channels[0].native_sats, 20_000);
        // native_sats and native_channel_btc must agree after reconcile.
        assert_eq!(
            mgr.stable_channels[0].native_channel_btc.sats,
            mgr.stable_channels[0].native_sats,
            "native_channel_btc must match native_sats after a forward",
        );
    }

    #[tokio::test]
    async fn handle_payment_forwarded_untracked_channel_is_noop() {
        let mut mgr = make_manager();
        // Untracked channel: a forward on an unknown channel must not panic or invent a record.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.to_string(),
            None,
            "prev-chan-3".to_string(),
            "next-chan-3".to_string(),
            "prev-node-3".to_string(),
            "next-node-3".to_string(),
            45_000_000,
            Some(0),
            None,
            true,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        ).await;
        assert!(mgr.stable_channels.is_empty());
    }

    #[tokio::test]
    async fn forwarded_deduction_sends_sync() {
        let mut mgr = make_manager();
        // Post-forward channel snapshot: their = 5,000 sats (our 95k via outbound 95M msat).
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 95_000_000, true,
        )]);
        // expected $10 -> backing 10,000; native 40,000; receiver 50,000 at $100k.
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 10.0, 10_000, 40_000, 50_000, 100_000.0);

        // Forward 45,000 sats out: pre = 5,000 + 45,000 = 50,000, native 40,000, overflow 5,000 = $5.
        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.to_string(),
            Some("next-ucid-4".to_string()),
            "prev-chan-4".to_string(),
            "next-chan-4".to_string(),
            "prev-node-4".to_string(),
            "next-node-4".to_string(),
            45_000_000, // outbound_amount_forwarded_msat
            Some(0),    // fee_msat
            None,       // skimmed_fee_msat
            true,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;

        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "a SYNC should be sent after a stable deduction");
        assert_eq!(sends[0].amount_msat, 1);
        assert_eq!(
            sends[0].custom_tlvs[0].type_num,
            stable_channels::constants::STABLE_CHANNEL_TLV_TYPE
        );
    }

    // A $50 position on 50k backing plus `native_sats`, with the user side of the 100k channel already at `live_sats`.
    fn settled_forwards_fixture(native_sats: u64, live_sats: u64) -> (StableChannelManager, FakeLdkServer) {
        let mut mgr = make_manager();
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 50.0, 50_000, native_sats, 50_000 + native_sats, 100_000.0);
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, (100_000 - live_sats) * 1000, true,
        )]);
        (mgr, fake)
    }

    async fn forward_out(mgr: &mut StableChannelManager, fake: &FakeLdkServer, sats: u64) {
        forward_out_msat(mgr, fake, sats * 1000).await;
    }

    async fn forward_out_msat(mgr: &mut StableChannelManager, fake: &FakeLdkServer, msat: u64) {
        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.to_string(), Some("next-ucid".to_string()),
            CHANNEL_ID_HEX.to_string(), "next-channel".to_string(),
            COUNTERPARTY_HEX.to_string(), "next-node".to_string(),
            msat, Some(0), None, true, fake as &dyn LdkServerCalls, 100_000.0,
        ).await;
    }

    fn test_push(mgr: &StableChannelManager) -> std::sync::Arc<tokio::sync::Mutex<crate::push::PushService>> {
        std::sync::Arc::new(tokio::sync::Mutex::new(crate::push::PushService::new(
            &crate::config::PushConfig::default(), mgr.data_dir(),
        )))
    }

    fn assert_books(mgr: &StableChannelManager, expected_usd: f64, backing_sats: u64, native_sats: u64) {
        let sc = &mgr.stable_channels[0];
        assert!((sc.expected_usd.0 - expected_usd).abs() < 1e-9, "expected_usd {}", sc.expected_usd.0);
        assert_eq!((sc.backing_sats, sc.native_sats), (backing_sats, native_sats));
    }

    // SYNC keysends carry 1 msat, so anything larger is a stability payment.
    fn top_ups_sent(fake: &FakeLdkServer) -> usize {
        fake.sends.lock().unwrap().iter().filter(|send| send.amount_msat > 1).count()
    }

    #[tokio::test]
    async fn two_forwards_settled_before_the_first_event_are_both_deducted() {
        // Both 10,000-sat payments have settled, so the user side is 30,000 before either event is handled.
        let (mut mgr, fake) = settled_forwards_fixture(0, 30_000);

        forward_out(&mut mgr, &fake, 10_000).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty(), "books that still hold the other spend are not published");
        forward_out(&mut mgr, &fake, 10_000).await;
        assert_books(&mgr, 30.0, 30_000, 0);
        assert_book_sync(&fake, 30.0, 30_000);

        let saved = mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
        assert_eq!((saved.expected_usd, saved.backing_sats, saved.native_sats), (30.0, 30_000, 0));

        // With the cooldown out of the way a tick must find the books at par.
        mgr.stable_channels[0].last_stability_payment = 0;
        let push = test_push(&mgr);
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert_eq!(top_ups_sent(&fake), 0, "the LSP must not pay for a spend it has not deducted");
    }

    #[tokio::test]
    async fn tick_between_overlapping_forward_events_sends_no_top_up() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 30_000);
        let push = test_push(&mgr);

        forward_out(&mut mgr, &fake, 10_000).await;
        mgr.stable_channels[0].last_stability_payment = 0;
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert_eq!(top_ups_sent(&fake), 0, "the second spend is still unreconciled, not a shortfall to top up");

        forward_out(&mut mgr, &fake, 10_000).await;
        assert_books(&mgr, 30.0, 30_000, 0);
    }

    #[tokio::test]
    async fn late_second_forward_event_is_counted_exactly_once() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 30_000);
        let push = test_push(&mgr);

        forward_out(&mut mgr, &fake, 10_000).await;
        // The second event is delayed across several ticks, each past the cooldown. Whatever they do, its spend counts once.
        for _ in 0..3 {
            mgr.stable_channels[0].last_stability_payment = 0;
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        }
        forward_out(&mut mgr, &fake, 10_000).await;

        assert_eq!(top_ups_sent(&fake), 0);
        assert_books(&mgr, 30.0, 30_000, 0);
    }

    #[tokio::test]
    async fn sync_held_back_for_a_pending_htlc_is_sent_once_the_htlc_fails() {
        // One 10,000-sat forward has settled and a second 10,000-sat HTLC is still in flight.
        let (mut mgr, fake) = settled_forwards_fixture(0, 30_000);
        let push = test_push(&mgr);
        forward_out(&mut mgr, &fake, 10_000).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty());

        // The HTLC fails, so the live balance returns to the books and the next ticks publish them.
        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_000_000, true,
        )];
        for _ in 0..2 {
            mgr.reconcile_unless_hydrated(&fake as &dyn LdkServerCalls, 100_000.0).await;
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        }

        assert_books(&mgr, 40.0, 40_000, 0);
        assert_book_sync(&fake, 40.0, 40_000);
    }

    #[tokio::test]
    async fn overlapping_forwards_spend_native_before_stable() {
        // 5,000 native sats cover part of the 20,000 spent, so $15 comes out of the stable position.
        let (mut mgr, fake) = settled_forwards_fixture(5_000, 35_000);

        forward_out(&mut mgr, &fake, 10_000).await;
        forward_out(&mut mgr, &fake, 10_000).await;

        assert_books(&mgr, 35.0, 35_000, 0);
    }

    #[tokio::test]
    async fn forward_event_the_live_balance_does_not_show_deducts_nothing() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 40_000);
        forward_out(&mut mgr, &fake, 10_000).await;
        assert_books(&mgr, 40.0, 40_000, 0);

        // The books already match the live balance, so a repeat of the same event has nothing left to take.
        forward_out(&mut mgr, &fake, 10_000).await;
        assert_books(&mgr, 40.0, 40_000, 0);
    }

    #[tokio::test]
    async fn fractional_forward_is_charged_the_sat_the_live_balance_lost() {
        // A 10,000.5-sat spend takes 10,001 sats off the floored live balance, and the target follows it.
        let (mut mgr, fake) = settled_forwards_fixture(0, 39_999);
        let push = test_push(&mgr);

        forward_out_msat(&mut mgr, &fake, 10_000_500).await;
        let sends_after_forward = fake.sends.lock().unwrap().len();
        for _ in 0..3 {
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        }

        assert_books(&mgr, 39.999, 39_999, 0);
        assert_eq!(fake.sends.lock().unwrap().len(), sends_after_forward, "no later correction or SYNC");
    }

    #[tokio::test]
    async fn overlapping_fractional_forwards_leave_no_gap() {
        // Two 10,000.999-sat spends take 20,002 sats off the floored live balance before either event is handled.
        let (mut mgr, fake) = settled_forwards_fixture(0, 29_998);
        let push = test_push(&mgr);

        forward_out_msat(&mut mgr, &fake, 10_000_999).await;
        forward_out_msat(&mut mgr, &fake, 10_000_999).await;
        assert_books(&mgr, 29.998, 29_998, 0);
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "the final books are published once they match the live balance");

        // Nothing is left above the live balance, so a later price drop is topped up as usual.
        mgr.stable_channels[0].last_stability_payment = 0;
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 90_000.0).await;
        assert_eq!(top_ups_sent(&fake), 1);
    }

    #[tokio::test]
    async fn forward_fee_counts_as_part_of_the_spend() {
        // 9,990 sats forwarded plus a 10-sat fee left the user side, 10,000 in total.
        let (mut mgr, fake) = settled_forwards_fixture(0, 40_000);
        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.to_string(), Some("next-ucid".to_string()),
            CHANNEL_ID_HEX.to_string(), "next-channel".to_string(),
            COUNTERPARTY_HEX.to_string(), "next-node".to_string(),
            9_990_000, Some(10_000), None, true, &fake as &dyn LdkServerCalls, 100_000.0,
        ).await;
        assert_books(&mgr, 40.0, 40_000, 0);
    }

    fn set_user_side_sats(fake: &FakeLdkServer, sats: u64) {
        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, (100_000 - sats) * 1000, true,
        )];
    }

    /// What an older daemon left behind for a top-up it had sent: backing already raised, and the record needed to undo it.
    fn book_top_up_the_old_way(mgr: &mut StableChannelManager, backing_before: u64, backing_after: u64) {
        let (expected_usd, native_sats) = (mgr.stable_channels[0].expected_usd.0, mgr.stable_channels[0].native_sats);
        assert!(mgr.db.record_stability_settlement_with_rollback(
            "old-top-up", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, backing_before, backing_after, native_sats, expected_usd, 0,
            (backing_after - backing_before) * 1000, "lsp_to_user", COUNTERPARTY_HEX, None,
        ).unwrap());
        mgr.stable_channels[0].backing_sats = backing_after;
    }

    // $50 on 50,000 sats. At $80k an older daemon sent a 12,500-sat top-up and raised backing; the user forwards 10,000 sats before claiming it.
    async fn forward_before_claiming_top_up() -> (StableChannelManager, FakeLdkServer, std::sync::Arc<tokio::sync::Mutex<crate::push::PushService>>) {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        let push = test_push(&mgr);
        book_top_up_the_old_way(&mut mgr, 50_000, 62_500);
        assert_books(&mgr, 50.0, 62_500, 0);

        set_user_side_sats(&fake, 40_000);
        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.into(), Some("next-ucid".into()),
            CHANNEL_ID_HEX.into(), "next-channel".into(), COUNTERPARTY_HEX.into(),
            "next-peer".into(), 10_000_000, Some(0), None, true, &fake, 80_000.0,
        ).await;
        assert_books(&mgr, 42.0, 52_500, 0);
        (mgr, fake, push)
    }

    #[tokio::test]
    async fn old_style_top_up_that_fails_is_undone_and_resent_after_a_forwarded_spend() {
        let (mut mgr, fake, push) = forward_before_claiming_top_up().await;

        let rollback = mgr.handle_failed_stability_payment("old-top-up").expect("rollback metadata");
        assert!(rollback.applied, "the spend must not strand the failed top-up in backing");
        assert_books(&mgr, 42.0, 40_000, 0);

        // The books match the live balance again, so the shortfall at $80k is paid afresh, once, and the target is kept.
        for _ in 0..2 {
            mgr.stable_channels[0].last_stability_payment = 0;
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 80_000.0).await;
        }
        assert_eq!(top_ups_sent(&fake), 1);
        assert_books(&mgr, 42.0, 40_000, 0);
    }

    #[tokio::test]
    async fn old_style_top_up_claimed_after_a_forwarded_spend_is_not_paid_again() {
        let (mut mgr, fake, push) = forward_before_claiming_top_up().await;
        assert!(mgr.db.mark_settlement_succeeded("old-top-up", Some(12_500_000), None, Some("lsp_to_user")).unwrap());
        set_user_side_sats(&fake, 52_500);

        for _ in 0..2 {
            mgr.stable_channels[0].last_stability_payment = 0;
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 80_000.0).await;
        }
        assert_eq!(top_ups_sent(&fake), 0, "the top-up the older daemon sent already covers the need");
        assert_books(&mgr, 42.0, 52_500, 0);
    }

    #[tokio::test]
    async fn old_style_top_up_that_fails_is_undone_after_a_spend_from_native_sats() {
        // $10 on 10,000 backing with 40,000 native. At $80k an older daemon sent a 2,500-sat top-up, raised backing, and it stays unclaimed.
        let (mut mgr, fake) = seed_forwarded_fixture().await;
        book_top_up_the_old_way(&mut mgr, 10_000, 12_500);
        assert_books(&mgr, 10.0, 12_500, 40_000);

        // 20,000 native sats leave before the top-up fails.
        set_user_side_sats(&fake, 30_000);
        forward_out(&mut mgr, &fake, 20_000).await;
        assert_books(&mgr, 10.0, 12_500, 17_500);

        let rollback = mgr.handle_failed_stability_payment("old-top-up").expect("rollback metadata");
        assert!(rollback.applied);
        assert_books(&mgr, 10.0, 10_000, 17_500);
    }

    #[tokio::test]
    async fn payment_forwarded_audit_records_both_legs() {
        let (mut mgr, fake) = seed_forwarded_fixture().await;
        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX,
            100_000, 95_000_000, true,
        )];
        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.to_string(),
            Some("outbound-ucid".to_string()),
            "prev-chan-hex".to_string(),
            "next-chan-hex".to_string(),
            "prev-node-pubkey".to_string(),
            "next-node-pubkey".to_string(),
            45_000_000,
            Some(9),
            Some(7),
            true,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        ).await;
        let page = mgr
            .db
            .list_ledger_events(&stable_channels::ledger::LedgerQuery {
                identifier: Some("prev-chan-hex".into()),
                limit: 20,
                ..Default::default()
            })
            .unwrap();
        let data = page
            .events
            .iter()
            .find(|event| event.event_type == "PAYMENT_FORWARDED")
            .expect("PAYMENT_FORWARDED must be emitted");
        assert_eq!(data.detail["prev_user_channel_id"], USER_CHANNEL_ID_DECIMAL, "inbound leg must be recorded");
        assert_eq!(data.detail["next_user_channel_id"], "outbound-ucid", "outbound leg must be recorded");
        assert_eq!(data.detail["prev_node_id"], "prev-node-pubkey");
        assert_eq!(data.detail["next_node_id"], "next-node-pubkey");
        assert_eq!(data.detail["skimmed_fee_msat"], 7, "the JIT skim is kept for revenue");
    }

    #[tokio::test]
    async fn run_tick_skips_zero_target() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        // expected_usd defaulted to 0; tick must not attempt any send.
        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_string(),
            USER_CHANNEL_ID_HEX.to_string(),
            None,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        ).await;

        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(
                &crate::config::PushConfig::default(),
                mgr.data_dir(),
            ),
        ));
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_tick_skips_cooldown_active() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(10.0), None,
            &fake as &dyn LdkServerCalls, 100_000.0,
        ).await;
        // Pretend we just paid: bump last_stability_payment to "now".
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        mgr.stable_channels[0].last_stability_payment = now;

        // Force a large drift by swapping in a channel with no outbound capacity.
        let fake2 = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 0, true,
        )]);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(
                &crate::config::PushConfig::default(),
                mgr.data_dir(),
            ),
        ));
        mgr.run_tick(&fake2 as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert!(
            fake2.sends.lock().unwrap().is_empty(),
            "cooldown should suppress send"
        );
    }

    #[tokio::test]
    async fn run_tick_sends_when_connected_and_drift_exceeds_threshold() {
        let mut mgr = make_manager();
        // Channel exists, set expected_usd = 50.
        let fake_initial = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(50.0), None,
            &fake_initial as &dyn LdkServerCalls, 100_000.0,
        ).await;

        // Price drops 20% to 80_000 (receiver USD below 50), peer connected.
        let fake_drift = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(
                &crate::config::PushConfig::default(),
                mgr.data_dir(),
            ),
        ));

        mgr.run_tick(&fake_drift as &dyn LdkServerCalls, &push, 80_000.0).await;

        let sends = fake_drift.sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "expected one stability payment");
        assert_eq!(sends[0].node_id, COUNTERPARTY_HEX);
        assert!(sends[0].amount_msat > 0);
        assert_eq!(sends[0].custom_tlvs.len(), 2);
        assert_eq!(
            sends[0].custom_tlvs[0].type_num,
            stable_channels::constants::STABLE_CHANNEL_TLV_TYPE
        );
        assert_eq!(sends[0].custom_tlvs[0].value.as_ref(), [1u8]);
        assert_eq!(
            sends[0].custom_tlvs[1].type_num,
            stable_channels::constants::SIGNED_STABILITY_TLV_TYPE
        );
        let raw = std::str::from_utf8(sends[0].custom_tlvs[1].value.as_ref()).unwrap();
        let envelope = stable_channels::stable::parse_stability_signed_envelope(raw).unwrap();
        let payload =
            stable_channels::stable::parse_stability_payment_payload(&envelope.payload).unwrap();
        assert_eq!(payload.channel_id, CHANNEL_ID_HEX);
        assert_eq!(payload.amount_msat, sends[0].amount_msat);
        assert_eq!(
            payload.direction,
            stable_channels::stable::StabilityPaymentDirection::LspToUser
        );
        assert_eq!(payload.expected_usd, 50.0);
        assert_eq!(envelope.signature, "fake-sig");
        assert_eq!(
            fake_drift.sign_calls.lock().unwrap().as_slice(),
            [envelope.payload.as_bytes()]
        );
        assert_eq!(mgr.stable_channels[0].last_stability_payment, 0,
            "the record of the top-up on the way holds back a resend, not a cooldown");
        assert_eq!(mgr.stable_channels[0].backing_sats, 50_000, "backing moves when the top-up is claimed");
    }

    #[tokio::test]
    async fn wake_settlement_rechecks_all_channels_for_the_woken_peer() {
        let mut mgr = make_manager();
        const CHANNEL_TWO: &str =
            "aa634c603646c60b0df9f07c3011708652125915c80300a9bb8fb37c9c0de05b";
        const USER_CHANNEL_TWO: &str = "00000000000000000000000000000002";
        let fake_initial = FakeLdkServer::new(vec![
            make_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_HEX,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                true,
            ),
            make_channel(
                CHANNEL_TWO,
                USER_CHANNEL_TWO,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                true,
            ),
        ]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX,
            Some(50.0),
            None,
            &fake_initial as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;
        mgr.edit_stable_channel(
            CHANNEL_TWO,
            Some(50.0),
            None,
            &fake_initial as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;

        let fake_online = FakeLdkServer::new(vec![
            make_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_HEX,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                true,
            ),
            make_channel(
                CHANNEL_TWO,
                USER_CHANNEL_TWO,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                true,
            ),
        ]);
        mgr.run_tick_plan(
            &fake_online as &dyn LdkServerCalls,
            80_000.0,
            TickScope::WokenPeer(COUNTERPARTY_HEX),
        )
        .await;

        let sends = fake_online.sends.lock().unwrap();
        assert_eq!(sends.len(), 2, "the peer wake should settle both sibling channels");
        let channel_ids: Vec<_> = sends
            .iter()
            .map(|send| {
                let raw = std::str::from_utf8(send.custom_tlvs[1].value.as_ref()).unwrap();
                let envelope =
                    stable_channels::stable::parse_stability_signed_envelope(raw).unwrap();
                stable_channels::stable::parse_stability_payment_payload(&envelope.payload)
                    .unwrap()
                    .channel_id
            })
            .collect();
        assert!(channel_ids.contains(&CHANNEL_ID_HEX.to_string()));
        assert!(channel_ids.contains(&CHANNEL_TWO.to_string()));
    }

    #[tokio::test]
    async fn lsp_to_user_wake_rides_on_a_sibling_push_in_the_same_tick() {
        let mut mgr = make_manager();
        const CHANNEL_TWO: &str =
            "aa634c603646c60b0df9f07c3011708652125915c80300a9bb8fb37c9c0de05b";
        const USER_CHANNEL_TWO: &str = "00000000000000000000000000000002";
        let fake_initial = FakeLdkServer::new(vec![
            make_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_HEX,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                true,
            ),
            make_channel(
                CHANNEL_TWO,
                USER_CHANNEL_TWO,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                true,
            ),
        ]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX,
            Some(10.0),
            None,
            &fake_initial as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;
        mgr.edit_stable_channel(
            CHANNEL_TWO,
            Some(50.0),
            None,
            &fake_initial as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;
        // Make the second channel owe the user at the rising price while the first channel is
        // above par and therefore emits the sibling wake push first.
        mgr.stable_channels[1].backing_sats = 20_000;

        let fake_offline = FakeLdkServer::new(vec![
            make_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_HEX,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                false,
            ),
            make_channel(
                CHANNEL_TWO,
                USER_CHANNEL_TWO,
                COUNTERPARTY_HEX,
                100_000,
                50_000_000,
                false,
            ),
        ]);
        let sender = crate::push::testing::FakeSender::new(true);
        let push = crate::push::testing::service(sender.clone(), mgr.data_dir(), &[COUNTERPARTY_HEX]);

        let wakes = mgr
            .run_tick(
                &fake_offline as &dyn LdkServerCalls,
                &push,
                120_000.0,
            )
            .await;
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].channels.len(), 1);
        assert_eq!(wakes[0].channels[0].user_channel_id, 2);
        assert_eq!(wakes[0].channels[0].channel_id, CHANNEL_TWO);
        assert_eq!(sender.sent().len(), 1, "one push wakes the peer for both channels");
    }

    #[tokio::test]
    async fn sibling_wake_order_prefers_wallet_direction_before_lsp_poll() {
        let mut mgr = make_manager();
        const CHANNEL_TWO: &str =
            "aa634c603646c60b0df9f07c3011708652125915c80300a9bb8fb37c9c0de05b";
        const USER_CHANNEL_TWO: &str = "00000000000000000000000000000002";
        let fake_initial = FakeLdkServer::new(vec![
            make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, true),
            make_channel(CHANNEL_TWO, USER_CHANNEL_TWO, COUNTERPARTY_HEX, 100_000, 50_000_000, true),
        ]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(10.0), None, &fake_initial as &dyn LdkServerCalls, 100_000.0).await;
        mgr.edit_stable_channel(CHANNEL_TWO, Some(50.0), None, &fake_initial as &dyn LdkServerCalls, 100_000.0).await;
        mgr.stable_channels[1].backing_sats = 20_000;
        // Reverse the persisted order so lsp_to_user is encountered before user_to_lsp.
        mgr.stable_channels.swap(0, 1);

        let fake_offline = FakeLdkServer::new(vec![
            make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, false),
            make_channel(CHANNEL_TWO, USER_CHANNEL_TWO, COUNTERPARTY_HEX, 100_000, 50_000_000, false),
        ]);
        let sender = crate::push::testing::FakeSender::new(true);
        let push = crate::push::testing::service(sender.clone(), mgr.data_dir(), &[COUNTERPARTY_HEX]);

        let wakes = mgr.run_tick(&fake_offline as &dyn LdkServerCalls, &push, 120_000.0).await;
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].channels[0].channel_id, CHANNEL_TWO);
        assert_eq!(
            sender.sent(),
            vec![(COUNTERPARTY_HEX.to_string(), "user_to_lsp".to_string())],
            "wallet-driven sibling wake must not be hidden by lsp_to_user iteration order"
        );
        assert!(fake_offline.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn failed_send_keeps_the_top_up_on_the_way_without_a_cooldown() {
        let mut mgr = make_manager();
        let fake_initial = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(50.0), None,
            &fake_initial as &dyn LdkServerCalls, 100_000.0,
        ).await;
        let fake_drift = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )])
        .with_send_failure();
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(
                &crate::config::PushConfig::default(),
                mgr.data_dir(),
            ),
        ));

        mgr.run_tick(&fake_drift as &dyn LdkServerCalls, &push, 80_000.0).await;

        assert_eq!(
            mgr.stable_channels[0].last_stability_payment, 0,
            "failed send must not start cooldown"
        );
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1, "whether it left is asked of the node, so it is not paid again meanwhile");
    }

    #[tokio::test]
    async fn run_tick_pushes_when_offline_and_drift_exceeds_threshold() {
        let mut mgr = make_manager();
        let fake_initial = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(50.0), None,
            &fake_initial as &dyn LdkServerCalls, 100_000.0,
        ).await;

        // Peer disconnected: is_usable=false.
        let fake_offline = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, false,
        )]);
        let sender = crate::push::testing::FakeSender::new(true);
        let push = crate::push::testing::service(sender.clone(), mgr.data_dir(), &[COUNTERPARTY_HEX]);

        let wakes = mgr
            .run_tick(&fake_offline as &dyn LdkServerCalls, &push, 80_000.0)
            .await;

        assert_eq!(
            wakes,
            vec![crate::stability_tick::PeerWake {
                node_id: COUNTERPARTY_HEX.to_string(),
                direction: "lsp_to_user".to_string(),
                channels: vec![crate::stable_manager::WakeSettlementRequest {
                    user_channel_id: 1,
                    channel_id: CHANNEL_ID_HEX.to_string(),
                    counterparty: COUNTERPARTY_HEX.to_string(),
                }],
            }],
            "an accepted lsp_to_user push should start a reconnect watch"
        );
        let sends = fake_offline.sends.lock().unwrap();
        assert!(sends.is_empty(), "must not send when peer offline");
        assert_eq!(
            mgr.stable_channels[0].last_stability_payment, 0,
            "must not bump cooldown when only pushing"
        );
    }

    #[tokio::test]
    async fn run_tick_check_only_when_connected_and_user_above_par() {
        let mut mgr = make_manager();
        let fake0 = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        // expected_usd=50 at price 100k -> backing_sats = 50_000
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &fake0 as &dyn LdkServerCalls, 100_000.0).await;

        // Price RISES to 120k: stable_usd_value = 50_000/1e8*120k = $60 > $50 target -> user_to_lsp.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 120_000.0).await;
        assert!(fake.sends.lock().unwrap().is_empty(), "LSP must NOT send when user is above par (CHECK_ONLY)");
    }

    type TopUpFixture = (StableChannelManager, FakeLdkServer, std::sync::Arc<tokio::sync::Mutex<crate::push::PushService>>);

    /// A $50 channel whose price fell to $80k: the LSP has sent a 12,500-sat top-up the peer has not claimed.
    async fn top_up_in_flight() -> TopUpFixture {
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 80_000.0).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        (mgr, ldk, push)
    }

    /// make_channel takes the LSP's side of the 100,000-sat channel; the peer holds the rest.
    fn set_receiver_sats(ldk: &FakeLdkServer, their_sats: u64) {
        *ldk.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, (100_000 - their_sats) * 1000, true,
        )];
    }

    /// Sats of every stability top-up sent; SYNC and trade keysends carry a single TLV.
    fn top_up_sats_sent(ldk: &FakeLdkServer) -> Vec<u64> {
        ldk.sends.lock().unwrap().iter().filter(|send| send.custom_tlvs.len() == 2).map(|send| send.amount_msat / 1000).collect()
    }

    fn node_reports(ldk: &FakeLdkServer, payment_id: &str, status: PaymentStatus) {
        *ldk.payments.lock().unwrap() = vec![GrpcPayment {
            payment_id: payment_id.into(), amount_msat: Some(12_500_000), direction: 1, status: status as i32, ..Default::default()
        }];
    }

    /// Ticks with the cooldown cleared, so only the books and the in-flight record can hold a top-up back.
    async fn tick_past_cooldown(mgr: &mut StableChannelManager, ldk: &FakeLdkServer, push: &std::sync::Arc<tokio::sync::Mutex<crate::push::PushService>>, ticks: usize) {
        for _ in 0..ticks {
            mgr.stable_channels[0].last_stability_payment = 0;
            mgr.run_tick(ldk as &dyn LdkServerCalls, push, 80_000.0).await;
        }
    }

    #[tokio::test]
    async fn sent_top_up_leaves_the_books_alone_and_is_not_repeated() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        assert_channel_books(&mgr, 50.0, 50_000);

        // The phone sleeps before claiming; the node still reports the payment as pending.
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Pending);
        tick_past_cooldown(&mut mgr, &ldk, &push, 5).await;

        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "one top-up per need while it is on the way");
        assert_eq!(ldk.sends.lock().unwrap().len(), 1, "no SYNC either");
        assert!(mgr.spend_debounce.is_empty(), "an unclaimed top-up leaves no gap for the balance check to read as a spend");
    }

    #[tokio::test]
    async fn missed_spend_is_still_deducted_while_a_top_up_is_on_the_way() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Pending);
        // The user spent 10,000 sats ($8 at $80k) and no forwarded-payment event reported it.
        set_receiver_sats(&ldk, 40_000);
        tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
        assert_channel_books(&mgr, 42.0, 40_000);
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        assert_eq!(ldk.sends.lock().unwrap().len(), 2, "the corrected target is sent to the wallet");

        // The claim then lands on the corrected books: 52,500 sats at $80k is the $42 target.
        set_receiver_sats(&ldk, 52_500);
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        assert_channel_books(&mgr, 42.0, 52_500);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn spend_misread_while_the_node_could_not_be_asked_is_corrected_by_the_balance_check() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        // The top-up has landed, its event was missed, and the node cannot be asked when the user's 10,000-sat forward is handled.
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        set_receiver_sats(&ldk, 52_500);
        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.into(), Some("next-ucid".into()),
            CHANNEL_ID_HEX.into(), "next-channel".into(), COUNTERPARTY_HEX.into(),
            "next-peer".into(), 10_000_000, Some(0), None, true, &ldk, 80_000.0,
        ).await;
        assert!((mgr.stable_channels[0].expected_usd.0 - 50.0).abs() < 1e-6, "the forward was read as spare sats");

        // The node answers again: the claim is booked, the books then exceed the balance by the spend, and two ticks later it is deducted.
        ldk.payment_lookup_failures.store(0, Ordering::SeqCst);
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_channel_books(&mgr, 42.0, 52_500);
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn claimed_top_up_adds_exactly_the_sent_sats_once() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        assert_channel_books(&mgr, 50.0, 50_000);

        set_receiver_sats(&ldk, 62_500);
        // The event is delivered twice; the amount it carries is not what is booked.
        for _ in 0..2 {
            dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        }

        assert_channel_books(&mgr, 50.0, 62_500);
        assert_eq!(mgr.stable_channels[0].native_sats, 0);
        assert!(mgr.stable_channels[0].last_stability_payment > 0, "the cooldown counts from when the top-up was sent");
        // Claimed right after it was sent: a further drop inside the cooldown is not paid yet.
        mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 70_000.0).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_channel_books(&mgr, 50.0, 62_500);
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn top_up_claimed_long_after_it_was_sent_is_followed_up_in_the_same_pass() {
        // Both the regular tick and the pass run for a peer that just reconnected must send what is still owed.
        for scope in [TickScope::All, TickScope::WokenPeer(COUNTERPARTY_HEX)] {
            let (mut mgr, ldk, _push) = top_up_in_flight().await;
            // The phone slept for ten minutes with the top-up unclaimed while the price fell to $70k; it has now claimed it.
            save_test_connection(&mgr).execute("UPDATE settlement_payments SET recorded_at = recorded_at - 600", []).unwrap();
            node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
            set_receiver_sats(&ldk, 62_500);

            mgr.run_tick_plan(&ldk as &dyn LdkServerCalls, 70_000.0, scope).await;

            // $50 at $70k is 71,428 sats: the claim is booked, then the remaining 8,928 go out without waiting for a later wake.
            assert_channel_books(&mgr, 50.0, 62_500);
            assert_eq!(top_up_sats_sent(&ldk), [12_500, 8_928]);
        }
    }

    #[tokio::test]
    async fn failed_top_up_changes_nothing_and_the_next_tick_pays_again() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        assert_channel_books(&mgr, 50.0, 50_000);

        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", false).await;
        assert_channel_books(&mgr, 50.0, 50_000);

        // As on main, a failed top-up leaves no cooldown behind: there the rollback restores it (failed_outbound_stability_payment_restores_backing_and_cooldown).
        mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 80_000.0).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500, 12_500]);
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn forward_while_a_top_up_is_on_the_way() {
        for succeeded in [true, false] {
            let (mut mgr, ldk, push) = top_up_in_flight().await;
            // The user forwards 10,000 sats ($8 at $80k) out of the stable allocation.
            set_receiver_sats(&ldk, 40_000);
            mgr.handle_payment_forwarded(
                USER_CHANNEL_ID_DECIMAL.into(), Some("next-ucid".into()),
                CHANNEL_ID_HEX.into(), "next-channel".into(), COUNTERPARTY_HEX.into(),
                "next-peer".into(), 10_000_000, Some(0), None, true, &ldk, 80_000.0,
            ).await;
            assert_channel_books(&mgr, 42.0, 40_000);

            if succeeded {
                set_receiver_sats(&ldk, 52_500);
                dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
                // 52,500 sats at $80k is the $42 target: the one top-up covered the need.
                assert_channel_books(&mgr, 42.0, 52_500);
                tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
                assert_eq!(top_up_sats_sent(&ldk), [12_500], "succeeded={succeeded}");
            } else {
                dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", false).await;
                assert_channel_books(&mgr, 42.0, 40_000);
                tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
                assert_eq!(top_up_sats_sent(&ldk), [12_500, 12_500], "one fresh top-up for the same need");
            }
        }
    }

    #[tokio::test]
    async fn trade_while_a_top_up_is_on_the_way() {
        for succeeded in [true, false] {
            let (mut mgr, ldk, push) = top_up_in_flight().await;
            // The user sells $15 of stable: 18,750 sats at $80k leave the stable allocation.
            let trade = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 35.0, 80_000.0);
            handle_trade_with_valid_fee(&mut mgr, &trade, &ldk as &dyn LdkServerCalls, 80_000.0).await;
            assert_channel_books(&mgr, 35.0, 31_250);

            if succeeded {
                set_receiver_sats(&ldk, 62_500);
                dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
                // 43,750 sats at $80k is the $35 target.
                assert_channel_books(&mgr, 35.0, 43_750);
                tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
                assert_eq!(top_up_sats_sent(&ldk), [12_500], "succeeded={succeeded}");
            } else {
                dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", false).await;
                assert_channel_books(&mgr, 35.0, 31_250);
                tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
                assert_eq!(top_up_sats_sent(&ldk), [12_500, 12_500], "one fresh top-up for the same need");
            }
        }
    }

    #[tokio::test]
    async fn restart_with_a_top_up_on_the_way_asks_the_node_for_its_outcome() {
        for status in [PaymentStatus::Succeeded, PaymentStatus::Failed] {
            let (mgr, ldk, push) = top_up_in_flight().await;
            let data_dir = mgr.data_dir().to_path_buf();
            drop(mgr);
            let db = Arc::new(stable_channels::db::Database::open(&data_dir).unwrap());
            let mut mgr = StableChannelManager::new(db, data_dir);
            mgr.reconcile_from_grpc(&ldk, 80_000.0).await;
            assert_channel_books(&mgr, 50.0, 50_000);

            // The outcome message was missed: while the node says pending, nothing is sent again.
            node_reports(&ldk, "fake-payment-id", PaymentStatus::Pending);
            tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
            assert_eq!(top_up_sats_sent(&ldk), [12_500]);
            assert_channel_books(&mgr, 50.0, 50_000);

            node_reports(&ldk, "fake-payment-id", status);
            if status == PaymentStatus::Succeeded {
                set_receiver_sats(&ldk, 62_500);
                tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
                assert_channel_books(&mgr, 50.0, 62_500);
                assert_eq!(top_up_sats_sent(&ldk), [12_500]);
            } else {
                tick_past_cooldown(&mut mgr, &ldk, &push, 1).await;
                assert_channel_books(&mgr, 50.0, 50_000);
                assert_eq!(top_up_sats_sent(&ldk), [12_500, 12_500]);
            }
        }
    }

    #[tokio::test]
    async fn reconnect_history_pass_leaves_a_top_up_for_the_manager_to_book() {
        let (mut mgr, ldk, _push) = top_up_in_flight().await;
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);

        // The history pass has no access to the cached books, so it must not settle the top-up on its own.
        let db = mgr.db.clone();
        crate::backfill::reconcile_event_history(&ldk, &db, None).await;
        assert_eq!(db.stability_top_ups_in_flight().unwrap().len(), 1);
        assert_channel_books(&mgr, 50.0, 50_000);

        assert_eq!(mgr.resolve_top_ups_in_flight(&ldk).await, Some(std::collections::HashSet::new()));
        assert_channel_books(&mgr, 50.0, 62_500);
    }

    #[tokio::test]
    async fn channel_without_recorded_backing_is_topped_up_once() {
        let mut mgr = make_manager();
        // A legacy row: $38.54 target, no backing recorded, 39,543 sats held; equilibrium at $94,000 is 41,000.
        seed_channel(&mut mgr, USER_CHANNEL_ID_DECIMAL.parse().unwrap(), COUNTERPARTY_HEX, CHANNEL_ID_HEX, 38.54, 0, 39_543, 39_543, 94_000.0);
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 60_457_000, true,
        )]);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 94_000.0).await;
        assert_eq!(top_up_sats_sent(&ldk), [1_457]);
        // The sats already held are booked as backing before the top-up goes out.
        assert_channel_books(&mgr, 38.54, 39_543);
        assert_eq!(mgr.stable_channels[0].native_sats, 0);

        set_receiver_sats(&ldk, 41_000);
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        assert_channel_books(&mgr, 38.54, 41_000);
        for _ in 0..3 {
            mgr.stable_channels[0].last_stability_payment = 0;
            mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 94_000.0).await;
        }
        assert_eq!(top_up_sats_sent(&ldk), [1_457], "the balance held before the top-up must not be paid out again");
    }

    #[tokio::test]
    async fn claimed_top_up_without_a_channel_row_is_held_not_repaid() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        let conn = save_test_connection(&mgr);
        conn.execute("UPDATE channels SET user_channel_id = 'unreadable'", []).unwrap();
        set_receiver_sats(&ldk, 62_500);
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);

        stable_channels::audit::enable_test_capture();
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        assert_eq!(top_up_sats_sent(&ldk), [12_500], "a claim that could not be booked must not be paid again");
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
        assert_eq!(mgr.stable_channels[0].backing_sats, 50_000);
        assert_eq!(events.iter().filter(|(e, _)| e == "STABILITY_TOP_UP_BOOKING_FAILED").count(), 1);
        assert_daily_key(&events, "STABILITY_TOP_UP_BOOKING_FAILED");

        // The node says it was claimed, so a release may neither drop it nor book it by guesswork.
        for arrived in [false, true] {
            let outcome = release(&mut mgr, &ldk, "fake-payment-id", arrived, true).await;
            assert!(!outcome.ok, "arrived={arrived}");
        }
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
        assert_eq!(mgr.stable_channels[0].backing_sats, 50_000);

        // The row can be found again: the next tick books the claim.
        conn.execute("UPDATE channels SET user_channel_id = ?1", [USER_CHANNEL_ID_DECIMAL]).unwrap();
        tick_past_cooldown(&mut mgr, &ldk, &push, 1).await;
        assert_channel_books(&mgr, 50.0, 62_500);
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn claimed_top_up_finds_a_channel_row_keyed_in_legacy_hex() {
        let (mut mgr, ldk, _push) = top_up_in_flight().await;
        let uid: u128 = USER_CHANNEL_ID_DECIMAL.parse().unwrap();
        let conn = save_test_connection(&mgr);
        conn.execute("UPDATE channels SET user_channel_id = ?1", [format!("{uid:032x}")]).unwrap();

        set_receiver_sats(&ldk, 62_500);
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;

        assert_eq!(mgr.stable_channels[0].backing_sats, 62_500);
        let saved: i64 = conn.query_row("SELECT stable_sats FROM channels", [], |row| row.get(0)).unwrap();
        assert_eq!(saved, 62_500);
        assert!(mgr.db.stability_top_ups_in_flight().unwrap().is_empty());
    }

    #[tokio::test]
    async fn top_up_claimed_during_a_missed_event_is_booked_before_the_next_event() {
        let (mgr, ldk, _push) = top_up_in_flight().await;
        // The claim event was missed: the top-up has landed and the user has since forwarded 10,000 sats.
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
        set_receiver_sats(&ldk, 52_500);

        // The node cannot be asked at first; the event waits for it instead of reading the top-up as spare sats.
        ldk.payment_lookup_failures.store(1, Ordering::SeqCst);

        let shared = tokio::sync::Mutex::new(mgr);
        let mut mgr = StableChannelManager::lock_for_event_with_top_ups_resolved(&shared, &ldk).await;
        mgr.handle_payment_forwarded(
            USER_CHANNEL_ID_DECIMAL.into(), Some("next-ucid".into()),
            CHANNEL_ID_HEX.into(), "next-channel".into(), COUNTERPARTY_HEX.into(),
            "next-peer".into(), 10_000_000, Some(0), None, true, &ldk, 80_000.0,
        ).await;

        // The top-up is booked first, so the forward is charged to stable.
        assert_channel_books(&mgr, 42.0, 52_500);
    }

    #[tokio::test]
    async fn event_is_not_held_forever_when_the_node_cannot_be_asked() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mgr, ldk, _push) = top_up_in_flight().await;
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        let shared = tokio::sync::Mutex::new(mgr);

        stable_channels::audit::enable_test_capture();
        // Two events arrive while the lookup stays broken.
        for _ in 0..2 {
            let mgr = tokio::time::timeout(
                std::time::Duration::from_secs(TOP_UP_LOOKUP_ATTEMPTS as u64 + 2),
                StableChannelManager::lock_for_event_with_top_ups_resolved(&shared, &ldk),
            )
            .await
            .expect("events must keep flowing while one lookup is broken");
            assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1, "it stays on the way");
        }
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        // Handling an event without knowing the top-up's outcome can misstate that channel's books, so it is never silent.
        let alarms: Vec<_> = events.iter().filter(|(e, _)| e == "STABILITY_TOP_UP_LOOKUP_FAILED").collect();
        assert_eq!(alarms.len(), 1, "once per top-up");
        assert_eq!(alarms[0].1["payment_id"], "fake-payment-id");
        assert_eq!(alarms[0].1["user_channel_id"], USER_CHANNEL_ID_DECIMAL);
    }

    #[tokio::test]
    async fn unreadable_list_of_top_ups_makes_an_event_wait_and_is_reported_once() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, _push) = top_up_in_flight().await;
        save_test_connection(&mgr).execute(
            "INSERT INTO settlement_payments (payment_id, kind, user_channel_id, top_up_sats) VALUES ('unreadable', 'stability', '7', -1)",
            [],
        ).unwrap();

        stable_channels::audit::enable_test_capture();
        for _ in 0..2 {
            assert_eq!(mgr.resolve_top_ups_in_flight(&ldk).await, None);
            assert!(mgr.top_up_lookup_failed, "an event must not be handled at once when the top-ups on the way are unknown");
        }
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        // No top-up can be sent or booked for any channel while the list is unreadable, so it is never silent.
        let alarms: Vec<_> = events.iter().filter(|(e, _)| e == "STABILITY_TOP_UP_LOOKUP_FAILED").collect();
        assert_eq!(alarms.len(), 1, "once per episode");
        assert_eq!(alarms[0].1["reason"], "top_ups_unreadable");
    }

    #[tokio::test]
    async fn claim_that_cannot_be_written_holds_the_event_and_is_not_paid_again() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
        set_receiver_sats(&ldk, 62_500);
        let conn = save_test_connection(&mgr);
        conn.execute_batch(
            "CREATE TRIGGER reject_top_up_claim BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'STABILITY_PAYMENT_SETTLED'
             BEGIN SELECT RAISE(ABORT, 'forced claim failure'); END;",
        ).unwrap();

        // The live event reports the failed write, so the event loop reconciles before the next event instead of treating it as handled.
        assert_eq!(dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await, crate::event_loop::DispatchOutcome::Reconcile);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "a claim that could not be written must not be paid again");
        assert_channel_books(&mgr, 50.0, 50_000);

        // Before another event, the unbooked claim is retried like a failed lookup and then reported.
        stable_channels::audit::enable_test_capture();
        let shared = tokio::sync::Mutex::new(mgr);
        let mgr = StableChannelManager::lock_for_event_with_top_ups_resolved(&shared, &ldk).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(events.iter().filter(|(e, _)| e == "STABILITY_TOP_UP_LOOKUP_FAILED").count(), 1);
        drop(mgr);

        // Once the write works, the claim is booked.
        conn.execute_batch("DROP TRIGGER reject_top_up_claim").unwrap();
        let mgr = StableChannelManager::lock_for_event_with_top_ups_resolved(&shared, &ldk).await;
        assert_channel_books(&mgr, 50.0, 62_500);
    }

    #[tokio::test]
    async fn pending_splice_alone_does_not_hold_a_claim() {
        let (mut mgr, ldk, _push) = top_up_in_flight().await;
        let uid = mgr.stable_channels[0].user_channel_id;
        // A splice with no snapshot yet carries no saved books that could overwrite the claim.
        mgr.pending_splices.insert(uid, None);
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);

        assert_eq!(mgr.resolve_top_ups_in_flight(&ldk).await, Some(std::collections::HashSet::new()));
        assert_channel_books(&mgr, 50.0, 62_500);
    }

    #[tokio::test]
    async fn old_top_up_that_keeps_waiting_is_reported() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert!(mgr.db.record_stability_settlement_with_rollback(
            "old-top-up", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 50_000, 62_500, 0, 50.0, 0, 12_500_000, "lsp_to_user", COUNTERPARTY_HEX, None,
        ).unwrap());
        mgr.stable_channels[0].backing_sats = 62_500;
        let count = |events: &[(String, serde_json::Value)], name: &str| events.iter().filter(|(e, _)| e == name).count();

        // The node has no record of it: it can never resolve on its own, so the operator is told.
        stable_channels::audit::enable_test_capture();
        for _ in 0..2 {
            mgr.resolve_top_ups_in_flight(&ldk).await;
        }
        let events = stable_channels::audit::drain_test_capture();
        assert_eq!(count(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 1);

        // The node still reports it pending an hour later.
        node_reports(&ldk, "old-top-up", PaymentStatus::Pending);
        save_test_connection(&mgr).execute("UPDATE settlement_payments SET recorded_at = recorded_at - 7200", []).unwrap();
        for _ in 0..2 {
            mgr.resolve_top_ups_in_flight(&ldk).await;
        }
        let events = stable_channels::audit::drain_test_capture();
        assert_eq!(count(&events, "STABILITY_TOP_UP_DEFERRED_STILL_PENDING"), 1);

        // The node cannot be asked before an event: the event waits, then that too is reported.
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        let shared = tokio::sync::Mutex::new(mgr);
        let mgr = StableChannelManager::lock_for_event_with_top_ups_resolved(&shared, &ldk).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let alarms: Vec<_> = events.iter().filter(|(e, _)| e == "STABILITY_TOP_UP_LOOKUP_FAILED").collect();
        assert_eq!(alarms.len(), 1);
        assert_eq!(alarms[0].1["payment_id"], "old-top-up");
        assert_daily_key(&events, "STABILITY_TOP_UP_LOOKUP_FAILED");
        assert_eq!(mgr.db.legacy_stability_payments_pending().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn full_exit_is_refused_while_a_top_up_is_on_the_way() {
        let (mut mgr, ldk, _push) = top_up_in_flight().await;
        // The price is back at $100k, so nothing looks owed; but the top-up is still on its way.
        let exit = || correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 0.0, 100_000.0);
        handle_trade_with_valid_fee(&mut mgr, &exit(), &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert_channel_books(&mgr, 50.0, 50_000);

        // Once it has an outcome the exit goes through.
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", false).await;
        handle_trade_with_valid_fee(&mut mgr, &exit(), &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert_channel_books(&mgr, 0.0, 0);
    }

    #[tokio::test]
    async fn correlated_full_exit_is_refused_while_a_top_up_is_on_the_way() {
        let trade_id = "7".repeat(64);
        let payment_id = "8".repeat(64);
        let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 50_000);
        manager.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 0, None).unwrap();
        assert!(manager.db.record_stability_top_up_in_flight(
            "top-up", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 12_500, 50.0, 50_000, 0, 12_500_000, "lsp_to_user", COUNTERPARTY_HEX,
        ).unwrap());
        let envelope = correlated_trade_envelope_at(&trade_id, 0.0, Some(100_000.0), test_unix_now());
        assert_eq!(
            correlated_rejection_reason(
                &mut manager, &fake, &envelope, &payment_id,
                expected_trade_fee_msat(50.0, 0.0, 100_000.0).unwrap(), 100_000.0,
            )
            .await,
            TradeRejectionReason::SettlementRequired
        );
    }

    #[tokio::test]
    async fn top_up_pending_for_a_long_time_is_reported_once() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Pending);
        let still_pending = |events: &[(String, serde_json::Value)]| {
            events.iter().filter(|(e, _)| e == "STABILITY_TOP_UP_DEFERRED_STILL_PENDING").count()
        };

        stable_channels::audit::enable_test_capture();
        tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
        assert_eq!(still_pending(&stable_channels::audit::drain_test_capture()), 0, "a fresh top-up is not an alarm");

        save_test_connection(&mgr)
            .execute("UPDATE settlement_payments SET recorded_at = recorded_at - 7200", [])
            .unwrap();
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        assert_eq!(still_pending(&events), 1);
        assert_daily_key(&events, "STABILITY_TOP_UP_DEFERRED_STILL_PENDING");
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "it keeps waiting");
    }

    #[tokio::test]
    async fn top_up_whose_outcome_cannot_be_looked_up_keeps_waiting() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn no_top_up_is_sent_while_the_top_ups_on_the_way_cannot_be_read() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        // A row for another channel that cannot be read makes the whole list unreadable.
        let conn = save_test_connection(&mgr);
        conn.execute(
            "INSERT INTO settlement_payments (payment_id, kind, user_channel_id, top_up_sats) VALUES ('unreadable', 'stability', '7', -1)",
            [],
        ).unwrap();

        mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 80_000.0).await;
        assert!(top_up_sats_sent(&ldk).is_empty(), "without the list nothing proves this drift is not already being paid");

        conn.execute("DELETE FROM settlement_payments WHERE payment_id = 'unreadable'", []).unwrap();
        mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 80_000.0).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    /// A $50 channel set at $100k, on a node that handles keysends as LDK Node does, before any tick at $80k.
    async fn drift_on_ldk_node() -> TopUpFixture {
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )])
        .like_ldk_node();
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        (mgr, ldk, push)
    }

    /// The id LDK Node gives a sent keysend: the SHA-256 of its preimage.
    fn id_of_send(ldk: &FakeLdkServer, index: usize) -> String {
        use bitcoin_hashes::{sha256, Hash};
        let preimage = ldk.sends.lock().unwrap()[index].preimage.clone().expect("a top-up carries its own preimage");
        sha256::Hash::hash(&hex::decode(preimage).unwrap()).to_string()
    }

    fn stability_outcome(mgr: &StableChannelManager, payment_id: &str) -> String {
        save_test_connection(mgr)
            .query_row("SELECT outcome FROM settlement_payments WHERE payment_id = ?1", [payment_id], |row| row.get(0))
            .unwrap()
    }

    #[tokio::test]
    async fn top_up_that_cannot_be_recorded_is_not_sent() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = drift_on_ldk_node().await;
        let conn = save_test_connection(&mgr);
        conn.execute_batch(
            "CREATE TRIGGER reject_top_up_record BEFORE INSERT ON settlement_payments
             BEGIN SELECT RAISE(ABORT, 'forced record failure'); END;",
        ).unwrap();

        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(ldk.send_calls.load(Ordering::SeqCst), 0, "a top-up with no record could be paid again on every tick, so it is not paid at all");

        conn.execute_batch("DROP TRIGGER reject_top_up_record").unwrap();
        tick_past_cooldown(&mut mgr, &ldk, &push, 1).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap()[0].payment_id, id_of_send(&ldk, 0), "recorded under the id the node gives it");
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn top_up_whose_answer_is_lost_is_not_paid_twice() {
        let (mut mgr, ldk, push) = drift_on_ldk_node().await;
        ldk.sends_unanswered.store(1, Ordering::SeqCst);

        tick_past_cooldown(&mut mgr, &ldk, &push, 4).await;
        assert_eq!(ldk.send_calls.load(Ordering::SeqCst), 1, "the node has the payment, so it is neither sent again nor replaced");
        let in_flight = mgr.db.stability_top_ups_in_flight().unwrap();
        assert_eq!(in_flight.len(), 1);
        assert_eq!(in_flight[0].payment_id, id_of_send(&ldk, 0));
        assert_channel_books(&mgr, 50.0, 50_000);

        set_receiver_sats(&ldk, 62_500);
        dispatch_sync_outcome(&mut mgr, &ldk, &in_flight[0].payment_id, true).await;
        assert_channel_books(&mgr, 50.0, 62_500);
        tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn top_up_the_node_refused_is_followed_by_a_new_one() {
        let (mut mgr, ldk, push) = drift_on_ldk_node().await;
        ldk.sends_refused.store(1, Ordering::SeqCst);

        tick_past_cooldown(&mut mgr, &ldk, &push, 1).await;
        assert!(top_up_sats_sent(&ldk).is_empty());
        let refused = mgr.db.stability_top_ups_in_flight().unwrap()[0].payment_id.clone();

        tick_past_cooldown(&mut mgr, &ldk, &push, 1).await;
        assert_eq!(stability_outcome(&mgr, &refused), "failed");
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "the node reports the first one failed, so the same tick pays a new one");
        assert_ne!(id_of_send(&ldk, 0), refused, "a new payment, not the refused one again");
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn top_up_the_node_sent_but_could_not_store_is_never_paid_again() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = drift_on_ldk_node().await;
        ldk.sends_unrecorded.store(1, Ordering::SeqCst);
        stable_channels::audit::enable_test_capture();

        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        age_stability_payments(&mgr, STABILITY_TOP_UP_STALE_SECS + 60);
        tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        assert_eq!(ldk.send_calls.load(Ordering::SeqCst), 1);
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "it went out, so nothing is paid in its place");
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 1, "with no record at the node, an operator decides");
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn top_up_lost_before_the_node_waits_for_an_operator() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = drift_on_ldk_node().await;
        ldk.sends_lost.store(1, Ordering::SeqCst);
        stable_channels::audit::enable_test_capture();

        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        let lost = mgr.db.stability_top_ups_in_flight().unwrap();
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(lost.len(), 1);
        assert_eq!(ldk.send_calls.load(Ordering::SeqCst), 1, "no answer cannot show the send did not go out, so it is not sent again");
        assert!(top_up_sats_sent(&ldk).is_empty());
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 1);

        // Once it is too old to be in flight, the operator releases it as not arrived and the next tick pays what is owed.
        age_stability_payments(&mgr, TOP_UP_MAX_IN_FLIGHT_SECS + 60);
        let outcome = release(&mut mgr, &ldk, &lost[0].payment_id, false, true).await;
        assert!(outcome.ok, "{}", outcome.status);
        tick_past_cooldown(&mut mgr, &ldk, &push, 1).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        assert_ne!(id_of_send(&ldk, 0), lost[0].payment_id);
    }

    #[tokio::test]
    async fn note_edit_leaves_the_books_alone() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        // The price has moved and a top-up is on the way; a note says nothing about either.
        let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, None, Some("vip".into()), &ldk as &dyn LdkServerCalls, 80_000.0).await;
        assert!(edit.ok, "{}", edit.status);
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(mgr.stable_channels[0].note.as_deref(), Some("vip"));

        set_receiver_sats(&ldk, 62_500);
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        assert_channel_books(&mgr, 50.0, 62_500);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn target_edit_is_refused_while_a_top_up_is_on_the_way() {
        let (mut mgr, ldk, _push) = top_up_in_flight().await;
        let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(45.0), None, &ldk as &dyn LdkServerCalls, 80_000.0).await;
        assert!(!edit.ok, "an edit would re-anchor backing as if the top-up had already arrived");
        assert_channel_books(&mgr, 50.0, 50_000);

        // Once the top-up has an outcome the edit goes through.
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", false).await;
        let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(38.0), None, &ldk as &dyn LdkServerCalls, 80_000.0).await;
        assert!(edit.ok, "{}", edit.status);
        assert_channel_books(&mgr, 38.0, 47_500);
    }

    #[tokio::test]
    async fn target_edit_is_refused_without_a_price() {
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;

        let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(40.0), None, &ldk as &dyn LdkServerCalls, 0.0).await;
        assert!(!edit.ok, "without a price the target cannot be turned into backing");
        assert_channel_books(&mgr, 50.0, 50_000);

        let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, None, Some("vip".into()), &ldk as &dyn LdkServerCalls, 0.0).await;
        assert!(edit.ok, "{}", edit.status);
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn claimed_top_up_waits_for_a_correction_that_is_still_unsaved() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        let uid = mgr.stable_channels[0].user_channel_id;
        // A correction computed before the claim is still waiting to be saved; saving it later replaces the whole books.
        mgr.pending_book_updates.insert(uid, PendingBookUpdate {
            channel_id: CHANNEL_ID_HEX.to_owned(),
            proposed: mgr.stable_channels[0].clone(),
            context: "test",
            audits: Vec::new(),
            needs_sync: false,
        });
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
        set_receiver_sats(&ldk, 62_500);

        // The cold-price tick resolves top-ups without first finishing corrections.
        assert_eq!(mgr.resolve_top_ups_in_flight(&ldk).await, Some(std::collections::HashSet::from([uid])));
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1, "booking now would be overwritten by the correction");

        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert!(mgr.pending_book_updates.is_empty());
        assert_channel_books(&mgr, 50.0, 62_500);
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "the claim must survive the correction, or the same need is paid again");
    }

    #[tokio::test]
    async fn legacy_rollback_waits_for_a_correction_that_is_still_unsaved() {
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert!(mgr.db.record_stability_settlement_with_rollback(
            "old-top-up", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 50_000, 62_500, 0, 50.0, 0, 12_500_000, "lsp_to_user", COUNTERPARTY_HEX, None,
        ).unwrap());
        mgr.stable_channels[0].backing_sats = 62_500;
        let uid = mgr.stable_channels[0].user_channel_id;
        mgr.pending_book_updates.insert(uid, PendingBookUpdate {
            channel_id: CHANNEL_ID_HEX.to_owned(),
            proposed: mgr.stable_channels[0].clone(),
            context: "test",
            audits: Vec::new(),
            needs_sync: false,
        });
        node_reports(&ldk, "old-top-up", PaymentStatus::Failed);

        mgr.resolve_top_ups_in_flight(&ldk).await;
        assert_eq!(mgr.db.legacy_stability_payments_pending().unwrap().len(), 1, "a rollback now would be overwritten by the correction");
        assert_channel_books(&mgr, 50.0, 62_500);

        mgr.pending_book_updates.clear();
        mgr.resolve_top_ups_in_flight(&ldk).await;
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn top_up_booked_before_the_upgrade_recovers_a_missed_outcome() {
        for status in [PaymentStatus::Failed, PaymentStatus::Succeeded] {
            let mut mgr = make_manager();
            let ldk = FakeLdkServer::new(vec![make_channel(
                CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
            )]);
            mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
            let push = std::sync::Arc::new(tokio::sync::Mutex::new(
                crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
            ));
            // An older daemon raised backing to 62,500 at send time; its outcome event was then missed.
            assert!(mgr.db.record_stability_settlement_with_rollback(
                "old-top-up", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 50_000, 62_500, 0, 50.0, 0, 12_500_000, "lsp_to_user", COUNTERPARTY_HEX, None,
            ).unwrap());
            mgr.stable_channels[0].backing_sats = 62_500;
            node_reports(&ldk, "old-top-up", status);
            if status == PaymentStatus::Succeeded {
                set_receiver_sats(&ldk, 62_500);
            }

            mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, 80_000.0).await;

            assert!(mgr.db.legacy_stability_payments_pending().unwrap().is_empty(), "{status:?}: the row must not stay pending forever");
            if status == PaymentStatus::Failed {
                // Rolled back the old way; the same tick then sends a fresh top-up.
                assert_channel_books(&mgr, 50.0, 50_000);
                assert_eq!(top_up_sats_sent(&ldk), [12_500]);
            } else {
                assert_channel_books(&mgr, 50.0, 62_500);
                assert!(top_up_sats_sent(&ldk).is_empty());
                let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(45.0), None, &ldk as &dyn LdkServerCalls, 80_000.0).await;
                assert!(edit.ok, "{}", edit.status);
            }
        }
    }

    #[tokio::test]
    async fn top_up_the_node_does_not_know_waits_for_a_release_and_is_reported_each_day() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        let unknown = |events: &[(String, serde_json::Value)]| {
            events.iter().filter(|(e, _)| e == "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN").count()
        };
        stable_channels::audit::enable_test_capture();
        tick_past_cooldown(&mut mgr, &ldk, &push, 4).await;
        assert_eq!(unknown(&stable_channels::audit::drain_test_capture()), 1, "one report a day, not one a tick");

        // A day later nothing has changed, so it is reported again.
        for raised_at in mgr.top_up_alarms.values_mut() {
            *raised_at -= STABILITY_TOP_UP_ALARM_REPEAT_SECS;
        }
        tick_past_cooldown(&mut mgr, &ldk, &push, 4).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(unknown(&events), 1);
        assert_daily_key(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN");

        assert_eq!(top_up_sats_sent(&ldk), [12_500], "an unknown outcome is never treated as a failure");
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1, "only a release ends the wait");
    }

    /// Make every recorded stability payment older by this many seconds.
    fn age_stability_payments(mgr: &StableChannelManager, secs: i64) {
        save_test_connection(mgr).execute("UPDATE settlement_payments SET recorded_at = recorded_at - ?1", [secs]).unwrap();
    }

    /// The top-up of `top_up_in_flight`, sent long enough ago that it can no longer be in flight.
    async fn top_up_too_old_to_be_in_flight() -> TopUpFixture {
        let (mgr, ldk, push) = top_up_in_flight().await;
        age_stability_payments(&mgr, TOP_UP_MAX_IN_FLIGHT_SECS + 60);
        (mgr, ldk, push)
    }

    async fn release(mgr: &mut StableChannelManager, ldk: &FakeLdkServer, payment_id: &str, arrived: bool, acknowledged: bool) -> ReleaseOutcome {
        mgr.release_stability_payment(payment_id, arrived, acknowledged, ldk as &dyn LdkServerCalls, 80_000.0).await
    }

    fn count_events(events: &[(String, serde_json::Value)], name: &str) -> usize {
        events.iter().filter(|(e, _)| e == name).count()
    }

    /// The alarm's record key must name the day, so the next day's repeat is not dropped as a duplicate.
    fn assert_daily_key(events: &[(String, serde_json::Value)], name: &str) {
        let key = dedup_key(events, name);
        let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
        assert!(key.ends_with(&format!(":{day}")), "{name}: {key}");
    }

    fn dedup_key(events: &[(String, serde_json::Value)], name: &str) -> String {
        events.iter().find(|(e, _)| e == name).unwrap_or_else(|| panic!("{name} was not raised")).1["dedup_key"].as_str().unwrap().to_owned()
    }

    #[tokio::test]
    async fn release_shows_the_figures_and_does_nothing_until_it_is_confirmed() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_too_old_to_be_in_flight().await;
        stable_channels::audit::enable_test_capture();
        for (their_sats, arrived, expected) in [
            (50_000, true, "leaves backing 12500 sats above what the channel holds"),
            (50_000, false, "If it did arrive and the user has spent since"),
            (62_500, true, "Counting it as arrived adds it to backing"),
            (62_500, false, "holds enough for it to have arrived"),
        ] {
            set_receiver_sats(&ldk, their_sats);
            let outcome = release(&mut mgr, &ldk, "fake-payment-id", arrived, false).await;
            assert!(!outcome.ok && outcome.needs_acknowledgement, "{}", outcome.status);
            for figure in ["The node has no record of this payment".to_owned(), their_sats.to_string(), "with 0 sats in neither side's balance".to_owned(), "50000 sats of backing".to_owned(), "12500 sats of this payment are not in the books yet".to_owned(), expected.to_owned()] {
                assert!(outcome.status.contains(&figure), "{figure:?} missing from: {}", outcome.status);
            }
            assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
            assert_channel_books(&mgr, 50.0, 50_000);
        }
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_RELEASED"), 0);
        set_receiver_sats(&ldk, 50_000);
        tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn top_up_released_as_not_arrived_is_paid_again_once() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_too_old_to_be_in_flight().await;
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "the node has no record of it, so it waits");

        stable_channels::audit::enable_test_capture();
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", false, true).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(outcome.ok && !outcome.needs_acknowledgement, "{}", outcome.status);
        let released: Vec<_> = events.iter().filter(|(e, _)| e == "STABILITY_TOP_UP_RELEASED").collect();
        assert_eq!(released.len(), 1);
        assert_eq!(released[0].1["decision"], "not_arrived");
        assert_eq!(released[0].1["node_answer"], "no_record");
        assert_eq!(count_events(&events, "STABILITY_PAYMENT_FAILED"), 0, "the node never reported a failure");
        assert_channel_books(&mgr, 50.0, 50_000);
        assert!(mgr.db.stability_top_ups_in_flight().unwrap().is_empty());
        for arrived in [false, true] {
            let again = release(&mut mgr, &ldk, "fake-payment-id", arrived, true).await;
            assert!(!again.ok, "a released payment cannot be released again");
        }
        assert_channel_books(&mgr, 50.0, 50_000);

        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500, 12_500], "what is still owed is paid once more, and only once");
    }

    #[tokio::test]
    async fn released_top_up_the_node_reports_claimed_after_all_is_still_booked_once() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_too_old_to_be_in_flight().await;
        assert!(release(&mut mgr, &ldk, "fake-payment-id", false, true).await.ok);
        tick_past_cooldown(&mut mgr, &ldk, &push, 1).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500, 12_500]);

        // Against every expectation the node reports the first payment claimed, and the second one lands as well.
        set_receiver_sats(&ldk, 75_000);
        stable_channels::audit::enable_test_capture();
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        assert_channel_books(&mgr, 50.0, 62_500);
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id-2", true).await;
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        assert_channel_books(&mgr, 50.0, 75_000);
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_RELEASE_CONFLICT"), 1, "the double payment must be on record");
        assert!(dedup_key(&events, "STABILITY_TOP_UP_RELEASE_CONFLICT").ends_with(":fake-payment-id"));
        assert_eq!(top_up_sats_sent(&ldk), [12_500, 12_500], "every sat that reached the user is in the books, so nothing more is owed");
    }

    #[tokio::test]
    async fn payment_that_could_still_be_in_flight_is_not_released_as_not_arrived() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        // The node has lost its record, but the wallet is asleep with the payment still in the channel: 12,500 sats are in neither balance.
        *ldk.channels.lock().unwrap() = vec![GrpcChannel {
            inbound_capacity_msat: 50_000_000,
            outbound_capacity_msat: 37_500_000,
            ..make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 37_500_000, true)
        }];
        assert_eq!(TOP_UP_MAX_IN_FLIGHT_SECS, 14 * 86_400, "a shorter wait could release a payment that is still in the channel");
        for (aged_secs, acknowledged, days_left) in [(0, false, 14), (0, true, 14), (TOP_UP_MAX_IN_FLIGHT_SECS - 3600, true, 1)] {
            age_stability_payments(&mgr, aged_secs);
            let outcome = release(&mut mgr, &ldk, "fake-payment-id", false, acknowledged).await;
            assert!(!outcome.ok && !outcome.needs_acknowledgement && outcome.status.contains("may still be in flight"), "{}", outcome.status);
            assert!(outcome.status.contains(&format!("in about {days_left} day(s)")), "{}", outcome.status);
        }
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "nothing is sent in its place while it can still land");

        // "Arrived" is open at any time, and its figures show the sats that are in neither balance.
        let preview = release(&mut mgr, &ldk, "fake-payment-id", true, false).await;
        assert!(preview.needs_acknowledgement && preview.status.contains("with 12500 sats in neither side's balance"), "{}", preview.status);

        // Past the longest a payment can stay in flight, the answer is the operator's.
        age_stability_payments(&mgr, 2 * 3600);
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", false, true).await;
        assert!(outcome.ok, "{}", outcome.status);
    }

    #[tokio::test]
    async fn top_up_released_as_arrived_is_booked_once_and_not_paid_again() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        set_receiver_sats(&ldk, 62_500);
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", true, true).await;
        assert!(outcome.ok, "{}", outcome.status);
        assert_channel_books(&mgr, 50.0, 62_500);
        assert!(!release(&mut mgr, &ldk, "fake-payment-id", true, true).await.ok);
        assert!(!release(&mut mgr, &ldk, "fake-payment-id", false, true).await.ok);
        assert_channel_books(&mgr, 50.0, 62_500);

        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        assert_channel_books(&mgr, 50.0, 62_500);

        // The node reports it failed after all: the books may have moved on, so it is recorded and left to the operator.
        stable_channels::audit::enable_test_capture();
        for _ in 0..2 {
            dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", false).await;
        }
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(count_events(&events, "STABILITY_TOP_UP_FAILED_AFTER_BOOKING") >= 1);
        assert!(dedup_key(&events, "STABILITY_TOP_UP_FAILED_AFTER_BOOKING").ends_with(":fake-payment-id"));
        assert_channel_books(&mgr, 50.0, 62_500);
    }

    #[tokio::test]
    async fn top_up_that_arrived_and_was_then_spent_from_can_still_be_counted_as_arrived() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        // The 12,500 landed and the user then spent 10,000 of it, unseen: 52,500 is below backing plus the top-up.
        set_receiver_sats(&ldk, 52_500);
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", true, false).await;
        assert!(outcome.needs_acknowledgement && outcome.status.contains("10000 sats above"), "{}", outcome.status);
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", true, true).await;
        assert!(outcome.ok, "{}", outcome.status);
        assert_channel_books(&mgr, 50.0, 62_500);

        // The balance check then charges the spend, and nothing is paid a second time.
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_channel_books(&mgr, 42.0, 52_500);
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    /// The wallet pays `sats` back to the LSP as a signed stability payment at `price`, leaving `their_sats_after` on its side of the channel.
    async fn wallet_pays_back(mgr: &mut StableChannelManager, ldk: &FakeLdkServer, tag: &str, sats: u64, their_sats_after: u64, price: f64) {
        set_receiver_sats(ldk, their_sats_after);
        let record = signed_stability_record(
            &tag.repeat(32), CHANNEL_ID_HEX, sats * 1000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp, 50.0,
        );
        mgr.handle_payment_received(
            vec![stability_marker(), record], Some(format!("pay-back-{tag}")), Some(sats * 1000),
            ldk as &dyn LdkServerCalls, price,
        ).await;
    }

    async fn ticks_at(mgr: &mut StableChannelManager, ldk: &FakeLdkServer, push: &std::sync::Arc<tokio::sync::Mutex<crate::push::PushService>>, price: f64, ticks: usize) {
        for _ in 0..ticks {
            mgr.stable_channels[0].last_stability_payment = 0;
            mgr.run_tick(ldk as &dyn LdkServerCalls, push, price).await;
        }
    }

    #[tokio::test]
    async fn pay_back_handled_before_an_arrived_top_up_is_booked_is_not_charged_as_a_spend() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // The top-up landed (62,500 on the user's side) but its claim was missed and the node could not be asked when the wallet's pay-back arrived.
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
        stable_channels::audit::enable_test_capture();
        // The price is back at $100k, so the wallet returns the whole 12,500; the books, still without the top-up, have nothing to give up.
        wallet_pays_back(&mut mgr, &ldk, "c1", 12_500, 50_000, 100_000.0).await;
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap()[0].offset_sats, 12_500);
        // A replay of the same payment takes nothing more off the top-up.
        wallet_pays_back(&mut mgr, &ldk, "c1", 12_500, 50_000, 100_000.0).await;
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap()[0].offset_sats, 12_500);

        // The node answers on the next tick: the top-up is settled, and nothing of it is left to book.
        ticks_at(&mut mgr, &ldk, &push, 100_000.0, 4).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(mgr.db.stability_top_ups_in_flight().unwrap().is_empty());
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(count_events(&events, "BACKSTOP_STABLE_DEDUCTED"), 0, "sats the wallet paid back are not a spend");
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn pay_back_of_part_of_an_unbooked_top_up_leaves_the_rest_to_be_booked() {
        // The node lost its record of a top-up that landed; at $90k the wallet returns 6,944 of its 12,500.
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        wallet_pays_back(&mut mgr, &ldk, "b1", 6_944, 55_556, 90_000.0).await;
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap()[0].offset_sats, 6_944);

        // The operator counts it as arrived: only the 5,556 sats still in the channel are booked.
        let preview = release(&mut mgr, &ldk, "fake-payment-id", true, false).await;
        assert!(preview.needs_acknowledgement && preview.status.contains("5556 sats of this payment are not in the books yet") && preview.status.contains("adds it to backing"), "{}", preview.status);
        assert!(release(&mut mgr, &ldk, "fake-payment-id", true, true).await.ok);
        assert_channel_books(&mgr, 50.0, 55_556);
        ticks_at(&mut mgr, &ldk, &push, 90_000.0, 3).await;
        assert_channel_books(&mgr, 50.0, 55_556);
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn only_the_part_of_a_pay_back_that_backing_did_not_give_up_comes_off_the_top_up() {
        // At $125k the books are 10,000 sats above par even without the unbooked top-up, so they give up 10,000 of the wallet's 12,000.
        for signed in [true, false] {
            let (mut mgr, ldk, push) = top_up_in_flight().await;
            set_receiver_sats(&ldk, 62_500);
            ticks_at(&mut mgr, &ldk, &push, 80_000.0, 1).await;
            if signed {
                wallet_pays_back(&mut mgr, &ldk, "e1", 12_000, 50_500, 125_000.0).await;
            } else {
                set_receiver_sats(&ldk, 50_500);
                mgr.handle_payment_received(
                    vec![stability_marker()], Some("unsigned-pay-back".to_owned()), Some(12_000_000),
                    &ldk as &dyn LdkServerCalls, 125_000.0,
                ).await;
            }
            assert_channel_books(&mgr, 50.0, 40_000);
            assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap()[0].offset_sats, 2_000, "signed={signed}");

            // The top-up is then booked for the 10,500 sats of it still in the channel.
            node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
            ticks_at(&mut mgr, &ldk, &push, 125_000.0, 3).await;
            assert_channel_books(&mgr, 50.0, 50_500);
            assert_eq!(top_up_sats_sent(&ldk), [12_500], "signed={signed}");
        }
    }

    #[tokio::test]
    async fn pay_back_after_the_top_up_is_booked_is_unchanged() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        set_receiver_sats(&ldk, 62_500);
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        assert_channel_books(&mgr, 50.0, 62_500);

        wallet_pays_back(&mut mgr, &ldk, "d1", 12_500, 50_000, 100_000.0).await;
        assert_channel_books(&mgr, 50.0, 50_000);
        ticks_at(&mut mgr, &ldk, &push, 100_000.0, 3).await;
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn unsigned_pay_back_before_an_arrived_top_up_is_booked_is_not_charged_as_a_spend() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        // The tick sees the landed top-up on the user's side before an older wallet pays it back with the unsigned marker.
        set_receiver_sats(&ldk, 62_500);
        ticks_at(&mut mgr, &ldk, &push, 80_000.0, 1).await;
        set_receiver_sats(&ldk, 50_000);
        mgr.handle_payment_received(
            vec![stability_marker()], Some("unsigned-pay-back".to_owned()), Some(12_500_000),
            &ldk as &dyn LdkServerCalls, 100_000.0,
        ).await;
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap()[0].offset_sats, 12_500);

        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
        ticks_at(&mut mgr, &ldk, &push, 100_000.0, 4).await;
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    #[tokio::test]
    async fn release_leaves_a_payment_the_node_can_report_on_to_the_node() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Pending);
        set_receiver_sats(&ldk, 62_500);
        for arrived in [false, true] {
            let outcome = release(&mut mgr, &ldk, "fake-payment-id", arrived, true).await;
            assert!(!outcome.ok && !outcome.needs_acknowledgement, "a payment still in flight can land later, so dropping it could pay twice");
        }
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
        assert_channel_books(&mgr, 50.0, 50_000);

        // The node's own answer is applied whatever the operator chose.
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", false, true).await;
        assert!(!outcome.ok, "nothing is left to release once the node has answered");
        assert_channel_books(&mgr, 50.0, 62_500);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);

        // The pass could not ask, but the release's own lookup is answered: the node's word stands and the next tick applies it.
        for status in [PaymentStatus::Succeeded, PaymentStatus::Failed] {
            let (mut mgr, ldk, push) = top_up_in_flight().await;
            node_reports(&ldk, "fake-payment-id", status);
            set_receiver_sats(&ldk, 62_500);
            ldk.payment_lookup_failures.store(1, Ordering::SeqCst);
            let outcome = release(&mut mgr, &ldk, "fake-payment-id", status == PaymentStatus::Failed, true).await;
            assert!(!outcome.ok && outcome.status.contains("so it is not released"), "{}", outcome.status);
            assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
            tick_past_cooldown(&mut mgr, &ldk, &push, 1).await;
            assert!(mgr.db.stability_top_ups_in_flight().unwrap().iter().all(|top_up| top_up.payment_id != "fake-payment-id"));
            assert_eq!(mgr.stable_channels[0].backing_sats, if status == PaymentStatus::Succeeded { 62_500 } else { 50_000 });
        }
    }

    #[tokio::test]
    async fn payment_the_node_cannot_be_asked_about_waits_while_it_could_still_be_in_flight() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        // The wallet is asleep with the payment in flight, and for hours the node fails every lookup while it answers everything else.
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Pending);
        age_stability_payments(&mgr, 7200);
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        stable_channels::audit::enable_test_capture();
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 0, "a node that cannot be asked has not said the payment is gone");
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_STILL_PENDING"), 1);
        for arrived in [false, true] {
            for acknowledged in [false, true] {
                let outcome = release(&mut mgr, &ldk, "fake-payment-id", arrived, acknowledged).await;
                assert!(!outcome.ok && !outcome.needs_acknowledgement, "the node may still hold the payment: {}", outcome.status);
            }
        }
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
        tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500], "nothing is sent in its place");

        // The wallet wakes and claims it: one top-up was sent and it is booked once.
        ldk.payment_lookup_failures.store(0, Ordering::SeqCst);
        set_receiver_sats(&ldk, 62_500);
        dispatch_sync_outcome(&mut mgr, &ldk, "fake-payment-id", true).await;
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        assert_channel_books(&mgr, 50.0, 62_500);
    }

    #[tokio::test]
    async fn payment_the_node_still_cannot_be_asked_about_once_too_old_to_be_in_flight_can_be_released() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for arrived in [false, true] {
            let (mut mgr, ldk, push) = top_up_in_flight().await;
            ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
            // One hour short of the limit it is still only a payment without an outcome.
            age_stability_payments(&mgr, TOP_UP_MAX_IN_FLIGHT_SECS - 3600);
            stable_channels::audit::enable_test_capture();
            tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
            assert_eq!(count_events(&stable_channels::audit::drain_test_capture(), "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 0);
            assert!(!release(&mut mgr, &ldk, "fake-payment-id", arrived, true).await.ok);

            // Past the limit it can no longer land, so the operator is told and decides as for a lost record.
            age_stability_payments(&mgr, 2 * 3600);
            tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 1, "arrived={arrived}");
            assert_eq!(top_up_sats_sent(&ldk), [12_500], "nothing is sent until it is released");
            if arrived {
                set_receiver_sats(&ldk, 62_500);
            }
            let preview = release(&mut mgr, &ldk, "fake-payment-id", arrived, false).await;
            assert!(preview.needs_acknowledgement && preview.status.contains("The node cannot be asked about this payment"), "{}", preview.status);
            assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
            let outcome = release(&mut mgr, &ldk, "fake-payment-id", arrived, true).await;
            assert!(outcome.ok, "arrived={arrived}: {}", outcome.status);
            assert!(mgr.db.stability_top_ups_in_flight().unwrap().is_empty());

            tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
            if arrived {
                assert_channel_books(&mgr, 50.0, 62_500);
                assert_eq!(top_up_sats_sent(&ldk), [12_500]);
            } else {
                assert_channel_books(&mgr, 50.0, 50_000);
                assert_eq!(top_up_sats_sent(&ldk), [12_500, 12_500], "what is still owed is paid once");
            }
        }
    }

    #[tokio::test]
    async fn old_payment_the_node_answers_about_again_is_settled_by_the_node_not_by_a_release() {
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        age_stability_payments(&mgr, TOP_UP_MAX_IN_FLIGHT_SECS + 60);
        tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;

        // Lookups work again before the operator acts, and the node says it was claimed.
        ldk.payment_lookup_failures.store(0, Ordering::SeqCst);
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
        set_receiver_sats(&ldk, 62_500);
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", false, true).await;
        assert!(!outcome.ok, "the node's answer wins: {}", outcome.status);
        assert_channel_books(&mgr, 50.0, 62_500);
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
    }

    /// A $50 channel whose older daemon raised backing to 62,500 when it sent a top-up the node now has no record of.
    async fn old_style_top_up_the_node_has_no_record_of() -> (StableChannelManager, FakeLdkServer) {
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        assert!(mgr.db.record_stability_settlement_with_rollback(
            "old-top-up", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 50_000, 62_500, 0, 50.0, 0, 12_500_000, "lsp_to_user", COUNTERPARTY_HEX, None,
        ).unwrap());
        mgr.stable_channels[0].backing_sats = 62_500;
        age_stability_payments(&mgr, TOP_UP_MAX_IN_FLIGHT_SECS + 60);
        (mgr, ldk)
    }

    #[tokio::test]
    async fn release_ends_the_wait_for_a_top_up_booked_before_the_upgrade() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for arrived in [false, true] {
            let (mut mgr, ldk) = old_style_top_up_the_node_has_no_record_of().await;
            if arrived {
                set_receiver_sats(&ldk, 62_500);
            }
            stable_channels::audit::enable_test_capture();
            mgr.resolve_top_ups_in_flight(&ldk).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 1, "arrived={arrived}");

            let outcome = release(&mut mgr, &ldk, "old-top-up", arrived, false).await;
            assert!(outcome.needs_acknowledgement && outcome.status.contains("added to backing when it was sent"), "{}", outcome.status);
            let outcome = release(&mut mgr, &ldk, "old-top-up", arrived, true).await;
            assert!(outcome.ok, "arrived={arrived}: {}", outcome.status);
            assert!(outcome.status.contains(if arrived { "already in the books" } else { "taken back out of the books" }), "{}", outcome.status);
            assert!(mgr.db.legacy_stability_payments_pending().unwrap().is_empty());
            assert_channel_books(&mgr, 50.0, if arrived { 62_500 } else { 50_000 });
            let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(55.0), None, &ldk as &dyn LdkServerCalls, 80_000.0).await;
            assert!(edit.ok, "arrived={arrived}: {}", edit.status);
        }

        // Its books have changed since it was sent: nothing is undone, and the operator is told so.
        let (mut mgr, ldk) = old_style_top_up_the_node_has_no_record_of().await;
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 45.0, 56_250, 0, None).unwrap();
        mgr.stable_channels[0].expected_usd = USD::from_f64(45.0);
        mgr.stable_channels[0].backing_sats = 56_250;
        let outcome = release(&mut mgr, &ldk, "old-top-up", false, true).await;
        assert!(outcome.ok && outcome.status.contains("left as they are"), "{}", outcome.status);
        assert_channel_books(&mgr, 45.0, 56_250);

        // A node that cannot be asked about a recent one may still hold it, so it is not released; once it is too old to be in flight it is.
        let (mut mgr, ldk) = old_style_top_up_the_node_has_no_record_of().await;
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        save_test_connection(&mgr).execute("UPDATE settlement_payments SET recorded_at = strftime('%s', 'now')", []).unwrap();
        assert!(!release(&mut mgr, &ldk, "old-top-up", false, true).await.ok);
        assert_eq!(mgr.db.legacy_stability_payments_pending().unwrap().len(), 1);
        assert_channel_books(&mgr, 50.0, 62_500);
        age_stability_payments(&mgr, TOP_UP_MAX_IN_FLIGHT_SECS + 60);
        let outcome = release(&mut mgr, &ldk, "old-top-up", false, true).await;
        assert!(outcome.ok, "{}", outcome.status);
        assert!(mgr.db.legacy_stability_payments_pending().unwrap().is_empty());
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn top_up_booked_before_the_upgrade_that_the_node_cannot_be_asked_about_needs_release_only_once_too_old_to_be_in_flight() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk) = old_style_top_up_the_node_has_no_record_of().await;
        ldk.payment_lookup_failures.store(usize::MAX, Ordering::SeqCst);
        // Two hours old, the node may still hold it: it only waits.
        save_test_connection(&mgr).execute("UPDATE settlement_payments SET recorded_at = strftime('%s', 'now') - 7200", []).unwrap();
        stable_channels::audit::enable_test_capture();
        mgr.resolve_top_ups_in_flight(&ldk).await;
        let events = stable_channels::audit::drain_test_capture();
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 0, "a node that cannot be asked has not said the payment is gone");
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_STILL_PENDING"), 1);

        // Past the limit it can no longer land, so the operator is told to release it.
        age_stability_payments(&mgr, TOP_UP_MAX_IN_FLIGHT_SECS);
        mgr.resolve_top_ups_in_flight(&ldk).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(count_events(&events, "STABILITY_TOP_UP_DEFERRED_OUTCOME_UNKNOWN"), 1);
        assert_eq!(mgr.db.legacy_stability_payments_pending().unwrap().len(), 1, "it still waits for the operator");
    }

    #[tokio::test]
    async fn release_waits_for_a_correction_that_cannot_be_saved_yet() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, _push) = top_up_too_old_to_be_in_flight().await;
        let uid = mgr.stable_channels[0].user_channel_id;
        let mut proposed = mgr.stable_channels[0].clone();
        proposed.backing_sats = 49_000;
        mgr.pending_book_updates.insert(uid, PendingBookUpdate {
            channel_id: CHANNEL_ID_HEX.to_owned(),
            proposed,
            context: "test",
            audits: Vec::new(),
            needs_sync: false,
        });
        let conn = save_test_connection(&mgr);
        conn.execute_batch(
            "CREATE TRIGGER reject_book_save BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'CHANNEL_ACCOUNTING_STATE_COMMITTED'
             BEGIN SELECT RAISE(ABORT, 'forced ledger failure'); END;",
        ).unwrap();

        let outcome = release(&mut mgr, &ldk, "fake-payment-id", false, true).await;
        assert!(!outcome.ok, "saving the correction later would replace books the release was decided on");
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);

        // Once the correction is saved the release goes through on the corrected books.
        conn.execute_batch("DROP TRIGGER reject_book_save").unwrap();
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", false, true).await;
        assert!(outcome.ok, "{}", outcome.status);
        assert_channel_books(&mgr, 50.0, 49_000);
    }

    #[tokio::test]
    async fn release_cannot_count_a_payment_as_arrived_without_an_open_channel_and_its_books() {
        // The channel is gone from the node: only "not arrived" can end the wait.
        let (mut mgr, ldk, _push) = top_up_too_old_to_be_in_flight().await;
        ldk.channels.lock().unwrap().clear();
        for acknowledged in [false, true] {
            let outcome = release(&mut mgr, &ldk, "fake-payment-id", true, acknowledged).await;
            assert!(!outcome.ok && !outcome.needs_acknowledgement, "{}", outcome.status);
        }
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
        let preview = release(&mut mgr, &ldk, "fake-payment-id", false, false).await;
        assert!(preview.needs_acknowledgement && preview.status.contains("The channel is not open") && !preview.status.contains("holds enough"), "{}", preview.status);
        assert!(release(&mut mgr, &ldk, "fake-payment-id", false, true).await.ok);

        // The channel record cannot be found: nothing can be booked, and the release must say so.
        let (mut mgr, ldk, _push) = top_up_in_flight().await;
        set_receiver_sats(&ldk, 62_500);
        save_test_connection(&mgr).execute("UPDATE channels SET user_channel_id = 'unreadable'", []).unwrap();
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", true, true).await;
        assert!(!outcome.ok, "{}", outcome.status);
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
        assert_eq!(mgr.stable_channels[0].backing_sats, 50_000);

        // The channel is open but its books are not loaded: there is nothing to add the payment to.
        let (mut mgr, ldk, _push) = top_up_in_flight().await;
        set_receiver_sats(&ldk, 62_500);
        mgr.stable_channels.clear();
        let outcome = release(&mut mgr, &ldk, "fake-payment-id", true, true).await;
        assert!(!outcome.ok, "{}", outcome.status);
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);

        // Without a reachable node nothing can be checked, so nothing is released.
        let (mut mgr, ldk, _push) = top_up_too_old_to_be_in_flight().await;
        ldk.list_channels_fails.store(true, Ordering::SeqCst);
        assert!(!release(&mut mgr, &ldk, "fake-payment-id", false, true).await.ok);
        assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn offline_peer_with_a_top_up_on_the_way_is_still_woken() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, ldk, push) = top_up_in_flight().await;
        node_reports(&ldk, "fake-payment-id", PaymentStatus::Pending);
        // The phone slept before claiming.
        *ldk.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, false,
        )];
        stable_channels::audit::enable_test_capture();
        tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        assert!(events.iter().any(|(e, _)| e == "STABILITY_PUSH_QUEUED"), "the peer must be woken to claim");
        assert_eq!(top_up_sats_sent(&ldk), [12_500]);
        assert_channel_books(&mgr, 50.0, 50_000);
    }

    #[tokio::test]
    async fn top_up_booked_before_the_upgrade_still_rolls_back() {
        let mut mgr = make_manager();
        let ldk = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
        // An older daemon raised backing to 62,500 when it sent the top-up.
        assert!(mgr.db.record_stability_settlement_with_rollback(
            "old-top-up", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 50_000, 62_500, 0, 50.0, 0, 12_500_000, "lsp_to_user", COUNTERPARTY_HEX, None,
        ).unwrap());
        mgr.stable_channels[0].backing_sats = 62_500;
        mgr.stable_channels[0].last_stability_payment = 1_700_000_000;
        assert!(mgr.db.stability_top_ups_in_flight().unwrap().is_empty(), "it is not treated as booked on claim");
        let edit = mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(45.0), None, &ldk as &dyn LdkServerCalls, 80_000.0).await;
        assert!(!edit.ok, "a target edit would make its rollback skip");

        dispatch_sync_outcome(&mut mgr, &ldk, "old-top-up", false).await;
        assert_channel_books(&mgr, 50.0, 50_000);
        assert_eq!(mgr.stable_channels[0].last_stability_payment, 0);
        assert!(mgr.handle_failed_stability_payment("old-top-up").is_none(), "the rollback applies once");
    }

    #[tokio::test]
    async fn top_up_amount_ignores_native_sats_and_handles_unset_backing() {
        // (backing, native, live balance, target, price) -> sats to send
        for (backing, native, live, target, price, amount_sats) in [
            // Native sats are the user's own; only backing moves to the 12,500-sat equilibrium.
            (10_000, 40_000, 50_000, 10.0, 80_000.0, 2_500),
            // Legacy channel with no recorded backing: the live balance moves to equilibrium (41,000), not one sat short.
            (0, 0, 39_543, 38.54, 94_000.0, 1_457),
        ] {
            let mut mgr = make_manager();
            seed_channel(&mut mgr, 1, COUNTERPARTY_HEX, CHANNEL_ID_HEX, target, backing, native, live, price);
            let ldk = FakeLdkServer::new(vec![make_channel(
                CHANNEL_ID_HEX, "1", COUNTERPARTY_HEX, 100_000, (100_000 - live) * 1000, true,
            )]);
            let push = std::sync::Arc::new(tokio::sync::Mutex::new(
                crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
            ));
            mgr.run_tick(&ldk as &dyn LdkServerCalls, &push, price).await;
            let sends = ldk.sends.lock().unwrap();
            assert_eq!(sends.len(), 1, "backing {backing}");
            assert_eq!(sends[0].amount_msat, amount_sats * 1000, "backing {backing}");
        }
    }

    #[tokio::test]
    async fn run_tick_skips_high_risk_channel() {
        let mut mgr = make_manager();
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 50.0, 50_000, 0, 50_000, 100_000.0);
        mgr.stable_channels[0].risk_level = stable_channels::constants::MAX_RISK_LEVEL + 1;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        // Price drops 20% -> would normally pay lsp_to_user; high risk must skip.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 80_000.0).await;
        assert!(
            fake.sends.lock().unwrap().is_empty(),
            "a channel above MAX_RISK_LEVEL must not trigger a stability send"
        );
    }

    fn seed_persisted_save_test_channel(mgr: &mut StableChannelManager, expected: f64) {
        let backing = if expected > 0.0 { 10_000 } else { 0 };
        seed_channel(
            mgr,
            USER_CHANNEL_ID_DECIMAL.parse().unwrap(),
            COUNTERPARTY_HEX,
            CHANNEL_ID_HEX,
            expected,
            backing,
            50_000 - backing,
            50_000,
            100_000.0,
        );
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                expected,
                backing,
                50_000 - backing,
                None,
            )
            .unwrap();
    }

    fn save_test_connection(mgr: &StableChannelManager) -> rusqlite::Connection {
        rusqlite::Connection::open(mgr.data_dir().join(stable_channels::db::DB_FILENAME)).unwrap()
    }

    fn assert_saved_books(mgr: &StableChannelManager, expected: f64, backing: u64, native: u64) {
        let sc = &mgr.stable_channels[0];
        // Read through a new connection, as a restarted process would.
        let reopened = Database::open(mgr.data_dir()).unwrap();
        let saved = reopened
            .load_channel(USER_CHANNEL_ID_DECIMAL)
            .unwrap()
            .unwrap();
        assert_eq!(sc.expected_usd.0, expected);
        assert_eq!(sc.backing_sats, backing);
        assert_eq!(sc.native_sats, native);
        assert_eq!(saved.expected_usd, expected);
        assert_eq!(saved.backing_sats, backing);
        assert_eq!(saved.native_sats, native);
        assert_eq!(saved.channel_id, sc.channel_id.to_string());
    }

    fn committed_book_count(conn: &rusqlite::Connection) -> u64 {
        conn.query_row(
            "SELECT COUNT(*) FROM ledger_events
             WHERE event_type = 'CHANNEL_ACCOUNTING_STATE_COMMITTED'",
            [],
            |row| row.get(0),
        )
        .unwrap()
    }

    fn assert_book_sync(fake: &FakeLdkServer, expected: f64, backing: u64) {
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        let envelope: serde_json::Value =
            serde_json::from_slice(&sends[0].custom_tlvs[0].value).unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(envelope["payload"].as_str().unwrap()).unwrap();
        assert_eq!(payload["type"], "SYNC_V1");
        assert_eq!(payload["expected_usd"], expected);
        assert_eq!(payload["backing_sats"], backing);
    }

    #[tokio::test]
    async fn backstop_save_failure_preserves_books_and_retries() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        seed_persisted_save_test_channel(&mut mgr, 10.0);
        let conn = save_test_connection(&mgr);
        // Fail after UPDATE channels, to exercise rollback of the full save transaction.
        conn.execute_batch(
            "CREATE TRIGGER reject_book_save BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'CHANNEL_ACCOUNTING_STATE_COMMITTED'
             BEGIN SELECT RAISE(ABORT, 'forced ledger failure'); END;",
        )
        .unwrap();
        let before_commits = committed_book_count(&conn);
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            95_000_000,
            true,
        )]);
        let push = Arc::new(tokio::sync::Mutex::new(crate::push::PushService::new(
            &crate::config::PushConfig::default(),
            mgr.data_dir(),
        )));
        mgr.run_tick(&fake, &push, 100_000.0).await;
        let before = serde_json::to_string(&mgr.stable_channels[0]).unwrap();
        // Price drift also exercises the requirement to skip settlement after a failed save.
        for _ in 0..3 {
            mgr.run_tick(&fake, &push, 80_000.0).await;
            assert_eq!(
                serde_json::to_string(&mgr.stable_channels[0]).unwrap(),
                before
            );
            assert_saved_books(&mgr, 10.0, 10_000, 40_000);
            assert!(fake.sends.lock().unwrap().is_empty());
            assert!(fake.sign_calls.lock().unwrap().is_empty());
            assert_eq!(committed_book_count(&conn), before_commits);
        }

        conn.execute_batch("DROP TRIGGER reject_book_save").unwrap();
        // Save the original $4 correction calculated at $80k; a later price must not reprice it.
        mgr.run_tick(&fake, &push, 100_000.0).await;
        assert_saved_books(&mgr, 6.0, 5_000, 0);
        assert_eq!(committed_book_count(&conn), before_commits + 1);
        assert_book_sync(&fake, 6.0, 5_000);
        mgr.run_tick(&fake, &push, 100_000.0).await;
        assert_saved_books(&mgr, 6.0, 5_000, 0);
        assert_eq!(committed_book_count(&conn), before_commits + 1);
        assert_eq!(fake.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn splice_save_failure_preserves_books_and_tick_retries() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        for failure in [
            "CREATE TRIGGER reject_book_save BEFORE UPDATE ON channels
             BEGIN SELECT RAISE(ABORT, 'forced channel failure'); END;",
            "CREATE TRIGGER reject_book_save BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'CHANNEL_ACCOUNTING_STATE_COMMITTED'
             BEGIN SELECT RAISE(ABORT, 'forced ledger failure'); END;",
        ] {
            // Cover stable-spending splice-out, splice-in, and a channel with no USD target.
            for (target, outbound_msat, expected, backing, native) in [
                (10.0, 95_000_000, 5.0, 5_000, 0),
                // Preserve the existing persisted allocation policy on splice-in;
                // recompute_native updates the live native projection separately.
                (10.0, 20_000_000, 10.0, 10_000, 40_000),
                (0.0, 20_000_000, 0.0, 0, 50_000),
            ] {
                let mut mgr = make_manager();
                seed_persisted_save_test_channel(&mut mgr, target);
                let before = serde_json::to_string(&mgr.stable_channels[0]).unwrap();
                let conn = save_test_connection(&mgr);
                conn.execute_batch(failure).unwrap();
                let before_commits = committed_book_count(&conn);
                let new_channel_id = "ab".repeat(32);
                let fake = FakeLdkServer::new(vec![make_channel(
                    &new_channel_id,
                    USER_CHANNEL_ID_DECIMAL,
                    COUNTERPARTY_HEX,
                    100_000,
                    outbound_msat,
                    true,
                )]);
                let push = Arc::new(tokio::sync::Mutex::new(crate::push::PushService::new(
                    &crate::config::PushConfig::default(),
                    mgr.data_dir(),
                )));
                mgr.handle_channel_ready(
                    new_channel_id.clone(),
                    USER_CHANNEL_ID_DECIMAL.to_owned(),
                    Some("save-failure-splice:0".to_owned()),
                    &fake,
                    100_000.0,
                )
                .await;
                assert_eq!(
                    serde_json::to_string(&mgr.stable_channels[0]).unwrap(),
                    before
                );
                let uid = USER_CHANNEL_ID_DECIMAL.parse().unwrap();
                mgr.startup_sync_pending.insert(uid);
                // The normal tick runner retries startup SYNCs before run_tick. An unresolved
                // splice must block that send too, even though the cached balance is still high.
                mgr.reconcile_unless_hydrated(&fake, 100_000.0).await;
                assert!(fake.sends.lock().unwrap().is_empty());
                mgr.startup_sync_pending.remove(&uid);
                for _ in 0..3 {
                    mgr.run_tick(&fake, &push, 100_000.0).await;
                    assert_eq!(
                        serde_json::to_string(&mgr.stable_channels[0]).unwrap(),
                        before
                    );
                    let old_backing = if target > 0.0 { 10_000 } else { 0 };
                    assert_saved_books(&mgr, target, old_backing, 50_000 - old_backing);
                    assert!(fake.sends.lock().unwrap().is_empty());
                    assert!(fake.sign_calls.lock().unwrap().is_empty());
                    assert_eq!(committed_book_count(&conn), before_commits);
                }

                conn.execute_batch("DROP TRIGGER reject_book_save").unwrap();
                // No second ChannelReady event: the periodic tick must finish the save.
                mgr.run_tick(&fake, &push, 100_000.0).await;
                assert_saved_books(&mgr, expected, backing, native);
                assert_eq!(
                    mgr.stable_channels[0].channel_id.to_string(),
                    new_channel_id
                );
                assert_eq!(
                    mgr.stable_channels[0].native_channel_btc.sats,
                    (100_000 - outbound_msat / 1000) - backing,
                );
                assert_eq!(committed_book_count(&conn), before_commits + 1);
                let sync_count = usize::from(expected < target);
                assert_eq!(fake.sends.lock().unwrap().len(), sync_count);
                if sync_count > 0 {
                    assert_book_sync(&fake, expected, backing);
                }

                mgr.handle_channel_ready(
                    new_channel_id.clone(),
                    USER_CHANNEL_ID_DECIMAL.to_owned(),
                    Some("save-failure-splice:0".to_owned()),
                    &fake,
                    100_000.0,
                )
                .await;
                mgr.run_tick(&fake, &push, 100_000.0).await;
                assert_saved_books(&mgr, expected, backing, native);
                assert_eq!(committed_book_count(&conn), before_commits + 1);
                assert_eq!(fake.sends.lock().unwrap().len(), sync_count);
            }
        }
    }

    #[tokio::test]
    async fn splice_retry_waits_for_price_and_snapshot() {
        let mut mgr = make_manager();
        seed_persisted_save_test_channel(&mut mgr, 10.0);
        let before = serde_json::to_string(&mgr.stable_channels[0]).unwrap();
        let fake = FakeLdkServer::new(vec![]);
        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_owned(),
            USER_CHANNEL_ID_DECIMAL.to_owned(),
            Some("delayed-snapshot:0".to_owned()),
            &fake,
            0.0,
        )
        .await;
        let push = Arc::new(tokio::sync::Mutex::new(crate::push::PushService::new(
            &crate::config::PushConfig::default(),
            mgr.data_dir(),
        )));
        mgr.run_tick(&fake, &push, 100_000.0).await;
        assert_eq!(
            serde_json::to_string(&mgr.stable_channels[0]).unwrap(),
            before
        );
        assert!(fake.sends.lock().unwrap().is_empty());

        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            95_000_000,
            true,
        )];
        mgr.run_tick(&fake, &push, 100_000.0).await;
        assert_saved_books(&mgr, 5.0, 5_000, 0);
        assert_book_sync(&fake, 5.0, 5_000);
        assert!(mgr.pending_splices.is_empty());
    }

    struct BufferedTestSource(tokio::sync::mpsc::Receiver<crate::event_loop::EventItem>);

    #[async_trait]
    impl crate::event_loop::EventSource for BufferedTestSource {
        async fn next_event(&mut self) -> Option<crate::event_loop::EventItem> {
            self.0.recv().await
        }
    }

    async fn failed_correction_before_forward(splice: bool, hold_database_failure: bool) {
        let mut mgr = make_manager();
        seed_persisted_save_test_channel(&mut mgr, 10.0);
        let conn = save_test_connection(&mgr);
        let commits_before = committed_book_count(&conn);
        conn.execute_batch(
            "CREATE TRIGGER reject_book_save BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'CHANNEL_ACCOUNTING_STATE_COMMITTED'
             BEGIN SELECT RAISE(ABORT, 'forced ledger failure'); END;",
        )
        .unwrap();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            95_000_000,
            true,
        )]);
        let push = Arc::new(tokio::sync::Mutex::new(crate::push::PushService::new(
            &crate::config::PushConfig::default(),
            mgr.data_dir(),
        )));
        if splice {
            mgr.handle_channel_ready(
                CHANNEL_ID_HEX.to_owned(),
                USER_CHANNEL_ID_DECIMAL.to_owned(),
                Some("splice-before-forward:0".to_owned()),
                &fake,
                100_000.0,
            )
            .await;
        } else {
            mgr.run_tick(&fake, &push, 100_000.0).await;
            mgr.run_tick(&fake, &push, 100_000.0).await;
        }
        assert_saved_books(&mgr, 10.0, 10_000, 40_000);
        assert!(fake.sends.lock().unwrap().is_empty());
        if !hold_database_failure {
            conn.execute_batch("DROP TRIGGER reject_book_save").unwrap();
        }

        // A new successful payment is already reflected in live capacity. Keep its handler
        // behind the original correction, using the same lock as live event dispatch.
        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            97_000_000,
            true,
        )];
        let shared = tokio::sync::Mutex::new(mgr);
        let next_event = async {
            let mut mgr = StableChannelManager::lock_for_event(&shared, &fake).await;
            mgr.handle_payment_forwarded(
                USER_CHANNEL_ID_DECIMAL.to_owned(),
                Some("next-ucid".to_owned()),
                CHANNEL_ID_HEX.to_owned(),
                "next-channel".to_owned(),
                COUNTERPARTY_HEX.to_owned(),
                "next-node".to_owned(),
                2_000_000,
                Some(0),
                None,
                true,
                &fake,
                100_000.0,
            )
            .await;
        };
        tokio::pin!(next_event);
        let mut buffered_burst = None;
        if hold_database_failure {
            assert!(
                tokio::time::timeout(std::time::Duration::from_millis(50), &mut next_event,)
                    .await
                    .is_err(),
                "the event must wait, not complete or be discarded"
            );
            {
                let mut mgr = shared.lock().await;
                let before = serde_json::to_string(&mgr.stable_channels[0]).unwrap();
                // Reconnect hydration and a settings edit must not replace the saved proposal.
                mgr.reconcile_from_grpc(&fake, 80_000.0).await;
                let edit = mgr
                    .edit_stable_channel(CHANNEL_ID_HEX, Some(9.0), None, &fake, 100_000.0)
                    .await;
                assert!(!edit.ok);
                assert_eq!(
                    serde_json::to_string(&mgr.stable_channels[0]).unwrap(),
                    before
                );
                assert_saved_books(&mgr, 10.0, 10_000, 40_000);
                assert!(fake.sends.lock().unwrap().is_empty());
                assert_eq!(committed_book_count(&conn), commits_before);
            }
            // Model the server's bounded subscriber queue. More than its 1,024-event
            // broadcast capacity must drain locally even while the database is still failing.
            let (sender, source) = tokio::sync::mpsc::channel(64);
            let (reader, receiver) =
                crate::event_loop::buffer_events(BufferedTestSource(source));
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                use ldk_server_client::ldk_server_grpc::events::{
                    event_envelope::Event, ChannelStateChanged, EventEnvelope,
                };
                for n in 0..2048 {
                    sender
                        .send(Ok(EventEnvelope {
                            event: Some(Event::ChannelStateChanged(ChannelStateChanged {
                                user_channel_id: n.to_string(),
                                ..Default::default()
                            })),
                        }))
                        .await
                        .unwrap();
                }
                while receiver.len() != 2048 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the subscription reader must keep draining while accounting waits");
            assert_eq!(receiver.len(), 2048);
            buffered_burst = Some((reader, sender, receiver));
            conn.execute_batch("DROP TRIGGER reject_book_save").unwrap();
        }
        tokio::time::timeout(std::time::Duration::from_secs(5), &mut next_event)
            .await
            .expect("the retained event should resume after the database recovers");
        if let Some((mut reader, sender, mut receiver)) = buffered_burst {
            assert_eq!(receiver.take().await, Some(crate::event_inbox::Entry::Connected));
            for n in 0..2048 {
                let Some(crate::event_inbox::Entry::Event(event)) = receiver.take().await else {
                    panic!("expected a saved event");
                };
                let Some(ldk_server_client::ldk_server_grpc::events::event_envelope::Event::ChannelStateChanged(channel)) = event.event else {
                    panic!("unexpected buffered event");
                };
                assert_eq!(
                    channel.user_channel_id,
                    n.to_string(),
                    "events must retain their order"
                );
            }
            drop(sender);
            reader.join_next().await.unwrap().unwrap();
            assert!(receiver.take().await.is_none());
        }
        let mut mgr = shared.lock().await;
        mgr.run_tick(&fake, &push, 100_000.0).await;
        assert_saved_books(&mgr, 3.0, 3_000, 0);
        assert_eq!(committed_book_count(&conn), commits_before + 2);
        assert!(mgr.pending_book_updates.is_empty());
        assert!(mgr.pending_splices.is_empty());
        let sends = fake.sends.lock().unwrap();
        let payloads: Vec<serde_json::Value> = sends
            .iter()
            .map(|send| {
                let envelope: serde_json::Value =
                    serde_json::from_slice(&send.custom_tlvs[0].value).unwrap();
                serde_json::from_str(envelope["payload"].as_str().unwrap()).unwrap()
            })
            .collect();
        assert_eq!(payloads.len(), 2);
        assert_eq!(payloads[0]["expected_usd"], 5.0);
        assert_eq!(payloads[0]["backing_sats"], 5_000);
        assert_eq!(payloads[1]["expected_usd"], 3.0);
        assert_eq!(payloads[1]["backing_sats"], 3_000);
    }

    #[tokio::test]
    async fn failed_splice_is_committed_before_a_later_forward() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        failed_correction_before_forward(true, false).await;
    }

    #[tokio::test]
    async fn splice_retry_preserves_the_correction_when_live_balance_grows() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        seed_persisted_save_test_channel(&mut mgr, 10.0);
        let conn = save_test_connection(&mgr);
        conn.execute_batch(
            "CREATE TRIGGER reject_book_save BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'CHANNEL_ACCOUNTING_STATE_COMMITTED'
             BEGIN SELECT RAISE(ABORT, 'forced ledger failure'); END;",
        )
        .unwrap();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            95_000_000,
            true,
        )]);
        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_owned(),
            USER_CHANNEL_ID_DECIMAL.to_owned(),
            Some("splice-before-deposit:0".to_owned()),
            &fake,
            100_000.0,
        )
        .await;
        conn.execute_batch("DROP TRIGGER reject_book_save").unwrap();
        // Later BTC arriving and a new price must not erase or reprice the failed deduction.
        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            85_000_000,
            true,
        )];
        let push = Arc::new(tokio::sync::Mutex::new(crate::push::PushService::new(
            &crate::config::PushConfig::default(),
            mgr.data_dir(),
        )));
        mgr.run_tick(&fake, &push, 80_000.0).await;
        assert_saved_books(&mgr, 5.0, 5_000, 0);
        assert_book_sync(&fake, 5.0, 5_000);
        assert!(mgr.pending_book_updates.is_empty());
        assert!(mgr.pending_splices.is_empty());
    }

    #[tokio::test]
    async fn failed_backstop_is_committed_before_a_later_forward() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        failed_correction_before_forward(false, false).await;
    }

    #[tokio::test]
    async fn failed_correction_holds_the_event_until_database_recovery() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        failed_correction_before_forward(true, true).await;
        failed_correction_before_forward(false, true).await;
    }

    #[tokio::test]
    async fn splice_retry_is_removed_when_channel_closes() {
        let mut mgr = make_manager();
        seed_persisted_save_test_channel(&mut mgr, 10.0);
        let fake = FakeLdkServer::new(vec![]);
        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_owned(),
            USER_CHANNEL_ID_DECIMAL.to_owned(),
            Some("closed-splice:0".to_owned()),
            &fake,
            100_000.0,
        )
        .await;
        assert_eq!(mgr.pending_splices.len(), 1);
        let shared = tokio::sync::Mutex::new(mgr);
        let mut mgr = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            StableChannelManager::lock_for_event(&shared, &fake),
        )
        .await
        .expect("a missing snapshot must not block the channel's close event");
        mgr.handle_channel_closed(
            CHANNEL_ID_HEX.to_owned(),
            USER_CHANNEL_ID_DECIMAL.to_owned(),
            None,
            None,
            0,
            None,
        );
        assert!(mgr.pending_splices.is_empty());
        assert!(mgr.stable_channels.is_empty());
    }

    fn assert_channel_books(mgr: &StableChannelManager, expected: f64, backing: u64) {
        assert!((mgr.stable_channels[0].expected_usd.0 - expected).abs() < 1e-6);
        assert_eq!(mgr.stable_channels[0].backing_sats, backing);
        let saved = mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
        assert!((saved.expected_usd - expected).abs() < 1e-6);
        assert_eq!(saved.backing_sats, backing);
    }

    #[tokio::test]
    async fn backstop_deducts_and_syncs_after_two_low_ticks() {
        let mut mgr = make_manager();
        // expected $10 -> backing 10_000; receiver 50_000 (native 40_000) at $100k.
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 10.0, 10_000, 40_000, 50_000, 100_000.0);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        // Live balance dropped to 5_000 (< backing 10_000): a spend the forwarded event missed.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 95_000_000, true,
        )]);

        // Tick 1: debounce only.
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert!((mgr.stable_channels[0].expected_usd.0 - 10.0).abs() < 1e-6, "tick 1 must not deduct");
        assert!(fake.sends.lock().unwrap().is_empty(), "tick 1 must not SYNC");

        // Tick 2: act.
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        let exp = mgr.stable_channels[0].expected_usd.0;
        assert!((exp - 5.0).abs() < 0.01, "tick 2 must deduct ~$5 (10_000-5_000 sats), got {}", exp);
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "tick 2 must send exactly one SYNC");
        assert_eq!(sends[0].custom_tlvs.len(), 1, "SYNC must carry exactly one stable TLV");
        assert_eq!(
            sends[0].custom_tlvs[0].type_num,
            stable_channels::constants::STABLE_CHANNEL_TLV_TYPE,
            "SYNC TLV must be the stable-channel type",
        );
    }

    #[tokio::test]
    async fn wake_pass_leaves_a_possible_unreconciled_spend_to_the_regular_tick() {
        let mut mgr = make_manager();
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 10.0, 10_000, 40_000, 50_000, 100_000.0);
        // Live balance 5_000 (< backing 10_000): a spend not yet reconciled.
        let low = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 95_000_000, true,
        )]);

        // One regular tick, then wake passes seconds later at a price where a top-up would be due.
        mgr.run_tick_plan(&low as &dyn LdkServerCalls, 100_000.0, TickScope::All).await;
        for _ in 0..2 {
            mgr.run_tick_plan(&low as &dyn LdkServerCalls, 80_000.0, TickScope::WokenPeer(COUNTERPARTY_HEX)).await;
        }

        assert!((mgr.stable_channels[0].expected_usd.0 - 10.0).abs() < 1e-6, "a wake pass must not deduct");
        assert!(low.sends.lock().unwrap().is_empty(), "a wake pass must neither SYNC a deduction nor top up the undeducted target");
        assert_eq!(mgr.spend_debounce.values().map(|check| check.sightings).collect::<Vec<_>>(), vec![1]);
        assert_eq!(mgr.stable_channels[0].last_stability_payment, 0);
    }

    #[tokio::test]
    async fn wake_pass_that_sees_the_balance_restored_clears_the_debounce() {
        let mut mgr = make_manager();
        seed_channel(&mut mgr, 1, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 50.0, 50_000, 0, 50_000, 100_000.0);
        let channel = |their_msat: u64| FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, "1", COUNTERPARTY_HEX, 100_000, their_msat, true,
        )]);

        // A regular tick sees a transient dip; the wake pass then finds it resolved and tops up.
        mgr.run_tick_plan(&channel(51_000_000), 100_000.0, TickScope::All).await;
        let restored = channel(50_000_000);
        mgr.run_tick_plan(&restored, 80_000.0, TickScope::WokenPeer(COUNTERPARTY_HEX)).await;
        assert_eq!(restored.sends.lock().unwrap().len(), 1, "the wake pass pays the top-up");
        assert!(mgr.spend_debounce.is_empty());

        // The top-up is still unclaimed at the next regular ticks: the books have not moved, so there is no low sighting at all.
        for _ in 0..3 {
            mgr.run_tick_plan(&restored, 80_000.0, TickScope::All).await;
        }
        assert!((mgr.stable_channels[0].expected_usd.0 - 50.0).abs() < 1e-6, "the unclaimed top-up must not be deducted as a spend");
        assert_eq!(mgr.stable_channels[0].backing_sats, 50_000, "backing moves when the top-up is claimed");
        assert!(mgr.spend_debounce.is_empty());
        assert_eq!(restored.sends.lock().unwrap().len(), 1, "and it is not sent again while it is on the way");
    }

    #[tokio::test]
    async fn wake_pass_pays_only_the_woken_peer() {
        let mut mgr = make_manager();
        let (woken_uid, other_uid) = (189476124653200987495269098788434301048u128, 271828182845904523536028747135266249775u128);
        seed_channel(&mut mgr, woken_uid, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 50.0, 50_000, 0, 50_000, 100_000.0);
        seed_channel(&mut mgr, other_uid, ROUTING_PEER_HEX, ROUTING_CHANNEL_HEX, 50.0, 50_000, 0, 50_000, 100_000.0);
        // Both channels are usable and equally below target, so only the scope keeps the other peer unpaid.
        let ldk = FakeLdkServer::new(vec![
            make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true),
            make_channel(ROUTING_CHANNEL_HEX, &other_uid.to_string(), ROUTING_PEER_HEX, 100_000, 50_000_000, true),
        ]);

        mgr.run_tick_plan(&ldk, 80_000.0, TickScope::WokenPeer(COUNTERPARTY_HEX)).await;

        let sends = ldk.sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "a wake pass pays the woken peer only");
        assert_eq!(sends[0].node_id, COUNTERPARTY_HEX);
        let on_the_way = mgr.db.stability_top_ups_in_flight().unwrap();
        assert_eq!(on_the_way.len(), 1, "the other peer is left to the regular tick");
        assert_eq!(on_the_way[0].user_channel_id, USER_CHANNEL_ID_DECIMAL);
        assert_eq!((mgr.stable_channels[0].backing_sats, mgr.stable_channels[1].backing_sats), (50_000, 50_000), "sending moves no books");
    }

    #[tokio::test]
    async fn backstop_single_tick_dip_does_not_deduct() {
        let mut mgr = make_manager();
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 10.0, 10_000, 40_000, 50_000, 100_000.0);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        // Tick 1: transient dip to 5_000 (in-flight outbound HTLC; outbound_capacity excludes it).
        let dip = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 95_000_000, true,
        )]);
        mgr.run_tick(&dip as &dyn LdkServerCalls, &push, 100_000.0).await;
        // Tick 2: balance restored to 50_000 (HTLC resolved without spending stable).
        let restored = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.run_tick(&restored as &dyn LdkServerCalls, &push, 100_000.0).await;

        assert!((mgr.stable_channels[0].expected_usd.0 - 10.0).abs() < 1e-6, "a transient dip must not deduct");
        assert!(restored.sends.lock().unwrap().is_empty(), "no SYNC for a transient dip");
    }

    #[tokio::test]
    async fn backstop_noop_when_balance_healthy() {
        let mut mgr = make_manager();
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 10.0, 10_000, 40_000, 50_000, 100_000.0);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        // Healthy: their 50_000 >= backing 10_000.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert!((mgr.stable_channels[0].expected_usd.0 - 10.0).abs() < 1e-6);
        assert!(fake.sends.lock().unwrap().is_empty(), "no backstop action when healthy");
    }

    // One channel's report built the way LDK's channel monitor builds it: the LSP's own sats on the channel entry, an entry per HTLC with its whole sats, the sub-sat parts and any dust HTLC in the rounded totals.
    fn monitor_balances(channel_id: &str, lsp_sats: u64, from_user_msat: &[u64], to_user_msat: &[u64]) -> Vec<GrpcLightningBalance> {
        use ldk_server_client::ldk_server_grpc::types::{
            lightning_balance::BalanceType, ClaimableOnChannelClose, MaybePreimageClaimableHtlc, MaybeTimeoutClaimableHtlc,
        };
        let is_dust = |msat: u64| msat < 354_000;
        let rounded = |htlcs: &[u64]| htlcs.iter().map(|&msat| if is_dust(msat) { msat } else { msat % 1000 }).sum::<u64>();
        let mut balances = vec![BalanceType::ClaimableOnChannelClose(ClaimableOnChannelClose {
            channel_id: channel_id.to_owned(),
            amount_satoshis: lsp_sats,
            inbound_htlc_rounded_msat: rounded(from_user_msat),
            outbound_payment_htlc_rounded_msat: rounded(to_user_msat),
            ..Default::default()
        })];
        for &msat in from_user_msat.iter().filter(|&&msat| !is_dust(msat)) {
            balances.push(BalanceType::MaybePreimageClaimableHtlc(MaybePreimageClaimableHtlc {
                channel_id: channel_id.to_owned(), amount_satoshis: msat / 1000, ..Default::default()
            }));
        }
        for &msat in to_user_msat.iter().filter(|&&msat| !is_dust(msat)) {
            balances.push(BalanceType::MaybeTimeoutClaimableHtlc(MaybeTimeoutClaimableHtlc {
                channel_id: channel_id.to_owned(), amount_satoshis: msat / 1000, outbound_payment: true, ..Default::default()
            }));
        }
        balances.into_iter().map(|balance_type| GrpcLightningBalance { balance_type: Some(balance_type) }).collect()
    }

    // What the node reports for the 100k channel: the user's balance and the payments still pending each way, which are out of the sender's balance and not yet in the receiver's.
    fn channel_reports(fake: &FakeLdkServer, user_msat: u64, from_user_msat: &[u64], to_user_msat: &[u64]) {
        let pending_msat: u64 = from_user_msat.iter().chain(to_user_msat).sum();
        let mut channel = make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 100_000_000 - user_msat - pending_msat, true,
        );
        channel.inbound_capacity_msat = user_msat;
        *fake.channels.lock().unwrap() = vec![channel];
        *fake.lightning_balances.lock().unwrap() = monitor_balances(CHANNEL_ID_HEX, (100_000_000 - user_msat - pending_msat) / 1000, from_user_msat, to_user_msat);
    }

    // What the stability loop does each minute, with the price left at $100k.
    async fn regular_ticks(mgr: &mut StableChannelManager, fake: &FakeLdkServer, count: usize) {
        let push = test_push(mgr);
        for _ in 0..count {
            mgr.reconcile_unless_hydrated(fake as &dyn LdkServerCalls, 100_000.0).await;
            mgr.run_tick(fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        }
    }

    // The channel of `settled_forwards_fixture` saved, with the event inbox attached and its books anchored on the user's 50,000 sats.
    async fn anchored_forwards_fixture() -> (StableChannelManager, FakeLdkServer) {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 0, None).unwrap();
        mgr.attach_event_inbox(std::sync::Arc::new(crate::event_inbox::Inbox::in_memory()));
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_eq!(books_state(&mgr), (50_000_000, CheckState::Ok, 0), "anchored on the second matching reading");
        (mgr, fake)
    }

    // The channel's booked balance, the state of its books check and the gap the check holds, in msat.
    fn books_state(mgr: &StableChannelManager) -> (u64, CheckState, u64) {
        let books = mgr.db.booked_balance(mgr.stable_channels[0].user_channel_id).unwrap().expect("the channel has books");
        (books.booked_user_msat, books.check.state, books.check.gap_msat)
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn a_payment_to_the_user_in_flight_does_not_look_like_a_splice() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = anchored_forwards_fixture().await;
        // 20,000 sats were spent with no forward reported or counted, while a 10,000-sat payment to the user, far above a splice's allowance, is still unclaimed.
        channel_reports(&fake, 30_000_000, &[], &[10_000_000]);
        regular_ticks(&mut mgr, &fake, 1).await;
        let check = mgr.db.booked_balance(mgr.stable_channels[0].user_channel_id).unwrap().unwrap().check;
        assert_eq!((check.state, check.direction, check.gap_msat), (CheckState::Watching, Some(GapDirection::Below), 20_000_000), "the gap is saved as usual");
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_eq!(books_state(&mgr), (50_000_000, CheckState::Paused, 20_000_000));
    }

    #[test]
    fn a_books_alarm_names_the_channel_only_when_its_id_is_known() {
        assert_eq!(with_channel_id(serde_json::json!({"user_channel_id": "7"}), ""), serde_json::json!({"user_channel_id": "7"}));
        assert_eq!(with_channel_id(serde_json::json!({"user_channel_id": "7"}), "ab"), serde_json::json!({"user_channel_id": "7", "channel_id": "ab"}));
    }

    #[tokio::test]
    async fn payment_held_across_ticks_then_failed_leaves_the_target_unchanged() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // A 20,000-sat payment is held: out of the user's balance, not in the LSP's, and listed by the node as unresolved.
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(mgr.spend_debounce.is_empty(), "sats that can still come back are not a sighting of a spend");

        // It fails and the sats come back: there was never anything to undo.
        channel_reports(&fake, 50_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty(), "nothing was spent, so there is no correction to publish");
    }

    #[tokio::test]
    async fn payment_held_across_ticks_then_settled_is_deducted_once() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);

        // It settles: the sats reach the LSP's side and the forward is reported.
        channel_reports(&fake, 30_000_000, &[], &[]);
        forward_out(&mut mgr, &fake, 20_000).await;
        assert_books(&mgr, 30.0, 30_000, 0);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 30.0, 30_000, 0);
        assert_book_sync(&fake, 30.0, 30_000);
    }

    #[tokio::test]
    async fn settled_payment_whose_event_was_missed_is_deducted_once_it_is_no_longer_held() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);

        // It settles but the forward is never reported: the balance check still finds the spend.
        channel_reports(&fake, 30_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 30.0, 30_000, 0);
        assert_book_sync(&fake, 30.0, 30_000);
    }

    #[tokio::test]
    async fn settled_spend_beside_a_held_payment_deducts_only_the_settled_part() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // 10,000 sats were spent with no forward reported, and 5,000 more are held.
        channel_reports(&fake, 35_000_000, &[5_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty(), "books above the live balance are not published");

        // The held payment fails, the balance meets the books and they are published.
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        assert_book_sync(&fake, 40.0, 40_000);
    }

    #[tokio::test]
    async fn held_payment_left_after_a_partial_deduction_is_deducted_once_when_it_settles() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 35_000_000, &[5_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 40.0, 40_000, 0);

        channel_reports(&fake, 35_000_000, &[], &[]);
        forward_out(&mut mgr, &fake, 5_000).await;
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 35.0, 35_000, 0);
        assert_book_sync(&fake, 35.0, 35_000);
    }

    #[tokio::test]
    async fn partial_deduction_rounds_the_recoverable_balance_down() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // 10,000.5 sats were spent with no forward reported, and 5,000 more are held: half a sat is all that is left of the last one.
        channel_reports(&fake, 34_999_500, &[5_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 39.999, 39_999, 0);
    }

    #[tokio::test]
    async fn payment_held_across_a_restart_then_failed_leaves_the_target_unchanged() {
        let (mgr, fake) = settled_forwards_fixture(0, 50_000);
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 0, None).unwrap();
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        let mut mgr = mgr;
        regular_ticks(&mut mgr, &fake, 1).await;

        // The daemon restarts with the payment still held: nothing it kept in memory survives.
        let mut mgr = StableChannelManager::new(mgr.db.clone(), mgr.data_dir.clone());
        mgr.reconcile_from_grpc(&fake as &dyn LdkServerCalls, 100_000.0).await;
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);

        channel_reports(&fake, 50_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        let saved = mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
        assert_eq!((saved.expected_usd, saved.backing_sats), (50.0, 50_000));
    }

    #[tokio::test]
    async fn payment_that_fails_between_the_two_node_reads_is_not_deducted() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;

        // One tick reads the channel with the payment still out and the balances just after it failed.
        *fake.lightning_balances.lock().unwrap() = monitor_balances(CHANNEL_ID_HEX, 50_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 50.0, 50_000, 0);

        // The next tick sees the sats back.
        channel_reports(&fake, 50_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(mgr.spend_debounce.is_empty());
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn held_dust_and_sub_sat_amounts_are_not_deducted() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // Two held payments: 20,000.5 sats, and a 300-sat one too small to get its own entry from the node.
        channel_reports(&fake, 29_699_500, &[20_000_500, 300_000], &[]);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn held_payment_on_a_channel_with_reserves_is_not_deducted() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        {
            // Each side's capacity leaves out the reserve it must keep: 1,000 sats for the user, 500 for the LSP.
            let mut channels = fake.channels.lock().unwrap();
            channels[0].inbound_capacity_msat -= 1_000_000;
            channels[0].counterparty_unspendable_punishment_reserve = 1_000;
            channels[0].outbound_capacity_msat -= 500_000;
            channels[0].unspendable_punishment_reserve = Some(500);
        }
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn settled_spend_smaller_than_the_reserve_is_still_deducted() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // 600 sats were spent with no forward reported, which leaves the user 49,400.
        channel_reports(&fake, 49_400_000, &[], &[]);
        {
            // Each side's capacity leaves out the reserve it must keep: 1,000 sats for the user, 500 for the LSP.
            let mut channels = fake.channels.lock().unwrap();
            channels[0].inbound_capacity_msat -= 1_000_000;
            channels[0].counterparty_unspendable_punishment_reserve = 1_000;
            channels[0].outbound_capacity_msat -= 500_000;
            channels[0].unspendable_punishment_reserve = Some(500);
        }
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 49.4, 49_400, 0);
        assert_book_sync(&fake, 49.4, 49_400);
    }

    #[tokio::test]
    async fn payment_to_the_user_in_flight_does_not_hide_a_settled_spend() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // 10,000 sats were spent with no forward reported, while two payments to the user are still unclaimed: 12,500.4 sats and a 300-sat dust one.
        channel_reports(&fake, 40_000_000, &[], &[12_500_400, 300_000]);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        assert_book_sync(&fake, 40.0, 40_000);
    }

    #[tokio::test]
    async fn payment_held_on_another_channel_does_not_hide_a_settled_spend() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[], &[]);
        *fake.lightning_balances.lock().unwrap() = monitor_balances(ROUTING_CHANNEL_HEX, 50_000, &[20_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 30.0, 30_000, 0);
        assert_book_sync(&fake, 30.0, 30_000);
    }

    #[tokio::test]
    async fn splice_out_awaiting_confirmation_is_still_deducted_after_two_ticks() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // A negotiated 20,000-sat splice-out: out of the user's balance, the LSP's unchanged, and no payment for the node to list.
        let mut channel = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true);
        channel.inbound_capacity_msat = 30_000_000;
        *fake.channels.lock().unwrap() = vec![channel];
        *fake.lightning_balances.lock().unwrap() = monitor_balances(CHANNEL_ID_HEX, 50_000, &[], &[]);

        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 30.0, 30_000, 0);
        assert_book_sync(&fake, 30.0, 30_000);
    }

    #[tokio::test]
    async fn held_payment_is_not_deducted_while_the_node_cannot_report_balances() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        fake.balances_fail.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);

        // It fails once the node can report again: the target was never touched.
        fake.balances_fail.store(false, Ordering::SeqCst);
        channel_reports(&fake, 50_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty(), "nothing was spent, so there is no correction to publish");
    }

    #[tokio::test]
    async fn held_payment_listed_once_is_not_deducted_when_later_balance_reads_fail() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        fake.balances_fail.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn held_payment_is_not_deducted_when_the_report_leaves_out_its_channel() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        // The read works but says nothing about this channel.
        fake.lightning_balances.lock().unwrap().clear();
        fake.balances_incomplete.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn settled_spend_waits_while_the_report_leaves_out_its_channel_then_is_deducted_once() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // 10,000 sats were spent with no forward reported, and the report covers only another channel.
        channel_reports(&fake, 40_000_000, &[], &[]);
        *fake.lightning_balances.lock().unwrap() = monitor_balances(ROUTING_CHANNEL_HEX, 50_000, &[], &[]);
        fake.balances_incomplete.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(mgr.spend_debounce.is_empty(), "a tick that cannot tell is not a sighting");
        assert!(fake.sends.lock().unwrap().is_empty());

        // It still takes two ticks whose report covers the channel.
        fake.balances_incomplete.store(false, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        assert_book_sync(&fake, 40.0, 40_000);
    }

    #[tokio::test]
    async fn channel_left_waiting_for_the_balance_report_raises_a_daily_alarm() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        let waiting = |events: &[(String, serde_json::Value)]| -> Vec<serde_json::Value> {
            events.iter().filter(|(event, data)| event == "LDK_CALL_FAILED" && data["op"] == "get_balances").map(|(_, data)| data.clone()).collect()
        };

        // A channel at its backing is handled as usual, so a failed read holds nothing up.
        fake.balances_fail.store(true, Ordering::SeqCst);
        stable_channels::audit::enable_test_capture();
        regular_ticks(&mut mgr, &fake, 1).await;
        let events = stable_channels::audit::drain_test_capture();
        assert!(waiting(&events).is_empty());

        // Below its backing it waits, on every tick the read fails.
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 2).await;
        let events = stable_channels::audit::drain_test_capture();
        let failed = waiting(&events);
        assert_eq!(failed.len(), 2);
        assert_eq!(failed[0]["error"], "read_failed");
        assert_eq!(failed[0]["user_channel_id"], USER_CHANNEL_ID_DECIMAL);
        assert_eq!(failed[0]["dedup_key"], failed[1]["dedup_key"], "one key a day keeps one record a day");
        assert_daily_key(&events, "LDK_CALL_FAILED");

        // The same when the read works and leaves the channel out.
        fake.balances_fail.store(false, Ordering::SeqCst);
        fake.lightning_balances.lock().unwrap().clear();
        fake.balances_incomplete.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 1).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let left_out = waiting(&events);
        assert_eq!(left_out.len(), 1);
        assert_eq!(left_out[0]["error"], "channel_not_in_report");
        assert_books(&mgr, 50.0, 50_000, 0);
    }

    #[tokio::test]
    async fn settled_spend_waits_while_the_node_cannot_report_balances_then_is_deducted_once() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[], &[]);
        fake.balances_fail.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        // At $80k the books alone would call for a top-up, but they may still hold a spend.
        let push = test_push(&mgr);
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 80_000.0).await;
        assert!(fake.sends.lock().unwrap().is_empty(), "no top-up and no SYNC while a spend cannot be told from a held payment");

        // The ticks that could not read the report were not sightings: it still takes two that can.
        fake.balances_fail.store(false, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 30.0, 30_000, 0);
        assert_book_sync(&fake, 30.0, 30_000);
    }

    #[tokio::test]
    async fn failed_balance_read_neither_counts_nor_clears_a_sighting_of_a_spend() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        fake.balances_fail.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 50.0, 50_000, 0);

        fake.balances_fail.store(false, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 30.0, 30_000, 0);
        assert_book_sync(&fake, 30.0, 30_000);
    }

    #[tokio::test]
    async fn channel_at_its_backing_is_still_topped_up_when_the_node_cannot_report_balances() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        fake.balances_fail.store(true, Ordering::SeqCst);
        // At $80k the $50 target needs 62,500 sats against 50,000 of backing.
        let push = test_push(&mgr);
        mgr.reconcile_unless_hydrated(&fake as &dyn LdkServerCalls, 80_000.0).await;
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 80_000.0).await;
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "a balance that covers the backing needs no report on held payments");
        assert_eq!(sends[0].amount_msat, 12_500_000);
    }

    #[tokio::test]
    async fn unsigned_pay_back_is_matched_after_ticks_that_could_not_read_balances() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        regular_ticks(&mut mgr, &fake, 1).await;
        // 10,000 sats are spent with no event while the node cannot report balances.
        fake.balances_fail.store(true, Ordering::SeqCst);
        channel_reports(&fake, 40_000_000, &[], &[]);
        let push = test_push(&mgr);
        for _ in 0..2 {
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 110_000.0).await;
        }
        // Above par at $110k, the wallet pays 4,545 sats back with the unsigned marker.
        channel_reports(&fake, 35_455_000, &[], &[]);
        mgr.handle_payment_received(vec![stability_marker()], Some("unsigned-pay-back".to_owned()), Some(4_545_000), &fake as &dyn LdkServerCalls, 110_000.0).await;
        assert_books(&mgr, 50.0, 45_455, 0);

        // Only the 10,000 sats that were spent come off: $11 at $110k.
        fake.balances_fail.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 110_000.0).await;
        }
        assert_books(&mgr, 39.0, 35_455, 0);
    }

    #[tokio::test]
    async fn unsigned_pay_back_beside_a_held_payment_is_matched_after_ticks_that_could_not_read_balances() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        regular_ticks(&mut mgr, &fake, 1).await;
        fake.balances_fail.store(true, Ordering::SeqCst);
        channel_reports(&fake, 40_000_000, &[10_000_000], &[]);
        let push = test_push(&mgr);
        for _ in 0..2 {
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 110_000.0).await;
        }
        channel_reports(&fake, 35_455_000, &[10_000_000], &[]);
        mgr.handle_payment_received(vec![stability_marker()], Some("unsigned-pay-back".to_owned()), Some(4_545_000), &fake as &dyn LdkServerCalls, 110_000.0).await;
        fake.balances_fail.store(false, Ordering::SeqCst);
        for _ in 0..3 {
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 110_000.0).await;
        }
        assert_books(&mgr, 50.0, 45_455, 0);

        // The held payment fails: the pay-back was the only sats that left.
        channel_reports(&fake, 45_455_000, &[], &[]);
        for _ in 0..3 {
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 110_000.0).await;
        }
        assert_books(&mgr, 50.0, 45_455, 0);
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn queued_sync_is_held_back_while_a_gap_sits_behind_unreadable_balances() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // A retried SYNC is rebuilt from the saved books.
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 0, None).unwrap();
        regular_ticks(&mut mgr, &fake, 1).await;
        // 20,000 sats leave the balance while the node cannot report balances.
        fake.balances_fail.store(true, Ordering::SeqCst);
        channel_reports(&fake, 30_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;

        let uid = mgr.stable_channels[0].user_channel_id;
        mgr.startup_sync_pending.insert(uid);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert!(fake.sends.lock().unwrap().is_empty(), "books the live balance no longer covers are not published");
        assert_books(&mgr, 50.0, 50_000, 0);
    }

    #[tokio::test]
    async fn wake_pass_leaves_a_gap_alone_when_the_node_cannot_report_balances() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        let uid = mgr.stable_channels[0].user_channel_id;
        assert_eq!(mgr.spend_debounce.get(&uid).map(|check| check.sightings), Some(1));

        fake.balances_fail.store(true, Ordering::SeqCst);
        mgr.run_tick_plan(&fake as &dyn LdkServerCalls, 80_000.0, TickScope::WokenPeer(COUNTERPARTY_HEX)).await;
        assert!(fake.sends.lock().unwrap().is_empty(), "no top-up from a wake pass that cannot tell a held payment from a spend");
        assert_eq!(mgr.spend_debounce.get(&uid).map(|check| check.sightings), Some(1), "the count is left to the regular tick");
        assert_books(&mgr, 50.0, 50_000, 0);
    }

    #[tokio::test]
    async fn tick_that_explains_the_gap_restarts_the_count() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // A sighting: the payment is out of the balance and the node does not list it yet.
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        *fake.lightning_balances.lock().unwrap() = monitor_balances(CHANNEL_ID_HEX, 50_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        let uid = mgr.stable_channels[0].user_channel_id;
        assert_eq!(mgr.spend_debounce.get(&uid).map(|check| check.sightings), Some(1));

        // The next tick sees it listed, so the gap is explained.
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert!(mgr.spend_debounce.is_empty(), "an explained gap ends the run of sightings");

        // A later read that misses it again is a first sighting, not the second.
        *fake.lightning_balances.lock().unwrap() = monitor_balances(CHANNEL_ID_HEX, 50_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 50.0, 50_000, 0);
    }

    // A payment to the user forwarded in from a routing channel, after which the user side holds `user_msat`.
    async fn forward_in(mgr: &mut StableChannelManager, fake: &FakeLdkServer, msat: u64, user_msat: u64) {
        channel_reports(fake, user_msat, &[], &[]);
        mgr.handle_payment_forwarded(
            "77162951604739255617201343530838311422".to_string(), Some(USER_CHANNEL_ID_DECIMAL.to_string()),
            ROUTING_CHANNEL_HEX.to_string(), CHANNEL_ID_HEX.to_string(),
            ROUTING_PEER_HEX.to_string(), COUNTERPARTY_HEX.to_string(),
            msat, Some(0), None, true, fake as &dyn LdkServerCalls, 100_000.0,
        ).await;
    }

    #[tokio::test]
    async fn receive_after_a_sighting_does_not_cover_the_spend_it_saw() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // 10,000 sats were spent with no forward reported.
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        // The user receives 10,000 sats before the second tick.
        forward_in(&mut mgr, &fake, 10_000_000, 50_000_000).await;
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 10_000);
        assert_book_sync(&fake, 40.0, 40_000);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 40.0, 40_000, 10_000);
        assert!(mgr.spend_debounce.is_empty());
    }

    #[tokio::test]
    async fn balance_back_with_no_receive_reported_ends_the_check() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        // The sats come back with no forward: a payment the node had not listed yet failed.
        channel_reports(&fake, 50_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(mgr.spend_debounce.is_empty());
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn receive_while_balance_reads_fail_does_not_cover_a_spend_already_seen() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        fake.balances_fail.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 3).await;
        forward_in(&mut mgr, &fake, 10_000_000, 50_000_000).await;
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        fake.balances_fail.store(false, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 10_000);
    }

    #[tokio::test]
    async fn native_spend_left_unbooked_during_a_check_uses_the_received_sats() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // A 10,000-sat payment the node does not list yet is seen once.
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        // 20,000 sats come in and the payment fails, so 30,000 are native.
        forward_in(&mut mgr, &fake, 20_000_000, 60_000_000).await;
        channel_reports(&fake, 70_000_000, &[], &[]);
        // 15,000 of them go out, but the forward handler cannot read the channel list.
        channel_reports(&fake, 55_000_000, &[], &[]);
        fake.list_channels_fails.store(true, Ordering::SeqCst);
        forward_out(&mut mgr, &fake, 15_000).await;
        fake.list_channels_fails.store(false, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(mgr.spend_debounce.is_empty());
    }

    #[tokio::test]
    async fn spend_of_received_sats_with_no_gap_seen_stays_native() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 0, None).unwrap();
        mgr.reconcile_from_grpc(&fake as &dyn LdkServerCalls, 100_000.0).await;
        forward_in(&mut mgr, &fake, 20_000_000, 70_000_000).await;
        // 15,000 go out while the forward handler cannot read the channel list.
        channel_reports(&fake, 55_000_000, &[], &[]);
        fake.list_channels_fails.store(true, Ordering::SeqCst);
        forward_out(&mut mgr, &fake, 15_000).await;
        fake.list_channels_fails.store(false, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        assert!(mgr.spend_debounce.is_empty());
    }

    #[tokio::test]
    async fn second_sighting_charges_no_more_than_the_first_saw() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        // A 5,000-sat payment then leaves the balance before the node lists it.
        channel_reports(&fake, 35_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        // It fails and its sats come back.
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 40.0, 40_000, 0);
    }

    #[tokio::test]
    async fn gap_beyond_the_first_sighting_stays_checked_after_the_deduction() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // Two spends go unreported: 10,000 sats before the first tick and 5,000 before the second.
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        channel_reports(&fake, 35_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        // The user receives 5,000 sats before the next tick.
        forward_in(&mut mgr, &fake, 5_000_000, 40_000_000).await;
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 35.0, 35_000, 5_000);
        regular_ticks(&mut mgr, &fake, 2).await;
        assert_books(&mgr, 35.0, 35_000, 5_000);
    }

    #[tokio::test]
    async fn sats_received_before_the_second_tick_can_cover_what_only_it_saw() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        // 3,000 sats come in, then 5,000 go out unreported, before the second tick: the 3,000 pay for part of it.
        forward_in(&mut mgr, &fake, 3_000_000, 43_000_000).await;
        channel_reports(&fake, 38_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 38.0, 38_000, 0);
        assert!(mgr.spend_debounce.is_empty());
    }

    #[tokio::test]
    async fn wake_pass_leaves_a_seen_gap_alone_when_received_sats_raise_the_balance() {
        let (mut mgr, fake) = check_open_with_a_receive().await;
        // At $80k the undeducted $50 would call for a top-up.
        mgr.run_tick_plan(&fake as &dyn LdkServerCalls, 80_000.0, TickScope::WokenPeer(COUNTERPARTY_HEX)).await;
        assert_eq!(top_ups_sent(&fake), 0, "no top-up on a target a seen spend may still cut");
        let uid = mgr.stable_channels[0].user_channel_id;
        assert_eq!(mgr.spend_debounce.get(&uid).map(|check| check.sightings), Some(1));
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 20_000);
    }

    #[tokio::test]
    async fn gap_beyond_the_first_sighting_stays_checked_across_a_failed_save() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 0, None).unwrap();
        let conn = save_test_connection(&mgr);
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        channel_reports(&fake, 35_000_000, &[], &[]);
        conn.execute_batch(
            "CREATE TRIGGER reject_book_save BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'CHANNEL_ACCOUNTING_STATE_COMMITTED'
             BEGIN SELECT RAISE(ABORT, 'forced ledger failure'); END;",
        )
        .unwrap();
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 50.0, 50_000, 0);
        conn.execute_batch("DROP TRIGGER reject_book_save").unwrap();
        forward_in(&mut mgr, &fake, 5_000_000, 40_000_000).await;
        // The first tick saves the $40 correction, the next sees the rest of the gap again.
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 35.0, 35_000, 5_000);
    }

    #[tokio::test]
    async fn forward_that_explains_a_sighting_ends_the_check() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // A tick runs between a payment settling and its forward event.
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        forward_out(&mut mgr, &fake, 10_000).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        assert!(mgr.spend_debounce.is_empty(), "the event explains what the tick saw");
        // A later 5,000-sat gap is a first sighting, not the second.
        channel_reports(&fake, 35_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 40.0, 40_000, 0);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 35.0, 35_000, 0);
    }

    #[tokio::test]
    async fn forward_beside_an_unexplained_gap_keeps_the_check() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        // Another 5,000 sats go out with their event; the missed 10,000 are still unexplained.
        channel_reports(&fake, 35_000_000, &[], &[]);
        forward_out(&mut mgr, &fake, 5_000).await;
        assert_books(&mgr, 45.0, 45_000, 0);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert_books(&mgr, 35.0, 35_000, 0);
    }

    #[tokio::test]
    async fn spend_during_a_check_uses_the_received_sats_first() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        // 10,000 sats spent with no forward reported, seen once.
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        // 15,000 sats come in, then 8,000 go out with their event, so 7,000 of the received sats are left.
        forward_in(&mut mgr, &fake, 15_000_000, 55_000_000).await;
        channel_reports(&fake, 47_000_000, &[], &[]);
        forward_out(&mut mgr, &fake, 8_000).await;
        regular_ticks(&mut mgr, &fake, 1).await;
        // Only the missed $10 comes off the target.
        assert_books(&mgr, 40.0, 40_000, 7_000);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_books(&mgr, 40.0, 40_000, 7_000);
    }

    // The wallet spent $10 with no forward reported, a tick saw it, then 20,000 sats came in.
    async fn check_open_with_a_receive() -> (StableChannelManager, FakeLdkServer) {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 0, None).unwrap();
        channel_reports(&fake, 40_000_000, &[], &[]);
        regular_ticks(&mut mgr, &fake, 1).await;
        forward_in(&mut mgr, &fake, 20_000_000, 60_000_000).await;
        (mgr, fake)
    }

    #[tokio::test]
    async fn correlated_trade_made_during_a_check_is_not_cut_by_it() {
        let (mut mgr, fake) = check_open_with_a_receive().await;
        let envelope = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &"d".repeat(64), 55.0, 100_000.0);
        let fee = expected_trade_fee_msat(50.0, 55.0, 100_000.0).unwrap();
        mgr.handle_trade_payment(&envelope, Some(&"e".repeat(64)), Some(fee), &fake, 100_000.0).await;
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 55.0);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 55.0, "the trade's target stands");
    }

    #[tokio::test]
    async fn signed_pay_back_during_a_check_leaves_the_spend_it_saw() {
        let (mut mgr, fake) = check_open_with_a_receive().await;
        // At $110k the books read above par, and the wallet pays back 4,545 sats.
        wallet_pays_back(&mut mgr, &fake, "c2", 4_545, 55_455, 110_000.0).await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 45_455);
        assert_eq!(mgr.spend_debounce.len(), 1, "the received sats do not cover the gap");
        regular_ticks(&mut mgr, &fake, 1).await;
        assert!((mgr.stable_channels[0].expected_usd.0 - 40.0).abs() < 1e-6, "{}", mgr.stable_channels[0].expected_usd.0);
    }

    #[tokio::test]
    async fn unsigned_pay_back_during_a_check_leaves_the_spend_it_saw() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (mut mgr, fake) = check_open_with_a_receive().await;
        // A tick that cannot read the balance report notes the balance the received sats raised.
        fake.balances_fail.store(true, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 1).await;
        // At $110k the books read above par, and the wallet pays back 4,545 sats with the unsigned marker.
        set_receiver_sats(&fake, 55_455);
        mgr.handle_payment_received(
            vec![stability_marker()], Some("pay-back-unsigned".to_string()), Some(4_545_000),
            &fake as &dyn LdkServerCalls, 110_000.0,
        ).await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 45_455);
        assert_eq!(mgr.spend_debounce.len(), 1, "the received sats do not cover the gap");
        fake.balances_fail.store(false, Ordering::SeqCst);
        regular_ticks(&mut mgr, &fake, 1).await;
        assert!((mgr.stable_channels[0].expected_usd.0 - 40.0).abs() < 1e-6, "{}", mgr.stable_channels[0].expected_usd.0);
    }

    #[tokio::test]
    async fn operator_target_set_during_a_check_is_not_cut_by_it() {
        let (mut mgr, fake) = check_open_with_a_receive().await;
        let outcome = mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(55.0), None, &fake, 100_000.0).await;
        assert!(outcome.ok, "{}", outcome.status);
        regular_ticks(&mut mgr, &fake, 3).await;
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 55.0, "the operator's target stands");
    }

    #[tokio::test]
    async fn wake_pass_tops_up_a_channel_whose_only_gap_is_a_held_payment() {
        let (mut mgr, fake) = settled_forwards_fixture(0, 50_000);
        channel_reports(&fake, 30_000_000, &[20_000_000], &[]);

        // At $80k the $50 target needs 62,500 sats against 50,000 of backing.
        mgr.run_tick_plan(&fake as &dyn LdkServerCalls, 80_000.0, TickScope::WokenPeer(COUNTERPARTY_HEX)).await;
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "the held payment is not a spend, so the woken peer is topped up");
        assert_eq!(sends[0].amount_msat, 12_500_000);
    }

    #[tokio::test]
    async fn reconcile_hydrates_channel_with_decimal_user_channel_id() {
        let mut mgr = make_manager();
        // Persist a row whose user_channel_id is the realistic decimal form.
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 12.0, 30_000, 5_000, Some("dec")).unwrap();

        // The live channel reports the SAME decimal user_channel_id (as real gRPC does).
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.reconcile_from_grpc(&fake as &dyn LdkServerCalls, 100_000.0).await;

        assert_eq!(mgr.stable_channels.len(), 1, "decimal-id channel MUST hydrate (not be dropped)");
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 12.0);
        // The in-memory u128 must equal the decimal parse, not a hex misparse.
        assert_eq!(mgr.stable_channels[0].user_channel_id, 189476124653200987495269098788434301048u128);
    }

    #[test]
    fn parse_user_channel_id_prefers_decimal() {
        assert_eq!(parse_user_channel_id("189476124653200987495269098788434301048"),
                   Some(189476124653200987495269098788434301048u128));
        // hex fallback still works for 0x-prefixed values
        assert_eq!(parse_user_channel_id("0x01"), Some(1));
    }

    #[tokio::test]
    async fn send_sync_message_keysends_signed_tlv() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![]);
        mgr.db
            .save_channel("sync-channel", "7", 25.0, 31_250, 0, None)
            .unwrap();
        assert!(
            mgr.send_sync_message(
                &fake as &dyn LdkServerCalls,
                7u128,
                CHANNEL_ID_HEX,
                25.0,
                31_250,
                COUNTERPARTY_HEX,
            )
            .await
        );

        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].amount_msat, 1);
        assert_eq!(sends[0].node_id, COUNTERPARTY_HEX);
        assert_eq!(sends[0].custom_tlvs.len(), 1);
        assert_eq!(
            sends[0].custom_tlvs[0].type_num,
            stable_channels::constants::STABLE_CHANNEL_TLV_TYPE
        );
        assert_eq!(fake.sign_calls.lock().unwrap().len(), 1);

        let raw = std::str::from_utf8(sends[0].custom_tlvs[0].value.as_ref()).unwrap();
        let env = crate::messages::parse_envelope(raw).unwrap();
        assert_eq!(env.signature, "fake-sig");
        let v: serde_json::Value = serde_json::from_str(&env.payload).unwrap();
        assert_eq!(v["type"], "SYNC_V1");
        assert_eq!(v["channel_id"], CHANNEL_ID_HEX);
        assert_eq!(v["user_channel_id"], "7");
        assert_eq!(v["expected_usd"], 25.0);
        assert_eq!(v["backing_sats"], 31_250);
        assert_eq!(v["sync_version"], 1);
        assert_eq!(mgr.db.get_sync_version("7").unwrap(), Some(1));
    }

    async fn sync_delivery_fixture() -> (tempfile::TempDir, StableChannelManager, FakeLdkServer) {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path()).unwrap());
        db.save_channel(CHANNEL_ID_HEX, "7", 25.0, 31_250, 18_750, None).unwrap();
        let mut mgr = StableChannelManager::new(db, dir.path().to_path_buf());
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, "7", COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.reconcile_from_grpc(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1);
        (dir, mgr, fake)
    }

    async fn dispatch_sync_outcome(
        mgr: &mut StableChannelManager,
        fake: &FakeLdkServer,
        payment_id: &str,
        succeeded: bool,
    ) -> crate::event_loop::DispatchOutcome {
        use ldk_server_client::ldk_server_grpc::events::{
            event_envelope::Event, PaymentFailed, PaymentSuccessful,
        };
        let payment = Some(GrpcPayment {
            payment_id: payment_id.into(),
            amount_msat: Some(1),
            direction: 1,
            status: if succeeded { PaymentStatus::Succeeded } else { PaymentStatus::Failed } as i32,
            ..Default::default()
        });
        let event = if succeeded {
            Event::PaymentSuccessful(PaymentSuccessful {
                payment_id: payment_id.into(),
                payment,
                ..Default::default()
            })
        } else {
            Event::PaymentFailed(PaymentFailed { payment_id: payment_id.into(), payment, reason: None })
        };
        let db = mgr.db.clone();
        crate::event_loop::dispatch_event(Some(event), mgr, &db, fake, 80_000.0, None).await
    }

    fn sent_sync_payload(fake: &FakeLdkServer, index: usize) -> serde_json::Value {
        let sends = fake.sends.lock().unwrap();
        let raw = std::str::from_utf8(sends[index].custom_tlvs[0].value.as_ref()).unwrap();
        let envelope = crate::messages::parse_envelope(raw).unwrap();
        assert_eq!(envelope.signature, "fake-sig");
        serde_json::from_str(&envelope.payload).unwrap()
    }

    #[tokio::test]
    async fn sync_delivery_failure_retries_committed_books_until_delivered() {
        let (_dir, mut mgr, fake) = sync_delivery_fixture().await;
        assert_eq!(mgr.db.list_pending_settlements().unwrap().len(), 1);
        assert_eq!(dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await,
            crate::event_loop::DispatchOutcome::Continue);
        assert_eq!(mgr.db.list_failed_sync_channels().unwrap(), vec!["7"]);

        mgr.db.save_channel(CHANNEL_ID_HEX, "7", 12.0, 15_000, 35_000, None).unwrap();
        // Simulate a later in-memory correction whose database save failed (#321). Neither
        // this state nor the original failed payload may become the retry's balance.
        mgr.stable_channels[0].expected_usd = USD(99.0);
        mgr.stable_channels[0].backing_sats = 90_000;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        let retry = sent_sync_payload(&fake, 1);
        assert_eq!(retry["type"], "SYNC_V1");
        assert_eq!(retry["expected_usd"], 12.0);
        assert_eq!(retry["backing_sats"], 15_000);
        assert_eq!(retry["sync_version"], 2);
        assert_eq!(mgr.db.list_pending_settlements().unwrap(),
            vec![("fake-payment-id-2".into(), "sync".into())]);

        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "pending attempt must not be duplicated");
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-2", true).await;
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "delivered correction stops retries");
        assert!(mgr.db.list_pending_settlements().unwrap().is_empty());
        assert!(mgr.db.list_failed_sync_channels().unwrap().is_empty());
        let books = mgr.db.load_channel("7").unwrap().unwrap();
        assert_eq!((books.expected_usd, books.backing_sats, books.native_sats), (12.0, 15_000, 35_000));
    }

    #[tokio::test]
    async fn sync_delivery_older_outcomes_cannot_override_newer_attempts() {
        let (_dir, mut mgr, fake) = sync_delivery_fixture().await;
        assert!(mgr.send_sync_message(&fake, 7, CHANNEL_ID_HEX, 25.0, 31_250, COUNTERPARTY_HEX).await);
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "newer pending SYNC supersedes old failure");

        assert!(mgr.send_sync_message(&fake, 7, CHANNEL_ID_HEX, 25.0, 31_250, COUNTERPARTY_HEX).await);
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-3", false).await;
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-2", true).await;
        assert_eq!(mgr.db.list_failed_sync_channels().unwrap(), vec!["7"],
            "older success must not clear the latest failed correction");
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 4);
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-4", true).await;
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-3", false).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 4);
    }

    #[tokio::test]
    async fn sync_delivery_poll_recovers_missed_failure_and_success_events() {
        let (_dir, mut mgr, fake) = sync_delivery_fixture().await;
        fake.payments.lock().unwrap().push(GrpcPayment {
            payment_id: "fake-payment-id".into(), status: PaymentStatus::Pending as i32,
            direction: 1, amount_msat: Some(1), ..Default::default()
        });
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1);
        fake.payments.lock().unwrap()[0].status = PaymentStatus::Failed as i32;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2);
        fake.payments.lock().unwrap().push(GrpcPayment {
            payment_id: "fake-payment-id-2".into(), status: PaymentStatus::Succeeded as i32,
            direction: 1, amount_msat: Some(1), ..Default::default()
        });
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert!(mgr.db.list_pending_settlements().unwrap().is_empty());
        assert!(mgr.db.list_failed_sync_channels().unwrap().is_empty());
        assert_eq!(fake.sends.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sync_delivery_failure_survives_restart_and_reconnect_backfill() {
        let (dir, mut mgr, fake) = sync_delivery_fixture().await;
        fake.payments.lock().unwrap().push(GrpcPayment {
            payment_id: "fake-payment-id".into(), status: PaymentStatus::Failed as i32,
            direction: 1, amount_msat: Some(1), ..Default::default()
        });
        let counts = crate::backfill::reconcile_event_history(&fake, &mgr.db, None).await;
        assert!(counts.settlement_outcomes_safe);
        assert_eq!(mgr.db.list_failed_sync_channels().unwrap(), vec!["7"]);
        drop(mgr);
        let db = Arc::new(Database::open(dir.path()).unwrap());
        assert_eq!(db.list_failed_sync_channels().unwrap(), vec!["7"]);
        mgr = StableChannelManager::new(db, dir.path().to_path_buf());
        mgr.reconcile_from_grpc(&fake, 80_000.0).await;
        assert_eq!(sent_sync_payload(&fake, 1)["sync_version"], 2);
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-2", true).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sync_delivery_db_failure_keeps_outcome_retryable() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (dir, mut mgr, fake) = sync_delivery_fixture().await;
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        conn.execute_batch("CREATE TRIGGER fail_sync_outcome BEFORE UPDATE OF outcome ON settlement_payments
            BEGIN SELECT RAISE(FAIL, 'injected outcome failure'); END;").unwrap();
        assert_eq!(dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await,
            crate::event_loop::DispatchOutcome::Reconcile);
        assert_eq!(mgr.db.list_pending_settlements().unwrap().len(), 1);
        assert!(mgr.db.list_failed_sync_channels().unwrap().is_empty());
        conn.execute_batch("DROP TRIGGER fail_sync_outcome;").unwrap();
        fake.payments.lock().unwrap().push(GrpcPayment {
            payment_id: "fake-payment-id".into(), status: PaymentStatus::Failed as i32,
            direction: 1, amount_msat: Some(1), ..Default::default()
        });
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn sync_delivery_failed_attempt_registration_is_retried() {
        let (dir, mut mgr, fake) = sync_delivery_fixture().await;
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await;
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        conn.execute_batch("CREATE TRIGGER fail_sync_record BEFORE INSERT ON settlement_payments
            WHEN NEW.kind = 'sync' BEGIN SELECT RAISE(FAIL, 'injected record failure'); END;").unwrap();
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2);
        assert!(mgr.startup_sync_pending.contains(&7));
        assert_eq!(mgr.db.list_failed_sync_channels().unwrap(), vec!["7"]);
        conn.execute_batch("DROP TRIGGER fail_sync_record;").unwrap();
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(sent_sync_payload(&fake, 2)["sync_version"], 3);
        assert!(!mgr.startup_sync_pending.contains(&7));
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-3", true).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 3);
    }

    #[tokio::test]
    async fn sync_delivery_does_not_retry_closed_channels_or_other_payment_kinds() {
        let (_dir, mut mgr, fake) = sync_delivery_fixture().await;
        mgr.db.record_settlement_with_channel("trade-response", "trade", "7").unwrap();
        mgr.db.record_settlement_with_channel("stability", "stability", "7").unwrap();
        dispatch_sync_outcome(&mut mgr, &fake, "trade-response", false).await;
        dispatch_sync_outcome(&mut mgr, &fake, "stability", false).await;
        dispatch_sync_outcome(&mut mgr, &fake, "unrelated", false).await;
        assert!(mgr.db.list_failed_sync_channels().unwrap().is_empty());
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await;
        mgr.handle_channel_closed(CHANNEL_ID_HEX.into(), "7".into(), None, None, 0, None);
        assert!(mgr.db.list_failed_sync_channels().unwrap().is_empty());
        fake.channels.lock().unwrap().clear();
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1);
    }

    #[test]
    fn sync_retry_delay_is_immediate_once_then_doubles_to_a_cap() {
        assert_eq!(sync_retry_delay_secs(0), 0);
        assert_eq!(sync_retry_delay_secs(1), 0);
        assert_eq!(sync_retry_delay_secs(2), SYNC_RETRY_BACKOFF_BASE_SECS);
        assert_eq!(sync_retry_delay_secs(3), 2 * SYNC_RETRY_BACKOFF_BASE_SECS);
        assert_eq!(sync_retry_delay_secs(7), 32 * SYNC_RETRY_BACKOFF_BASE_SECS);
        assert_eq!(sync_retry_delay_secs(8), SYNC_RETRY_BACKOFF_MAX_SECS);
        assert_eq!(sync_retry_delay_secs(64), SYNC_RETRY_BACKOFF_MAX_SECS);
        assert_eq!(sync_retry_delay_secs(u64::MAX), SYNC_RETRY_BACKOFF_MAX_SECS);
    }

    fn age_sync_attempts(dir: &tempfile::TempDir, secs: i64) {
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        conn.execute(
            "UPDATE settlement_payments SET recorded_at = recorded_at - ?1 WHERE kind = 'sync'",
            rusqlite::params![secs],
        ).unwrap();
    }

    #[tokio::test]
    async fn sync_retry_waits_until_the_channel_is_usable() {
        let (_dir, mut mgr, fake) = sync_delivery_fixture().await;
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await;
        fake.channels.lock().unwrap()[0].is_usable = false;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "no attempt while the peer is offline");
        assert_eq!(mgr.db.get_sync_version("7").unwrap(), Some(1), "no version consumed offline");
        assert!(mgr.startup_sync_pending.contains(&7), "the obligation stays queued");
        fake.channels.lock().unwrap()[0].is_usable = true;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2);
        assert_eq!(sent_sync_payload(&fake, 1)["sync_version"], 2);
    }

    #[tokio::test]
    async fn a_peer_refusing_1_msat_htlcs_is_audited_once_and_syncs_resume_when_it_relents() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, mut mgr, fake) = sync_delivery_fixture().await;
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await;
        fake.channels.lock().unwrap()[0].next_outbound_htlc_minimum_msat = 1_000;
        stable_channels::audit::enable_test_capture();
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let blocked: Vec<_> = events.iter().filter(|(event, _)| event == "SYNC_RETRY_BLOCKED").collect();
        assert_eq!(blocked.len(), 1, "audited once, not every tick");
        assert_eq!(blocked[0].1["user_channel_id"], "7");
        assert_eq!(blocked[0].1["next_outbound_htlc_minimum_msat"], 1_000);
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "no attempt the peer would refuse");
        assert!(mgr.startup_sync_pending.contains(&7), "the obligation stays queued");
        fake.channels.lock().unwrap()[0].next_outbound_htlc_minimum_msat = 0;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "the SYNC goes out once the peer relents");
        assert!(mgr.sync_retry_blocked_reported.is_empty(), "a later block is audited again");
    }

    #[tokio::test]
    async fn a_channel_without_outbound_liquidity_is_audited_once_as_blocked() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let (_dir, mut mgr, fake) = sync_delivery_fixture().await;
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await;
        fake.channels.lock().unwrap()[0].next_outbound_htlc_limit_msat = 0;
        stable_channels::audit::enable_test_capture();
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let blocked: Vec<_> = events.iter().filter(|(event, _)| event == "SYNC_RETRY_BLOCKED").collect();
        assert_eq!(blocked.len(), 1, "audited once, not every tick");
        assert_eq!(blocked[0].1["reason"], "no_outbound_liquidity");
        assert_eq!(blocked[0].1["next_outbound_htlc_limit_msat"], 0);
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "no attempt without liquidity");
    }

    #[tokio::test]
    async fn sync_retry_backs_off_after_repeated_delivery_failures() {
        let (dir, mut mgr, fake) = sync_delivery_fixture().await;
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id", false).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "the first retry is immediate");
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-2", false).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "the second retry waits one backoff step");
        age_sync_attempts(&dir, SYNC_RETRY_BACKOFF_BASE_SECS as i64);
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 3);
        dispatch_sync_outcome(&mut mgr, &fake, "fake-payment-id-3", false).await;
        age_sync_attempts(&dir, SYNC_RETRY_BACKOFF_BASE_SECS as i64);
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 3, "the third retry waits twice the base");
        age_sync_attempts(&dir, SYNC_RETRY_BACKOFF_BASE_SECS as i64);
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 4);
        assert_eq!(sent_sync_payload(&fake, 3)["sync_version"], 4);
    }

    #[tokio::test]
    async fn sync_retry_stops_at_the_attempt_cap_until_a_sync_is_delivered() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        stable_channels::audit::enable_test_capture();
        let (dir, mut mgr, fake) = sync_delivery_fixture().await;
        let mut newest = "fake-payment-id".to_string();
        for attempt in 1..SYNC_RETRY_MAX_ATTEMPTS {
            dispatch_sync_outcome(&mut mgr, &fake, &newest, false).await;
            age_sync_attempts(&dir, SYNC_RETRY_BACKOFF_MAX_SECS as i64);
            mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
            assert_eq!(fake.sends.lock().unwrap().len() as u64, attempt + 1, "attempt {attempt} retried");
            newest = format!("fake-payment-id-{}", attempt + 1);
        }
        dispatch_sync_outcome(&mut mgr, &fake, &newest, false).await;
        age_sync_attempts(&dir, SYNC_RETRY_BACKOFF_MAX_SECS as i64);
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len() as u64, SYNC_RETRY_MAX_ATTEMPTS, "no attempt past the cap");
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let exhausted: Vec<_> = events.iter().filter(|(event, _)| event == "SYNC_RETRY_EXHAUSTED").collect();
        assert_eq!(exhausted.len(), 1, "exhaustion is audited once, not every tick");
        assert_eq!(exhausted[0].1["user_channel_id"], "7");

        assert!(mgr.send_sync_message(&fake, 7, CHANNEL_ID_HEX, 25.0, 31_250, COUNTERPARTY_HEX).await);
        let delivered = format!("fake-payment-id-{}", SYNC_RETRY_MAX_ATTEMPTS + 1);
        dispatch_sync_outcome(&mut mgr, &fake, &delivered, true).await;
        assert!(mgr.send_sync_message(&fake, 7, CHANNEL_ID_HEX, 25.0, 31_250, COUNTERPARTY_HEX).await);
        let failed = format!("fake-payment-id-{}", SYNC_RETRY_MAX_ATTEMPTS + 2);
        dispatch_sync_outcome(&mut mgr, &fake, &failed, false).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len() as u64, SYNC_RETRY_MAX_ATTEMPTS + 3,
            "retries resume once a SYNC is delivered");
    }

    const ROUTING_CHANNEL_HEX: &str = "7c1d0e6b2a9f4c3e8d5b0a1f6e2c9d4b3a8f7e6d5c4b3a2918f7e6d5c4b3a291";
    const ROUTING_PEER_HEX: &str = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";

    fn sync_manager(channels: &[(&str, &str, f64)]) -> (tempfile::TempDir, StableChannelManager) {
        let dir = tempdir().unwrap();
        let db = Arc::new(Database::open(dir.path()).unwrap());
        for (channel_id, uid, expected_usd) in channels {
            let backing = if *expected_usd > 0.0 { 31_250 } else { 0 };
            db.save_channel(channel_id, uid, *expected_usd, backing, 18_750, None).unwrap();
        }
        let mgr = StableChannelManager::new(db, dir.path().to_path_buf());
        (dir, mgr)
    }

    #[tokio::test]
    async fn startup_sync_skips_channels_without_a_stable_position() {
        let (_dir, mut mgr) = sync_manager(&[(CHANNEL_ID_HEX, "7", 25.0), (ROUTING_CHANNEL_HEX, "8", 0.0)]);
        let fake = FakeLdkServer::new(vec![
            make_channel(CHANNEL_ID_HEX, "7", COUNTERPARTY_HEX, 100_000, 50_000_000, true),
            make_channel(ROUTING_CHANNEL_HEX, "8", ROUTING_PEER_HEX, 170_000, 20_000_000, true),
        ]);
        mgr.reconcile_from_grpc(&fake, 80_000.0).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "only the channel with a stable position gets the startup SYNC");
        assert_eq!(sends[0].node_id, COUNTERPARTY_HEX);
    }

    #[tokio::test]
    async fn sync_waits_while_the_lsp_has_nothing_to_send() {
        let (_dir, mut mgr) = sync_manager(&[(CHANNEL_ID_HEX, "7", 25.0)]);
        // Usable, but every sat sits on the user's side: not even a 1-msat keysend can leave.
        let fake = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, "7", COUNTERPARTY_HEX, 100_000, 0, true)]);
        mgr.reconcile_from_grpc(&fake, 80_000.0).await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert!(fake.sends.lock().unwrap().is_empty(), "no SYNC is attempted without outbound liquidity");
        *fake.channels.lock().unwrap() = vec![make_channel(CHANNEL_ID_HEX, "7", COUNTERPARTY_HEX, 100_000, 50_000_000, true)];
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "the queued SYNC goes out once the LSP can send");
        assert_eq!(sent_sync_payload(&fake, 0)["sync_version"], 1, "waiting consumed no version");
    }

    #[tokio::test]
    async fn refused_sync_sends_back_off_and_stop_at_the_cap() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        stable_channels::audit::enable_test_capture();
        let (dir, mut mgr) = sync_manager(&[(CHANNEL_ID_HEX, "7", 25.0)]);
        let fake = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, "7", COUNTERPARTY_HEX, 100_000, 50_000_000, true)])
            .with_send_failure();
        let refused = |events: &[(String, serde_json::Value)]| {
            events.iter().filter(|(event, data)| event == "SYNC_MESSAGE_FAILED" && data["stage"] == "send").count() as u64
        };
        mgr.reconcile_from_grpc(&fake, 80_000.0).await;
        for _ in 0..3 {
            mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        }
        let mut events = stable_channels::audit::drain_test_capture();
        assert_eq!(refused(&events), 2, "an instantly refused SYNC backs off like a failed one");
        for _ in 0..(2 * SYNC_RETRY_MAX_ATTEMPTS) {
            age_sync_attempts(&dir, SYNC_RETRY_BACKOFF_MAX_SECS as i64);
            mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        }
        events.extend(stable_channels::audit::drain_test_capture());
        stable_channels::audit::disable_test_capture();
        assert_eq!(refused(&events), SYNC_RETRY_MAX_ATTEMPTS, "refused attempts stop at the cap");
        assert_eq!(events.iter().filter(|(event, _)| event == "SYNC_RETRY_EXHAUSTED").count(), 1);
    }

    #[tokio::test]
    async fn sync_pending_attempt_is_abandoned_after_the_timeout() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        stable_channels::audit::enable_test_capture();
        let (dir, mut mgr, fake) = sync_delivery_fixture().await;
        fake.payments.lock().unwrap().push(GrpcPayment {
            payment_id: "fake-payment-id".into(), status: PaymentStatus::Pending as i32,
            direction: 1, amount_msat: Some(1), ..Default::default()
        });
        age_sync_attempts(&dir, SYNC_PENDING_TIMEOUT_SECS as i64 - 10);
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "a young pending attempt is still awaited");
        age_sync_attempts(&dir, 20);
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "an abandoned attempt is replaced");
        assert_eq!(mgr.db.list_pending_settlements().unwrap(),
            vec![("fake-payment-id-2".into(), "sync".into())]);
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(events.iter().any(|(event, data)|
            event == "SYNC_PENDING_ABANDONED" && data["payment_id"] == "fake-payment-id"));
    }

    #[tokio::test]
    async fn sync_pending_attempt_unknown_to_ldk_is_abandoned_after_the_timeout() {
        let (dir, mut mgr, fake) = sync_delivery_fixture().await;
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "an unknown young attempt is still awaited");
        age_sync_attempts(&dir, SYNC_PENDING_TIMEOUT_SECS as i64 + 10);
        mgr.reconcile_unless_hydrated(&fake, 80_000.0).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2);
        assert!(mgr.db.list_failed_sync_channels().unwrap().is_empty(), "the replacement supersedes it");
    }

    #[tokio::test]
    async fn fake_sign_and_verify_behaviour() {
        let fake = FakeLdkServer::new(vec![]);
        let sig = fake
            .sign_message(SignMessageRequest { message: b"hello".to_vec().into() })
            .await
            .unwrap();
        assert_eq!(sig.signature, "fake-sig");
        assert_eq!(fake.sign_calls.lock().unwrap().len(), 1);

        let ok = fake
            .verify_signature(VerifySignatureRequest {
                message: b"hello".to_vec().into(),
                signature: "fake-sig".to_string(),
                public_key: COUNTERPARTY_HEX.to_string(),
            })
            .await
            .unwrap();
        assert!(ok.valid);

        let bad = FakeLdkServer::new(vec![]).with_verify_failure();
        let res = bad
            .verify_signature(VerifySignatureRequest {
                message: b"x".to_vec().into(),
                signature: "s".to_string(),
                public_key: COUNTERPARTY_HEX.to_string(),
            })
            .await
            .unwrap();
        assert!(!res.valid);
    }

    #[allow(clippy::too_many_arguments)]
    fn seed_channel(
        mgr: &mut StableChannelManager,
        user_channel_id: u128,
        counterparty: &str,
        channel_id: &str,
        expected_usd: f64,
        backing_sats: u64,
        native_sats: u64,
        receiver_sats: u64,
        price: f64,
    ) {
        mgr.stable_channels.push(StableChannel {
            channel_id: ldk_node::lightning::ln::types::ChannelId::from_bytes(
                parse_channel_id_hex(channel_id),
            ),
            user_channel_id,
            counterparty: parse_pubkey_hex(counterparty),
            is_stable_receiver: false,
            expected_usd: USD::from_f64(expected_usd),
            expected_btc: Bitcoin::from_sats(0),
            stable_receiver_btc: Bitcoin::from_sats(receiver_sats),
            stable_receiver_usd: USD::from_bitcoin(Bitcoin::from_sats(receiver_sats), price),
            stable_provider_btc: Bitcoin::from_sats(0),
            stable_provider_usd: USD(0.0),
            latest_price: price,
            risk_level: 0,
            payment_made: false,
            timestamp: 0,
            formatted_datetime: String::new(),
            sc_dir: String::new(),
            prices: String::new(),
            onchain_btc: Bitcoin::from_sats(0),
            onchain_usd: USD(0.0),
            note: None,
            native_channel_btc: Bitcoin::from_sats(0),
            backing_sats,
            native_sats,
            last_stability_payment: 0,
        });
    }

    #[tokio::test]
    async fn run_tick_cooldown_emits_audit_with_uid() {
        let _g = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        stable_channels::audit::enable_test_capture();
        let mut mgr = make_manager();
        // Seed channel with backing_sats=0 so stable_usd_value = stable_receiver_usd (live balance).
        // receiver_sats=50_000 at 100k = $50; expected=50. Price drops to 80k -> $40 < $50 (20% drift).
        seed_channel(&mut mgr, 1u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 50.0, 0, 0, 50_000, 100_000.0);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        // Set last_stability_payment in the future so (now - future) < 0 <= cooldown, activating the gate even when cooldown_secs=0.
        mgr.stable_channels[0].last_stability_payment = now + 100;
        // Channel with 50k their side; price 80k -> drift 20% -> exceeds threshold -> hits cooldown gate.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(
                &crate::config::PushConfig::default(),
                mgr.data_dir(),
            ),
        ));
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 80_000.0).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let cd = events.iter().find(|(e, _)| e == "STABILITY_COOLDOWN")
            .expect("STABILITY_COOLDOWN should be emitted on a cooldown-blocked tick");
        assert!(cd.1.get("user_channel_id").is_some(), "must carry user_channel_id");
        assert!(cd.1.get("channel_id").is_some(), "must carry channel_id");
    }

    /// A new 64-hex id for each call, so trade and payment ids never repeat across tests.
    fn fresh_hex_id() -> String {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        format!("{:064x}", 0xfeed_0000_0000u64 + NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    }

    /// A trade request in the old format: no `trade_id`, and `ts` only when given.
    fn legacy_trade_envelope(channel_id: &str, user_channel_id: &str, expected_usd: f64, ts: Option<u64>) -> String {
        let mut payload = serde_json::json!({
            "type": "TRADE_V1",
            "channel_id": channel_id,
            "user_channel_id": user_channel_id,
            "expected_usd": expected_usd,
        });
        if let Some(ts) = ts {
            payload["ts"] = serde_json::json!(ts);
        }
        serde_json::json!({ "payload": payload.to_string(), "signature": "wallet-sig" }).to_string()
    }

    fn correlated_trade_envelope(
        channel_id: &str,
        user_channel_id: &str,
        trade_id: &str,
        expected_usd: f64,
        quote_price: f64,
    ) -> String {
        let payload = serde_json::json!({
            "type": "TRADE_V1",
            "channel_id": channel_id,
            "user_channel_id": user_channel_id,
            "trade_id": trade_id,
            "expected_usd": expected_usd,
            "quote_price": quote_price,
            "ts": test_unix_now(),
        })
        .to_string();
        serde_json::json!({ "payload": payload, "signature": "wallet-sig" }).to_string()
    }

    fn correlated_trade_envelope_at(
        trade_id: &str,
        expected_usd: f64,
        quote_price: Option<f64>,
        ts: u64,
    ) -> String {
        let payload = serde_json::json!({
            "type": "TRADE_V1",
            "channel_id": CHANNEL_ID_HEX,
            "user_channel_id": USER_CHANNEL_ID_DECIMAL,
            "trade_id": trade_id,
            "expected_usd": expected_usd,
            "quote_price": quote_price,
            "ts": ts,
        })
        .to_string();
        serde_json::json!({ "payload": payload, "signature": "wallet-sig" }).to_string()
    }

    fn correlated_rejection_context(
        expected_usd: f64,
        backing_sats: u64,
        receiver_sats: u64,
    ) -> (StableChannelManager, FakeLdkServer) {
        let mut manager = make_manager();
        let channel_value_sats = receiver_sats.saturating_add(100_000);
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            channel_value_sats,
            100_000_000,
            true,
        )]);
        let uid = USER_CHANNEL_ID_DECIMAL.parse::<u128>().unwrap();
        seed_channel(
            &mut manager,
            uid,
            COUNTERPARTY_HEX,
            CHANNEL_ID_HEX,
            expected_usd,
            backing_sats,
            receiver_sats.saturating_sub(backing_sats),
            receiver_sats,
            100_000.0,
        );
        manager
            .db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                expected_usd,
                backing_sats,
                receiver_sats.saturating_sub(backing_sats),
                None,
            )
            .unwrap();
        (manager, fake)
    }

    #[tokio::test]
    async fn stabilization_cap_correlated_shadow_and_enforcement() {
        let envelope =
            correlated_trade_envelope_at(&"5".repeat(64), 99.5, Some(100_000.0), test_unix_now());
        let fee = expected_trade_fee_msat(50.0, 99.5, 100_000.0).unwrap();
        let (mut shadow, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        shadow
            .handle_trade_payment(
                &envelope,
                Some(&"6".repeat(64)),
                Some(fee),
                &fake,
                100_000.0,
            )
            .await;
        assert_eq!(
            shadow.stable_channels[0].expected_usd.0, 99.5,
            "shadow must not reject old clients"
        );

        let (mut enforcing, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        enforcing.enforce_max_stabilization = true;
        assert_eq!(
            correlated_rejection_reason(
                &mut enforcing,
                &fake,
                &envelope,
                &"6".repeat(64),
                fee,
                100_000.0
            )
            .await,
            TradeRejectionReason::InsufficientCapacity
        );
    }

    #[tokio::test]
    async fn stabilization_cap_trade_edit_and_reduction_paths() {
        for enforced in [false, true] {
            let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
            manager.enforce_max_stabilization = enforced;
            let envelope = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 99.5, 100_000.0);
            handle_trade_with_valid_fee(&mut manager, &envelope, &fake, 100_000.0).await;
            assert_eq!(
                manager.stable_channels[0].expected_usd.0,
                if enforced { 50.0 } else { 99.5 }
            );

            let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
            manager.enforce_max_stabilization = enforced;
            let result = manager
                .edit_stable_channel(CHANNEL_ID_HEX, Some(99.5), None, &fake, 100_000.0)
                .await;
            assert_eq!(result.ok, !enforced);
        }
        let (mut manager, fake) = correlated_rejection_context(100.0, 100_000, 100_000);
        manager.enforce_max_stabilization = true;
        // A reduction can still be above the entry limit and must not be blocked.
        let envelope = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 99.5, 100_000.0);
        handle_trade_with_valid_fee(&mut manager, &envelope, &fake, 100_000.0).await;
        assert_eq!(manager.stable_channels[0].expected_usd.0, 99.5);
    }

    #[tokio::test]
    async fn an_edit_to_a_target_that_is_not_a_number_or_is_negative_is_refused() {
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0] {
            let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
            let outcome = manager.edit_stable_channel(CHANNEL_ID_HEX, Some(bad), None, &fake, 100_000.0).await;
            assert!(!outcome.ok, "{bad}");
            assert!(outcome.status.contains("target"), "{}", outcome.status);
            assert_eq!(manager.stable_channels[0].expected_usd.0, 50.0);
            let row = manager.db.load_channel_any_notation(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
            assert_eq!(row.expected_usd, 50.0);
        }
    }

    #[test]
    fn stabilization_cap_uses_post_fee_user_capacity_and_audits_both_modes() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        stable_channels::audit::enable_test_capture();
        let mut channel = make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            500_000,
            100_000_000,
            true,
        );
        // Deliberately unrelated total capacity, asymmetric reserves and a funder fee.
        channel.inbound_capacity_msat = 99_000_000; // already paid a 1k-sat fee
        channel.unspendable_punishment_reserve = Some(20_000);
        channel.counterparty_unspendable_punishment_reserve = 5_000;
        assert!(!max_stabilization_rejected(
            true,
            &channel,
            50.0,
            98.01,
            98_010,
            "boundary-test"
        ));
        assert!(max_stabilization_rejected(
            true,
            &channel,
            50.0,
            98.011,
            98_011,
            "boundary-test"
        ));
        assert!(!max_stabilization_rejected(
            false,
            &channel,
            50.0,
            99.0,
            99_000,
            "shadow-test"
        ));
        assert!(max_stabilization_rejected(
            true,
            &channel,
            50.0,
            99.0,
            99_000,
            "enforcing-test"
        ));
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(events
            .iter()
            .any(|(name, value)| name == "MAX_STABILIZATION_REJECTED"
                && value["source"] == "shadow-test"
                && value["enforced"] == false));
        assert!(events
            .iter()
            .any(|(name, value)| name == "MAX_STABILIZATION_REJECTED"
                && value["source"] == "enforcing-test"
                && value["enforced"] == true));
    }

    async fn correlated_rejection_reason(
        manager: &mut StableChannelManager,
        fake: &FakeLdkServer,
        envelope: &str,
        payment_id: &str,
        amount_msat: u64,
        lsp_price: f64,
    ) -> TradeRejectionReason {
        let before = manager.stable_channels.first().map(|channel| {
            (channel.expected_usd.0, channel.backing_sats, channel.native_sats)
        });
        let durable_before = manager
            .db
            .load_channel(USER_CHANNEL_ID_DECIMAL)
            .unwrap()
            .map(|channel| {
                (
                    channel.expected_usd,
                    channel.backing_sats,
                    channel.native_sats,
                )
            });
        manager
            .handle_trade_payment(
                envelope,
                Some(payment_id),
                Some(amount_msat),
                fake,
                lsp_price,
            )
            .await;
        let after = manager.stable_channels.first().map(|channel| {
            (channel.expected_usd.0, channel.backing_sats, channel.native_sats)
        });
        assert_eq!(after, before, "rejection must not mutate in-memory allocation");
        assert_eq!(
            manager
                .db
                .load_channel(USER_CHANNEL_ID_DECIMAL)
                .unwrap()
                .map(|channel| {
                    (
                        channel.expected_usd,
                        channel.backing_sats,
                        channel.native_sats,
                    )
                }),
            durable_before,
            "rejection must not mutate durable channel allocation",
        );
        StableChannelManager::retry_pending_trade_responses(manager.db.as_ref(), fake).await;
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].amount_msat, 1);
        let raw = std::str::from_utf8(sends[0].custom_tlvs[0].value.as_ref()).unwrap();
        let response = crate::messages::parse_envelope(raw).unwrap();
        serde_json::from_str::<stable_channels::trade::TradeRejectedV1>(&response.payload)
            .unwrap()
            .reason_code
    }

    fn test_unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
    }

    async fn handle_trade_with_valid_fee(
        mgr: &mut StableChannelManager,
        envelope: &str,
        ldk: &dyn LdkServerCalls,
        lsp_price: f64,
    ) {
        let signed = crate::messages::parse_envelope(envelope).unwrap();
        let payload = crate::messages::parse_trade_payload(&signed.payload).unwrap();
        let current_expected = mgr
            .stable_channels
            .iter()
            .find(|sc| {
                payload
                    .user_channel_id
                    .as_deref()
                    .and_then(parse_user_channel_id)
                    == Some(sc.user_channel_id)
            })
            .map(|sc| sc.expected_usd.0)
            .unwrap_or(0.0);
        let fee_msat = expected_trade_fee_msat(
            current_expected,
            stable_channels::stable::normalize_trade_expected_usd(payload.expected_usd),
            payload.quote_price.unwrap_or(lsp_price),
        )
        .unwrap();
        mgr.handle_trade_payment(envelope, Some(&fresh_hex_id()), Some(fee_msat), ldk, lsp_price)
            .await;
    }

    #[test]
    fn trade_fee_matches_wallet_buy_and_sell_rounding() {
        assert_eq!(
            expected_trade_fee_msat(100.0, 50.0, 100_000.0),
            Some(500_000)
        );
        assert_eq!(
            expected_trade_fee_msat(50.0, 99.5, 100_000.0),
            Some(500_000)
        );
        assert_eq!(
            expected_trade_fee_msat(50.0, 50.0, 100_000.0),
            Some(1)
        );
        assert_eq!(expected_trade_fee_msat(1.0, 0.0, 1_000_000.0), Some(1_000));
        assert_eq!(expected_trade_fee_msat(1.0, 0.1, 1_000_000.0), Some(1));

        // At this boundary the wallet's original gross fee floors to 113 sats, while recovering
        // the gross sell amount from its signed net target produces 114 sats.
        let gross_sell_usd = 7.41;
        let fee_usd = gross_sell_usd * stable_channels::constants::STABLE_CHANNEL_TRADE_FEE_RATE;
        let signed_net_target = gross_sell_usd - fee_usd;
        let wallet_fee_msat = ((fee_usd / 65_000.0 * 100_000_000.0) as u64) * 1000;
        let reconstructed = expected_trade_fee_msat(0.0, signed_net_target, 65_000.0).unwrap();
        assert_eq!(wallet_fee_msat, 113_000);
        assert_eq!(reconstructed, 114_000);
        assert!(wallet_fee_msat.abs_diff(reconstructed) <= TRADE_FEE_TOLERANCE_MSAT);
    }

    #[tokio::test]
    async fn correlated_acceptance_is_atomic_idempotent_and_contains_request_hash() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            300_000,
            100_000,
            true,
        )]);
        let uid = USER_CHANNEL_ID_DECIMAL.parse::<u128>().unwrap();
        seed_channel(
            &mut mgr,
            uid,
            COUNTERPARTY_HEX,
            CHANNEL_ID_HEX,
            50.0,
            50_000,
            50_000,
            100_000,
            100_000.0,
        );
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                50.0,
                50_000,
                50_000,
                None,
            )
            .unwrap();
        let trade_id = "b".repeat(64);
        let payment_id = "c".repeat(64);
        let envelope = correlated_trade_envelope(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            &trade_id,
            60.0,
            100_000.0,
        );
        let signed = crate::messages::parse_envelope(&envelope).unwrap();
        let request_hash = stable_channels::trade::request_hash(signed.payload.as_bytes());
        let fee = expected_trade_fee_msat(50.0, 60.0, 100_000.0).unwrap();

        mgr.handle_trade_payment(
            &envelope,
            Some(&payment_id),
            Some(fee),
            &fake,
            100_000.0,
        )
        .await;
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 60.0);
        assert_eq!(mgr.db.get_sync_version(USER_CHANNEL_ID_DECIMAL).unwrap(), Some(1));
        assert!(mgr
            .db
            .trade_decision_by_payment(&payment_id)
            .unwrap()
            .is_some());

        mgr.handle_trade_payment(
            &envelope,
            Some(&payment_id),
            Some(fee),
            &fake,
            100_000.0,
        )
        .await;
        assert_eq!(mgr.db.get_sync_version(USER_CHANNEL_ID_DECIMAL).unwrap(), Some(1));
        StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        assert_eq!(sends[0].amount_msat, 1);
        let raw = std::str::from_utf8(sends[0].custom_tlvs[0].value.as_ref()).unwrap();
        let response = crate::messages::parse_envelope(raw).unwrap();
        let value: serde_json::Value = serde_json::from_str(&response.payload).unwrap();
        assert_eq!(value["type"], "SYNC_V1");
        assert_eq!(value["trade_id"], trade_id);
        assert_eq!(value["trade_payment_id"], payment_id);
        assert_eq!(value["request_hash"], request_hash);
        assert_eq!(value["expected_usd"], 60.0);
    }

    #[tokio::test]
    async fn trade_response_retry_reconciles_uncertain_send_from_ldk_state() {
        let manager = make_manager();
        let fake = FakeLdkServer::new(vec![]);
        let now = StableChannelManager::unix_time_secs();
        manager
            .db
            .persist_trade_rejection(
                &"7".repeat(64),
                &"8".repeat(64),
                &"9".repeat(64),
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                COUNTERPARTY_HEX,
                TradeRejectionReason::InternalFailure.as_str(),
                now,
                "signed-rejection",
            )
            .unwrap();

        StableChannelManager::retry_pending_trade_responses(manager.db.as_ref(), &fake).await;
        assert_eq!(
            manager
                .db
                .in_flight_trade_response_payment_ids()
                .unwrap(),
            vec!["fake-payment-id".to_string()]
        );
        fake.payments.lock().unwrap().push(GrpcPayment {
            payment_id: "fake-payment-id".to_string(),
            status: PaymentStatus::Succeeded as i32,
            ..Default::default()
        });
        StableChannelManager::retry_pending_trade_responses(manager.db.as_ref(), &fake).await;
        assert!(manager
            .db
            .in_flight_trade_response_payment_ids()
            .unwrap()
            .is_empty());
        assert_eq!(fake.sends.lock().unwrap().len(), 1);
    }

    /// A tracked channel and a signed request to trade on it: the node, the request and its fee.
    pub(crate) fn trade_request(mgr: &mut StableChannelManager) -> (FakeLdkServer, String, u64) {
        let fake = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 300_000, 100_000, true)]);
        let uid = USER_CHANNEL_ID_DECIMAL.parse::<u128>().unwrap();
        seed_channel(mgr, uid, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 50.0, 50_000, 50_000, 100_000, 100_000.0);
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 50_000, None).unwrap();
        let request = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &"b".repeat(64), 60.0, 100_000.0);
        (fake, request, expected_trade_fee_msat(50.0, 60.0, 100_000.0).unwrap())
    }

    #[tokio::test]
    async fn an_old_format_trade_is_refused_and_the_wallet_gets_the_current_books() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let (fake, _, _) = trade_request(&mut mgr);
        let fee = expected_trade_fee_msat(50.0, 60.0, 100_000.0).unwrap();
        stable_channels::audit::enable_test_capture();
        let payment_ids = [fresh_hex_id(), fresh_hex_id()];
        for (ts, payment_id) in [None, Some(test_unix_now())].into_iter().zip(&payment_ids) {
            let envelope = legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 60.0, ts);
            let handled = mgr.handle_trade_payment(&envelope, Some(payment_id), Some(fee), &fake, 100_000.0).await;
            assert_eq!(handled, Handled::Done);
        }
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 50.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 50_000);
        let row = mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
        assert_eq!((row.expected_usd, row.backing_sats), (50.0, 50_000));
        assert!(!rows.iter().any(|(name, _)| name == "TRADE_APPLIED"));
        let refused: Vec<_> = rows.iter().filter(|(name, _)| name == "TRADE_LEGACY_REFUSED").collect();
        assert_eq!(refused.len(), 2);
        // The record carries what the operator needs to return the fee by hand.
        assert_eq!(refused[0].1["channel_id"], CHANNEL_ID_HEX);
        assert_eq!(refused[0].1["user_channel_id"], USER_CHANNEL_ID_DECIMAL);
        assert!(stable_channels::ledger::records_channel_state("TRADE_LEGACY_REFUSED"), "kept in the channel ledger");
        assert_eq!(refused[0].1["payment_id"], payment_ids[0].as_str());
        assert_eq!(refused[0].1["amount_msat"], fee);
        assert_eq!(refused[0].1["counterparty_node_id"], COUNTERPARTY_HEX);
        assert_eq!(refused[0].1["reason_code"], "legacy_format");
        // The fee stays trade revenue.
        let settlements = mgr.db.list_settlements().unwrap();
        for payment_id in &payment_ids {
            assert!(settlements.contains(&(payment_id.clone(), "trade".to_string())));
        }
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "one SYNC per refusal");
        assert_eq!(sent_sync_payload(&fake, 1)["expected_usd"], 50.0);
        assert_eq!(sent_sync_payload(&fake, 1)["backing_sats"], 50_000);
        // Each is saved as a rejected trade, so the Refund button takes it, and an old wallet gets no trade response.
        for payment_id in &payment_ids {
            let decision = mgr.db.trade_decision_summary(payment_id).unwrap().expect("saved as a rejected trade");
            assert_eq!(
                (decision.outcome.as_str(), decision.counterparty.as_str(), decision.user_channel_id.as_str()),
                ("rejected", COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL)
            );
        }
        StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 2, "no trade response is queued");
    }

    #[tokio::test]
    async fn a_refused_old_format_trade_fee_is_refunded_once_from_the_refund_button() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let (fake, _, fee) = trade_request(&mut mgr);
        let payment_id = fresh_hex_id();
        let envelope = legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 60.0, None);
        mgr.handle_trade_payment(&envelope, Some(&payment_id), Some(fee), &fake, 100_000.0).await;
        // A redelivery of the same payment is refused again but saved once.
        mgr.handle_trade_payment(&envelope, Some(&payment_id), Some(fee), &fake, 100_000.0).await;
        fake.payments.lock().unwrap().push(GrpcPayment {
            payment_id: payment_id.clone(),
            direction: ldk_server_client::ldk_server_grpc::types::PaymentDirection::Inbound as i32,
            status: PaymentStatus::Succeeded as i32,
            amount_msat: Some(fee),
            ..Default::default()
        });
        let sends_before = fake.sends.lock().unwrap().len();
        let (_, refunded) = crate::revenue::refund_trade_fee(&mgr.db, &fake, &payment_id, test_unix_now() as i64).await.unwrap();
        assert_eq!(refunded, fee);
        let refund = fake.sends.lock().unwrap().last().cloned().unwrap();
        assert_eq!((refund.amount_msat, refund.node_id.as_str()), (fee, COUNTERPARTY_HEX));
        assert!(crate::revenue::refund_trade_fee(&mgr.db, &fake, &payment_id, test_unix_now() as i64).await.is_err(), "refunded once");
        assert_eq!(fake.sends.lock().unwrap().len(), sends_before + 1);
    }

    #[tokio::test]
    async fn a_forged_old_format_trade_gets_nothing() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let (fake, _, _) = trade_request(&mut mgr);
        let fake = fake.with_verify_failure();
        stable_channels::audit::enable_test_capture();
        let envelope = legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 60.0, None);
        mgr.handle_trade_payment(&envelope, Some(&fresh_hex_id()), Some(1), &fake, 100_000.0).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(!rows.iter().any(|(name, _)| name == "TRADE_LEGACY_REFUSED"));
        assert!(fake.sends.lock().unwrap().is_empty());
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 50.0);
    }

    #[tokio::test]
    async fn an_old_format_trade_on_an_untracked_channel_is_refused_without_a_sync() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 300_000, 100_000, true)]);
        stable_channels::audit::enable_test_capture();
        let envelope = legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 60.0, None);
        assert_eq!(mgr.handle_trade_payment(&envelope, Some(&fresh_hex_id()), Some(1), &fake, 100_000.0).await, Handled::Done);
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(rows.iter().any(|(name, _)| name == "TRADE_LEGACY_REFUSED"));
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_old_format_trade_on_a_held_channel_gets_its_sync_once_the_hold_clears() {
        for hold in ["splice", "book update", "unusable channel"] {
            let mut mgr = make_manager();
            let (fake, _, fee) = trade_request(&mut mgr);
            let uid = mgr.stable_channels[0].user_channel_id;
            let unusable = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 300_000, 100_000, false)]);
            match hold {
                "splice" => {
                    mgr.pending_splices.insert(uid, None);
                },
                "book update" => {
                    mgr.pending_book_updates.insert(uid, PendingBookUpdate {
                        channel_id: CHANNEL_ID_HEX.to_owned(),
                        proposed: mgr.stable_channels[0].clone(),
                        context: "test",
                        audits: Vec::new(),
                        needs_sync: false,
                    });
                },
                _ => {},
            }
            let refused_over = if hold == "unusable channel" { &unusable } else { &fake };
            let envelope = legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 60.0, None);
            mgr.handle_trade_payment(&envelope, Some(&fresh_hex_id()), Some(fee), refused_over, 100_000.0).await;
            assert!(fake.sends.lock().unwrap().is_empty(), "held by {hold}");
            assert!(unusable.sends.lock().unwrap().is_empty(), "held by {hold}");
            mgr.pending_splices.clear();
            mgr.pending_book_updates.clear();
            mgr.retry_startup_sync(&fake).await;
            assert_eq!(fake.sends.lock().unwrap().len(), 1, "sent once the {hold} clears");
            assert_eq!(sent_sync_payload(&fake, 0)["expected_usd"], 50.0);
        }
    }

    #[tokio::test]
    async fn an_old_format_refusal_sends_saved_books_and_retries_a_failed_send() {
        let envelope = legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 60.0, None);
        for send_fails_first in [false, true] {
            let mut mgr = make_manager();
            let (fake, _, fee) = trade_request(&mut mgr);
            let uid = mgr.stable_channels[0].user_channel_id;
            // A target only in memory, whose save never happened, is not what the wallet is told.
            mgr.stable_channels[0].expected_usd = USD(70.0);
            if send_fails_first {
                let failing = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 300_000, 100_000, true)])
                    .with_send_failure();
                mgr.handle_trade_payment(&envelope, Some(&fresh_hex_id()), Some(fee), &failing, 100_000.0).await;
                assert!(fake.sends.lock().unwrap().is_empty());
                // The refused send is kept as a failed attempt, which the SYNC retry queue picks up.
                mgr.retry_startup_sync(&fake).await;
            } else {
                mgr.handle_trade_payment(&envelope, Some(&fresh_hex_id()), Some(fee), &fake, 100_000.0).await;
            }
            assert_eq!(fake.sends.lock().unwrap().len(), 1, "send_fails_first={send_fails_first}");
            assert_eq!(sent_sync_payload(&fake, 0)["expected_usd"], 50.0, "send_fails_first={send_fails_first}");
            assert!(!mgr.startup_sync_pending.contains(&uid));
        }
    }

    #[tokio::test]
    async fn a_trade_while_the_lsp_has_no_price_is_refused_as_an_invalid_quote() {
        let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        let envelope = correlated_trade_envelope_at(&fresh_hex_id(), 60.0, Some(100_000.0), test_unix_now());
        let fee = expected_trade_fee_msat(50.0, 60.0, 100_000.0).unwrap();
        assert_eq!(
            correlated_rejection_reason(&mut manager, &fake, &envelope, &fresh_hex_id(), fee, 0.0).await,
            TradeRejectionReason::InvalidQuote
        );
    }

    #[tokio::test]
    async fn a_trade_request_waits_while_ldk_server_does_not_answer_a_read_it_needs() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let (fake, request, fee) = trade_request(&mut mgr);
        let (payment_id, underpaid) = ("c".repeat(64), "e".repeat(64));
        let no_answer = LdkServerErrorCode::InternalError;
        let refused = LdkServerErrorCode::InvalidRequestError;
        // Each read the decision needs, with no answer, keeps the request; a refusal is an answer, so it settles it as before.
        for (code, expected) in [(no_answer.clone(), Handled::Retry), (refused.clone(), Handled::Done)] {
            *fake.failure_code.lock().unwrap() = code.clone();
            fake.list_channels_fails.store(true, Ordering::SeqCst);
            assert_eq!(mgr.handle_trade_payment(&request, Some(&payment_id), Some(fee), &fake, 100_000.0).await, expected, "channel list");
            fake.list_channels_fails.store(false, Ordering::SeqCst);
            *fake.verify_failure.lock().unwrap() = Some(code.clone());
            assert_eq!(mgr.handle_trade_payment(&request, Some(&payment_id), Some(fee), &fake, 100_000.0).await, expected, "signature check");
            *fake.verify_failure.lock().unwrap() = None;
            // The request that underpays its fee is rejected, and the rejection is signed.
            fake.sign_failures.store(1, Ordering::SeqCst);
            assert_eq!(mgr.handle_trade_payment(&request, Some(&underpaid), Some(1), &fake, 100_000.0).await, expected, "rejection signature");
        }
        *fake.failure_code.lock().unwrap() = no_answer;
        fake.payment_lookup_failures.store(1, Ordering::SeqCst);
        assert_eq!(mgr.handle_trade_payment(&request, Some(&payment_id), Some(fee), &fake, 100_000.0).await, Handled::Retry, "payment lookup");
        // Only the acceptance's signing gets no answer, so rejecting instead would go through and settle a valid request.
        fake.sign_failures.store(1, Ordering::SeqCst);
        assert_eq!(mgr.handle_trade_payment(&request, Some(&payment_id), Some(fee), &fake, 100_000.0).await, Handled::Retry, "acceptance signature");
        for id in [&payment_id, &underpaid] {
            assert!(mgr.db.trade_decision_by_payment(id).unwrap().is_none(), "nothing is decided without those answers");
        }
        assert!(fake.sends.lock().unwrap().is_empty());
        // A refused lookup is an answer too: the reply falls back to the inbound id, as before.
        *fake.failure_code.lock().unwrap() = refused;
        fake.payment_lookup_failures.store(1, Ordering::SeqCst);
        assert_eq!(mgr.handle_trade_payment(&request, Some(&payment_id), Some(fee), &fake, 100_000.0).await, Handled::Done);
        assert!(mgr.db.trade_decision_by_payment(&payment_id).unwrap().is_some(), "decided once LDK Server answers");
    }

    #[tokio::test]
    async fn trade_decisions_name_their_channel_for_its_history() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            300_000,
            100_000,
            true,
        )]);
        let uid = USER_CHANNEL_ID_DECIMAL.parse::<u128>().unwrap();
        seed_channel(&mut mgr, uid, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 50.0, 50_000, 50_000, 100_000, 100_000.0);
        mgr.db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 50.0, 50_000, 50_000, None).unwrap();
        stable_channels::audit::enable_test_capture();
        let rejected = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &"d".repeat(64), 60.0, 100_000.0);
        mgr.handle_trade_payment(&rejected, Some(&"e".repeat(64)), Some(1), &fake, 100_000.0).await;
        let accepted = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &"b".repeat(64), 60.0, 100_000.0);
        let fee = expected_trade_fee_msat(50.0, 60.0, 100_000.0).unwrap();
        mgr.handle_trade_payment(&accepted, Some(&"c".repeat(64)), Some(fee), &fake, 100_000.0).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        for name in ["TRADE_REJECTION_QUEUED", "TRADE_ACCEPTED"] {
            let (_, detail) = events.iter().find(|(event, _)| event == name).unwrap_or_else(|| panic!("{name} audited"));
            assert_eq!(detail["user_channel_id"], USER_CHANNEL_ID_DECIMAL, "{name}");
            assert_eq!(detail["channel_id"], CHANNEL_ID_HEX, "{name}");
        }
    }

    #[tokio::test]
    async fn authenticated_correlated_rejection_leaves_allocation_unchanged() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            300_000,
            100_000,
            true,
        )]);
        let uid = USER_CHANNEL_ID_DECIMAL.parse::<u128>().unwrap();
        seed_channel(
            &mut mgr,
            uid,
            COUNTERPARTY_HEX,
            CHANNEL_ID_HEX,
            50.0,
            50_000,
            50_000,
            100_000,
            100_000.0,
        );
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                50.0,
                50_000,
                50_000,
                None,
            )
            .unwrap();
        let trade_id = "d".repeat(64);
        let payment_id = "e".repeat(64);
        let envelope = correlated_trade_envelope(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            &trade_id,
            60.0,
            100_000.0,
        );
        mgr.handle_trade_payment(&envelope, Some(&payment_id), Some(1), &fake, 100_000.0)
            .await;
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 50.0);
        assert_eq!(mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap().expected_usd, 50.0);
        StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1);
        let raw = std::str::from_utf8(sends[0].custom_tlvs[0].value.as_ref()).unwrap();
        let response = crate::messages::parse_envelope(raw).unwrap();
        let rejection: stable_channels::trade::TradeRejectedV1 =
            serde_json::from_str(&response.payload).unwrap();
        assert_eq!(rejection.reason_code, TradeRejectionReason::InvalidFee);
        assert_eq!(rejection.trade_payment_id, payment_id);
    }

    #[tokio::test]
    async fn every_authenticated_correlated_rejection_keeps_allocation_unchanged() {
        let trade_id = "5".repeat(64);
        let payment_id = "6".repeat(64);

        let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            50.0,
            Some(100_000.0),
            test_unix_now(),
        );
        assert_eq!(
            correlated_rejection_reason(&mut manager, &fake, &envelope, &payment_id, 1, 100_000.0)
                .await,
            TradeRejectionReason::InvalidAmount
        );

        let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            60.0,
            Some(100_000.0),
            test_unix_now() - stable_channels::constants::TRADE_RESULT_TIMEOUT_SECS - 1,
        );
        assert_eq!(
            correlated_rejection_reason(
                &mut manager,
                &fake,
                &envelope,
                &payment_id,
                expected_trade_fee_msat(50.0, 60.0, 100_000.0).unwrap(),
                100_000.0,
            )
            .await,
            TradeRejectionReason::StaleRequest
        );

        let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            60.0,
            Some(100_000.0),
            test_unix_now(),
        );
        assert_eq!(
            correlated_rejection_reason(&mut manager, &fake, &envelope, &payment_id, 1, 100_000.0)
                .await,
            TradeRejectionReason::InvalidFee
        );

        let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            60.0,
            Some(-1.0),
            test_unix_now(),
        );
        assert_eq!(
            correlated_rejection_reason(&mut manager, &fake, &envelope, &payment_id, 1, 100_000.0)
                .await,
            TradeRejectionReason::InvalidQuote
        );

        let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            60.0,
            Some(90_000.0),
            test_unix_now(),
        );
        assert_eq!(
            correlated_rejection_reason(
                &mut manager,
                &fake,
                &envelope,
                &payment_id,
                expected_trade_fee_msat(50.0, 60.0, 90_000.0).unwrap(),
                100_000.0,
            )
            .await,
            TradeRejectionReason::QuoteDeviation
        );

        let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            110.0,
            Some(100_000.0),
            test_unix_now(),
        );
        assert_eq!(
            correlated_rejection_reason(
                &mut manager,
                &fake,
                &envelope,
                &payment_id,
                expected_trade_fee_msat(50.0, 110.0, 100_000.0).unwrap(),
                100_000.0,
            )
            .await,
            TradeRejectionReason::InsufficientCapacity
        );

        let (mut manager, fake) = correlated_rejection_context(100.0, 100_000, 200_000);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            0.0,
            Some(90_000.0),
            test_unix_now(),
        );
        assert_eq!(
            correlated_rejection_reason(
                &mut manager,
                &fake,
                &envelope,
                &payment_id,
                expected_trade_fee_msat(100.0, 0.0, 90_000.0).unwrap(),
                90_000.0,
            )
            .await,
            TradeRejectionReason::SettlementRequired
        );

        let (mut manager, fake) = correlated_rejection_context(10.0, 49_000, 50_000);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            20.0,
            Some(100_000.0),
            test_unix_now(),
        );
        assert_eq!(
            correlated_rejection_reason(
                &mut manager,
                &fake,
                &envelope,
                &payment_id,
                expected_trade_fee_msat(10.0, 20.0, 100_000.0).unwrap(),
                100_000.0,
            )
            .await,
            TradeRejectionReason::UnsafeAllocation
        );

        let mut manager = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            200_000,
            100_000_000,
            true,
        )]);
        let envelope = correlated_trade_envelope_at(
            &trade_id,
            20.0,
            Some(100_000.0),
            test_unix_now(),
        );
        assert_eq!(
            correlated_rejection_reason(&mut manager, &fake, &envelope, &payment_id, 1, 100_000.0)
                .await,
            TradeRejectionReason::InternalFailure
        );
    }

    #[tokio::test]
    async fn correlated_invalid_signature_receives_no_decision_or_response() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            300_000,
            100_000,
            true,
        )])
        .with_verify_failure();
        let trade_id = "1".repeat(64);
        let payment_id = "2".repeat(64);
        let envelope = correlated_trade_envelope(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            &trade_id,
            60.0,
            100_000.0,
        );
        mgr.handle_trade_payment(
            &envelope,
            Some(&payment_id),
            Some(100_000),
            &fake,
            100_000.0,
        )
        .await;
        assert!(mgr
            .db
            .trade_decision_by_payment(&payment_id)
            .unwrap()
            .is_none());
        StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn correlated_unknown_explicit_channel_does_not_fall_back_or_respond() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            300_000,
            100_000,
            true,
        )]);
        let trade_id = "3".repeat(64);
        let payment_id = "4".repeat(64);
        let envelope = correlated_trade_envelope(
            &"f".repeat(64),
            USER_CHANNEL_ID_DECIMAL,
            &trade_id,
            60.0,
            100_000.0,
        );
        mgr.handle_trade_payment(
            &envelope,
            Some(&payment_id),
            Some(100_000),
            &fake,
            100_000.0,
        )
        .await;
        assert!(fake.verify_calls.lock().unwrap().is_empty());
        assert!(mgr
            .db
            .trade_decision_by_payment(&payment_id)
            .unwrap()
            .is_none());
        StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
        assert!(fake.sends.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn trade_applies_valid_target() {
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 10.0, 100_000.0);
        handle_trade_with_valid_fee(&mut mgr, &env, &fake as &dyn LdkServerCalls, 100_000.0).await;

        assert!((mgr.stable_channels[0].expected_usd.0 - 10.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn tiny_and_noop_trades_preserve_lsp_stability_drift() {
        let (mut mgr, fake) = correlated_rejection_context(100.0, 100_000, 200_000);

        // $0.01 at $110k is 9 sats, under the 100-sat minimum.
        let tiny = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 100.01, 110_000.0);
        let fee = expected_trade_fee_msat(100.0, 100.01, 110_000.0).unwrap();
        assert_eq!(
            correlated_rejection_reason(&mut mgr, &fake, &tiny, &fresh_hex_id(), fee, 110_000.0).await,
            TradeRejectionReason::InvalidAmount
        );
        assert_eq!(mgr.stable_channels[0].backing_sats, 100_000);

        let noop = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 100.0, 90_000.0);
        handle_trade_with_valid_fee(&mut mgr, &noop, &fake as &dyn LdkServerCalls, 90_000.0).await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 100_000);
    }

    #[tokio::test]
    async fn a_trade_changing_the_target_by_less_than_100_sats_is_refused() {
        // At the LSP's $100,000: $0.0998 is 99.8 sats (100.2 at the wallet's 0.4%-low quote, which must not count), $0.09999 is 99.99, $0.09 is 90, $0.11 is 110.
        // $0.10 is exactly 100 sats, though f64 puts both 100.1 - 100.0 and 10.0 - 9.9 just under it.
        for (start, target) in [(100.0, 100.1), (10.0, 9.9)] {
            assert!((target - start as f64).abs() / 100_000.0 * 100_000_000.0 < 100.0);
        }
        for (start, target, refused) in [
            (50.0, 50.0998, true),
            (50.0, 50.09999, true),
            (50.0, 49.91, true),
            (50.0, 50.11, false),
            (50.0, 49.89, false),
            (100.0, 100.1, false),
            (10.0, 9.9, false),
        ] {
            let backing_sats = (start * 1_000.0) as u64;
            let (mut manager, fake) = correlated_rejection_context(start, backing_sats, backing_sats + 50_000);
            let envelope = correlated_trade_envelope_at(&fresh_hex_id(), target, Some(99_600.0), test_unix_now());
            let fee = expected_trade_fee_msat(start, target, 99_600.0).unwrap();
            if refused {
                assert_eq!(
                    correlated_rejection_reason(&mut manager, &fake, &envelope, &fresh_hex_id(), fee, 100_000.0).await,
                    TradeRejectionReason::InvalidAmount,
                    "{target}"
                );
                assert_eq!(manager.stable_channels[0].expected_usd.0, start);
                assert_eq!(manager.stable_channels[0].backing_sats, backing_sats);
            } else {
                manager.handle_trade_payment(&envelope, Some(&fresh_hex_id()), Some(fee), &fake, 100_000.0).await;
                assert!((manager.stable_channels[0].expected_usd.0 - target).abs() < 1e-9, "{target}");
            }
        }
    }

    #[tokio::test]
    async fn a_trade_fee_marked_settled_later_does_not_carry_later_books() {
        let (mut mgr, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
        let first_fee_payment = fresh_hex_id();
        for (from, to, payment_id) in [(50.0, 60.0, first_fee_payment.clone()), (60.0, 80.0, fresh_hex_id())] {
            let envelope = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), to, 100_000.0);
            let fee = expected_trade_fee_msat(from, to, 100_000.0).unwrap();
            mgr.handle_trade_payment(&envelope, Some(&payment_id), Some(fee), &fake, 100_000.0).await;
        }
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 80.0);
        // A received fee is marked settled only when the event history is reconciled, which can be hours later.
        assert!(mgr.db.mark_settlement_succeeded(&first_fee_payment, Some(1), None, Some("inbound")).unwrap());
        let settled = mgr
            .db
            .list_ledger_events(&stable_channels::ledger::LedgerQuery {
                identifier: Some(first_fee_payment.clone()),
                limit: 20,
                ..Default::default()
            })
            .unwrap()
            .events
            .into_iter()
            .find(|event| event.event_type == "PAYMENT_SETTLED")
            .unwrap();
        assert_eq!(settled.after.and_then(|books| books.expected_usd), None, "the first trade's history must not show the $80 target");
    }

    #[tokio::test]
    async fn a_trade_that_pays_less_than_a_sat_is_refused() {
        // Each change is at least 100 sats at the LSP's $100,000; the first two pay 1 msat.
        // At the second's 0.4%-high quote it is 99.6 sats, under a sat of fee there: too small, not underpaid.
        for (target, quote, paid, refused) in [
            (50.10099, 100_000.0, 1, Some(TradeRejectionReason::InvalidFee)),
            (49.9, 100_400.0, 1, Some(TradeRejectionReason::InvalidAmount)),
            (49.9, 100_400.0, 1_000, None),
        ] {
            let (mut manager, fake) = correlated_rejection_context(50.0, 50_000, 100_000);
            let envelope = correlated_trade_envelope_at(&fresh_hex_id(), target, Some(quote), test_unix_now());
            if let Some(reason) = refused {
                assert_eq!(
                    correlated_rejection_reason(&mut manager, &fake, &envelope, &fresh_hex_id(), paid, 100_000.0).await,
                    reason,
                    "{target}"
                );
            } else {
                manager.handle_trade_payment(&envelope, Some(&fresh_hex_id()), Some(paid), &fake, 100_000.0).await;
                assert!((manager.stable_channels[0].expected_usd.0 - target).abs() < 1e-9, "{target}");
            }
        }
    }

    #[tokio::test]
    async fn a_full_exit_from_a_tiny_position_is_allowed() {
        // $0.05 at $100,000 per BTC is 50 sats.
        let (mut manager, fake) = correlated_rejection_context(0.05, 50, 100_000);
        let envelope = correlated_trade_envelope_at(&fresh_hex_id(), 0.0, Some(100_000.0), test_unix_now());
        let fee = expected_trade_fee_msat(0.05, 0.0, 100_000.0).unwrap();
        manager.handle_trade_payment(&envelope, Some(&fresh_hex_id()), Some(fee), &fake, 100_000.0).await;
        assert_eq!(manager.stable_channels[0].expected_usd.0, 0.0);
    }

    #[tokio::test]
    async fn trade_arithmetic_underflow_leaves_lsp_state_unchanged() {
        let (mut mgr, fake) = correlated_rejection_context(100.0, 10, 200_000);
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 99.0, 100_000.0);
        let fee = expected_trade_fee_msat(100.0, 99.0, 100_000.0).unwrap();

        assert_eq!(
            correlated_rejection_reason(&mut mgr, &fake, &env, &fresh_hex_id(), fee, 100_000.0).await,
            TradeRejectionReason::SettlementRequired
        );
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 100.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 10);
        assert_eq!(mgr.stable_channels[0].native_sats, 199_990);
    }

    #[tokio::test]
    async fn full_exit_is_gated_by_lsp_stability_drift() {
        for (price, should_apply) in [(90_000.0, false), (100_001.0, true)] {
            let (mut mgr, fake) = correlated_rejection_context(100.0, 100_000, 200_000);
            let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 0.0, price);

            if should_apply {
                handle_trade_with_valid_fee(&mut mgr, &env, &fake as &dyn LdkServerCalls, price).await;
                assert_eq!(mgr.stable_channels[0].expected_usd.0, 0.0);
                assert_eq!(mgr.stable_channels[0].backing_sats, 0);
                StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
                assert_eq!(fake.sends.lock().unwrap().len(), 1);
            } else {
                let fee = expected_trade_fee_msat(100.0, 0.0, price).unwrap();
                assert_eq!(
                    correlated_rejection_reason(&mut mgr, &fake, &env, &fresh_hex_id(), fee, price).await,
                    TradeRejectionReason::SettlementRequired
                );
                assert_eq!(mgr.stable_channels[0].expected_usd.0, 100.0);
                assert_eq!(mgr.stable_channels[0].backing_sats, 100_000);
            }
        }
    }

    #[tokio::test]
    async fn sub_cent_trade_target_is_persisted_as_a_full_exit() {
        let (mut mgr, fake) = correlated_rejection_context(100.0, 100_000, 200_000);
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 0.009, 100_001.0);

        handle_trade_with_valid_fee(&mut mgr, &env, &fake as &dyn LdkServerCalls, 100_001.0).await;

        assert_eq!(mgr.stable_channels[0].expected_usd.0, 0.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 0);
        StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn trade_rejects_underpaid_signed_fee() {
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 49.95, 100_000.0);

        assert_eq!(
            correlated_rejection_reason(&mut mgr, &fake, &env, &fresh_hex_id(), 1, 100_000.0).await,
            TradeRejectionReason::InvalidFee
        );
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 0.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 0);
    }

    #[tokio::test]
    async fn trade_uses_lsp_price_instead_of_client_allocation() {
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);

        // The wallet quotes a 0.4% higher price, inside the slippage bound; the LSP still allocates at its own price.
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 49.75, 100_400.0);
        handle_trade_with_valid_fee(&mut mgr, &env, &fake as &dyn LdkServerCalls, 100_000.0).await;

        assert_eq!(mgr.stable_channels[0].backing_sats, 49_750);
        assert_eq!(mgr.stable_channels[0].native_sats, 250);
        StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
        let sends = fake.sends.lock().unwrap();
        assert_eq!(sends.len(), 1, "the LSP must sync its own allocation");
        let raw = std::str::from_utf8(sends[0].custom_tlvs[0].value.as_ref()).unwrap();
        let sync = crate::messages::parse_envelope(raw).unwrap();
        let payload: serde_json::Value = serde_json::from_str(&sync.payload).unwrap();
        assert_eq!(payload["backing_sats"], 49_750);
    }

    #[tokio::test]
    async fn trade_accepts_a_target_worth_the_whole_receiver_balance() {
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);

        // 50,000 receiver sats at $100k are exactly $50.
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 50.0, 100_000.0);
        handle_trade_with_valid_fee(&mut mgr, &env, &fake as &dyn LdkServerCalls, 100_000.0).await;

        assert_eq!(mgr.stable_channels[0].expected_usd.0, 50.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 50_000);
        StableChannelManager::retry_pending_trade_responses(mgr.db.as_ref(), &fake).await;
        assert_eq!(fake.sends.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn trade_rejects_over_balance() {
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 999.0, 100_000.0);
        let fee = expected_trade_fee_msat(0.0, 999.0, 100_000.0).unwrap();

        assert_eq!(
            correlated_rejection_reason(&mut mgr, &fake, &env, &fresh_hex_id(), fee, 100_000.0).await,
            TradeRejectionReason::InsufficientCapacity
        );
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 0.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 0);
    }

    #[tokio::test]
    async fn trade_rejects_even_one_sat_above_balance_boundary() {
        // Live receiver side = 50_000 sats at $100k -> receiver_usd = $50.00 exactly.
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 50.001, 100_000.0);
        let fee = expected_trade_fee_msat(0.0, 50.001, 100_000.0).unwrap();

        assert_eq!(
            correlated_rejection_reason(&mut mgr, &fake, &env, &fresh_hex_id(), fee, 100_000.0).await,
            TradeRejectionReason::InsufficientCapacity
        );
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 0.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 0);
    }

    #[tokio::test]
    async fn trade_rejects_dollar_denominated_capacity_epsilon() {
        // Live receiver side = 50_000 sats at $100k -> receiver_usd = $50.00 exactly.
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);
        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 50.01, 100_000.0);
        let fee = expected_trade_fee_msat(0.0, 50.01, 100_000.0).unwrap();

        assert_eq!(
            correlated_rejection_reason(&mut mgr, &fake, &env, &fresh_hex_id(), fee, 100_000.0).await,
            TradeRejectionReason::InsufficientCapacity
        );
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 0.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 0);
    }

    #[tokio::test]
    async fn trade_channel_not_found_is_noop() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![]);
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 5.0, 5_000, 45_000, 50_000, 100_000.0);

        let env = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &fresh_hex_id(), 10.0, 100_000.0);
        handle_trade_with_valid_fee(
            &mut mgr,
            &env,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;

        assert!((mgr.stable_channels[0].expected_usd.0 - 5.0).abs() < 1e-6); // unchanged
    }

    #[tokio::test]
    async fn trade_rejects_stale_ts() {
        let (mut mgr, fake) = correlated_rejection_context(0.0, 0, 50_000);

        // A captured signed trade replayed a day later must be rejected (replay protection).
        let stale = test_unix_now() - 86_400;
        let env = correlated_trade_envelope_at(&fresh_hex_id(), 10.0, Some(100_000.0), stale);
        let fee = expected_trade_fee_msat(0.0, 10.0, 100_000.0).unwrap();

        assert_eq!(
            correlated_rejection_reason(&mut mgr, &fake, &env, &fresh_hex_id(), fee, 100_000.0).await,
            TradeRejectionReason::StaleRequest
        );
        assert_eq!(mgr.stable_channels[0].expected_usd.0, 0.0);
    }

    #[test]
    fn splice_balance_change_records_direction_and_net_amount() {
        assert_eq!(splice_balance_change(50_000, 80_000), ("in", 30_000));
        assert_eq!(splice_balance_change(50_000, 5_000), ("out", 45_000));
        assert_eq!(splice_balance_change(50_000, 50_000), ("unchanged", 0));
    }

    #[tokio::test]
    async fn splice_out_deducts_and_syncs() {
        let mut mgr = make_manager();
        // Post-splice snapshot: their = 5,000 (our 95k via outbound 95M msat).
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 95_000_000, true,
        )]);
        // expected $10 -> backing 10,000; receiver was 50,000.
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 10.0, 10_000, 40_000, 50_000, 100_000.0);

        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_string(),
            USER_CHANNEL_ID_DECIMAL.to_string(),
            Some("splice-out-funding:0".to_owned()),
            &fake as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;

        // backing 10,000 vs new receiver 5,000 -> overflow 5,000 = $5 -> expected $5.
        assert!((mgr.stable_channels[0].expected_usd.0 - 5.0).abs() < 1e-6);
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "splice-out should SYNC");
    }

    #[tokio::test]
    async fn splice_in_does_not_sync() {
        let mut mgr = make_manager();
        // Post-splice snapshot: their grew to 80,000 (our 20k via outbound 20M msat).
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 20_000_000, true,
        )]);
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 10.0, 10_000, 40_000, 50_000, 100_000.0);

        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.to_string(),
            USER_CHANNEL_ID_DECIMAL.to_string(),
            Some("splice-in-funding:0".to_owned()),
            &fake as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;

        assert!((mgr.stable_channels[0].expected_usd.0 - 10.0).abs() < 1e-6); // unchanged
        assert_eq!(fake.sends.lock().unwrap().len(), 0, "splice-in must not SYNC");
    }

    #[tokio::test]
    async fn splice_replay_does_not_double_deduct() {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 95_000_000, true,
        )]);
        seed_channel(&mut mgr, 189476124653200987495269098788434301048u128, COUNTERPARTY_HEX, CHANNEL_ID_HEX, 10.0, 10_000, 40_000, 50_000, 100_000.0);

        for _ in 0..2 {
            mgr.handle_channel_ready(
                CHANNEL_ID_HEX.to_string(),
                USER_CHANNEL_ID_DECIMAL.to_string(),
                Some("replayed-splice-funding:0".to_owned()),
                &fake as &dyn LdkServerCalls,
                100_000.0,
            )
            .await;
        }

        assert!((mgr.stable_channels[0].expected_usd.0 - 5.0).abs() < 1e-6); // deducted once, not twice
        assert_eq!(fake.sends.lock().unwrap().len(), 1, "second pass deducts nothing, no second SYNC");
    }

    #[tokio::test]
    async fn edit_stable_channel_emits_audit_event() {
        // Editing a USD target must leave a STABLE_EDITED entry in the audit log.
        use stable_channels::audit::{get_audit_log_path, set_audit_log_path};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let audit_path = dir.path().join("audit_log.txt");
        // OnceLock: this wins if unset, otherwise we read whichever path is live.
        set_audit_log_path(audit_path.to_str().unwrap());
        let path = get_audit_log_path()
            .expect("an audit log path is set")
            .to_string();

        let mut mgr = make_manager();
        // Record into this manager's ledger; another test's ledger may sit in an already-deleted temp dir.
        stable_channels::audit::set_audit_ledger((*mgr.db).clone());
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX,
            100_000, 50_000_000, true,
        )]);
        // A target no other test edits to, so another test's STABLE_EDITED line on the shared log cannot stand in for this one.
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX, Some(7.31), None,
            &fake as &dyn LdkServerCalls, 100_000.0,
        ).await;

        let contents = std::fs::read_to_string(&path).unwrap_or_default();
        let edited = contents
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|line| line["event"] == "STABLE_EDITED" && line["data"]["target_usd"] == 7.31);
        let edited = edited.unwrap_or_else(|| panic!("audit log should record this STABLE_EDITED, got: {contents}"));
        assert_eq!(edited["data"]["user_channel_id"], USER_CHANNEL_ID_DECIMAL, "STABLE_EDITED audit entry should include the user_channel_id");
    }

    fn fwd(prev: &str, next: &str, amt: u64) -> GrpcForwardedPayment {
        GrpcForwardedPayment {
            id: format!("fixture-{prev}-{next}-{amt}"),
            prev_channel_id: prev.into(),
            next_channel_id: next.into(),
            prev_user_channel_id: Some("10".into()),
            next_user_channel_id: Some("20".into()),
            prev_node_id: Some("02aa".into()),
            next_node_id: Some("02bb".into()),
            total_fee_earned_msat: Some(7),
            outbound_amount_forwarded_msat: Some(amt),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn backfill_emits_unseen_then_dedups() {
        // open_in_memory() is #[cfg(test)]-gated in the shared crate, unreachable across this crate boundary; use the tempdir pattern from make_manager() instead.
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let fake = FakeLdkServer::new(vec![]).with_forwarded(vec![fwd("aa", "bb", 1000), fwd("cc", "dd", 2000)]);
        assert_eq!(crate::backfill::backfill_forwards(&fake, &db, None).await.emitted, 2); // both unseen
        assert_eq!(crate::backfill::backfill_forwards(&fake, &db, None).await.emitted, 0); // both now seen
    }

    #[tokio::test]
    async fn forward_backfill_stops_on_repeated_cursor() {
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let fake = FakeLdkServer::new(vec![]).with_forward_cursor("same-page".to_owned());

        let result = crate::backfill::backfill_forwards(&fake, &db, None).await;
        assert!(result.failure.is_none());
        assert!(result.incomplete.as_deref().unwrap().contains("repeated"));
        assert_eq!(fake.forward_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn reconnect_reconstructs_channel_payment_forward_peer_and_sweep() {
        use ldk_server_client::ldk_server_grpc::types::{
            pending_sweep_balance, PendingBroadcast,
        };
        use stable_channels::ledger::{LedgerQuery, LedgerCompleteness};

        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_HEX,
            COUNTERPARTY_HEX,
            100_000,
            40_000_000,
            true,
        )])
        .with_payments(vec![GrpcPayment {
            payment_id: "payment-no-channel".into(),
            amount_msat: Some(21_000),
            fee_paid_msat: Some(10),
            direction: 1,
            status: 1,
            latest_update_timestamp: 123,
            ..Default::default()
        }])
        .with_forwarded(vec![fwd("aa", "bb", 1_000)])
        .with_peers(vec![GrpcPeer {
            node_id: COUNTERPARTY_HEX.into(),
            address: "127.0.0.1:9735".into(),
            is_connected: true,
            ..Default::default()
        }])
        .with_sweeps(vec![GrpcPendingSweepBalance {
            balance_type: Some(pending_sweep_balance::BalanceType::PendingBroadcast(
                PendingBroadcast { channel_id: Some(CHANNEL_ID_HEX.into()), amount_satoshis: 777 },
            )),
        }]);

        let counts = crate::backfill::reconcile_event_history(&fake, &db, None).await;
        assert_eq!(counts.channels, 1);
        assert_eq!(counts.payments, 1);
        assert_eq!(counts.forwards, 1);
        assert_eq!(counts.peers, 1);
        assert_eq!(counts.sweeps, 1);
        assert_eq!(counts.failed_scopes, 0);

        let page = db.list_ledger_events(&LedgerQuery {
            completeness: Some("reconstructed".into()),
            limit: 50,
            ..Default::default()
        }).unwrap();
        assert_eq!(page.events.len(), 5);
        assert!(page.events.iter().all(|event| event.completeness == LedgerCompleteness::Reconstructed));
        let payment = page.events.iter().find(|event| event.event_type == "PAYMENT_RECONSTRUCTED").unwrap();
        assert_eq!(payment.status, "completed");
        assert_eq!(payment.detail["ldk_status"], "SUCCEEDED");
        assert_eq!(payment.detail["channel_association"], "unavailable_from_ldk");
        assert!(!payment.refs.iter().any(|reference| reference.role.contains("channel")));

        let replay_counts = crate::backfill::reconcile_event_history(&fake, &db, None).await;
        assert_eq!(replay_counts.channels, 0);
        assert_eq!(replay_counts.forwards, 0);
        assert_eq!(replay_counts.peers, 0);
        assert_eq!(replay_counts.sweeps, 0);
        let replay_page = db
            .list_ledger_events(&LedgerQuery {
                completeness: Some("reconstructed".into()),
                limit: 50,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(replay_page.events.len(), 5);
    }

    #[tokio::test]
    async fn reconnect_persists_missed_successful_settlement_before_live_dispatch() {
        use stable_channels::ledger::LedgerQuery;

        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        db.save_channel("physical", "stable", 10.0, 10_000, 5_000, None)
            .unwrap();
        db.record_stability_settlement_with_rollback(
            "successful-payment",
            "stable",
            "physical",
            10_000,
            9_000,
            5_000,
            10.0,
            0,
            1_000_000,
            "outbound",
            COUNTERPARTY_HEX,
            None,
        )
        .unwrap();
        let fake = FakeLdkServer::new(vec![]).with_payments(vec![GrpcPayment {
            payment_id: "successful-payment".into(),
            amount_msat: Some(1_000_000),
            fee_paid_msat: Some(25),
            direction: 1,
            status: PaymentStatus::Succeeded as i32,
            latest_update_timestamp: 123,
            ..Default::default()
        }]);

        let counts = crate::backfill::reconcile_event_history(&fake, &db, None).await;
        assert!(counts.settlement_outcomes_safe);
        assert!(db.list_pending_settlements().unwrap().is_empty());
        let terminal = db
            .list_ledger_events(&LedgerQuery {
                identifier: Some("successful-payment".into()),
                limit: 20,
                ..Default::default()
            })
            .unwrap()
            .events
            .into_iter()
            .find(|event| event.event_type == "STABILITY_PAYMENT_SETTLED")
            .unwrap();
        assert_eq!(terminal.status, "completed");
    }

    #[tokio::test]
    async fn sweep_reconstruction_identity_survives_unrelated_list_shifts() {
        use ldk_server_client::ldk_server_grpc::types::{
            pending_sweep_balance, AwaitingThresholdConfirmations,
            BroadcastAwaitingConfirmation, PendingBroadcast,
        };

        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        let pending = GrpcPendingSweepBalance {
            balance_type: Some(pending_sweep_balance::BalanceType::PendingBroadcast(
                PendingBroadcast {
                    channel_id: Some("channel-a".into()),
                    amount_satoshis: 111,
                },
            )),
        };
        let broadcast = GrpcPendingSweepBalance {
            balance_type: Some(
                pending_sweep_balance::BalanceType::BroadcastAwaitingConfirmation(
                    BroadcastAwaitingConfirmation {
                        channel_id: Some("channel-b".into()),
                        latest_broadcast_height: 100,
                        latest_spending_txid: "sweep-txid".into(),
                        amount_satoshis: 222,
                    },
                ),
            ),
        };
        let fake = FakeLdkServer::new(vec![])
            .with_sweeps(vec![pending, broadcast.clone()]);
        assert_eq!(
            crate::backfill::reconcile_event_history(&fake, &db, None).await.sweeps,
            2
        );

        *fake.sweeps.lock().unwrap() = vec![broadcast];
        assert_eq!(
            crate::backfill::reconcile_event_history(&fake, &db, None).await.sweeps,
            0,
            "removing an earlier sweep must not make the remaining sweep look new"
        );

        *fake.sweeps.lock().unwrap() = vec![GrpcPendingSweepBalance {
            balance_type: Some(
                pending_sweep_balance::BalanceType::AwaitingThresholdConfirmations(
                    AwaitingThresholdConfirmations {
                        channel_id: Some("channel-b".into()),
                        latest_spending_txid: "sweep-txid".into(),
                        confirmation_hash: "block-hash".into(),
                        confirmation_height: 101,
                        amount_satoshis: 222,
                    },
                ),
            ),
        }];
        assert_eq!(
            crate::backfill::reconcile_event_history(&fake, &db, None).await.sweeps,
            1,
            "the same sweep changing confirmation state must remain visible"
        );
    }

    #[test]
    fn should_log_on_outcome_change() {
        assert!(stability_should_log("", "check_only", 0.0, 90.0, 90.0, 0.25, 1.0, true));
        assert!(stability_should_log("cooldown", "check_only", 90.0, 90.0, 90.0, 0.25, 1.0, true));
    }

    #[test]
    fn should_log_on_significant_value_move_when_tracking() {
        // same outcome, move > $0.25 and > 1% -> true
        assert!(stability_should_log("check_only", "check_only", 90.0, 92.0, 90.0, 0.25, 1.0, true));
        // same outcome, sub-threshold move -> false
        assert!(!stability_should_log("check_only", "check_only", 90.0, 90.10, 90.0, 0.25, 1.0, true));
    }

    #[test]
    fn no_value_trigger_when_not_tracking() {
        // same outcome, huge move, but track_value=false -> false
        assert!(!stability_should_log("high_risk", "high_risk", 90.0, 200.0, 90.0, 0.25, 1.0, false));
    }

    #[tokio::test]
    async fn run_tick_throttles_repeated_check_only() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let fake0 = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &fake0 as &dyn LdkServerCalls, 100_000.0).await;
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        stable_channels::audit::enable_test_capture();
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 120_000.0).await; // above par -> CHECK_ONLY (emit)
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 120_000.0).await; // identical -> throttled
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let n = events.iter().filter(|(e, _)| e == "STABILITY_CHECK_ONLY").count();
        assert_eq!(n, 1, "identical repeated ticks must emit CHECK_ONLY once");
    }

    /// TLV marker record that is NOT a signed envelope: the stability-payment carrier.
    fn stability_marker() -> CustomTlvRecord {
        CustomTlvRecord {
            type_num: stable_channels::constants::STABLE_CHANNEL_TLV_TYPE,
            value: vec![1u8].into(),
        }
    }

    fn signed_stability_record(
        settlement_id: &str,
        channel_id: &str,
        amount_msat: u64,
        direction: stable_channels::stable::StabilityPaymentDirection,
        expected_usd: f64,
    ) -> CustomTlvRecord {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let payload = stable_channels::stable::build_stability_payment_payload(
            settlement_id,
            channel_id,
            amount_msat,
            direction,
            expected_usd,
            now,
            now + STABILITY_PAYMENT_AUTH_TTL_SECS,
        )
        .unwrap();
        let envelope = stable_channels::stable::build_stability_signed_envelope(
            payload,
            "signed-by-test-peer".to_owned(),
        )
        .unwrap();
        CustomTlvRecord {
            type_num: stable_channels::constants::SIGNED_STABILITY_TLV_TYPE,
            value: envelope.into_bytes().into(),
        }
    }

    async fn manager_at_par_for_signed_stability() -> StableChannelManager {
        let mut mgr = make_manager();
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_000_000,
            true,
        )]);
        mgr.edit_stable_channel(
            CHANNEL_ID_HEX,
            Some(10.0),
            None,
            &fake as &dyn LdkServerCalls,
            100_000.0,
        )
        .await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0)
            .await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);
        mgr
    }

    #[tokio::test]
    async fn signed_stability_payment_is_bound_to_amount_and_applied_once() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = manager_at_par_for_signed_stability().await;
        let settlement_id = "11".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            CHANNEL_ID_HEX,
            909_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.0,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_909_000,
            true,
        )]);

        mgr.handle_payment_received(
            vec![stability_marker(), record.clone()],
            Some("signed-payment-1".to_owned()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 9_091);
        assert_eq!(mgr.stable_channels[0].native_sats, 40_000);
        assert!(mgr
            .db
            .load_channel(USER_CHANNEL_ID_DECIMAL)
            .unwrap()
            .is_some());
        let verify_calls = fake.verify_calls.lock().unwrap();
        assert_eq!(verify_calls.len(), 1);
        assert_eq!(verify_calls[0].public_key, COUNTERPARTY_HEX);
        let envelope = stable_channels::stable::parse_stability_signed_envelope(
            std::str::from_utf8(record.value.as_ref()).unwrap(),
        )
        .unwrap();
        assert_eq!(verify_calls[0].message.as_ref(), envelope.payload.as_bytes());
        drop(verify_calls);
        assert_eq!(
            mgr.db
                .inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("applied")
        );

        mgr.handle_payment_received(
            vec![stability_marker(), record],
            Some("signed-payment-1".to_owned()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;
        assert_eq!(
            mgr.stable_channels[0].backing_sats, 9_091,
            "replaying the event must not apply the amount twice"
        );
    }

    // Deliver a signed 1-sat wallet-to-LSP stability payment on the $50 fixture channel.
    async fn receive_one_sat_stability(mgr: &mut StableChannelManager, fake: &FakeLdkServer) {
        let record = signed_stability_record(
            &"22".repeat(32), CHANNEL_ID_HEX, 1_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp, 50.0,
        );
        mgr.handle_payment_received(
            vec![stability_marker(), record], Some("one-sat-stability".to_owned()), Some(1_000),
            fake as &dyn LdkServerCalls, 100_000.0,
        ).await;
    }

    #[tokio::test]
    async fn stability_payment_does_not_write_off_an_unreconciled_forward() {
        // A 10,000-sat forward and the 1-sat payment have both settled, and the payment's event is handled first.
        let (mut mgr, fake) = settled_forwards_fixture(0, 39_999);

        receive_one_sat_stability(&mut mgr, &fake).await;
        assert_books(&mgr, 50.0, 49_999, 0);
        forward_out(&mut mgr, &fake, 10_000).await;
        assert_books(&mgr, 40.0, 39_999, 0);

        mgr.stable_channels[0].last_stability_payment = 0;
        let push = test_push(&mgr);
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert_eq!(top_ups_sent(&fake), 0);
    }

    #[tokio::test]
    async fn stability_payment_does_not_write_off_an_htlc_in_flight() {
        // A 10,000-sat outbound HTLC is pending when the 1-sat payment arrives.
        let (mut mgr, fake) = settled_forwards_fixture(0, 39_999);
        receive_one_sat_stability(&mut mgr, &fake).await;

        // The HTLC then fails and its sats return to the user side.
        *fake.channels.lock().unwrap() = vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_001_000, true,
        )];
        mgr.stable_channels[0].last_stability_payment = 0;
        let push = test_push(&mgr);
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;

        assert_eq!(top_ups_sent(&fake), 0, "sats that only left for a failed payment are not a shortfall to top up");
        assert_books(&mgr, 50.0, 49_999, 0);
    }

    #[tokio::test]
    async fn stability_payment_keeps_the_backstop_count_for_a_gap_it_left() {
        for signed in [true, false] {
            // A 10,000-sat spend never produced an event, so only the tick backstop can deduct it.
            let (mut mgr, fake) = settled_forwards_fixture(0, 40_000);
            let push = test_push(&mgr);
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;

            // A 1-sat payment between the two low ticks leaves that gap in place.
            set_user_side_sats(&fake, 39_999);
            if signed {
                receive_one_sat_stability(&mut mgr, &fake).await;
            } else {
                mgr.handle_payment_received(
                    vec![stability_marker()], Some("one-sat-marker".to_owned()), Some(1_000),
                    &fake as &dyn LdkServerCalls, 100_000.0,
                ).await;
            }
            mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 100_000.0).await;

            assert_books(&mgr, 40.0, 39_999, 0);
        }
    }

    #[tokio::test]
    async fn signed_stability_uses_local_state_when_peer_expected_usd_differs() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = manager_at_par_for_signed_stability().await;
        let settlement_id = "66".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            CHANNEL_ID_HEX,
            909_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.5,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_909_000,
            true,
        )]);

        mgr.handle_payment_received(
            vec![record],
            Some("signed-payment-divergent-target".to_owned()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;

        assert_eq!(mgr.stable_channels[0].expected_usd.0, 10.0);
        assert_eq!(mgr.stable_channels[0].backing_sats, 9_091);
        assert_eq!(
            mgr.db
                .inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("applied"),
        );
    }

    #[tokio::test]
    async fn signed_stability_recovers_once_from_durable_backing_cas_conflict() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = manager_at_par_for_signed_stability().await;
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                USER_CHANNEL_ID_DECIMAL,
                10.0,
                9_999,
                40_001,
                None,
            )
            .unwrap();
        let settlement_id = "77".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            CHANNEL_ID_HEX,
            909_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.0,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_909_000,
            true,
        )]);

        mgr.handle_payment_received(
            vec![record],
            Some("signed-payment-stale-allocation".to_owned()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;

        assert_eq!(mgr.stable_channels[0].backing_sats, 9_090);
        assert_eq!(
            mgr.db
                .load_channel(USER_CHANNEL_ID_DECIMAL)
                .unwrap()
                .unwrap()
                .backing_sats,
            9_090,
        );
    }

    #[tokio::test]
    async fn signed_stability_migrates_a_legacy_noncanonical_channel_row() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = manager_at_par_for_signed_stability().await;
        let legacy_user_channel_id = format!(
            "{:032x}",
            USER_CHANNEL_ID_DECIMAL.parse::<u128>().unwrap()
        );
        mgr.db
            .save_channel(
                CHANNEL_ID_HEX,
                &legacy_user_channel_id,
                10.0,
                10_000,
                40_000,
                None,
            )
            .unwrap();
        assert!(mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().is_none());

        let settlement_id = "99".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            CHANNEL_ID_HEX,
            909_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.0,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_909_000,
            true,
        )]);

        mgr.handle_payment_received(
            vec![record],
            Some("signed-payment-legacy-channel-row".to_owned()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;

        assert_eq!(
            mgr.db
                .load_channel(USER_CHANNEL_ID_DECIMAL)
                .unwrap()
                .unwrap()
                .backing_sats,
            9_091,
        );
        assert!(mgr
            .db
            .load_channel(&legacy_user_channel_id)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn signed_stability_invalidates_an_untracked_channel_instead_of_retrying_forever() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let settlement_id = "88".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            CHANNEL_ID_HEX,
            1_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.0,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_001_000,
            true,
        )]);

        mgr.handle_payment_received(
            vec![record],
            Some("signed-payment-untracked-channel".to_owned()),
            Some(1_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;

        assert_eq!(
            mgr.db
                .inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("invalid"),
        );
        assert!(mgr
            .db
            .pending_inbound_stability_settlements(32)
            .unwrap()
            .is_empty());
        assert!(fake.verify_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn signed_stability_payment_rejects_amount_mismatch() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = manager_at_par_for_signed_stability().await;
        let settlement_id = "22".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            CHANNEL_ID_HEX,
            909_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.0,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            51_000_000,
            true,
        )]);

        mgr.handle_payment_received(
            vec![stability_marker(), record],
            Some("signed-payment-wrong-amount".to_owned()),
            Some(1_000_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);
        assert_eq!(
            mgr.db
                .inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            None
        );
    }

    #[tokio::test]
    async fn signed_stability_payment_is_bound_to_the_claimed_channel() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = manager_at_par_for_signed_stability().await;
        let settlement_id = "55".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            &"aa".repeat(32),
            909_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.0,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_909_000,
            true,
        )]);

        mgr.handle_payment_received(
            vec![record],
            Some("signed-payment-wrong-channel".to_owned()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);
        assert_eq!(
            mgr.db
                .inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("invalid")
        );
        assert!(fake.verify_calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn signed_stability_payment_retries_from_durable_inbox() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = manager_at_par_for_signed_stability().await;
        let settlement_id = "44".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            CHANNEL_ID_HEX,
            909_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.0,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_909_000,
            true,
        )]);

        // The event is durably registered, but cannot be accounted without a trusted price.
        mgr.handle_payment_received(
            vec![record],
            Some("signed-payment-retry".to_owned()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            0.0,
        )
        .await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);
        assert_eq!(
            mgr.db
                .inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("pending")
        );

        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 110_000.0)
            .await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 9_091);
        assert_eq!(
            mgr.db
                .inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("applied")
        );
    }

    #[tokio::test]
    async fn signed_stability_payment_rejects_invalid_signature_without_legacy_fallback() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = manager_at_par_for_signed_stability().await;
        let settlement_id = "33".repeat(32);
        let record = signed_stability_record(
            &settlement_id,
            CHANNEL_ID_HEX,
            909_000,
            stable_channels::stable::StabilityPaymentDirection::UserToLsp,
            10.0,
        );
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX,
            USER_CHANNEL_ID_DECIMAL,
            COUNTERPARTY_HEX,
            100_000,
            50_909_000,
            true,
        )])
        .with_verify_failure();

        mgr.handle_payment_received(
            vec![stability_marker(), record],
            Some("signed-payment-bad-signature".to_owned()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);
        assert_eq!(
            mgr.db
                .inbound_stability_settlement_state(&settlement_id)
                .unwrap()
                .as_deref(),
            Some("invalid")
        );
    }

    #[tokio::test]
    async fn incoming_stability_payment_resets_backing_and_preserves_native() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        // $10 target at $100k: equilibrium backing = 10_000 sats; user side 50_000 -> native 40_000.
        let fake0 = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(10.0), None, &fake0 as &dyn LdkServerCalls, 100_000.0).await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        // Snapshot balances at par (no drift at $100k, so nothing fires).
        mgr.run_tick(&fake0 as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);
        assert_eq!(mgr.stable_channels[0].stable_receiver_btc.sats, 50_000);

        // Price rises to $110k: user is $1 above par and settles 909 sats to the LSP.
        // Live user side drops 50_000 -> 49_091 (our side gains).
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_909_000, true,
        )]);
        mgr.handle_payment_received(
            vec![stability_marker()],
            Some("pay-1".to_string()),
            Some(909_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;

        let sc = &mgr.stable_channels[0];
        // Amount-proportional: backing 10_000 minus the 909 sats actually paid = 9_091,
        // one sat above the truncated equilibrium (9_090) — that residual sat is the honest
        // rounding remainder the wallet under-paid, not stolen surplus.
        assert_eq!(sc.backing_sats, 9_091, "backing is reduced by the settled amount");
        // Native absorbs only rounding, never the settlement: 49_091 - 9_091 = 40_000.
        assert_eq!(sc.native_sats, 40_000, "native sats must be preserved across the settlement");
        assert!(sc.backing_sats <= sc.stable_receiver_btc.sats, "backing may never exceed live balance");
    }

    #[tokio::test]
    async fn token_stability_payment_settles_only_the_amount_paid() {
        // Exploit guard: a 1-sat payment against a large above-par surplus must settle
        // exactly 1 sat, NOT reset backing to equilibrium (which would hand the entire
        // surplus to the sender as free native BTC for a fraction of a cent).
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let fake0 = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(10.0), None, &fake0 as &dyn LdkServerCalls, 100_000.0).await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        // Snapshot at par: backing = 10_000 sats, user side = 50_000.
        mgr.run_tick(&fake0 as &dyn LdkServerCalls, &push, 100_000.0).await;
        assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);

        // Price rises to $110k: the honest owed amount is ~910 sats. The attacker instead
        // keysends 1 sat with the same marker. The user paying 1 sat raises the LSP's
        // outbound by 1 sat (50_000_000 -> 50_001_000), so the user side drops 50_000 -> 49_999.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_001_000, true,
        )]);
        mgr.handle_payment_received(
            vec![stability_marker()],
            Some("attack-1".to_string()),
            Some(1_000),
            &fake as &dyn LdkServerCalls,
            110_000.0,
        )
        .await;

        let sc = &mgr.stable_channels[0];
        // Only 1 sat of drift settled: 10_000 - 1 = 9_999. The surplus stays owed as backing,
        // NOT erased to the $110k equilibrium of 9_090.
        assert_eq!(sc.backing_sats, 9_999, "a 1-sat payment settles only 1 sat of drift");
        assert_ne!(sc.backing_sats, 9_090, "backing must NOT collapse to equilibrium for a token payment");
        assert_eq!(sc.native_sats, 40_000, "the surplus is not reclassified as free native BTC");
    }

    #[tokio::test]
    async fn incoming_stability_payment_prevents_backstop_misfire() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let fake0 = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_000_000, true,
        )]);
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(10.0), None, &fake0 as &dyn LdkServerCalls, 100_000.0).await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        mgr.run_tick(&fake0 as &dyn LdkServerCalls, &push, 100_000.0).await;

        // User settles 909 sats; books reconciled at receive.
        let fake = FakeLdkServer::new(vec![make_channel(
            CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, 50_909_000, true,
        )]);
        mgr.handle_payment_received(
            vec![stability_marker()], Some("pay-2".to_string()), Some(909_000),
            &fake as &dyn LdkServerCalls, 110_000.0,
        ).await;
        let expected_before = mgr.stable_channels[0].expected_usd.0;

        // Two ticks at the new price: without receive-time reconcile the backstop
        // would read the settled sats as an unreconciled spend and deduct expected_usd.
        stable_channels::audit::enable_test_capture();
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 110_000.0).await;
        mgr.run_tick(&fake as &dyn LdkServerCalls, &push, 110_000.0).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        assert!(
            !events.iter().any(|(e, _)| e == "BACKSTOP_STABLE_DEDUCTED"),
            "settled stability payment must not trigger the backstop"
        );
        assert_eq!(
            mgr.stable_channels[0].expected_usd.0, expected_before,
            "expected_usd must survive a settled stability payment"
        );
    }

    #[tokio::test]
    async fn ambiguous_incoming_stability_payment_mutates_nothing() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        const CHAN2_ID: &str = "aa634c603646c60b0df9f07c3011708652125915c80300a9bb8fb37c9c0de05b";
        const UID2_HEX: &str = "00000000000000000000000000000002";
        // Two identical channels: an identical balance drop on both is unattributable.
        let mk = |outbound_msat: u64| {
            vec![
                make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_HEX, COUNTERPARTY_HEX, 100_000, outbound_msat, true),
                make_channel(CHAN2_ID, UID2_HEX, COUNTERPARTY_HEX, 100_000, outbound_msat, true),
            ]
        };
        let fake0 = FakeLdkServer::new(mk(50_000_000));
        mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(10.0), None, &fake0 as &dyn LdkServerCalls, 100_000.0).await;
        mgr.edit_stable_channel(CHAN2_ID, Some(10.0), None, &fake0 as &dyn LdkServerCalls, 100_000.0).await;
        let push = std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::push::PushService::new(&crate::config::PushConfig::default(), mgr.data_dir()),
        ));
        mgr.run_tick(&fake0 as &dyn LdkServerCalls, &push, 100_000.0).await;
        let backing_before: Vec<u64> = mgr.stable_channels.iter().map(|s| s.backing_sats).collect();

        let fake = FakeLdkServer::new(mk(50_909_000));
        stable_channels::audit::enable_test_capture();
        mgr.handle_payment_received(
            vec![stability_marker()], Some("pay-3".to_string()), Some(909_000),
            &fake as &dyn LdkServerCalls, 110_000.0,
        ).await;
        let events = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();

        let backing_after: Vec<u64> = mgr.stable_channels.iter().map(|s| s.backing_sats).collect();
        assert_eq!(backing_before, backing_after, "ambiguous attribution must not touch the books");
        assert!(
            events.iter().any(|(e, d)| e == "STABILITY_RECEIVE_UNATTRIBUTED"
                && d.get("candidates").and_then(|v| v.as_u64()) == Some(2)),
            "the miss must be audited with the candidate count"
        );
    }

    const SPLICE_TXO: &str = "4a5e1e4baab89f3a32518a88c31bc87f618f76673e2cc77ab2127b7afdeda33b:1";

    fn ledger_for(db: &stable_channels::db::Database, identifier: &str) -> Vec<stable_channels::ledger::LedgerEvent> {
        db.list_ledger_events(&stable_channels::ledger::LedgerQuery {
            identifier: Some(identifier.into()),
            limit: 50,
            ..Default::default()
        })
        .unwrap()
        .events
    }

    #[tokio::test]
    async fn splice_lifecycle_events_land_in_the_user_channel_ledger() {
        use ldk_server_client::ldk_server_grpc::events::{
            event_envelope::Event, SpliceNegotiated, SpliceNegotiationFailed,
        };
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let db = mgr.db.clone();
        stable_channels::audit::set_audit_ledger((*db).clone());
        let fake = FakeLdkServer::new(vec![]);
        let negotiated = Event::SpliceNegotiated(SpliceNegotiated {
            channel_id: CHANNEL_ID_HEX.into(),
            user_channel_id: USER_CHANNEL_ID_DECIMAL.into(),
            counterparty_node_id: COUNTERPARTY_HEX.into(),
            new_funding_txo: SPLICE_TXO.into(),
        });
        let failed = Event::SpliceNegotiationFailed(SpliceNegotiationFailed {
            channel_id: CHANNEL_ID_HEX.into(),
            user_channel_id: USER_CHANNEL_ID_DECIMAL.into(),
            counterparty_node_id: COUNTERPARTY_HEX.into(),
        });
        for event in [negotiated.clone(), negotiated, failed] {
            let outcome = crate::event_loop::dispatch_event(Some(event), &mut mgr, &db, &fake, 80_000.0, None).await;
            assert_eq!(outcome, crate::event_loop::DispatchOutcome::Continue);
        }
        let events = ledger_for(&db, USER_CHANNEL_ID_DECIMAL);
        let negotiated: Vec<_> = events.iter().filter(|e| e.event_type == "SPLICE_NEGOTIATED").collect();
        assert_eq!(negotiated.len(), 1, "a replayed SpliceNegotiated is recorded once");
        assert_eq!(negotiated[0].category, "channel");
        assert!(negotiated[0].refs.iter().any(|r| r.role == "transaction_id" && r.value == SPLICE_TXO));
        let failed = events.iter().find(|e| e.event_type == "SPLICE_NEGOTIATION_FAILED").expect("failed round must be audited");
        assert_eq!(failed.category, "channel");
        assert_eq!(failed.status, "failed");
        assert_eq!(failed.detail["counterparty_node_id"], COUNTERPARTY_HEX);
        assert!(mgr.stable_channels.is_empty(), "splice events are audit-only");
        assert!(fake.sends.lock().unwrap().is_empty(), "splice events are audit-only");
    }

    #[tokio::test]
    async fn failed_payment_row_records_the_ldk_failure_reason() {
        use ldk_server_client::ldk_server_grpc::events::{
            event_envelope::Event, PaymentFailed, PaymentFailureReason,
        };
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let db = mgr.db.clone();
        stable_channels::audit::set_audit_ledger((*db).clone());
        let fake = FakeLdkServer::new(vec![]);
        for (id, reason) in [("route-miss", Some(PaymentFailureReason::RouteNotFound as i32)), ("no-reason", None)] {
            let event = Event::PaymentFailed(PaymentFailed {
                payment_id: id.into(),
                payment: Some(GrpcPayment {
                    payment_id: id.into(),
                    amount_msat: Some(1),
                    direction: 1,
                    status: PaymentStatus::Failed as i32,
                    ..Default::default()
                }),
                reason,
            });
            crate::event_loop::dispatch_event(Some(event), &mut mgr, &db, &fake, 80_000.0, None).await;
        }
        let row = |id: &str| ledger_for(&db, id).into_iter().find(|e| e.event_type == "PAYMENT_FAILED").unwrap();
        assert_eq!(row("route-miss").detail["reason"], "ROUTE_NOT_FOUND");
        assert!(row("no-reason").detail["reason"].is_null());
    }

    #[tokio::test]
    async fn pending_channel_row_records_funding_outpoint_and_temporary_id() {
        use ldk_server_client::ldk_server_grpc::events::{
            event_envelope::Event, ChannelState, ChannelStateChanged,
        };
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let db = mgr.db.clone();
        stable_channels::audit::set_audit_ledger((*db).clone());
        let fake = FakeLdkServer::new(vec![]);
        let event = Event::ChannelStateChanged(ChannelStateChanged {
            channel_id: CHANNEL_ID_HEX.into(),
            user_channel_id: USER_CHANNEL_ID_DECIMAL.into(),
            counterparty_node_id: Some(COUNTERPARTY_HEX.into()),
            state: ChannelState::Pending as i32,
            funding_txo: Some(SPLICE_TXO.into()),
            former_temporary_channel_id: Some("7e3a8b".into()),
            ..Default::default()
        });
        crate::event_loop::dispatch_event(Some(event), &mut mgr, &db, &fake, 80_000.0, None).await;
        let row = ledger_for(&db, USER_CHANNEL_ID_DECIMAL)
            .into_iter()
            .find(|e| e.event_type == "CHANNEL_PENDING")
            .unwrap();
        assert_eq!(row.detail["funding_txo"], SPLICE_TXO);
        assert_eq!(row.detail["former_temporary_channel_id"], "7e3a8b");
        assert!(row.refs.iter().any(|r| r.role == "transaction_id" && r.value == SPLICE_TXO));
    }

    fn channel_with_snapshot_fields() -> GrpcChannel {
        use ldk_server_client::ldk_server_grpc::types::{ChannelShutdownState, ReserveType};
        GrpcChannel {
            short_channel_id: Some(934_190_049_236_975_617),
            outbound_scid_alias: Some(17_592_186_044_417),
            inbound_htlc_minimum_msat: 1_000,
            reserve_type: Some(ReserveType::Adaptive as i32),
            channel_shutdown_state: Some(ChannelShutdownState::NotShuttingDown as i32),
            ..make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 40_000_000, true)
        }
    }

    #[tokio::test]
    async fn ready_tracked_row_records_channel_snapshot_fields() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let db = mgr.db.clone();
        stable_channels::audit::set_audit_ledger((*db).clone());
        let fake = FakeLdkServer::new(vec![channel_with_snapshot_fields()]);
        mgr.handle_channel_ready(
            CHANNEL_ID_HEX.into(),
            USER_CHANNEL_ID_DECIMAL.into(),
            Some(SPLICE_TXO.into()),
            &fake,
            80_000.0,
        )
        .await;
        let row = ledger_for(&db, USER_CHANNEL_ID_DECIMAL)
            .into_iter()
            .find(|e| e.event_type == "CHANNEL_READY_TRACKED")
            .unwrap();
        assert_eq!(row.detail["short_channel_id"], 934_190_049_236_975_617u64);
        assert_eq!(row.detail["outbound_scid_alias"], 17_592_186_044_417u64);
        assert_eq!(row.detail["inbound_htlc_minimum_msat"], 1_000u64);
        assert_eq!(row.detail["reserve_type"], "ADAPTIVE");
        assert_eq!(row.detail["channel_shutdown_state"], "NOT_SHUTTING_DOWN");
        assert_eq!(row.detail["funding_txo"], SPLICE_TXO);
    }

    #[tokio::test]
    async fn reconstructed_channel_row_records_channel_snapshot_fields() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        let fake = FakeLdkServer::new(vec![channel_with_snapshot_fields()]);
        crate::backfill::reconcile_event_history(&fake, &db, None).await;
        let row = ledger_for(&db, USER_CHANNEL_ID_DECIMAL)
            .into_iter()
            .find(|e| e.event_type == "CHANNEL_RECONSTRUCTED")
            .unwrap();
        assert_eq!(row.detail["short_channel_id"], 934_190_049_236_975_617u64);
        assert_eq!(row.detail["reserve_type"], "ADAPTIVE");
        assert_eq!(row.detail["channel_shutdown_state"], "NOT_SHUTTING_DOWN");
        crate::backfill::reconcile_event_history(&fake, &db, None).await;
        let rows = ledger_for(&db, USER_CHANNEL_ID_DECIMAL)
            .into_iter()
            .filter(|e| e.event_type == "CHANNEL_RECONSTRUCTED")
            .count();
        assert_eq!(rows, 1, "an unchanged snapshot is not reconstructed again");
    }

    #[tokio::test]
    async fn shutdown_stage_rows_reach_the_ledger_once_across_restarts() {
        use ldk_server_client::ldk_server_grpc::types::ChannelShutdownState;
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        let closing = GrpcChannel {
            channel_shutdown_state: Some(ChannelShutdownState::ShutdownInitiated as i32),
            ..make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 40_000_000, false)
        };
        let record = |prev: &std::collections::HashMap<String, String>, channel: GrpcChannel| {
            let (shutdowns, next) = crate::observability::shutdown_audit_data(prev, &[channel]);
            let records = crate::observability::ObservedRecords { shutdowns, ..Default::default() };
            crate::observability::write_observed_records(records, &std::collections::HashMap::new());
            next
        };
        let seen = record(&std::collections::HashMap::new(), closing.clone());
        // A daemon restart forgets the in-memory baseline and sees the same stage again.
        record(&std::collections::HashMap::new(), closing.clone());
        let resolving = GrpcChannel {
            channel_shutdown_state: Some(ChannelShutdownState::ResolvingHtlcs as i32),
            ..closing
        };
        record(&seen, resolving);
        let rows: Vec<_> = ledger_for(&db, USER_CHANNEL_ID_DECIMAL)
            .into_iter()
            .filter(|e| e.event_type == "CHANNEL_SHUTDOWN_STATE_CHANGED")
            .collect();
        let mut stages: Vec<_> = rows.iter().map(|e| e.detail["shutdown_state"].as_str().unwrap().to_owned()).collect();
        stages.sort();
        assert_eq!(stages, vec!["RESOLVING_HTLCS", "SHUTDOWN_INITIATED"]);
        assert!(rows.iter().all(|e| e.category == "channel"));
    }

    #[tokio::test]
    async fn forwarded_rows_record_the_jit_skimmed_fee() {
        use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, PaymentForwarded};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut mgr = make_manager();
        let db = mgr.db.clone();
        stable_channels::audit::set_audit_ledger((*db).clone());
        let locator = |channel_id: &str, user_channel_id: &str, node_id: &str| HtlcLocator {
            channel_id: channel_id.into(),
            user_channel_id: Some(user_channel_id.into()),
            node_id: Some(node_id.into()),
            amount_msat: None,
        };
        let missed = GrpcForwardedPayment { skimmed_fee_msat: Some(4_000), total_fee_earned_msat: Some(4_500), ..fwd("gap-prev", "gap-next", 80_000) };
        let fake = FakeLdkServer::new(vec![]).with_forwarded(vec![missed]);
        let event = Event::PaymentForwarded(PaymentForwarded {
            prev_htlcs: vec![locator("live-prev", "10", "02aa")],
            next_htlcs: vec![locator("live-next", "20", "02bb")],
            total_fee_earned_msat: Some(3_000),
            skimmed_fee_msat: Some(2_500),
            outbound_amount_forwarded_msat: 90_000,
            ..Default::default()
        });
        crate::event_loop::dispatch_event(Some(event), &mut mgr, &db, &fake, 80_000.0, None).await;
        crate::backfill::backfill_forwards(&fake, &db, None).await;
        let live_row = ledger_for(&db, "live-prev").into_iter().find(|e| e.event_type == "PAYMENT_FORWARDED").unwrap();
        assert_eq!(live_row.detail["skimmed_fee_msat"], 2_500u64);
        let backfill_row = ledger_for(&db, "gap-prev").into_iter().find(|e| e.event_type == "PAYMENT_FORWARDED_BACKFILL").unwrap();
        assert_eq!(backfill_row.detail["skimmed_fee_msat"], 4_000u64);
    }

    #[tokio::test]
    async fn forward_backfill_reports_a_gap_when_ldk_server_keeps_only_stats() {
        use ldk_server_client::ldk_server_grpc::types::ForwardedPaymentTrackingMode;
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let stats = FakeLdkServer::new(vec![])
            .with_forwarded(vec![fwd("aa", "bb", 1_000)])
            .with_tracking_mode(ForwardedPaymentTrackingMode::Stats);
        let result = crate::backfill::backfill_forwards(&stats, &db, None).await;
        assert_eq!(result.emitted, 0);
        assert!(result.failure.is_none());
        assert!(result.incomplete.as_deref().unwrap().contains("forwarded_payment_tracking_mode"));
        assert_eq!(stats.forward_calls.load(Ordering::SeqCst), 0, "stats mode has no per-payment list to read");

        let detailed = FakeLdkServer::new(vec![])
            .with_forwarded(vec![fwd("aa", "bb", 1_000)])
            .with_tracking_mode(ForwardedPaymentTrackingMode::Detailed);
        let result = crate::backfill::backfill_forwards(&detailed, &db, None).await;
        assert_eq!(result.emitted, 1);
        assert!(result.incomplete.is_none());
    }

    #[tokio::test]
    async fn backfilled_forward_rows_carry_the_ldk_forward_id_and_time() {
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let dated = GrpcForwardedPayment {
            id: "7f3a9c0e41d2".into(),
            forwarded_at_timestamp: 1_758_000_000,
            ..fwd("dated-prev", "dated-next", 5_000)
        };
        let undated = fwd("undated-prev", "undated-next", 6_000);
        let fake = FakeLdkServer::new(vec![]).with_forwarded(vec![dated, undated]);
        crate::backfill::backfill_forwards(&fake, &db, None).await;
        let row = ledger_for(&db, "dated-prev").into_iter().find(|e| e.event_type == "PAYMENT_FORWARDED_BACKFILL").unwrap();
        assert_eq!(row.detail["forwarded_payment_id"], "7f3a9c0e41d2");
        assert_eq!(row.occurred_at_ms, 1_758_000_000_000, "the row is placed at the real forwarding time");
        let row = ledger_for(&db, "undated-prev").into_iter().find(|e| e.event_type == "PAYMENT_FORWARDED_BACKFILL").unwrap();
        assert!(row.occurred_at_ms > 1_758_000_000_000, "an unknown forwarding time falls back to now");
    }

    #[tokio::test]
    async fn equal_forward_history_values_keep_distinct_ids_across_pages_and_restarts() {
        let dir = tempdir().unwrap();
        let first = GrpcForwardedPayment { id: "first-history-id".into(), ..fwd("same-prev", "same-next", 5_000) };
        let second = GrpcForwardedPayment { id: "second-history-id".into(), ..first.clone() };
        let fake = FakeLdkServer::new(vec![])
            .with_forwarded(vec![first.clone(), second, first])
            .with_forward_cursor("repeated-page".into());
        {
            let db = stable_channels::db::Database::open(dir.path()).unwrap();
            let result = crate::backfill::backfill_forwards(&fake, &db, None).await;
            assert_eq!(result.emitted, 2, "only upstream IDs identify payment occurrences");
            assert!(result.incomplete.as_deref().unwrap().contains("repeated"));
        }
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        assert_eq!(crate::backfill::backfill_forwards(&fake, &db, None).await.emitted, 0);
        let rows: Vec<_> = ledger_for(&db, "same-prev").into_iter()
            .filter(|row| row.event_type == "PAYMENT_FORWARDED_BACKFILL").collect();
        assert_eq!(rows.len(), 2);
        assert_ne!(rows[0].detail["forwarded_payment_id"], rows[1].detail["forwarded_payment_id"]);
    }

    #[tokio::test]
    async fn repeated_live_forwards_and_history_keep_ambiguous_provenance() {
        let mut mgr = make_manager();
        let db = mgr.db.clone();
        let history = GrpcForwardedPayment {
            id: "history-one".into(),
            forwarded_at_timestamp: StableChannelManager::unix_time_secs().max(0) as u64,
            ..fwd("same-prev", "same-next", 1_000)
        };
        let fake = FakeLdkServer::new(vec![]).with_forwarded(vec![
            history.clone(), GrpcForwardedPayment { id: "history-two".into(), ..history },
        ]);
        for _ in 0..2 {
            mgr.handle_payment_forwarded("10".into(), Some("20".into()), "same-prev".into(), "same-next".into(), "02aa".into(), "02bb".into(), 1_000, Some(7), None, true, &fake, 80_000.0).await;
        }
        assert_eq!(ledger_for(&db, "same-prev").len(), 2, "equal live occurrences are not replays");
        assert_eq!(crate::backfill::backfill_forwards(&fake, &db, None).await.emitted, 2);
        assert_eq!(crate::backfill::backfill_forwards(&fake, &db, None).await.emitted, 0);
        let rows = ledger_for(&db, "same-prev");
        assert_eq!(rows.len(), 4);
        assert!(rows.iter().filter(|row| row.event_type == "PAYMENT_FORWARDED_BACKFILL")
            .all(|row| row.detail["forward_correlation"]["status"] == "ambiguous"));
    }

    #[tokio::test]
    async fn backfill_before_buffered_live_delivery_preserves_both_observations() {
        let mut mgr = make_manager();
        let db = mgr.db.clone();
        let history = GrpcForwardedPayment {
            id: "buffered-history".into(),
            forwarded_at_timestamp: StableChannelManager::unix_time_secs().max(0) as u64,
            ..fwd("buffered-prev", "buffered-next", 1_000)
        };
        let fake = FakeLdkServer::new(vec![]).with_forwarded(vec![history]);
        assert_eq!(crate::backfill::backfill_forwards(&fake, &db, None).await.emitted, 1);
        mgr.handle_payment_forwarded("10".into(), Some("20".into()), "buffered-prev".into(), "buffered-next".into(), "02aa".into(), "02bb".into(), 1_000, Some(7), None, true, &fake, 80_000.0).await;
        let rows = ledger_for(&db, "buffered-prev");
        assert_eq!(rows.len(), 2);
        let live = rows.iter().find(|row| row.event_type == "PAYMENT_FORWARDED").unwrap();
        let history = rows.iter().find(|row| row.event_type == "PAYMENT_FORWARDED_BACKFILL").unwrap();
        assert_eq!(live.detail["forward_correlation"]["candidate_event_id"], history.id);
        assert_eq!(live.detail["forward_correlation"]["exact_identity"], false);
        assert_eq!(crate::backfill::backfill_forwards(&fake, &db, None).await.emitted, 0);
    }

    #[tokio::test]
    async fn idless_forward_history_preserves_evidence_without_inventing_replay_identity() {
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let idless = GrpcForwardedPayment { id: String::new(), ..fwd("idless-prev", "idless-next", 1_000) };
        let fake = FakeLdkServer::new(vec![]).with_forwarded(vec![idless.clone(), idless]);
        for _ in 0..2 {
            let result = crate::backfill::backfill_forwards(&fake, &db, None).await;
            assert_eq!(result.emitted, 0);
            assert!(result.incomplete.as_deref().unwrap().contains("durable IDs"));
            assert!(result.failure.is_none());
        }
        let rows = db.list_ledger_events(&stable_channels::ledger::LedgerQuery { limit: 20, ..Default::default() }).unwrap().events;
        assert_eq!(rows.len(), 1, "an unchanged evidence snapshot does not grow on reconnect");
        assert_eq!(rows[0].event_type, "FORWARD_HISTORY_IDENTITY_GAP");
        assert_eq!(rows[0].detail["observations"].as_array().unwrap().len(), 2, "multiplicity is retained as evidence, not discarded by fingerprint");
        assert!(rows[0].detail["unique_payment_count"].is_null());
    }

    fn onchain_channel_tx(
        payment_id: &str,
        tx_type: ldk_server_client::ldk_server_grpc::types::transaction_type::Kind,
        confirmed_at: Option<u32>,
    ) -> GrpcPayment {
        use ldk_server_client::ldk_server_grpc::types::{
            confirmation_status, payment_kind, ConfirmationStatus, Confirmed, Onchain, PaymentKind,
            TransactionType, Unconfirmed,
        };
        let status = match confirmed_at {
            Some(height) => confirmation_status::Status::Confirmed(Confirmed { block_hash: "00ab".into(), height, timestamp: 1_758_000_000 }),
            None => confirmation_status::Status::Unconfirmed(Unconfirmed {}),
        };
        GrpcPayment {
            payment_id: payment_id.into(),
            kind: Some(PaymentKind {
                kind: Some(payment_kind::Kind::Onchain(Onchain {
                    txid: format!("{payment_id}-txid"),
                    status: Some(ConfirmationStatus { status: Some(status) }),
                    tx_type: Some(TransactionType { kind: Some(tx_type) }),
                })),
            }),
            amount_msat: Some(100_000_000),
            direction: 1,
            status: if confirmed_at.is_some() { PaymentStatus::Succeeded } else { PaymentStatus::Pending } as i32,
            ..Default::default()
        }
    }

    fn funding_of(channel_id: &str) -> ldk_server_client::ldk_server_grpc::types::transaction_type::Kind {
        use ldk_server_client::ldk_server_grpc::types::{transaction_type, Funding, TransactionChannel};
        transaction_type::Kind::Funding(Funding {
            channels: vec![TransactionChannel { counterparty_node_id: COUNTERPARTY_HEX.into(), channel_id: channel_id.into() }],
        })
    }

    #[tokio::test]
    async fn onchain_funding_rows_follow_the_transaction_until_it_confirms() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        let channel = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 40_000_000, true);
        let fake = FakeLdkServer::new(vec![channel.clone()])
            .with_payments(vec![onchain_channel_tx("funding", funding_of(CHANNEL_ID_HEX), None)])
            .with_payments_page_size(1);
        let mut pending = std::collections::HashSet::new();
        crate::observability::record_onchain_channel_txs(&fake, &db, &[channel.clone()], &mut pending).await;
        assert!(pending.contains("funding"), "an unconfirmed channel transaction is tracked");

        // A newer Lightning payment pushes the funding transaction off the first page before it confirms.
        *fake.payments.lock().unwrap() = vec![
            GrpcPayment { payment_id: "newer-lightning".into(), ..Default::default() },
            onchain_channel_tx("funding", funding_of(CHANNEL_ID_HEX), Some(861_204)),
        ];
        crate::observability::record_onchain_channel_txs(&fake, &db, &[channel.clone()], &mut pending).await;
        assert!(pending.is_empty(), "a confirmed transaction is no longer tracked");

        // After a restart the confirmed state is seen again but not written twice.
        *fake.payments_page_size.lock().unwrap() = None;
        crate::observability::record_onchain_channel_txs(&fake, &db, &[channel], &mut std::collections::HashSet::new()).await;

        let rows: Vec<_> = ledger_for(&db, USER_CHANNEL_ID_DECIMAL)
            .into_iter()
            .filter(|e| e.event_type == "CHANNEL_ONCHAIN_TX")
            .collect();
        let mut statuses: Vec<_> = rows.iter().map(|e| e.status.clone()).collect();
        statuses.sort();
        assert_eq!(statuses, vec!["completed", "pending"]);
        assert!(rows.iter().all(|e| e.category == "channel" && e.detail["tx_type"] == "FUNDING"));
    }

    #[tokio::test]
    async fn reconnect_onchain_work_is_atomic_and_failed_confirmation_remains_retryable() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        let channel = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 40_000_000, true);
        let mut first = onchain_channel_tx("backfilled", funding_of(CHANNEL_ID_HEX), Some(861_300));
        first.status = PaymentStatus::Pending as i32;
        first.latest_update_timestamp = 1;
        let fake = FakeLdkServer::new(vec![channel]).with_payments(vec![first]);
        let counts = crate::backfill::reconcile_event_history(&fake, &db, None).await;
        assert_eq!(counts.failed_scopes, 0);
        // No projection refresh/poller restart is needed: backfill enrolls work in its transaction.
        assert_eq!(db.onchain_audit_pending_ids(100, false).unwrap(), vec!["backfilled"]);

        let mut confirmed = onchain_channel_tx("backfilled", funding_of(CHANNEL_ID_HEX), Some(861_300));
        confirmed.latest_update_timestamp = 2;
        *fake.payments.lock().unwrap() = vec![confirmed];
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        conn.execute_batch(
            "CREATE TRIGGER fail_backfill_confirmation BEFORE INSERT ON ledger_events
             WHEN NEW.event_type = 'CHANNEL_ONCHAIN_TX' AND NEW.status = 'completed'
             BEGIN SELECT RAISE(FAIL, 'injected confirmation failure'); END;",
        ).unwrap();
        let counts = crate::backfill::reconcile_event_history(&fake, &db, None).await;
        assert_eq!(counts.failed_scopes, 1, "a failed audit write must prevent complete recovery");
        assert_eq!(db.onchain_audit_pending_ids(100, false).unwrap(), vec!["backfilled"]);
        conn.execute_batch("DROP TRIGGER fail_backfill_confirmation").unwrap();
        let counts = crate::backfill::reconcile_event_history(&fake, &db, None).await;
        assert_eq!(counts.failed_scopes, 0);
        assert!(db.onchain_audit_pending_ids(100, false).unwrap().is_empty());
        crate::backfill::reconcile_event_history(&fake, &db, None).await;
        let rows: Vec<_> = ledger_for(&db, USER_CHANNEL_ID_DECIMAL).into_iter()
            .filter(|row| row.event_type == "CHANNEL_ONCHAIN_TX").collect();
        assert_eq!(rows.len(), 2, "successful reconnect retries deduplicate");
    }

    #[tokio::test]
    async fn reconnect_reconstruction_links_a_close_transaction_to_its_closed_channel() {
        use ldk_server_client::ldk_server_grpc::types::{transaction_type, CooperativeClose};
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        db.save_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 0.0, 0, 0, None).unwrap();
        db.mark_channel_closed(USER_CHANNEL_ID_DECIMAL).unwrap();
        let close = transaction_type::Kind::CooperativeClose(CooperativeClose {
            counterparty_node_id: COUNTERPARTY_HEX.into(),
            channel_id: CHANNEL_ID_HEX.into(),
        });
        let fake = FakeLdkServer::new(vec![]).with_payments(vec![onchain_channel_tx("close", close, Some(861_300))]);
        crate::backfill::reconcile_event_history(&fake, &db, None).await;
        let rows: Vec<_> = ledger_for(&db, USER_CHANNEL_ID_DECIMAL)
            .into_iter()
            .filter(|e| e.event_type == "CHANNEL_ONCHAIN_TX")
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].detail["tx_type"], "COOPERATIVE_CLOSE");
        assert_eq!(rows[0].status, "completed");
    }

    #[tokio::test]
    async fn forward_backfill_reports_forwards_lost_past_ldk_retention_but_still_backfills() {
        use ldk_server_client::ldk_server_grpc::types::ForwardedPaymentTrackingMode;
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let fake = FakeLdkServer::new(vec![])
            .with_forwarded(vec![fwd("aa", "bb", 1_000)])
            .with_tracking_mode(ForwardedPaymentTrackingMode::Detailed);
        let long_ago = StableChannelManager::unix_time_secs() as i64 * 1_000 - 3 * 3_600_000;
        let result = crate::backfill::backfill_forwards(&fake, &db, Some(long_ago)).await;
        assert_eq!(result.emitted, 1, "what LDK Server still holds is backfilled");
        assert!(result.incomplete.is_none());
        assert!(result.lost.as_deref().unwrap().contains("hourly"));

        let just_now = StableChannelManager::unix_time_secs() as i64 * 1_000 - 60_000;
        let result = crate::backfill::backfill_forwards(&fake, &db, Some(just_now)).await;
        assert!(result.lost.is_none(), "a short gap is fully inside LDK Server's detailed history");
    }

    #[tokio::test]
    async fn reconnect_counts_retention_loss_without_blocking_the_gap_from_closing() {
        use ldk_server_client::ldk_server_grpc::types::ForwardedPaymentTrackingMode;
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        let fake = FakeLdkServer::new(vec![]).with_tracking_mode(ForwardedPaymentTrackingMode::Detailed);
        let counts = crate::backfill::reconcile_event_history(&fake, &db, Some(1_000)).await;
        assert_eq!(counts.lost_scopes, 1);
        assert_eq!(counts.incomplete_scopes, 0, "unrecoverable history must not keep the gap open forever");
        assert_eq!(counts.failed_scopes, 0);
        let row = db
            .list_ledger_events(&stable_channels::ledger::LedgerQuery { limit: 50, ..Default::default() })
            .unwrap()
            .events
            .into_iter()
            .find(|e| e.event_type == "RECONCILIATION_GAP_DETECTED")
            .unwrap();
        assert_eq!(row.detail["scope"], "forwards");
        assert_eq!(row.detail["recoverable"], false);
        assert_eq!(row.detail["gap_started_ms"], 1_000);
    }

    #[tokio::test]
    async fn an_unreadable_tracking_mode_marks_forwards_incomplete() {
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let mut fake = FakeLdkServer::new(vec![]).with_forwarded(vec![fwd("aa", "bb", 1_000)]);
        fake.tracking_mode_fails = true;
        let result = crate::backfill::backfill_forwards(&fake, &db, None).await;
        assert!(result.incomplete.as_deref().unwrap().contains("tracking mode"));
        assert_eq!(result.emitted, 1, "the list is still read");
    }

    #[tokio::test]
    async fn a_restart_keeps_following_transactions_that_were_unconfirmed() {
        let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        stable_channels::audit::set_audit_ledger(db.clone());
        let channel = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 40_000_000, true);
        let fake = FakeLdkServer::new(vec![channel.clone()])
            .with_payments(vec![onchain_channel_tx("funding", funding_of(CHANNEL_ID_HEX), None)]);
        crate::observability::record_onchain_channel_txs(&fake, &db, &[channel.clone()], &mut std::collections::HashSet::new()).await;

        // The daemon restarts; meanwhile newer payments push the transaction off the first page and it confirms.
        *fake.payments.lock().unwrap() = vec![
            GrpcPayment { payment_id: "newer-lightning".into(), ..Default::default() },
            onchain_channel_tx("funding", funding_of(CHANNEL_ID_HEX), Some(861_204)),
        ];
        *fake.payments_page_size.lock().unwrap() = Some(1);
        let mut pending = crate::observability::pending_onchain_payment_ids(&db);
        assert!(pending.contains("funding"), "the ledger's unsettled rows seed the new process");
        crate::observability::record_onchain_channel_txs(&fake, &db, &[channel], &mut pending).await;

        let mut statuses: Vec<_> = ledger_for(&db, USER_CHANNEL_ID_DECIMAL)
            .into_iter()
            .filter(|e| e.event_type == "CHANNEL_ONCHAIN_TX")
            .map(|e| e.status)
            .collect();
        statuses.sort();
        assert_eq!(statuses, vec!["completed", "pending"]);
        assert!(pending.is_empty());
    }

    // These tests hold AUDIT_TEST_GUARD across awaits, as the tests above do.
    #[allow(clippy::await_holding_lock)]
    mod books_pass {
        use super::*;
        use crate::event_inbox::{Entry, Inbox};
        use ldk_server_client::ldk_server_grpc::types::ChannelForwardingStats;
        use stable_channels::db::{BookedBalance, CheckState, ForwardCursor, GapDirection, GapKind};

        const UID: u128 = 189476124653200987495269098788434301048;

        const RESERVE_SATS: u64 = 1_000;

        pub(crate) fn totals(channel_id: &str, spent_msat: u64, spent_count: u64, received_msat: u64, received_count: u64) -> ChannelForwardingStats {
            ChannelForwardingStats {
                channel_id: channel_id.to_owned(),
                total_inbound_amount_msat: spent_msat,
                inbound_payments_forwarded: spent_count,
                total_outbound_amount_msat: received_msat,
                outbound_payments_forwarded: received_count,
                ..Default::default()
            }
        }

        // What LDK has counted so far: three forwards out of the user and two into them, through the routing channel.
        pub(crate) fn totals_so_far() -> Vec<ChannelForwardingStats> {
            vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_342_650, 3)]
        }

        // The same after one more forward out of the user, of 10,000 msat with a 500 msat fee.
        fn totals_after_a_forward_out() -> Vec<ChannelForwardingStats> {
            vec![totals(CHANNEL_ID_HEX, 7_360_500, 4, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_352_650, 4)]
        }

        fn cursor_so_far() -> ForwardCursor {
            ForwardCursor { spent_msat: 7_350_000, spent_count: 3, received_msat: 4_125_500, received_count: 2 }
        }

        /// Sets the user's side of the 100k channel, the reserve LDK holds for them included.
        pub(crate) fn user_holds(fake: &FakeLdkServer, user_msat: u64) {
            let mut channels = fake.channels.lock().unwrap();
            let channel = &mut channels[0];
            channel.inbound_capacity_msat = user_msat.saturating_sub(channel.counterparty_unspendable_punishment_reserve * 1000);
            channel.outbound_capacity_msat = 100_000_000 - user_msat;
            channel.next_outbound_htlc_limit_msat = channel.outbound_capacity_msat;
        }

        /// A channel with `target_usd` at $100k on the user's 50,000 sats, with LDK's totals and an event inbox attached.
        pub(crate) async fn fixture(target_usd: f64) -> (StableChannelManager, FakeLdkServer, std::sync::Arc<Inbox>) {
            let mut channel = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true);
            channel.counterparty_unspendable_punishment_reserve = RESERVE_SATS;
            channel.inbound_capacity_msat -= RESERVE_SATS * 1000;
            let fake = FakeLdkServer::new(vec![channel]).with_forwarding_stats(totals_so_far());
            let mut mgr = make_manager();
            assert!(mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(target_usd), None, &fake as &dyn LdkServerCalls, 100_000.0).await.ok);
            let inbox = std::sync::Arc::new(Inbox::in_memory());
            mgr.attach_event_inbox(inbox.clone());
            (mgr, fake, inbox)
        }

        async fn ticks(mgr: &mut StableChannelManager, fake: &FakeLdkServer, count: usize) {
            for _ in 0..count {
                mgr.run_tick_plan(fake as &dyn LdkServerCalls, 100_000.0, TickScope::All).await;
                mgr.run_books_tick(fake as &dyn LdkServerCalls).await;
            }
        }

        /// The node reports every SYNC the LSP sent so far as delivered, as it does within seconds for a wallet that is online.
        async fn syncs_delivered(mgr: &mut StableChannelManager, fake: &FakeLdkServer) {
            let sent = fake.sends.lock().unwrap().len();
            for n in 1..=sent {
                let payment_id = if n == 1 { "fake-payment-id".to_owned() } else { format!("fake-payment-id-{n}") };
                outcome(mgr, fake, &payment_id, Some(1), true).await;
            }
        }

        /// One tick where `change` lands between the books' own channel read and their totals read.
        async fn tick_changing_between_the_books_reads(mgr: &mut StableChannelManager, fake: &'static FakeLdkServer, change: impl FnOnce() + Send + 'static) {
            mgr.run_tick_plan(fake as &dyn LdkServerCalls, 100_000.0, TickScope::All).await;
            *fake.balances_hook.lock().unwrap() = Some(Box::new(change));
            mgr.run_books_tick(fake as &dyn LdkServerCalls).await;
        }

        /// The two ticks anchoring takes: a settled reading, then the same reading again.
        pub(crate) async fn anchor(mgr: &mut StableChannelManager, fake: &FakeLdkServer) {
            ticks(mgr, fake, 2).await;
            assert!(booked(mgr).is_some(), "anchored on the second matching reading");
        }

        fn booked(mgr: &StableChannelManager) -> Option<BookedBalance> {
            mgr.db.booked_balance(UID).unwrap()
        }

        pub(crate) fn ledger_rows(mgr: &StableChannelManager, event_type: &str) -> Vec<serde_json::Value> {
            let conn = save_test_connection(mgr);
            let mut stmt = conn.prepare("SELECT detail_json FROM ledger_events WHERE event_type = ?1 ORDER BY id").unwrap();
            let rows = stmt.query_map([event_type], |row| row.get::<_, String>(0)).unwrap();
            rows.map(|row| serde_json::from_str(&row.unwrap()).unwrap()).collect()
        }

        fn forward_out_of_the_user(outbound_msat: u64, fee_msat: u64) -> Entry {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, EventEnvelope, PaymentForwarded};
            let locator = |channel_id: &str| vec![HtlcLocator { channel_id: channel_id.to_owned(), ..Default::default() }];
            Entry::Event(EventEnvelope {
                event: Some(Event::PaymentForwarded(PaymentForwarded {
                    prev_htlcs: locator(CHANNEL_ID_HEX),
                    next_htlcs: locator(ROUTING_CHANNEL_HEX),
                    outbound_amount_forwarded_msat: outbound_msat,
                    total_fee_earned_msat: Some(fee_msat),
                    ..Default::default()
                })),
            })
        }

        #[tokio::test]
        async fn an_existing_channel_is_anchored_once_its_reading_repeats() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            ticks(&mut mgr, &fake, 1).await;
            assert!(booked(&mgr).is_none(), "one reading is not enough");
            ticks(&mut mgr, &fake, 1).await;
            let books = booked(&mgr).expect("anchored at the second tick");
            assert_eq!(books.channel_id, CHANNEL_ID_HEX);
            assert_eq!(books.booked_user_msat, 49_000_000 + RESERVE_SATS * 1000, "the user's spendable balance and the reserve LDK holds for them");
            assert_eq!(books.channel_value_sats, 100_000);
            assert_eq!(books.cursor, cursor_so_far(), "the cursor starts at LDK's totals for this channel");
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_ANCHORED").len(), 1);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            let books = booked(&mgr).unwrap();
            assert_eq!(books.check.state, CheckState::Ok);
            assert!(books.check.checked_at_ms.is_some(), "the ticks after the anchor check the books");
        }

        #[tokio::test]
        async fn the_event_loop_books_no_forward_ldk_leaves_out_of_its_totals_however_often_it_comes() {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, PaymentForwarded};
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            let db = mgr.db.clone();
            let locator = |channel_id: &str, user_channel_id: Option<&str>| HtlcLocator {
                channel_id: channel_id.into(),
                user_channel_id: user_channel_id.map(str::to_owned),
                ..Default::default()
            };
            let user = || locator(CHANNEL_ID_HEX, Some(USER_CHANNEL_ID_DECIMAL));
            let out = || vec![locator(ROUTING_CHANNEL_HEX, None)];
            // LDK's totals never move here, so a counted forward is capped by them; one LDK leaves out of them may come again with no id, so neither copy is booked.
            for (prev_htlcs, next_htlcs, fee) in [
                (vec![user()], out(), Some(1_000)),
                (vec![user(), user()], out(), Some(1_000)),
                (vec![user()], [out(), out()].concat(), Some(1_000)),
                (vec![user()], out(), None),
            ] {
                let event = Event::PaymentForwarded(PaymentForwarded {
                    prev_htlcs,
                    next_htlcs,
                    outbound_amount_forwarded_msat: 2_000_000,
                    total_fee_earned_msat: fee,
                    ..Default::default()
                });
                for _ in 0..2 {
                    std::thread::sleep(std::time::Duration::from_millis(3));
                    crate::event_loop::dispatch_event(Some(event.clone()), &mut mgr, &db, &fake, 100_000.0, None).await;
                }
            }
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
        }

        #[tokio::test]
        async fn a_forward_counted_between_the_reads_waits_for_the_next_tick_to_anchor() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats, so the forward leaves the backing whole and the existing check sends nothing.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            let fake: &'static FakeLdkServer = Box::leak(Box::new(fake));
            // LDK counts a forward out of the user after the channel read and before the totals read.
            tick_changing_between_the_books_reads(&mut mgr, fake, move || {
                *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
                user_holds(fake, 50_000_000 - 10_500);
            })
            .await;
            assert!(booked(&mgr).is_none(), "the channel read missed what the totals hold");
            ticks(&mut mgr, fake, 1).await;
            assert!(booked(&mgr).is_none(), "the unsettled reading is not one of the two");
            ticks(&mut mgr, fake, 1).await;
            let books = booked(&mgr).expect("anchored once the reading repeats");
            assert_eq!((books.booked_user_msat, books.cursor), (50_000_000 - 10_500, ForwardCursor { spent_msat: 7_360_500, spent_count: 4, ..cursor_so_far() }));
        }

        #[tokio::test]
        async fn an_anchor_waits_for_a_second_matching_reading() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats, so the drop leaves the backing whole and the existing check sends nothing.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            ticks(&mut mgr, &fake, 1).await;
            // The balance moves before the second reading, with no forward counted.
            user_holds(&fake, 49_000_000);
            ticks(&mut mgr, &fake, 1).await;
            assert!(booked(&mgr).is_none(), "two different readings");
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(booked(&mgr).expect("anchored on the second matching reading").booked_user_msat, 49_000_000);
        }

        #[tokio::test]
        async fn a_forward_counted_after_the_first_reading_restarts_the_anchor_wait() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats, so the forward leaves the backing whole and the existing check sends nothing.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            // The forward has left the balance but LDK has not counted it yet.
            user_holds(&fake, 50_000_000 - 10_500);
            ticks(&mut mgr, &fake, 1).await;
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            ticks(&mut mgr, &fake, 1).await;
            assert!(booked(&mgr).is_none(), "the totals moved since the first reading");
            ticks(&mut mgr, &fake, 1).await;
            let books = booked(&mgr).expect("anchored once the reading repeats");
            assert_eq!(books.booked_user_msat, 50_000_000 - 10_500);
            assert_eq!(books.cursor, ForwardCursor { spent_msat: 7_360_500, spent_count: 4, ..cursor_so_far() });
            ticks(&mut mgr, &fake, 2).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty(), "the anchor and its cursor both hold the forward, so it is not booked again");
        }

        #[tokio::test]
        async fn a_pending_stability_settlement_holds_the_anchor() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            // A pay-back registered but not yet applied: its sats have left the balance and a retry books it.
            let (settlement_id, payment_id) = ("5e".repeat(32), "9c".repeat(32));
            mgr.db.register_inbound_stability_settlement(&settlement_id, &payment_id, &CHANNEL_ID_HEX.to_uppercase(), 1_250_000, "user_to_lsp", "{}").unwrap();
            ticks(&mut mgr, &fake, 3).await;
            assert!(booked(&mgr).is_none());

            save_test_connection(&mgr).execute("UPDATE inbound_stability_settlements SET state = 'applied'", []).unwrap();
            anchor(&mut mgr, &fake).await;
        }

        #[tokio::test]
        async fn a_catch_up_that_cannot_be_saved_is_not_read_as_a_gap() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // Book changes cannot be written while the forward has already left the balance.
            save_test_connection(&mgr)
                .execute_batch("CREATE TRIGGER refuse_book_changes BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'BOOKED_BALANCE_CHANGED' BEGIN SELECT RAISE(ABORT, 'refused'); END;")
                .unwrap();
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            user_holds(&fake, 50_000_000 - 10_500);
            ticks(&mut mgr, &fake, 3).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.checked_at_ms), (50_000_000, None), "not checked against books it could not bring up to date");

            save_test_connection(&mgr).execute_batch("DROP TRIGGER refuse_book_changes;").unwrap();
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1);
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (50_000_000 - 10_500, CheckState::Ok));
        }

        #[tokio::test]
        async fn a_channel_below_the_reserve_waits_to_be_anchored() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            // The user holds less than the reserve, so LDK lists no spendable balance to read the books from.
            user_holds(&fake, 600_000);
            stable_channels::audit::enable_test_capture();
            ticks(&mut mgr, &fake, 3).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert!(booked(&mgr).is_none());
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 0);

            user_holds(&fake, 20_000_000 + RESERVE_SATS * 1000);
            // The existing check published the drop with a SYNC, which the wallet takes.
            syncs_delivered(&mut mgr, &fake).await;
            ticks(&mut mgr, &fake, 2).await;
            let books = booked(&mgr).expect("anchored once the balance can be read");
            assert_eq!(books.booked_user_msat, 20_000_000 + RESERVE_SATS * 1000);
        }

        #[tokio::test]
        async fn a_channel_with_a_top_up_on_the_way_is_not_anchored() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = make_manager();
            let ldk = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true)])
                .with_forwarding_stats(totals_so_far());
            mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(50.0), None, &ldk as &dyn LdkServerCalls, 100_000.0).await;
            let push = test_push(&mgr);
            // A 12,500-sat top-up a release before the books sent at $80k, which the peer has not claimed yet.
            assert!(mgr.db.record_stability_top_up_in_flight("fake-payment-id", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 12_500, 50.0, 50_000, 0, 12_500_000, "lsp_to_user", COUNTERPARTY_HEX).unwrap());
            mgr.attach_event_inbox(std::sync::Arc::new(Inbox::in_memory()));
            // The node still lists the top-up as pending, so its claim is not in the balance yet.
            node_reports(&ldk, "fake-payment-id", PaymentStatus::Pending);
            tick_past_cooldown(&mut mgr, &ldk, &push, 3).await;
            assert!(booked(&mgr).is_none());

            set_receiver_sats(&ldk, 62_500);
            node_reports(&ldk, "fake-payment-id", PaymentStatus::Succeeded);
            tick_past_cooldown(&mut mgr, &ldk, &push, 2).await;
            let books = booked(&mgr).expect("anchored once the top-up is claimed");
            assert_eq!(books.booked_user_msat, 62_500_000);
        }

        #[tokio::test]
        async fn stats_unavailable_skips_the_books_pass_quietly() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            stable_channels::audit::set_audit_ledger((*mgr.db).clone());
            fake.stats_fail.store(true, Ordering::SeqCst);
            ticks(&mut mgr, &fake, 3).await;
            assert!(booked(&mgr).is_none(), "nothing is anchored without LDK's totals");

            // Once anchored, a gap seen while the totals cannot be read is not checked.
            fake.stats_fail.store(false, Ordering::SeqCst);
            anchor(&mut mgr, &fake).await;
            fake.stats_fail.store(true, Ordering::SeqCst);
            user_holds(&fake, 30_000_000);
            ticks(&mut mgr, &fake, 3).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.check.state, books.check.checked_at_ms), (CheckState::Ok, None));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());

            let failed: Vec<_> = ledger_rows(&mgr, "LDK_CALL_FAILED").into_iter().filter(|row| row["context"] == "books").collect();
            assert_eq!(failed.len(), 1, "one record a day, not one a tick");
            assert_eq!(failed[0]["op"], "list_channel_forwarding_stats");
            let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
            assert_eq!(failed[0]["dedup_key"], format!("lsp:books-stats:{day}"));
        }

        #[tokio::test]
        async fn a_forward_whose_totals_cannot_be_read_is_recorded_once_a_day_per_channel() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            stable_channels::audit::set_audit_ledger((*mgr.db).clone());
            anchor(&mut mgr, &fake).await;
            // Two forwards out of the user are handled while LDK's totals for the channel cannot be read.
            fake.stats_fail.store(true, Ordering::SeqCst);
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, None, ROUTING_CHANNEL_HEX, 10_000, 100).await;
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, None, ROUTING_CHANNEL_HEX, 7_250, 90).await;
            let failed: Vec<_> = ledger_rows(&mgr, "LDK_CALL_FAILED").into_iter().filter(|row| row["context"] == "book_forward").collect();
            assert_eq!(failed.len(), 1, "one record a day for the channel, not one per forward");
            let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
            assert_eq!(failed[0]["dedup_key"], format!("lsp:books-forward-read:{UID}:{day}"));
        }

        #[tokio::test]
        async fn a_channel_the_balance_report_leaves_out_is_not_checked() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // A 1,500-sat payment from the user is in flight, in neither side's balance, and the node's balance report leaves the channel out.
            user_holds(&fake, 48_500_000);
            fake.channels.lock().unwrap()[0].outbound_capacity_msat -= 1_500_000;
            fake.lightning_balances.lock().unwrap().clear();
            fake.balances_incomplete.store(true, Ordering::SeqCst);
            ticks(&mut mgr, &fake, 3).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state, books.check.direction), (50_000_000, CheckState::Ok, None), "a payment that can still come back is no gap");
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            assert_eq!(money(&mgr), ((50.0, 50_000, 0), (50.0, 50_000, 0)));

            // Once the report lists the channel and its payment, the books and the balance agree.
            fake.balances_incomplete.store(false, Ordering::SeqCst);
            *fake.lightning_balances.lock().unwrap() = monitor_balances(CHANNEL_ID_HEX, 50_000, &[1_500_000], &[]);
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        #[allow(clippy::too_many_arguments)]
        async fn forwarded(mgr: &mut StableChannelManager, fake: &FakeLdkServer, prev_ucid: &str, prev_chan: &str, next_ucid: Option<&str>, next_chan: &str, outbound_msat: u64, fee_msat: u64) {
            mgr.handle_payment_forwarded(
                prev_ucid.to_string(), next_ucid.map(str::to_string), prev_chan.to_string(), next_chan.to_string(),
                "02aa".to_string(), "02bb".to_string(), outbound_msat, Some(fee_msat), None, true, fake as &dyn LdkServerCalls, 100_000.0,
            ).await;
        }

        #[tokio::test]
        async fn a_forward_out_of_a_user_is_booked_from_its_own_amounts() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, Some(OTHER_USER_CHANNEL_ID_DECIMAL), ROUTING_CHANNEL_HEX, 10_000, 100).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0]["reason"], "forward_out");
            assert_eq!(changes[0]["delta_msat"], -10_100);
            assert_eq!(changes[0]["evidence"], "4:2:7360100:4125500");
            let books = booked(&mgr).unwrap();
            assert_eq!(books.booked_user_msat, 50_000_000 - 10_100);
            assert_eq!(books.cursor, ForwardCursor { spent_msat: 7_360_100, spent_count: 4, ..cursor_so_far() });
        }

        #[tokio::test]
        async fn a_forward_into_a_user_is_booked() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            *fake.forwarding_stats.lock().unwrap() =
                vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 4_132_500, 3), totals(ROUTING_CHANNEL_HEX, 4_134_000, 3, 7_342_650, 3)];
            forwarded(&mut mgr, &fake, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_CHANNEL_HEX, Some(USER_CHANNEL_ID_DECIMAL), CHANNEL_ID_HEX, 7_000, 0).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0]["reason"], "forward_in");
            assert_eq!(changes[0]["delta_msat"], 7_000);
            let books = booked(&mgr).unwrap();
            assert_eq!(books.booked_user_msat, 50_000_000 + 7_000);
            assert_eq!(books.cursor, ForwardCursor { received_msat: 4_132_500, received_count: 3, ..cursor_so_far() });
        }

        #[tokio::test]
        async fn a_forward_into_the_user_with_an_unknown_fee_is_left_to_the_books_check() {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, PaymentForwarded};
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // 15,000 sats reach the user from a channel that closed on chain, so LDK reports no fee, counts nothing and may report the forward again.
            user_holds(&fake, 65_000_000);
            let locator = |channel_id: &str, user_channel_id: &str| vec![HtlcLocator { channel_id: channel_id.to_owned(), user_channel_id: Some(user_channel_id.to_owned()), ..Default::default() }];
            let event = Event::PaymentForwarded(PaymentForwarded {
                prev_htlcs: locator(ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL),
                next_htlcs: locator(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL),
                outbound_amount_forwarded_msat: 15_000_000,
                total_fee_earned_msat: None,
                ..Default::default()
            });
            let db = mgr.db.clone();
            for _ in 0..2 {
                std::thread::sleep(std::time::Duration::from_millis(3));
                assert_eq!(crate::event_loop::dispatch_event(Some(event.clone()), &mut mgr, &db, &fake, 100_000.0, None).await, crate::event_loop::DispatchOutcome::Continue);
            }
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000, "neither copy is booked");
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());

            // The surplus lasts two checks and is logged once, never booked: nothing proves what it is.
            ticks(&mut mgr, &fake, 4).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state, books.check.gap_msat), (50_000_000, CheckState::Paused, 15_000_000));
            let mismatches: Vec<_> = ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").iter().map(|row| (row["direction"].clone(), row["gap_kind"].clone(), row["effect"].clone())).collect();
            assert_eq!(mismatches, [(serde_json::json!("above"), serde_json::json!("surplus"), serde_json::json!("log_only"))]);
        }

        #[tokio::test]
        async fn a_forward_out_of_the_user_with_an_unknown_fee_is_left_to_the_books_check() {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, PaymentForwarded};
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // The user spends 15,000 sats over a channel that closed on chain, so LDK reports no fee, counts nothing and may report the forward again.
            user_holds(&fake, 35_000_000);
            let locator = |channel_id: &str, user_channel_id: &str| vec![HtlcLocator { channel_id: channel_id.to_owned(), user_channel_id: Some(user_channel_id.to_owned()), ..Default::default() }];
            let event = Event::PaymentForwarded(PaymentForwarded {
                prev_htlcs: locator(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL),
                next_htlcs: locator(ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL),
                outbound_amount_forwarded_msat: 15_000_000,
                total_fee_earned_msat: None,
                ..Default::default()
            });
            let db = mgr.db.clone();
            for _ in 0..2 {
                std::thread::sleep(std::time::Duration::from_millis(3));
                assert_eq!(crate::event_loop::dispatch_event(Some(event.clone()), &mut mgr, &db, &fake, 100_000.0, None).await, crate::event_loop::DispatchOutcome::Continue);
            }
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000, "neither copy is booked");
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());

            // Nothing books the spend later, so the check logs the gap it leaves and moves nothing.
            ticks(&mut mgr, &fake, 3).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (50_000_000, CheckState::Paused));
            let mismatches: Vec<_> = ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").iter().map(|row| (row["direction"].clone(), row["effect"].clone())).collect();
            assert_eq!(mismatches, [(serde_json::json!("below"), serde_json::json!("log_only"))]);
        }

        #[tokio::test]
        async fn a_forward_event_handled_twice_is_booked_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            for _ in 0..2 {
                forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, Some(OTHER_USER_CHANNEL_ID_DECIMAL), ROUTING_CHANNEL_HEX, 10_000, 500).await;
            }
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1);
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500);
        }


        #[tokio::test]
        async fn a_missed_forward_is_caught_up_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats of backing, so the backing is below the balance the forward leaves.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // The forward's event never reached the daemon.
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            user_holds(&fake, 50_000_000 - 10_500);
            ticks(&mut mgr, &fake, 1).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0]["reason"], "forward_catch_up");
            assert_eq!(changes[0]["delta_msat"], -10_500);
            assert_eq!(changes[0]["evidence"], "4:2:7360500:4125500");
            assert_eq!((changes[0]["spent_msat"].as_u64(), changes[0]["received_msat"].as_u64()), (Some(10_500), Some(0)));
            let books = booked(&mgr).unwrap();
            assert_eq!(books.booked_user_msat, 50_000_000 - 10_500);
            assert_eq!(books.cursor, ForwardCursor { spent_msat: 7_360_500, spent_count: 4, ..cursor_so_far() });
            assert_eq!(books.check.state, CheckState::Ok);

            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1, "the cursor already covers it");
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500);
        }

        #[tokio::test]
        async fn catch_up_leaves_forwards_still_in_the_inbox_to_their_events() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // LDK counts a forward before it emits the event, which is saved but not handled yet.
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            user_holds(&fake, 50_000_000 - 10_500);
            inbox.save(&[(forward_out_of_the_user(10_000, 500), 0)]).unwrap();
            ticks(&mut mgr, &fake, 1).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty(), "its own event books it");
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.cursor), (50_000_000, cursor_so_far()));

            // An event deleted unhandled, as an interrupted one is, leaves its forward to the catch-up.
            let id = inbox.oldest().unwrap().unwrap().id;
            inbox.finish(id).unwrap();
            ticks(&mut mgr, &fake, 1).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!(changes[0]["delta_msat"], -10_500);
        }

        #[tokio::test]
        async fn a_catch_up_that_moves_only_amounts_is_booked_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            user_holds(&fake, 50_000_000 - 10_500);
            ticks(&mut mgr, &fake, 1).await;
            // LDK's totals move by 6,000 msat with the counts unchanged.
            *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_366_500, 4, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_358_650, 4)];
            user_holds(&fake, 50_000_000 - 16_500);
            ticks(&mut mgr, &fake, 1).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 2, "same counts, new amounts: a new catch-up");
            assert_eq!((&changes[1]["delta_msat"], &changes[1]["evidence"]), (&serde_json::json!(-6_000), &serde_json::json!("4:2:7366500:4125500")));
            let books = booked(&mgr).unwrap();
            assert_eq!(books.booked_user_msat, 50_000_000 - 16_500);
            assert_eq!(books.cursor, ForwardCursor { spent_msat: 7_366_500, spent_count: 4, ..cursor_so_far() });

            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 2);
        }

        #[tokio::test]
        async fn a_forward_waiting_in_the_inbox_is_counted_in_the_check() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats of backing, so the drop leaves the user above backing.
            let (mut mgr, fake, inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // A forward out of the user whose event is saved but not handled, already gone from the live balance; LDK's totals here do not hold it, so nothing else books it.
            inbox.save(&[(forward_out_of_the_user(2_000_000, 500), 0)]).unwrap();
            user_holds(&fake, 50_000_000 - 2_000_500);
            stable_channels::audit::enable_test_capture();
            ticks(&mut mgr, &fake, 3).await;
            let events = stable_channels::audit::drain_test_capture();
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty(), "the waiting event explains the drop");
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 0);
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);

            // The event is gone without being booked: the drop is now a gap.
            let id = inbox.oldest().unwrap().unwrap().id;
            inbox.finish(id).unwrap();
            ticks(&mut mgr, &fake, 2).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            let mismatches = ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH");
            assert_eq!(mismatches.len(), 1);
            assert_eq!((&mismatches[0]["direction"], &mismatches[0]["gap_msat"]), (&serde_json::json!("below"), &serde_json::json!(2_000_500)));
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 1);
        }

        type MoneyFigures = ((f64, u64, u64), (f64, u64, u64), usize);

        /// The two anchor ticks, then two ticks with 20,000 sats gone from the user's side and nothing to explain it.
        async fn lasting_gap(stats_fail: bool) -> (StableChannelManager, MoneyFigures) {
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            fake.stats_fail.store(stats_fail, Ordering::SeqCst);
            ticks(&mut mgr, &fake, 2).await;
            user_holds(&fake, 30_000_000);
            ticks(&mut mgr, &fake, 2).await;
            let sc = &mgr.stable_channels[0];
            let in_memory = (sc.expected_usd.0, sc.backing_sats, sc.native_sats);
            let saved = mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
            let saved = (saved.expected_usd, saved.backing_sats, saved.native_sats);
            let sends = fake.sends.lock().unwrap().len();
            (mgr, (in_memory, saved, sends))
        }

        #[tokio::test]
        async fn a_disagreement_is_logged_once_until_it_changes() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats of backing, so a 20,000-sat gap leaves the user above backing.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            assert_eq!((mgr.stable_channels[0].backing_sats, mgr.stable_channels[0].native_sats), (10_000, 40_000));
            anchor(&mut mgr, &fake).await;
            stable_channels::audit::enable_test_capture();
            user_holds(&fake, 30_000_000);
            ticks(&mut mgr, &fake, 3).await;
            let events = stable_channels::audit::drain_test_capture();
            let logged: Vec<_> = events.iter().filter(|(name, _)| name == "BOOKED_BALANCE_DISAGREES").map(|(_, data)| data.clone()).collect();
            assert_eq!(logged.len(), 1, "the same disagreement is logged once");
            let line = &logged[0];
            assert_eq!(line["categories"], serde_json::json!(["books_above_live"]));
            assert_eq!(line["user_channel_id"], USER_CHANNEL_ID_DECIMAL);
            assert_eq!(line["channel_id"], CHANNEL_ID_HEX);
            let figures = ["booked_msat", "live_low_msat", "live_high_msat", "held_msat", "backing_sats", "native_sats"].map(|name| line[name].as_u64());
            assert_eq!(figures, [Some(50_000_000), Some(30_000_000), Some(30_000_000), Some(0), Some(10_000), Some(40_000)]);

            // The gap closes, then opens again: that is a new disagreement.
            user_holds(&fake, 50_000_000);
            ticks(&mut mgr, &fake, 1).await;
            user_holds(&fake, 30_000_000);
            ticks(&mut mgr, &fake, 1).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 1);
            assert_eq!((mgr.stable_channels[0].backing_sats, mgr.stable_channels[0].native_sats), (10_000, 40_000));
        }

        /// The id the fake gave its latest send.
        fn latest_send_id(fake: &FakeLdkServer) -> String {
            match fake.sends.lock().unwrap().len() {
                1 => "fake-payment-id".to_owned(),
                sent => format!("fake-payment-id-{sent}"),
            }
        }

        /// The outcome LDK Server reports for a payment the LSP sent, handled as the event loop does.
        async fn outcome(mgr: &mut StableChannelManager, fake: &FakeLdkServer, payment_id: &str, amount_msat: Option<u64>, succeeded: bool) {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, PaymentFailed, PaymentSuccessful};
            let status = if succeeded { PaymentStatus::Succeeded } else { PaymentStatus::Failed };
            let payment = Some(GrpcPayment { payment_id: payment_id.into(), amount_msat, direction: 1, status: status as i32, ..Default::default() });
            let event = if succeeded {
                Event::PaymentSuccessful(PaymentSuccessful { payment_id: payment_id.into(), payment, ..Default::default() })
            } else {
                Event::PaymentFailed(PaymentFailed { payment_id: payment_id.into(), payment, reason: None })
            };
            let db = mgr.db.clone();
            assert_eq!(crate::event_loop::dispatch_event(Some(event), mgr, &db, fake, 100_000.0, None).await, crate::event_loop::DispatchOutcome::Continue);
        }

        /// A rejected trade whose fee the operator refunds; returns the refund's payment id.
        async fn refund_a_rejected_trade_fee(mgr: &StableChannelManager, fake: &FakeLdkServer, fee_msat: u64) -> String {
            let trade_payment_id = "3f9a6c1e8b2d7f4a0c5e9b3d1f6a8c2e4b7d0f9a3c6e1b8d5f2a7c4e0b9d6f13";
            mgr.db.record_settlement(trade_payment_id, "trade").unwrap();
            assert!(mgr.db.persist_trade_rejection(trade_payment_id, "trade-1", "hash", CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, "quote_expired", 100, "{}").unwrap());
            fake.payments.lock().unwrap().push(GrpcPayment {
                payment_id: trade_payment_id.into(),
                amount_msat: Some(fee_msat),
                direction: ldk_server_client::ldk_server_grpc::types::PaymentDirection::Inbound as i32,
                status: PaymentStatus::Succeeded as i32,
                ..Default::default()
            });
            let (refund_payment_id, amount_msat) = crate::revenue::refund_trade_fee(&mgr.db, fake, trade_payment_id, 200).await.unwrap();
            assert_eq!(amount_msat, fee_msat);
            refund_payment_id
        }

        #[tokio::test]
        async fn a_sync_and_a_fee_refund_that_arrive_are_booked() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            assert!(mgr.send_sync_message(&fake, UID, CHANNEL_ID_HEX, 50.0, 50_000, COUNTERPARTY_HEX).await);
            let sync_id = latest_send_id(&fake);
            let refund_id = refund_a_rejected_trade_fee(&mgr, &fake, 2_150_000).await;
            assert_ne!(sync_id, refund_id);
            // The second round is the same events replayed.
            for _ in 0..2 {
                outcome(&mut mgr, &fake, &sync_id, Some(1), true).await;
                outcome(&mut mgr, &fake, &refund_id, Some(2_150_000), true).await;
            }
            let booked_as: Vec<_> = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED")
                .into_iter()
                .map(|change| (change["reason"].clone(), change["evidence"].clone(), change["delta_msat"].clone()))
                .collect();
            assert_eq!(booked_as, vec![
                (serde_json::json!("lsp_payment"), serde_json::json!(sync_id), serde_json::json!(1)),
                (serde_json::json!("lsp_payment"), serde_json::json!(refund_id), serde_json::json!(2_150_000)),
            ]);
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 + 1 + 2_150_000);
        }

        #[tokio::test]
        async fn a_refund_whose_outcome_arrives_before_it_is_recorded_is_booked_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            let trade_payment_id = "3f9a6c1e8b2d7f4a0c5e9b3d1f6a8c2e4b7d0f9a3c6e1b8d5f2a7c4e0b9d6f13";
            assert!(mgr.db.persist_trade_rejection(trade_payment_id, "trade-1", "hash", CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, "quote_expired", 100, "{}").unwrap());
            // As the refund does: the claim with its payment id is saved before anything is sent.
            let (_, refund_id) = stable_channels::trade::trade_fee_refund_preimage(trade_payment_id);
            assert!(mgr.db.claim_trade_fee_refund(trade_payment_id, 2_150_000, COUNTERPARTY_HEX, 200, Some(&refund_id)).unwrap().is_none());
            outcome(&mut mgr, &fake, &refund_id, Some(2_150_000), true).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["reason"], &changes[0]["evidence"], &changes[0]["delta_msat"]), (&serde_json::json!("lsp_payment"), &serde_json::json!(refund_id), &serde_json::json!(2_150_000)));

            mgr.db.record_trade_fee_refund_payment(trade_payment_id, &refund_id).unwrap();
            outcome(&mut mgr, &fake, &refund_id, Some(2_150_000), true).await;
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1, "recording it afterwards books nothing more");
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 + 2_150_000);
        }

        #[tokio::test]
        async fn a_refund_whose_event_was_missed_is_logged_until_its_event_books_it_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // A refund claimed more than an hour ago, so the books no longer wait on it; its success event was missed.
            let trade_payment_id = "3f9a6c1e8b2d7f4a0c5e9b3d1f6a8c2e4b7d0f9a3c6e1b8d5f2a7c4e0b9d6f13";
            assert!(mgr.db.persist_trade_rejection(trade_payment_id, "trade-1", "hash", CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, "quote_expired", 100, "{}").unwrap());
            let (_, refund_id) = stable_channels::trade::trade_fee_refund_preimage(trade_payment_id);
            let claimed_at = StableChannelManager::unix_time_secs() - SYNC_PENDING_TIMEOUT_SECS as i64 - 60;
            assert!(mgr.db.claim_trade_fee_refund(trade_payment_id, 2_150_000, COUNTERPARTY_HEX, claimed_at, Some(&refund_id)).unwrap().is_none());
            mgr.db.record_trade_fee_refund_payment(trade_payment_id, &refund_id).unwrap();
            user_holds(&fake, 50_000_000 + 2_150_000);
            // The surplus is seen on every tick: logged once, never booked.
            ticks(&mut mgr, &fake, 4).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            let mismatches = ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH");
            assert_eq!(mismatches.len(), 1);
            assert_eq!((&mismatches[0]["direction"], &mismatches[0]["gap_msat"], &mismatches[0]["effect"]), (&serde_json::json!("above"), &serde_json::json!(2_150_000), &serde_json::json!("log_only")));
            assert_eq!((booked(&mgr).unwrap().booked_user_msat, booked(&mgr).unwrap().check.state), (50_000_000, CheckState::Paused));
            // The event arrives, then the backfill finds the same payment: it is booked once and the books equal the channel.
            outcome(&mut mgr, &fake, &refund_id, Some(2_150_000), true).await;
            StableChannelManager::book_lsp_payment(&mgr.db, &refund_id, Some(2_150_000));
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["reason"], &changes[0]["evidence"], &changes[0]["delta_msat"]), (&serde_json::json!("lsp_payment"), &serde_json::json!(refund_id), &serde_json::json!(2_150_000)));
            ticks(&mut mgr, &fake, 1).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state, books.check.direction), (50_000_000 + 2_150_000, CheckState::Ok, None));
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH_CLEARED").len(), 1);
        }

        #[tokio::test]
        async fn a_payment_the_lsp_did_not_send_to_a_user_books_nothing() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // The operator's own payment, and a pay-back the user sent, recorded with the user's channel.
            mgr.db.record_settlement_with_channel("pay-back", "stability", USER_CHANNEL_ID_DECIMAL).unwrap();
            outcome(&mut mgr, &fake, "operator-invoice-payment", Some(7_000_000), true).await;
            outcome(&mut mgr, &fake, "pay-back", Some(3_000_000), true).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
        }

        #[tokio::test]
        async fn a_claimed_top_up_is_booked_by_its_claim_alone() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            let (expected_usd, backing_sats, native_sats) = (mgr.stable_channels[0].expected_usd.0, mgr.stable_channels[0].backing_sats, mgr.stable_channels[0].native_sats);
            assert!(mgr.db.record_stability_top_up_in_flight("top-up-to-the-user", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 2_500, expected_usd, backing_sats, native_sats, 2_500_000, "lsp_to_user", COUNTERPARTY_HEX).unwrap());
            outcome(&mut mgr, &fake, "top-up-to-the-user", Some(2_500_000), true).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["reason"], &changes[0]["delta_msat"]), (&serde_json::json!("top_up_claimed"), &serde_json::json!(2_500_000)));
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 + 2_500_000);
        }

        #[tokio::test]
        async fn a_payment_of_unknown_amount_is_recorded_as_skipped_and_not_booked() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            assert!(mgr.send_sync_message(&fake, UID, CHANNEL_ID_HEX, 50.0, 50_000, COUNTERPARTY_HEX).await);
            let sync_id = latest_send_id(&fake);
            stable_channels::audit::enable_test_capture();
            outcome(&mut mgr, &fake, &sync_id, None, true).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(skipped(&events), [(serde_json::json!("lsp_payment"), serde_json::json!("amount_unknown"))]);
            let logged: Vec<_> = events.iter().filter(|(name, _)| name == "BOOKED_BALANCE_SKIPPED").map(|(_, data)| data.clone()).collect();
            assert_eq!((&logged[0]["payment_id"], &logged[0]["user_channel_id"]), (&serde_json::json!(sync_id), &serde_json::json!(USER_CHANNEL_ID_DECIMAL)));
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 0);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
        }

        #[tokio::test]
        async fn a_failed_refund_is_still_logged_without_a_channel() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            let refund_id = refund_a_rejected_trade_fee(&mgr, &fake, 2_150_000).await;
            stable_channels::audit::enable_test_capture();
            outcome(&mut mgr, &fake, &refund_id, Some(2_150_000), false).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            let logged: Vec<_> = events.iter().filter(|(name, _)| name == "PAYMENT_FAILED").map(|(_, data)| data.clone()).collect();
            assert_eq!(logged.len(), 1);
            assert_eq!(logged[0]["user_channel_id"], serde_json::Value::Null);
            assert_eq!(logged[0]["stability_rollback_applied"], serde_json::Value::Null);
            assert!(mgr.db.list_failed_sync_channels().unwrap().is_empty(), "a refund is no SYNC to retry");
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
        }

        /// The $10 channel at par on the user's 50,000 sats, its books anchored there.
        async fn anchored_at_par() -> StableChannelManager {
            let mgr = manager_at_par_for_signed_stability().await;
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 50_000_000, 100_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap());
            mgr
        }

        /// The node once the user has paid the LSP `paid_sats` of their 50,000.
        fn user_paid_lsp(paid_sats: u64) -> FakeLdkServer {
            FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, (50_000 + paid_sats) * 1000, true)])
        }

        fn signed_pay_back(settlement_id: &str, channel_id: &str, amount_msat: u64) -> CustomTlvRecord {
            signed_stability_record(settlement_id, channel_id, amount_msat, stable_channels::stable::StabilityPaymentDirection::UserToLsp, 10.0)
        }

        /// A signed pay-back whose authorisation ran out before it arrived.
        fn expired_signed_pay_back(settlement_id: &str, amount_msat: u64) -> CustomTlvRecord {
            let now = test_unix_now();
            let payload = stable_channels::stable::build_stability_payment_payload(
                settlement_id, CHANNEL_ID_HEX, amount_msat, stable_channels::stable::StabilityPaymentDirection::UserToLsp, 10.0,
                now - 2 * STABILITY_PAYMENT_AUTH_TTL_SECS, now - STABILITY_PAYMENT_AUTH_TTL_SECS,
            ).unwrap();
            let envelope = stable_channels::stable::build_stability_signed_envelope(payload, "signed-by-test-peer".to_owned()).unwrap();
            CustomTlvRecord { type_num: stable_channels::constants::SIGNED_STABILITY_TLV_TYPE, value: envelope.into_bytes().into() }
        }

        fn settlement_state(mgr: &StableChannelManager, settlement_id: &str) -> Option<String> {
            mgr.db.inbound_stability_settlement_state(settlement_id).unwrap()
        }

        fn booked_as(mgr: &StableChannelManager) -> Vec<(serde_json::Value, serde_json::Value, serde_json::Value)> {
            ledger_rows(mgr, "BOOKED_BALANCE_CHANGED")
                .into_iter()
                .map(|change| (change["reason"].clone(), change["evidence"].clone(), change["delta_msat"].clone()))
                .collect()
        }

        #[tokio::test]
        async fn a_signed_pay_back_is_booked_once_even_when_retried() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = anchored_at_par().await;
            let settlement_id = "584dc56477948146729de26d87873b5376c2056c8a63d6a5fa728be9c5ae65cc";
            let payment_id = "3b297c98f39d8d2d0b3821368e469bdcdf89278612fdbbeeec6de31d5babd64b";
            let record = signed_pay_back(settlement_id, CHANNEL_ID_HEX, 909_000);
            let fake = user_paid_lsp(909);
            // Without a price the payment is registered and left for the tick to finish.
            mgr.handle_payment_received(vec![record.clone()], Some(payment_id.to_owned()), Some(909_000), &fake, 0.0).await;
            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("pending"));
            mgr.retry_pending_signed_stability(&fake, 110_000.0).await;
            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("applied"));
            assert_eq!(mgr.stable_channels[0].backing_sats, 9_091);
            // The same event handled again.
            mgr.handle_payment_received(vec![record], Some(payment_id.to_owned()), Some(909_000), &fake, 110_000.0).await;

            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("signed_pay_back"), serde_json::json!(payment_id), serde_json::json!(-909_000))]);
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED")[0]["settlement_id"], settlement_id);
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 909_000);
        }

        #[tokio::test]
        async fn an_expired_signed_pay_back_is_still_booked() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = anchored_at_par().await;
            let settlement_id = "ccd5fc9f009a4d4ab5b7efa845f3b9d905677be3b61a902160b513fadb6bb494";
            let payment_id = "62458b6e1d526aaab2e1a664be7847b8d7da3fe6283ae526a877bdd2ee7f4c57";
            let record = expired_signed_pay_back(settlement_id, 909_000);
            let fake = user_paid_lsp(909);
            for _ in 0..2 {
                mgr.handle_payment_received(vec![record.clone()], Some(payment_id.to_owned()), Some(909_000), &fake, 110_000.0).await;
            }
            // Refused as before, with the allocation untouched.
            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("invalid"));
            let reason: Option<String> = save_test_connection(&mgr)
                .query_row("SELECT reason FROM inbound_stability_settlements WHERE settlement_id = ?1", [settlement_id], |row| row.get(0))
                .unwrap();
            assert_eq!(reason.as_deref(), Some("expired"));
            assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);

            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("signed_pay_back"), serde_json::json!(payment_id), serde_json::json!(-909_000))]);
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 909_000);
            assert_eq!(fake.verify_calls.lock().unwrap().len(), 1, "the replay is refused before its signature is checked again");
        }

        #[tokio::test]
        async fn an_old_unsigned_pay_back_is_booked_as_inferred() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = anchored_at_par().await;
            let payment_id = "86689912fa7fc7d1e7dff0700f4ae521c1938254f3037ff4b472813588008791";
            mgr.handle_payment_received(vec![stability_marker()], Some(payment_id.to_owned()), Some(909_000), &user_paid_lsp(909), 110_000.0).await;
            assert_eq!(mgr.stable_channels[0].backing_sats, 9_091, "settled as before");
            // A second one whose event carries no payment id is settled as before, and left off the books with a record.
            stable_channels::audit::enable_test_capture();
            mgr.handle_payment_received(vec![stability_marker()], None, Some(1_000_000), &user_paid_lsp(1_909), 110_000.0).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(count_events(&events, "STABILITY_RECEIVED_RECONCILED"), 1);
            assert_eq!(skipped(&events), [(serde_json::json!("inferred_pay_back"), serde_json::json!("payment_id_missing"))]);

            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["reason"], &changes[0]["evidence"], &changes[0]["delta_msat"]), (&serde_json::json!("inferred_pay_back"), &serde_json::json!(payment_id), &serde_json::json!(-909_000)));
            assert_eq!(changes[0]["inferred"], true);
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 909_000);
        }

        #[tokio::test]
        async fn an_unproven_pay_back_books_nothing() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = anchored_at_par().await;
            let fake = user_paid_lsp(909);
            let forged = user_paid_lsp(909).with_verify_failure();
            // A signature the user's node did not make, fresh or expired, and a payload naming a channel the LSP does not have.
            mgr.handle_payment_received(
                vec![signed_pay_back("7999bf55292241781288b416745a41f08379823a381b9b8fc58660d41e04f0b1", CHANNEL_ID_HEX, 909_000)],
                Some("03819affffec9e820fa8801651f87857f05efd7aeaebcfe1c8957b3335cd10b4".to_owned()), Some(909_000), &forged, 110_000.0,
            ).await;
            mgr.handle_payment_received(
                vec![expired_signed_pay_back("f83a783279acb43266dda68b20954800ec1e663c878f33aedc4532807753eedc", 909_000)],
                Some("32da3cbf0f80132cdfa3d04e003bce2dcc84f1212aec6ee4e8452a783034df1c".to_owned()), Some(909_000), &forged, 110_000.0,
            ).await;
            mgr.handle_payment_received(
                vec![signed_pay_back("167b0380f57964485923bd9f795e9dcdb8cc3818f676cab8654d6f50a6155494", "3754781c4f9d3e917a1beec883577e60f2151b9052b9ebef4a50b7961ec53239", 909_000)],
                Some("ee3ce3a2db0511dcc1bdc6b141b82c8aba050d77258d3d69636b7a1ee29369a9".to_owned()), Some(909_000), &fake, 110_000.0,
            ).await;
            // An unsigned one that no channel's drop matches, and a payment with no stable record.
            mgr.handle_payment_received(
                vec![stability_marker()], Some("31927d8c51f9610a5d0508a15a7303e47fbec0af56cfe8fd91858ac5d3ec0602".to_owned()), Some(909_000), &user_paid_lsp(0), 110_000.0,
            ).await;
            mgr.handle_payment_received(Vec::new(), Some("2e4e77ff85be8b6ac397cfec9782010063daa7c40307dc1ce26ea7d9c702dd50".to_owned()), Some(909_000), &fake, 110_000.0).await;

            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
            assert_eq!(mgr.stable_channels[0].backing_sats, 10_000);
        }

        /// Refuses every books change from now on, as a failed write would.
        fn refuse_book_changes(mgr: &StableChannelManager) -> rusqlite::Connection {
            let conn = save_test_connection(mgr);
            conn.execute_batch("CREATE TRIGGER refuse_book_changes BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'BOOKED_BALANCE_CHANGED' BEGIN SELECT RAISE(ABORT, 'refused'); END;")
                .unwrap();
            conn
        }

        #[tokio::test]
        async fn a_trade_fee_is_booked_whether_the_trade_is_accepted_or_refused() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = make_manager();
            let (fake, request, fee) = trade_request(&mut mgr);
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 299_900_000, 300_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap());
            let (accepted_id, rejected_id, old_format_id) = (
                "332f3c7e507ec90431a498583309b006899dae4924a7ebcb3b0f05933fc8191c",
                "478ec47d6998433873811e41787098489bc9d70bace35bd27383a8516dc10083",
                "7304f24398ec2b45cd05421212934113ccd1d19de4a24393aee542d790e97ae0",
            );
            stable_channels::audit::enable_test_capture();
            // The acceptance's signing gets no answer, so the request is handled again.
            fake.sign_failures.store(1, Ordering::SeqCst);
            assert_eq!(mgr.handle_trade_payment(&request, Some(accepted_id), Some(fee), &fake, 100_000.0).await, Handled::Retry);
            assert_eq!(mgr.handle_trade_payment(&request, Some(accepted_id), Some(fee), &fake, 100_000.0).await, Handled::Done);
            // The same event once it is decided.
            mgr.handle_trade_payment(&request, Some(accepted_id), Some(fee), &fake, 100_000.0).await;
            // A request that underpays its fee, and one in the old format.
            let underpaid = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, "14068e4015eeb9a3d91f9907146c7c0a88ede091a95773d995a9dcdb9c14a0b4", 70.0, 100_000.0);
            mgr.handle_trade_payment(&underpaid, Some(rejected_id), Some(1), &fake, 100_000.0).await;
            let old_format = legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 70.0, None);
            mgr.handle_trade_payment(&old_format, Some(old_format_id), Some(fee), &fake, 100_000.0).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();

            // Each decided as before.
            assert_eq!(["TRADE_ACCEPTED", "TRADE_REJECTION_QUEUED", "TRADE_LEGACY_REFUSED"].map(|name| count_events(&events, name)), [1, 1, 1]);
            assert_eq!(mgr.stable_channels[0].expected_usd.0, 60.0);
            let trade_fee = |id: &str, msat: u64| (serde_json::json!("trade_fee"), serde_json::json!(id), serde_json::json!(-(msat as i64)));
            assert_eq!(booked_as(&mgr), vec![trade_fee(accepted_id, fee), trade_fee(rejected_id, 1), trade_fee(old_format_id, fee)]);
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 299_900_000 - 2 * fee - 1);
        }

        #[tokio::test]
        async fn an_unverified_trade_payment_books_nothing() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = make_manager();
            let (fake, request, fee) = trade_request(&mut mgr);
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 299_900_000, 300_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap());
            let forged = fake.with_verify_failure();
            let old_format = legacy_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, 70.0, None);
            stable_channels::audit::enable_test_capture();
            mgr.handle_trade_payment(&request, Some("024425bf657cac38cae86c96464793687b5868da79d2d9ec16244588f81f704b"), Some(fee), &forged, 100_000.0).await;
            mgr.handle_trade_payment(&old_format, Some("c8fe05c7610f103f9e8455458b5fdf42be0038c255674b9da5d4556e8b1e4785"), Some(fee), &forged, 100_000.0).await;
            // A verified request whose payment cannot be named, or whose amount is unknown.
            let fake = FakeLdkServer::new(vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 300_000, 100_000, true)]);
            mgr.handle_trade_payment(&request, None, Some(fee), &fake, 100_000.0).await;
            mgr.handle_trade_payment(&request, Some("3754781c4f9d3e917a1beec883577e60f2151b9052b9ebef4a50b7961ec53239"), None, &fake, 100_000.0).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();

            assert_eq!(count_events(&events, "TRADE_SIGNATURE_INVALID"), 2);
            assert_eq!(count_events(&events, "TRADE_PAYMENT_UNATTRIBUTABLE"), 2);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 299_900_000);
            assert_eq!(mgr.stable_channels[0].expected_usd.0, 50.0);
        }

        #[tokio::test]
        async fn a_payment_whose_channel_comes_from_a_record_books_nothing_for_a_peer_with_two_channels() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let second_channel = |user_msat: u64| make_channel(ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, user_msat, true);
            // A trade fee: the signature proves its sender, not which of the sender's channels the fee came on.
            let mut mgr = make_manager();
            let (fake, request, fee) = trade_request(&mut mgr);
            fake.channels.lock().unwrap().push(second_channel(100_000));
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 299_900_000, 300_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap());
            stable_channels::audit::enable_test_capture();
            mgr.handle_trade_payment(&request, Some("332f3c7e507ec90431a498583309b006899dae4924a7ebcb3b0f05933fc8191c"), Some(fee), &fake, 100_000.0).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(count_events(&events, "TRADE_ACCEPTED"), 1, "the trade is decided as before");
            assert_eq!(mgr.stable_channels[0].expected_usd.0, 60.0);
            assert!(booked_as(&mgr).is_empty());
            assert_eq!(skipped(&events), [(serde_json::json!("trade_fee"), serde_json::json!("channel_ambiguous"))]);

            // A signed pay-back, settled as before.
            let mut mgr = anchored_at_par().await;
            let (settlement_id, payment_id) = ("0d7e3a9c6f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a", "9b2e5d8a1c4f7b0e3a6d9c2f5b8e1a4d7c0f3b6e9a2d5c8f1b4e7a0d3c6f9b2e");
            let fake = user_paid_lsp(909);
            fake.channels.lock().unwrap().push(second_channel(50_000_000));
            stable_channels::audit::enable_test_capture();
            mgr.handle_payment_received(vec![signed_pay_back(settlement_id, CHANNEL_ID_HEX, 909_000)], Some(payment_id.to_owned()), Some(909_000), &fake, 110_000.0).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("applied"));
            assert!(booked_as(&mgr).is_empty());
            assert_eq!(skipped(&events), [(serde_json::json!("signed_pay_back"), serde_json::json!("channel_ambiguous"))]);

            // An unsigned pay-back matched to the channel by its amount alone.
            let mut mgr = anchored_at_par().await;
            let fake = user_paid_lsp(909);
            fake.channels.lock().unwrap().push(second_channel(50_000_000));
            stable_channels::audit::enable_test_capture();
            mgr.handle_payment_received(vec![stability_marker()], Some("86689912fa7fc7d1e7dff0700f4ae521c1938254f3037ff4b472813588008791".to_owned()), Some(909_000), &fake, 110_000.0).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(mgr.stable_channels[0].backing_sats, 9_091, "settled as before");
            assert!(booked_as(&mgr).is_empty());
            assert_eq!(skipped(&events), [(serde_json::json!("inferred_pay_back"), serde_json::json!("channel_ambiguous"))]);

            // A payment the LSP sends names no channel either; the books pass keeps the peer's count.
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            fake.channels.lock().unwrap().push(second_channel(50_000_000));
            anchor(&mut mgr, &fake).await;
            assert_eq!(booked(&mgr).unwrap().peer_channels, Some(2));
            let refund_id = refund_a_rejected_trade_fee(&mgr, &fake, 2_150_000).await;
            stable_channels::audit::enable_test_capture();
            outcome(&mut mgr, &fake, &refund_id, Some(2_150_000), true).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert!(booked_as(&mgr).is_empty());
            assert_eq!(skipped(&events), [(serde_json::json!("lsp_payment"), serde_json::json!("channel_ambiguous"))]);
            // Once the second channel is gone, the next tick says so and the next payment is booked.
            fake.channels.lock().unwrap().pop();
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(booked(&mgr).unwrap().peer_channels, Some(1));
            assert!(mgr.send_sync_message(&fake, UID, CHANNEL_ID_HEX, 50.0, 50_000, COUNTERPARTY_HEX).await);
            let sync_id = latest_send_id(&fake);
            outcome(&mut mgr, &fake, &sync_id, Some(1), true).await;
            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("lsp_payment"), serde_json::json!(sync_id), serde_json::json!(1))]);
        }

        #[tokio::test]
        async fn a_tick_whose_pass_cannot_run_still_keeps_the_peer_count() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            assert_eq!(booked(&mgr).unwrap().peer_channels, Some(1));
            // A second channel opens while LDK's totals cannot be read, so every pass stops before its checks.
            fake.channels.lock().unwrap().push(make_channel(ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true));
            fake.stats_fail.store(true, Ordering::SeqCst);
            ticks(&mut mgr, &fake, 5).await;
            assert_eq!(booked(&mgr).unwrap().peer_channels, Some(2));
            let refund_id = refund_a_rejected_trade_fee(&mgr, &fake, 2_150_000).await;
            outcome(&mut mgr, &fake, &refund_id, Some(2_150_000), true).await;
            assert!(booked_as(&mgr).is_empty(), "the refund may have gone over the other channel");
            // A pass held back by an unsaved splice keeps the count too.
            fake.channels.lock().unwrap().pop();
            mgr.books_due = true;
            mgr.pending_splices.insert(UID, None);
            mgr.run_books_tick(&fake as &dyn LdkServerCalls).await;
            assert_eq!(booked(&mgr).unwrap().peer_channels, Some(1));
        }

        const SPLICE_OUT_TXID: &str = "31fac423e15c091bf4bbe85a1f976ed40c357933af6f78a8758ed486442d0c33";

        const SPLICE_IN_TXID: &str = "18421e773d8d839b83196331d7687fb2681939520af61de5cb65fb39b04a8ff3";

        const FUNDING_TXID: &str = "be859468d6051544a13110383786b959c4d88a602c99dbc870ce9ffaa855e5e0";

        /// The channel as LDK lists it once a splice locked it at `value_sats` on `txid`, the user holding `user_msat` with LDK's 1% reserve.
        fn spliced(fake: &FakeLdkServer, value_sats: u64, user_msat: u64, txid: &str) {
            let mut channels = fake.channels.lock().unwrap();
            let channel = &mut channels[0];
            channel.channel_value_sats = value_sats;
            channel.counterparty_unspendable_punishment_reserve = value_sats / 100;
            channel.inbound_capacity_msat = user_msat - channel.counterparty_unspendable_punishment_reserve * 1000;
            channel.outbound_capacity_msat = value_sats * 1000 - user_msat;
            channel.next_outbound_htlc_limit_msat = channel.outbound_capacity_msat;
            channel.funding_txo = Some(ldk_server_client::ldk_server_grpc::types::OutPoint { txid: txid.to_owned(), vout: 1 });
        }

        async fn splice_locked(mgr: &mut StableChannelManager, fake: &FakeLdkServer, funding_txo: &str) {
            mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), Some(funding_txo.to_owned()), fake as &dyn LdkServerCalls, 100_000.0).await;
        }

        #[tokio::test]
        async fn a_user_splice_out_is_booked_from_the_channel_value() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // The user takes 20,000 sats of their 50,000 out of the 100,000-sat channel on chain.
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            let funding = format!("{SPLICE_OUT_TXID}:1");
            // The second is the same lock handled again, as the retry path does.
            for _ in 0..2 {
                splice_locked(&mut mgr, &fake, &funding).await;
            }
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["reason"], &changes[0]["evidence"], &changes[0]["delta_msat"]), (&serde_json::json!("splice"), &serde_json::json!(funding), &serde_json::json!(-20_000_000)));
            assert_eq!((&changes[0]["made_by"], &changes[0]["value_before"], &changes[0]["value_after"]), (&serde_json::json!("user"), &serde_json::json!(100_000), &serde_json::json!(80_000)));
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats), (30_000_000, 80_000));
            assert!((mgr.stable_channels[0].expected_usd.0 - 30.0).abs() < 1e-6, "the existing splice-out deduction is unchanged");

            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        /// Books a splice that locked the channel on `SPLICE_OUT_TXID`, from its Ready event or, when the daemon missed it, from the next tick's listing; the records it writes.
        async fn splice_out_booked(mgr: &mut StableChannelManager, fake: &FakeLdkServer, by_tick: bool) -> Vec<(String, serde_json::Value)> {
            stable_channels::audit::enable_test_capture();
            if by_tick {
                ticks(mgr, fake, 1).await;
            } else {
                splice_locked(mgr, fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            }
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            events
        }

        #[tokio::test]
        async fn an_lsp_splice_out_with_no_negotiation_record_is_not_booked_as_the_users() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for by_tick in [false, true] {
                // $50 backed by all of the user's 50,000 sats.
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                // 20,000 sats of the LSP's side leave the channel with no negotiation the daemon recorded, no queued row and no note: the user's side stays at 50,000.
                spliced(&fake, 80_000, 50_000_000, SPLICE_OUT_TXID);
                splice_out_booked(&mut mgr, &fake, by_tick).await;
                let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
                assert_eq!(changes.len(), 1, "{by_tick}");
                assert_eq!((&changes[0]["made_by"], &changes[0]["delta_msat"]), (&serde_json::json!("unattributed"), &serde_json::json!(0)), "{by_tick}");
                let books = booked(&mgr).unwrap();
                assert_eq!((books.booked_user_msat, books.channel_value_sats), (50_000_000, 80_000), "{by_tick}");
                ticks(&mut mgr, &fake, 2).await;
                assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok, "{by_tick}");
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty(), "{by_tick}");
            }
        }

        #[tokio::test]
        async fn a_splice_out_at_its_lock_counts_a_forward_ldk_counted_first() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $50 backed by all of the user's 50,000 sats; the user spends 20,000, which LDK counts before its event arrives.
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            *fake.forwarding_stats.lock().unwrap() = totals_after_spending(20_000_000);
            // 20,000 sats of the LSP's side leave with no record before the next tick.
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            splice_out_booked(&mut mgr, &fake, false).await;
            // The lock weighs the splice-out with the spend counted as the user's, so it is the LSP's.
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!((changes.len(), &changes[0]["made_by"], &changes[0]["delta_msat"]), (1, &serde_json::json!("unattributed"), &serde_json::json!(0)));
            // The tick books the spend once.
            splice_out_booked(&mut mgr, &fake, true).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            let booked_as: Vec<_> = changes.iter().map(|change| (change["reason"].clone(), change["delta_msat"].clone())).collect();
            assert_eq!(booked_as, [("splice", 0), ("forward_catch_up", -20_000_000)].map(|(reason, delta)| (serde_json::json!(reason), serde_json::json!(delta))));
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);
        }

        #[tokio::test]
        async fn a_missed_splice_lock_is_booked_at_the_first_check_that_sees_it() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $50 backed by all of the user's 50,000 sats, of which the user takes 20,000 out on chain; the daemon misses the lock, and an event waits in the inbox.
            let (mut mgr, fake, inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            inbox.save(&[(unrelated_event(), 0)]).unwrap();
            splice_out_booked(&mut mgr, &fake, true).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1, "booked by the first check, the event still waiting");
            assert_eq!((&changes[0]["made_by"], &changes[0]["delta_msat"]), (&serde_json::json!("user"), &serde_json::json!(-20_000_000)));
            assert!(!inbox.is_empty().unwrap());
            // Later checks book nothing more.
            splice_out_booked(&mut mgr, &fake, true).await;
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1);
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats), (30_000_000, 80_000));
        }

        #[tokio::test]
        async fn a_missed_lsp_splice_out_beside_a_forward_still_in_the_inbox_is_not_booked_as_the_users() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $50 backed by all of the user's 50,000 sats; the user spends 20,000, which LDK counts while its event still waits in the inbox.
            let (mut mgr, fake, inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            *fake.forwarding_stats.lock().unwrap() = totals_after_spending(20_000_000);
            inbox.save(&[(forward_out_of_the_user(20_000_000, 0), 0)]).unwrap();
            // 20,000 sats of the LSP's side leave with no record, and the daemon misses the lock.
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            splice_out_booked(&mut mgr, &fake, true).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1, "the spend is left to its event");
            assert_eq!((&changes[0]["reason"], &changes[0]["made_by"], &changes[0]["delta_msat"]), (&serde_json::json!("splice"), &serde_json::json!("unattributed"), &serde_json::json!(0)));
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats), (50_000_000, 80_000));
            assert_eq!((books.check.state, books.check.direction), (CheckState::Watching, Some(GapDirection::Below)), "the backing above the balance waits for the spend's own booking");
            // The event is deleted unhandled, as an interrupted one is, and the catch-up books the spend once.
            let id = inbox.oldest().unwrap().unwrap().id;
            inbox.finish(id).unwrap();
            splice_out_booked(&mut mgr, &fake, true).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!((changes.len(), &changes[1]["reason"], &changes[1]["delta_msat"]), (2, &serde_json::json!("forward_catch_up"), &serde_json::json!(-20_000_000)));
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 2, "booked once");
        }

        #[tokio::test]
        async fn a_missed_lsp_splice_out_beside_an_uncounted_forward_still_in_the_inbox_is_weighed_without_it() {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, EventEnvelope, PaymentForwarded};
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let locator = |channel_id: &str| HtlcLocator { channel_id: channel_id.to_owned(), ..Default::default() };
            // Forwards LDK leaves out of its totals, no fee or two HTLCs in, which the books never take; weighed at the lock and by the check.
            for (prev_htlcs, fee) in [(vec![locator(CHANNEL_ID_HEX)], None), (vec![locator(CHANNEL_ID_HEX), locator(CHANNEL_ID_HEX)], Some(0))] {
                for by_tick in [false, true] {
                    // $50 backed by all of the user's 50,000 sats; the user spends 5,000, which LDK's totals never show, while its event waits in the inbox.
                    let (mut mgr, fake, inbox) = fixture(50.0).await;
                    anchor(&mut mgr, &fake).await;
                    let forward = Entry::Event(EventEnvelope {
                        event: Some(Event::PaymentForwarded(PaymentForwarded {
                            prev_htlcs: prev_htlcs.clone(),
                            next_htlcs: vec![locator(ROUTING_CHANNEL_HEX)],
                            outbound_amount_forwarded_msat: 5_000_000,
                            total_fee_earned_msat: fee,
                            ..Default::default()
                        })),
                    });
                    inbox.save(&[(forward, 0)]).unwrap();
                    // 20,000 sats of the LSP's side leave with no record.
                    spliced(&fake, 80_000, 45_000_000, SPLICE_OUT_TXID);
                    splice_out_booked(&mut mgr, &fake, by_tick).await;
                    let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
                    assert_eq!(changes.len(), 1, "{fee:?} {by_tick}");
                    assert_eq!((&changes[0]["made_by"], &changes[0]["delta_msat"]), (&serde_json::json!("unattributed"), &serde_json::json!(0)), "{fee:?} {by_tick}");
                    assert_eq!(changes[0]["unbooked_spent_msat"], serde_json::json!(0), "{fee:?} {by_tick}");
                    assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000, "{fee:?} {by_tick}");
                }
            }
        }

        #[tokio::test]
        async fn a_splice_out_beside_a_receipt_still_in_the_inbox_is_weighed_without_it() {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, EventEnvelope, PaymentForwarded};
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let locator = |channel_id: &str| vec![HtlcLocator { channel_id: channel_id.to_owned(), ..Default::default() }];
            // The user's own 20,000-sat splice-out leaves their side at 35,000 with the receipt in; the LSP's leaves it at 55,000.
            for (user_msat, made_by, delta_msat) in [(35_000_000, "user", -20_000_000), (55_000_000, "unattributed", 0)] {
                for by_tick in [false, true] {
                    // $50 backed by all of the user's 50,000 sats on a 100,000-sat channel; a 5,000-sat receipt LDK has counted waits in the inbox.
                    let (mut mgr, fake, inbox) = fixture(50.0).await;
                    anchor(&mut mgr, &fake).await;
                    *fake.forwarding_stats.lock().unwrap() =
                        vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 4_125_500 + 5_000_000, 3), totals(ROUTING_CHANNEL_HEX, 4_127_100 + 5_001_000, 3, 7_342_650, 3)];
                    let receipt = Entry::Event(EventEnvelope {
                        event: Some(Event::PaymentForwarded(PaymentForwarded {
                            prev_htlcs: locator(ROUTING_CHANNEL_HEX),
                            next_htlcs: locator(CHANNEL_ID_HEX),
                            outbound_amount_forwarded_msat: 5_000_000,
                            total_fee_earned_msat: Some(1_000),
                            ..Default::default()
                        })),
                    });
                    inbox.save(&[(receipt, 0)]).unwrap();
                    // 20,000 sats leave on chain with no record.
                    spliced(&fake, 80_000, user_msat, SPLICE_OUT_TXID);
                    splice_out_booked(&mut mgr, &fake, by_tick).await;
                    let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
                    assert_eq!(changes.len(), 1, "{made_by} {by_tick}");
                    assert_eq!(
                        (&changes[0]["made_by"], &changes[0]["delta_msat"], &changes[0]["unbooked_received_msat"]),
                        (&serde_json::json!(made_by), &serde_json::json!(delta_msat), &serde_json::json!(5_000_000)),
                        "{made_by} {by_tick}"
                    );
                    // The receipt's event books it, and the books then hold what the channel lists.
                    let id = inbox.oldest().unwrap().unwrap().id;
                    forwarded(&mut mgr, &fake, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_CHANNEL_HEX, Some(USER_CHANNEL_ID_DECIMAL), CHANNEL_ID_HEX, 5_000_000, 1_000).await;
                    inbox.finish(id).unwrap();
                    ticks(&mut mgr, &fake, 2).await;
                    let books = booked(&mgr).unwrap();
                    assert_eq!((books.booked_user_msat, books.channel_value_sats, books.check.state), (user_msat, 80_000, CheckState::Ok), "{made_by} {by_tick}");
                    assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty(), "{made_by} {by_tick}");
                    assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 2, "{made_by} {by_tick}");
                }
            }
        }

        #[tokio::test]
        async fn a_user_splice_out_is_booked_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for by_tick in [false, true] {
                // $50 backed by all of the user's 50,000 sats, of which the user takes 20,000 out on chain.
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
                splice_out_booked(&mut mgr, &fake, by_tick).await;
                // Booked again from the other source, it books nothing more.
                splice_out_booked(&mut mgr, &fake, !by_tick).await;
                let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
                assert_eq!(changes.len(), 1, "{by_tick}");
                assert_eq!((&changes[0]["made_by"], &changes[0]["delta_msat"]), (&serde_json::json!("user"), &serde_json::json!(-20_000_000)), "{by_tick}");
                let books = booked(&mgr).unwrap();
                assert_eq!((books.booked_user_msat, books.channel_value_sats), (30_000_000, 80_000), "{by_tick}");
                ticks(&mut mgr, &fake, 2).await;
                assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok, "{by_tick}");
            }
        }

        #[tokio::test]
        async fn a_small_splice_out_on_books_started_mid_confirmation_books_nothing() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $50 backed by all of the user's 50,000 sats; the books were started at 48,500 while a 1,500-sat splice-out too small to look like one confirmed.
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 48_500_000, 100_000, 1, cursor_so_far(), serde_json::json!({})).unwrap());
            spliced(&fake, 98_500, 48_500_000, SPLICE_OUT_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            // A splice-out the allowance covers is no evidence of the user, so the books move nothing.
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!((changes.len(), &changes[0]["made_by"], &changes[0]["delta_msat"]), (1, &serde_json::json!("unattributed"), &serde_json::json!(0)));
            ticks(&mut mgr, &fake, 3).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats), (48_500_000, 98_500));
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1);
        }

        #[tokio::test]
        async fn a_splice_out_within_the_allowance_with_no_record_is_logged_as_a_gap() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for by_tick in [false, true] {
                // $50 backed by all of the user's 50,000 sats; a 1,000-sat splice-out no record names locks, and the user's side shows 1,000 sats less.
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                spliced(&fake, 99_000, 49_000_000, SPLICE_OUT_TXID);
                splice_out_booked(&mut mgr, &fake, by_tick).await;
                // A drop the allowance covers is no evidence of the user, so the books keep the gap.
                let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
                assert_eq!((changes.len(), &changes[0]["made_by"], &changes[0]["delta_msat"]), (1, &serde_json::json!("unattributed"), &serde_json::json!(0)), "{by_tick}");
                ticks(&mut mgr, &fake, 3).await;
                let books = booked(&mgr).unwrap();
                assert_eq!((books.booked_user_msat, books.channel_value_sats), (50_000_000, 99_000), "{by_tick}");
                assert_eq!((books.check.state, books.check.direction, books.check.gap_msat), (CheckState::Paused, Some(GapDirection::Below), 1_000_000), "{by_tick}");
            }
        }

        #[tokio::test]
        async fn only_a_pause_below_leaves_a_user_splice_unattributed() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let surplus_paused = |surplus_msat: u64| async move {
                let (mut mgr, fake, inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                user_holds(&fake, 50_000_000 + surplus_msat);
                ticks(&mut mgr, &fake, 2).await;
                let check = booked(&mgr).unwrap().check;
                assert_eq!((check.state, check.direction, check.gap_msat), (CheckState::Paused, Some(GapDirection::Above), surplus_msat));
                (mgr, fake, inbox)
            };
            let made_by = |mgr: &StableChannelManager| {
                let changes = ledger_rows(mgr, "BOOKED_BALANCE_CHANGED");
                (changes.len(), changes[0]["made_by"].clone(), changes[0]["delta_msat"].clone())
            };
            // A 2,150-sat surplus is paused on, then the user splices 30,000 sats in: booked, and only the surplus is left.
            let (mut mgr, fake, _inbox) = surplus_paused(2_150_000).await;
            spliced(&fake, 130_000, 82_150_000, SPLICE_IN_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_IN_TXID}:1")).await;
            assert_eq!(made_by(&mgr), (1, serde_json::json!("user"), serde_json::json!(30_000_000)));
            ticks(&mut mgr, &fake, 2).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state, books.check.direction, books.check.gap_msat), (80_000_000, CheckState::Paused, Some(GapDirection::Above), 2_150_000));
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").len(), 1);
            // A 1,000-sat surplus is paused on, then the user splices 20,000 sats out: booked, with no gap below in its place.
            let (mut mgr, fake, _inbox) = surplus_paused(1_000_000).await;
            spliced(&fake, 80_000, 31_000_000, SPLICE_OUT_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            assert_eq!(made_by(&mgr), (1, serde_json::json!("user"), serde_json::json!(-20_000_000)));
            ticks(&mut mgr, &fake, 2).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state, books.check.direction, books.check.gap_msat), (30_000_000, CheckState::Paused, Some(GapDirection::Above), 1_000_000));
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").len(), 1);
            // A surplus beyond the splice allowance is weighed with the user's side, so a 20,000-sat splice-out still reads as theirs.
            let (mut mgr, fake, _inbox) = surplus_paused(2_150_000).await;
            spliced(&fake, 80_000, 32_150_000, SPLICE_OUT_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            assert_eq!(made_by(&mgr), (1, serde_json::json!("user"), serde_json::json!(-20_000_000)));
            // The same surplus never passes for a 3,000-sat splice-in no record names that left the user's side where it was.
            let (mut mgr, fake, _inbox) = surplus_paused(2_150_000).await;
            spliced(&fake, 103_000, 52_150_000, SPLICE_IN_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_IN_TXID}:1")).await;
            assert_eq!(made_by(&mgr), (1, serde_json::json!("unattributed"), serde_json::json!(0)));
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
            // A 1,000-sat gap below is paused on, then the user's side rises by a 30,000-sat splice-in no record names: it stays with the gap.
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            spliced(&fake, 99_000, 49_000_000, SPLICE_OUT_TXID);
            ticks(&mut mgr, &fake, 3).await;
            let check = booked(&mgr).unwrap().check;
            assert_eq!((check.state, check.direction), (CheckState::Paused, Some(GapDirection::Below)));
            spliced(&fake, 129_000, 79_000_000, SPLICE_IN_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_IN_TXID}:1")).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!((&changes[1]["made_by"], &changes[1]["delta_msat"]), (&serde_json::json!("unattributed"), &serde_json::json!(0)));
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
        }

        #[tokio::test]
        async fn an_lsp_splice_in_leaves_the_user_books() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // A queued 50,000-sat splice-in the node has negotiated; its Ready event can arrive before the job sees the lock.
            let stable_channels::db::QueueSpliceOutcome::Queued(row) = mgr.db.queue_splice_in(USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 50_000, 100, 0, "", None).unwrap() else {
                panic!("queued")
            };
            mgr.db.mark_queued_splice_splicing(USER_CHANNEL_ID_DECIMAL, row.request_id, Some(&format!("{FUNDING_TXID}:0")), 100_000, 50_000, 101).unwrap().unwrap();
            let funding = format!("{SPLICE_IN_TXID}:1");
            mgr.db.note_queued_splice_negotiated(USER_CHANNEL_ID_DECIMAL, row.request_id, &funding, 102).unwrap().unwrap();
            spliced(&fake, 150_000, 50_000_000, SPLICE_IN_TXID);
            fake.calls.lock().unwrap().clear();
            splice_locked(&mut mgr, &fake, &funding).await;
            // The LSP's own splice is booked from its record, so nothing is read to weigh it.
            let calls = fake.calls.lock().unwrap().clone();
            assert!(!calls.contains(&"list_channel_forwarding_stats") && !calls.contains(&"get_balances"), "{calls:?}");

            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1, "written to move the channel value");
            assert_eq!((&changes[0]["delta_msat"], &changes[0]["made_by"], &changes[0]["evidence"]), (&serde_json::json!(0), &serde_json::json!("lsp"), &serde_json::json!(funding)));
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats), (50_000_000, 150_000));

            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        /// A queued 50,000-sat splice-in whose call went out while the daemon never heard of its negotiation, so its row names no new funding.
        fn queued_splice_in_unheard(mgr: &StableChannelManager) {
            let stable_channels::db::QueueSpliceOutcome::Queued(row) = mgr.db.queue_splice_in(USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 50_000, 100, 0, "", None).unwrap() else {
                panic!("queued")
            };
            mgr.db.mark_queued_splice_splicing(USER_CHANNEL_ID_DECIMAL, row.request_id, Some(&format!("{FUNDING_TXID}:0")), 100_000, 50_000, 101).unwrap().unwrap();
        }

        /// The one books row the splice wrote: who made it and what it moved.
        fn splice_row(mgr: &StableChannelManager) -> (serde_json::Value, serde_json::Value) {
            let changes = ledger_rows(mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1, "{changes:?}");
            (changes[0]["made_by"].clone(), changes[0]["delta_msat"].clone())
        }

        #[tokio::test]
        async fn an_lsp_splice_in_whose_negotiation_was_missed_is_not_booked_as_the_users_at_its_lock() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            queued_splice_in_unheard(&mgr);
            // The value grows by the LSP's 50,000 sats while the user's side stays at 50,000.
            spliced(&fake, 150_000, 50_000_000, SPLICE_IN_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_IN_TXID}:1")).await;
            assert_eq!(splice_row(&mgr), (serde_json::json!("unattributed"), serde_json::json!(0)));
            ticks(&mut mgr, &fake, 2).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats, books.check.state), (50_000_000, 150_000, CheckState::Ok));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            assert_eq!(money(&mgr).1, (50.0, 50_000, 0));
        }

        #[tokio::test]
        async fn an_lsp_splice_in_whose_negotiation_was_missed_is_not_booked_as_the_users_by_a_tick() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            queued_splice_in_unheard(&mgr);
            // It locked while the daemon was away, so the first check that lists the new value books it.
            spliced(&fake, 150_000, 50_000_000, SPLICE_IN_TXID);
            ticks(&mut mgr, &fake, 3).await;
            assert_eq!(splice_row(&mgr), (serde_json::json!("unattributed"), serde_json::json!(0)));
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats, books.check.state), (50_000_000, 150_000, CheckState::Ok));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        #[tokio::test]
        async fn a_user_splice_in_while_an_lsp_splice_in_is_out_is_booked_as_the_users() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            queued_splice_in_unheard(&mgr);
            // The user's own 30,000-sat splice-in locks first, and their side grows by all of it.
            spliced(&fake, 130_000, 80_000_000, SPLICE_IN_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_IN_TXID}:1")).await;
            assert_eq!(splice_row(&mgr), (serde_json::json!("user"), serde_json::json!(30_000_000)));
            ticks(&mut mgr, &fake, 2).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (80_000_000, CheckState::Ok));
        }

        #[tokio::test]
        async fn a_receipt_the_books_do_not_hold_yet_does_not_pass_an_lsp_splice_in_off_as_the_users() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            queued_splice_in_unheard(&mgr);
            // A 50,000-sat receipt LDK has counted but the books have not booked yet, then the LSP's 50,000-sat splice-in: the user's side shows 50,000 more, all of it the receipt.
            *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 4_125_500 + 50_000_000, 3)];
            spliced(&fake, 150_000, 100_000_000, SPLICE_IN_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_IN_TXID}:1")).await;
            assert_eq!(splice_row(&mgr), (serde_json::json!("unattributed"), serde_json::json!(0)));
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
        }

        /// A splice-out of `out_sats` the node has negotiated: LDK already holds the user to their side after it, while the value stays on the old funding.
        fn splice_out_confirming(fake: &FakeLdkServer, out_sats: u64) {
            fake.channels.lock().unwrap()[0].inbound_capacity_msat -= out_sats * 1000;
        }

        #[tokio::test]
        async fn anchoring_waits_while_a_splice_out_confirms() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            splice_out_confirming(&fake, 20_000);
            ticks(&mut mgr, &fake, 3).await;
            assert!(booked(&mgr).is_none(), "the user's side already left the old value");

            // The splice locks, and the listing moves to the new funding before its Ready event is handled.
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            anchor(&mut mgr, &fake).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats), (30_000_000, 80_000));
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty(), "the anchor already holds the new value");
            ticks(&mut mgr, &fake, 2).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (30_000_000, CheckState::Ok));
        }

        #[tokio::test]
        async fn an_anchored_channel_is_not_flagged_while_its_splice_out_confirms() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            ticks(&mut mgr, &fake, 1).await;
            let checked = booked(&mgr).unwrap().check;
            stable_channels::audit::enable_test_capture();
            splice_out_confirming(&fake, 20_000);
            ticks(&mut mgr, &fake, 3).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 0);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            assert_eq!(booked(&mgr).unwrap().check, checked, "the stored check is left as it was");

            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            ticks(&mut mgr, &fake, 2).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!((changes.len(), &changes[0]["delta_msat"]), (1, &serde_json::json!(-20_000_000)));
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (30_000_000, CheckState::Ok));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        #[tokio::test]
        async fn an_operator_splice_out_leaves_the_user_books() {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, SpliceNegotiated};
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            let db = mgr.db.clone();
            stable_channels::audit::set_audit_ledger((*db).clone());
            // The operator takes 20,000 sats of the LSP's side out by hand: no note and no queued row, but the node reports the negotiation it contributed to.
            let funding = format!("{SPLICE_OUT_TXID}:1");
            let negotiated = Event::SpliceNegotiated(SpliceNegotiated {
                channel_id: CHANNEL_ID_HEX.into(),
                user_channel_id: USER_CHANNEL_ID_DECIMAL.into(),
                counterparty_node_id: COUNTERPARTY_HEX.into(),
                new_funding_txo: funding.clone(),
            });
            assert_eq!(crate::event_loop::dispatch_event(Some(negotiated), &mut mgr, &db, &fake, 100_000.0, None).await, crate::event_loop::DispatchOutcome::Continue);
            spliced(&fake, 80_000, 50_000_000, SPLICE_OUT_TXID);
            splice_locked(&mut mgr, &fake, &funding).await;

            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["delta_msat"], &changes[0]["made_by"]), (&serde_json::json!(0), &serde_json::json!("lsp")));
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats), (50_000_000, 80_000));
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);
        }

        #[tokio::test]
        async fn a_splice_whose_event_names_no_funding_is_keyed_by_the_listed_funding() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            mgr.handle_channel_ready(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), None, &fake as &dyn LdkServerCalls, 100_000.0).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["evidence"], &changes[0]["delta_msat"]), (&serde_json::json!(format!("{SPLICE_OUT_TXID}:1")), &serde_json::json!(-20_000_000)));
        }

        #[tokio::test]
        async fn a_healthy_channel_never_disagrees_through_a_day_of_activity() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 at $100k on the user's 50,000 sats.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            stable_channels::audit::enable_test_capture();
            anchor(&mut mgr, &fake).await;
            let mut user_msat = 50_000_000;

            // A forward out of the user: 10,000 msat and a 500 msat fee, counted by LDK before its event.
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            user_msat -= 10_500;
            user_holds(&fake, user_msat);
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, Some(OTHER_USER_CHANNEL_ID_DECIMAL), ROUTING_CHANNEL_HEX, 10_000, 500).await;
            ticks(&mut mgr, &fake, 2).await;

            // A forward of 7,000 msat into the user, with a 150 msat fee taken on the way.
            *fake.forwarding_stats.lock().unwrap() =
                vec![totals(CHANNEL_ID_HEX, 7_360_500, 4, 4_132_500, 3), totals(ROUTING_CHANNEL_HEX, 4_134_250, 3, 7_352_650, 4)];
            user_msat += 7_000;
            user_holds(&fake, user_msat);
            forwarded(&mut mgr, &fake, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_CHANNEL_HEX, Some(USER_CHANNEL_ID_DECIMAL), CHANNEL_ID_HEX, 7_000, 150).await;
            ticks(&mut mgr, &fake, 2).await;
            // Today's stored native does not take in what the user receives, so native from the books runs 7 sats ahead of it.
            let mut events = stable_channels::audit::drain_test_capture();
            let native_lines = |events: &[(String, serde_json::Value)]| -> Vec<serde_json::Value> {
                events.iter().filter(|(name, _)| name == "BOOKED_BALANCE_NATIVE_DIFFERS").map(|(_, data)| data.clone()).collect()
            };
            let after_forward_in = native_lines(&events);
            assert_eq!(after_forward_in.len(), 1);
            let figures = ["booked_native_sats", "native_sats", "backing_sats", "difference_sats"].map(|name| after_forward_in[0][name].as_u64());
            assert_eq!(figures, [Some(39_996), Some(39_989), Some(10_000), Some(7)]);

            // The price falls to $80k, the tick tops the user up, and the user claims it.
            mgr.stable_channels[0].last_stability_payment = 0;
            mgr.run_tick_plan(&fake as &dyn LdkServerCalls, 80_000.0, TickScope::All).await;
            mgr.run_books_tick(&fake as &dyn LdkServerCalls).await;
            assert_eq!(top_up_sats_sent(&fake), [2_500]);
            user_msat += 2_500_000;
            user_holds(&fake, user_msat);
            outcome(&mut mgr, &fake, &latest_send_id(&fake), Some(2_500_000), true).await;
            assert_eq!(mgr.stable_channels[0].backing_sats, 12_500);
            ticks(&mut mgr, &fake, 2).await;

            // Back at $100k the user buys $1 more of stable value with a signed trade, paying its fee.
            let fee = expected_trade_fee_msat(10.0, 11.0, 100_000.0).unwrap();
            user_msat -= fee;
            user_holds(&fake, user_msat);
            let trade = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, "d0e2adf6ac016eb74d47839504f138ec99e17a370cbbd994cb5fb48ebe557180", 11.0, 100_000.0);
            let trade = CustomTlvRecord { type_num: stable_channels::constants::STABLE_CHANNEL_TLV_TYPE, value: trade.into_bytes().into() };
            let trade_payment_id = "450879b257ffb1a2c958806eeedecfcd89408f70af4ab6add101443314c9752c";
            mgr.handle_payment_received(vec![trade], Some(trade_payment_id.to_owned()), Some(fee), &fake, 100_000.0).await;
            assert_eq!((mgr.stable_channels[0].expected_usd.0, mgr.stable_channels[0].backing_sats), (11.0, 13_500));
            ticks(&mut mgr, &fake, 2).await;

            // The user pays back the 2,500 sats they hold above par, signed.
            user_msat -= 2_500_000;
            user_holds(&fake, user_msat);
            let pay_back = signed_stability_record(
                "45c4410db7da209a30ae6df44122e905f36f3445822fe900c04cfa008e4019bd", CHANNEL_ID_HEX, 2_500_000, StabilityPaymentDirection::UserToLsp, 11.0,
            );
            let pay_back_id = "874b5d4eb024928e59a01e3ec00a59293a1c8307fb6551e3884045e144c0d93a";
            mgr.handle_payment_received(vec![stability_marker(), pay_back], Some(pay_back_id.to_owned()), Some(2_500_000), &fake, 100_000.0).await;
            assert_eq!(mgr.stable_channels[0].backing_sats, 11_000);
            ticks(&mut mgr, &fake, 2).await;

            // The user takes 20,000 sats out on chain, and the channel shrinks to 80,000 sats.
            user_msat -= 20_000_000;
            spliced(&fake, 80_000, user_msat, SPLICE_OUT_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            ticks(&mut mgr, &fake, 2).await;
            events.extend(stable_channels::audit::drain_test_capture());
            stable_channels::audit::disable_test_capture();

            let booked_as: Vec<_> = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").into_iter().map(|change| (change["reason"].clone(), change["delta_msat"].clone())).collect();
            let expected: Vec<(&str, i64)> = vec![
                ("forward_out", -10_500), ("forward_in", 7_000), ("top_up_claimed", 2_500_000),
                ("trade_fee", -(fee as i64)), ("signed_pay_back", -2_500_000), ("splice", -20_000_000),
            ];
            assert_eq!(booked_as, expected.into_iter().map(|(reason, delta)| (serde_json::json!(reason), serde_json::json!(delta))).collect::<Vec<_>>());
            let books = booked(&mgr).unwrap();
            let live = crate::books::live_user_balance(&fake.channels.lock().unwrap()[0], 0);
            assert_eq!((books.booked_user_msat, live.low_msat, live.high_msat), (user_msat, user_msat, user_msat));
            assert_eq!((books.channel_value_sats, books.check.state), (80_000, CheckState::Ok));
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 0);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            // The trade rewrote the stored native, and the splice-out it covered left it 20,000 sats behind again.
            let differences: Vec<_> = native_lines(&events).iter().map(|line| line["difference_sats"].as_u64()).collect();
            assert_eq!(differences, [Some(7), Some(20_000)]);
        }

        /// LDK's totals once it has counted one more forward of `msat` out of the user, with no fee.
        pub(crate) fn totals_after_spending(msat: u64) -> Vec<ChannelForwardingStats> {
            totals_after_spends(&[msat])
        }

        /// LDK's totals once it has counted these forwards out of the user, with no fee.
        fn totals_after_spends(spends: &[u64]) -> Vec<ChannelForwardingStats> {
            let (msat, count) = (spends.iter().sum::<u64>(), spends.len() as u64);
            vec![totals(CHANNEL_ID_HEX, 7_350_000 + msat, 3 + count, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_342_650 + msat, 3 + count)]
        }

        /// The target, backing and native in memory and as saved.
        pub(crate) fn money(mgr: &StableChannelManager) -> ((f64, u64, u64), (f64, u64, u64)) {
            let sc = &mgr.stable_channels[0];
            let saved = mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap();
            ((sc.expected_usd.0, sc.backing_sats, sc.native_sats), (saved.expected_usd, saved.backing_sats, saved.native_sats))
        }

        fn spend_cuts(events: &[(String, serde_json::Value)]) -> Vec<serde_json::Value> {
            events.iter().filter(|(name, _)| name == "STABLE_SPEND_DEDUCTED").map(|(_, data)| data.clone()).collect()
        }

        /// A tick with the audit capture on, and the cuts it made.
        async fn tick_cuts(mgr: &mut StableChannelManager, fake: &FakeLdkServer) -> Vec<serde_json::Value> {
            stable_channels::audit::enable_test_capture();
            ticks(mgr, fake, 1).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            spend_cuts(&events)
        }

        #[tokio::test]
        async fn a_forward_back_over_the_users_own_channel_moves_both_halves_of_the_cursor_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // The user routes 10,000 sats out of their channel and back into it, paying a 500-msat fee, and LDK counts both halves.
            *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 17_350_500, 4, 14_125_500, 3), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_342_650, 3)];
            user_holds(&fake, 49_999_500);
            mgr.handle_payment_forwarded(
                USER_CHANNEL_ID_DECIMAL.to_string(), Some(USER_CHANNEL_ID_DECIMAL.to_string()), CHANNEL_ID_HEX.to_string(), CHANNEL_ID_HEX.to_string(),
                "02aa".to_string(), "02aa".to_string(), 10_000_000, Some(500), None, true, &fake as &dyn LdkServerCalls, 100_000.0,
            ).await;
            let books = booked(&mgr).unwrap();
            let cursor = ForwardCursor { spent_msat: 17_350_500, spent_count: 4, received_msat: 14_125_500, received_count: 3 };
            assert_eq!((books.booked_user_msat, books.cursor), (49_999_500, cursor), "the books' cursor is LDK's totals");
            let ((usd, backing, _), _) = money(&mgr);
            // The ticks find nothing LDK counted beyond the cursor, so nothing is booked or cut again.
            let booked_rows = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len();
            for _ in 0..3 {
                assert!(tick_cuts(&mut mgr, &fake).await.is_empty());
            }
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), booked_rows);
            let ((usd_after, backing_after, _), _) = money(&mgr);
            assert_eq!((usd_after, backing_after), (usd, backing));
        }

        #[tokio::test]
        async fn a_forward_is_booked_when_the_spend_check_cannot_list_the_channels() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            fake.list_channels_fails.store(true, Ordering::SeqCst);
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, Some(OTHER_USER_CHANNEL_ID_DECIMAL), ROUTING_CHANNEL_HEX, 10_000, 500).await;
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500);
        }

        fn books_updated_at_ms(mgr: &StableChannelManager) -> i64 {
            save_test_connection(mgr).query_row("SELECT updated_at_ms FROM booked_balances", [], |row| row.get(0)).unwrap()
        }

        #[tokio::test]
        async fn a_check_that_changes_nothing_is_not_written_again() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            ticks(&mut mgr, &fake, 1).await;
            let first = booked(&mgr).unwrap().check;
            assert!(first.checked_at_ms.is_some(), "the first check is written");
            let written_at = books_updated_at_ms(&mgr);
            for _ in 0..2 {
                std::thread::sleep(std::time::Duration::from_millis(3));
                ticks(&mut mgr, &fake, 1).await;
            }
            assert_eq!((booked(&mgr).unwrap().check, books_updated_at_ms(&mgr)), (first, written_at));
            // A gap is a change, so it is written.
            user_holds(&fake, 30_000_000);
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Watching);
        }

        /// An event that is no forward, still waiting in the inbox.
        fn unrelated_event() -> Entry {
            use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, EventEnvelope, PaymentSuccessful};
            Entry::Event(EventEnvelope {
                event: Some(Event::PaymentSuccessful(PaymentSuccessful {
                    payment_id: "e3a1c5f7b9d2e4a6c8f0b2d4e6a8c1e3f5b7d9a2c4e6f8b0d3a5c7e9f1b4d6a8".into(),
                    ..Default::default()
                })),
            })
        }

        #[tokio::test]
        async fn a_splice_lock_the_daemon_missed_is_booked_by_the_tick() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // The user's splice-out locked while the daemon was down: the listing is on the new funding and no Ready event is coming.
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            // The first tick books it from the listing, though an event still waits.
            inbox.save(&[(unrelated_event(), 0)]).unwrap();
            ticks(&mut mgr, &fake, 1).await;
            let funding = format!("{SPLICE_OUT_TXID}:1");
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["reason"], &changes[0]["evidence"], &changes[0]["delta_msat"]), (&serde_json::json!("splice"), &serde_json::json!(funding), &serde_json::json!(-20_000_000)));
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.channel_value_sats), (30_000_000, 80_000));
            // A second tick once the inbox drains, and a Ready event that does arrive after all, book nothing more.
            let id = inbox.oldest().unwrap().unwrap().id;
            inbox.finish(id).unwrap();
            ticks(&mut mgr, &fake, 1).await;
            splice_locked(&mut mgr, &fake, &funding).await;
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1, "booked once");
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        #[tokio::test]
        async fn a_disagreement_names_a_pay_back_and_events_still_waiting() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // A pay-back registered but not applied yet has left the balance, and an event is still waiting to be handled.
            let settlement_id = "b7e0c3a6d9f2b5e8c1a4d7f0b3e6c9a2d5f8b1e4c7a0d3f6b9e2c5a8d1f4b7e0";
            let payment_id = "f1c4a7d0b3e6f9c2a5d8b1e4f7c0a3d6b9e2f5c8a1d4b7e0c3f6a9d2b5e8c1f4";
            mgr.db.register_inbound_stability_settlement(settlement_id, payment_id, &CHANNEL_ID_HEX.to_uppercase(), 1_250_000, "user_to_lsp", "{}").unwrap();
            inbox.save(&[(unrelated_event(), 0)]).unwrap();
            user_holds(&fake, 50_000_000 - 1_250_000);
            mgr.stable_channels[0].native_sats = 38_750;
            stable_channels::audit::enable_test_capture();
            ticks(&mut mgr, &fake, 1).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            let named = |event: &str| -> Vec<serde_json::Value> { events.iter().filter(|(name, _)| name == event).map(|(_, data)| data.clone()).collect() };
            let disagrees = named("BOOKED_BALANCE_DISAGREES");
            assert_eq!(disagrees.len(), 1);
            assert_eq!(disagrees[0]["categories"], serde_json::json!(["books_above_live", "events_waiting", "settlement_pending"]));
            let native = named("BOOKED_BALANCE_NATIVE_DIFFERS");
            assert_eq!(native.len(), 1);
            assert_eq!((&native[0]["settlement_pending"], &native[0]["events_waiting"]), (&serde_json::json!(true), &serde_json::json!(true)));
        }

        #[tokio::test]
        async fn totals_behind_the_books_are_logged_once_while_the_books_agree() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // LDK's store was restored from a copy older than the books' cursor.
            *fake.forwarding_stats.lock().unwrap() =
                vec![totals(CHANNEL_ID_HEX, 7_339_500, 2, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_332_150, 2)];
            let lines = |events: Vec<(String, serde_json::Value)>| -> Vec<serde_json::Value> {
                events.into_iter().filter(|(name, _)| name == "BOOKED_BALANCE_DISAGREES").map(|(_, data)| data).collect()
            };
            stable_channels::audit::enable_test_capture();
            ticks(&mut mgr, &fake, 3).await;
            let logged = lines(stable_channels::audit::drain_test_capture());
            assert_eq!(logged.len(), 1, "once, not once a tick");
            assert_eq!(logged[0]["categories"], serde_json::json!(["totals_behind_cursor"]));
            // A gap that opens meanwhile is logged with it.
            user_holds(&fake, 30_000_000);
            ticks(&mut mgr, &fake, 1).await;
            let logged = lines(stable_channels::audit::drain_test_capture());
            stable_channels::audit::disable_test_capture();
            assert_eq!(logged.len(), 1);
            assert_eq!(logged[0]["categories"], serde_json::json!(["books_above_live", "totals_behind_cursor"]));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty(), "totals behind the books catch nothing up");
        }

        #[tokio::test]
        async fn a_channel_missing_from_one_listing_keeps_its_books() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // One listing leaves the channel out, so reconcile soft-closes its row.
            let blip = FakeLdkServer::new(vec![]);
            mgr.reconcile_from_grpc(&blip as &dyn LdkServerCalls, 100_000.0).await;
            assert!(mgr.stable_channels.is_empty());
            assert_eq!(booked(&mgr).unwrap().closed_at, None, "the books stay open");
            // Saved again once it is listed, the channel is checked against the same books.
            assert!(mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(10.0), None, &fake as &dyn LdkServerCalls, 100_000.0).await.ok);
            user_holds(&fake, 30_000_000);
            ticks(&mut mgr, &fake, 2).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (50_000_000, CheckState::Paused));
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_ANCHORED").len(), 1, "not anchored again");
            // A real close closes them, even when another soft-close got to the row first.
            mgr.reconcile_from_grpc(&blip as &dyn LdkServerCalls, 100_000.0).await;
            mgr.handle_channel_closed(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), Some(COUNTERPARTY_HEX.into()), None, 0, None);
            assert!(booked(&mgr).unwrap().closed_at.is_some());
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CLOSED").len(), 1);
        }

        #[tokio::test]
        async fn the_books_are_not_checked_until_the_event_inbox_is_attached() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // A tick can run before the event loop attaches the inbox.
            mgr.event_inbox = None;
            user_holds(&fake, 30_000_000);
            stable_channels::audit::enable_test_capture();
            ticks(&mut mgr, &fake, 3).await;
            let events = stable_channels::audit::drain_test_capture();
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 0);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            assert_eq!(booked(&mgr).unwrap().check.checked_at_ms, None);

            mgr.attach_event_inbox(inbox);
            ticks(&mut mgr, &fake, 2).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(count_events(&events, "BOOKED_BALANCE_DISAGREES"), 1);
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").len(), 1);
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused);
        }

        #[tokio::test]
        async fn a_tick_reads_the_totals_once_after_its_channel_reads() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            for anchored in [false, true] {
                fake.stats_calls.store(0, Ordering::SeqCst);
                fake.calls.lock().unwrap().clear();
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!((booked(&mgr).is_some(), fake.stats_calls.load(Ordering::SeqCst)), (anchored, 1));
                let calls = fake.calls.lock().unwrap().clone();
                assert_eq!(calls.last(), Some(&"list_channel_forwarding_stats"), "after every read the tick decides from: {calls:?}");
            }
        }

        #[tokio::test]
        async fn a_payment_to_the_user_still_pending_holds_the_anchor() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            assert!(mgr.send_sync_message(&fake, UID, CHANNEL_ID_HEX, 50.0, 50_000, COUNTERPARTY_HEX).await);
            let sync_id = latest_send_id(&fake);
            ticks(&mut mgr, &fake, 3).await;
            assert!(booked(&mgr).is_none(), "its outcome could book what an anchor already holds");
            outcome(&mut mgr, &fake, &sync_id, Some(1), true).await;
            anchor(&mut mgr, &fake).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
        }

        /// Ticks at `btc_price` with the cooldown cleared, so only the stability rules decide a top-up; the books only log.
        async fn ticks_at(mgr: &mut StableChannelManager, fake: &FakeLdkServer, btc_price: f64, count: usize) {
            for _ in 0..count {
                mgr.stable_channels[0].last_stability_payment = 0;
                mgr.run_tick_plan(fake as &dyn LdkServerCalls, btc_price, TickScope::All).await;
                mgr.run_books_tick(fake as &dyn LdkServerCalls).await;
            }
        }

        #[tokio::test]
        async fn a_lasting_surplus_is_logged_and_paused_on_never_booked() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats of backing, with 40,000 spare; 20,000 sats reach the user with nothing the LSP can attribute them to.
            let surplus = |stats_fail: bool| async move {
                let (mut mgr, fake, inbox) = fixture(10.0).await;
                fake.stats_fail.store(stats_fail, Ordering::SeqCst);
                ticks(&mut mgr, &fake, 2).await;
                user_holds(&fake, 70_000_000);
                ticks(&mut mgr, &fake, 1).await;
                let first = booked(&mgr).map(|books| (books.booked_user_msat, books.check.state));
                ticks(&mut mgr, &fake, 1).await;
                (mgr, fake, inbox, first)
            };
            let (mut mgr, fake, _inbox, first) = surplus(false).await;
            assert_eq!(first, Some((50_000_000, CheckState::Ok)), "one sighting logs nothing");
            let books = booked(&mgr).unwrap();
            assert_eq!(books.booked_user_msat, 50_000_000, "nothing proves what the money is, so none of it is booked");
            assert_eq!((books.check.state, books.check.direction, books.check.gap_kind), (CheckState::Paused, Some(GapDirection::Above), Some(GapKind::Surplus)));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            let mismatches = ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH");
            assert_eq!(mismatches.len(), 1);
            assert_eq!(
                (&mismatches[0]["direction"], &mismatches[0]["gap_msat"], &mismatches[0]["effect"]),
                (&serde_json::json!("above"), &serde_json::json!(20_000_000), &serde_json::json!("log_only"))
            );
            assert_eq!(mismatches[0]["categories"], serde_json::json!(["books_below_live"]));
            // The books move no money: the same run without books leaves the same target, backing, native and sends.
            let (without_books, fake_without, _inbox_without, _) = surplus(true).await;
            assert!(booked(&without_books).is_none());
            assert_eq!(money(&mgr), money(&without_books));
            assert_eq!(fake.sends.lock().unwrap().len(), fake_without.sends.lock().unwrap().len());
            for _ in 0..3 {
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused, "it reads Disagrees until a payment explains it");
            }
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").len(), 1, "logged once however long it lasts");
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH_CLEARED").is_empty());
        }

        #[tokio::test]
        async fn a_surplus_a_waiting_event_could_explain_is_not_logged() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            user_holds(&fake, 70_000_000);
            inbox.save(&[(unrelated_event(), 0)]).unwrap();
            ticks(&mut mgr, &fake, 3).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty(), "the waiting event may book it");
            let id = inbox.oldest().unwrap().unwrap().id;
            inbox.finish(id).unwrap();
            ticks(&mut mgr, &fake, 1).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty(), "a first sighting with nothing pending");
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").len(), 1);
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
        }

        #[tokio::test]
        async fn a_gap_a_pending_pay_back_could_explain_is_watched_and_never_paused() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats of backing.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // A pay-back registered but not applied yet: its sats have left the balance and its booking is to come.
            let settlement_id = "7b1e4d9a2c6f0b3e8d5a1c7f4b2e9d6a3c0f8b5e2d7a4c1f9e6b3d0a8c5f2e7b";
            let payment_id = "c8f2a5d1e7b4c0f6a3d9e2b8c5f1a7d4e0b6c3f9a2d8e5b1c7f4a0d6e3b9c2f5";
            mgr.db.register_inbound_stability_settlement(settlement_id, payment_id, CHANNEL_ID_HEX, 1_250_000, "user_to_lsp", "{}").unwrap();
            user_holds(&fake, 50_000_000 - 1_250_000);
            ticks(&mut mgr, &fake, 3).await;
            let check = booked(&mgr).unwrap().check;
            assert_eq!((check.state, check.direction), (CheckState::Watching, Some(GapDirection::Below)));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            // The pay-back is marked done without booking anything, so nothing explains the gap any more.
            save_test_connection(&mgr).execute("UPDATE inbound_stability_settlements SET state = 'applied'", []).unwrap();
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Watching);
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused);
        }

        #[tokio::test]
        async fn a_gap_while_events_wait_is_watched_and_never_paused() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            user_holds(&fake, 30_000_000);
            inbox.save(&[(unrelated_event(), 0)]).unwrap();
            ticks(&mut mgr, &fake, 3).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Watching);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            let id = inbox.oldest().unwrap().unwrap().id;
            inbox.finish(id).unwrap();
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused);
        }

        /// The LSP's side once a payment of `msat` to the user has left it, before the user's side shows it.
        fn sent_to_the_user(fake: &FakeLdkServer, msat: u64) {
            let mut channels = fake.channels.lock().unwrap();
            channels[0].outbound_capacity_msat -= msat;
            channels[0].next_outbound_htlc_limit_msat = channels[0].outbound_capacity_msat;
        }

        #[tokio::test]
        async fn a_top_up_sent_before_the_upgrade_is_watched_until_the_existing_check_corrects_the_backing() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // An older daemon sent a 1,500-sat top-up the old way, raising backing before the claim, and the LSP's side no longer holds it.
            book_top_up_the_old_way(&mut mgr, 50_000, 51_500);
            sent_to_the_user(&fake, 1_500_000);
            ticks(&mut mgr, &fake, 1).await;
            let check = booked(&mgr).unwrap().check;
            assert_eq!((check.state, check.direction, check.gap_kind), (CheckState::Watching, Some(GapDirection::Below), Some(GapKind::Backing)));
            // The existing check acts on its second sighting, before the books look, so they see the backing it left.
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(mgr.stable_channels[0].backing_sats, 50_000);
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Ok);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        /// The $50 fixture whose books started after 20,000 sats had left with no spend booked: they match the balance, and backing is still 50,000.
        async fn books_below_an_old_backing() -> (StableChannelManager, FakeLdkServer, std::sync::Arc<Inbox>) {
            let (mgr, fake, inbox) = fixture(50.0).await;
            user_holds(&fake, 30_000_000);
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 30_000_000, 100_000, 1, cursor_so_far(), serde_json::json!({})).unwrap());
            (mgr, fake, inbox)
        }

        #[tokio::test]
        async fn a_backing_gap_the_existing_check_corrects_is_never_logged() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = books_below_an_old_backing().await;
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Watching);
            // On its second sighting the existing check takes the 20,000 sats off the backing, and the books then check what it left.
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(mgr.stable_channels[0].backing_sats, 30_000);
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state, books.check.direction), (30_000_000, CheckState::Ok, None));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        /// The node's record of a trade fee the user paid.
        fn fee_arrived(fake: &FakeLdkServer, payment_id: &str, fee_msat: u64) {
            fake.payments.lock().unwrap().push(GrpcPayment {
                payment_id: payment_id.into(),
                amount_msat: Some(fee_msat),
                direction: ldk_server_client::ldk_server_grpc::types::PaymentDirection::Inbound as i32,
                status: PaymentStatus::Succeeded as i32,
                ..Default::default()
            });
        }

        /// The trade fee bookings in the ledger.
        fn fee_bookings(mgr: &StableChannelManager) -> Vec<serde_json::Value> {
            ledger_rows(mgr, "BOOKED_BALANCE_CHANGED").into_iter().filter(|row| row["reason"] == "trade_fee").collect()
        }

        #[tokio::test]
        async fn a_redelivered_trade_event_books_its_fee_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // Three requests, each delivered twice: a $10 sell that is accepted, then one that underpays and one with a malformed trade id, 50 sats each.
            let accepted = "7e0a3d6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a";
            let rejected = "0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e";
            let undecidable = "d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1";
            let fee = expected_trade_fee_msat(50.0, 40.0, 100_000.0).unwrap();
            for (payment_id, paid) in [(accepted, fee), (rejected, 50_000), (undecidable, 50_000)] {
                fee_arrived(&fake, payment_id, paid);
            }
            user_holds(&fake, 50_000_000 - fee - 100_000);
            let requests = [
                (accepted, fee, correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &"a7".repeat(32), 40.0, 100_000.0)),
                (rejected, 50_000, correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &"b7".repeat(32), 30.0, 100_000.0)),
                (undecidable, 50_000, correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, "not-a-trade-id", 30.0, 100_000.0)),
            ];
            for _ in 0..2 {
                for (payment_id, paid, request) in &requests {
                    assert_eq!(mgr.handle_trade_payment(request, Some(payment_id), Some(*paid), &fake, 100_000.0).await, Handled::Done);
                }
            }
            assert_eq!(mgr.db.trade_decision_summary(accepted).unwrap().unwrap().outcome, "accepted");
            assert_eq!(mgr.db.trade_decision_summary(rejected).unwrap().unwrap().outcome, "rejected");
            let evidence: Vec<_> = fee_bookings(&mgr).iter().map(|row| row["evidence"].clone()).collect();
            assert_eq!(evidence, [accepted, rejected, undecidable].map(|id| serde_json::json!(id)), "one booking each");
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - fee - 100_000);
            // The ticks book none of them again.
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(fee_bookings(&mgr).len(), 3);
        }

        #[tokio::test]
        async fn a_channel_inside_the_reserve_never_alarms_that_its_books_have_not_started() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // The same $10 position inside the reserve, whose top-up the node never reports on, so it stays on the way past the wait.
            let mut channel = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 90_000_000, true);
            channel.counterparty_unspendable_punishment_reserve = 10_000;
            channel.inbound_capacity_msat = 0;
            let fake = FakeLdkServer::new(vec![channel]).with_forwarding_stats(totals_so_far());
            let mut mgr = make_manager();
            assert!(mgr.edit_stable_channel(CHANNEL_ID_HEX, Some(10.0), None, &fake as &dyn LdkServerCalls, 100_000.0).await.ok);
            stable_channels::audit::set_audit_ledger((*mgr.db).clone());
            mgr.attach_event_inbox(std::sync::Arc::new(Inbox::in_memory()));
            ticks_at(&mut mgr, &fake, 80_000.0, 62).await;
            assert_eq!(top_up_sats_sent(&fake), [2_500]);
            assert_eq!(mgr.db.stability_top_ups_in_flight().unwrap().len(), 1, "still on the way");
            assert!(booked(&mgr).is_none());
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_NOT_STARTED").is_empty());
        }

        #[tokio::test]
        async fn a_channel_whose_books_never_start_raises_a_daily_alarm() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, inbox) = fixture(50.0).await;
            stable_channels::audit::set_audit_ledger((*mgr.db).clone());
            // An event the inbox never lets go of keeps the books from starting.
            inbox.save(&[(unrelated_event(), 0)]).unwrap();
            ticks(&mut mgr, &fake, 59).await;
            assert!(booked(&mgr).is_none());
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_NOT_STARTED").is_empty());
            ticks(&mut mgr, &fake, 2).await;
            let alarms = ledger_rows(&mgr, "BOOKED_BALANCE_NOT_STARTED");
            assert_eq!(alarms.len(), 1, "one a day");
            assert_eq!((&alarms[0]["blocking"], &alarms[0]["ticks_waiting"]), (&serde_json::json!(["events_waiting"]), &serde_json::json!(60)));
            let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
            assert_eq!(alarms[0]["dedup_key"], format!("lsp:books-not-started:{UID}:{day}"));
        }

        #[tokio::test]
        async fn a_splice_still_to_be_booked_is_not_taken_for_a_surplus() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // The user's 50,000-sat splice-in locked while the daemon was away, and a 5,000-sat payment to them the node does not report is still in flight, so the listing looks short.
            spliced(&fake, 150_000, 100_000_000, "a3f6c9e2b5d8a1f4c7e0b3d6a9f2c5e8b1d4a7f0c3e6b9d2a5f8c1e4b7d0a3f6");
            sent_to_the_user(&fake, 5_000_000);
            ticks(&mut mgr, &fake, 3).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!((changes.len(), &changes[0]["reason"]), (1, &serde_json::json!("splice")), "the splice is not a receipt");
            // The payment lands, the listing adds up, and nothing more is booked.
            fake.channels.lock().unwrap()[0].outbound_capacity_msat += 5_000_000;
            ticks(&mut mgr, &fake, 2).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!(changes.len(), 1);
            assert_eq!((&changes[0]["reason"], &changes[0]["delta_msat"]), (&serde_json::json!("splice"), &serde_json::json!(50_000_000)));
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state, books.check.direction), (100_000_000, CheckState::Ok, None));
        }

        #[tokio::test]
        async fn a_pay_back_pending_past_the_hour_no_longer_explains_a_gap() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            let settlement_id = "1d4a7c0f3e6b9d2a5c8f1e4b7d0a3c6f9e2b5d8a1c4f7e0b3d6a9c2f5e8b1d4a";
            let payment_id = "6b9e2d5a8c1f4b7e0d3a6c9f2e5b8d1a4c7f0e3b6d9a2c5f8e1b4d7a0c3f6e9b";
            mgr.db.register_inbound_stability_settlement(settlement_id, payment_id, CHANNEL_ID_HEX, 1_250_000, "user_to_lsp", "{}").unwrap();
            save_test_connection(&mgr)
                .execute("UPDATE inbound_stability_settlements SET created_at = ?1", [StableChannelManager::unix_time_secs() - 7_200])
                .unwrap();
            user_holds(&fake, 50_000_000 - 1_250_000);
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused);
        }

        #[tokio::test]
        async fn books_the_pass_cannot_check_raise_the_daily_alarm_with_what_stops_it() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for blocking in ["stats_unavailable", "inbox_unreadable"] {
                let (mut mgr, fake, inbox) = fixture(50.0).await;
                stable_channels::audit::set_audit_ledger((*mgr.db).clone());
                // LDK's forwarding totals, or the event inbox, can never be read, so the books can never start.
                if blocking == "stats_unavailable" {
                    fake.stats_fail.store(true, Ordering::SeqCst);
                } else {
                    inbox.lock_for_test().execute_batch("DROP TABLE events;").unwrap();
                }
                ticks(&mut mgr, &fake, 59).await;
                assert!(booked(&mgr).is_none());
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_NOT_STARTED").is_empty(), "{blocking}");
                ticks(&mut mgr, &fake, 2).await;
                let alarms = ledger_rows(&mgr, "BOOKED_BALANCE_NOT_STARTED");
                assert_eq!(alarms.len(), 1, "one a day: {blocking}");
                assert_eq!((&alarms[0]["blocking"], &alarms[0]["ticks_waiting"]), (&serde_json::json!([blocking]), &serde_json::json!(60)));
            }
        }

        #[tokio::test]
        async fn the_existing_deduction_is_unchanged_by_booking() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // A forward LDK leaves out of its totals is deducted exactly like a counted one; only the booking differs.
            for counted_by_ldk in [true, false] {
                let (mut mgr, fake) = seed_forwarded_fixture().await;
                *fake.channels.lock().unwrap() = vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 95_000_000, true)];
                mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 50_000_000, 100_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap();
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 45_000_000, 1, 0, 0)];
                mgr.handle_payment_forwarded(
                    USER_CHANNEL_ID_DECIMAL.to_string(), Some("next-ucid-1".to_string()), "prev-chan-1".to_string(), "next-chan-1".to_string(),
                    "prev-node-1".to_string(), "next-node-1".to_string(), 45_000_000, Some(0), None, counted_by_ldk, &fake as &dyn LdkServerCalls, 100_000.0,
                ).await;
                assert!((mgr.stable_channels[0].expected_usd.0 - 5.0).abs() < 0.01, "counted {counted_by_ldk}");
                assert_eq!(mgr.stable_channels[0].backing_sats, 5_000, "counted {counted_by_ldk}");
                assert_eq!(mgr.stable_channels[0].native_sats, 0, "counted {counted_by_ldk}");
                let booked_user_msat = if counted_by_ldk { 50_000_000 - 45_000_000 } else { 50_000_000 };
                assert_eq!(booked(&mgr).unwrap().booked_user_msat, booked_user_msat, "counted {counted_by_ldk}");
            }
        }

        #[tokio::test]
        async fn a_lasting_gap_is_logged_as_a_pause_that_did_not_happen() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (with_books, figures) = lasting_gap(false).await;
            let mismatches = ledger_rows(&with_books, "BOOKED_BALANCE_MISMATCH");
            assert_eq!(mismatches.len(), 1);
            assert_eq!(mismatches[0]["effect"], "log_only");
            assert_eq!(mismatches[0]["direction"], "below");
            assert_eq!(mismatches[0]["gap_msat"], 20_000_000);
            assert_eq!(booked(&with_books).unwrap().check.state, CheckState::Paused);

            let (without_books, figures_without) = lasting_gap(true).await;
            assert!(booked(&without_books).is_none());
            assert_eq!(figures, figures_without, "the books pass changes no money");
            assert_eq!(figures.1, (30.0, 30_000, 0), "the existing balance check deducted the gap in both runs");
            assert_eq!(figures.2, 1, "and published it with one SYNC");
        }

        #[tokio::test]
        async fn a_pay_back_that_cannot_be_booked_is_still_applied() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = anchored_at_par().await;
            save_test_connection(&mgr)
                .execute_batch("CREATE TRIGGER refuse_book_changes BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'BOOKED_BALANCE_CHANGED' BEGIN SELECT RAISE(ABORT, 'refused'); END;")
                .unwrap();
            let settlement_id = "0a436061da607ba76c07edd4b381b7f6860a1feb829a493984dbc0bfb7b80d42";
            stable_channels::audit::enable_test_capture();
            mgr.handle_payment_received(
                vec![signed_pay_back(settlement_id, CHANNEL_ID_HEX, 909_000)],
                Some("d30a55c48e255c5510f06c5721522c64fbbcdf0fad16317a32b84088aa36ae18".to_owned()), Some(909_000), &user_paid_lsp(909), 110_000.0,
            ).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();

            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("applied"));
            assert_eq!(mgr.stable_channels[0].backing_sats, 9_091);
            assert_eq!(count_events(&events, "STABILITY_PAYMENT_V1_APPLIED"), 1);
            let failed: Vec<_> = events.iter().filter(|(name, data)| name == "DB_WRITE_FAILED" && data["op"] == "book").collect();
            assert_eq!(failed.len(), 1);
            assert_eq!((&failed[0].1["context"], &failed[0].1["user_channel_id"]), (&serde_json::json!("books"), &serde_json::json!(USER_CHANNEL_ID_DECIMAL)));
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
        }

        #[tokio::test]
        async fn a_forward_lists_the_channels_for_the_spend_check_before_the_books_read_totals() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
            user_holds(&fake, 50_000_000 - 10_500);
            fake.calls.lock().unwrap().clear();
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, Some(OTHER_USER_CHANNEL_ID_DECIMAL), ROUTING_CHANNEL_HEX, 10_000, 500).await;
            let calls = fake.calls.lock().unwrap().clone();
            let first = |name: &str| calls.iter().position(|call| *call == name);
            let (listed, read_totals) = (first("list_channels"), first("get_channel_forwarding_stats"));
            assert!(listed.is_some() && read_totals.is_some(), "{calls:?}");
            assert!(listed < read_totals, "the spend check reads the balance before the books read LDK's totals: {calls:?}");
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500);
        }

        #[tokio::test]
        async fn a_user_splice_out_inside_a_hand_made_notes_window_is_the_users() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // The operator noted a splice-in by hand on the current funding, and the user's own splice-out locks first.
            let now = StableChannelManager::unix_time_secs();
            mgr.db.note_manual_splice_unless(USER_CHANNEL_ID_DECIMAL, &format!("{FUNDING_TXID}:0"), now, |_| false).unwrap();
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
            assert_eq!((&changes[0]["delta_msat"], &changes[0]["made_by"]), (&serde_json::json!(-20_000_000), &serde_json::json!("user")));
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 30_000_000);
        }

        #[tokio::test]
        async fn a_top_up_is_sent_while_the_books_disagree() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $50 backed by all of the user's 50,000 sats, on books that hold 10,000 sats more than the balance.
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 60_000_000, 100_000, 1, cursor_so_far(), serde_json::json!({})).unwrap());
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused);
            // The price falls to $80k: the stable part is worth $40, so main's rules send the 12,500 sats it lacks.
            ticks_at(&mut mgr, &fake, 80_000.0, 2).await;
            assert_eq!(top_up_sats_sent(&fake), [12_500]);
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused, "the books only log");
        }

        #[tokio::test]
        async fn a_trade_is_decided_as_on_main_while_the_books_disagree() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $50 backed by all of the user's 50,000 sats, on books that hold 10,000 sats more than the balance.
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 60_000_000, 100_000, 1, cursor_so_far(), serde_json::json!({})).unwrap());
            ticks(&mut mgr, &fake, 2).await;
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused);
            // A $10 sell is paid for and accepted.
            let payment_id = "7e0a3d6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a";
            let fee = expected_trade_fee_msat(50.0, 40.0, 100_000.0).unwrap();
            fee_arrived(&fake, payment_id, fee);
            user_holds(&fake, 50_000_000 - fee);
            let request = correlated_trade_envelope(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, &"a7".repeat(32), 40.0, 100_000.0);
            assert_eq!(mgr.handle_trade_payment(&request, Some(payment_id), Some(fee), &fake, 100_000.0).await, Handled::Done);
            assert_eq!(mgr.db.trade_decision_summary(payment_id).unwrap().unwrap().outcome, "accepted");
            assert_eq!((mgr.stable_channels[0].expected_usd.0, mgr.stable_channels[0].backing_sats), (40.0, 40_000));
            assert_eq!(fee_bookings(&mgr).len(), 1, "its fee is booked");
            assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused, "the books only log");
        }

        #[tokio::test]
        async fn a_claim_whose_booking_fails_is_still_claimed() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            let (expected_usd, backing_sats, native_sats) = (mgr.stable_channels[0].expected_usd.0, mgr.stable_channels[0].backing_sats, mgr.stable_channels[0].native_sats);
            assert!(mgr.db.record_stability_top_up_in_flight("top-up-to-the-user", USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, 2_500, expected_usd, backing_sats, native_sats, 2_500_000, "lsp_to_user", COUNTERPARTY_HEX).unwrap());
            let _refusing = refuse_book_changes(&mgr);
            stable_channels::audit::enable_test_capture();
            outcome(&mut mgr, &fake, "top-up-to-the-user", Some(2_500_000), true).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            // The claim lands as on main: the top-up is settled and backing takes it.
            assert!(mgr.db.stability_top_ups_in_flight().unwrap().is_empty());
            assert_eq!(mgr.db.load_channel(USER_CHANNEL_ID_DECIMAL).unwrap().unwrap().backing_sats, backing_sats + 2_500);
            let skipped: Vec<_> = events.iter().filter(|(name, data)| name == "DB_WRITE_FAILED" && data["books_skipped"] == true).collect();
            assert_eq!((skipped.len(), &skipped[0].1["op"]), (1, &serde_json::json!("book_claimed_top_up")));
            assert!(skipped[0].1["dedup_key"].as_str().is_some_and(|key| key.starts_with(&format!("lsp:books-db:book_claimed_top_up:{USER_CHANNEL_ID_DECIMAL}:"))), "one record a day");
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000, "only the booking is undone");
        }

        #[tokio::test]
        async fn a_close_whose_books_cannot_close_still_closes() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            save_test_connection(&mgr)
                .execute_batch("CREATE TRIGGER refuse_books_close BEFORE INSERT ON ledger_events WHEN NEW.event_type = 'BOOKED_BALANCE_CLOSED' BEGIN SELECT RAISE(ABORT, 'refused'); END;")
                .unwrap();
            stable_channels::audit::enable_test_capture();
            mgr.handle_channel_closed(CHANNEL_ID_HEX.into(), USER_CHANNEL_ID_DECIMAL.into(), Some(COUNTERPARTY_HEX.into()), None, 0, None);
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            // The channel closes as on main; only its books stay open.
            assert!(mgr.stable_channels.is_empty());
            assert!(mgr.db.load_all_channels().unwrap().is_empty(), "the channel row is closed");
            assert_eq!(count_events(&events, "CHANNEL_CLOSED"), 1);
            let skipped: Vec<_> = events.iter().filter(|(name, data)| name == "DB_WRITE_FAILED" && data["books_skipped"] == true).collect();
            assert_eq!((skipped.len(), &skipped[0].1["op"]), (1, &serde_json::json!("close_booked_balance")));
            assert!(skipped[0].1["dedup_key"].as_str().is_some_and(|key| key.starts_with(&format!("lsp:books-db:close_booked_balance:{USER_CHANNEL_ID_DECIMAL}:"))), "one record a day");
            assert_eq!(booked(&mgr).unwrap().closed_at, None);
        }

        #[tokio::test]
        async fn a_forward_whose_books_cannot_be_written_is_still_deducted_from_live() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake) = seed_forwarded_fixture().await;
            *fake.channels.lock().unwrap() = vec![make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 95_000_000, true)];
            mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 50_000_000, 100_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap();
            *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 45_000_000, 1, 0, 0)];
            let _refusing = refuse_book_changes(&mgr);
            stable_channels::audit::enable_test_capture();
            mgr.handle_payment_forwarded(
                USER_CHANNEL_ID_DECIMAL.to_string(), Some("next-ucid-1".to_string()), "prev-chan-1".to_string(), "next-chan-1".to_string(),
                "prev-node-1".to_string(), "next-node-1".to_string(), 45_000_000, Some(0), None, true, &fake as &dyn LdkServerCalls, 100_000.0,
            ).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            // Main's deduction from the live balance runs as before.
            assert!((mgr.stable_channels[0].expected_usd.0 - 5.0).abs() < 0.01);
            assert_eq!(mgr.stable_channels[0].backing_sats, 5_000);
            let failed: Vec<_> = events.iter().filter(|(name, data)| name == "DB_WRITE_FAILED" && data["op"] == "book").collect();
            assert_eq!((failed.len(), &failed[0].1["context"]), (1, &serde_json::json!("books")));
            assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000);
        }

        #[tokio::test]
        async fn the_tick_decides_and_sends_before_the_books_read_and_a_slow_or_failing_read_changes_nothing() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            tokio::time::pause();
            for books_read in ["slow", "failing"] {
                // $50 backed by all of the user's 50,000 sats; at $80k main's rules send the 12,500 sats the stable part lacks.
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                stable_channels::audit::set_audit_ledger((*mgr.db).clone());
                anchor(&mut mgr, &fake).await;
                match books_read {
                    "slow" => *fake.stats_delay.lock().unwrap() = Some(std::time::Duration::from_secs(3_600)),
                    _ => fake.stats_fail.store(true, Ordering::SeqCst),
                }
                for _ in 0..2 {
                    fake.calls.lock().unwrap().clear();
                    let started = tokio::time::Instant::now();
                    ticks_at(&mut mgr, &fake, 80_000.0, 1).await;
                    assert!(started.elapsed() < crate::books::BOOKS_READ_BUDGET * 2, "{books_read}: the read is cut off at the budget, not after {:?}", started.elapsed());
                    let calls = fake.calls.lock().unwrap().clone();
                    assert_eq!(calls.last(), Some(&"list_channel_forwarding_stats"), "{books_read}: the books read comes after every read and send of the tick: {calls:?}");
                }
                assert_eq!(top_up_sats_sent(&fake), [12_500], "{books_read}");
                let unread: Vec<_> = ledger_rows(&mgr, "LDK_CALL_FAILED").into_iter().filter(|row| row["context"] == "books").collect();
                assert_eq!(unread.len(), 1, "{books_read}: logged and skipped");
            }
        }

        #[tokio::test]
        async fn a_splice_lock_reads_for_the_books_after_its_reconcile_and_only_for_open_books() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for anchored in [false, true] {
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                if anchored {
                    anchor(&mut mgr, &fake).await;
                }
                // The user takes 20,000 sats of their stable 50,000 out, so the reconcile cuts the target and sends a SYNC.
                spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
                fake.calls.lock().unwrap().clear();
                splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
                assert!((mgr.stable_channels[0].expected_usd.0 - 30.0).abs() < 1e-6, "anchored={anchored}");
                let calls = fake.calls.lock().unwrap().clone();
                let at = |name: &str| calls.iter().position(|call| *call == name);
                if anchored {
                    assert!(at("spontaneous_send").is_some() && at("spontaneous_send") < at("get_channel_forwarding_stats"), "{calls:?}");
                    assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1);
                } else {
                    assert_eq!((at("get_channel_forwarding_stats"), at("get_balances")), (None, None), "{calls:?}");
                }
            }
        }

        #[tokio::test]
        async fn an_expired_signed_pay_back_without_books_asks_the_node_nothing() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = manager_at_par_for_signed_stability().await;
            let settlement_id = "5d1a8e4b7c0f3a6d9e2b5c8f1a4d7e0b3c6f9a2d5e8b1c4f7a0d3e6b9c2f5a8d";
            let fake = user_paid_lsp(909);
            let record = expired_signed_pay_back(settlement_id, 909_000);
            mgr.handle_payment_received(vec![record], Some("8e1b4d7a0c3f6e9b2d5a8c1f4e7b0d3a6c9f2e5b8d1a4c7f0e3b6d9a2c5f8e1b".to_owned()), Some(909_000), &fake, 110_000.0).await;
            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("invalid"), "refused as on main");
            assert!(fake.verify_calls.lock().unwrap().is_empty());
            assert!(!fake.calls.lock().unwrap().contains(&"list_channels"));
        }

        #[tokio::test]
        async fn a_forward_reads_totals_only_for_open_books_and_within_the_budget() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            tokio::time::pause();
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, None, ROUTING_CHANNEL_HEX, 10_000, 500).await;
            assert!(!fake.calls.lock().unwrap().contains(&"get_channel_forwarding_stats"), "no books, no read");
            user_holds(&fake, 50_000_000);
            anchor(&mut mgr, &fake).await;
            *fake.stats_delay.lock().unwrap() = Some(std::time::Duration::from_secs(3_600));
            let started = tokio::time::Instant::now();
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, None, ROUTING_CHANNEL_HEX, 10_000, 500).await;
            assert!(started.elapsed() < crate::books::BOOKS_READ_BUDGET * 2, "the read is cut off at the budget, not after {:?}", started.elapsed());
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty(), "left to the catch-up");
        }

        /// A books read that hangs past its budget, as on a node that stopped answering.
        async fn a_books_read_runs_out(mgr: &StableChannelManager) {
            let reads = &mgr.books_reads;
            assert!(reads.within(reads.deadline(), std::future::pending::<Result<(), LdkServerError>>()).await.is_err());
        }

        #[tokio::test]
        async fn a_hanging_books_read_costs_one_budget_and_forwards_read_again_after_a_good_tick_read() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            tokio::time::pause();
            // $10 on 10,000 sats, so the forwards leave the backing whole.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // Three forwards of 10,000 msat out of the user, each with a 500 msat fee, while LDK's stats calls hang.
            *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000 + 31_500, 6, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_342_650 + 30_000, 6)];
            user_holds(&fake, 50_000_000 - 31_500);
            *fake.stats_delay.lock().unwrap() = Some(std::time::Duration::from_secs(3_600));
            fake.calls.lock().unwrap().clear();
            let asked = |fake: &FakeLdkServer| fake.calls.lock().unwrap().iter().filter(|call| **call == "get_channel_forwarding_stats").count();
            let started = tokio::time::Instant::now();
            for _ in 0..3 {
                forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, None, ROUTING_CHANNEL_HEX, 10_000, 500).await;
            }
            assert!(started.elapsed() < crate::books::BOOKS_READ_BUDGET * 2, "one budget, not one a forward: {:?}", started.elapsed());
            assert_eq!(asked(&fake), 1);
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            // A tick whose read succeeds books the three from the totals, and the next forward reads again.
            *fake.stats_delay.lock().unwrap() = None;
            ticks(&mut mgr, &fake, 1).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (50_000_000 - 31_500, CheckState::Ok));
            forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, None, ROUTING_CHANNEL_HEX, 10_000, 500).await;
            assert_eq!(asked(&fake), 2);
        }

        #[tokio::test]
        async fn a_counted_forward_its_event_could_not_book_is_caught_up_by_the_next_tick() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for failure in ["totals_unreadable", "write_refused"] {
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
                user_holds(&fake, 50_000_000 - 10_500);
                let conn = save_test_connection(&mgr);
                match failure {
                    "totals_unreadable" => fake.stats_fail.store(true, Ordering::SeqCst),
                    _ => drop(refuse_book_changes(&mgr)),
                }
                forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, None, ROUTING_CHANNEL_HEX, 10_400, 100).await;
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty(), "{failure}");
                fake.stats_fail.store(false, Ordering::SeqCst);
                conn.execute_batch("DROP TRIGGER IF EXISTS refuse_book_changes").unwrap();
                ticks(&mut mgr, &fake, 1).await;
                let changes = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED");
                assert_eq!(changes.iter().map(|change| (change["reason"].clone(), change["delta_msat"].clone())).collect::<Vec<_>>(), vec![(serde_json::json!("forward_catch_up"), serde_json::json!(-10_500))], "{failure}");
                assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500, "{failure}");
            }
        }

        #[tokio::test]
        async fn a_splice_whose_books_write_failed_is_booked_by_the_tick() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            let refusing = refuse_book_changes(&mgr);
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            refusing.execute_batch("DROP TRIGGER refuse_book_changes").unwrap();
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("splice"), serde_json::json!(format!("{SPLICE_OUT_TXID}:1")), serde_json::json!(-20_000_000))]);
        }

        #[tokio::test]
        async fn after_a_books_read_runs_out_a_splice_lock_asks_nothing_and_the_tick_books_it() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            tokio::time::pause();
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            a_books_read_runs_out(&mgr).await;
            spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
            fake.calls.lock().unwrap().clear();
            splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
            assert!((mgr.stable_channels[0].expected_usd.0 - 30.0).abs() < 1e-6, "the existing splice-out deduction is unchanged");
            let calls = fake.calls.lock().unwrap().clone();
            assert!(!calls.contains(&"get_channel_forwarding_stats") && !calls.contains(&"get_balances"), "{calls:?}");
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty());
            ticks(&mut mgr, &fake, 1).await;
            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("splice"), serde_json::json!(format!("{SPLICE_OUT_TXID}:1")), serde_json::json!(-20_000_000))]);
        }

        #[tokio::test]
        async fn a_splice_lock_is_not_weighed_on_part_of_the_pay_backs_still_to_be_applied() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for pending in [crate::books::PAY_BACKS_TO_APPLY_LIMIT, crate::books::PAY_BACKS_TO_APPLY_LIMIT + 1] {
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                // Pay-backs on another channel wait to be applied; past the limit the books cannot add them all up.
                let settlement_ids: Vec<String> = (0..pending).map(|n| format!("{n:064x}")).collect();
                for (n, settlement_id) in settlement_ids.iter().enumerate() {
                    mgr.db.register_inbound_stability_settlement(settlement_id, &format!("pay-back-{n}"), ROUTING_CHANNEL_HEX, 1_000, "user_to_lsp", "signed-envelope").unwrap();
                }
                spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
                fake.calls.lock().unwrap().clear();
                splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
                assert!((mgr.stable_channels[0].expected_usd.0 - 30.0).abs() < 1e-6, "the existing splice-out deduction is unchanged");
                let weighed = fake.calls.lock().unwrap().contains(&"get_channel_forwarding_stats");
                assert_eq!((weighed, booked_as(&mgr).len()), if pending > crate::books::PAY_BACKS_TO_APPLY_LIMIT { (false, 0) } else { (true, 1) }, "{pending} waiting");
                // Once they are done, the tick books a splice the lock left from the listing.
                for settlement_id in &settlement_ids {
                    mgr.db.finish_inbound_stability_settlement(settlement_id, "invalid", Some("signature")).unwrap();
                }
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(booked_as(&mgr), vec![(serde_json::json!("splice"), serde_json::json!(format!("{SPLICE_OUT_TXID}:1")), serde_json::json!(-20_000_000))], "{pending} waiting");
            }
        }

        #[tokio::test]
        async fn after_a_books_read_runs_out_an_expired_signed_pay_back_asks_nothing_and_the_check_logs_its_gap() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            tokio::time::pause();
            let mut mgr = anchored_at_par().await;
            mgr.attach_event_inbox(std::sync::Arc::new(Inbox::in_memory()));
            a_books_read_runs_out(&mgr).await;
            let settlement_id = "9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d8a1c4f7b0e3d6a9c2f";
            let payment_id = "2e5d8a1c4f7b0e3d6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d3c6f9b2e5d";
            let fake = user_paid_lsp(909).with_forwarding_stats(vec![]);
            stable_channels::audit::enable_test_capture();
            mgr.handle_payment_received(vec![expired_signed_pay_back(settlement_id, 909_000)], Some(payment_id.to_owned()), Some(909_000), &fake, 110_000.0).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("invalid"), "refused as on main");
            let calls = fake.calls.lock().unwrap().clone();
            assert!(!calls.contains(&"list_channels") && fake.verify_calls.lock().unwrap().is_empty(), "{calls:?}");
            assert!(booked_as(&mgr).is_empty());
            assert_eq!(skipped(&events), [(serde_json::json!("pay_back"), serde_json::json!("books_read_ran_out"))]);
            // Nothing books it later, so the check logs the gap it leaves and moves nothing.
            ticks(&mut mgr, &fake, 3).await;
            assert!(booked_as(&mgr).is_empty());
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (50_000_000, CheckState::Paused));
            let mismatches: Vec<_> = ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").iter().map(|row| (row["direction"].clone(), row["effect"].clone())).collect();
            assert_eq!(mismatches, [(serde_json::json!("below"), serde_json::json!("log_only"))]);
        }

        #[tokio::test]
        async fn a_signed_pay_back_whose_signature_check_failed_is_booked_when_it_is_handled_again() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (settlement_id, payment_id) = ("e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7", "b9e2a5d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2");
            let fake = user_paid_lsp(909).with_forwarding_stats(vec![]);
            let mut mgr = anchored_at_par().await;
            *fake.verify_failure.lock().unwrap() = Some(LdkServerErrorCode::InternalServerError);
            mgr.handle_payment_received(vec![signed_pay_back(settlement_id, CHANNEL_ID_HEX, 909_000)], Some(payment_id.to_owned()), Some(909_000), &fake, 110_000.0).await;
            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("pending"), "left for main's retry");
            assert!(booked_as(&mgr).is_empty());
            *fake.verify_failure.lock().unwrap() = None;
            ticks_at(&mut mgr, &fake, 110_000.0, 1).await;
            assert_eq!(settlement_state(&mgr, settlement_id).as_deref(), Some("applied"));
            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("signed_pay_back"), serde_json::json!(payment_id), serde_json::json!(-909_000))]);
        }

        #[tokio::test]
        async fn an_inferred_pay_back_is_booked_even_when_its_channel_row_cannot_be_saved() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let payment_id = "a5d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8";
            let mut mgr = anchored_at_par().await;
            save_test_connection(&mgr).execute_batch("CREATE TRIGGER refuse_channel_save BEFORE UPDATE ON channels BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
            mgr.handle_payment_received(vec![stability_marker()], Some(payment_id.to_owned()), Some(909_000), &user_paid_lsp(909), 110_000.0).await;
            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("inferred_pay_back"), serde_json::json!(payment_id), serde_json::json!(-909_000))], "the money arrived");
        }

        /// The books changes `events` record as skipped, as (context, reason).
        fn skipped(events: &[(String, serde_json::Value)]) -> Vec<(serde_json::Value, serde_json::Value)> {
            events.iter().filter(|(name, _)| name == "BOOKED_BALANCE_SKIPPED").map(|(_, data)| (data["context"].clone(), data["reason"].clone())).collect()
        }

        #[tokio::test]
        async fn an_expired_signed_pay_back_on_a_channel_ldk_does_not_list_is_recorded_as_skipped() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut mgr = anchored_at_par().await;
            let (settlement_id, payment_id) = ("3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e6a", "6c9f2b5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f");
            stable_channels::audit::enable_test_capture();
            mgr.handle_payment_received(vec![expired_signed_pay_back(settlement_id, 909_000)], Some(payment_id.to_owned()), Some(909_000), &FakeLdkServer::new(vec![]), 110_000.0).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert!(booked_as(&mgr).is_empty());
            assert_eq!(skipped(&events), [(serde_json::json!("pay_back"), serde_json::json!("channel_not_listed"))]);
        }

        #[tokio::test]
        async fn a_trade_fee_without_a_valid_payment_id_or_an_amount_is_recorded_as_skipped() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for (payment_id, with_amount, reason) in [("not-a-payment-id", true, "payment_id_invalid"), ("5e8a1d4c7f0b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f2b5e8a", false, "amount_unknown")] {
                let mut mgr = make_manager();
                let (fake, request, fee) = trade_request(&mut mgr);
                assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 299_900_000, 300_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap());
                stable_channels::audit::enable_test_capture();
                mgr.handle_trade_payment(&request, Some(payment_id), with_amount.then_some(fee), &fake, 100_000.0).await;
                let events = stable_channels::audit::drain_test_capture();
                stable_channels::audit::disable_test_capture();
                assert!(booked_as(&mgr).is_empty(), "{reason}");
                assert_eq!(skipped(&events), [(serde_json::json!("trade_fee"), serde_json::json!(reason))]);
            }
        }

        #[tokio::test]
        async fn a_books_pass_held_back_by_an_unsaved_splice_is_recorded_as_skipped() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            mgr.books_due = true;
            mgr.pending_splices.insert(UID, None);
            fake.calls.lock().unwrap().clear();
            stable_channels::audit::enable_test_capture();
            mgr.run_books_tick(&fake as &dyn LdkServerCalls).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(skipped(&events), [(serde_json::json!("books_pass"), serde_json::json!("splice_unsaved"))]);
            assert!(fake.calls.lock().unwrap().as_slice() == ["list_channels"] && !mgr.books_due, "left to the next tick once the peer counts are kept");
        }

        /// The books' failed reads in the ledger: each read and its key.
        fn books_read_failures(mgr: &StableChannelManager) -> Vec<(serde_json::Value, serde_json::Value)> {
            ["LDK_CALL_FAILED", "DB_READ_FAILED"]
                .into_iter()
                .flat_map(|event_type| ledger_rows(mgr, event_type))
                .filter(|row| row["context"] == "books")
                .map(|row| (row["op"].clone(), row["dedup_key"].clone()))
                .collect()
        }

        #[tokio::test]
        async fn each_books_pass_input_that_cannot_be_read_is_recorded_once_a_day() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            stable_channels::audit::set_audit_ledger((*mgr.db).clone());
            fake.balances_fail.store(true, Ordering::SeqCst);
            save_test_connection(&mgr).execute_batch("DROP TABLE settlement_payments; DROP TABLE inbound_stability_settlements;").unwrap();
            for _ in 0..2 {
                mgr.books_due = true;
                mgr.run_books_tick(&fake as &dyn LdkServerCalls).await;
            }
            let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
            let db_read = |op: &str| (serde_json::json!(op), serde_json::json!(format!("lsp:books-db:{op}:{day}")));
            let skips: Vec<_> = ledger_rows(&mgr, "BOOKED_BALANCE_SKIPPED").iter().map(|row| (row["context"].clone(), row["reason"].clone(), row["dedup_key"].clone())).collect();
            assert_eq!(skips, [(serde_json::json!("books_pass"), serde_json::json!("balances_unread"), serde_json::json!(format!("lsp:books-skipped:books_pass:balances_unread:node:{day}")))]);
            assert_eq!(
                books_read_failures(&mgr),
                vec![
                    db_read("stability_top_ups_in_flight"),
                    db_read("pending_inbound_stability_settlements"),
                    db_read("channels_awaiting_lsp_payment"),
                    db_read("channels_with_inbound_stability_settlements_since"),
                    db_read("legacy_stability_payments_pending"),
                ]
            );
        }

        #[tokio::test]
        async fn more_pay_backs_to_apply_than_the_books_add_up_are_recorded_as_skipped() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            let conn = save_test_connection(&mgr);
            for n in 0..=crate::books::PAY_BACKS_TO_APPLY_LIMIT {
                conn.execute(
                    "INSERT INTO inbound_stability_settlements (settlement_id, payment_id, channel_id, amount_msat, direction, envelope) VALUES (?1, ?2, ?3, 1000, 'user_to_lsp', '{}')",
                    rusqlite::params![format!("{n:064x}"), format!("{:064x}", n + 1000), CHANNEL_ID_HEX],
                )
                .unwrap();
            }
            mgr.books_due = true;
            stable_channels::audit::enable_test_capture();
            mgr.run_books_tick(&fake as &dyn LdkServerCalls).await;
            let events = stable_channels::audit::drain_test_capture();
            stable_channels::audit::disable_test_capture();
            assert_eq!(skipped(&events), [(serde_json::json!("pay_backs_to_apply"), serde_json::json!("over_limit"))]);
        }

        #[tokio::test]
        async fn a_splice_lock_that_cannot_weigh_its_change_records_why_once_a_day() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let day = StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
            for failure in ["inbox_unavailable", "events_backlog", "pay_backs", "stats", "balances_unread"] {
                let (mut mgr, fake, inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                stable_channels::audit::set_audit_ledger((*mgr.db).clone());
                match failure {
                    "inbox_unavailable" => mgr.event_inbox = None,
                    "events_backlog" => inbox.save(&vec![(unrelated_event(), 0); crate::books::BOOKS_INBOX_ROWS_LIMIT + 1]).unwrap(),
                    "pay_backs" => save_test_connection(&mgr).execute_batch("DROP TABLE inbound_stability_settlements;").unwrap(),
                    "stats" => fake.stats_fail.store(true, Ordering::SeqCst),
                    _ => fake.balances_fail.store(true, Ordering::SeqCst),
                }
                // A 20,000-sat splice-out no record names, its lock heard twice.
                spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
                for _ in 0..2 {
                    splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
                }
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty(), "{failure}: left to the books pass");
                let skips: Vec<_> = ledger_rows(&mgr, "BOOKED_BALANCE_SKIPPED").iter().map(|row| (row["context"].clone(), row["reason"].clone())).collect();
                let reads = books_read_failures(&mgr);
                let read = |op: &str, key: String| vec![(serde_json::json!(op), serde_json::json!(key))];
                let (expected_skips, expected_reads) = match failure {
                    "pay_backs" => (vec![], read("pending_inbound_stability_settlements", format!("lsp:books-db:pending_inbound_stability_settlements:{day}"))),
                    "stats" => (vec![], read("get_channel_forwarding_stats", format!("lsp:books-splice-stats:{day}"))),
                    _ => (vec![(serde_json::json!("splice_weighing"), serde_json::json!(failure))], vec![]),
                };
                assert_eq!((skips, reads), (expected_skips, expected_reads), "{failure}");
            }
        }

        #[tokio::test]
        async fn the_books_read_the_inbox_off_the_runtime_worker() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            for at_lock in [true, false] {
                let (mut mgr, fake, inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                if at_lock {
                    spliced(&fake, 80_000, 30_000_000, SPLICE_OUT_TXID);
                } else {
                    mgr.books_due = true;
                }
                // A save holds the inbox for a moment while the books read it.
                let (held_tx, held_rx) = std::sync::mpsc::channel();
                let (released_tx, released_rx) = std::sync::mpsc::channel();
                let holder = std::thread::spawn({
                    let inbox = std::sync::Arc::clone(&inbox);
                    move || {
                        let _saving = inbox.lock_for_test();
                        held_tx.send(()).unwrap();
                        std::thread::sleep(std::time::Duration::from_millis(300));
                        released_tx.send(std::time::Instant::now()).unwrap();
                    }
                });
                held_rx.recv().unwrap();
                let other = tokio::spawn(async { std::time::Instant::now() });
                if at_lock {
                    splice_locked(&mut mgr, &fake, &format!("{SPLICE_OUT_TXID}:1")).await;
                } else {
                    mgr.run_books_tick(&fake as &dyn LdkServerCalls).await;
                }
                let other_ran_at = other.await.unwrap();
                let released_at = released_rx.recv().unwrap();
                holder.join().unwrap();
                assert!(other_ran_at < released_at, "at_lock {at_lock}: the runtime ran on while the inbox was held");
            }
        }

        #[tokio::test]
        async fn a_ticks_wakes_go_out_before_its_books_read_ends() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            tokio::time::pause();
            // $10 on 10,000 sats with the peer offline, so a fall to $80k wakes it for a top-up.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            fake.channels.lock().unwrap()[0].is_usable = false;
            mgr.stable_channels[0].last_stability_payment = 0;
            *fake.stats_delay.lock().unwrap() = Some(std::time::Duration::from_secs(3_600));
            fake.calls.lock().unwrap().clear();
            let push = crate::push::testing::service(crate::push::testing::FakeSender::new(true), mgr.data_dir(), &[COUNTERPARTY_HEX]);
            let registrations = std::sync::Arc::new(crate::push::registrations::Registrations::new(mgr.data_dir()));
            let (wakes, mut woken) = tokio::sync::mpsc::unbounded_channel();
            let manager = tokio::sync::Mutex::new(mgr);
            let start = tokio::time::Instant::now();
            let tick = crate::stability_tick::regular_tick(&fake as &dyn LdkServerCalls, &manager, &push, &registrations, &wakes, 80_000.0);
            let wake = async { (woken.recv().await, start.elapsed()) };
            let ((), (wake, woken_after)) = tokio::join!(tick, wake);
            assert_eq!(wake.expect("a wake").len(), 1);
            assert_eq!(woken_after, std::time::Duration::ZERO, "the wake did not wait for the books");
            assert!(start.elapsed() >= crate::books::BOOKS_READ_BUDGET, "the books read ran after it, until its budget ran out");
            assert_eq!(fake.calls.lock().unwrap().iter().filter(|call| **call == "list_channel_forwarding_stats").count(), 1);
        }

        #[tokio::test]
        async fn a_tick_whose_plan_stops_early_reads_nothing_for_the_books() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            // Not hydrated, so the plan stops before its first read, as it does on any early return.
            mgr.hydrated = false;
            fake.calls.lock().unwrap().clear();
            ticks(&mut mgr, &fake, 1).await;
            assert!(fake.calls.lock().unwrap().is_empty(), "{:?}", fake.calls.lock().unwrap());
        }

        #[tokio::test]
        async fn a_daemon_with_no_channel_tracked_reads_nothing_for_the_books() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let fake = FakeLdkServer::new(vec![]).with_forwarding_stats(totals_so_far());
            let mut mgr = make_manager();
            mgr.attach_event_inbox(std::sync::Arc::new(Inbox::in_memory()));
            ticks(&mut mgr, &fake, 2).await;
            assert!(!fake.calls.lock().unwrap().contains(&"list_channel_forwarding_stats"));
        }

        #[tokio::test]
        async fn forwards_counted_after_two_ticks_balance_reads_are_caught_up_without_a_pause() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            // $10 on 10,000 sats, so the receipts move no money.
            let (mut mgr, fake, _inbox) = fixture(10.0).await;
            anchor(&mut mgr, &fake).await;
            let fake: &'static FakeLdkServer = Box::leak(Box::new(fake));
            // LDK counts 10,000 sats into the user after tick N's balance read, then 5,000 more after tick N+1's.
            for (received_sats, user_sats) in [(10_000, 60_000), (15_000, 65_000)] {
                tick_changing_between_the_books_reads(&mut mgr, fake, move || {
                    *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 4_125_500 + received_sats * 1_000, 2 + received_sats / 5_000)];
                    user_holds(fake, user_sats * 1_000);
                })
                .await;
                assert_ne!(booked(&mgr).unwrap().check.state, CheckState::Paused, "after the {received_sats}-sat total");
            }
            ticks(&mut mgr, fake, 1).await;
            let books = booked(&mgr).unwrap();
            assert_eq!((books.booked_user_msat, books.check.state), (65_000_000, CheckState::Ok));
            assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
        }

        /// The node's record of a payment the LSP sent, settled.
        fn node_reports_sent(fake: &FakeLdkServer, payment_id: &str, amount_msat: u64) {
            fake.payments.lock().unwrap().push(GrpcPayment {
                payment_id: payment_id.into(),
                amount_msat: Some(amount_msat),
                direction: ldk_server_client::ldk_server_grpc::types::PaymentDirection::Outbound as i32,
                status: PaymentStatus::Succeeded as i32,
                ..Default::default()
            });
        }

        #[tokio::test]
        async fn a_sync_and_a_refund_the_reconnect_backfill_settles_are_booked_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            // Both go out and the daemon restarts before either outcome event.
            assert!(mgr.send_sync_message(&fake, UID, CHANNEL_ID_HEX, 50.0, 50_000, COUNTERPARTY_HEX).await);
            let sync_id = latest_send_id(&fake);
            let refund_id = refund_a_rejected_trade_fee(&mgr, &fake, 2_150_000).await;
            node_reports_sent(&fake, &sync_id, 1);
            node_reports_sent(&fake, &refund_id, 2_150_000);
            for _ in 0..2 {
                crate::backfill::reconcile_event_history(&fake, &mgr.db, None).await;
            }
            let mut booked = booked_as(&mgr);
            booked.sort_by_key(|(_, _, delta)| delta.as_i64());
            assert_eq!(booked, vec![
                (serde_json::json!("lsp_payment"), serde_json::json!(sync_id), serde_json::json!(1)),
                (serde_json::json!("lsp_payment"), serde_json::json!(refund_id), serde_json::json!(2_150_000)),
            ]);
        }

        #[tokio::test]
        async fn a_sync_and_an_old_top_up_settled_without_their_events_are_booked_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            assert!(mgr.send_sync_message(&fake, UID, CHANNEL_ID_HEX, 50.0, 50_000, COUNTERPARTY_HEX).await);
            let sync_id = latest_send_id(&fake);
            node_reports_sent(&fake, &sync_id, 1);
            // A 1,500-sat top-up an older daemon sent and added to backing.
            book_top_up_the_old_way(&mut mgr, 50_000, 51_500);
            node_reports_sent(&fake, "old-top-up", 1_500_000);
            for _ in 0..2 {
                mgr.reconcile_sync_outcomes(&fake).await.unwrap();
                mgr.resolve_legacy_stability_payments(&fake).await;
            }
            assert_eq!(booked_as(&mgr), vec![
                (serde_json::json!("lsp_payment"), serde_json::json!(sync_id), serde_json::json!(1)),
                (serde_json::json!("lsp_payment"), serde_json::json!("old-top-up"), serde_json::json!(1_500_000)),
            ]);
        }

        #[tokio::test]
        async fn a_trade_response_settled_without_its_event_is_booked_once() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, fake, _inbox) = fixture(50.0).await;
            anchor(&mut mgr, &fake).await;
            let trade_payment_id = "7d0a3c6f9b2e5d8a1c4f7b0e3d6a9c2f5b8e1d4a7c0f3b6e9d2a5c8f1b4e7a0d";
            let response_id = "b3e6a9d2c5f8b1e4a7d0c3f6b9e2a5d8c1f4b7e0a3d6c9f2b5e8a1d4c7f0b3e6";
            assert!(mgr.db.persist_trade_rejection(trade_payment_id, "trade-1", "hash", CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, "quote_expired", 100, "{}").unwrap());
            assert!(mgr.db.mark_trade_response_in_flight(trade_payment_id, response_id).unwrap());
            node_reports_sent(&fake, response_id, 1);
            for _ in 0..2 {
                StableChannelManager::retry_pending_trade_responses(&mgr.db, &fake).await;
            }
            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("lsp_payment"), serde_json::json!(response_id), serde_json::json!(1))]);
        }

        #[tokio::test]
        async fn an_old_top_up_released_as_arrived_is_booked_from_what_it_added_to_backing() {
            let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            let (mut mgr, ldk) = old_style_top_up_the_node_has_no_record_of().await;
            set_receiver_sats(&ldk, 62_500);
            assert!(mgr.db.anchor_booked_balance(UID, CHANNEL_ID_HEX, 50_000_000, 100_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap());
            mgr.resolve_top_ups_in_flight(&ldk).await;
            assert!(release(&mut mgr, &ldk, "old-top-up", true, true).await.ok);
            assert_eq!(booked_as(&mgr), vec![(serde_json::json!("lsp_payment"), serde_json::json!("old-top-up"), serde_json::json!(12_500_000))]);
        }

        mod books_scenarios {
            use super::*;

            #[tokio::test]
            async fn the_lsps_own_payments_to_the_user_are_booked_as_receipts() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                // $10 at $100k on 10,000 sats of backing, with 40,000 spare.
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                // The LSP sends a SYNC and refunds a 2,150-sat trade fee paid before the books started, and both reach the user.
                assert!(mgr.send_sync_message(&fake, UID, CHANNEL_ID_HEX, 10.0, 10_000, COUNTERPARTY_HEX).await);
                let sync_id = latest_send_id(&fake);
                let refund_id = refund_a_rejected_trade_fee(&mgr, &fake, 2_150_000).await;
                user_holds(&fake, 50_000_000 + 1 + 2_150_000);
                outcome(&mut mgr, &fake, &sync_id, Some(1), true).await;
                outcome(&mut mgr, &fake, &refund_id, Some(2_150_000), true).await;
                assert_eq!(booked_as(&mgr), vec![
                    (serde_json::json!("lsp_payment"), serde_json::json!(sync_id), serde_json::json!(1)),
                    (serde_json::json!("lsp_payment"), serde_json::json!(refund_id), serde_json::json!(2_150_000)),
                ]);
                // The ticks find nothing left to book or to watch.
                ticks(&mut mgr, &fake, 3).await;
                let books = booked(&mgr).unwrap();
                assert_eq!((books.booked_user_msat, books.check.state, books.check.direction), (52_150_001, CheckState::Ok, None));
                assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 2, "nothing is booked again as a surplus");
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
            }

            #[tokio::test]
            async fn the_check_shows_an_uncounted_forward_still_in_the_inbox_as_the_gap_it_will_leave() {
                use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, EventEnvelope, PaymentForwarded};
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let locator = |channel_id: &str| HtlcLocator { channel_id: channel_id.to_owned(), ..Default::default() };
                // $10 backed by 10,000 of the user's 50,000 sats; a 20,000-sat spend LDK leaves out of its totals waits in the inbox.
                let (mut mgr, fake, inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                let forward = Entry::Event(EventEnvelope {
                    event: Some(Event::PaymentForwarded(PaymentForwarded {
                        prev_htlcs: vec![locator(CHANNEL_ID_HEX), locator(CHANNEL_ID_HEX)],
                        next_htlcs: vec![locator(ROUTING_CHANNEL_HEX)],
                        outbound_amount_forwarded_msat: 20_000_000,
                        total_fee_earned_msat: Some(0),
                        ..Default::default()
                    })),
                });
                inbox.save(&[(forward, 0)]).unwrap();
                user_holds(&fake, 30_000_000);
                ticks(&mut mgr, &fake, 3).await;
                // The books never take it, so its gap shows; while an event waits it is not counted toward a pause.
                let check = booked(&mgr).unwrap().check;
                assert_eq!((check.state, check.direction, check.sightings), (CheckState::Watching, Some(GapDirection::Below), 0));
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").is_empty());
                // Once it is handled the gap lasts, and the check logs it.
                let id = inbox.oldest().unwrap().unwrap().id;
                inbox.finish(id).unwrap();
                ticks(&mut mgr, &fake, 2).await;
                assert_eq!(booked(&mgr).unwrap().check.state, CheckState::Paused);
                assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_MISMATCH").len(), 1);
            }

        }

        mod order_questions {
            use super::*;
            use stable_channels::db::{OrderQuestion, OrderSides, ORDER_CAP_PASSES};

            fn questions(mgr: &StableChannelManager) -> Vec<OrderQuestion> {
                mgr.db.books_order_questions(Some(UID), false).unwrap()
            }

            fn live(mgr: &StableChannelManager) -> Option<OrderQuestion> {
                mgr.db.books_order_questions(Some(UID), true).unwrap().into_iter().next()
            }

            fn spent(msat: u64) -> OrderSides {
                OrderSides { spent_msat: msat, received_msat: 0 }
            }

            /// What each skip mark waiting for a catch-up holds.
            fn skip_marks(mgr: &StableChannelManager) -> Vec<OrderSides> {
                let conn = save_test_connection(mgr);
                if !conn.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'books_order_marks')", [], |row| row.get::<_, bool>(0)).unwrap() {
                    return Vec::new();
                }
                let mut stmt = conn.prepare("SELECT spent_msat, received_msat FROM books_order_marks WHERE scope NOT LIKE 'pass%' ORDER BY scope").unwrap();
                let rows = stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))).unwrap();
                rows.map(|row| row.unwrap()).map(|(spent, received)| OrderSides { spent_msat: u64::try_from(spent).unwrap(), received_msat: u64::try_from(received).unwrap() }).collect()
            }

            /// The ledger row a channel's next catch-up starts its window from.
            fn pass_mark(mgr: &StableChannelManager, uid: u128) -> Option<i64> {
                let conn = save_test_connection(mgr);
                if !conn.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'books_order_marks')", [], |row| row.get::<_, bool>(0)).unwrap() {
                    return None;
                }
                conn.query_row("SELECT MAX(event_id) FROM books_order_marks WHERE scope = ?1", [format!("pass:{uid}")], |row| row.get(0)).unwrap()
            }

            /// A forward out of the user of 10,000 msat with a 500 msat fee that LDK counted and whose event has not come.
            fn a_spend_is_counted(fake: &FakeLdkServer) {
                *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
                user_holds(fake, 50_000_000 - 10_500);
            }

            /// Its event, as the event loop hands it over.
            async fn its_event_comes(mgr: &mut StableChannelManager, fake: &FakeLdkServer) {
                forwarded(mgr, fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, None, ROUTING_CHANNEL_HEX, 10_000, 500).await;
            }

            fn not_a_forward() -> Entry {
                use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, EventEnvelope};
                Entry::Event(EventEnvelope { event: Some(Event::PaymentReceived(Default::default())) })
            }

            #[tokio::test]
            async fn a_lost_receipt_opens_its_question_after_two_clean_ticks() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                let mark = pass_mark(&mgr, UID);
                assert!(mark.is_some(), "the anchoring ticks mark the pass");
                // LDK counted 10,000 sats into the user whose event never came.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 14_125_500, 3), totals(ROUTING_CHANNEL_HEX, 14_127_100, 3, 7_342_650, 3)];
                user_holds(&fake, 60_000_000);
                ticks(&mut mgr, &fake, 1).await;
                let q = live(&mgr).expect("the catch-up records it");
                assert_eq!((q.state.as_str(), q.missed, q.from_event_id), ("waiting", OrderSides { spent_msat: 0, received_msat: 10_000_000 }, mark));
                // A forward its own event books in full claims nothing.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 14_132_500, 4), totals(ROUTING_CHANNEL_HEX, 14_134_100, 4, 7_342_650, 3)];
                forwarded(&mut mgr, &fake, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_CHANNEL_HEX, Some(USER_CHANNEL_ID_DECIMAL), CHANNEL_ID_HEX, 7_000, 0).await;
                user_holds(&fake, 60_007_000);
                assert_eq!(live(&mgr).unwrap().outstanding, q.missed);
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(live(&mgr).unwrap().state, "waiting", "the tick that caught it up does not count, so one clean tick is not enough");
                ticks(&mut mgr, &fake, 1).await;
                let q = live(&mgr).unwrap();
                assert_eq!((q.state.as_str(), q.detail["settled"].as_bool()), ("open", Some(true)));
                ticks(&mut mgr, &fake, 3).await;
                let asked = ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION");
                assert_eq!(asked.len(), 1, "asked once");
                assert_eq!((&asked[0]["outstanding_received_msat"], &asked[0]["window_from_event_id"]), (&serde_json::json!(10_000_000), &serde_json::json!(mark)));
                assert_eq!(live(&mgr).unwrap().state, "open", "an open question stays open");
                let books = booked(&mgr).unwrap();
                assert_eq!((books.booked_user_msat, books.check.state), (60_007_000, CheckState::Ok), "the books are as without the question");
            }

            #[tokio::test]
            async fn a_second_loss_folds_in_and_keeps_the_questions_from() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                let mark = pass_mark(&mgr, UID);
                // LDK counted 10,000 sats into the user whose event never came; the question opens and the channel's pass mark moves on.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 14_125_500, 3), totals(ROUTING_CHANNEL_HEX, 14_127_100, 3, 7_342_650, 3)];
                user_holds(&fake, 60_000_000);
                ticks(&mut mgr, &fake, 3).await;
                assert_eq!(live(&mgr).unwrap().state, "open");
                assert!(pass_mark(&mgr, UID) > mark);
                // A second lost receipt of 5,000 sats folds into it.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 19_125_500, 4), totals(ROUTING_CHANNEL_HEX, 19_127_100, 4, 7_342_650, 3)];
                user_holds(&fake, 65_000_000);
                ticks(&mut mgr, &fake, 1).await;
                let q = live(&mgr).unwrap();
                assert_eq!((q.outstanding.received_msat, q.from_event_id), (15_000_000, mark));
                let asked = ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION");
                assert_eq!(asked.len(), 2, "written again with the fold");
                assert_eq!((&asked[1]["outstanding_received_msat"], &asked[1]["window_from_event_id"]), (&serde_json::json!(15_000_000), &serde_json::json!(mark)));
            }

            #[tokio::test]
            async fn an_event_in_transit_closes_its_question_unasked() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500));
                its_event_comes(&mut mgr, &fake).await;
                assert!(live(&mgr).is_none(), "the event claims what the catch-up booked");
                assert_eq!(questions(&mgr)[0].closed_reason.as_deref(), Some("arrived_late"));
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION").is_empty());
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION_CLOSED").is_empty(), "never asked, so no closing row");
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_CLAIM_UNMATCHED").is_empty(), "the question held all of it");
                assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").len(), 1, "booked once, by the catch-up");
                assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500);
            }

            #[tokio::test]
            async fn a_late_event_closes_an_open_question() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 3).await;
                assert_eq!(live(&mgr).unwrap().state, "open");
                its_event_comes(&mut mgr, &fake).await;
                assert!(live(&mgr).is_none());
                let closed = ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION_CLOSED");
                assert_eq!(closed.len(), 1);
                assert_eq!(closed[0]["reason"], "arrived_late");
                assert!(closed[0]["opened_ms"].is_i64());
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_CLAIM_UNMATCHED").is_empty());
            }

            #[tokio::test]
            async fn no_claim_without_totals_or_with_totals_behind_the_cursor() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                // LDK has no totals for the channel: the event shows nothing.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_352_650, 4)];
                its_event_comes(&mut mgr, &fake).await;
                assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500));
                // Totals behind the cursor, as after LDK's store was restored: nothing either.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_000_000, 2, 4_125_500, 2)];
                its_event_comes(&mut mgr, &fake).await;
                assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500));
                // Totals behind the cursor in only the sum or only the count: nothing either.
                for (spent_msat, spent_count) in [(7_360_000, 4), (7_360_500, 3)] {
                    *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, spent_msat, spent_count, 4_125_500, 2)];
                    its_event_comes(&mut mgr, &fake).await;
                    assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500), "{spent_msat}/{spent_count}");
                }
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_CLAIM_UNMATCHED").is_empty());
            }

            #[tokio::test]
            async fn no_receipt_claim_with_totals_behind_the_cursor_in_sum_or_count() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                // LDK counted 10,000 sats into the user whose event has not come.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 14_125_500, 3), totals(ROUTING_CHANNEL_HEX, 14_127_100, 3, 7_342_650, 3)];
                user_holds(&fake, 60_000_000);
                ticks(&mut mgr, &fake, 1).await;
                let missed = OrderSides { spent_msat: 0, received_msat: 10_000_000 };
                assert_eq!(live(&mgr).unwrap().outstanding, missed);
                async fn receipt(mgr: &mut StableChannelManager, fake: &FakeLdkServer, received_msat: u64, received_count: u64) {
                    *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, received_msat, received_count), totals(ROUTING_CHANNEL_HEX, 14_127_100, 3, 7_342_650, 3)];
                    forwarded(mgr, fake, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_CHANNEL_HEX, Some(USER_CHANNEL_ID_DECIMAL), CHANNEL_ID_HEX, 10_000_000, 0).await;
                }
                // Its event comes while the totals are behind the cursor in only the sum or only the count: nothing is claimed.
                for (received_msat, received_count) in [(14_125_000, 3), (14_125_500, 2)] {
                    receipt(&mut mgr, &fake, received_msat, received_count).await;
                    assert_eq!(live(&mgr).unwrap().outstanding, missed, "{received_msat}/{received_count}");
                }
                receipt(&mut mgr, &fake, 14_125_500, 3).await;
                assert!(live(&mgr).is_none(), "with the totals at the cursor it claims all of it");
            }

            #[tokio::test]
            async fn a_skipped_forward_raises_no_question() {
                tokio::time::pause();
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                // A books read ran out, so the event is skipped and its place noted.
                a_books_read_runs_out(&mgr).await;
                its_event_comes(&mut mgr, &fake).await;
                let marks = skip_marks(&mgr);
                assert_eq!((marks.len(), marks[0]), (1, spent(10_500)));
                ticks(&mut mgr, &fake, 1).await;
                assert!(questions(&mgr).is_empty(), "the catch-up booked what the mark explains");
                assert!(skip_marks(&mgr).is_empty());
                assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500);
            }

            #[tokio::test]
            async fn an_event_skipped_while_its_question_settles_closes_it_unasked() {
                tokio::time::pause();
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 2).await;
                let q = live(&mgr).unwrap();
                assert_eq!((q.state.as_str(), q.clean_passes), ("waiting", 1), "one clean tick from opening");
                // Its event comes while a books read has run out, so it leaves a mark the next tick uses.
                a_books_read_runs_out(&mgr).await;
                its_event_comes(&mut mgr, &fake).await;
                assert_eq!(skip_marks(&mgr), vec![spent(10_500)]);
                ticks(&mut mgr, &fake, 1).await;
                let q = &questions(&mgr)[0];
                assert_eq!((q.closed_reason.as_deref(), q.opened_ms), (Some("arrived_late"), None));
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION").is_empty(), "never asked");
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION_CLOSED").is_empty());
            }

            #[tokio::test]
            async fn a_mark_that_waits_holds_its_question_unasked() {
                tokio::time::pause();
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                // Its event comes while a books read has run out, so it leaves a mark.
                a_books_read_runs_out(&mgr).await;
                its_event_comes(&mut mgr, &fake).await;
                assert_eq!(skip_marks(&mgr), vec![spent(10_500)]);
                // Totals behind the cursor, as after an LDK store restore, keep the channel from finishing a pass, so the mark waits.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_000_000, 2, 4_125_500, 2)];
                ticks(&mut mgr, &fake, 3).await;
                let q = live(&mgr).unwrap();
                assert_eq!((q.state.as_str(), q.clean_passes, skip_marks(&mgr).len()), ("waiting", 0, 1), "the mark may claim it, so it does not count toward opening");
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                let q = &questions(&mgr)[0];
                assert_eq!((q.closed_reason.as_deref(), q.opened_ms), (Some("arrived_late"), None));
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION").is_empty(), "never asked");
            }

            #[tokio::test]
            async fn an_event_whose_totals_cannot_be_read_leaves_a_mark_and_no_question() {
                tokio::time::pause();
                // LDK refuses the totals read, or it never answers within the budget.
                for hangs in [false, true] {
                    let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let (mut mgr, fake, _inbox) = fixture(10.0).await;
                    anchor(&mut mgr, &fake).await;
                    a_spend_is_counted(&fake);
                    if hangs {
                        *fake.stats_delay.lock().unwrap() = Some(std::time::Duration::from_secs(3_600));
                    } else {
                        fake.stats_fail.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    its_event_comes(&mut mgr, &fake).await;
                    *fake.stats_delay.lock().unwrap() = None;
                    fake.stats_fail.store(false, std::sync::atomic::Ordering::SeqCst);
                    let marks = skip_marks(&mgr);
                    assert_eq!((marks.len(), marks[0]), (1, spent(10_500)), "hangs: {hangs}");
                    ticks(&mut mgr, &fake, 1).await;
                    assert!(questions(&mgr).is_empty() && skip_marks(&mgr).is_empty(), "hangs: {hangs}");
                }
            }

            #[tokio::test]
            async fn an_event_whose_books_cannot_be_read_leaves_a_mark_and_no_question() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                let conn = save_test_connection(&mgr);
                conn.execute("UPDATE booked_balances SET fwd_spent_msat = 'unreadable'", []).unwrap();
                its_event_comes(&mut mgr, &fake).await;
                conn.execute("UPDATE booked_balances SET fwd_spent_msat = 7350000", []).unwrap();
                let marks = skip_marks(&mgr);
                assert_eq!((marks.len(), marks[0]), (1, spent(10_500)));
                ticks(&mut mgr, &fake, 1).await;
                assert!(questions(&mgr).is_empty() && skip_marks(&mgr).is_empty());
            }

            #[tokio::test]
            async fn a_channel_the_pass_skips_keeps_its_own_pass_mark() {
                // Untracked, as reconcile leaves a channel LDK's listing left out with its books open, or tracked but missing from the pass's own listing.
                for untracked in [true, false] {
                    let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    let (mut mgr, fake, _inbox) = fixture(10.0).await;
                    // A second stable channel, so the pass that skips the user's channel still runs in full.
                    fake.channels.lock().unwrap().push(make_channel(ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_PEER_HEX, 100_000, 50_000_000, true));
                    *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 4_125_500, 2)];
                    assert!(mgr.edit_stable_channel(ROUTING_CHANNEL_HEX, Some(10.0), None, &fake as &dyn LdkServerCalls, 100_000.0).await.ok);
                    anchor(&mut mgr, &fake).await;
                    ticks(&mut mgr, &fake, 1).await;
                    let other: u128 = OTHER_USER_CHANNEL_ID_DECIMAL.parse().unwrap();
                    let mark = pass_mark(&mgr, UID);
                    assert!(mark.is_some());
                    // A spend of 10,500 msat LDK counts whose event is lost, then a receipt of 7,000 msat booked by its own event.
                    *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_360_500, 4, 4_132_500, 3)];
                    user_holds(&fake, 50_000_000 - 10_500 + 7_000);
                    forwarded(&mut mgr, &fake, "77", &"11".repeat(32), Some(USER_CHANNEL_ID_DECIMAL), CHANNEL_ID_HEX, 7_000, 0).await;
                    assert_eq!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").last().unwrap()["reason"], "forward_in");
                    let receipt = mgr.db.ledger_last_event_id().unwrap();
                    let position = mgr.stable_channels.iter().position(|sc| sc.user_channel_id == UID).unwrap();
                    let (untracked_channel, unlisted_channel) =
                        if untracked { (Some(mgr.stable_channels.remove(position)), None) } else { (None, Some(fake.channels.lock().unwrap().remove(0))) };
                    mgr.books_due = true;
                    mgr.run_books_tick(&fake as &dyn LdkServerCalls).await;
                    assert!(pass_mark(&mgr, other) >= Some(receipt), "the other channel finished, so its mark moved past the receipt");
                    assert_eq!(pass_mark(&mgr, UID), mark, "untracked: {untracked}");
                    if let Some(channel) = untracked_channel {
                        mgr.stable_channels.insert(position, channel);
                    }
                    if let Some(channel) = unlisted_channel {
                        fake.channels.lock().unwrap().insert(0, channel);
                    }
                    ticks(&mut mgr, &fake, 1).await;
                    let q = live(&mgr).expect("the catch-up records the lost spend");
                    assert_eq!((q.missed, q.from_event_id), (spent(10_500), mark), "untracked: {untracked}");
                    assert!(q.from_event_id.unwrap() < receipt, "`from` lies before the spend, which came before the receipt");
                }
            }

            #[tokio::test]
            async fn a_skipped_event_of_a_forward_already_caught_up_closes_its_question() {
                tokio::time::pause();
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500));
                a_books_read_runs_out(&mgr).await;
                its_event_comes(&mut mgr, &fake).await;
                assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500), "a skipped event claims nothing yet");
                // The next tick catches nothing up, so the event was the one on its way.
                ticks(&mut mgr, &fake, 1).await;
                assert!(live(&mgr).is_none());
                assert_eq!(questions(&mgr)[0].closed_reason.as_deref(), Some("arrived_late"));
                assert!(skip_marks(&mgr).is_empty());
            }

            #[tokio::test]
            async fn a_forward_write_that_fails_leaves_a_skip_mark() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                let conn = save_test_connection(&mgr);
                conn.execute_batch("CREATE TRIGGER refuse_books BEFORE UPDATE ON booked_balances BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
                its_event_comes(&mut mgr, &fake).await;
                conn.execute_batch("DROP TRIGGER refuse_books;").unwrap();
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").is_empty(), "the books' write failed");
                assert_eq!(skip_marks(&mgr)[0], spent(10_500));
                ticks(&mut mgr, &fake, 1).await;
                assert!(questions(&mgr).is_empty(), "its event came, so the catch-up asks nothing");
                assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500);
            }

            #[tokio::test]
            async fn questions_settle_on_ticks_whose_pass_returns_early() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                fake.stats_fail.store(true, Ordering::SeqCst);
                ticks(&mut mgr, &fake, 3).await;
                let q = live(&mgr).unwrap();
                assert_eq!((q.state.as_str(), q.ticks_waiting, q.clean_passes), ("waiting", 1, 0), "a pass without its reads counts nothing");
                mgr.db.mark_channel_closed(USER_CHANNEL_ID_DECIMAL).unwrap();
                ticks(&mut mgr, &fake, 1).await;
                assert!(live(&mgr).is_none());
                assert_eq!(questions(&mgr)[0].closed_reason.as_deref(), Some("books_closed"));
                assert!(ledger_rows(&mgr, "BOOKED_BALANCE_ORDER_QUESTION_CLOSED").is_empty());
            }

            #[tokio::test]
            async fn quiet_waits_for_an_empty_inbox_and_the_cap_opens_a_busy_node() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                inbox.save(&[(not_a_forward(), 0)]).unwrap();
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                // A counted forward waiting on the channel that could be the one on its way stops the count.
                inbox.save(&[(forward_out_of_the_user(10_000, 500), 0)]).unwrap();
                ticks(&mut mgr, &fake, 20).await;
                let q = live(&mgr).unwrap();
                assert_eq!((q.state.as_str(), q.ticks_waiting, q.clean_passes), ("waiting", 1, 0));
                // The forward is dropped unhandled; the other event stays.
                let first = inbox.oldest().unwrap().unwrap().id;
                inbox.finish(first + 1).unwrap();
                ticks(&mut mgr, &fake, 13).await;
                let q = live(&mgr).unwrap();
                assert_eq!((q.state.as_str(), q.ticks_waiting, q.clean_passes), ("waiting", ORDER_CAP_PASSES - 1, 0), "events in the inbox keep every pass from being clean");
                ticks(&mut mgr, &fake, 1).await;
                let q = live(&mgr).unwrap();
                assert_eq!((q.state.as_str(), q.detail["settled"].as_bool()), ("open", Some(false)), "the cap opens it");
            }

            #[tokio::test]
            async fn the_pass_mark_waits_for_forwards_in_the_inbox() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                let mark = pass_mark(&mgr, UID);
                // The forward is counted with its event saved, so this pass cannot mark.
                a_spend_is_counted(&fake);
                inbox.save(&[(forward_out_of_the_user(10_000, 500), 0)]).unwrap();
                ticks(&mut mgr, &fake, 1).await;
                assert!(mgr.db.ledger_last_event_id().unwrap() > mark.unwrap());
                assert_eq!(pass_mark(&mgr, UID), mark);
                // The event is lost unhandled, as at a restart; the catch-up's window starts before it was counted.
                let id = inbox.oldest().unwrap().unwrap().id;
                inbox.finish(id).unwrap();
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(live(&mgr).unwrap().from_event_id, mark);
            }

            #[tokio::test]
            async fn the_pass_mark_waits_for_a_receipt_in_the_inbox() {
                use ldk_server_client::ldk_server_grpc::events::{event_envelope::Event, EventEnvelope, PaymentForwarded};
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, inbox) = fixture(50.0).await;
                anchor(&mut mgr, &fake).await;
                let mark = pass_mark(&mgr, UID);
                // A receipt of 10,000 sats is counted with its event saved, so this pass cannot mark.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 14_125_500, 3), totals(ROUTING_CHANNEL_HEX, 14_127_100, 3, 7_342_650, 3)];
                user_holds(&fake, 60_000_000);
                let locator = |channel_id: &str| vec![HtlcLocator { channel_id: channel_id.to_owned(), ..Default::default() }];
                let receipt = PaymentForwarded { prev_htlcs: locator(ROUTING_CHANNEL_HEX), next_htlcs: locator(CHANNEL_ID_HEX), outbound_amount_forwarded_msat: 10_000_000, total_fee_earned_msat: Some(0), ..Default::default() };
                inbox.save(&[(Entry::Event(EventEnvelope { event: Some(Event::PaymentForwarded(receipt)) }), 0)]).unwrap();
                ticks(&mut mgr, &fake, 1).await;
                assert!(mgr.db.ledger_last_event_id().unwrap() > mark.unwrap());
                assert_eq!(pass_mark(&mgr, UID), mark);
                // The event is lost unhandled, as at a restart; the catch-up's window starts before it was counted.
                let id = inbox.oldest().unwrap().unwrap().id;
                inbox.finish(id).unwrap();
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(live(&mgr).unwrap().from_event_id, mark);
            }

            #[tokio::test]
            async fn a_pass_without_the_channels_totals_does_not_move_the_mark() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                let mark = pass_mark(&mgr, UID);
                // LDK lists no totals for the channel, so the catch-up cannot say it is caught up.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_342_650, 3)];
                ticks(&mut mgr, &fake, 1).await;
                assert!(mgr.db.ledger_last_event_id().unwrap() > mark.unwrap());
                assert_eq!(pass_mark(&mgr, UID), mark);
                *fake.forwarding_stats.lock().unwrap() = totals_so_far();
                ticks(&mut mgr, &fake, 1).await;
                assert!(pass_mark(&mgr, UID) > mark, "with its totals back the pass marks again");
            }

            #[tokio::test]
            async fn a_channel_that_never_forwarded_does_not_hold_the_mark() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                // A second stable channel LDK has never counted a forward on, so it lists no totals for it.
                fake.channels.lock().unwrap().push(make_channel(ROUTING_CHANNEL_HEX, OTHER_USER_CHANNEL_ID_DECIMAL, ROUTING_PEER_HEX, 100_000, 50_000_000, true));
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_350_000, 3, 4_125_500, 2)];
                assert!(mgr.edit_stable_channel(ROUTING_CHANNEL_HEX, Some(10.0), None, &fake as &dyn LdkServerCalls, 100_000.0).await.ok);
                anchor(&mut mgr, &fake).await;
                let other: u128 = OTHER_USER_CHANNEL_ID_DECIMAL.parse().unwrap();
                assert_eq!(mgr.db.booked_balance(other).unwrap().map(|books| books.cursor), Some(ForwardCursor::default()));
                let mark = pass_mark(&mgr, UID);
                ticks(&mut mgr, &fake, 1).await;
                assert!(pass_mark(&mgr, UID) > mark, "books from zero with no totals are caught up");
            }

            #[tokio::test]
            async fn a_mark_waits_for_a_pass_that_read_the_channels_totals() {
                tokio::time::pause();
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                a_books_read_runs_out(&mgr).await;
                its_event_comes(&mut mgr, &fake).await;
                // LDK lists no totals for the channel this pass, so it cannot show the catch-up already booked the event.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_352_650, 4)];
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(skip_marks(&mgr).len(), 1);
                assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500));
                *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
                ticks(&mut mgr, &fake, 1).await;
                assert!(live(&mgr).is_none() && skip_marks(&mgr).is_empty());
            }

            #[tokio::test]
            async fn a_mark_waits_while_the_channels_totals_are_behind_the_cursor() {
                tokio::time::pause();
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                a_books_read_runs_out(&mgr).await;
                its_event_comes(&mut mgr, &fake).await;
                let mark = pass_mark(&mgr, UID);
                // As after LDK's store was restored: its totals for the channel are back where they were before the spend.
                *fake.forwarding_stats.lock().unwrap() = totals_so_far();
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(skip_marks(&mgr).len(), 1);
                assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500));
                assert_eq!(pass_mark(&mgr, UID), mark, "totals behind the cursor cannot show every counted forward was booked");
                *fake.forwarding_stats.lock().unwrap() = totals_after_a_forward_out();
                ticks(&mut mgr, &fake, 1).await;
                assert!(live(&mgr).is_none() && skip_marks(&mgr).is_empty());
            }

            #[tokio::test]
            async fn a_failed_partial_booking_marks_only_what_it_meant_to_book() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                // A spend of 4,200 LDK counts whose event is lost, so the first spend's late event can book only 4,200 of its 10,500.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_364_700, 5, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_352_650, 4)];
                user_holds(&fake, 50_000_000 - 14_700);
                let conn = save_test_connection(&mgr);
                conn.execute_batch("CREATE TRIGGER refuse_books BEFORE UPDATE ON booked_balances BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
                its_event_comes(&mut mgr, &fake).await;
                conn.execute_batch("DROP TRIGGER refuse_books;").unwrap();
                assert_eq!(live(&mgr).unwrap().outstanding, spent(4_200), "the event still claims the 6,300 the catch-up booked");
                assert_eq!(skip_marks(&mgr)[0], spent(4_200), "only the 4,200 the failed write meant to book is skipped");
            }

            #[tokio::test]
            async fn a_forward_that_books_and_claims_books_the_same_with_the_order_tables_refused() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                async fn run(refuse: bool) -> (Vec<serde_json::Value>, BookedBalance, Vec<String>) {
                    let (mut mgr, fake, _inbox) = fixture(10.0).await;
                    stable_channels::audit::set_audit_ledger((*mgr.db).clone());
                    if refuse {
                        save_test_connection(&mgr).execute_batch("CREATE TABLE books_order_questions (refused INTEGER); CREATE TABLE books_order_marks (refused INTEGER);").unwrap();
                    }
                    anchor(&mut mgr, &fake).await;
                    a_spend_is_counted(&fake);
                    ticks(&mut mgr, &fake, 1).await;
                    // A lost spend of 4,200 is counted, so the late event books 4,200 and claims the 6,300 the catch-up booked, in one write.
                    *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_364_700, 5, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_352_650, 4)];
                    user_holds(&fake, 50_000_000 - 14_700);
                    its_event_comes(&mut mgr, &fake).await;
                    let forward_out = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").into_iter().filter(|row| row["reason"] == "forward_out").map(|row| serde_json::json!([row["delta_msat"], row["evidence"]])).collect();
                    let failed = ledger_rows(&mgr, "DB_WRITE_FAILED").into_iter().filter_map(|row| row["op"].as_str().filter(|op| op.starts_with("order_")).map(str::to_owned)).collect();
                    (forward_out, booked(&mgr).unwrap(), failed)
                }
                let (rows, books, failed) = run(false).await;
                assert!(failed.is_empty());
                assert_eq!((rows.len(), &rows[0][0]), (1, &serde_json::json!(-4_200)));
                let (refused_rows, refused_books, refused_failed) = run(true).await;
                assert!(refused_failed.iter().any(|op| op == "order_claim"), "the claim failed beside the booking");
                assert_eq!((rows, books.cursor, books.booked_user_msat), (refused_rows, refused_books.cursor, refused_books.booked_user_msat));
            }

            #[tokio::test]
            async fn a_failed_catch_up_or_books_read_keeps_the_mark() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                let mark = pass_mark(&mgr, UID);
                a_spend_is_counted(&fake);
                let conn = save_test_connection(&mgr);
                conn.execute_batch("CREATE TRIGGER refuse_books BEFORE UPDATE ON booked_balances BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
                ticks(&mut mgr, &fake, 1).await;
                conn.execute_batch("DROP TRIGGER refuse_books;").unwrap();
                assert!(mgr.db.ledger_last_event_id().unwrap() > mark.unwrap());
                assert_eq!(pass_mark(&mgr, UID), mark, "a catch-up that could not be written leaves the channel behind");
                conn.execute("UPDATE booked_balances SET fwd_spent_msat = 'unreadable'", []).unwrap();
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(pass_mark(&mgr, UID), mark, "books that cannot be read leave it unknown");
                conn.execute("UPDATE booked_balances SET fwd_spent_msat = 7350000", []).unwrap();
                ticks(&mut mgr, &fake, 1).await;
                assert!(pass_mark(&mgr, UID) > mark);
            }

            #[tokio::test]
            async fn a_catch_up_whose_question_was_not_recorded_keeps_the_mark() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                stable_channels::audit::set_audit_ledger((*mgr.db).clone());
                anchor(&mut mgr, &fake).await;
                let mark = pass_mark(&mgr, UID);
                a_spend_is_counted(&fake);
                let conn = save_test_connection(&mgr);
                conn.execute_batch("CREATE TRIGGER refuse_questions BEFORE INSERT ON books_order_questions BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
                ticks(&mut mgr, &fake, 1).await;
                conn.execute_batch("DROP TRIGGER refuse_questions;").unwrap();
                assert!(questions(&mgr).is_empty());
                assert!(ledger_rows(&mgr, "DB_WRITE_FAILED").iter().any(|row| row["op"] == "order_record"));
                assert_eq!(booked(&mgr).unwrap().booked_user_msat, 50_000_000 - 10_500, "the catch-up is booked");
                assert_eq!(pass_mark(&mgr, UID), mark, "the unrecorded loss stays after the mark");
                ticks(&mut mgr, &fake, 1).await;
                assert!(pass_mark(&mgr, UID) > mark);
            }

            #[tokio::test]
            async fn a_failed_forward_write_still_writes_what_its_event_showed() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                let (mut mgr, fake, _inbox) = fixture(10.0).await;
                anchor(&mut mgr, &fake).await;
                a_spend_is_counted(&fake);
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(live(&mgr).unwrap().outstanding, spent(10_500));
                // The forward came back into the user over the same channel, and LDK counted that side too.
                *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_360_500, 4, 4_135_500, 3), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_342_650, 3)];
                user_holds(&fake, 50_000_000 - 500);
                let conn = save_test_connection(&mgr);
                conn.execute_batch("CREATE TRIGGER refuse_books BEFORE UPDATE ON booked_balances BEGIN SELECT RAISE(ABORT, 'refused'); END;").unwrap();
                forwarded(&mut mgr, &fake, USER_CHANNEL_ID_DECIMAL, CHANNEL_ID_HEX, Some(USER_CHANNEL_ID_DECIMAL), CHANNEL_ID_HEX, 10_000, 500).await;
                conn.execute_batch("DROP TRIGGER refuse_books;").unwrap();
                assert!(live(&mgr).is_none(), "the spend's event still claims what the catch-up booked");
                assert_eq!(skip_marks(&mgr)[0], OrderSides { spent_msat: 0, received_msat: 10_000 });
                ticks(&mut mgr, &fake, 1).await;
                assert_eq!(questions(&mgr).len(), 1, "the receipt's catch-up asks nothing");
            }

            /// The same forwards with the order tables refused: the books, their rows and LDK's calls stay the same, and each failure is recorded once a day.
            #[tokio::test]
            async fn refused_order_tables_change_no_books_and_no_ldk_calls() {
                let _guard = AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                /// What #640 showed after one step: its check, its own ledger rows so far and the lines it logged, with times left out.
                fn step(mgr: &StableChannelManager) -> serde_json::Value {
                    fn untimed(value: serde_json::Value) -> serde_json::Value {
                        match value {
                            serde_json::Value::Object(map) => map.into_iter().filter(|(key, _)| !key.ends_with("_ms") && !key.ends_with("_at")).map(|(key, value)| (key, untimed(value))).collect(),
                            serde_json::Value::Array(list) => list.into_iter().map(untimed).collect(),
                            other => other,
                        }
                    }
                    let check = booked(mgr).map(|books| format!("{:?}", (books.check.state, books.check.direction, books.check.gap_msat, books.check.sightings, books.check.gap_kind)));
                    let conn = save_test_connection(mgr);
                    let mut stmt = conn
                        .prepare("SELECT event_type, detail_json FROM ledger_events WHERE event_type LIKE 'BOOKED_BALANCE_%' AND event_type NOT LIKE 'BOOKED_BALANCE_ORDER_%' ORDER BY id")
                        .unwrap();
                    let rows: Vec<serde_json::Value> = stmt
                        .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
                        .unwrap()
                        .map(|row| row.unwrap())
                        .map(|(event, detail)| serde_json::json!([event, untimed(serde_json::from_str(&detail).unwrap())]))
                        .collect();
                    let logged: Vec<serde_json::Value> = stable_channels::audit::drain_test_capture()
                        .into_iter()
                        .filter(|(name, _)| name == "BOOKED_BALANCE_DISAGREES" || name == "BOOKED_BALANCE_NATIVE_DIFFERS")
                        .map(|(name, data)| serde_json::json!([name, untimed(data)]))
                        .collect();
                    serde_json::json!({ "check": check, "rows": rows, "logged": logged })
                }
                async fn run(refuse: bool) -> (Vec<(serde_json::Value, serde_json::Value, serde_json::Value)>, BookedBalance, Vec<&'static str>, Vec<serde_json::Value>, Vec<serde_json::Value>) {
                    let (mut mgr, fake, _inbox) = fixture(10.0).await;
                    stable_channels::audit::set_audit_ledger((*mgr.db).clone());
                    if refuse {
                        save_test_connection(&mgr).execute_batch("CREATE TABLE books_order_questions (refused INTEGER); CREATE TABLE books_order_marks (refused INTEGER);").unwrap();
                    }
                    stable_channels::audit::enable_test_capture();
                    let mut steps = Vec::new();
                    anchor(&mut mgr, &fake).await;
                    steps.push(step(&mgr));
                    a_spend_is_counted(&fake);
                    ticks(&mut mgr, &fake, 1).await;
                    steps.push(step(&mgr));
                    its_event_comes(&mut mgr, &fake).await;
                    steps.push(step(&mgr));
                    *fake.forwarding_stats.lock().unwrap() = vec![totals(CHANNEL_ID_HEX, 7_371_000, 5, 4_125_500, 2), totals(ROUTING_CHANNEL_HEX, 4_127_100, 2, 7_362_650, 5)];
                    user_holds(&fake, 50_000_000 - 21_000);
                    its_event_comes(&mut mgr, &fake).await;
                    steps.push(step(&mgr));
                    for _ in 0..3 {
                        ticks(&mut mgr, &fake, 1).await;
                        steps.push(step(&mgr));
                    }
                    stable_channels::audit::disable_test_capture();
                    let rows = ledger_rows(&mgr, "BOOKED_BALANCE_CHANGED").into_iter().map(|row| (row["reason"].clone(), row["delta_msat"].clone(), row["evidence"].clone())).collect();
                    let failed = ledger_rows(&mgr, "DB_WRITE_FAILED").into_iter().filter(|row| row["op"].as_str().is_some_and(|op| op.starts_with("order_"))).collect();
                    let calls = fake.calls.lock().unwrap().clone();
                    (rows, booked(&mgr).unwrap(), calls, failed, steps)
                }
                let (rows, books, calls, failed, steps) = run(false).await;
                assert!(failed.is_empty());
                let day = || StableChannelManager::unix_time_secs() / STABILITY_TOP_UP_ALARM_REPEAT_SECS;
                let first_day = day();
                let (refused_rows, refused_books, refused_calls, refused_failed, refused_steps) = run(true).await;
                let days = first_day..=day();
                for (n, (step, refused)) in steps.iter().zip(&refused_steps).enumerate() {
                    assert_eq!(step, refused, "step {n}: #640's check, rows and lines are the same with the order tables refused");
                }
                assert_eq!(rows, refused_rows);
                assert_eq!(rows.len(), 2, "the catch-up and the second forward");
                assert_eq!((books.booked_user_msat, books.cursor), (refused_books.booked_user_msat, refused_books.cursor));
                assert_eq!((books.check.state, books.check.gap_msat), (refused_books.check.state, refused_books.check.gap_msat));
                assert_eq!(calls, refused_calls);
                // A run across 00:00 UTC writes each op once under each day's key.
                let mut per_scope = std::collections::BTreeMap::<(String, String), usize>::new();
                for row in &refused_failed {
                    let (op, key) = (row["op"].as_str().unwrap(), row["dedup_key"].as_str().unwrap());
                    let (scope, day) = key.rsplit_once(':').unwrap();
                    assert!(scope.starts_with(&format!("lsp:books-db:{op}:")) && days.contains(&day.parse().unwrap()), "{op} is keyed by the day: {key}");
                    *per_scope.entry((op.to_owned(), scope.to_owned())).or_default() += 1;
                }
                let ops: Vec<_> = per_scope.keys().map(|(op, _)| op.as_str()).collect();
                assert_eq!(ops, ["order_claim", "order_record", "order_settle"], "written after the books let go of the connection");
                assert!(per_scope.values().all(|&n| n <= days.clone().count()), "each once a day: {per_scope:?}");
            }
        }
    }
}
