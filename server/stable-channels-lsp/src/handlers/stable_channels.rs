//! ListStableChannels handler. Reads from the in-memory StableChannelManager.

use axum::body::Bytes;
use axum::extract::State;
use axum::Extension;
use axum::response::Response;

use sc_protos::stable::{
    EditStableChannelRequest, EditStableChannelResponse, ListOpenStableCutsRequest,
    ListOpenStableCutsResponse, ListSettlementPaymentsRequest,
    ListSettlementPaymentsResponse, ListStableChannelsRequest, ListStableChannelsResponse,
    ReleaseStabilityPaymentRequest, ReleaseStabilityPaymentResponse, ReviewStableCutRequest,
    ReviewStableCutResponse, SettlementPayment, StableChannelInfo,
};
use stable_channels::db::BookedBalance;
use stable_channels::price_feeds::get_fresh_cached_price_no_fetch;

use crate::access::sessions::Caller;
use crate::handlers::{decode_body, error_response, ok_response};
use crate::stable_manager::{CutChoice, CutRefusal, EditOutcome, OpenCutNow, ReleaseOutcome};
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
    // Books below zero read as 0 here, while the check's gap is measured from the signed books, so it can pass the live balance.
    info.booked_sats = Some(u64::try_from(books.booked_user_msat).unwrap_or(0) / 1000);
    info.books_state = Some(check.state.as_str().to_owned());
    info.books_gap_sats = Some(check.gap_msat / 1000);
    info.books_gap_since_ms = check.first_seen_ms;
    info.books_gap_kind = check.gap_kind.map(|kind| kind.as_str().to_owned());
    info.books_checked_at_ms = check.checked_at_ms;
}

