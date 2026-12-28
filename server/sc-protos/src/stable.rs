// Stable Channels protobuf types (manually written prost structs)

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct GetPriceRequest {}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct GetPriceResponse {
	#[prost(double, tag = "1")]
	pub price: f64,
}

/// One IP a stable counterparty connected from, with its country from the LSP's offline database.
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct PeerLocation {
	#[prost(string, tag = "1")]
	pub ip: ::prost::alloc::string::String,
	#[prost(string, tag = "2")]
	pub country_code: ::prost::alloc::string::String,
	#[prost(string, tag = "3")]
	pub country_name: ::prost::alloc::string::String,
	#[prost(int64, tag = "4")]
	pub first_seen_at: i64,
	#[prost(int64, tag = "5")]
	pub last_seen_at: i64,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct StableChannelInfo {
	#[prost(string, tag = "1")]
	pub channel_id: ::prost::alloc::string::String,
	#[prost(string, tag = "2")]
	pub counterparty: ::prost::alloc::string::String,
	#[prost(double, tag = "3")]
	pub expected_usd: f64,
	#[prost(uint64, tag = "4")]
	pub expected_msats: u64,
	#[prost(double, tag = "5")]
	pub latest_price: f64,
	#[prost(string, tag = "6")]
	pub note: ::prost::alloc::string::String,
	#[prost(bool, tag = "7")]
	pub is_stable_receiver: bool,
	#[prost(string, tag = "8")]
	pub user_channel_id: ::prost::alloc::string::String,
	/// The counterparty's most recent connection locations, newest first.
	#[prost(message, repeated, tag = "9")]
	pub recent_locations: ::prost::alloc::vec::Vec<PeerLocation>,
	/// Unix seconds when the daemon started tracking the channel; 0 when unknown.
	#[prost(int64, tag = "10")]
	pub created_at: i64,
	/// The user's balance by the LSP's books, in sats, read as 0 while the books are below zero (a spend booked before a missed receipt's catch-up); None until the books start.
	#[prost(uint64, optional, tag = "11")]
	pub booked_sats: ::core::option::Option<u64>,
	/// How the books compare with the live balance: ok, watching or paused (a lasting gap, logged only); None until the books start.
	#[prost(string, optional, tag = "12")]
	pub books_state: ::core::option::Option<::prost::alloc::string::String>,
	/// Sats the books' last check found apart from the live balance; None until the books start.
	#[prost(uint64, optional, tag = "13")]
	pub books_gap_sats: ::core::option::Option<u64>,
	/// Unix milliseconds when the current gap was first seen; None without one.
	#[prost(int64, optional, tag = "14")]
	pub books_gap_since_ms: ::core::option::Option<i64>,
	// Tag 15 is reserved: an unmerged draft used it, so never reuse it.
	/// Which figure the gap is: balance (the user holds less than the books), backing (the stable part stands above them) or surplus (the user holds more than the books); None without one, or when the check did not record it.
	#[prost(string, optional, tag = "16")]
	pub books_gap_kind: ::core::option::Option<::prost::alloc::string::String>,
	/// Unix milliseconds of the books' last check; a pass writes it again at least every ten minutes, so an older one means the books are no longer checked. None before the first check.
	#[prost(int64, optional, tag = "17")]
	pub books_checked_at_ms: ::core::option::Option<i64>,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListStableChannelsRequest {}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListStableChannelsResponse {
	#[prost(message, repeated, tag = "1")]
	pub channels: ::prost::alloc::vec::Vec<StableChannelInfo>,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct EditStableChannelRequest {
	#[prost(string, tag = "1")]
	pub channel_id: ::prost::alloc::string::String,
	#[prost(double, optional, tag = "2")]
	pub expected_usd: ::core::option::Option<f64>,
	#[prost(string, optional, tag = "3")]
	pub note: ::core::option::Option<::prost::alloc::string::String>,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct EditStableChannelResponse {
	#[prost(bool, tag = "1")]
	pub ok: bool,
	#[prost(string, tag = "2")]
	pub status: ::prost::alloc::string::String,
}

// ReleaseStabilityPayment
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ReleaseStabilityPaymentRequest {
	#[prost(string, tag = "1")]
	pub payment_id: ::prost::alloc::string::String,
	/// "arrived" or "not_arrived"; anything else is refused, so an empty request can never drop a payment.
	#[prost(string, tag = "2")]
	pub decision: ::prost::alloc::string::String,
	/// False returns the channel's figures and changes nothing; true applies the answer. The GUI sends true only for the answer whose figures it has shown.
	#[prost(bool, tag = "3")]
	pub acknowledged: bool,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ReleaseStabilityPaymentResponse {
	#[prost(bool, tag = "1")]
	pub ok: bool,
	#[prost(string, tag = "2")]
	pub status: ::prost::alloc::string::String,
	/// True when nothing was done because the answer needs `acknowledged`.
	#[prost(bool, tag = "3")]
	pub needs_acknowledgement: bool,
}

// RegisterPush
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RegisterPushRequest {
	#[prost(string, tag = "1")]
	pub token: ::prost::alloc::string::String,
	#[prost(string, tag = "2")]
	pub platform: ::prost::alloc::string::String,
	#[prost(string, tag = "3")]
	pub node_id: ::prost::alloc::string::String,
	#[prost(string, tag = "4")]
	pub environment: ::prost::alloc::string::String,
	#[prost(string, tag = "5")]
	pub signature: ::prost::alloc::string::String,
	#[prost(uint64, tag = "6")]
	pub timestamp: u64,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct RegisterPushResponse {
	#[prost(bool, tag = "1")]
	pub ok: bool,
}

// Log endpoints
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LogRequest {
	#[prost(uint32, tag = "1")]
	pub max_lines: u32,
	#[prost(string, tag = "2")]
	pub filter: ::prost::alloc::string::String,
	#[prost(bool, tag = "3")]
	pub full: bool,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LogResponse {
	#[prost(string, tag = "1")]
	pub content: ::prost::alloc::string::String,
}

// Authoritative channel ledger
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct LedgerRef {
	#[prost(string, tag = "1")]
	pub role: ::prost::alloc::string::String,
	#[prost(string, tag = "2")]
	pub value: ::prost::alloc::string::String,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct AccountingSnapshot {
	#[prost(double, optional, tag = "1")]
	pub expected_usd: ::core::option::Option<f64>,
	#[prost(uint64, optional, tag = "2")]
	pub backing_sats: ::core::option::Option<u64>,
	#[prost(uint64, optional, tag = "3")]
	pub native_sats: ::core::option::Option<u64>,
	#[prost(uint64, optional, tag = "4")]
	pub live_receiver_sats: ::core::option::Option<u64>,
	#[prost(double, optional, tag = "5")]
	pub btc_price: ::core::option::Option<f64>,
	#[prost(uint64, optional, tag = "6")]
	pub amount_sats: ::core::option::Option<u64>,
	#[prost(uint64, optional, tag = "7")]
	pub amount_msat: ::core::option::Option<u64>,
	#[prost(double, optional, tag = "8")]
	pub amount_usd: ::core::option::Option<f64>,
	#[prost(uint64, optional, tag = "9")]
	pub fee_sats: ::core::option::Option<u64>,
	#[prost(uint64, optional, tag = "10")]
	pub fee_msat: ::core::option::Option<u64>,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ChannelLedgerEvent {
	#[prost(int64, tag = "1")]
	pub id: i64,
	#[prost(string, tag = "2")]
	pub event_type: ::prost::alloc::string::String,
	#[prost(string, tag = "3")]
	pub category: ::prost::alloc::string::String,
	#[prost(string, tag = "4")]
	pub severity: ::prost::alloc::string::String,
	#[prost(string, tag = "5")]
	pub status: ::prost::alloc::string::String,
	#[prost(string, tag = "6")]
	pub source: ::prost::alloc::string::String,
	#[prost(string, tag = "7")]
	pub completeness: ::prost::alloc::string::String,
	#[prost(int64, tag = "8")]
	pub occurred_at_ms: i64,
	#[prost(int64, tag = "9")]
	pub recorded_at_ms: i64,
	#[prost(string, optional, tag = "10")]
	pub dedup_key: ::core::option::Option<::prost::alloc::string::String>,
	#[prost(message, optional, tag = "11")]
	pub before: ::core::option::Option<AccountingSnapshot>,
	#[prost(message, optional, tag = "12")]
	pub after: ::core::option::Option<AccountingSnapshot>,
	#[prost(string, tag = "13")]
	pub detail_json: ::prost::alloc::string::String,
	#[prost(message, repeated, tag = "14")]
	pub refs: ::prost::alloc::vec::Vec<LedgerRef>,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListChannelLedgerEventsRequest {
	/// Required exact match against any stored reference value.
	#[prost(string, tag = "1")]
	pub identifier: ::prost::alloc::string::String,
	#[prost(string, tag = "2")]
	pub category: ::prost::alloc::string::String,
	#[prost(string, tag = "3")]
	pub status: ::prost::alloc::string::String,
	#[prost(string, tag = "4")]
	pub completeness: ::prost::alloc::string::String,
	/// Opaque cursor returned by the previous page; empty starts at newest.
	#[prost(string, tag = "5")]
	pub cursor: ::prost::alloc::string::String,
	#[prost(uint32, tag = "6")]
	pub page_size: u32,
	/// Also return events sharing a payment, trade or settlement id with the identifier's own events.
	#[prost(bool, tag = "7")]
	pub include_linked: bool,
	/// Only return channel state changes (hides operational rows).
	#[prost(bool, tag = "8")]
	pub state_changes_only: bool,
	/// Newest channel-state events across every channel; `identifier` must be empty and `overview` is not returned.
	#[prost(bool, tag = "9")]
	pub all_channels: bool,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ChannelLedgerOverview {
    /// All events carrying the exact identifier, before presentation filters.
    #[prost(uint64, tag = "1")]
    pub total_events: u64,
    /// Events carrying the exact identifier and matching the active filters.
    #[prost(uint64, tag = "2")]
    pub matching_events: u64,
    #[prost(int64, optional, tag = "3")]
    pub oldest_occurred_at_ms: ::core::option::Option<i64>,
    #[prost(int64, optional, tag = "4")]
    pub newest_occurred_at_ms: ::core::option::Option<i64>,
    #[prost(uint64, tag = "5")]
    pub observed_events: u64,
    #[prost(uint64, tag = "6")]
    pub reconstructed_events: u64,
    #[prost(uint64, tag = "7")]
    pub legacy_events: u64,
    #[prost(uint64, tag = "8")]
    pub gap_events: u64,
    #[prost(message, optional, tag = "9")]
    pub latest_accounting: ::core::option::Option<AccountingSnapshot>,
    #[prost(int64, optional, tag = "10")]
    pub latest_accounting_at_ms: ::core::option::Option<i64>,
    /// `channels` for current user_channel_id state, or `ledger` for a complete snapshot.
    #[prost(string, tag = "11")]
    pub latest_accounting_source: ::prost::alloc::string::String,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListChannelLedgerEventsResponse {
	/// Chronological inside this newest-selected page.
	#[prost(message, repeated, tag = "1")]
	pub events: ::prost::alloc::vec::Vec<ChannelLedgerEvent>,
	#[prost(string, optional, tag = "2")]
	pub next_cursor: ::core::option::Option<::prost::alloc::string::String>,
    #[prost(message, optional, tag = "3")]
    pub overview: ::core::option::Option<ChannelLedgerOverview>,
}

// Settlement payments
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListSettlementPaymentsRequest {}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct SettlementPayment {
	#[prost(string, tag = "1")]
	pub payment_id: ::prost::alloc::string::String,
	#[prost(string, tag = "2")]
	pub kind: ::prost::alloc::string::String,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListSettlementPaymentsResponse {
	#[prost(message, repeated, tag = "1")]
	pub settlements: ::prost::alloc::vec::Vec<SettlementPayment>,
}

// QueueSpliceIn: an LSP splice-in the daemon finishes once the phone is online.
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct QueueSpliceInRequest {
	#[prost(string, tag = "1")]
	pub user_channel_id: ::prost::alloc::string::String,
	#[prost(string, tag = "2")]
	pub counterparty_node_id: ::prost::alloc::string::String,
	#[prost(uint64, tag = "3")]
	pub amount_sats: u64,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct QueueSpliceInResponse {
	#[prost(bool, tag = "1")]
	pub ok: bool,
	#[prost(string, tag = "2")]
	pub status: ::prost::alloc::string::String,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct QueuedSpliceInfo {
	#[prost(string, tag = "1")]
	pub user_channel_id: ::prost::alloc::string::String,
	#[prost(string, tag = "2")]
	pub counterparty_node_id: ::prost::alloc::string::String,
	#[prost(uint64, tag = "3")]
	pub amount_sats: u64,
	/// queued, waking, splicing, negotiated, locked, failed, stalled or cancelled.
	#[prost(string, tag = "4")]
	pub status: ::prost::alloc::string::String,
	#[prost(uint32, tag = "5")]
	pub attempts: u32,
	#[prost(string, tag = "6")]
	pub last_error: ::prost::alloc::string::String,
	#[prost(string, tag = "7")]
	pub funding_txo: ::prost::alloc::string::String,
	#[prost(int64, tag = "8")]
	pub created_at: i64,
	#[prost(int64, tag = "9")]
	pub updated_at: i64,
	/// Unix seconds of the last push for this splice; 0 when none was sent.
	#[prost(int64, tag = "10")]
	pub wake_sent_at: i64,
	/// Unix seconds of the last splice attempt; 0 when none was made.
	#[prost(int64, tag = "11")]
	pub last_attempt_at: i64,
	/// Why the phone is not being pushed right now; empty when it is, or when no push is due.
	#[prost(string, tag = "12")]
	pub wake_note: ::prost::alloc::string::String,
	/// True while the last splice-in call may still be pending on the node; no new call or request goes out until it locks or is dropped.
	#[prost(bool, tag = "13")]
	pub pending_on_node: bool,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListQueuedSplicesRequest {}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListQueuedSplicesResponse {
	#[prost(message, repeated, tag = "1")]
	pub splices: ::prost::alloc::vec::Vec<QueuedSpliceInfo>,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct CancelQueuedSpliceRequest {
	#[prost(string, tag = "1")]
	pub user_channel_id: ::prost::alloc::string::String,
	/// True when the operator has checked that the node holds no splice for the channel: the row's last call is no longer treated as pending, so a new request may go out.
	#[prost(bool, tag = "2")]
	pub force: bool,
	/// With `force`: the call the operator checked, as the list showed it: the row's `created_at`, `last_attempt_at` and `funding_txo`. A call still pending on the node is released only while it is still that call.
	#[prost(int64, tag = "3")]
	pub created_at: i64,
	#[prost(int64, tag = "4")]
	pub last_attempt_at: i64,
	#[prost(string, tag = "5")]
	pub funding_txo: ::prost::alloc::string::String,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct CancelQueuedSpliceResponse {
	#[prost(bool, tag = "1")]
	pub ok: bool,
	#[prost(string, tag = "2")]
	pub status: ::prost::alloc::string::String,
}

// Balance-check cuts an operator can confirm or give back.
#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListOpenStableCutsRequest {}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct OpenStableCut {
	/// The ledger id of the cut's row, which a review names.
	#[prost(uint64, tag = "1")]
	pub cut_id: u64,
	#[prost(string, tag = "2")]
	pub channel_id: ::prost::alloc::string::String,
	#[prost(string, tag = "3")]
	pub user_channel_id: ::prost::alloc::string::String,
	#[prost(int64, tag = "4")]
	pub cut_at_ms: i64,
	#[prost(uint64, tag = "5")]
	pub sats_deducted: u64,
	#[prost(double, tag = "6")]
	pub usd_deducted: f64,
	#[prost(double, tag = "7")]
	pub price_at_cut: f64,
	/// The channel's target and backing as the cut left them.
	#[prost(double, tag = "8")]
	pub expected_usd_after: f64,
	#[prost(uint64, tag = "9")]
	pub backing_sats_after: u64,
	/// What "not_a_spend" would give back now; 0 when it would be refused.
	#[prost(uint64, tag = "10")]
	pub give_back_sats: u64,
	#[prost(double, tag = "11")]
	pub give_back_usd: f64,
	/// True when only "spend" would be accepted now, with the reason: for good after a trade or an edit, for now while nothing can be given back.
	#[prost(bool, tag = "12")]
	pub confirm_only: bool,
	#[prost(string, tag = "13")]
	pub confirm_only_reason: ::prost::alloc::string::String,
	/// Why no review of this cut is accepted right now; empty when one is.
	#[prost(string, tag = "14")]
	pub blocked_reason: ::prost::alloc::string::String,
	/// What made the cut: "balance_check", "forward" for a payment, or "splice"; empty from a daemon that does not say.
	#[prost(string, tag = "15")]
	pub source: ::prost::alloc::string::String,
	/// Why the cut may be more than the user spent: "payment_pending", "balances_unread", "channel_not_in_report", "balances_do_not_add_up" or "splice_not_locked"; empty when the balance check has nothing to add.
	#[prost(string, tag = "16")]
	pub doubt: ::prost::alloc::string::String,
	/// True while the splice-out the cut was made beside still waits to lock; the LSP confirms the cut by itself if that splice-out turns out to have taken it.
	#[prost(bool, tag = "17")]
	pub splice_waits: bool,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ListOpenStableCutsResponse {
	#[prost(message, repeated, tag = "1")]
	pub cuts: ::prost::alloc::vec::Vec<OpenStableCut>,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ReviewStableCutRequest {
	#[prost(uint64, tag = "1")]
	pub cut_id: u64,
	/// "spend" (the cut stands) or "not_a_spend" (give it back from the user's own balance).
	#[prost(string, tag = "2")]
	pub choice: ::prost::alloc::string::String,
	#[prost(string, tag = "3")]
	pub reason: ::prost::alloc::string::String,
}

#[allow(clippy::derive_partial_eq_without_eq)]
#[derive(Clone, PartialEq, ::prost::Message)]
pub struct ReviewStableCutResponse {
	#[prost(bool, tag = "1")]
	pub ok: bool,
	#[prost(string, tag = "2")]
	pub status: ::prost::alloc::string::String,
	#[prost(uint64, tag = "3")]
	pub given_back_sats: u64,
	#[prost(double, tag = "4")]
	pub given_back_usd: f64,
	#[prost(double, tag = "5")]
	pub new_expected_usd: f64,
	#[prost(uint64, tag = "6")]
	pub new_backing_sats: u64,
}

// SC-specific REST route paths.
pub const GET_PRICE_PATH: &str = "GetPrice";
pub const LIST_STABLE_CHANNELS_PATH: &str = "ListStableChannels";
pub const EDIT_STABLE_CHANNEL_PATH: &str = "EditStableChannel";
pub const RELEASE_STABILITY_PAYMENT_PATH: &str = "ReleaseStabilityPayment";
pub const REGISTER_PUSH_PATH: &str = "RegisterPush";
pub const AUDIT_LOG_PATH: &str = "AuditLog";
pub const LDK_LOG_PATH: &str = "LdkLog";
pub const LIST_SETTLEMENT_PAYMENTS_PATH: &str = "ListSettlementPayments";
pub const LIST_CHANNEL_LEDGER_EVENTS_PATH: &str = "ListChannelLedgerEvents";
pub const QUEUE_SPLICE_IN_PATH: &str = "QueueSpliceIn";
pub const LIST_QUEUED_SPLICES_PATH: &str = "ListQueuedSplices";
pub const CANCEL_QUEUED_SPLICE_PATH: &str = "CancelQueuedSplice";
pub const LIST_OPEN_STABLE_CUTS_PATH: &str = "ListOpenStableCuts";
pub const REVIEW_STABLE_CUT_PATH: &str = "ReviewStableCut";

#[cfg(test)]
mod tests {
	use super::*;
	use prost::Message;

	#[test]
	fn release_messages_roundtrip() {
		let request = ReleaseStabilityPaymentRequest { payment_id: "pay_a".into(), decision: "not_arrived".into(), acknowledged: true };
		assert_eq!(ReleaseStabilityPaymentRequest::decode(request.encode_to_vec().as_slice()).unwrap(), request);
		let response = ReleaseStabilityPaymentResponse { ok: false, status: "confirm".into(), needs_acknowledgement: true };
		assert_eq!(ReleaseStabilityPaymentResponse::decode(response.encode_to_vec().as_slice()).unwrap(), response);
	}

	#[test]
	fn books_fields_roundtrip() {
		let info = StableChannelInfo {
			channel_id: "7c3e9a".into(),
			booked_sats: Some(50_000),
			books_state: Some("paused".into()),
			books_gap_sats: Some(20_000),
			books_gap_since_ms: Some(1_764_200_000_000),
			books_gap_kind: Some("backing".into()),
			books_checked_at_ms: Some(1_764_200_060_000),
			..Default::default()
		};
		assert_eq!(StableChannelInfo::decode(info.encode_to_vec().as_slice()).unwrap(), info);
		// A reader built before the books fields still reads the rest of the row.
		let old = StableChannelInfo { channel_id: "7c3e9a".into(), ..Default::default() };
		assert_eq!(StableChannelInfo::decode(old.encode_to_vec().as_slice()).unwrap().booked_sats, None);
	}

	#[test]
	fn stable_cut_messages_roundtrip() {
		assert_eq!(ListOpenStableCutsRequest::decode(ListOpenStableCutsRequest {}.encode_to_vec().as_slice()).unwrap(), ListOpenStableCutsRequest {});
		let list = ListOpenStableCutsResponse {
			cuts: vec![OpenStableCut {
				cut_id: 4_127,
				channel_id: "f9634c60".into(),
				user_channel_id: "189476124653200987495269098788434301048".into(),
				cut_at_ms: 1_766_400_000_000,
				sats_deducted: 100_000,
				usd_deducted: 100.0,
				price_at_cut: 100_000.0,
				expected_usd_after: 900.0,
				backing_sats_after: 900_000,
				give_back_sats: 98_039,
				give_back_usd: 99.99978,
				confirm_only: true,
				confirm_only_reason: "trade_after_cut".into(),
				blocked_reason: "check_open".into(),
				source: "forward".into(),
				doubt: "payment_pending".into(),
				splice_waits: true,
			}],
		};
		assert_eq!(ListOpenStableCutsResponse::decode(list.encode_to_vec().as_slice()).unwrap(), list);
		let request = ReviewStableCutRequest { cut_id: 4_127, choice: "not_a_spend".into(), reason: "the payment failed back".into() };
		assert_eq!(ReviewStableCutRequest::decode(request.encode_to_vec().as_slice()).unwrap(), request);
		let response = ReviewStableCutResponse { ok: true, status: "given_back".into(), given_back_sats: 98_039, given_back_usd: 99.99978, new_expected_usd: 999.99978, new_backing_sats: 998_039 };
		assert_eq!(ReviewStableCutResponse::decode(response.encode_to_vec().as_slice()).unwrap(), response);
		assert_eq!((LIST_OPEN_STABLE_CUTS_PATH, REVIEW_STABLE_CUT_PATH), ("ListOpenStableCuts", "ReviewStableCut"));
	}

	#[test]
	fn settlement_messages_roundtrip() {
		let resp = ListSettlementPaymentsResponse {
			settlements: vec![
				SettlementPayment { payment_id: "pay_a".into(), kind: "stability".into() },
				SettlementPayment { payment_id: "pay_b".into(), kind: "sync".into() },
			],
		};
		let bytes = resp.encode_to_vec();
		let decoded = ListSettlementPaymentsResponse::decode(&bytes[..]).unwrap();
		assert_eq!(decoded, resp);
		assert_eq!(decoded.settlements[0].kind, "stability");
	}

	#[test]
	fn queued_splice_messages_roundtrip() {
		let request = QueueSpliceInRequest { user_channel_id: "42".into(), counterparty_node_id: "02ab".into(), amount_sats: 50_000 };
		assert_eq!(QueueSpliceInRequest::decode(request.encode_to_vec().as_slice()).unwrap(), request);
		let queued = QueueSpliceInResponse { ok: true, status: "queued".into() };
		assert_eq!(QueueSpliceInResponse::decode(queued.encode_to_vec().as_slice()).unwrap(), queued);
		let list = ListQueuedSplicesResponse {
			splices: vec![QueuedSpliceInfo {
				user_channel_id: "42".into(),
				counterparty_node_id: "02ab".into(),
				amount_sats: 50_000,
				status: "negotiated".into(),
				attempts: 1,
				last_error: "the splice negotiation failed".into(),
				funding_txo: "bb:1".into(),
				created_at: 1,
				updated_at: 2,
				wake_sent_at: 3,
				last_attempt_at: 4,
				wake_note: "no usable push token".into(),
				pending_on_node: true,
			}],
		};
		let decoded = ListQueuedSplicesResponse::decode(list.encode_to_vec().as_slice()).unwrap();
		assert_eq!(decoded, list);
		assert!(decoded.splices[0].pending_on_node);
		assert_eq!(ListQueuedSplicesRequest::decode(ListQueuedSplicesRequest {}.encode_to_vec().as_slice()).unwrap(), ListQueuedSplicesRequest {});
		let cancel = CancelQueuedSpliceRequest { user_channel_id: "42".into(), force: true, created_at: 1, last_attempt_at: 4, funding_txo: "bb:1".into() };
		assert_eq!(CancelQueuedSpliceRequest::decode(cancel.encode_to_vec().as_slice()).unwrap(), cancel);
		let cancelled = CancelQueuedSpliceResponse { ok: false, status: "nothing to cancel".into() };
		assert_eq!(CancelQueuedSpliceResponse::decode(cancelled.encode_to_vec().as_slice()).unwrap(), cancelled);
	}

	#[test]
	fn ledger_messages_roundtrip() {
		let response = ListChannelLedgerEventsResponse {
			events: vec![ChannelLedgerEvent {
				id: 7,
				event_type: "SYNC_V1_APPLIED".into(),
				category: "stability".into(),
				severity: "info".into(),
				status: "completed".into(),
				source: "signed_sync".into(),
				completeness: "observed".into(),
				occurred_at_ms: 1,
				recorded_at_ms: 2,
				dedup_key: Some("sync:1".into()),
				before: None,
				after: Some(AccountingSnapshot { backing_sats: Some(4), native_sats: Some(2), live_receiver_sats: Some(6), ..Default::default() }),
				detail_json: "{}".into(),
				refs: vec![LedgerRef { role: "user_channel_id".into(), value: "42".into() }],
			}],
			next_cursor: Some("7".into()),
			overview: Some(ChannelLedgerOverview {
				total_events: 4,
				matching_events: 1,
				observed_events: 3,
				gap_events: 1,
				latest_accounting: Some(AccountingSnapshot {
					expected_usd: Some(5.0),
					..Default::default()
				}),
				latest_accounting_source: "channels".into(),
				..Default::default()
			}),
		};
		let decoded = ListChannelLedgerEventsResponse::decode(response.encode_to_vec().as_slice()).unwrap();
		assert_eq!(decoded, response);
	}

	#[test]
	fn ledger_overview_is_backward_compatible() {
		#[allow(clippy::derive_partial_eq_without_eq)]
		#[derive(Clone, PartialEq, ::prost::Message)]
		struct LegacyResponse {
			#[prost(message, repeated, tag = "1")]
			events: Vec<ChannelLedgerEvent>,
			#[prost(string, optional, tag = "2")]
			next_cursor: Option<String>,
		}

		let legacy = LegacyResponse { events: Vec::new(), next_cursor: Some("9".into()) };
		let modern = ListChannelLedgerEventsResponse::decode(legacy.encode_to_vec().as_slice()).unwrap();
		assert_eq!(modern.next_cursor.as_deref(), Some("9"));
		assert!(modern.overview.is_none());

		let modern = ListChannelLedgerEventsResponse {
			events: Vec::new(),
			next_cursor: Some("8".into()),
			overview: Some(ChannelLedgerOverview { total_events: 12, ..Default::default() }),
		};
		let legacy = LegacyResponse::decode(modern.encode_to_vec().as_slice()).unwrap();
		assert_eq!(legacy.next_cursor.as_deref(), Some("8"));
	}
}
