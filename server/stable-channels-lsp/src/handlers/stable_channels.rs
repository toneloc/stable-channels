//! ListStableChannels handler. Reads from the in-memory StableChannelManager.

use axum::body::Bytes;
use axum::extract::State;
use axum::Extension;
use axum::response::Response;

use sc_protos::stable::{
    EditStableChannelRequest, EditStableChannelResponse, ListSettlementPaymentsRequest,
    ListSettlementPaymentsResponse, ListStableChannelsRequest, ListStableChannelsResponse,
    BooksOrderQuestion, ReleaseStabilityPaymentRequest, ReleaseStabilityPaymentResponse, SettlementPayment,
    StableChannelInfo,
};
use stable_channels::db::{BookedBalance, OrderQuestion};
use stable_channels::price_feeds::get_fresh_cached_price_no_fetch;

use crate::access::sessions::Caller;
use crate::handlers::{decode_body, error_response, ok_response};
use crate::stable_manager::{EditOutcome, ReleaseOutcome};
use crate::state::AppState;

fn to_proto_locations(rows: Vec<stable_channels::db::PeerLocationRecord>) -> Vec<sc_protos::stable::PeerLocation> {
    rows.into_iter()
        .map(|row| sc_protos::stable::PeerLocation {
            ip: row.ip,
            country_code: row.country_code.unwrap_or_default(),
            country_name: row.country_name.unwrap_or_default(),
            first_seen_at: row.first_seen_at,
            last_seen_at: row.last_seen_at,
        })
        .collect()
}

/// A stable user's latest sightings; none while recording is off, whatever an earlier run stored.
fn recent_locations(db: &stable_channels::db::Database, record_ips: bool, node_id: &str) -> Vec<sc_protos::stable::PeerLocation> {
    if !record_ips {
        return Vec::new();
    }
    to_proto_locations(db.recent_peer_locations(node_id, 10).unwrap_or_default())
}

/// Fills a channel's books fields from its open books; a channel without books leaves them empty.
fn add_books(info: &mut StableChannelInfo, books: Option<&BookedBalance>) {
    let Some(books) = books else { return };
    let check = &books.check;
    info.booked_sats = Some(books.booked_user_msat / 1000);
    info.books_state = Some(check.state.as_str().to_owned());
    info.books_gap_sats = Some(check.gap_msat / 1000);
    info.books_gap_since_ms = check.first_seen_ms;
    info.books_gap_kind = check.gap_kind.map(|kind| kind.as_str().to_owned());
}

fn to_proto_question(q: &OrderQuestion) -> BooksOrderQuestion {
    BooksOrderQuestion {
        id: q.id,
        kind: q.kind.clone(),
        state: q.state.clone(),
        version: q.version,
        missed_spent_msat: q.missed.spent_msat,
        missed_received_msat: q.missed.received_msat,
        outstanding_spent_msat: q.outstanding.spent_msat,
        outstanding_received_msat: q.outstanding.received_msat,
        window_from_event_id: q.from_event_id,
        created_ms: q.created_ms,
        opened_ms: q.opened_ms,
        settled: q.detail["settled"].as_bool().unwrap_or(false),
    }
}

