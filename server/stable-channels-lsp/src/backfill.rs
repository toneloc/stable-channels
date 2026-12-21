//! Reconcile-from-truth: on (re)connect, backfill audit records for forwards missed during the gap.

use ldk_server_client::ldk_server_grpc::api::{
    GetBalancesRequest, GetForwardedPaymentTrackingModeRequest, GetPaymentDetailsRequest,
    ListChannelsRequest, ListForwardedPaymentsRequest, ListPaymentsRequest, ListPeersRequest,
};
use ldk_server_client::ldk_server_grpc::types::{
    pending_sweep_balance, Channel, ForwardedPaymentTrackingMode, PaymentStatus,
    PendingSweepBalance,
};
use stable_channels::db::Database;
use stable_channels::ledger::LedgerEventDraft;

use crate::stable_manager::LdkServerCalls;

/// LDK Server pages payments newest-created first, but currently exposes no modified-since query.
/// Keep reconnect work bounded; reaching this limit is recorded as a ledger gap, never as complete.
const MAX_RECONSTRUCTION_PAGES: usize = 20; // LDK Node serves 50 payments a page and on-chain ones share the budget: about 1,000 rows.

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ForwardBackfillResult {
    pub emitted: usize,
    pub failure: Option<String>,
    pub incomplete: Option<String>,
    pub lost: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub struct ReconstructedCounts {
    pub channels: usize,
    pub payments: usize,
    pub forwards: usize,
    pub peers: usize,
    pub sweeps: usize,
    pub failed_scopes: usize,
    pub incomplete_scopes: usize,
    pub lost_scopes: usize,
    pub settlement_outcomes_safe: bool,
}

/// Snapshot all queryable LDK state after a stream reconnect. Payment rows are
/// deliberately payment-keyed: LDK does not expose a reliable channel
/// association for MPP/general payment history.
pub async fn reconcile_event_history(
    ldk: &dyn LdkServerCalls,
    db: &Database,
    gap_started_ms: Option<i64>,
) -> ReconstructedCounts {
    let mut counts = ReconstructedCounts::default();

    counts.settlement_outcomes_safe = match reconcile_pending_settlement_outcomes(ldk, db).await {
        Ok(()) => true,
        Err(error) => {
            scope_failed("settlement_outcomes", &error, &mut counts);
            false
        },
    };

    let mut live_channels: Vec<Channel> = Vec::new();
    match ldk.list_channels(ListChannelsRequest {}).await {
        Ok(response) => {
            live_channels = response.channels.clone();
            for channel in response.channels {
                let identity = if channel.user_channel_id.is_empty() {
                    channel.channel_id.clone()
                } else {
                    channel.user_channel_id.clone()
                };
                let mut detail = serde_json::json!({
                    "source": "reconnect_reconciliation",
                    "channel_id": channel.channel_id,
                    "user_channel_id": channel.user_channel_id,
                    "counterparty_node_id": channel.counterparty_node_id,
                    "funding_txo": channel.funding_txo.as_ref().map(|outpoint| outpoint.txid.clone()),
                    "channel_value_sats": channel.channel_value_sats,
                    "outbound_capacity_msat": channel.outbound_capacity_msat,
                    "inbound_capacity_msat": channel.inbound_capacity_msat,
                    "is_channel_ready": channel.is_channel_ready,
                    "is_usable": channel.is_usable,
                });
                if let Some(fields) = detail.as_object_mut() {
                    fields.extend(crate::channel_audit::channel_snapshot_fields(&channel));
                }
                match append_reconstructed_if_changed(
                    db,
                    "channel",
                    &identity,
                    "CHANNEL_RECONSTRUCTED",
                    detail,
                ) {
                    Ok(true) => counts.channels += 1,
                    Ok(false) => {},
                    Err(error) => {
                        scope_failed("channels", &error.to_string(), &mut counts);
                        break;
                    },
                }
            }
        },
        Err(error) => scope_failed("channels", &error.to_string(), &mut counts),
    }

    let resolve_user_channel_id = crate::observability::user_channel_id_for(&live_channels, db);
    let mut page_token = None;
    let mut payment_pages = 0usize;
    let mut seen_payment_cursors = std::collections::HashSet::new();
    loop {
        match ldk.list_payments(ListPaymentsRequest { page_token }).await {
            Ok(response) => {
                payment_pages += 1;
                for payment in response.payments {
                    let (status, ldk_status) = payment_status(payment.status);
                    stable_channels::audit::audit_event(
                        "PAYMENT_RECONSTRUCTED",
                        serde_json::json!({
                            "source": "reconnect_reconciliation",
                            "dedup_key": format!("lsp:reconstructed-payment:{}:{}:{}", payment.payment_id, payment.status, payment.latest_update_timestamp),
                            "payment_id": payment.payment_id,
                            "amount_msat": payment.amount_msat,
                            "fee_paid_msat": payment.fee_paid_msat,
                            "direction": payment.direction,
                            "status": status,
                            "ldk_status": ldk_status,
                            "latest_update_timestamp": payment.latest_update_timestamp,
                            "channel_association": "unavailable_from_ldk",
                        }),
                    );
                    if let Some(mut data) = crate::channel_audit::onchain_channel_tx_audit_data(&payment, &resolve_user_channel_id) {
                        data["source"] = serde_json::json!("reconnect_reconciliation");
                        // Share the poller's atomic observation/worklist write, including
                        // transition-aware deduplication for same-second reorgs.
                        let draft = LedgerEventDraft::from_audit_event("CHANNEL_ONCHAIN_TX", data);
                        if let Err(error) = db.append_onchain_audit_event(&draft) {
                            scope_failed("onchain_payments", &error.to_string(), &mut counts);
                        }
                    }
                    counts.payments += 1;
                }
                match response.next_page_token {
                    Some(_token) if payment_pages >= MAX_RECONSTRUCTION_PAGES => {
                        scope_incomplete(
                            "payments",
                            &format!(
                                "reconstruction stopped after {MAX_RECONSTRUCTION_PAGES} pages because LDK Server does not expose a modified-since cursor"
                            ),
                            &mut counts,
                        );
                        break;
                    },
                    Some(token) => {
                        let cursor = page_cursor_key(&token);
                        if !seen_payment_cursors.insert(cursor) {
                            scope_incomplete(
                                "payments",
                                "LDK Server repeated a payment page cursor",
                                &mut counts,
                            );
                            break;
                        }
                        page_token = Some(token);
                    },
                    None => break,
                }
            },
            Err(error) => {
                scope_failed("payments", &error.to_string(), &mut counts);
                break;
            },
        }
    }

    let forwards = backfill_forwards(ldk, db, gap_started_ms).await;
    counts.forwards = forwards.emitted;
    if let Some(error) = forwards.failure {
        scope_failed("forwards", &error, &mut counts);
    }
    if let Some(reason) = forwards.incomplete {
        scope_incomplete("forwards", &reason, &mut counts);
    }
    if let Some(reason) = forwards.lost {
        // Unrecoverable, so it is recorded but does not keep the event-stream gap open.
        counts.lost_scopes += 1;
        stable_channels::audit::audit_event(
            "RECONCILIATION_GAP_DETECTED",
            serde_json::json!({
                "source": "reconnect_reconciliation",
                "scope": "forwards",
                "reason": reason,
                "status": "partial",
                "recoverable": false,
                "gap_started_ms": gap_started_ms,
                "dedup_key": gap_started_ms.map(|start| format!("lsp:forward-retention-loss:{start}")),
            }),
        );
    }

    match ldk.list_peers(ListPeersRequest {}).await {
        Ok(response) => {
            for peer in response.peers {
                let identity = peer.node_id.clone();
                let detail = reconstructed_peer_detail(&peer.node_id, peer.is_connected);
                match append_reconstructed_if_changed(
                    db,
                    "peer",
                    &identity,
                    "PEER_RECONSTRUCTED",
                    detail,
                ) {
                    Ok(true) => counts.peers += 1,
                    Ok(false) => {},
                    Err(error) => {
                        scope_failed("peers", &error.to_string(), &mut counts);
                        break;
                    },
                }
            }
        },
        Err(error) => scope_failed("peers", &error.to_string(), &mut counts),
    }

    match ldk.get_balances(GetBalancesRequest {}).await {
        Ok(response) => {
            let mut identity_occurrences = std::collections::HashMap::new();
            for sweep in response.pending_balances_from_channel_closures {
                let base_identity = sweep_identity(&sweep);
                let occurrence = identity_occurrences
                    .entry(base_identity.clone())
                    .or_insert(0usize);
                let identity = format!("{base_identity}#{occurrence}");
                *occurrence += 1;
                let raw = serde_json::to_value(&sweep)
                    .unwrap_or_else(|_| serde_json::json!({"debug": format!("{sweep:?}")}));
                let detail = serde_json::json!({
                    "source": "reconnect_reconciliation",
                    "sweep_identity": identity,
                    "sweep": raw,
                });
                match append_reconstructed_if_changed(
                    db,
                    "sweep",
                    &identity,
                    "SWEEP_RECONSTRUCTED",
                    detail,
                ) {
                    Ok(true) => counts.sweeps += 1,
                    Ok(false) => {},
                    Err(error) => {
                        scope_failed("sweeps", &error.to_string(), &mut counts);
                        break;
                    },
                }
            }
        },
        Err(error) => scope_failed("sweeps", &error.to_string(), &mut counts),
    }

    counts
}

/// Retry terminal outcomes for protocol payments from LDK's durable payment store before live
/// dispatch resumes. This closes the fire-and-forget stream gap when SQLite rejected the original
/// PaymentSuccessful write: a successful payment cannot remain reversible in our database.
/// Top-ups booked on claim are not listed here; the manager resolves those with the cached books.
pub(crate) async fn reconcile_pending_settlement_outcomes(
    ldk: &dyn LdkServerCalls,
    db: &Database,
) -> Result<(), String> {
    let pending = db
        .list_pending_settlements()
        .map_err(|error| format!("failed to list pending settlements: {error}"))?;
    // One row LDK cannot answer for must not leave the rows after it waiting; the pass still reports the first error.
    let mut first_error = None;
    for (payment_id, kind) in pending {
        if let Err(error) = reconcile_settlement_outcome(ldk, db, &payment_id, &kind).await {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Ask LDK again about refunds marked failed whose claim still holds their id, booking any that landed after all; off the reconnect gate, as nothing waits on them.
pub(crate) async fn recheck_failed_refunds(ldk: &dyn LdkServerCalls, db: &Database) -> Result<(), String> {
    let failed = db.list_failed_refunds_to_recheck().map_err(|error| format!("failed to list failed refunds: {error}"))?;
    let mut first_error = None;
    for payment_id in failed {
        if let Err(error) = reconcile_settlement_outcome(ldk, db, &payment_id, "refund").await {
            first_error.get_or_insert(error);
        }
    }
    first_error.map_or(Ok(()), Err)
}

/// Re-checks failed refunds until LDK has answered for all of them, waiting up to `max_wait` between passes; a stop starts no new pass.
pub(crate) async fn recheck_failed_refunds_until_answered(
    ldk: &dyn LdkServerCalls,
    db: &Database,
    max_wait: std::time::Duration,
    stop: &crate::shutdown::Shutdown,
) {
    let mut wait = std::time::Duration::from_secs(1);
    while !stop.is_stopping() {
        let Err(error) = recheck_failed_refunds(ldk, db).await else { return };
        tracing::warn!("[backfill] failed refunds not all re-checked: {}; again in {:?}", error, wait);
        if !stop.sleep(wait).await {
            return;
        }
        wait = (wait * 2).min(max_wait);
    }
}

/// Persist one protocol payment's terminal outcome from LDK, recording any error with its payment id.
async fn reconcile_settlement_outcome(
    ldk: &dyn LdkServerCalls,
    db: &Database,
    payment_id: &str,
    kind: &str,
) -> Result<(), String> {
    // A refund's attempts share one id, so its outcome is read and marked only while none is being sent under it; one being sent is settled by that send's events.
    let lock = (kind == "refund").then(|| db.refund_outcome(payment_id));
    let _refunds = match lock.as_ref().map(|lock| lock.try_lock()) {
        Some(Err(_)) => {
            tracing::info!("[backfill] refund {} is being sent, so that send's events settle it", payment_id);
            return Ok(());
        },
        held => held,
    };
    let response = match ldk
        .get_payment_details(GetPaymentDetailsRequest {
            payment_id: payment_id.to_owned(),
        })
        .await
    {
        Ok(response) => response,
        Err(error) => {
            stable_channels::audit::audit_event(
                "RECONCILIATION_SETTLEMENT_LOOKUP_FAILED",
                serde_json::json!({ "payment_id": payment_id, "kind": kind, "error": error.to_string() }),
            );
            return Err(format!("failed to query pending settlement {payment_id}: {error}"));
        },
    };
    // A payment received under a refund's id is not the refund.
    let payment = if kind == "refund" { crate::revenue::sent_refund(response.payment) } else { response.payment };
    let Some(payment) = payment else {
        // LDK holds no refund under the id while none is being sent, so nothing of it is in flight.
        if kind == "refund" {
            return db.mark_refund_payment_failed(payment_id).map(|_| ()).map_err(|error| write_failed("mark_refund_payment_failed", payment_id, error));
        }
        return Ok(());
    };
    if payment.status == PaymentStatus::Failed as i32 {
        // Legacy stability rows are left to their rollback, which needs them pending.
        let (op, marked) = match kind {
            "sync" => ("mark_sync_payment_failed", db.mark_sync_payment_failed(payment_id)),
            "refund" => ("mark_refund_payment_failed", db.mark_refund_payment_failed(payment_id)),
            _ => return Ok(()),
        };
        return marked.map(|_| ()).map_err(|error| write_failed(op, payment_id, error));
    }
    if payment.status != PaymentStatus::Succeeded as i32 {
        return Ok(());
    }
    let direction = if payment.direction == 1 {
        "outbound"
    } else {
        "inbound"
    };
    // A payment to a user whose event was missed is kept for the books with no LDK call, before its row is marked, so books anchored meanwhile still wait on it; the next books pass books it before checking any channel.
    crate::stable_manager::StableChannelManager::keep_lsp_payment(db, payment_id, payment.amount_msat);
    db.mark_settlement_succeeded(
        payment_id,
        payment.amount_msat,
        payment.fee_paid_msat,
        Some(direction),
    )
    .map(|_| ())
    .map_err(|error| write_failed("mark_settlement_succeeded", payment_id, error))
}

fn write_failed(op: &str, payment_id: &str, error: rusqlite::Error) -> String {
    stable_channels::audit::audit_event(
        "DB_WRITE_FAILED",
        serde_json::json!({ "op": op, "payment_id": payment_id, "error": error.to_string() }),
    );
    format!("failed to persist the outcome of settlement {payment_id}: {error}")
}

// No address: a wallet's IP is location data and stays out of the append-only ledger.
fn reconstructed_peer_detail(node_id: &str, is_connected: bool) -> serde_json::Value {
    serde_json::json!({
        "source": "reconnect_reconciliation",
        "node_id": node_id,
        "is_connected": is_connected,
    })
}

fn append_reconstructed_if_changed(
    db: &Database,
    scope: &str,
    identity: &str,
    event_type: &str,
    detail: serde_json::Value,
) -> rusqlite::Result<bool> {
    let fingerprint = serde_json::to_string(&detail)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    let draft = LedgerEventDraft::from_audit_event(event_type, detail);
    db.append_reconstructed_event_if_changed(scope, identity, &fingerprint, &draft)
}

/// Start of the oldest one-hour bucket LDK Node still keeps as individual forwards (it keeps the current and previous bucket).
fn detailed_forward_retention_start_ms(now_ms: i64) -> i64 {
    const HOUR_MS: i64 = 3_600_000;
    (now_ms / HOUR_MS - 1) * HOUR_MS
}

/// Why forwards may be missing when the event-stream gap began before LDK Node's detailed retention, plus where retention starts.
fn forward_retention_loss(gap_started_ms: Option<i64>, now_ms: i64) -> Option<(String, i64)> {
    let retained_since = detailed_forward_retention_start_ms(now_ms);
    let started = gap_started_ms?;
    (started < retained_since).then(|| {
        (
            format!("the gap began at {started} ms but LDK Server keeps individual forwards only since {retained_since} ms; older forwards survive only as hourly totals"),
            retained_since,
        )
    })
}

fn page_cursor_key(token: &str) -> String {
    token.to_owned()
}

/// LDK Server does not expose the swept output's outpoint in every state. Once a spending
/// transaction exists its txid is stable across confirmation states; before that, channel and
/// amount are the strongest available identity. The occurrence suffix handles indistinguishable
/// same-channel/same-amount pending outputs without coupling unrelated sweeps to list positions.
fn sweep_identity(sweep: &PendingSweepBalance) -> String {
    match sweep.balance_type.as_ref() {
        Some(pending_sweep_balance::BalanceType::PendingBroadcast(balance)) => format!(
            "pending:{}:{}",
            balance.channel_id.as_deref().unwrap_or("unknown-channel"),
            balance.amount_satoshis,
        ),
        Some(pending_sweep_balance::BalanceType::BroadcastAwaitingConfirmation(balance)) => {
            if balance.latest_spending_txid.is_empty() {
                format!(
                    "broadcast:{}:{}",
                    balance.channel_id.as_deref().unwrap_or("unknown-channel"),
                    balance.amount_satoshis,
                )
            } else {
                format!("tx:{}", balance.latest_spending_txid)
            }
        },
        Some(pending_sweep_balance::BalanceType::AwaitingThresholdConfirmations(balance)) => {
            if balance.latest_spending_txid.is_empty() {
                format!(
                    "confirmed:{}:{}",
                    balance.channel_id.as_deref().unwrap_or("unknown-channel"),
                    balance.amount_satoshis,
                )
            } else {
                format!("tx:{}", balance.latest_spending_txid)
            }
        },
        None => "unknown-sweep".to_owned(),
    }
}

fn payment_status(value: i32) -> (&'static str, &'static str) {
    match value {
        value if value == PaymentStatus::Pending as i32 => ("pending", "PENDING"),
        value if value == PaymentStatus::Succeeded as i32 => ("completed", "SUCCEEDED"),
        value if value == PaymentStatus::Failed as i32 => ("failed", "FAILED"),
        _ => ("observed", "UNKNOWN"),
    }
}

fn scope_failed(scope: &str, error: &str, counts: &mut ReconstructedCounts) {
    counts.failed_scopes += 1;
    stable_channels::audit::audit_event(
        "RECONCILIATION_SCOPE_FAILED",
        serde_json::json!({
            "source": "reconnect_reconciliation",
            "scope": scope,
            "error": error,
        }),
    );
}

fn scope_incomplete(scope: &str, reason: &str, counts: &mut ReconstructedCounts) {
    counts.incomplete_scopes += 1;
    stable_channels::audit::audit_event(
        "RECONCILIATION_GAP_DETECTED",
        serde_json::json!({
            "source": "reconnect_reconciliation",
            "scope": scope,
            "reason": reason,
            "status": "partial",
        }),
    );
}

/// Page ListForwardedPayments and emit PAYMENT_FORWARDED_BACKFILL for each unseen history ID.
/// Live observations are retained separately: the pinned live event has no shared ID.
/// Audit-only: does NOT touch the peg. Pagination failures and safety stops are returned so the
/// enclosing reconciliation is marked partial instead of silently claiming complete coverage.
pub async fn backfill_forwards(
    ldk: &dyn LdkServerCalls,
    db: &Database,
    gap_started_ms: Option<i64>,
) -> ForwardBackfillResult {
    let mut result = ForwardBackfillResult::default();
    // Stats mode keeps only aggregates, so there is no per-payment history to reconcile against.
    match ldk
        .get_forwarded_payment_tracking_mode(GetForwardedPaymentTrackingModeRequest {})
        .await
    {
        Ok(response) if response.mode == ForwardedPaymentTrackingMode::Stats as i32 => {
            result.incomplete = Some(
                "LDK Server keeps only forwarding stats; set [node] forwarded_payment_tracking_mode = \"detailed\" to reconcile missed forwards"
                    .to_owned(),
            );
            return result;
        },
        Ok(_) => {},
        Err(error) => {
            result.incomplete = Some(format!(
                "could not read LDK Server's forwarded payment tracking mode: {error}"
            ));
        },
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or_default();
    result.lost = forward_retention_loss(gap_started_ms, now_ms).map(|(reason, _)| reason);
    let mut page_token = None;
    let mut pages = 0usize;
    let mut seen_cursors = std::collections::HashSet::new();
    let mut unidentified = Vec::new();
    'pages: loop {
        let resp = match ldk
            .list_forwarded_payments(ListForwardedPaymentsRequest { page_token })
            .await
        {
            Ok(r) => r,
            Err(e) => {
                result.failure = Some(e.to_string());
                break;
            }
        };
        pages += 1;
        for fp in &resp.forwarded_payments {
            let mut detail = serde_json::json!({
                "forwarded_payment_id": (!fp.id.is_empty()).then(|| fp.id.clone()),
                "prev_channel_id": fp.prev_channel_id,
                "next_channel_id": fp.next_channel_id,
                "prev_user_channel_id": fp.prev_user_channel_id,
                "next_user_channel_id": fp.next_user_channel_id,
                "prev_node_id": fp.prev_node_id,
                "next_node_id": fp.next_node_id,
                "outbound_amount_msat": fp.outbound_amount_forwarded_msat,
                "total_fee_msat": fp.total_fee_earned_msat,
                "skimmed_fee_msat": fp.skimmed_fee_msat,
            });
            if fp.forwarded_at_timestamp > 0 {
                detail["occurred_at_ms"] = serde_json::json!(fp.forwarded_at_timestamp.saturating_mul(1000));
            }
            if fp.id.is_empty() {
                // A timestamp/route/value is not a durable identity either. Preserve
                // the returned evidence as a gap snapshot, not invented payments
                // which would either collapse repeats or grow on every reconnect.
                unidentified.push(detail);
                result.incomplete.get_or_insert_with(||
                    "forward history contains rows without durable IDs; distinct payments and replays cannot be identified".to_owned());
                continue;
            }
            let draft = LedgerEventDraft::from_audit_event("PAYMENT_FORWARDED_BACKFILL", detail);
            match db.append_forwarded_event_if_unseen(&fp.id, &draft) {
                Ok(true) => result.emitted += 1,
                Ok(false) => {},
                Err(error) => {
                    result.failure = Some(format!(
                        "failed to persist forwarded-payment reconstruction: {error}"
                    ));
                    break 'pages;
                },
            }
        }
        match resp.next_page_token {
            Some(_) if pages >= MAX_RECONSTRUCTION_PAGES => {
                result.incomplete = Some(format!(
                    "reconstruction stopped after {MAX_RECONSTRUCTION_PAGES} pages"
                ));
                break;
            },
            Some(token) => {
                let cursor = page_cursor_key(&token);
                if !seen_cursors.insert(cursor) {
                    result.incomplete =
                        Some("LDK Server repeated a forwarded-payment page cursor".to_owned());
                    break;
                }
                page_token = Some(token);
            },
            None => break,
        }
    }
    if !unidentified.is_empty() {
        unidentified.sort_by_cached_key(serde_json::Value::to_string);
        if let Err(error) = append_reconstructed_if_changed(
            db,
            "forward_history_missing_ids",
            "ldk_history",
            "FORWARD_HISTORY_IDENTITY_GAP",
            serde_json::json!({
                "source": "reconnect_reconciliation",
                "scope": "forwards",
                "reason": "missing_durable_history_ids",
                "unique_payment_count": null,
                "observations": unidentified,
            }),
        ) {
            result.failure = Some(format!("failed to persist unidentified forward-history evidence: {error}"));
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-09-24T10:30:00Z
    const HALF_PAST_TEN: i64 = 1_790_245_800_000;

    #[test]
    fn detailed_retention_starts_at_the_previous_hour_boundary() {
        assert_eq!(detailed_forward_retention_start_ms(HALF_PAST_TEN), HALF_PAST_TEN - 5_400_000);
    }

    #[test]
    fn only_gaps_older_than_retention_lose_forwards() {
        assert!(forward_retention_loss(None, HALF_PAST_TEN).is_none());
        assert!(forward_retention_loss(Some(HALF_PAST_TEN - 4_500_000), HALF_PAST_TEN).is_none(), "09:15 is still held");
        let (reason, retained_since) = forward_retention_loss(Some(HALF_PAST_TEN - 5_460_000), HALF_PAST_TEN).unwrap();
        assert_eq!(retained_since, HALF_PAST_TEN - 5_400_000);
        assert!(reason.contains("hourly"));
    }

    #[test]
    fn reconstructed_peers_keep_the_address_out_of_the_ledger() {
        let detail = reconstructed_peer_detail("node", true);
        assert!(detail.get("address").is_none());
        assert_eq!(detail["node_id"], "node");
        assert_eq!(detail["is_connected"], true);
    }

    #[tokio::test]
    async fn a_settlement_ldk_cannot_answer_for_does_not_stop_the_rows_after_it() {
        use ldk_server_client::ldk_server_grpc::types::Payment;
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        for (payment_id, kind) in [("1-unanswered-sync", "sync"), ("2-failed-sync", "sync"), ("3-settled-refund", "refund")] {
            db.record_settlement(payment_id, kind).unwrap();
        }
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        ldk.payments.lock().unwrap().extend([
            Payment { payment_id: "2-failed-sync".into(), status: PaymentStatus::Failed as i32, direction: 1, ..Default::default() },
            Payment { payment_id: "3-settled-refund".into(), status: PaymentStatus::Succeeded as i32, direction: 1, amount_msat: Some(5_000), ..Default::default() },
        ]);
        ldk.payment_lookup_failures.store(1, std::sync::atomic::Ordering::SeqCst);
        stable_channels::audit::enable_test_capture();
        let result = reconcile_pending_settlement_outcomes(&ldk, &db).await;
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        let error = result.expect_err("the pass is still incomplete");
        assert!(error.contains("1-unanswered-sync"), "{error}");
        assert!(rows.iter().any(|(name, data)| name == "RECONCILIATION_SETTLEMENT_LOOKUP_FAILED" && data["payment_id"] == "1-unanswered-sync"));
        assert_eq!(db.list_pending_settlements().unwrap(), vec![("1-unanswered-sync".to_owned(), "sync".to_owned())]);
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        let outcome = |id: &str| conn.query_row("SELECT outcome FROM settlement_payments WHERE payment_id = ?1", [id], |row| row.get::<_, String>(0)).unwrap();
        assert_eq!((outcome("2-failed-sync"), outcome("3-settled-refund")), ("failed".to_owned(), "succeeded".to_owned()), "the rows after it are settled");
    }

    #[tokio::test]
    async fn a_failed_refund_ldk_cannot_answer_for_does_not_hold_live_events() {
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (_, refund) = stable_channels::trade::trade_fee_refund_preimage("trade-unanswered");
        db.claim_trade_fee_refund("trade-unanswered", 5_000, "02aa", 100, Some(&refund)).unwrap();
        db.record_trade_fee_refund_payment("trade-unanswered", &refund).unwrap();
        assert!(db.mark_refund_payment_failed(&refund).unwrap());
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        ldk.payment_lookup_failures.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        stable_channels::audit::enable_test_capture();
        reconcile_pending_settlement_outcomes(&ldk, &db).await.expect("a failed refund is not in the reconnect pass");
        assert_eq!(ldk.payment_lookups.load(std::sync::atomic::Ordering::SeqCst), 0, "nor asked about there");
        let error = recheck_failed_refunds(&ldk, &db).await.expect_err("its own re-check asks again later");
        let rows = stable_channels::audit::drain_test_capture();
        stable_channels::audit::disable_test_capture();
        assert!(error.contains(&refund), "{error}");
        assert!(rows.iter().any(|(name, data)| name == "RECONCILIATION_SETTLEMENT_LOOKUP_FAILED" && data["payment_id"] == refund.as_str()));
        assert_eq!(db.list_failed_refunds_to_recheck().unwrap(), vec![refund.clone()], "it is read again next re-check");
        assert!(db.retake_failed_trade_fee_refund("trade-unanswered", &refund, &refund, 100, 200).unwrap());
        let error = reconcile_pending_settlement_outcomes(&ldk, &db).await.expect_err("a refund being resent still holds them");
        assert!(error.contains(&refund), "{error}");
    }

    #[tokio::test(start_paused = true)]
    async fn failed_refunds_are_asked_about_again_until_ldk_answers_and_one_that_landed_is_booked() {
        use ldk_server_client::ldk_server_grpc::types::Payment;
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (_, refund) = stable_channels::trade::trade_fee_refund_preimage("trade-late-success");
        db.claim_trade_fee_refund("trade-late-success", 5_000, "02aa", 100, Some(&refund)).unwrap();
        db.record_trade_fee_refund_payment("trade-late-success", &refund).unwrap();
        assert!(db.mark_refund_payment_failed(&refund).unwrap());
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        ldk.payments.lock().unwrap().push(Payment { payment_id: refund.clone(), status: PaymentStatus::Succeeded as i32, direction: 1, amount_msat: Some(5_000), ..Default::default() });
        ldk.payment_lookup_failures.store(3, std::sync::atomic::Ordering::SeqCst);
        let stop = crate::shutdown::Shutdown::default();
        let started = tokio::time::Instant::now();
        recheck_failed_refunds_until_answered(&ldk, &db, std::time::Duration::from_secs(2), &stop).await;
        assert_eq!(tokio::time::Instant::now() - started, std::time::Duration::from_secs(1 + 2 + 2), "1 s, then doubling up to the most it waits");
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        let outcome: String = conn.query_row("SELECT outcome FROM settlement_payments WHERE payment_id = ?1", [&refund], |row| row.get(0)).unwrap();
        assert_eq!(outcome, "succeeded", "a resend that landed after its failure was marked is booked");
        assert!(db.list_failed_refunds_to_recheck().unwrap().is_empty());

        // A stop ends its wait and starts no new pass.
        let (_, refund) = stable_channels::trade::trade_fee_refund_preimage("trade-stopping");
        db.claim_trade_fee_refund("trade-stopping", 5_000, "02aa", 100, Some(&refund)).unwrap();
        db.record_trade_fee_refund_payment("trade-stopping", &refund).unwrap();
        assert!(db.mark_refund_payment_failed(&refund).unwrap());
        ldk.payment_lookup_failures.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        let asked = ldk.payment_lookups.load(std::sync::atomic::Ordering::SeqCst);
        let stopping = stop.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(1_500)).await;
            stopping.begin();
        });
        let started = tokio::time::Instant::now();
        recheck_failed_refunds_until_answered(&ldk, &db, std::time::Duration::from_secs(60), &stop).await;
        assert_eq!(tokio::time::Instant::now() - started, std::time::Duration::from_millis(1_500), "the stop ends the wait at once");
        assert_eq!(ldk.payment_lookups.load(std::sync::atomic::Ordering::SeqCst) - asked, 2, "no pass starts after the stop");
    }

    #[tokio::test]
    async fn a_payment_received_under_a_refunds_id_marks_the_refund_failed() {
        use ldk_server_client::ldk_server_grpc::types::{Payment, PaymentDirection};
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (_, refund) = stable_channels::trade::trade_fee_refund_preimage("trade-taken");
        db.claim_trade_fee_refund("trade-taken", 5_000, "02aa", 100, Some(&refund)).unwrap();
        db.record_trade_fee_refund_payment("trade-taken", &refund).unwrap();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        ldk.payments.lock().unwrap().push(Payment { payment_id: refund.clone(), status: PaymentStatus::Succeeded as i32, direction: PaymentDirection::Inbound as i32, amount_msat: Some(1), ..Default::default() });
        reconcile_pending_settlement_outcomes(&ldk, &db).await.unwrap();
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        let outcome: String = conn.query_row("SELECT outcome FROM settlement_payments WHERE payment_id = ?1", [&refund], |row| row.get(0)).unwrap();
        assert_eq!(outcome, "failed", "the refund never left");
    }

    #[tokio::test]
    async fn a_refund_being_sent_is_left_to_that_send_and_never_waited_for() {
        use ldk_server_client::ldk_server_grpc::types::Payment;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        let (_, refund) = stable_channels::trade::trade_fee_refund_preimage("trade-sending");
        db.claim_trade_fee_refund("trade-sending", 5_000, "02aa", 100, Some(&refund)).unwrap();
        let ldk = crate::stable_manager::tests::FakeLdkServer::new(vec![]);
        // LDK still holds the failed first attempt while the retake's resend is on its way.
        ldk.payments.lock().unwrap().push(Payment { payment_id: refund.clone(), status: PaymentStatus::Failed as i32, direction: 1, ..Default::default() });
        let conn = rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME)).unwrap();
        let outcome = || conn.query_row("SELECT outcome FROM settlement_payments WHERE payment_id = ?1", [&refund], |row| row.get::<_, String>(0)).unwrap();
        let refund_lock = db.refund_outcome(&refund);
        let sending = refund_lock.lock().await;
        let other_lock = db.refund_outcome("another-trades-refund");
        let _other_sending = other_lock.lock().await;
        tokio::time::timeout(std::time::Duration::from_secs(5), reconcile_pending_settlement_outcomes(&ldk, &db))
            .await
            .expect("the pass never waits for a refund being sent")
            .unwrap();
        assert_eq!(outcome(), "pending", "LDK may still hold the failed first attempt, so nothing is marked");
        assert_eq!(ldk.payment_lookups.load(std::sync::atomic::Ordering::SeqCst), 0);
        drop(sending);
        reconcile_pending_settlement_outcomes(&ldk, &db).await.unwrap();
        assert_eq!(outcome(), "failed", "once its send is done, LDK is asked, whatever another refund's send is doing");
    }
}
