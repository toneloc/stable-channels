//! The LSP's booked user balance per channel: LDK's forwarding totals, booking forwards and catch-ups, and the check against the live balance.

use std::collections::HashMap;

use ldk_server_client::error::{LdkServerError, LdkServerErrorCode};
use ldk_server_client::ldk_server_grpc::api::ListChannelForwardingStatsRequest;
use ldk_server_client::ldk_server_grpc::types::{Channel, ChannelForwardingStats};
use stable_channels::db::{BooksCheck, CheckState, ForwardCursor, GapDirection, GapKind};

use crate::stable_manager::LdkServerCalls;

/// LDK's inbound leg is what the user spent and its outbound leg is what the user received.
pub fn cursor_from_stats(stats: &ChannelForwardingStats) -> ForwardCursor {
    ForwardCursor {
        spent_msat: stats.total_inbound_amount_msat,
        received_msat: stats.total_outbound_amount_msat,
        spent_count: stats.inbound_payments_forwarded,
        received_count: stats.outbound_payments_forwarded,
    }
}

/// More pages than this means the listing does not end.
const MAX_FORWARDING_STATS_PAGES: usize = 1_000;

/// Every channel's forwarding totals by channel id, read page by page.
pub async fn forwarding_totals(
    ldk: &dyn LdkServerCalls,
) -> Result<HashMap<String, ForwardCursor>, LdkServerError> {
    let mut totals = HashMap::new();
    let mut page_token: Option<String> = None;
    for _ in 0..MAX_FORWARDING_STATS_PAGES {
        let page = ldk.list_channel_forwarding_stats(ListChannelForwardingStatsRequest { page_token: page_token.clone() }).await?;
        for stats in &page.stats {
            totals.insert(stats.channel_id.clone(), cursor_from_stats(stats));
        }
        match page.next_page_token {
            None => return Ok(totals),
            Some(token) if page_token.as_ref() == Some(&token) => {
                return Err(LdkServerError::new(LdkServerErrorCode::InternalError, "forwarding stats page token repeated"));
            }
            Some(token) => page_token = Some(token),
        }
    }
    Err(LdkServerError::new(LdkServerErrorCode::InternalError, "forwarding stats listing did not end"))
}

/// The longest the books wait on LDK in one tick or one event, so a slow node holds up main's next work by no more than this.
pub(crate) const BOOKS_READ_BUDGET: std::time::Duration = std::time::Duration::from_secs(10);

/// While a books read has run out, only every this many regular ticks asks LDK anything for the books, so a node that hangs costs the lock nothing on the ticks between.
pub(crate) const BOOKS_STALLED_PROBE_EVERY: u32 = 5;

/// How long the probe a stalled tick makes waits on one page of the totals; once LDK answers, even with an error, the step runs.
pub(crate) const BOOKS_STALLED_PROBE_BUDGET: std::time::Duration = std::time::Duration::from_secs(2);

/// How old a saved check may grow before a check that changed nothing writes its time again, so readers can tell books that are no longer checked; the GUI shows books unchecked for three of these as not checked.
pub(crate) const BOOKS_CHECK_REFRESH_MS: i64 = 10 * 60 * 1000;

/// The books-only LDK reads, each made only after main's writes for the same step: each is cut off at its budget, and once one runs out the reads an event makes are skipped, and a tick's books step runs only after a short probe LDK answers, every few ticks, until a tick's read succeeds, whose catch-up books the counted forwards from the totals. A clone shares the same state.
#[derive(Default, Clone)]
pub(crate) struct BooksReads {
    ran_out: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// When each payment from the LSP was last asked about, by a count that only grows, so a pass that cannot ask them all asks those asked longest ago first.
    asked: std::sync::Arc<std::sync::Mutex<(u64, std::collections::HashMap<String, u64>)>>,
}

impl BooksReads {
    /// When books-only reads that start now must give up.
    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        tokio::time::Instant::now() + BOOKS_READ_BUDGET
    }

    /// Whether a read ran out since a tick's read last succeeded, so an event's reads are skipped.
    pub(crate) fn stalled(&self) -> bool {
        self.ran_out.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A books-only LDK read cut off at `deadline`; a read past it comes back as an error, which the books log and skip.
    pub(crate) async fn within<T>(
        &self,
        deadline: tokio::time::Instant,
        read: impl std::future::Future<Output = Result<T, LdkServerError>>,
    ) -> Result<T, LdkServerError> {
        tokio::time::timeout_at(deadline, read).await.unwrap_or_else(|_| {
            self.ran_out.store(true, std::sync::atomic::Ordering::Relaxed);
            Err(LdkServerError::new(LdkServerErrorCode::InternalError, "the books' read budget ran out"))
        })
    }

    /// A tick's read that succeeded lets an event's reads run again.
    pub(crate) fn tick_read_succeeded(&self) {
        self.ran_out.store(false, std::sync::atomic::Ordering::Relaxed);
    }

    /// Notes that LDK is asked about payment `payment_id` now.
    pub(crate) fn asking(&self, payment_id: &str) {
        let mut asked = self.asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        asked.0 += 1;
        let count = asked.0;
        asked.1.insert(payment_id.to_owned(), count);
    }

    /// Forgets payment `payment_id`, which needs no more asking.
    pub(crate) fn done_asking(&self, payment_id: &str) {
        self.asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).1.remove(payment_id);
    }

    /// Puts the payments never asked about first, then those asked longest ago, keeping their order otherwise.
    pub(crate) fn oldest_asked_first(&self, payments: &mut [stable_channels::db::LspMoneyPayment]) {
        let asked = self.asked.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        payments.sort_by_key(|payment| payment.payment_id.as_ref().and_then(|id| asked.1.get(id).copied()));
    }
}

/// More rows than this saved in the inbox leave the books to a later tick, so a backlog is not read under the locks each tick.
pub(crate) const BOOKS_INBOX_ROWS_LIMIT: usize = 10_000;

/// Pay-backs pending on one channel that the books add up at most, so a channel with many is not read in full under the lock; with more, their sum is unknown.
pub(crate) const PAY_BACKS_TO_APPLY_LIMIT: usize = 64;

pub(crate) const BOOKS_TOLERANCE_MSAT: u64 = 5_000;
pub(crate) const BOOKS_SIGHTINGS_TO_PAUSE: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForwardSide {
    OutOfUser,
    IntoUser,
}

/// Whether LDK's per-channel forwarding totals include a forward: ldk-node 179b4b2 (LDK Server d7e7a2e) `ForwardingStore::record_forward` counts one HTLC each way with a known fee and an incoming HTLC id, which the event doesn't carry, and skips the rest.
pub(crate) fn counted_by_ldk(prev_htlcs: usize, next_htlcs: usize, fee_earned_msat: Option<u64>) -> bool {
    prev_htlcs == 1 && next_htlcs == 1 && fee_earned_msat.is_some()
}