pub async fn list_stable_channels(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    body: Bytes,
) -> Response {
    if let Err(resp) = decode_body::<ListStableChannelsRequest>(&body) {
        return resp;
    }

    let latest_price = get_fresh_cached_price_no_fetch();
    // One read for every row; a missing entry reports 0 so old readers see nothing new.
    let created_at = state.db.channel_created_at().unwrap_or_default();
    // One read for every row's books; books that cannot be read are left out, and the tick reports the failure.
    let books: std::collections::HashMap<u128, BookedBalance> =
        state.db.booked_balances().unwrap_or_default().into_iter().map(|books| (books.user_channel_id, books)).collect();
    // One read of the live order questions, grouped by channel; a failed read shows none.
    let mut questions: std::collections::HashMap<u128, Vec<BooksOrderQuestion>> = std::collections::HashMap::new();
    for q in state.db.books_order_questions(None, true).unwrap_or_default() {
        questions.entry(q.user_channel_id).or_default().push(to_proto_question(&q));
    }

    // Where a user connects from is peer data: it needs peers:read.
    let may_see_locations = sc_protos::access::allows(&caller.permissions, "peers:read");
    let mgr = state.stable_manager.lock().await;
    let channels = mgr
        .stable_channels
        .iter()
        .map(|sc| {
            let mut info = StableChannelInfo {
                channel_id: sc.channel_id.to_string(),
                counterparty: sc.counterparty.to_string(),
                expected_usd: sc.expected_usd.0,
                expected_msats: sc.backing_sats.saturating_mul(1_000),
                latest_price,
                note: sc.note.clone().unwrap_or_default(),
                is_stable_receiver: sc.is_stable_receiver,
                user_channel_id: format!("{}", sc.user_channel_id),
                recent_locations: recent_locations(&state.db, state.geoip_record_ips && may_see_locations, &sc.counterparty.to_string()),
                created_at: created_at.get(&sc.user_channel_id.to_string()).copied().unwrap_or(0),
                ..Default::default()
            };
            add_books(&mut info, books.get(&sc.user_channel_id));
            info.books_order_questions = questions.remove(&sc.user_channel_id).unwrap_or_default();
            info
        })
        .collect::<Vec<_>>();
    drop(mgr);

    ok_response(ListStableChannelsResponse { channels })
}

pub async fn edit_stable_channel(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: EditStableChannelRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let btc_price = get_fresh_cached_price_no_fetch();

    let EditOutcome { ok, status } = {
        let mut mgr = state.stable_manager.lock().await;
        mgr.edit_stable_channel(
            &req.channel_id,
            req.expected_usd,
            req.note,
            state.ldk_server.as_ref() as &dyn crate::stable_manager::LdkServerCalls,
            btc_price,
        )
        .await
    };

    ok_response(EditStableChannelResponse { ok, status })
}

/// Whether a release counts the payment as arrived; None for anything but the two spelled-out answers, so an empty request can never drop a payment.
fn release_decision(decision: &str) -> Option<bool> {
    match decision {
        "arrived" => Some(true),
        "not_arrived" => Some(false),
        _ => None,
    }
}

/// Operator's decision about a stability payment the node will not report on.
pub async fn release_stability_payment(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    let req: ReleaseStabilityPaymentRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };

    let Some(arrived) = release_decision(&req.decision) else {
        let status = format!("Unknown decision {:?}; send \"arrived\" or \"not_arrived\"", req.decision);
        return ok_response(ReleaseStabilityPaymentResponse { ok: false, status, needs_acknowledgement: false });
    };
    let btc_price = get_fresh_cached_price_no_fetch();

    let ReleaseOutcome { ok, status, needs_acknowledgement } = {
        let mut mgr = state.stable_manager.lock().await;
        mgr.release_stability_payment(
            &req.payment_id,
            arrived,
            req.acknowledged,
            state.ldk_server.as_ref() as &dyn crate::stable_manager::LdkServerCalls,
            btc_price,
        )
        .await
    };

    ok_response(ReleaseStabilityPaymentResponse { ok, status, needs_acknowledgement })
}