/// One read for every row's books; books that cannot be read are left out, so the list still answers, and the tick reports the failure.
fn books_by_channel(db: &stable_channels::db::Database) -> std::collections::HashMap<u128, BookedBalance> {
    db.booked_balances().unwrap_or_default().into_iter().map(|books| (books.user_channel_id, books)).collect()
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
    let books = books_by_channel(&state.db);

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

/// The longest reason a review may carry into the ledger.
const MAX_CUT_REVIEW_REASON_CHARS: usize = 500;

/// One open cut as the list reports it: "confirm only" when a give-back would be refused now and confirming would not.
fn open_cut_to_proto(open: OpenCutNow) -> sc_protos::stable::OpenStableCut {
    let confirm_only_reason = match (open.blocked, open.give_back_refusal) {
        (None, Some(refusal)) => refusal.status().to_owned(),
        _ => String::new(),
    };
    let cut = open.cut;
    sc_protos::stable::OpenStableCut {
        cut_id: u64::try_from(cut.id).unwrap_or(0),
        channel_id: cut.channel_id,
        user_channel_id: cut.user_channel_id,
        cut_at_ms: cut.occurred_at_ms,
        sats_deducted: cut.sats_deducted,
        usd_deducted: cut.usd_deducted,
        // The price the cut's row stored; a row without one lists 0, never a figure worked out from what the cut took.
        price_at_cut: cut.btc_price,
        expected_usd_after: cut.expected_usd_after,
        backing_sats_after: cut.backing_sats_after,
        give_back_sats: open.give_back_sats,
        give_back_usd: open.give_back_usd,
        confirm_only: !confirm_only_reason.is_empty(),
        confirm_only_reason,
        blocked_reason: open.blocked.map(|refusal| refusal.status().to_owned()).unwrap_or_default(),
        source: cut.source.unwrap_or_else(|| "balance_check".to_owned()),
        doubt: cut.doubt.unwrap_or_default(),
        splice_waits: open.splice_waits,
    }
}

/// What a review request asks for, or the answer that refuses it before anything is read.
fn cut_review_request(req: &ReviewStableCutRequest) -> Result<(i64, CutChoice, &str), String> {
    let Some(choice) = CutChoice::parse(&req.choice) else {
        return Err(format!("Unknown choice {:?}; send \"spend\" or \"not_a_spend\"", req.choice));
    };
    let reason = req.reason.trim();
    if reason.chars().count() > MAX_CUT_REVIEW_REASON_CHARS {
        return Err(format!("The reason is longer than {MAX_CUT_REVIEW_REASON_CHARS} characters"));
    }
    // An id past the ledger's range names no row.
    let cut_id = i64::try_from(req.cut_id).map_err(|_| CutRefusal::NotOpen.status().to_owned())?;
    Ok((cut_id, choice, reason))
}

/// Balance-check cuts no operator has reviewed, each with what a review would do now.
pub async fn list_open_stable_cuts(
    State(state): State<AppState>,
    body: Bytes,
) -> Response {
    if let Err(resp) = decode_body::<ListOpenStableCutsRequest>(&body) {
        return resp;
    }
    // A preview moves nothing, so it may be priced at a reading taken before the lock.
    let btc_price = get_fresh_cached_price_no_fetch();
    let open = {
        let mgr = state.stable_manager.lock().await;
        mgr.open_stable_cuts_now(state.ldk_server.as_ref() as &dyn crate::stable_manager::LdkServerCalls, btc_price).await
    };
    match open {
        Ok(open) => ok_response(ListOpenStableCutsResponse { cuts: open.into_iter().map(open_cut_to_proto).collect() }),
        Err(e) => error_response(ldk_server_client::ldk_server_grpc::error::ErrorCode::InternalServerError, e),
    }
}

/// Operator's review of one balance-check cut: confirm it, or give it back out of the user's own balance.
pub async fn review_stable_cut(
    State(state): State<AppState>,
    Extension(caller): Extension<Caller>,
    body: Bytes,
) -> Response {
    let req: ReviewStableCutRequest = match decode_body(&body) {
        Ok(r) => r,
        Err(resp) => return resp,
    };
    let (cut_id, choice, reason) = match cut_review_request(&req) {
        Ok(request) => request,
        Err(status) => return ok_response(ReviewStableCutResponse { ok: false, status, ..Default::default() }),
    };

    let outcome = {
        let mut mgr = state.stable_manager.lock().await;
        // The manager reads the price itself, with the lock held and again once the node has answered.
        mgr.review_stable_cut(
            cut_id,
            choice,
            &caller.token_id,
            reason,
            state.ldk_server.as_ref() as &dyn crate::stable_manager::LdkServerCalls,
            get_fresh_cached_price_no_fetch,
        )
        .await
    };

    ok_response(ReviewStableCutResponse {
        ok: outcome.ok(),
        status: outcome.status,
        given_back_sats: outcome.given_back_sats,
        given_back_usd: outcome.given_back_usd,
        new_expected_usd: outcome.new_expected_usd,
        new_backing_sats: outcome.new_backing_sats,
    })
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
    fn a_review_needs_a_spelled_out_choice_and_an_id_the_ledger_could_hold() {
        let request = |cut_id, choice: &str, reason: &str| ReviewStableCutRequest { cut_id, choice: choice.to_owned(), reason: reason.to_owned() };
        assert_eq!(cut_review_request(&request(4_117, "spend", " the user confirmed it ")), Ok((4_117, CutChoice::Spend, "the user confirmed it")));
        assert_eq!(cut_review_request(&request(4_117, "not_a_spend", "")), Ok((4_117, CutChoice::NotASpend, "")));
        for unclear in ["", "Spend", "not a spend", "give_back", "true"] {
            assert!(cut_review_request(&request(4_117, unclear, "")).unwrap_err().starts_with("Unknown choice"), "{unclear:?}");
        }
        assert_eq!(cut_review_request(&request(u64::MAX, "spend", "")), Err(CutRefusal::NotOpen.status().to_owned()));
        assert!(cut_review_request(&request(4_117, "spend", &"x".repeat(MAX_CUT_REVIEW_REASON_CHARS))).is_ok());
        assert!(cut_review_request(&request(4_117, "spend", &"x".repeat(MAX_CUT_REVIEW_REASON_CHARS + 1))).unwrap_err().starts_with("The reason is longer"));
    }

    #[test]
    fn the_list_says_when_a_cut_can_only_be_confirmed_and_when_it_cannot_be_reviewed_at_all() {
        let cut = stable_channels::db::OpenStableCut {
            id: 4_117,
            occurred_at_ms: 1_766_400_000_000,
            channel_id: "5d0c3e7a91b2f46c8e1a37d905bf62c4a8e3d17f6b09c25e4f8a1d3c7b6e9052".into(),
            user_channel_id: "201866329415087326954011873260549137612".into(),
            sats_deducted: 80_000,
            usd_deducted: 100.0,
            btc_price: 125_000.0,
            expected_usd_after: 900.0,
            backing_sats_after: 720_000,
            source: None,
            doubt: None,
            channel_value_sats: None,
        };
        let open = |give_back_sats, give_back_usd, give_back_refusal, blocked| OpenCutNow { cut: cut.clone(), give_back_sats, give_back_usd, give_back_refusal, blocked, splice_waits: false };
        let free = open_cut_to_proto(open(80_000, 100.0, None, None));
        assert_eq!((free.cut_id, free.cut_at_ms, free.sats_deducted, free.backing_sats_after), (4_117, 1_766_400_000_000, 80_000, 720_000));
        assert_eq!((free.usd_deducted, free.price_at_cut, free.expected_usd_after), (100.0, 125_000.0, 900.0));
        assert_eq!((free.give_back_sats, free.give_back_usd, free.confirm_only), (80_000, 100.0, false));
        assert_eq!((free.confirm_only_reason.as_str(), free.blocked_reason.as_str()), ("", ""));
        let confirm_only = open_cut_to_proto(open(0, 0.0, Some(CutRefusal::TradeAfterCut), None));
        assert!(confirm_only.confirm_only);
        assert_eq!((confirm_only.confirm_only_reason.as_str(), confirm_only.blocked_reason.as_str()), (CutRefusal::TradeAfterCut.status(), ""));
        // A give-back of under one cent is listed as none, with the reason in the daemon's own words.
        let under_one_cent = open_cut_to_proto(open(0, 0.0, Some(CutRefusal::NotCovered), None));
        assert_eq!((under_one_cent.confirm_only, under_one_cent.give_back_sats, under_one_cent.give_back_usd), (true, 0, 0.0));
        assert_eq!(under_one_cent.confirm_only_reason, "Less than one cent of this cut can be given back out of the user's balance outside the stable part right now, so nothing is given back");
        // A balance the node hides under the reserve, and a listing short of the channel's value, are confirm-only for reasons of their own.
        for (refusal, names) in [(CutRefusal::ReserveHidden, "at or under the channel reserve"), (CutRefusal::SpliceSuspected, "a splice is not locked yet or a payment is still settling")] {
            let listed = open_cut_to_proto(open(0, 0.0, Some(refusal), None));
            assert_eq!((listed.confirm_only, listed.give_back_sats, listed.blocked_reason.as_str()), (true, 0, ""), "{refusal:?}");
            assert!(listed.confirm_only_reason.contains(names) && !listed.confirm_only_reason.contains("one cent"), "{refusal:?}: {}", listed.confirm_only_reason);
        }
        let blocked = open_cut_to_proto(open(0, 0.0, Some(CutRefusal::CheckOpen), Some(CutRefusal::CheckOpen)));
        assert!(!blocked.confirm_only, "neither answer is taken, so it is not confirm-only");
        assert_eq!((blocked.confirm_only_reason.as_str(), blocked.blocked_reason.as_str()), ("", CutRefusal::CheckOpen.status()));
    }

    #[test]
    fn the_list_reports_the_price_a_cut_stored_and_never_one_worked_out_from_its_figures() {
        // The cut took the last $512.37 of the target with all 600,000 sats at $93,500; its dollars over its sats would say $85,395.
        let cut = stable_channels::db::OpenStableCut {
            id: 4_118,
            occurred_at_ms: 1_766_400_060_000,
            channel_id: "5d0c3e7a91b2f46c8e1a37d905bf62c4a8e3d17f6b09c25e4f8a1d3c7b6e9052".into(),
            user_channel_id: "201866329415087326954011873260549137612".into(),
            sats_deducted: 600_000,
            usd_deducted: 512.37,
            btc_price: 93_500.0,
            expected_usd_after: 0.0,
            backing_sats_after: 0,
            source: None,
            doubt: None,
            channel_value_sats: None,
        };
        let listed = |cut: stable_channels::db::OpenStableCut| open_cut_to_proto(OpenCutNow { cut, give_back_sats: 0, give_back_usd: 0.0, give_back_refusal: None, blocked: None, splice_waits: false });
        assert_eq!(listed(cut.clone()).price_at_cut, 93_500.0);
        // A row that stored no price lists none.
        assert_eq!(listed(stable_channels::db::OpenStableCut { btc_price: 0.0, ..cut }).price_at_cut, 0.0);
    }

    #[test]
    fn the_list_says_what_made_a_cut_and_why_it_is_in_doubt() {
        let cut = |source: Option<&str>, doubt: Option<&str>| stable_channels::db::OpenStableCut {
            id: 4_119,
            occurred_at_ms: 1_766_400_120_000,
            channel_id: "5d0c3e7a91b2f46c8e1a37d905bf62c4a8e3d17f6b09c25e4f8a1d3c7b6e9052".into(),
            user_channel_id: "201866329415087326954011873260549137612".into(),
            sats_deducted: 80_000,
            usd_deducted: 100.0,
            btc_price: 125_000.0,
            expected_usd_after: 900.0,
            backing_sats_after: 720_000,
            source: source.map(str::to_owned),
            doubt: doubt.map(str::to_owned),
            channel_value_sats: None,
        };
        for (source, doubt, splice_waits) in [(None, None, false), (Some("forward"), Some("payment_pending"), false), (None, Some("splice_not_locked"), true)] {
            let listed = open_cut_to_proto(OpenCutNow { cut: cut(source, doubt), give_back_sats: 0, give_back_usd: 0.0, give_back_refusal: None, blocked: None, splice_waits });
            assert_eq!((listed.source.as_str(), listed.doubt.as_str(), listed.splice_waits), (source.unwrap_or("balance_check"), doubt.unwrap_or(""), splice_waits));
        }
    }

    #[test]
    fn release_needs_a_spelled_out_decision() {
        assert_eq!(release_decision("arrived"), Some(true));
        assert_eq!(release_decision("not_arrived"), Some(false));
        for unclear in ["", "Arrived", "true", "false", "not arrived"] {
            assert_eq!(release_decision(unclear), None, "{unclear:?}");
        }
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
                checked_at_ms: Some(1_764_200_060_000),
                gap_kind: Some(GapKind::Backing),
                booked_msat: Some(50_000_700),
            },
            closed_at: None,
        };
        add_books(&mut info, Some(&books));
        assert_eq!((info.booked_sats, info.books_state.as_deref(), info.books_gap_sats), (Some(50_000), Some("paused"), Some(20_000)));
        assert_eq!(info.books_gap_since_ms, Some(1_764_200_000_000));
        assert_eq!(info.books_gap_kind.as_deref(), Some("backing"));
        assert_eq!(info.books_checked_at_ms, Some(1_764_200_060_000), "so a reader can tell books no longer checked");
        let mut balance = books.clone();
        balance.check.gap_kind = Some(GapKind::Balance);
        add_books(&mut info, Some(&balance));
        assert_eq!(info.books_gap_kind.as_deref(), Some("balance"));
        let mut surplus = balance.clone();
        surplus.check.gap_kind = Some(GapKind::Surplus);
        add_books(&mut info, Some(&surplus));
        assert_eq!(info.books_gap_kind.as_deref(), Some("surplus"));
        // Books below zero show as zero, while the gap is still measured from their signed figure.
        let owing = BookedBalance { booked_user_msat: -10_000_000, check: BooksCheck { gap_msat: 20_000_000, ..surplus.check.clone() }, ..surplus.clone() };
        add_books(&mut info, Some(&owing));
        assert_eq!((info.booked_sats, info.books_gap_sats), (Some(0), Some(20_000)));
        // A check written before the side was recorded names none.
        balance.check.gap_kind = None;
        add_books(&mut info, Some(&balance));
        assert_eq!(info.books_gap_kind, None);
    }

    #[test]
    fn books_that_cannot_be_read_leave_the_list_to_answer_without_them() {
        let dir = tempfile::tempdir().unwrap();
        let db = stable_channels::db::Database::open(dir.path()).unwrap();
        let uid = 189_476_124_653_200_987_495_269_098_788_434_301_048;
        let channel_id = "f9634c603646c60b0df9f07c3011708652125915c80300a9bb8fb37c9c0de05b";
        assert!(db.anchor_booked_balance(uid, channel_id, 50_000_000, 100_000, stable_channels::db::ForwardCursor::default(), serde_json::json!({})).unwrap());
        assert_eq!(books_by_channel(&db).keys().copied().collect::<Vec<_>>(), [uid]);
        rusqlite::Connection::open(dir.path().join(stable_channels::db::DB_FILENAME))
            .unwrap()
            .execute_batch("ALTER TABLE booked_balances RENAME COLUMN checked_booked_msat TO checked_booked_msat_unread;")
            .unwrap();
        assert!(db.booked_balances().is_err());
        assert!(books_by_channel(&db).is_empty());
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