/// The msat to book for a forward LDK counts and the cursor after it; it books nothing without its totals, and the catch-up books it from them once they read.
pub(crate) fn book_forward_event(cursor: ForwardCursor, totals: Option<ForwardCursor>, side: ForwardSide, amount_msat: u64) -> (u64, ForwardCursor) {
    let (cur_msat, cur_count, tot) = match side {
        ForwardSide::OutOfUser => (cursor.spent_msat, cursor.spent_count, totals.map(|t| (t.spent_msat, t.spent_count))),
        ForwardSide::IntoUser => (cursor.received_msat, cursor.received_count, totals.map(|t| (t.received_msat, t.received_count))),
    };
    let (booked, new_msat, new_count) = match tot {
        Some((tot_msat, tot_count)) => {
            let booked = amount_msat.min(tot_msat.saturating_sub(cur_msat));
            let count = if booked > 0 { cur_count.saturating_add(1).min(tot_count).max(cur_count) } else { cur_count };
            (booked, cur_msat.saturating_add(booked), count)
        }
        None => (0, cur_msat, cur_count),
    };
    let mut next = cursor;
    match side {
        ForwardSide::OutOfUser => {
            next.spent_msat = new_msat;
            next.spent_count = new_count;
        }
        ForwardSide::IntoUser => {
            next.received_msat = new_msat;
            next.received_count = new_count;
        }
    }
    (booked, next)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CatchUp {
    pub spent_msat: u64,
    pub received_msat: u64,
    pub net_msat: i64,
    pub cursor: ForwardCursor,
}

/// What LDK counted since the cursor, leaving queued forwards for their events.
pub(crate) fn catch_up(cursor: ForwardCursor, totals: ForwardCursor, queued: ForwardCursor) -> Option<CatchUp> {
    let target = ForwardCursor {
        spent_msat: totals.spent_msat.saturating_sub(queued.spent_msat).max(cursor.spent_msat),
        received_msat: totals.received_msat.saturating_sub(queued.received_msat).max(cursor.received_msat),
        spent_count: totals.spent_count.saturating_sub(queued.spent_count).max(cursor.spent_count),
        received_count: totals.received_count.saturating_sub(queued.received_count).max(cursor.received_count),
    };
    let spent = target.spent_msat - cursor.spent_msat;
    let received = target.received_msat - cursor.received_msat;
    if spent == 0 && received == 0 {
        return None;
    }
    let net = (received as i128 - spent as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    Some(CatchUp { spent_msat: spent, received_msat: received, net_msat: net, cursor: target })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LiveUserBalance {
    pub low_msat: u64,
    pub high_msat: u64,
}

/// The user's balance from the channel, a range while it sits inside the reserve.
pub(crate) fn live_user_balance(channel: &Channel, held_msat: u64) -> LiveUserBalance {
    let reserve = channel.counterparty_unspendable_punishment_reserve.saturating_mul(1000);
    if channel.inbound_capacity_msat > 0 {
        let v = channel.inbound_capacity_msat.saturating_add(reserve).saturating_add(held_msat);
        LiveUserBalance { low_msat: v, high_msat: v }
    } else {
        LiveUserBalance { low_msat: held_msat, high_msat: reserve.saturating_add(held_msat) }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transition {
    Watching,
    Paused,
    Cleared,
}

/// What a tick saw that could explain a gap, so its sighting counts toward neither a pause nor a booking.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Explained {
    pub below: bool,
    pub above: bool,
}

/// How far `a` stands above `b`, or 0 when it does not; the books may be below zero, so figures are weighed signed.
pub(crate) fn msat_above(a: i128, b: i128) -> u64 {
    u64::try_from((a - b).max(0)).unwrap_or(u64::MAX)
}

/// Whether the books stand above the live balance, and whether the backing stands above both: each is a gap below.
pub(crate) fn gaps_below(booked_msat: i64, live: LiveUserBalance, backing_msat: u64) -> (bool, bool) {
    let tol = BOOKS_TOLERANCE_MSAT;
    let books_above_live = msat_above(booked_msat.into(), live.high_msat.into()) > tol;
    let backing_above_books = msat_above(backing_msat.into(), i128::from(booked_msat).max(live.high_msat.into())) > tol;
    (books_above_live, backing_above_books)
}

/// One tick's check of the books, and of the backing they must hold (None when not checked), against the live balance.
pub(crate) fn check_books(
    booked_msat: i64,
    live: LiveUserBalance,
    backing_msat: u64,
    explained: Explained,
    prev: &BooksCheck,
    now_ms: i64,
) -> (BooksCheck, Option<Transition>) {
    let tol = BOOKS_TOLERANCE_MSAT;
    // The books or the backing above the live balance, whichever stands higher: the balance's gap and the backing's together.
    let raw_gap_msat = raw_gap_below_msat(booked_msat, live, backing_msat);
    let below = raw_gap_msat > prev.kept_gap_msat.saturating_add(tol);
    let above = !below && msat_above(live.low_msat.into(), booked_msat.into()) > tol;
    let direction = if below {
        Some(GapDirection::Below)
    } else if above {
        Some(GapDirection::Above)
    } else {
        None
    };
    let same = direction.is_some() && prev.direction == direction;
    let first_seen_ms = match direction {
        None => None,
        Some(_) if same => prev.first_seen_ms.or(Some(now_ms)),
        Some(_) => Some(now_ms),
    };
    // A sighting a pending payment could explain does not count.
    let counts = match direction {
        Some(GapDirection::Below) => !explained.below,
        Some(GapDirection::Above) => !explained.above,
        None => true,
    };
    let sightings = match direction {
        None => 0,
        Some(_) if !counts && same => prev.sightings,
        Some(_) if !counts => 0,
        Some(_) if same => prev.sightings.saturating_add(1),
        Some(_) => 1,
    };
    // A pause lasts while its gap keeps its direction, or one that cannot be read, whether or not a sighting counts.
    let still_paused = prev.state == CheckState::Paused && direction.is_some() && prev.direction.is_none_or(|prev| Some(prev) == direction);

    let balance_gap_msat = msat_above(booked_msat.into(), live.high_msat.into());
    let backing_gap_msat = msat_above(backing_msat.into(), i128::from(booked_msat).max(live.high_msat.into()));
    // A gap names the side its figure comes from.
    let gap_kind = direction.map(|direction| match direction {
        GapDirection::Below if backing_gap_msat > balance_gap_msat => GapKind::Backing,
        GapDirection::Below => GapKind::Balance,
        GapDirection::Above => GapKind::Surplus,
    });
    let (state, gap_msat, transition) = match direction {
        Some(direction) => {
            let gap = match direction {
                GapDirection::Below => raw_gap_msat,
                GapDirection::Above => msat_above(live.low_msat.into(), booked_msat.into()),
            };
            if still_paused || counts && sightings >= BOOKS_SIGHTINGS_TO_PAUSE {
                // Money above the books that lasts is paused on like a gap below, since nothing proves what it is.
                (CheckState::Paused, gap, (!still_paused).then_some(Transition::Paused))
            } else if prev.state == CheckState::Paused {
                // A pause whose gap turned the other way is cleared, and the new gap watched.
                (if direction == GapDirection::Below { CheckState::Watching } else { CheckState::Ok }, gap, Some(Transition::Cleared))
            } else if direction == GapDirection::Below {
                // Watching alone writes nothing.
                (CheckState::Watching, gap, (prev.state == CheckState::Ok).then_some(Transition::Watching))
            } else {
                (CheckState::Ok, gap, None)
            }
        }
        None => (CheckState::Ok, 0, (prev.state == CheckState::Paused).then_some(Transition::Cleared)),
    };
    let check = BooksCheck {
        state,
        direction,
        gap_msat,
        first_seen_ms,
        sightings,
        checked_at_ms: Some(now_ms),
        gap_kind,
        // The caller records the books' own figure, which `booked_msat` here may include queued forwards in.
        booked_msat: None,
        // Only books and a balance that agree again end a kept gap.
        kept_gap_msat: if raw_gap_msat <= tol { 0 } else { prev.kept_gap_msat },
    };
    (check, transition)
}

/// How far the books or the backing, whichever stands higher, stand above the live balance: the gap of the balance and the gap of the backing together.
pub(crate) fn raw_gap_below_msat(booked_msat: i64, live: LiveUserBalance, backing_msat: u64) -> u64 {
    msat_above(i128::from(booked_msat).max(backing_msat.into()), live.high_msat.into())
}

/// The sats of a booked spend of `spend_msat` that spare BTC above `backing_sats` cannot cover, with the sats it is weighed against: the books after it less the gap an operator kept, never below the user's live side `live_floor_msat`, which can lower a cut but never start one.
pub(crate) fn booked_spend_overflow(spend_msat: u64, backing_sats: u64, booked_after_msat: i64, kept_gap_msat: u64, live_floor_msat: u64) -> (u64, u64) {
    let weighed_msat = (i128::from(booked_after_msat) - i128::from(kept_gap_msat)).max(live_floor_msat.into());
    let weighed_sats = u64::try_from(weighed_msat.max(0) / 1000).unwrap_or(u64::MAX);
    (spend_msat.div_ceil(1000).min(backing_sats.saturating_sub(weighed_sats)), weighed_sats)
}

/// Whether stability top-ups to channel `uid` are held: its open books are paused on a gap below, or its books row cannot be read; no books, or closed ones, hold nothing.
pub(crate) fn books_hold(db: &stable_channels::db::Database, uid: u128) -> bool {
    match db.booked_balance(uid) {
        Ok(Some(books)) => books.closed_at.is_none() && books.check.state == CheckState::Paused && books.check.direction == Some(GapDirection::Below),
        Ok(None) => false,
        Err(_) => true,
    }
}

/// Sats by which native from the books may differ from the stored native before the shadow log names it.
pub(crate) const BOOKS_NATIVE_TOLERANCE_SATS: u64 = 5;

/// The books a check compares with the live balance: forwards still waiting in the inbox have already left or reached it, so a queued spend may take them below zero.
pub(crate) fn booked_with_queued(booked_msat: i64, queued: ForwardCursor) -> i64 {
    let with_queued = i128::from(booked_msat) - i128::from(queued.spent_msat) + i128::from(queued.received_msat);
    with_queued.clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

/// `detail` with every field of the object `figures` added.
pub(crate) fn with_figures(mut detail: serde_json::Value, figures: &serde_json::Value) -> serde_json::Value {
    if let (Some(detail), Some(figures)) = (detail.as_object_mut(), figures.as_object()) {
        detail.extend(figures.clone());
    }
    detail
}

/// The ledger row a check's transition writes, with the tick's figures; watching writes none, and a pause is logged only.
pub(crate) fn transition_row(
    transition: Option<Transition>,
    check: &BooksCheck,
    figures: &serde_json::Value,
) -> Option<(&'static str, serde_json::Value)> {
    let row = |detail| with_figures(detail, figures);
    match transition? {
        Transition::Watching => None,
        Transition::Paused => Some((
            "BOOKED_BALANCE_MISMATCH",
            row(serde_json::json!({
                "direction": check.direction.map(GapDirection::as_str),
                "gap_kind": check.gap_kind.map(GapKind::as_str),
                "gap_msat": check.gap_msat,
                "effect": if check.direction == Some(GapDirection::Below) { "holds_top_ups" } else { "logged" },
            })),
        )),
        Transition::Cleared => Some(("BOOKED_BALANCE_MISMATCH_CLEARED", row(serde_json::json!({})))),
    }
}

/// Whether a pause may start the books again from the live balance: only one on a surplus that nothing pending could explain; a gap below ends only on evidence or by an operator.
pub(crate) fn restartable(check: &BooksCheck, explained: Explained) -> bool {
    check.state == CheckState::Paused && check.gap_kind == Some(GapKind::Surplus) && !explained.below && !explained.above
}

/// Whether a restartable pause was logged on an earlier check, so the books may start again on this one.
pub(crate) fn restart_due(check: &BooksCheck, transition: Option<Transition>, explained: Explained) -> bool {
    transition.is_none() && restartable(check, explained)
}

/// A fresh check of books started again at `booked_msat` from the live balance at `now_ms`, keeping the gap an operator kept.
pub(crate) fn restarted_check(booked_msat: i64, kept_gap_msat: u64, now_ms: i64) -> BooksCheck {
    BooksCheck { checked_at_ms: Some(now_ms), booked_msat: Some(booked_msat), kept_gap_msat, ..BooksCheck::default() }
}

/// The detail of the row counting books started again over the lasting gap `check` names, with the pass's figures; the books take the balance.
pub(crate) fn restart_detail(check: &BooksCheck, figures: &serde_json::Value) -> serde_json::Value {
    let detail = serde_json::json!({
        "direction": check.direction.map(GapDirection::as_str),
        "gap_kind": check.gap_kind.map(GapKind::as_str),
        "gap_msat": check.gap_msat,
        "gap_first_seen_ms": check.first_seen_ms,
        "sightings": check.sightings,
        "effect": "booked",
    });
    with_figures(detail, figures)
}

/// Native from the books and its distance from the stored native, when that is beyond the tolerance; books below the backing hold no native.
pub(crate) fn native_difference(booked_msat: i64, backing_sats: u64, native_sats: u64) -> Option<(u64, u64)> {
    let booked_native_sats = msat_above(booked_msat.into(), i128::from(backing_sats) * 1000) / 1000;
    let difference_sats = booked_native_sats.abs_diff(native_sats);
    (difference_sats > BOOKS_NATIVE_TOLERANCE_SATS).then_some((booked_native_sats, difference_sats))
}

/// Value of each of the commitment transaction's two anchors.
const ANCHOR_SATS: u64 = 330;
/// Sats the allowance adds for rounding and a small HTLC.
const SPLICE_SUSPECT_MARGIN_SATS: u64 = 1_000;
/// What a splice's figures may be off by: the anchors and the margin.
const SPLICE_ALLOWANCE_MSAT: u64 = (2 * ANCHOR_SATS + SPLICE_SUSPECT_MARGIN_SATS) * 1000;

/// Whether the listing leaves out more of the channel than its anchors and the payments in flight from the user (`held_msat`) and to them (`paying_msat`), beyond an allowance: LDK holds a side to a negotiated splice-out while the value stays on the old funding.
pub(crate) fn splice_suspected(channel: &Channel, held_msat: u64, paying_msat: u64) -> bool {
    let listed_msat = channel
        .outbound_capacity_msat
        .saturating_add(channel.unspendable_punishment_reserve.unwrap_or(0).saturating_mul(1000))
        .saturating_add(channel.inbound_capacity_msat)
        .saturating_add(channel.counterparty_unspendable_punishment_reserve.saturating_mul(1000))
        .saturating_add(held_msat)
        .saturating_add(paying_msat);
    let shortfall_msat = channel.channel_value_sats.saturating_mul(1000).saturating_sub(listed_msat);
    // LDK lists both sides before the commitment fee, so a healthy channel falls short only by its anchors.
    shortfall_msat > SPLICE_ALLOWANCE_MSAT
}

/// Whether a side that moved by `moved_msat` moved by a splice part of `delta_msat`: no less than the part less the splice allowance, and no more than the part plus the allowance and the money on its way (`on_the_way_msat`); a part the allowance covers is no evidence either way.
fn moved_by(moved_msat: u64, delta_msat: u64, on_the_way_msat: u64) -> bool {
    delta_msat > SPLICE_ALLOWANCE_MSAT
        && moved_msat >= delta_msat - SPLICE_ALLOWANCE_MSAT
        && moved_msat <= delta_msat.saturating_add(SPLICE_ALLOWANCE_MSAT).saturating_add(on_the_way_msat)
}

/// The books a splice is weighed against: without the gap the operator kept, and with money the check last read above them while no booking has moved them since, so the user's side is weighed at what the channel held; books below zero keep their signed figure.
pub(crate) fn splice_weighed_msat(booked_msat: i64, check: &BooksCheck) -> i64 {
    match check.direction {
        Some(GapDirection::Above) if check.booked_msat == Some(booked_msat) => booked_msat.saturating_add(i64::try_from(check.gap_msat).unwrap_or(i64::MAX)),
        // A booking since the check may have taken in its gap, so the books are weighed as they stand; a change that then does not fit is left unattributed.
        _ => booked_msat,
    }
}

/// Whether the user's listed side fell from the books by about a splice-out of `delta_msat`, as `moved_by` weighs it.
pub(crate) fn user_side_fell_by(booked_before_msat: i64, live_user_msat: u64, delta_msat: u64, on_the_way_msat: u64) -> bool {
    moved_by(msat_above(booked_before_msat.into(), live_user_msat.into()), delta_msat, on_the_way_msat)
}

/// Whether the user's listed side rose from the books by about a splice-in of `delta_msat`, as `moved_by` weighs it.
pub(crate) fn user_side_rose_by(booked_before_msat: i64, live_user_msat: u64, delta_msat: u64, on_the_way_msat: u64) -> bool {
    moved_by(msat_above(live_user_msat.into(), booked_before_msat.into()), delta_msat, on_the_way_msat)
}

/// Whether a change in channel value of `change_sats` is the LSP's queued splice-in of `queued_sats` alone. In both pins LDK adds that amount plus a drift: BDK's fee less LDK's own estimate (+2 sats in ldk-node's test), and change under its 294-sat P2WPKH dust limit plus that change's fee, which the 1,660-sat splice allowance holds up to about 44 sat/vB: (1,660 - 293 - 2) sats over a 31-vB change output.
pub(crate) fn lsp_splice_in_alone(change_sats: i64, queued_sats: u64) -> bool {
    let drift_sats = i128::from(change_sats) - i128::from(queued_sats);
    (0..=i128::from(SPLICE_ALLOWANCE_MSAT / 1000)).contains(&drift_sats)
}

/// Whether the user's listed side neither fell from the books at its highest (`live_high_msat`) nor rose from them at its lowest (`live_low_msat`) by more than the splice allowance.
pub(crate) fn user_side_held_still(booked_before_msat: i64, live_low_msat: u64, live_high_msat: u64) -> bool {
    msat_above(booked_before_msat.into(), live_high_msat.into()) <= SPLICE_ALLOWANCE_MSAT && msat_above(live_low_msat.into(), booked_before_msat.into()) <= SPLICE_ALLOWANCE_MSAT
}

/// Whether LDK's totals for a channel are behind the cursor on either side, as after its store was restored; a channel with no record counts from zero.
pub(crate) fn totals_behind_cursor(cursor: ForwardCursor, totals: Option<ForwardCursor>) -> bool {
    let totals = totals.unwrap_or_default();
    totals.spent_msat < cursor.spent_msat
        || totals.spent_count < cursor.spent_count
        || totals.received_msat < cursor.received_msat
        || totals.received_count < cursor.received_count
}

/// What else a tick saw on a channel that may explain a disagreement.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct DisagreementContext {
    pub top_up_on_the_way: bool,
    pub splice_suspected: bool,
    pub settlement_pending: bool,
    pub events_waiting: bool,
    pub totals_behind_cursor: bool,
    /// The backing stands above the books and the live balance.
    pub backing_above_books: bool,
    /// The live balance covers the books, so a gap below is the backing's alone.
    pub live_covers_books: bool,
}

/// Which side of the live balance the books are on this tick, with what may explain it; empty when they agree and LDK's totals are not behind the books.
pub(crate) fn disagreement_categories(
    check: &BooksCheck,
    channel: &Channel,
    held_msat: u64,
    seen: &DisagreementContext,
) -> Vec<&'static str> {
    let mut found = Vec::new();
    match check.direction {
        Some(GapDirection::Below) if seen.live_covers_books => {}
        Some(GapDirection::Below) => found.push("books_above_live"),
        Some(GapDirection::Above) => found.push("books_below_live"),
        None => {}
    }
    if check.direction.is_none() {
        // Totals behind the cursor leave missed forwards uncaught, so they are logged even while the books agree.
        if seen.totals_behind_cursor {
            found.push("totals_behind_cursor");
        }
        return found;
    }
    let context = [
        (channel.inbound_capacity_msat == 0, "reserve_unknown"),
        (!channel.is_outbound, "user_funded"),
        (held_msat > 0, "held_payment"),
        (seen.top_up_on_the_way, "top_up_on_the_way"),
        (seen.splice_suspected, "splice_suspected"),
        (seen.settlement_pending, "settlement_pending"),
        (seen.events_waiting, "events_waiting"),
        (seen.totals_behind_cursor, "totals_behind_cursor"),
        (check.direction == Some(GapDirection::Below) && seen.backing_above_books, "backing_above_books"),
    ];
    found.extend(context.into_iter().filter_map(|(applies, name)| applies.then_some(name)));
    found.sort_unstable();
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stable_manager::tests::FakeLdkServer;
    use ldk_server_client::ldk_server_grpc::types::ChannelForwardingStats;
    use std::sync::atomic::Ordering;

    #[test]
    fn ldk_counts_a_forward_with_one_htlc_each_way_and_a_known_fee_and_it_is_booked_as_far_as_its_totals() {
        // ldk-node 179b4b2 `record_forward` skips a forward without one HTLC each way and a known fee.
        assert!(counted_by_ldk(1, 1, Some(0)));
        assert!(counted_by_ldk(1, 1, Some(1_000)));
        assert!(!counted_by_ldk(1, 1, None));
        assert!(!counted_by_ldk(2, 1, Some(1_000)));
        assert!(!counted_by_ldk(1, 2, Some(1_000)));
        assert!(!counted_by_ldk(0, 1, Some(1_000)));
        let cursor = ForwardCursor { spent_msat: 50_000, received_msat: 7_000, spent_count: 3, received_count: 1 };
        // A counted forward is booked only as far as LDK's totals show it.
        let totals = ForwardCursor { spent_msat: 2_050_500, spent_count: 4, ..cursor };
        let (booked, after) = book_forward_event(cursor, Some(totals), ForwardSide::OutOfUser, 2_000_500);
        assert_eq!((booked, after), (2_000_500, totals));
        assert_eq!(catch_up(after, totals, ForwardCursor::default()), None);
    }

    #[test]
    fn the_overflow_is_the_spend_beyond_the_weighed_books() {
        // (spend msat, backing sats, books after msat, kept gap msat, live floor msat) -> (overflow sats, weighed sats)
        let cases: [(&str, (u64, u64, i64, u64, u64), (u64, u64)); 8] = [
            ("covered by spare BTC", (20_000_000, 10_000, 30_000_000, 0, 30_000_000), (0, 30_000)),
            ("partly covered", (10_000_000, 50_000, 45_000_000, 0, 45_000_000), (5_000, 45_000)),
            ("books below backing", (10_000_000, 50_000, 40_000_000, 0, 40_000_000), (10_000, 40_000)),
            ("a sub-sat spend rounds up", (10_000_500, 50_000, 39_999_500, 0, 39_999_000), (10_001, 39_999)),
            ("kept gap", (10_000_000, 50_000, 40_000_000, 20_000_000, 20_000_000), (10_000, 20_000)),
            ("live above the books", (30_000_000, 50_000, 20_000_000, 0, 35_000_000), (15_000, 35_000)),
            ("send max into the reserve while the books lag a receipt", (44_000_000, 50_000, -14_000_000, 0, 1_000_000), (44_000, 1_000)),
            ("no backing", (10_000_000, 0, 40_000_000, 0, 40_000_000), (0, 40_000)),
        ];
        for (case, (spend_msat, backing_sats, booked_after_msat, kept_gap_msat, live_floor_msat), expected) in cases {
            assert_eq!(booked_spend_overflow(spend_msat, backing_sats, booked_after_msat, kept_gap_msat, live_floor_msat), expected, "{case}");
        }
        // Never more than the live rule cuts: the spend less the spare BTC the user held before it.
        for (case, (spend_msat, backing_sats, booked_after_msat, kept_gap_msat, live_floor_msat), _) in cases {
            let live_rule = stable_channels::stable::stable_overflow_sats(live_floor_msat / 1000 + spend_msat.div_ceil(1000), spend_msat.div_ceil(1000), backing_sats);
            assert!(booked_spend_overflow(spend_msat, backing_sats, booked_after_msat, kept_gap_msat, live_floor_msat).0 <= live_rule, "{case}");
        }
    }

    fn stats(id: &str, n: u64) -> ChannelForwardingStats {
        ChannelForwardingStats {
            channel_id: id.to_string(),
            inbound_payments_forwarded: n,
            outbound_payments_forwarded: n + 1,
            total_inbound_amount_msat: n * 1_000 + 7,
            total_outbound_amount_msat: n * 2_000 + 13,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn forwarding_totals_reads_every_page() {
        let fake = FakeLdkServer::new(vec![])
            .with_forwarding_stats(vec![stats("aa", 1), stats("bb", 2), stats("cc", 3)])
            .with_stats_page_size(1);
        let totals = forwarding_totals(&fake).await.unwrap();
        assert_eq!(totals.len(), 3);
        let c = &totals["bb"];
        assert_eq!(c.spent_msat, 2_007);
        assert_eq!(c.spent_count, 2);
        assert_eq!(c.received_msat, 4_013);
        assert_eq!(c.received_count, 3);
    }

    #[tokio::test]
    async fn forwarding_totals_stops_at_a_repeated_page_token() {
        let fake = FakeLdkServer::new(vec![]);
        *fake.stats_next_token.lock().unwrap() = Some(|_| "0".to_owned());
        assert!(forwarding_totals(&fake).await.is_err());
        assert_eq!(fake.stats_calls.load(Ordering::SeqCst), 2, "the second page hands back the token it was asked with");
    }

    #[tokio::test]
    async fn forwarding_totals_stops_after_a_thousand_pages() {
        let fake = FakeLdkServer::new(vec![]);
        *fake.stats_next_token.lock().unwrap() = Some(|asked| (asked + 1).to_string());
        assert!(forwarding_totals(&fake).await.is_err());
        assert_eq!(fake.stats_calls.load(Ordering::SeqCst), 1_000);
    }

    #[tokio::test]
    async fn forwarding_totals_passes_the_error_on() {
        let fake = FakeLdkServer::new(vec![]).with_forwarding_stats(vec![stats("aa", 1)]);
        fake.stats_fail.store(true, Ordering::SeqCst);
        assert!(forwarding_totals(&fake).await.is_err());
    }

    use crate::stable_manager::tests::make_channel;

    fn cur(spent: u64, spent_n: u64, received: u64, received_n: u64) -> ForwardCursor {
        ForwardCursor { spent_msat: spent, received_msat: received, spent_count: spent_n, received_count: received_n }
    }

    fn live(low: u64, high: u64) -> LiveUserBalance {
        LiveUserBalance { low_msat: low, high_msat: high }
    }

    #[test]
    fn a_counted_forward_books_its_amount_and_moves_the_cursor() {
        let r = book_forward_event(cur(0, 0, 0, 0), Some(cur(10_500, 1, 0, 0)), ForwardSide::OutOfUser, 10_500);
        assert_eq!(r, (10_500, cur(10_500, 1, 0, 0)));
    }

    #[test]
    fn a_counted_forward_the_totals_already_cover_books_nothing() {
        let c = cur(10_500, 1, 0, 0);
        let r = book_forward_event(c, Some(c), ForwardSide::OutOfUser, 10_500);
        assert_eq!(r, (0, c));
    }

    #[test]
    fn without_totals_a_counted_forward_is_left_to_the_catch_up() {
        let c = cur(0, 0, 100, 1);
        for side in [ForwardSide::IntoUser, ForwardSide::OutOfUser] {
            assert_eq!(book_forward_event(c, None, side, 7_000), (0, c));
        }
    }

    #[test]
    fn catch_up_nets_a_spend_and_a_receive() {
        let totals = cur(10_000, 1, 15_000, 1);
        let c = catch_up(ForwardCursor::default(), totals, ForwardCursor::default()).unwrap();
        assert_eq!((c.spent_msat, c.received_msat, c.net_msat), (10_000, 15_000, 5_000));
        assert_eq!(c.cursor, totals);
    }

    #[test]
    fn catch_up_leaves_queued_forwards() {
        let c = catch_up(ForwardCursor::default(), cur(10_000, 2, 0, 0), cur(4_000, 1, 0, 0)).unwrap();
        assert_eq!(c.spent_msat, 6_000);
        assert_eq!(c.cursor, cur(6_000, 1, 0, 0));
    }

    #[test]
    fn catch_up_never_moves_the_cursor_back() {
        assert!(catch_up(cur(6_000, 1, 0, 0), cur(10_000, 2, 0, 0), cur(5_000, 1, 0, 0)).is_none());
        assert!(catch_up(cur(0, 0, 6_000, 1), cur(0, 0, 10_000, 2), cur(0, 0, 5_000, 1)).is_none());
        // Totals whose counts trail the cursor's move its amounts on and keep its counts.
        let caught = catch_up(cur(1_000, 3, 6_000, 4), cur(2_000, 2, 9_000, 3), ForwardCursor::default()).unwrap();
        assert_eq!((caught.spent_msat, caught.received_msat, caught.cursor), (1_000, 3_000, cur(2_000, 3, 9_000, 4)));
    }

    #[test]
    fn a_forward_moves_the_count_by_one_at_most_and_never_back() {
        assert_eq!(book_forward_event(cur(1_000, 3, 0, 0), Some(cur(12_000, 5, 0, 0)), ForwardSide::OutOfUser, 10_500), (10_500, cur(11_500, 4, 0, 0)));
        // Totals whose count has not moved, or trails the cursor's, keep the cursor's count.
        assert_eq!(book_forward_event(cur(1_000, 3, 0, 0), Some(cur(12_000, 3, 0, 0)), ForwardSide::OutOfUser, 10_500).1.spent_count, 3);
        assert_eq!(book_forward_event(cur(0, 0, 1_000, 3), Some(cur(0, 0, 12_000, 2)), ForwardSide::IntoUser, 10_500).1.received_count, 3);
    }

    #[test]
    fn a_sighting_a_payment_explains_keeps_the_count_so_far() {
        let l = live(40_000_000, 40_000_000);
        let (c1, _) = check_books(50_000_000, l, 0, Explained::default(), &BooksCheck::default(), 1);
        let (c2, t2) = check_books(50_000_000, l, 0, Explained { below: true, above: false }, &c1, 2);
        assert_eq!((c2.state, c2.sightings, t2), (CheckState::Watching, 1, None));
        let (c3, t3) = check_books(50_000_000, l, 0, Explained::default(), &c2, 3);
        assert_eq!((c3.state, t3), (CheckState::Paused, Some(Transition::Paused)));
    }

    #[test]
    fn below_the_reserve_the_balance_is_a_range() {
        let mut ch = make_channel("aa", "1", "02", 100_000, 100_000_000, true);
        ch.inbound_capacity_msat = 0;
        ch.counterparty_unspendable_punishment_reserve = 10_000;
        let l = live_user_balance(&ch, 0);
        assert_eq!((l.low_msat, l.high_msat), (0, 10_000_000));
    }

    #[test]
    fn a_gap_below_is_watched_then_paused() {
        let l = live(40_000_000, 40_000_000);
        let (c1, t1) = check_books(50_000_000, l, 0, Explained::default(), &BooksCheck::default(), 1_000);
        assert_eq!((c1.state, t1), (CheckState::Watching, Some(Transition::Watching)));
        assert_eq!((c1.direction, c1.gap_msat, c1.sightings), (Some(GapDirection::Below), 10_000_000, 1));
        let (c2, t2) = check_books(50_000_000, l, 0, Explained::default(), &c1, 2_000);
        assert_eq!((c2.state, t2), (CheckState::Paused, Some(Transition::Paused)));
        assert_eq!(c2.first_seen_ms, Some(1_000));
        let (c3, t3) = check_books(50_000_000, l, 0, Explained::default(), &c2, 3_000);
        assert_eq!((c3.state, t3, c3.sightings), (CheckState::Paused, None, 3));
    }

    #[test]
    fn a_gap_inside_the_tolerance_is_ok() {
        let (c, t) = check_books(40_005_000, live(40_000_000, 40_000_000), 0, Explained::default(), &BooksCheck::default(), 1);
        assert_eq!((c.state, c.direction, t), (CheckState::Ok, None, None));
    }

    #[test]
    fn a_lasting_surplus_pauses_once() {
        let l = live(70_000_000, 70_000_000);
        let (c1, t1) = check_books(50_000_000, l, 0, Explained::default(), &BooksCheck::default(), 1);
        assert_eq!((c1.state, c1.direction, t1), (CheckState::Ok, Some(GapDirection::Above), None));
        let (c2, t2) = check_books(50_000_000, l, 0, Explained::default(), &c1, 2);
        assert_eq!((c2.state, c2.gap_kind, c2.gap_msat, t2), (CheckState::Paused, Some(GapKind::Surplus), 20_000_000, Some(Transition::Paused)));
        let (c3, t3) = check_books(50_000_000, l, 0, Explained::default(), &c2, 3);
        assert_eq!((c3.state, t3), (CheckState::Paused, None));
    }

    #[test]
    fn the_gap_closing_clears_the_state() {
        let prev = BooksCheck {
            state: CheckState::Paused,
            direction: Some(GapDirection::Below),
            gap_msat: 10_000_000,
            first_seen_ms: Some(1),
            sightings: 2,
            ..Default::default()
        };
        let (c, t) = check_books(50_000_000, live(50_000_000, 50_000_000), 0, Explained::default(), &prev, 9);
        assert_eq!((c.state, c.direction, t), (CheckState::Ok, None, Some(Transition::Cleared)));
    }

    #[test]
    fn a_surplus_after_a_pause_clears_it() {
        let prev = BooksCheck {
            state: CheckState::Paused,
            direction: Some(GapDirection::Below),
            gap_msat: 10_000_000,
            first_seen_ms: Some(1),
            sightings: 2,
            ..Default::default()
        };
        let (c, t) = check_books(50_000_000, live(70_000_000, 70_000_000), 0, Explained::default(), &prev, 9);
        assert_eq!((c.state, c.direction, c.sightings, t), (CheckState::Ok, Some(GapDirection::Above), 1, Some(Transition::Cleared)));
        assert_eq!(c.first_seen_ms, Some(9));
    }

    #[test]
    fn a_gap_that_was_never_reported_clears_quietly() {
        let agree = live(50_000_000, 50_000_000);
        // One sighting below, then back within the tolerance.
        let (watching, _) = check_books(50_000_000, live(40_000_000, 40_000_000), 0, Explained::default(), &BooksCheck::default(), 1);
        let (c, t) = check_books(50_000_000, agree, 0, Explained::default(), &watching, 2);
        assert_eq!((c.state, c.direction, t), (CheckState::Ok, None, None));
        // One sighting above, then back.
        let (above, _) = check_books(50_000_000, live(70_000_000, 70_000_000), 0, Explained::default(), &BooksCheck::default(), 1);
        let (c, t) = check_books(50_000_000, agree, 0, Explained::default(), &above, 2);
        assert_eq!((c.state, c.direction, t), (CheckState::Ok, None, None));
    }

    #[test]
    fn a_pause_that_turns_into_a_surplus_is_cleared_once() {
        let paused = BooksCheck {
            state: CheckState::Paused,
            direction: Some(GapDirection::Below),
            gap_msat: 10_000_000,
            first_seen_ms: Some(1),
            sightings: 2,
            ..Default::default()
        };
        let (above, t1) = check_books(50_000_000, live(70_000_000, 70_000_000), 0, Explained::default(), &paused, 2);
        let (_, t2) = check_books(50_000_000, live(50_000_000, 50_000_000), 0, Explained::default(), &above, 3);
        assert_eq!((t1, t2), (Some(Transition::Cleared), None));
    }

    #[test]
    fn a_reported_surplus_is_cleared_when_it_goes() {
        let l = live(70_000_000, 70_000_000);
        let (c1, _) = check_books(50_000_000, l, 0, Explained::default(), &BooksCheck::default(), 1);
        let (c2, t2) = check_books(50_000_000, l, 0, Explained::default(), &c1, 2);
        assert_eq!(t2, Some(Transition::Paused));
        let (_, t3) = check_books(50_000_000, live(50_000_000, 50_000_000), 0, Explained::default(), &c2, 3);
        assert_eq!(t3, Some(Transition::Cleared));
        // A gap below in its place clears the report and is only watched.
        let (c4, t4) = check_books(50_000_000, live(40_000_000, 40_000_000), 0, Explained::default(), &c2, 3);
        assert_eq!((c4.state, t4), (CheckState::Watching, Some(Transition::Cleared)));
    }

    #[test]
    fn a_stored_pause_whose_direction_is_unreadable_stays_paused() {
        let paused = BooksCheck { state: CheckState::Paused, direction: None, gap_msat: 10_000_000, first_seen_ms: Some(1), sightings: 2, ..Default::default() };
        let (c, t) = check_books(50_000_000, live(40_000_000, 40_000_000), 0, Explained::default(), &paused, 2);
        assert_eq!((c.state, c.direction, t), (CheckState::Paused, Some(GapDirection::Below), None));
    }

    #[test]
    fn a_gap_below_names_the_side_its_figure_is_from() {
        let fresh = BooksCheck::default();
        // The user holds 10,000 sats less than the books, which cover the backing.
        let (c, _) = check_books(50_000_000, live(40_000_000, 40_000_000), 30_000_000, Explained::default(), &fresh, 1);
        assert_eq!((c.gap_kind, c.gap_msat), (Some(GapKind::Balance), 10_000_000));
        // The balance covers the books and the backing stands 12,000 sats above both.
        let (c, _) = check_books(50_000_000, live(50_000_000, 50_000_000), 62_000_000, Explained::default(), &fresh, 1);
        assert_eq!((c.gap_kind, c.gap_msat), (Some(GapKind::Backing), 12_000_000));
        // Both at once: the figure is both gaps together, and the larger names the side.
        let (c, _) = check_books(50_000_000, live(45_000_000, 45_000_000), 70_000_000, Explained::default(), &fresh, 1);
        assert_eq!((c.gap_kind, c.gap_msat), (Some(GapKind::Backing), 25_000_000));
        let (c, _) = check_books(50_000_000, live(20_000_000, 20_000_000), 60_000_000, Explained::default(), &fresh, 1);
        assert_eq!((c.gap_kind, c.gap_msat), (Some(GapKind::Balance), 40_000_000));
        // A surplus names the balance above the books, and books that agree name no side.
        let (c, _) = check_books(50_000_000, live(70_000_000, 70_000_000), 0, Explained::default(), &fresh, 1);
        assert_eq!((c.direction, c.gap_kind), (Some(GapDirection::Above), Some(GapKind::Surplus)));
        let (c, _) = check_books(50_000_000, live(50_000_000, 50_000_000), 0, Explained::default(), &fresh, 1);
        assert_eq!(c.gap_kind, None);
    }

    #[test]
    fn categories_name_a_waiting_pay_back_waiting_events_and_totals_behind_the_books() {
        use crate::stable_manager::tests::{CHANNEL_ID_HEX, COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        let ch = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true);
        let below = BooksCheck { direction: Some(GapDirection::Below), ..Default::default() };
        let seen = DisagreementContext { settlement_pending: true, events_waiting: true, totals_behind_cursor: true, ..Default::default() };
        assert_eq!(disagreement_categories(&below, &ch, 0, &seen), ["books_above_live", "events_waiting", "settlement_pending", "totals_behind_cursor"]);
        // Totals behind the books are named on their own while the books agree, and nothing else is.
        assert_eq!(disagreement_categories(&BooksCheck::default(), &ch, 0, &seen), ["totals_behind_cursor"]);
        let quiet = DisagreementContext { totals_behind_cursor: false, ..seen };
        assert!(disagreement_categories(&BooksCheck::default(), &ch, 0, &quiet).is_empty());
    }

    #[test]
    fn totals_behind_the_cursor_on_either_side_are_noticed() {
        let cursor = cur(7_350_000, 3, 4_125_500, 2);
        assert!(!totals_behind_cursor(cursor, Some(cursor)));
        assert!(!totals_behind_cursor(cursor, Some(cur(7_360_500, 4, 4_125_500, 2))));
        assert!(totals_behind_cursor(cursor, Some(cur(7_350_000, 3, 4_000_000, 2))));
        assert!(totals_behind_cursor(cursor, Some(cur(7_350_000, 2, 4_125_500, 2))));
        assert!(totals_behind_cursor(cursor, None), "a restored store may hold no record for the channel");
        assert!(!totals_behind_cursor(ForwardCursor::default(), None));
    }

    #[test]
    fn categories_name_the_side_of_the_books_and_what_may_explain_it() {
        use crate::stable_manager::tests::{CHANNEL_ID_HEX, COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        let mut ch = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true);
        ch.is_outbound = false;
        let below = BooksCheck { direction: Some(GapDirection::Below), ..Default::default() };
        let above = BooksCheck { direction: Some(GapDirection::Above), ..Default::default() };
        let agree = BooksCheck::default();
        let none = DisagreementContext::default();
        assert_eq!(disagreement_categories(&below, &ch, 0, &none), ["books_above_live", "user_funded"]);
        let top_up = DisagreementContext { top_up_on_the_way: true, ..none };
        assert_eq!(disagreement_categories(&above, &ch, 7_000, &top_up), ["books_below_live", "held_payment", "top_up_on_the_way", "user_funded"]);
        let all_but_totals = DisagreementContext { top_up_on_the_way: true, splice_suspected: true, settlement_pending: true, events_waiting: true, ..none };
        assert!(disagreement_categories(&agree, &ch, 7_000, &all_but_totals).is_empty(), "context alone is no disagreement");
        // Native is compared on its own line: books of 50,000 sats on 40,000 of backing hold 10,000 native.
        assert_eq!(native_difference(50_000_000, 40_000, 9_994), Some((10_000, 6)));
        assert_eq!(native_difference(50_000_000, 40_000, 10_005), None, "within the tolerance");
        assert_eq!(native_difference(30_000_000, 40_000, 3), None, "books below backing hold no native");
        ch.inbound_capacity_msat = 0;
        ch.is_outbound = true;
        assert_eq!(disagreement_categories(&below, &ch, 0, &none), ["books_above_live", "reserve_unknown"]);
        ch.inbound_capacity_msat = 30_000_000;
        assert_eq!(disagreement_categories(&above, &ch, 0, &DisagreementContext { splice_suspected: true, ..none }), ["books_below_live", "splice_suspected"]);
    }

    #[test]
    fn a_listing_short_of_its_value_is_read_as_a_splice_out_confirming() {
        use crate::stable_manager::tests::{CHANNEL_ID_HEX, COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        // A 100,000-sat anchor channel the LSP funded: LDK lists both sides before the commitment fee, so only the two 330-sat anchors are missing from the LSP's side.
        let mut ch = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 0, true);
        ch.feerate_sat_per_1000_weight = 2_500;
        ch.unspendable_punishment_reserve = Some(1_000);
        ch.counterparty_unspendable_punishment_reserve = 1_000;
        ch.outbound_capacity_msat = (100_000 - 50_000 - 660 - 1_000) * 1000;
        ch.inbound_capacity_msat = (50_000 - 1_000) * 1000;
        assert!(!splice_suspected(&ch, 0, 0), "both sides, their reserves and the anchors make up the value");
        // A payment from the user the node still holds has left their side but is in neither.
        ch.inbound_capacity_msat -= 5_000_000;
        assert!(splice_suspected(&ch, 0, 0));
        assert!(!splice_suspected(&ch, 5_000_000, 0));
        // So has a payment to the user the node still holds, out of the LSP's side.
        ch.inbound_capacity_msat += 5_000_000;
        ch.outbound_capacity_msat -= 5_000_000;
        assert!(splice_suspected(&ch, 0, 0));
        assert!(!splice_suspected(&ch, 0, 5_000_000));
        ch.outbound_capacity_msat += 5_000_000;
        // A negotiated 20,000-sat splice-out leaves the user's side while the value stays on the old funding, with nothing in flight to explain it.
        ch.inbound_capacity_msat = (30_000 - 1_000) * 1000;
        assert!(splice_suspected(&ch, 0, 0));
    }

    /// A 100,000-sat anchor channel the LSP funded, the user holding 50,000 sats with 1,000-sat reserves each side, as LDK lists it at `feerate`.
    fn healthy_channel(feerate: u32) -> Channel {
        use crate::stable_manager::tests::{CHANNEL_ID_HEX, COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        let mut ch = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 0, true);
        ch.feerate_sat_per_1000_weight = feerate;
        ch.unspendable_punishment_reserve = Some(1_000);
        ch.counterparty_unspendable_punishment_reserve = 1_000;
        ch.outbound_capacity_msat = (100_000 - 50_000 - 660 - 1_000) * 1000;
        ch.inbound_capacity_msat = (50_000 - 1_000) * 1000;
        ch
    }

    #[test]
    fn the_feerate_does_not_widen_the_allowance_for_a_splice() {
        // At 50,000 sat/kw the commitment fee would be 56,200 sats, but LDK lists both sides before it, so only the anchors are missing.
        for feerate in [253, 50_000] {
            assert!(!splice_suspected(&healthy_channel(feerate), 0, 0), "{feerate}");
            // One sat past the anchors and the margin is a splice at any feerate.
            let mut ch = healthy_channel(feerate);
            ch.inbound_capacity_msat -= (SPLICE_SUSPECT_MARGIN_SATS + 1) * 1000;
            assert!(splice_suspected(&ch, 0, 0), "{feerate}");
            ch.inbound_capacity_msat += 1000;
            assert!(!splice_suspected(&ch, 0, 0), "{feerate}: the margin itself is allowed");
        }
    }

    #[test]
    fn a_splice_out_is_the_users_only_when_their_side_fell_by_about_as_much() {
        // A 20,000-sat splice-out from books of 50,000 sats.
        assert!(user_side_fell_by(50_000_000, 30_000_000, 20_000_000, 0));
        assert!(user_side_fell_by(50_000_000, 31_660_000, 20_000_000, 0), "the allowance itself is allowed");
        assert!(!user_side_fell_by(50_000_000, 31_660_001, 20_000_000, 0));
        assert!(!user_side_fell_by(50_000_000, 50_000_000, 20_000_000, 0), "the user's side did not move");
        assert!(!user_side_fell_by(50_000_000, 55_000_000, 20_000_000, 0), "nor when it rose");
    }

    #[test]
    fn a_splice_out_within_the_allowance_is_no_evidence_of_the_user() {
        // A drop the allowance covers says nothing, even when the user's side fell by all of it.
        assert!(!user_side_fell_by(50_000_000, 48_340_000, 1_660_000, 0), "the allowance itself");
        assert!(!user_side_fell_by(50_000_000, 50_000_000, 1_000_000, 0), "a smaller drop with no fall at all");
        assert!(user_side_fell_by(50_000_000, 48_339_999, 1_660_001, 0), "one msat above it is weighed as before");
    }

    #[test]
    fn a_side_that_moved_by_much_more_than_the_part_does_not_pass_for_it() {
        // A 20,000-sat part, with 2,000 sats on their way.
        assert!(user_side_fell_by(50_000_000, 26_340_000, 20_000_000, 2_000_000), "the part, the allowance and the money on its way");
        assert!(!user_side_fell_by(50_000_000, 26_339_999, 20_000_000, 2_000_000), "one msat more");
        assert!(!user_side_fell_by(50_000_000, 0, 20_000_000, 2_000_000), "a fall of all of it");
        assert!(user_side_rose_by(50_000_000, 73_660_000, 20_000_000, 2_000_000), "the same bound for a rise");
        assert!(!user_side_rose_by(50_000_000, 73_660_001, 20_000_000, 2_000_000));
        assert!(user_side_rose_by(50_000_000, 68_340_000, 20_000_000, 0), "and the lower bound as before");
        assert!(!user_side_rose_by(50_000_000, 68_339_999, 20_000_000, 0));
    }

    #[test]
    fn only_a_change_within_ldks_drift_over_the_queued_amount_is_the_lsps_splice_in_alone() {
        assert!(lsp_splice_in_alone(50_000, 50_000), "the amount itself");
        assert!(lsp_splice_in_alone(50_002, 50_000), "ldk-node's own +2");
        assert!(lsp_splice_in_alone(51_660, 50_000), "the allowance itself");
        assert!(!lsp_splice_in_alone(51_661, 50_000), "one sat more holds a part of the user's");
        assert!(!lsp_splice_in_alone(49_999, 50_000), "less than the queued amount is not the LSP's alone");
        assert!(!lsp_splice_in_alone(-20_000, 50_000), "a splice-out merged into it");
        assert!(!lsp_splice_in_alone(80_300, 50_000), "a splice-in merged into it");
    }

    #[test]
    fn a_3000_sat_user_splice_out_is_taken_for_a_splice() {
        let mut ch = healthy_channel(2_500);
        ch.inbound_capacity_msat = (50_000 - 3_000 - 1_000) * 1000;
        assert!(splice_suspected(&ch, 0, 0), "3,000 sats are more than the anchors and the margin");
    }

    #[test]
    fn a_gap_a_pending_payment_explains_is_watched_and_never_paused() {
        let l = live(40_000_000, 40_000_000);
        let pending = Explained { below: true, above: false };
        let (c1, t1) = check_books(50_000_000, l, 0, pending, &BooksCheck::default(), 1);
        assert_eq!((c1.state, c1.direction, c1.sightings, t1), (CheckState::Watching, Some(GapDirection::Below), 0, Some(Transition::Watching)));
        let (c2, t2) = check_books(50_000_000, l, 0, pending, &c1, 2);
        let (c3, _) = check_books(50_000_000, l, 0, pending, &c2, 3);
        assert_eq!((c3.state, c3.sightings, t2), (CheckState::Watching, 0, None), "it waits for the payment");
        assert_eq!(c3.first_seen_ms, Some(1));
        // Once nothing explains it, two sightings pause it.
        let (c4, _) = check_books(50_000_000, l, 0, Explained::default(), &c3, 4);
        assert_eq!((c4.state, c4.sightings), (CheckState::Watching, 1));
        let (c5, t5) = check_books(50_000_000, l, 0, Explained::default(), &c4, 5);
        assert_eq!((c5.state, t5), (CheckState::Paused, Some(Transition::Paused)));
        // A pause already made stays while a payment is pending.
        let (c6, t6) = check_books(50_000_000, l, 0, pending, &c5, 6);
        assert_eq!((c6.state, t6), (CheckState::Paused, None));
    }

    #[test]
    fn a_surplus_a_pending_payment_explains_is_not_counted() {
        let l = live(70_000_000, 70_000_000);
        let pending = Explained { below: false, above: true };
        let (c1, _) = check_books(50_000_000, l, 0, pending, &BooksCheck::default(), 1);
        let (c2, t2) = check_books(50_000_000, l, 0, pending, &c1, 2);
        assert_eq!((c2.state, c2.direction, c2.sightings, t2), (CheckState::Ok, Some(GapDirection::Above), 0, None));
        let (c3, _) = check_books(50_000_000, l, 0, Explained::default(), &c2, 3);
        let (_, t4) = check_books(50_000_000, l, 0, Explained::default(), &c3, 4);
        assert_eq!(t4, Some(Transition::Paused));
    }

    #[test]
    fn backing_above_the_books_and_the_balance_is_a_gap_below() {
        // An old spend left 50,000 sats of backing on books and a balance of 30,000.
        let l = live(30_000_000, 30_000_000);
        let (c1, t1) = check_books(30_000_000, l, 50_000_000, Explained::default(), &BooksCheck::default(), 1);
        assert_eq!((c1.state, c1.direction, c1.gap_msat, t1), (CheckState::Watching, Some(GapDirection::Below), 20_000_000, Some(Transition::Watching)));
        let (c2, t2) = check_books(30_000_000, l, 50_000_000, Explained::default(), &c1, 2);
        assert_eq!((c2.state, t2), (CheckState::Paused, Some(Transition::Paused)));
        assert_eq!(gaps_below(30_000_000, l, 50_000_000), (false, true));
        // A balance that holds the backing covers it: what the books lack is a surplus.
        let (c, _) = check_books(30_000_000, live(50_000_000, 50_000_000), 50_000_000, Explained::default(), &BooksCheck::default(), 1);
        assert_eq!(c.direction, Some(GapDirection::Above));
        // One that holds only part of it leaves the rest a gap below.
        let (c, _) = check_books(30_000_000, live(40_000_000, 40_000_000), 50_000_000, Explained::default(), &BooksCheck::default(), 1);
        assert_eq!((c.direction, c.gap_msat), (Some(GapDirection::Below), 10_000_000));
        // Backing within the tolerance of the books is no gap.
        let (c, _) = check_books(30_000_000, l, 30_005_000, Explained::default(), &BooksCheck::default(), 1);
        assert_eq!((c.state, c.direction), (CheckState::Ok, None));
    }

    #[test]
    fn categories_name_backing_above_the_books() {
        use crate::stable_manager::tests::{CHANNEL_ID_HEX, COUNTERPARTY_HEX, USER_CHANNEL_ID_DECIMAL};
        let ch = make_channel(CHANNEL_ID_HEX, USER_CHANNEL_ID_DECIMAL, COUNTERPARTY_HEX, 100_000, 50_000_000, true);
        let below = BooksCheck { direction: Some(GapDirection::Below), ..Default::default() };
        let backing_only = DisagreementContext { backing_above_books: true, live_covers_books: true, ..Default::default() };
        assert_eq!(disagreement_categories(&below, &ch, 0, &backing_only), ["backing_above_books"]);
        let both = DisagreementContext { backing_above_books: true, ..Default::default() };
        assert_eq!(disagreement_categories(&below, &ch, 0, &both), ["backing_above_books", "books_above_live"]);
    }

    #[test]
    fn a_pause_below_holds_top_ups_and_a_lasting_surplus_is_logged() {
        let figures = serde_json::json!({ "booked_msat": 23_000_000, "live_low_msat": 30_000_000 });
        let check = BooksCheck { state: CheckState::Paused, direction: Some(GapDirection::Below), gap_msat: 20_000_000, ..Default::default() };
        let (name, detail) = transition_row(Some(Transition::Paused), &check, &figures).unwrap();
        assert_eq!((name, &detail["direction"], &detail["gap_msat"], &detail["effect"]), ("BOOKED_BALANCE_MISMATCH", &"below".into(), &20_000_000.into(), &"holds_top_ups".into()));
        let above = BooksCheck { state: CheckState::Paused, direction: Some(GapDirection::Above), gap_msat: 7_000_000, gap_kind: Some(GapKind::Surplus), ..Default::default() };
        let (name, detail) = transition_row(Some(Transition::Paused), &above, &figures).unwrap();
        assert_eq!((name, &detail["direction"], &detail["gap_kind"], &detail["gap_msat"], &detail["booked_msat"]), ("BOOKED_BALANCE_MISMATCH", &"above".into(), &"surplus".into(), &7_000_000.into(), &23_000_000.into()));
        assert_eq!((&detail["live_low_msat"], &detail["effect"]), (&30_000_000.into(), &"logged".into()));
        assert_eq!(transition_row(Some(Transition::Cleared), &check, &figures).unwrap().0, "BOOKED_BALANCE_MISMATCH_CLEARED");
        assert!(transition_row(Some(Transition::Watching), &check, &figures).is_none());
        assert!(transition_row(None, &check, &figures).is_none());
    }

    #[test]
    fn a_pause_names_the_side_its_gap_is_on() {
        // Books and balance at 30,000 sats under 40,000 of backing: the balance is not below the books, the backing is above them.
        let l = live(30_000_000, 30_000_000);
        let (c1, _) = check_books(30_000_000, l, 40_000_000, Explained::default(), &BooksCheck::default(), 1);
        let (c2, t2) = check_books(30_000_000, l, 40_000_000, Explained::default(), &c1, 2);
        let (_, detail) = transition_row(t2, &c2, &serde_json::json!({})).unwrap();
        assert_eq!((&detail["direction"], &detail["gap_kind"], &detail["gap_msat"]), (&"below".into(), &"backing".into(), &10_000_000.into()));
        // Books at 30,000 sats over a balance of 20,000: the balance is below the books.
        let l = live(20_000_000, 20_000_000);
        let (c1, _) = check_books(30_000_000, l, 20_000_000, Explained::default(), &BooksCheck::default(), 1);
        let (c2, t2) = check_books(30_000_000, l, 20_000_000, Explained::default(), &c1, 2);
        let (_, detail) = transition_row(t2, &c2, &serde_json::json!({})).unwrap();
        assert_eq!((&detail["direction"], &detail["gap_kind"], &detail["gap_msat"]), (&"below".into(), &"balance".into(), &10_000_000.into()));
    }

    #[test]
    fn the_check_counts_forwards_waiting_in_the_inbox() {
        assert_eq!(booked_with_queued(50_000_000, cur(2_000_500, 1, 700_000, 1)), 48_699_500);
        assert_eq!(booked_with_queued(1_000, cur(2_000_500, 1, 0, 0)), -1_999_500, "a queued spend may take the books below zero");
        assert_eq!(booked_with_queued(-1_999_500, cur(0, 0, 2_000_500, 1)), 1_000, "and a queued receipt nets against it");
        assert_eq!(booked_with_queued(50_000_000, ForwardCursor::default()), 50_000_000);
    }

    #[test]
    fn books_below_zero_are_checked_at_their_signed_figure() {
        // Books 10,000 sats below zero against a user holding nothing, then 10,000 sats: the gap is all of what the books owe.
        let (c, _) = check_books(-10_000_000, live(0, 0), 0, Explained::default(), &BooksCheck::default(), 1);
        assert_eq!((c.direction, c.gap_kind, c.gap_msat), (Some(GapDirection::Above), Some(GapKind::Surplus), 10_000_000));
        let (c, _) = check_books(-10_000_000, live(10_000_000, 10_000_000), 0, Explained::default(), &BooksCheck::default(), 1);
        assert_eq!(c.gap_msat, 20_000_000);
        assert_eq!(gaps_below(-10_000_000, live(0, 0), 5_000), (false, false), "the backing is weighed against the live balance, never against books below zero");
        assert_eq!(native_difference(-10_000_000, 0, 0), None, "books below zero hold no native");
        // A fall from books below zero is weighed from their signed figure.
        assert!(user_side_rose_by(-10_000_000, 10_000_000, 20_000_000, 0));
        assert!(!user_side_fell_by(-10_000_000, 0, 20_000_000, 0));
        assert!(user_side_held_still(-1_000, 0, 0));
        assert!(!user_side_held_still(-2_000_000, 0, 0), "a user holding nothing is 2,000 sats above books 2,000 sats below zero");
        // A splice is weighed at what the channel held when the check read money above books below zero.
        let above = BooksCheck { direction: Some(GapDirection::Above), gap_msat: 15_000_000, booked_msat: Some(-10_000_000), ..BooksCheck::default() };
        assert_eq!(splice_weighed_msat(-10_000_000, &above), 5_000_000);
        assert_eq!(splice_weighed_msat(-4_000_000, &above), -4_000_000, "a booking since the check weighs the books as they stand");
        assert_eq!(splice_weighed_msat(-10_000_000, &BooksCheck { direction: Some(GapDirection::Below), ..above.clone() }), -10_000_000);
    }

    #[test]
    fn a_pause_is_due_a_restart_only_once_logged_on_an_earlier_check() {
        let (l, quiet) = (live(70_000_000, 70_000_000), Explained::default());
        let (c1, t1) = check_books(50_000_000, l, 0, quiet, &BooksCheck::default(), 1);
        assert!(!restartable(&c1, quiet) && !restart_due(&c1, t1, quiet), "a surplus seen once");
        let (c2, t2) = check_books(50_000_000, l, 0, quiet, &c1, 2);
        assert_eq!((c2.state, t2), (CheckState::Paused, Some(Transition::Paused)));
        assert!(restartable(&c2, quiet), "the check that logs the pause takes the first reading");
        assert!(!restart_due(&c2, t2, quiet), "but starts nothing again");
        let (c3, t3) = check_books(50_000_000, l, 0, quiet, &c2, 3);
        assert!(restart_due(&c3, t3, quiet), "the pause carried on to a later check");
        // Books that agree again, or a pause cleared by a gap the other way, are not due.
        let (agree, t) = check_books(70_000_000, l, 0, quiet, &c3, 4);
        assert!(!restartable(&agree, quiet) && !restart_due(&agree, t, quiet));
        let (cleared, t) = check_books(50_000_000, live(40_000_000, 40_000_000), 0, quiet, &c3, 4);
        assert_eq!(t, Some(Transition::Cleared));
        assert!(!restartable(&cleared, quiet) && !restart_due(&cleared, t, quiet));
    }

    #[test]
    fn a_pause_of_the_backing_is_never_restarted() {
        let quiet = Explained::default();
        // Books and balance at 30,000 sats under 40,000 of backing: books started from the balance would leave the same gap.
        let l = live(30_000_000, 30_000_000);
        let mut check = BooksCheck::default();
        for now_ms in 1..=4 {
            let (next, transition) = check_books(30_000_000, l, 40_000_000, quiet, &check, now_ms);
            assert!(!restartable(&next, quiet) && !restart_due(&next, transition, quiet), "{now_ms}");
            check = next;
        }
        assert_eq!((check.state, check.gap_kind), (CheckState::Paused, Some(GapKind::Backing)));
    }

    #[test]
    fn a_pause_anything_pending_could_explain_waits() {
        for (booked_msat, l) in [(50_000_000, live(40_000_000, 40_000_000)), (50_000_000, live(70_000_000, 70_000_000))] {
            let (c1, _) = check_books(booked_msat, l, 0, Explained::default(), &BooksCheck::default(), 1);
            let (c2, _) = check_books(booked_msat, l, 0, Explained::default(), &c1, 2);
            // A payment pending either way may still move the balance or the books, so the pause waits while it lasts.
            for pending in [Explained { below: true, above: false }, Explained { below: false, above: true }, Explained { below: true, above: true }] {
                let (c3, t3) = check_books(booked_msat, l, 0, pending, &c2, 3);
                assert_eq!((c3.state, t3), (CheckState::Paused, None), "{pending:?}");
                assert!(!restartable(&c3, pending) && !restart_due(&c3, t3, pending), "{pending:?} {:?}", c3.direction);
            }
            let (c3, t3) = check_books(booked_msat, l, 0, Explained::default(), &c2, 3);
            assert_eq!(restart_due(&c3, t3, Explained::default()), c3.direction == Some(GapDirection::Above), "{:?}", c3.direction);
        }
    }

    #[test]
    fn books_started_again_from_the_live_balance_agree_with_it() {
        // The user's 50,000 sats as LDK lists them: their spendable side and the reserve it holds for them, the figure the books start from.
        let ch = healthy_channel(2_500);
        let user_msat = ch.inbound_capacity_msat + ch.counterparty_unspendable_punishment_reserve * 1000;
        let l = live_user_balance(&ch, 0);
        assert_eq!((l.low_msat, l.high_msat), (user_msat, user_msat));
        let booked = i64::try_from(user_msat).unwrap();
        let fresh = restarted_check(booked, 0, 7);
        assert_eq!(fresh, BooksCheck { checked_at_ms: Some(7), booked_msat: Some(booked), ..BooksCheck::default() });
        // Checked on a later pass, they agree with the balance, with any backing it covers.
        for backing_msat in [0, 30_000_000, user_msat] {
            let (c, t) = check_books(booked, l, backing_msat, Explained::default(), &fresh, 8);
            assert_eq!((c.state, c.direction, c.gap_msat, c.sightings, t), (CheckState::Ok, None, 0, 0, None), "{backing_msat}");
        }
        // Backing above the balance is a gap of the backing once they start again, paused on and never restarted.
        let (c1, _) = check_books(booked, l, user_msat + 10_000_000, Explained::default(), &fresh, 8);
        let (c2, t2) = check_books(booked, l, user_msat + 10_000_000, Explained::default(), &c1, 9);
        assert_eq!((c2.state, c2.gap_kind, c2.gap_msat, t2), (CheckState::Paused, Some(GapKind::Backing), 10_000_000, Some(Transition::Paused)));
        let (c3, t3) = check_books(booked, l, user_msat + 10_000_000, Explained::default(), &c2, 10);
        assert!(!restart_due(&c3, t3, Explained::default()));
    }

    #[test]
    fn a_restart_row_names_the_gap_and_both_figures() {
        // Books at 50,000 sats over a balance of 30,000, first seen at 1,000 and paused since.
        let l = live(30_000_000, 30_000_000);
        let (c1, _) = check_books(50_000_000, l, 0, Explained::default(), &BooksCheck::default(), 1_000);
        let (c2, _) = check_books(50_000_000, l, 0, Explained::default(), &c1, 2_000);
        let (c3, _) = check_books(50_000_000, l, 0, Explained::default(), &c2, 3_000);
        let figures = serde_json::json!({ "booked_msat": 50_000_000, "live_low_msat": 30_000_000, "live_high_msat": 30_000_000, "categories": ["books_above_live"] });
        let detail = restart_detail(&c3, &figures);
        assert_eq!((&detail["direction"], &detail["gap_kind"], &detail["gap_msat"]), (&"below".into(), &"balance".into(), &20_000_000.into()));
        assert_eq!((&detail["gap_first_seen_ms"], &detail["sightings"], &detail["effect"]), (&1_000.into(), &3.into(), &"booked".into()));
        assert_eq!((&detail["booked_msat"], &detail["live_low_msat"], &detail["live_high_msat"]), (&50_000_000.into(), &30_000_000.into(), &30_000_000.into()));
        assert_eq!(detail["categories"], serde_json::json!(["books_above_live"]));
        // A surplus names its own side.
        let l = live(70_000_000, 70_000_000);
        let (c1, _) = check_books(50_000_000, l, 0, Explained::default(), &BooksCheck::default(), 1_000);
        let (c2, _) = check_books(50_000_000, l, 0, Explained::default(), &c1, 2_000);
        let detail = restart_detail(&c2, &serde_json::json!({}));
        assert_eq!((&detail["direction"], &detail["gap_kind"], &detail["gap_msat"], &detail["effect"]), (&"above".into(), &"surplus".into(), &20_000_000.into(), &"booked".into()));
    }

    #[test]
    fn a_gap_below_within_the_kept_gap_is_not_a_gap() {
        // Books of 50,000 sats over a balance of 30,000, and an operator kept the 20,000-sat gap.
        let kept = BooksCheck { kept_gap_msat: 20_000_000, ..BooksCheck::default() };
        let mut check = kept.clone();
        for (now_ms, live_msat) in [(1, 30_000_000), (2, 30_000_000), (3, 29_995_000), (4, 40_000_000)] {
            let (next, transition) = check_books(50_000_000, live(live_msat, live_msat), 0, Explained::default(), &check, now_ms);
            assert_eq!((next.state, next.direction, next.gap_msat, next.sightings, transition), (CheckState::Ok, None, 0, 0, None), "{now_ms}");
            assert_eq!(next.kept_gap_msat, 20_000_000, "{now_ms}");
            check = next;
        }
    }

    #[test]
    fn a_gap_below_past_the_kept_gap_pauses_again() {
        let kept = BooksCheck { kept_gap_msat: 20_000_000, ..BooksCheck::default() };
        // 1,000 sats more leave the user with nothing to book them: the whole gap is the figure.
        let l = live(29_000_000, 29_000_000);
        let (c1, t1) = check_books(50_000_000, l, 0, Explained::default(), &kept, 1);
        assert_eq!((c1.state, c1.direction, c1.gap_msat, c1.kept_gap_msat, t1), (CheckState::Watching, Some(GapDirection::Below), 21_000_000, 20_000_000, Some(Transition::Watching)));
        let (c2, t2) = check_books(50_000_000, l, 0, Explained::default(), &c1, 2);
        assert_eq!((c2.state, c2.gap_msat, c2.kept_gap_msat, t2), (CheckState::Paused, 21_000_000, 20_000_000, Some(Transition::Paused)));
    }

    #[test]
    fn the_kept_gap_clears_only_when_the_raw_gap_is_within_tolerance() {
        let kept = BooksCheck { kept_gap_msat: 20_000_000, ..BooksCheck::default() };
        // Part of the way back, or just past the tolerance, it stays.
        for live_msat in [40_000_000, 49_994_000] {
            let (c, _) = check_books(50_000_000, live(live_msat, live_msat), 0, Explained::default(), &kept, 1);
            assert_eq!(c.kept_gap_msat, 20_000_000, "{live_msat}");
        }
        // A check that a pending payment explains still clears it once the books and the balance agree.
        let (cleared, _) = check_books(50_000_000, live(49_995_000, 49_995_000), 0, Explained { below: true, above: true }, &kept, 2);
        assert_eq!((cleared.state, cleared.kept_gap_msat), (CheckState::Ok, 0));
        // A surplus has no gap below, so it clears it as well.
        let (surplus, _) = check_books(50_000_000, live(70_000_000, 70_000_000), 0, Explained::default(), &kept, 2);
        assert_eq!((surplus.direction, surplus.kept_gap_msat), (Some(GapDirection::Above), 0));
        // Once cleared, the same 10,000-sat gap is watched again.
        let (again, t) = check_books(50_000_000, live(40_000_000, 40_000_000), 0, Explained::default(), &cleared, 3);
        assert_eq!((again.state, again.gap_msat, t), (CheckState::Watching, 10_000_000, Some(Transition::Watching)));
    }

    #[test]
    fn a_kept_backing_gap_does_not_hide_a_later_missed_spend() {
        // Books and balance at 100,000 sats under 110,000 of backing, and the 10,000-sat gap of the backing kept.
        let kept = BooksCheck { kept_gap_msat: 10_000_000, ..BooksCheck::default() };
        let (c, _) = check_books(100_000_000, live(100_000_000, 100_000_000), 110_000_000, Explained::default(), &kept, 1);
        assert_eq!((c.state, c.direction, c.kept_gap_msat), (CheckState::Ok, None, 10_000_000));
        // A spend of 8,000 sats the books never see: 18,000 sats are missing in all, past the 10,000 kept.
        let l = live(92_000_000, 92_000_000);
        let (c1, _) = check_books(100_000_000, l, 110_000_000, Explained::default(), &c, 2);
        let (c2, t2) = check_books(100_000_000, l, 110_000_000, Explained::default(), &c1, 3);
        assert_eq!((c2.state, c2.direction, c2.gap_kind, c2.gap_msat, t2), (CheckState::Paused, Some(GapDirection::Below), Some(GapKind::Backing), 18_000_000, Some(Transition::Paused)));
    }

    #[test]
    fn only_a_surplus_pause_may_restart() {
        let quiet = Explained::default();
        let paused = |direction, gap_kind| BooksCheck { state: CheckState::Paused, direction: Some(direction), gap_kind, ..BooksCheck::default() };
        assert!(restartable(&paused(GapDirection::Above, Some(GapKind::Surplus)), quiet));
        assert!(restart_due(&paused(GapDirection::Above, Some(GapKind::Surplus)), None, quiet));
        for gap_kind in [Some(GapKind::Balance), Some(GapKind::Backing), None] {
            assert!(!restartable(&paused(GapDirection::Below, gap_kind), quiet), "{gap_kind:?}");
            assert!(!restart_due(&paused(GapDirection::Below, gap_kind), None, quiet), "{gap_kind:?}");
        }
        // A gap of the balance below that lasts stays paused and is never due.
        let mut check = BooksCheck::default();
        for now_ms in 1..=5 {
            let (next, transition) = check_books(50_000_000, live(40_000_000, 40_000_000), 0, quiet, &check, now_ms);
            assert!(!restart_due(&next, transition, quiet), "{now_ms}");
            check = next;
        }
        assert_eq!((check.state, check.gap_kind), (CheckState::Paused, Some(GapKind::Balance)));
    }

    #[test]
    fn a_surplus_restart_keeps_the_kept_gap() {
        let quiet = Explained::default();
        // Books of 30,000 sats under a balance of 50,000 and 60,000 of backing, whose 10,000-sat gap an operator kept.
        let kept = BooksCheck { kept_gap_msat: 10_000_000, ..BooksCheck::default() };
        let l = live(50_000_000, 50_000_000);
        let (c1, _) = check_books(30_000_000, l, 60_000_000, quiet, &kept, 1);
        let (c2, t2) = check_books(30_000_000, l, 60_000_000, quiet, &c1, 2);
        assert_eq!((c2.state, c2.gap_kind, c2.kept_gap_msat, t2), (CheckState::Paused, Some(GapKind::Surplus), 10_000_000, Some(Transition::Paused)));
        assert!(restartable(&c2, quiet));
        let fresh = restarted_check(50_000_000, c2.kept_gap_msat, 3);
        assert_eq!(fresh, BooksCheck { checked_at_ms: Some(3), booked_msat: Some(50_000_000), kept_gap_msat: 10_000_000, ..BooksCheck::default() });
        // The books started again hold the balance, and the backing's gap stays kept.
        let (c3, t3) = check_books(50_000_000, l, 60_000_000, quiet, &fresh, 4);
        assert_eq!((c3.state, c3.direction, c3.kept_gap_msat, t3), (CheckState::Ok, None, 10_000_000, None));
    }

    #[test]
    fn top_ups_are_held_only_by_a_pause_below_or_unreadable_books() {
        use stable_channels::db::{Database, DB_FILENAME};
        const UID: u128 = 274_877_906_944_000_000_000_000_000_000_000_000_017;
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(dir.path()).unwrap();
        assert!(!books_hold(&db, UID), "no books");
        assert!(db.anchor_booked_balance(UID, "5e1d", 50_000_000, 100_000, ForwardCursor::default(), serde_json::json!({})).unwrap());
        let held = |check: BooksCheck| {
            db.save_books_check(UID, &check, None).unwrap();
            books_hold(&db, UID)
        };
        assert!(!held(BooksCheck::default()));
        assert!(!held(BooksCheck { state: CheckState::Watching, direction: Some(GapDirection::Below), ..BooksCheck::default() }));
        assert!(!held(BooksCheck { state: CheckState::Paused, direction: Some(GapDirection::Above), gap_kind: Some(GapKind::Surplus), ..BooksCheck::default() }));
        assert!(held(BooksCheck { state: CheckState::Paused, direction: Some(GapDirection::Below), gap_kind: Some(GapKind::Backing), ..BooksCheck::default() }));
        // A row that cannot be read may be paused, so it holds them too.
        let conn = rusqlite::Connection::open(dir.path().join(DB_FILENAME)).unwrap();
        conn.execute("UPDATE booked_balances SET gap_sightings = 'many' WHERE user_channel_id = ?1", [UID.to_string()]).unwrap();
        assert!(books_hold(&db, UID));
        // Closed books hold nothing, paused or not.
        conn.execute("UPDATE booked_balances SET gap_sightings = 2, closed_at = 1 WHERE user_channel_id = ?1", [UID.to_string()]).unwrap();
        assert!(!books_hold(&db, UID));
    }
}