pub async fn list_settlement_payments(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    if let Err(resp) = decode_body::<ListSettlementPaymentsRequest>(&body) {
        return resp;
    }

    let rows = match state.db.list_settlements() {
        Ok(r) => r,
        Err(e) => {
            return error_response(
                ldk_server_client::ldk_server_grpc::error::ErrorCode::InternalServerError,
                format!("list_settlements failed: {}", e),
            )
        }
    };

    let settlements = rows
        .into_iter()
        .map(|(payment_id, kind)| SettlementPayment { payment_id, kind })
        .collect::<Vec<_>>();

    ok_response(ListSettlementPaymentsResponse { settlements })
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message;
    use stable_channels::db::PeerLocationRecord;

    #[test]
    fn release_needs_a_spelled_out_decision() {
        assert_eq!(release_decision("arrived"), Some(true));
        assert_eq!(release_decision("not_arrived"), Some(false));
        for unclear in ["", "Arrived", "true", "false", "not arrived"] {
            assert_eq!(release_decision(unclear), None, "{unclear:?}");
        }
    }

    #[tokio::test]
    async fn the_list_shows_only_live_questions_each_under_its_channel() {
        use stable_channels::db::{BookChange, BookReason, ForwardCursor, ForwardSeen, OrderSide, OrderSides, Seen};
        let _guard = crate::stable_manager::tests::AUDIT_TEST_GUARD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let fake = crate::access::testing::FakeLdk::new();
        let state = crate::access::testing::offline_state(dir.path(), &fake);
        let (first, second) = (123_456_789_012_345_678_901_234_567_890u128, 98_765_432_109_876_543_210_987_654_321u128);
        let catch_up = |uid: u128, spent_msat: u64, cursor: ForwardCursor| {
            let change = BookChange {
                user_channel_id: uid,
                delta_msat: -(spent_msat as i64),
                reason: BookReason::ForwardCatchUp,
                evidence: format!("{}:{}", cursor.spent_count, cursor.spent_msat),
                cursor: Some(cursor),
                channel_value_sats: None,
                detail: serde_json::json!({}),
                peer_channels: None,
            };
            state.db.book_catch_up(&change, OrderSides { spent_msat, received_msat: 0 }).unwrap();
        };
        for uid in [first, second] {
            assert!(state.db.anchor_booked_balance(uid, &format!("chan{}", uid % 1000), 50_000_000, 100_000, 1, ForwardCursor::default(), serde_json::json!({})).unwrap());
        }
        catch_up(first, 1_000, ForwardCursor { spent_msat: 1_000, spent_count: 1, ..Default::default() });
        // Its event comes, so the first question closes and the next catch-up opens another.
        state.db.book_forward(&[], &[ForwardSeen { user_channel_id: first, side: OrderSide::Spent, seen: Seen::Covered(1_000), received_ms: 1 }]).unwrap();
        catch_up(first, 2_000, ForwardCursor { spent_msat: 3_000, spent_count: 2, ..Default::default() });
        catch_up(second, 4_000, ForwardCursor { spent_msat: 4_000, spent_count: 1, ..Default::default() });
        assert_eq!(state.db.books_order_questions(None, false).unwrap().len(), 3);
        {
            let mut mgr = state.stable_manager.lock().await;
            for uid in [first, second] {
                mgr.stable_channels.push(stable_channels::types::StableChannel { user_channel_id: uid, ..Default::default() });
            }
        }
        let caller = Caller { session_id: String::new(), token_id: String::new(), token: String::new(), permissions: Vec::new(), ldk: state.ldk_server.clone() };
        let response = list_stable_channels(State(state), Extension(caller), Bytes::new()).await;
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let listed: Vec<(String, Vec<(String, u64)>)> = ListStableChannelsResponse::decode(bytes)
            .unwrap()
            .channels
            .into_iter()
            .map(|c| (c.user_channel_id, c.books_order_questions.into_iter().map(|q| (q.state, q.missed_spent_msat)).collect()))
            .collect();
        assert_eq!(listed, vec![(first.to_string(), vec![("waiting".to_owned(), 2_000)]), (second.to_string(), vec![("waiting".to_owned(), 4_000)])]);
    }

    #[test]
    fn the_list_reports_each_channels_books() {
        use stable_channels::db::{BooksCheck, CheckState, ForwardCursor, GapDirection, GapKind};
        let mut info = StableChannelInfo { channel_id: "c".into(), ..Default::default() };
        add_books(&mut info, None);
        assert_eq!((info.booked_sats, info.books_state.as_deref(), info.books_gap_sats), (None, None, None), "no books yet");
        assert_eq!(info.books_gap_kind, None);
        let books = BookedBalance {
            user_channel_id: 42,
            channel_id: "c".into(),
            booked_user_msat: 50_000_700,
            channel_value_sats: 100_000,
            cursor: ForwardCursor::default(),
            check: BooksCheck {
                state: CheckState::Paused,
                direction: Some(GapDirection::Below),
                gap_msat: 20_000_400,
                first_seen_ms: Some(1_764_200_000_000),
                sightings: 2,
                accepted_gap_msat: 0,
                accepted_backing_gap_msat: 0,
                checked_at_ms: Some(1_764_200_060_000),
                gap_kind: Some(GapKind::Backing),
                booked_msat: Some(50_000_700),
            },
            closed_at: None,
            peer_channels: Some(1),
        };
        add_books(&mut info, Some(&books));
        assert_eq!((info.booked_sats, info.books_state.as_deref(), info.books_gap_sats), (Some(50_000), Some("paused"), Some(20_000)));
        assert_eq!(info.books_gap_since_ms, Some(1_764_200_000_000));
        assert_eq!(info.books_gap_kind.as_deref(), Some("backing"));
        let mut balance = books.clone();
        balance.check.gap_kind = Some(GapKind::Balance);
        add_books(&mut info, Some(&balance));
        assert_eq!(info.books_gap_kind.as_deref(), Some("balance"));
        let mut surplus = balance.clone();
        surplus.check.gap_kind = Some(GapKind::Surplus);
        add_books(&mut info, Some(&surplus));
        assert_eq!(info.books_gap_kind.as_deref(), Some("surplus"));
        // A check written before the side was recorded names none.
        balance.check.gap_kind = None;
        add_books(&mut info, Some(&balance));
        assert_eq!(info.books_gap_kind, None);
    }

    #[test]
    fn the_list_reports_each_channels_order_questions() {
        let q = OrderQuestion {
            id: 41,
            user_channel_id: 42,
            channel_id: "c".into(),
            kind: "forward".into(),
            state: "open".into(),
            version: 3,
            missed: stable_channels::db::OrderSides { spent_msat: 2_500_000, received_msat: 10_000_000 },
            outstanding: stable_channels::db::OrderSides { spent_msat: 1_000_000, received_msat: 10_000_000 },
            from_event_id: Some(1_207),
            clean_passes: 2,
            ticks_waiting: 2,
            closed_reason: None,
            detail: serde_json::json!({ "settled": true }),
            created_ms: 1_765_800_000_000,
            opened_ms: Some(1_765_800_120_000),
            closed_ms: None,
        };
        let proto = to_proto_question(&q);
        assert_eq!((proto.id, proto.state.as_str(), proto.version, proto.settled), (41, "open", 3, true));
        assert_eq!((proto.outstanding_spent_msat, proto.outstanding_received_msat, proto.missed_spent_msat), (1_000_000, 10_000_000, 2_500_000));
        assert_eq!((proto.window_from_event_id, proto.opened_ms), (Some(1_207), Some(1_765_800_120_000)));
        let waiting = OrderQuestion { state: "waiting".into(), opened_ms: None, detail: serde_json::json!({}), ..q };
        assert_eq!((to_proto_question(&waiting).settled, to_proto_question(&waiting).opened_ms), (false, None));
    }

    #[test]
    fn locations_map_to_proto_and_old_readers_ignore_them() {
        let rows = vec![PeerLocationRecord {
            ip: "1.2.3.4".into(),
            country_code: Some("IN".into()),
            country_name: Some("India".into()),
            first_seen_at: 10,
            last_seen_at: 20,
        }];
        let info = StableChannelInfo { channel_id: "c".into(), recent_locations: to_proto_locations(rows), ..Default::default() };
        assert_eq!(info.recent_locations[0].country_code, "IN");
        assert_eq!(info.recent_locations[0].last_seen_at, 20);
        // An old reader's struct is the same message without field 9: decoding must still succeed.
        #[derive(Clone, PartialEq, prost::Message)]
        struct OldInfo {
            #[prost(string, tag = "1")]
            channel_id: String,
        }
        assert_eq!(OldInfo::decode(info.encode_to_vec().as_slice()).unwrap().channel_id, "c");
    }

    #[test]
    fn no_locations_are_served_while_recording_is_off() {
        let dir = tempfile::tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        db.record_peer_sighting("wallet", "1.2.3.4", None, 10).unwrap();
        assert_eq!(recent_locations(&db, true, "wallet").len(), 1);
        assert!(recent_locations(&db, false, "wallet").is_empty());
    }
}
