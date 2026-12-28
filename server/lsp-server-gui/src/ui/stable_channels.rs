use dioxus::prelude::*;

use crate::actions;
use crate::format::{format_sats, format_usd, local_datetime};
use crate::health::{stable_drift, Drift};
use sc_rest_client::sc_protos::stable::{OpenStableCut, EDIT_STABLE_CHANNEL_PATH, LIST_STABLE_CHANNELS_PATH, REVIEW_STABLE_CUT_PATH};

use crate::state::{permission_for, AppCtx, CutChoice, CutReviewResult, Dialog, Drawer, Op, ReviewStableCutForm};
use crate::ui::channels::drift_pill;
use crate::ui::widgets::{Amount, Bubble, Card, Empty, Field, Gate, Icon, Kv, Modal, NoAccess, Peer, Pill, RefreshBtn, Spinner, TextInput, Th};
use crate::ui::{close_dialog, open_dialog, open_drawer};

const HELP_CHANNEL_ID: &str = "ID of the channel whose target you set.";
const HELP_DRIFT: &str =
	"Backing at the latest price, and its drift from the USD target. Green is above, red is below. Open the channel to see when a stability payment is due.";
const HELP_COUNTERPARTY: &str = "The peer's node ID.";
const HELP_LOCATION: &str = "Country and IP the user's wallet last connected from. Tor and VPN users show their exit, not their real location.";
const HELP_STABLE_USD: &str = "The USD value this channel is kept at.";
const HELP_BACKING: &str = "Bitcoin that backs the USD target.";
const HELP_ROLE: &str = "Whether this side is acting as the stable-value receiver or provider.";
const HELP_NOTE: &str = "Your note for this channel. Don't put secrets here.";
const HELP_CUTS: &str = "Cuts to this channel's stable target that no one has reviewed yet.";
const HELP_CUT_REASON: &str = "Why you chose this, kept with the review in the channel's history. Don't put secrets here.";
const CUTS_INTRO: &str = "Each cut lowered this channel's stable target and may have taken too much. Confirm it if the user spent the sats, or give it back if they did not.";
const HELP_CUTS_WAITING: &str = "A splice-out on this channel has not locked yet, so there is nothing to review until it has.";
/// Shown for a cut whose splice-out still waits to lock.
const SPLICE_WAITS: &str = "A splice-out on this channel has not locked yet. Once it has, the LSP confirms this cut by itself if the splice-out took these sats. There is nothing to do until then.";
const CONFIRM_TITLE: &str = "Confirm as the user's spend";
const CONFIRM_EFFECT: &str = "Nothing changes: the cut stands, the target and the backing stay as they are, and confirming sends nothing to the user's wallet. The cut leaves this list and cannot be given back later.";
const GIVE_BACK_TITLE: &str = "Give back: not a spend";
const GIVE_BACK_EFFECT: &str = "The stable target and its backing go up again, out of sats in the user's own balance outside the stable part, valued at today's BTC price and never by more than the cut took. No funds move, apart from the 1 msat that carries the next balance sync to tell the user's wallet the new target.";
const GIVE_BACK_AGAIN: &str = "The LSP prices the give-back at the moment of the review, once it has read the user's balance from its node. If the user's balance or the BTC price has changed by then, the result can differ from this preview: smaller, or larger up to the whole cut, or the give-back can be refused. It is never more than the cut took.";
const GIVEN_BACK_NEXT: &str = "No funds moved. The user's wallet is told the new target with the next balance sync, which carries 1 msat.";
/// Put before a refusal kept from the last review: the list read since may no longer give its reason.
const LAST_REVIEW_REFUSED: &str = "The last review was refused:";
const CUT_GONE: &str = "This cut is no longer in the LSP's list of cuts to review: it was already reviewed, or its channel is closed.";
const CUTS_NOT_LOADED: &str = "The list of cuts is not loaded.";
/// Shown for a refusal that arrives as a bare code and not as one of the daemon's sentences.
pub(crate) const UNKNOWN_REFUSAL: &str = "The LSP does not allow this right now, for a reason this version of the app does not know.";
/// A failed read behind a listed cut attempted no review, so each place in the list says only what cannot be done now.
pub(crate) const LIST_FAILED_REVIEW: &str = "The LSP could not read what a review of this cut needs, so the cut cannot be reviewed right now.";
pub(crate) const LIST_FAILED_GIVE_BACK: &str = "The LSP could not read what a give-back of this cut needs, so nothing can be given back right now.";
/// Shown when the list allows a give-back in name and puts no sats to it.
pub(crate) const NOTHING_TO_GIVE_BACK: &str = "The LSP's list shows nothing to give back for this cut right now.";
const HELP_BOOKS: &str = "How the LSP's books of the user's balance compare with the channel: Books OK when they agree, Checking while the user holds less than the books or the stable part is above them, Disagrees once a gap lasts, including money the books cannot name, and Not checked when no check has been made for half an hour, with what the last one found. The books only log; they change no payment.";

/// Books with no check for this long read as not checked; the daemon writes a check's time at least every ten minutes.
pub const BOOKS_STALE_AFTER_MS: i64 = 30 * 60 * 1000;

#[derive(Clone, PartialEq)]
struct StableRow {
	channel_id: String,
	user_channel_id: String,
	counterparty: String,
	expected_usd: f64,
	backing_sats: u64,
	is_stable_receiver: bool,
	note: String,
	drift: Option<Drift>,
	/// Where the wallet last connected from (newest recorded location).
	location: Option<sc_rest_client::sc_protos::stable::PeerLocation>,
	/// Live connection state from the loaded peer list; None when it is not loaded.
	connected: Option<bool>,
	/// The books' state (ok, watching or paused), the balance they hold and their last gap; all None until the books start.
	books_state: Option<String>,
	booked_sats: Option<u64>,
	gap_sats: Option<u64>,
	gap_since_ms: Option<i64>,
	gap_kind: Option<String>,
	/// When the books were last checked, in unix milliseconds; None before the first check, or from a daemon that does not say.
	checked_at_ms: Option<i64>,
	/// Cuts on this channel that no one has reviewed.
	open_cuts: usize,
	/// Those of them whose splice-out still waits to lock, so there is nothing to review yet.
	waiting_cuts: usize,
}

/// Why the daemon refuses a review or a give-back; it sends each as a sentence of its own, never as a code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CutRefusal {
	Loading,
	NotOpen,
	ChannelClosed,
	UpdatePending,
	CheckOpen,
	NoPrice,
	NodeUnavailable,
	TradeAfterCut,
	EditAfterCut,
	TopUpPending,
	ReserveHidden,
	SpliceSuspected,
	NotCovered,
	BooksChanged,
	Failed,
}

impl CutRefusal {
	pub(crate) const ALL: [Self; 15] = [
		Self::Loading,
		Self::NotOpen,
		Self::ChannelClosed,
		Self::UpdatePending,
		Self::CheckOpen,
		Self::NoPrice,
		Self::NodeUnavailable,
		Self::TradeAfterCut,
		Self::EditAfterCut,
		Self::TopUpPending,
		Self::ReserveHidden,
		Self::SpliceSuspected,
		Self::NotCovered,
		Self::BooksChanged,
		Self::Failed,
	];

	/// The daemon's words for this refusal, by which the app knows it.
	pub(crate) fn daemon_words(self) -> &'static str {
		match self {
			Self::Loading => "Channels are still loading; retry the review shortly",
			Self::NotOpen => "No open cut has this id: it is unknown or was reviewed already",
			Self::ChannelClosed => "The cut's channel is closed, so the cut cannot be reviewed",
			Self::UpdatePending => "A balance correction on this channel is still being saved; retry the review after it",
			Self::CheckOpen => "A balance check is open on this channel; retry the review once it has ended",
			Self::NoPrice => "BTC price is unavailable; retry the review shortly",
			Self::NodeUnavailable => "The node did not list its channels; retry the review shortly",
			Self::TradeAfterCut => "A trade was accepted on this channel after the cut, so the cut can only be confirmed",
			Self::EditAfterCut => "The channel was edited after the cut, so the cut can only be confirmed",
			Self::TopUpPending => "A stability payment to this channel is not settled yet, so nothing is given back until it is; the cut can still be confirmed",
			Self::ReserveHidden => "The node does not show the user's balance while it is at or under the channel reserve, so nothing is given back until it is above the reserve; the cut can still be confirmed",
			Self::SpliceSuspected => "The node's balances for this channel do not add up to its value, as happens while a splice is not locked yet or a payment is still settling, so nothing is given back until they do; the cut can still be confirmed",
			Self::NotCovered => "Less than one cent of this cut can be given back out of the user's balance outside the stable part right now, so nothing is given back",
			Self::BooksChanged => "The channel's saved books are not the ones this review read; retry the review",
			Self::Failed => "The review could not be read or saved; nothing was changed",
		}
	}

	/// The one sentence the operator reads for this refusal.
	pub(crate) fn sentence(self) -> &'static str {
		match self {
			Self::Loading => "The LSP is still loading its channels, so no cut can be reviewed until it has finished.",
			Self::NotOpen => "This cut is no longer open: it was already reviewed, or the LSP does not know it.",
			Self::ChannelClosed => "The LSP finds no open channel for this cut, so the cut cannot be reviewed.",
			Self::UpdatePending => "The LSP is still saving a change to this channel's balances, so the cut cannot be reviewed until that is saved.",
			Self::CheckOpen => "A balance check is open on this channel, so the cut cannot be reviewed until that check has ended.",
			Self::NoPrice => "The LSP has no current BTC price, so the cut cannot be reviewed until it has one.",
			Self::NodeUnavailable => "The LSP could not read this channel's balance from its node, so nothing can be given back until it can.",
			Self::TradeAfterCut => "A trade was accepted on this channel after the cut, so the cut can no longer be given back and can only be confirmed.",
			Self::EditAfterCut => "This stable channel was edited after the cut, so the cut can no longer be given back and can only be confirmed.",
			Self::TopUpPending => "A stability payment to this channel has no outcome yet, so nothing can be given back until it has one.",
			Self::ReserveHidden => "The node does not show the user's balance while it is at or under the channel reserve, so nothing can be given back until the balance is above the reserve.",
			Self::SpliceSuspected => "This channel's balances do not add up to its value, as happens while a splice is not locked yet or a payment is still settling, so nothing can be given back until they do.",
			Self::NotCovered => "The LSP can give back less than one cent of this cut out of the user's balance outside the stable part right now, so it gives nothing back.",
			Self::BooksChanged => "The channel's saved target and backing do not match what the LSP is working with, so the cut cannot be reviewed right now.",
			Self::Failed => "The LSP could not read or save what this review needs, so nothing was changed.",
		}
	}
}

/// A refusal in plain words: the sentence for a kind the app knows, else the daemon's own sentence, and never a bare code.
pub(crate) fn cut_refusal_text(reason: &str) -> String {
	let reason = reason.trim();
	match CutRefusal::ALL.iter().find(|kind| kind.daemon_words() == reason) {
		Some(kind) => kind.sentence().to_owned(),
		// A newer daemon's sentence reads as it is; one word without a space is a code, which is not shown.
		None if reason.contains(' ') => reason.to_owned(),
		None => UNKNOWN_REFUSAL.to_owned(),
	}
}

/// A reason the list gives, in plain words; a failed read gets `failed`, the sentence for its place in the list.
fn list_reason_text(reason: &str, failed: &str) -> String {
	if reason.trim() == CutRefusal::Failed.daemon_words() { failed.to_owned() } else { cut_refusal_text(reason) }
}

/// Whether the daemon's list takes a review of this cut at all right now.
pub(crate) fn confirm_allowed(cut: &OpenStableCut) -> bool {
	cut.blocked_reason.trim().is_empty()
}

/// Whether the daemon's list lets this cut be given back right now; the figures alone never open it.
pub(crate) fn give_back_allowed(cut: &OpenStableCut) -> bool {
	confirm_allowed(cut) && !cut.confirm_only && cut.confirm_only_reason.trim().is_empty() && cut.give_back_sats > 0
}

/// Why no review of this cut is taken now; None when one is.
fn blocked_text(cut: &OpenStableCut) -> Option<String> {
	(!confirm_allowed(cut)).then(|| list_reason_text(&cut.blocked_reason, LIST_FAILED_REVIEW))
}

/// Why a cut that can be confirmed cannot be given back now; None when it can, or when no review is taken at all.
fn give_back_refusal(cut: &OpenStableCut) -> Option<String> {
	if !confirm_allowed(cut) || give_back_allowed(cut) {
		return None;
	}
	if cut.confirm_only || !cut.confirm_only_reason.trim().is_empty() {
		return Some(list_reason_text(&cut.confirm_only_reason, LIST_FAILED_GIVE_BACK));
	}
	Some(NOTHING_TO_GIVE_BACK.to_owned())
}

/// What the list allows for a cut, and the tone of its pill.
fn cut_state(cut: &OpenStableCut) -> (&'static str, &'static str) {
	if !confirm_allowed(cut) {
		("Cannot be reviewed now", "muted")
	} else if cut.splice_waits {
		("Waiting for the splice-out", "muted")
	} else if give_back_allowed(cut) {
		("Can be given back", "success")
	} else {
		("Can only be confirmed", "warning")
	}
}

/// What made the cut and why it may have taken too much; None from a daemon that does not say, or for a source this version does not know.
fn cut_cause(cut: &OpenStableCut) -> Option<String> {
	let made_by = match (cut.source.as_str(), cut.doubt.as_str()) {
		("balance_check", "") => return Some("The balance check made this cut: the user's balance stayed below the backing on two checks in a row.".to_owned()),
		("balance_check", _) => "The balance check made this cut",
		("forward", _) => "A payment out of the channel made this cut",
		("splice", _) => "A splice made this cut",
		_ => return None,
	};
	Some(match cut.doubt.as_str() {
		"payment_pending" => format!("{made_by} while another payment of the user's was pending. If that payment failed, its sats came back and the cut took too much."),
		"balances_unread" | "channel_not_in_report" => format!("{made_by} while the LSP could not read the channel's figures from its node, so it may have taken too much."),
		"balances_do_not_add_up" => format!("{made_by} while the node's figures for the channel did not add up, as when a splice has not locked or a payment is still settling, so it may have taken too much."),
		"splice_not_locked" => format!("{made_by} while a splice-out on the channel waited to lock."),
		_ => format!("{made_by}."),
	})
}

/// Sats with their dollars, as "100,000 sats ($100.00)".
fn sats_and_usd(sats: u64, usd: f64) -> String {
	format!("{} sats ({})", format_sats(sats), format_usd(usd))
}

/// A target with its backing, as "Target $900.00, backing 900,000 sats".
fn target_and_backing(usd: f64, sats: u64) -> String {
	format!("Target {}, backing {} sats", format_usd(usd), format_sats(sats))
}

/// Dollars as whole cents, which is how they are shown and compared.
fn cents(usd: f64) -> i64 {
	(usd * 100.0).round() as i64
}

/// What a give-back would return now, by the list's figures, and whether that is all the cut took; None when the list does not allow one.
fn give_back_preview(cut: &OpenStableCut) -> Option<String> {
	if !give_back_allowed(cut) {
		return None;
	}
	let back = sats_and_usd(cut.give_back_sats, cut.give_back_usd);
	// The dollars are what the target lost, so all of them back is the whole amount, on however many sats today's price puts them.
	let whole_dollars = cents(cut.give_back_usd) >= cents(cut.usd_deducted);
	if whole_dollars && cut.give_back_sats >= cut.sats_deducted {
		return Some(format!("Giving it back now returns the whole cut: {back}."));
	}
	if whole_dollars {
		return Some(format!("Giving it back now returns the whole {} the cut took, on {} sats at today's BTC price.", format_usd(cut.usd_deducted), format_sats(cut.give_back_sats)));
	}
	let took = sats_and_usd(cut.sats_deducted, cut.usd_deducted);
	Some(format!("Giving it back now returns {back}. That is part of the cut, which took {took}. What is left out is not given back later: a cut is reviewed only once."))
}

/// How many of the listed cuts are on this channel, and how many of those wait for a splice-out to lock.
fn open_cut_count(cuts: &[OpenStableCut], user_channel_id: &str) -> (usize, usize) {
	let own = || cuts.iter().filter(|cut| cut.user_channel_id == user_channel_id);
	(own().count(), own().filter(|cut| cut.splice_waits).count())
}

/// The row's marker for its open cuts, its tone and its tooltip; None when it has none.
fn cuts_marker(open: usize, waiting: usize) -> Option<(String, &'static str, &'static str)> {
	match open.saturating_sub(waiting) {
		0 if open == 0 => None,
		0 => Some(("Splice-out not locked".to_owned(), "muted", HELP_CUTS_WAITING)),
		1 => Some(("1 cut to review".to_owned(), "warning", HELP_CUTS)),
		n => Some((format!("{n} cuts to review"), "warning", HELP_CUTS)),
	}
}

/// When the cut was made, in local time.
fn cut_when(cut: &OpenStableCut) -> String {
	local_datetime(u64::try_from(cut.cut_at_ms / 1000).unwrap_or(0))
}

/// The BTC price the cut's row stored, exact also for a cut that took the whole target. None for a row that stored none, which the list sends as 0.
fn cut_price_text(cut: &OpenStableCut) -> Option<String> {
	(cut.price_at_cut.is_finite() && cut.price_at_cut > 0.0).then(|| format_usd(cut.price_at_cut))
}

/// The cut's BTC price as the review view shows it: the stored price, or that none was recorded.
fn cut_price_shown(cut: &OpenStableCut) -> String {
	cut_price_text(cut).unwrap_or_else(|| "Not recorded".to_owned())
}

/// What the cut took, and at which price; a row without a price says so and shows none.
fn cut_taken_line(cut: &OpenStableCut) -> String {
	let took = format!("Took {}", sats_and_usd(cut.sats_deducted, cut.usd_deducted));
	match cut_price_text(cut) {
		Some(price) => format!("{took} at a BTC price of {price}"),
		None => format!("{took}; the BTC price was not recorded"),
	}
}

/// The target and backing the cut left.
fn cut_left_line(cut: &OpenStableCut) -> String {
	format!("Left a target of {} on {} sats of backing", format_usd(cut.expected_usd_after), format_sats(cut.backing_sats_after))
}

/// What a stored review did, from the figures the daemon answered with.
pub(crate) fn cut_result_text(result: &CutReviewResult) -> String {
	let target = format_usd(result.new_expected_usd);
	let backing = format_sats(result.new_backing_sats);
	match result.choice {
		CutChoice::NotASpend => {
			format!("Cut given back: {}. The target is now {target} and the backing {backing} sats.", sats_and_usd(result.given_back_sats, result.given_back_usd))
		},
		CutChoice::Spend => format!("Cut confirmed as the user's spend. The target stays at {target} and the backing at {backing} sats."),
	}
}

/// Whether a row is listed without "Show": it has a target, or a cut waits for a review.
fn listed_by_default(row: &StableRow) -> bool {
	row.expected_usd > 0.0 || row.open_cuts > 0
}

/// The Books column's badge and its tone; None until the books start.
fn books_badge(state: Option<&str>) -> Option<(&'static str, &'static str)> {
	match state? {
		"ok" => Some(("Books OK", "success")),
		"watching" => Some(("Checking", "warning")),
		"paused" => Some(("Disagrees", "danger")),
		_ => None,
	}
}

/// What the last check found, once it is too old to stand for the books now; None while it is recent or its time is unknown.
fn stale_line(state: Option<&str>, checked_at_ms: Option<i64>, now_ms: i64) -> Option<String> {
	let checked_at_ms = checked_at_ms.filter(|at_ms| now_ms.saturating_sub(*at_ms) >= BOOKS_STALE_AFTER_MS)?;
	let (found, _) = books_badge(state)?;
	Some(format!("Last checked {}: {found}", crate::ledger::relative_timestamp(checked_at_ms)))
}

/// The Books cell's tooltip; the daemon sends books below zero as 0, so 0 reads as 0 or below.
fn books_title(booked_sats: u64) -> String {
	if booked_sats == 0 { "Books: 0 sats or below".to_owned() } else { format!("Books: {} sats", format_sats(booked_sats)) }
}

/// What a lasting gap is, and since when.
fn paused_line(gap_kind: Option<&str>, since_ms: Option<i64>, gap_sats: u64) -> String {
	let since = since_ms.and_then(|ms| u64::try_from(ms / 1000).ok()).map(|secs| format!(" since {}", local_datetime(secs))).unwrap_or_default();
	format!("Disagrees{since}: {}", gap_words(gap_kind, gap_sats))
}

/// Which way the books and the live balance differ.
pub fn gap_words(gap_kind: Option<&str>, gap_sats: u64) -> String {
	let gap = format_sats(gap_sats);
	match gap_kind {
		Some("backing") => format!("the stable part is {gap} sats above the books"),
		Some("surplus") => format!("the user holds {gap} sats more than the books"),
		_ => format!("the user holds {gap} sats less than the books"),
	}
}

/// Rows to list, positions and channels with a cut to review only unless `show_all`, and how many other channels are hidden.
fn visible_rows(rows: Vec<StableRow>, show_all: bool) -> (Vec<StableRow>, usize) {
	if show_all {
		return (rows, 0);
	}
	let total = rows.len();
	let shown: Vec<StableRow> = rows.into_iter().filter(listed_by_default).collect();
	let hidden = total - shown.len();
	(shown, hidden)
}

#[component]
pub fn StableChannels() -> Element {
	let ctx = use_context::<AppCtx>();
	// The Location column needs connection state; load peers on entry, refresh keeps them current.
	use_hook(move || {
		if ctx.is_connected_peek() && ctx.data.peek().peers.is_none() {
			actions::fetch_peers(ctx);
		}
	});
	if !ctx.is_connected() {
		return rsx! { Gate {} };
	}
	if !ctx.can(LIST_STABLE_CHANNELS_PATH) {
		return rsx! { Card { NoAccess { permission: permission_for(LIST_STABLE_CHANNELS_PATH) } } };
	}
	let loading = ctx.busy(Op::ListStableChannels);
	let price = ctx.price.read().as_ref().map(|p| p.price);
	let peers = ctx.data.read().peers.as_ref().map(|r| r.peers.clone());
	// Cuts waiting for a review; none from a daemon that has not listed them.
	let cuts = ctx.data.read().open_stable_cuts.as_ref().map(|list| list.cuts.clone()).unwrap_or_default();
	let rows: Option<Vec<StableRow>> = ctx.data.read().stable_channels.as_ref().map(|resp| {
		resp.channels
			.iter()
			.map(|ch| (ch, open_cut_count(&cuts, &ch.user_channel_id)))
			.map(|(ch, (open_cuts, waiting_cuts))| StableRow {
				channel_id: ch.channel_id.clone(),
				user_channel_id: ch.user_channel_id.clone(),
				counterparty: ch.counterparty.clone(),
				expected_usd: ch.expected_usd,
				backing_sats: ch.expected_msats / 1000,
				is_stable_receiver: ch.is_stable_receiver,
				note: ch.note.clone(),
				drift: stable_drift(ch, price),
				location: ch.recent_locations.first().cloned(),
				connected: peers.as_ref().and_then(|list| list.iter().find(|p| p.node_id == ch.counterparty).map(|p| p.is_connected)),
				books_state: ch.books_state.clone(),
				booked_sats: ch.booked_sats,
				gap_sats: ch.books_gap_sats,
				gap_since_ms: ch.books_gap_since_ms,
				gap_kind: ch.books_gap_kind.clone(),
				checked_at_ms: ch.books_checked_at_ms,
				open_cuts,
				waiting_cuts,
			})
			.collect()
	});
	let total_usd: f64 = rows.as_ref().map(|r| r.iter().map(|r| r.expected_usd).sum()).unwrap_or(0.0);
	let users = rows.as_ref().map(|r| r.iter().filter(|r| r.expected_usd > 0.0).count()).unwrap_or(0);
	let unpositioned = rows.as_ref().map(|r| r.iter().filter(|r| !listed_by_default(r)).count()).unwrap_or(0);
	let show_all = ctx.view.read().stable_show_unpositioned;
	let rows = rows.map(|r| visible_rows(r, show_all).0);
	let toggle_unpositioned = move |_| {
		let mut view = ctx.view;
		let show = !view.peek().stable_show_unpositioned;
		view.write().stable_show_unpositioned = show;
	};
	let refresh = move |_| {
		actions::fetch_price(ctx);
		actions::fetch_stable_channels(ctx);
		actions::fetch_open_stable_cuts(ctx);
		actions::fetch_peers(ctx);
	};
	rsx! {
		div { class: "grid-3",
			div { class: "card stat",
				div { class: "stat-title", span { class: "coin sm", "₿" } "BTC/USD" }
				div { class: "stat-value",
					match price {
						Some(p) if p > 0.0 => rsx! { "{format_usd(p)}" },
						Some(_) => rsx! { span { class: "muted", "fetching…" } },
						None => rsx! { span { class: "muted", "—" } },
					}
				}
				div { class: "stat-sub", "Live LSP price feed" }
			}
			div { class: "card stat",
				div { class: "stat-title", "Stabilized value" }
				div { class: "stat-value", style: "color: var(--green-text);", "{format_usd(total_usd)}" }
				div { class: "stat-sub", "Sum of USD targets" }
			}
			div { class: "card stat",
				div { class: "stat-title", "Stable users" }
				div { class: "stat-value", "{users}" }
				div { class: "stat-sub", "Channels with a USD target" }
			}
		}
		Card { class: "flush",
			div { class: "toolbar",
				span { class: "card-title", "Stable channels" }
				div { class: "row", style: "margin-left: auto;", RefreshBtn { busy: loading, onclick: refresh, op: Op::ListStableChannels } }
			}
			match rows {
				Some(rows) if !rows.is_empty() => rsx! {
					div { class: "table-wrap",
						table { class: "table clickable", style: "min-width: 1120px;",
							thead {
								tr {
									Th { label: "Peer", help: HELP_COUNTERPARTY }
									Th { label: "Location", help: HELP_LOCATION }
									Th { label: "Target", help: HELP_STABLE_USD, class: "right" }
									Th { label: "Backing", help: HELP_BACKING, class: "right" }
									Th { label: "Value now", help: HELP_DRIFT, class: "right" }
									Th { label: "Books", help: HELP_BOOKS }
									Th { label: "Role", help: HELP_ROLE }
									Th { label: "Note", help: HELP_NOTE }
									th { class: "right", "Actions" }
								}
							}
							tbody {
								for row in rows {
									StableRowView { key: "{row.user_channel_id}", row }
								}
							}
						}
					}
				},
				Some(_) => rsx! { Empty { icon: "shield", title: "No stable users yet", hint: "A channel becomes a stable user once it has a USD target." } },
				None => rsx! {
					if loading {
						Empty { icon: "shield", title: "Loading…", Spinner { large: true } }
					} else {
						Empty { icon: "shield", title: "Not loaded yet", hint: "Click Refresh to load" }
					}
				},
			}
			if unpositioned > 0 {
				div { class: "toolbar muted small",
					span {
						if unpositioned == 1 { "1 channel has no stable position" } else { "{unpositioned} channels have no stable position" }
						" (routing peers or bitcoin-only wallets)"
					}
					button { class: "btn sm ghost", onclick: toggle_unpositioned, if show_all { "Hide" } else { "Show" } }
				}
			}
		}
		if ctx.can(EDIT_STABLE_CHANNEL_PATH) {
			EditCard {}
		}
	}
}

#[component]
fn StableRowView(row: StableRow) -> Element {
	let ctx = use_context::<AppCtx>();
	let (role_text, role_tone) = if row.is_stable_receiver { ("Receiver", "orange") } else { ("Provider", "info") };
	let ledger_id = row.user_channel_id.clone();
	let drawer_id = row.user_channel_id.clone();
	let edit_row = row.clone();
	let cuts_row = row.clone();
	let cuts_label = if ctx.can(REVIEW_STABLE_CUT_PATH) { "Review cuts" } else { "See cuts" };
	let paused_text = (row.books_state.as_deref() == Some("paused")).then(|| paused_line(row.gap_kind.as_deref(), row.gap_since_ms, row.gap_sats.unwrap_or(0)));
	// The row reads the app's clock, so it renders again as a check grows old or a peer's last sighting passes.
	let now_secs = *ctx.now.read();
	// Books no check has reached for a while show as such, with what the last check found.
	let stale_text = stale_line(row.books_state.as_deref(), row.checked_at_ms, i64::try_from(now_secs).unwrap_or(i64::MAX).saturating_mul(1000));
	let badge = books_badge(row.books_state.as_deref()).map(|badge| if stale_text.is_some() { ("Not checked", "muted") } else { badge });
	rsx! {
		tr { onclick: move |_| open_drawer(ctx, Drawer::Channel(drawer_id.clone())),
			td { Peer { node_id: row.counterparty.clone() } }
			td {
				match row.location.clone() {
					Some(loc) => rsx! {
						span { class: "amount",
							span { "{crate::format::location_label(&loc)}" }
							span { class: "amount-sub mono", "{loc.ip}" }
							if !crate::format::location_is_live(row.connected, loc.last_seen_at, i64::try_from(now_secs).unwrap_or(i64::MAX)) {
								span { class: "amount-sub", "seen {crate::ledger::relative_timestamp(loc.last_seen_at * 1000)}" }
							}
						}
					},
					None => rsx! { span { class: "faint", "—" } },
				}
			}
			// Expected USD — always dollars (USD target)
			td { class: "right",
				span { class: "amount",
					span { class: "num", style: "color: var(--green-text); font-weight: 700;", "{format_usd(row.expected_usd)}" }
					if let Some((marker, tone, help)) = cuts_marker(row.open_cuts, row.waiting_cuts) {
						span { class: "pill {tone}", style: "height: 18px; padding: 0 6px; margin-top: 2px;", title: help, "{marker}" }
					}
				}
			}
			td { class: "right", Amount { msat: row.backing_sats * 1000 } }
			td { class: "right",
				match row.drift {
					Some(drift) => {
						let (text, tone) = drift_pill(&drift);
						rsx! {
							span { class: "amount",
								span { class: "num", "{format_usd(drift.value_usd)}" }
								span { class: "pill {tone}", style: "height: 18px; padding: 0 6px; margin-top: 2px;", "{text}" }
							}
						}
					},
					None => rsx! { span { class: "faint", "—" } },
				}
			}
			td {
				match badge {
					Some((text, tone)) => rsx! {
						span { class: "amount", style: "align-items: flex-start;", title: row.booked_sats.map(books_title).unwrap_or_default(),
							Pill { tone, "{text}" }
							if let Some(line) = stale_text {
								span { class: "amount-sub", style: "white-space: normal; max-width: 240px;", "{line}" }
							}
							if let Some(line) = paused_text {
								span { class: "amount-sub", style: "white-space: normal; max-width: 240px;", "{line}" }
							}
						}
					},
					None => rsx! { span { class: "faint", "—" } },
				}
			}
			td { Pill { tone: role_tone, "{role_text}" } }
			td { style: "max-width: 160px; overflow: hidden; text-overflow: ellipsis;", title: "{row.note}",
				if row.note.is_empty() { span { class: "faint", "—" } } else { "{row.note}" }
			}
			// Open the exact stable identity or prefill the edit form.
			td { class: "right",
				// Buttons act on their own; they must not also open the row's side panel.
				div { class: "row nowrap end", style: "gap: 6px;", onclick: move |e| e.stop_propagation(),
					if row.open_cuts > 0 {
						button { class: "btn sm", title: "Cuts to this channel's stable target that wait for a review", onclick: move |_| {
							let mut forms = ctx.forms;
							forms.write().review_stable_cut = ReviewStableCutForm { user_channel_id: cuts_row.user_channel_id.clone(), user: cuts_row.counterparty.clone(), ..Default::default() };
							// The dialog works from the daemon's list as it is now.
							actions::fetch_open_stable_cuts(ctx);
							open_dialog(ctx, Dialog::ReviewStableCuts);
						}, Icon { name: "alert", size: 14 } "{cuts_label}" }
					}
					button { class: "btn sm", title: "Open this channel's history", onclick: move |_| actions::open_channel_ledger(ctx, ledger_id.clone()),
						Icon { name: "list", size: 14 } "History"
					}
					if ctx.can(EDIT_STABLE_CHANNEL_PATH) {
						button { class: "btn sm", title: "Edit this channel's stable target", onclick: move |_| {
							let mut forms = ctx.forms;
							let mut f = forms.write();
							f.edit_stable_channel.channel_id = edit_row.channel_id.clone();
							f.edit_stable_channel.expected_usd = format!("{:.2}", edit_row.expected_usd);
							f.edit_stable_channel.note = edit_row.note.clone();
						}, Icon { name: "edit", size: 14 } "Edit" }
					}
				}
			}
		}
	}
}

/// Edit a channel's stable target. "Edit" on a row prefills; submitting sets
/// expected_usd (and note) via EditStableChannel on the daemon.
#[component]
fn EditCard() -> Element {
	let ctx = use_context::<AppCtx>();
	let mut forms = ctx.forms;
	let form = forms.read().edit_stable_channel.clone();
	let loading = ctx.busy(Op::EditStableChannel);
	rsx! {
		div { class: "narrow",
			Card { title: "Edit stable channel", sub: "Use Edit on a row to prefill",
				div { class: "stack", style: "gap: 14px;",
					Field { label: "Channel ID", help: HELP_CHANNEL_ID,
						TextInput { value: form.channel_id.clone(), mono: true, oninput: move |v| forms.write().edit_stable_channel.channel_id = v }
					}
					div { class: "form-grid",
						Field { label: "Target USD", help: HELP_STABLE_USD, hint: "0 stops stabilizing",
							TextInput { value: form.expected_usd.clone(), placeholder: "0.00", oninput: move |v| forms.write().edit_stable_channel.expected_usd = v }
						}
						Field { label: "Note", help: HELP_NOTE,
							TextInput { value: form.note.clone(), oninput: move |v| forms.write().edit_stable_channel.note = v }
						}
					}
					button { class: "btn primary", style: "align-self: flex-start;", disabled: loading, onclick: move |_| actions::edit_stable_channel(ctx),
						if loading { Spinner {} "Submitting…" } else { "Submit" }
					}
				}
			}
		}
	}
}

/// A channel's cuts that wait for a review, and the review of one: confirm it as the user's spend, or give it back.
#[component]
pub fn ReviewStableCutsDialog() -> Element {
	let ctx = use_context::<AppCtx>();
	let mut forms = ctx.forms;
	let form = forms.read().review_stable_cut.clone();
	let can_review = ctx.can(REVIEW_STABLE_CUT_PATH);
	let pending = ctx.busy(Op::ReviewStableCut);
	let loading = ctx.busy(Op::ListOpenStableCuts);
	// This channel's cuts, oldest first; None until the daemon has listed them.
	let cuts: Option<Vec<OpenStableCut>> = ctx.data.read().open_stable_cuts.as_ref().map(|list| {
		let mut cuts: Vec<OpenStableCut> = list.cuts.iter().filter(|cut| cut.user_channel_id == form.user_channel_id).cloned().collect();
		cuts.sort_by_key(|cut| (cut.cut_at_ms, cut.cut_id));
		cuts
	});
	// The channel's target and backing as the table has them.
	let channel_now = ctx.data.read().stable_channels.as_ref().and_then(|list| {
		list.channels.iter().find(|ch| ch.user_channel_id == form.user_channel_id).map(|ch| target_and_backing(ch.expected_usd, ch.expected_msats / 1000))
	});
	let cut = form.cut_id.and_then(|id| cuts.as_ref()?.iter().find(|cut| cut.cut_id == id).cloned());
	let mut cancel = move || {
		forms.write().review_stable_cut = Default::default();
		close_dialog(ctx);
	};
	let back = move |_| forms.write().review_stable_cut.back_to_list();
	let icon = rsx! { Bubble { icon: "alert", tone: "orange" } };

	// A review the daemon stored: its own figures, whatever the list says by now.
	if let Some(result) = form.result.clone() {
		let (choice, given_back) = match result.choice {
			CutChoice::NotASpend => ("Given back: not a spend", sats_and_usd(result.given_back_sats, result.given_back_usd)),
			CutChoice::Spend => ("Confirmed as the user's spend", "Nothing".to_owned()),
		};
		return rsx! {
			Modal {
				title: "Cut reviewed",
				sub: "The review is kept in the channel's history",
				icon: rsx! { Bubble { icon: "check", tone: "green" } },
				wide: true,
				onclose: move |_| cancel(),
				footer: rsx! {
					button { class: "btn ghost", onclick: move |_| cancel(), "Close" }
					button { class: "btn", onclick: back, "Back to the list" }
				},
				p { strong { "{cut_result_text(&result)}" } }
				if result.choice == CutChoice::NotASpend {
					span { class: "small muted", "{GIVEN_BACK_NEXT}" }
				}
				div { class: "kv",
					Kv { label: "User", Peer { node_id: form.user.clone() } }
					Kv { label: "Review", "{choice}" }
					Kv { label: "Given back", "{given_back}" }
					Kv { label: "Target after the review", "{format_usd(result.new_expected_usd)}" }
					Kv { label: "Backing after the review", "{format_sats(result.new_backing_sats)} sats" }
				}
			}
		};
	}

	// The channel's list of cuts.
	if form.cut_id.is_none() {
		return rsx! {
			Modal {
				title: "Cuts to review",
				sub: "Cuts to this channel's stable target that no one has reviewed",
				icon,
				wide: true,
				onclose: move |_| cancel(),
				footer: rsx! {
					button { class: "btn ghost", onclick: move |_| cancel(), "Close" }
					button { class: "btn", disabled: loading, onclick: move |_| actions::fetch_open_stable_cuts(ctx),
						if loading { Spinner {} }
						"Refresh"
					}
				},
				div { class: "kv",
					Kv { label: "User", Peer { node_id: form.user.clone() } }
					if let Some(now) = channel_now {
						Kv { label: "Channel now", "{now}" }
					}
				}
				span { class: "small muted", "{CUTS_INTRO}" }
				match cuts {
					Some(cuts) if !cuts.is_empty() => rsx! {
						div { class: "stack tight",
							for cut in cuts {
								CutListRow { key: "{cut.cut_id}", cut, can_review }
							}
						}
					},
					Some(_) => rsx! { p { class: "muted", "No cuts wait for a review on this channel." } },
					None => rsx! { p { class: "muted", "{CUTS_NOT_LOADED}" } },
				}
			}
		};
	}

	// A cut the list does not hold: reviewed meanwhile, its channel closed, or no list to read it from.
	let Some(cut) = cut else {
		// Only a refusal that says the cut is gone still holds once it is; any other is about a cut the list no longer has.
		let says_gone = |notice: &String| [CutRefusal::NotOpen, CutRefusal::ChannelClosed].iter().any(|kind| kind.sentence() == notice);
		let gone = form.notice.clone().filter(says_gone).unwrap_or_else(|| if cuts.is_some() { CUT_GONE } else { CUTS_NOT_LOADED }.to_owned());
		return rsx! {
			Modal {
				title: "Review a cut",
				icon,
				wide: true,
				onclose: move |_| cancel(),
				footer: rsx! {
					button { class: "btn ghost", onclick: move |_| cancel(), "Close" }
					button { class: "btn", onclick: back, "Back to the list" }
				},
				p { "{gone}" }
			}
		};
	};

	// One cut: what it took, what each choice does, and only the choices the list allows.
	let confirm_ok = confirm_allowed(&cut);
	let give_ok = give_back_allowed(&cut);
	let blocked = blocked_text(&cut);
	let refusal = give_back_refusal(&cut);
	let preview = give_back_preview(&cut);
	// The last refusal, read as past since the list may allow the choice again; left out when the list now gives the same reason, which already reads below.
	let notice = form.notice.clone().filter(|notice| Some(notice) != blocked.as_ref() && Some(notice) != refusal.as_ref());
	let price = cut_price_shown(&cut);
	let reason_chars = form.reason.trim().chars().count();
	let reason_hint = if reason_chars > actions::MAX_CUT_REVIEW_REASON_CHARS {
		format!("Too long: {reason_chars} characters, and the LSP takes {} at most", actions::MAX_CUT_REVIEW_REASON_CHARS)
	} else {
		format!("Optional, up to {} characters", actions::MAX_CUT_REVIEW_REASON_CHARS)
	};
	// A choice can be picked only by a token that may review, and only where the list allows it.
	let confirm_off = !can_review || pending || !confirm_ok;
	let give_off = !can_review || pending || !give_ok;
	let cursor = |off: bool| if off { "default" } else { "pointer" };
	// Sent only when the list allows the picked choice for this cut.
	let sendable = actions::cut_review_request(&form, std::slice::from_ref(&cut)).is_some();
	// The button names a choice only while the list still allows it.
	let send_label = match form.choice {
		Some(CutChoice::Spend) if confirm_ok => CONFIRM_TITLE,
		Some(CutChoice::NotASpend) if give_ok => GIVE_BACK_TITLE,
		_ => "Choose one above",
	};
	rsx! {
		Modal {
			title: "Review a cut",
			sub: "A cut is reviewed once, and the review is kept in the channel's history",
			icon,
			wide: true,
			onclose: move |_| cancel(),
			footer: rsx! {
				button { class: "btn ghost", onclick: move |_| cancel(), "Close" }
				button { class: "btn", disabled: pending, onclick: back, "Back to the list" }
				if can_review {
					button { class: "btn primary", disabled: pending || !sendable, onclick: move |_| actions::review_stable_cut(ctx),
						if pending { Spinner {} }
						"{send_label}"
					}
				}
			},
			div { class: "kv",
				Kv { label: "User", Peer { node_id: form.user.clone() } }
				Kv { label: "Cut made", "{cut_when(&cut)}" }
				Kv { label: "Taken by the cut", "{sats_and_usd(cut.sats_deducted, cut.usd_deducted)}" }
				Kv { label: "BTC price at the cut", "{price}" }
				Kv { label: "Left by the cut", "{target_and_backing(cut.expected_usd_after, cut.backing_sats_after)}" }
				if let Some(now) = channel_now {
					Kv { label: "Channel now", "{now}" }
				}
			}
			if let Some(cause) = cut_cause(&cut) {
				p { "{cause}" }
			}
			if cut.splice_waits {
				div { class: "notice", Icon { name: "info", size: 16 } span { "{SPLICE_WAITS}" } }
			}
			if !can_review {
				div { class: "notice", Icon { name: "info", size: 16 } span { "This token can read cuts but cannot review them (needs {permission_for(REVIEW_STABLE_CUT_PATH)})." } }
			}
			if let Some(blocked) = blocked {
				div { class: "notice warning", Icon { name: "alert", size: 16 } span { "{blocked}" } }
			}
			if let Some(notice) = notice {
				div { class: "notice warning", Icon { name: "alert", size: 16 } span { "{LAST_REVIEW_REFUSED} {notice}" } }
			}
			div { class: "stack tight",
				label { class: "toggle-row", style: "justify-content: flex-start; align-items: flex-start; cursor: {cursor(confirm_off)};",
					input {
						r#type: "radio",
						name: "cut-review",
						value: "spend",
						checked: confirm_ok && form.choice == Some(CutChoice::Spend),
						disabled: confirm_off,
						onchange: move |_| forms.write().review_stable_cut.choose(CutChoice::Spend),
					}
					span { class: "stack tight",
						strong { "{CONFIRM_TITLE}" }
						span { class: "small muted", "{CONFIRM_EFFECT}" }
					}
				}
				label { class: "toggle-row", style: "justify-content: flex-start; align-items: flex-start; cursor: {cursor(give_off)};",
					input {
						r#type: "radio",
						name: "cut-review",
						value: "not_a_spend",
						checked: give_ok && form.choice == Some(CutChoice::NotASpend),
						disabled: give_off,
						onchange: move |_| forms.write().review_stable_cut.choose(CutChoice::NotASpend),
					}
					span { class: "stack tight",
						strong { "{GIVE_BACK_TITLE}" }
						span { class: "small muted", "{GIVE_BACK_EFFECT}" }
						if let Some(preview) = preview {
							span { class: "small", strong { "{preview}" } }
							span { class: "small muted", "{GIVE_BACK_AGAIN}" }
						}
						if let Some(refusal) = refusal {
							span { class: "small", strong { "Not available: " } "{refusal}" }
						}
					}
				}
			}
			if can_review {
				Field { label: "Reason", help: HELP_CUT_REASON, hint: reason_hint,
					TextInput { value: form.reason.clone(), placeholder: "Optional", disabled: pending, oninput: move |v| forms.write().review_stable_cut.reason = v }
				}
			}
		}
	}
}

/// One open cut in the dialog's list: when, what it took and left, and what the list allows for it.
#[component]
fn CutListRow(cut: OpenStableCut, can_review: bool) -> Element {
	let ctx = use_context::<AppCtx>();
	let mut forms = ctx.forms;
	let (state, tone) = cut_state(&cut);
	let cut_id = cut.cut_id;
	rsx! {
		div { class: "toggle-row", style: "align-items: flex-start;",
			span { class: "stack tight",
				strong { "{cut_when(&cut)}" }
				span { class: "small", "{cut_taken_line(&cut)}" }
				span { class: "small muted", "{cut_left_line(&cut)}" }
				if let Some(cause) = cut_cause(&cut) {
					span { class: "small muted", "{cause}" }
				}
				if cut.splice_waits {
					span { class: "small", "{SPLICE_WAITS}" }
				}
			}
			div { class: "row nowrap end", style: "gap: 8px;",
				Pill { tone, "{state}" }
				button { class: "btn sm", onclick: move |_| forms.write().review_stable_cut.open_cut(cut_id), if can_review { "Review" } else { "View" } }
			}
		}
	}
}

/// Open cuts as the daemon lists them, for this crate's tests.
#[cfg(test)]
pub(crate) mod cut_fixtures {
	use super::CutRefusal;
	use sc_rest_client::sc_protos::stable::OpenStableCut;

	pub(crate) const CUT_CHANNEL: &str = "5d0c3e7a91b2f46c8e1a37d905bf62c4a8e3d17f6b09c25e4f8a1d3c7b6e9052";
	pub(crate) const CUT_UID: &str = "201866329415087326954011873260549137612";
	pub(crate) const OTHER_CUT_UID: &str = "274877906944000000000000000000000000017";
	pub(crate) const CUT_AT_MS: i64 = 1_797_948_127_000;

	/// A cut of 100,000 sats and $100 at $100,000 that left $900 on 900,000 sats, which the list lets be given back whole.
	pub(crate) fn open_cut(cut_id: u64) -> OpenStableCut {
		OpenStableCut {
			cut_id,
			channel_id: CUT_CHANNEL.into(),
			user_channel_id: CUT_UID.into(),
			cut_at_ms: CUT_AT_MS,
			sats_deducted: 100_000,
			usd_deducted: 100.0,
			price_at_cut: 100_000.0,
			expected_usd_after: 900.0,
			backing_sats_after: 900_000,
			give_back_sats: 100_000,
			give_back_usd: 100.0,
			confirm_only: false,
			confirm_only_reason: String::new(),
			blocked_reason: String::new(),
			source: "balance_check".into(),
			doubt: String::new(),
			splice_waits: false,
		}
	}

	/// A cut made beside a splice-out that has not locked yet.
	pub(crate) fn waiting_cut(cut_id: u64) -> OpenStableCut {
		OpenStableCut { doubt: "splice_not_locked".into(), splice_waits: true, ..confirm_only_cut(cut_id, CutRefusal::NotCovered) }
	}

	/// The same cut as the list reports it when only confirming is taken, in the daemon's words for `reason`.
	pub(crate) fn confirm_only_cut(cut_id: u64, reason: CutRefusal) -> OpenStableCut {
		OpenStableCut { give_back_sats: 0, give_back_usd: 0.0, confirm_only: true, confirm_only_reason: reason.daemon_words().into(), ..open_cut(cut_id) }
	}

	/// The same cut when no review of it is taken, in the daemon's words for `reason`.
	pub(crate) fn blocked_cut(cut_id: u64, reason: CutRefusal) -> OpenStableCut {
		OpenStableCut { give_back_sats: 0, give_back_usd: 0.0, blocked_reason: reason.daemon_words().into(), ..open_cut(cut_id) }
	}
}

#[cfg(test)]
mod tests {
	use super::cut_fixtures::{blocked_cut, confirm_only_cut, open_cut, waiting_cut, CUT_AT_MS, CUT_UID, OTHER_CUT_UID};
	use super::*;
	use crate::state::{Connection, CutChoice, CutReviewResult, Forms, Nav, Prefs};

	fn row(uid: &str, expected_usd: f64) -> StableRow {
		StableRow {
			channel_id: format!("c{uid}"),
			user_channel_id: uid.into(),
			counterparty: "02aa".into(),
			expected_usd,
			backing_sats: 0,
			is_stable_receiver: true,
			note: String::new(),
			drift: None,
			location: None,
			connected: None,
			books_state: None,
			booked_sats: None,
			gap_sats: None,
			gap_since_ms: None,
			gap_kind: None,
			checked_at_ms: None,
			open_cuts: 0,
			waiting_cuts: 0,
		}
	}

	#[test]
	fn books_read_as_not_checked_once_their_last_check_is_half_an_hour_old() {
		let now_ms = 1_764_200_000_000;
		assert_eq!(stale_line(Some("ok"), Some(now_ms - BOOKS_STALE_AFTER_MS + 1), now_ms), None, "a recent check stands");
		assert_eq!(stale_line(Some("ok"), None, now_ms), None, "a time that is unknown is not taken as old");
		let line = stale_line(Some("ok"), Some(now_ms - BOOKS_STALE_AFTER_MS), now_ms).unwrap();
		assert!(line.starts_with("Last checked ") && line.ends_with(": Books OK"), "{line}");
		assert_eq!(stale_line(None, Some(0), now_ms), None, "no books, nothing to show");
	}

	thread_local! {
		static CTX: std::cell::Cell<Option<AppCtx>> = const { std::cell::Cell::new(None) };
	}

	#[component]
	fn RowHarness(row: StableRow) -> Element {
		let ctx = use_context_provider(|| AppCtx::new(Connection::signed_in("ops", &["admin"]), Forms::default(), Nav::default(), Prefs::default(), false));
		CTX.with(|c| c.set(Some(ctx)));
		rsx! { table { tbody { StableRowView { row } } } }
	}

	#[test]
	fn the_books_badge_and_the_peers_sighting_age_as_the_app_clock_runs() {
		let now_secs = crate::format::now_secs();
		let now = i64::try_from(now_secs).unwrap();
		let location = sc_rest_client::sc_protos::stable::PeerLocation { ip: "203.0.113.7".into(), country_code: "DE".into(), last_seen_at: now, ..Default::default() };
		let checked = StableRow { books_state: Some("ok".into()), booked_sats: Some(50_000), checked_at_ms: Some(now * 1000), location: Some(location), connected: Some(true), ..row("9", 43.63) };
		let mut dom = VirtualDom::new_with_props(RowHarness, RowHarnessProps { row: checked });
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("Books OK") && !html.contains("Not checked") && !html.contains(">seen "), "{html}");
		let ctx = CTX.with(|c| c.get()).unwrap();
		dom.in_scope(ScopeId::ROOT, || {
			let mut now = ctx.now;
			now.set(now_secs + u64::try_from(BOOKS_STALE_AFTER_MS / 1000).unwrap());
		});
		dom.render_immediate(&mut dioxus::dioxus_core::NoOpMutations);
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("Not checked") && html.contains(">seen "), "the row renders again as the clock passes the check and the sighting: {html}");
	}

	#[test]
	fn channels_without_a_target_are_hidden_until_asked_for() {
		let rows = vec![row("8", 0.0), row("9", 43.63)];
		let (shown, hidden) = visible_rows(rows.clone(), false);
		assert_eq!((shown.len(), hidden), (1, 1));
		assert_eq!(shown[0].user_channel_id, "9");
		let (shown, hidden) = visible_rows(rows, true);
		assert_eq!((shown.len(), hidden), (2, 0));
	}

	#[test]
	fn books_at_zero_read_as_zero_or_below_since_books_below_zero_come_as_zero() {
		assert_eq!(books_title(0), "Books: 0 sats or below");
		assert_eq!(books_title(50_000), format!("Books: {} sats", format_sats(50_000)));
	}

	#[test]
	fn the_marker_counts_only_the_channels_own_open_cuts() {
		let other = OpenStableCut { user_channel_id: OTHER_CUT_UID.into(), ..open_cut(4_121) };
		let cuts = vec![open_cut(4_117), other, open_cut(4_130)];
		assert_eq!(open_cut_count(&cuts, CUT_UID), (2, 0));
		assert_eq!(open_cut_count(&cuts, OTHER_CUT_UID), (1, 0));
		assert_eq!(open_cut_count(&cuts, "189476124653200987495269098788434301048"), (0, 0));
		let marker = |open, waiting| cuts_marker(open, waiting).map(|(text, tone, _)| (text, tone));
		assert_eq!(marker(0, 0), None, "no open cut, no marker");
		assert_eq!(marker(1, 0), Some(("1 cut to review".to_owned(), "warning")));
		assert_eq!(marker(2, 0), Some(("2 cuts to review".to_owned(), "warning")));
		// One whose splice-out has not locked is nothing to review yet.
		assert_eq!(open_cut_count(&[open_cut(1), waiting_cut(2)], CUT_UID), (2, 1));
		assert_eq!(marker(2, 1), Some(("1 cut to review".to_owned(), "warning")));
		assert_eq!(marker(1, 1), Some(("Splice-out not locked".to_owned(), "muted")));
	}

	#[test]
	fn a_channel_whose_cut_took_its_whole_target_stays_listed_while_the_cut_is_open() {
		let cut_to_nothing = StableRow { open_cuts: 1, ..row("8", 0.0) };
		let (shown, hidden) = visible_rows(vec![cut_to_nothing, row("9", 43.63), row("10", 0.0)], false);
		let shown: Vec<&str> = shown.iter().map(|r| r.user_channel_id.as_str()).collect();
		assert_eq!((shown, hidden), (vec!["8", "9"], 1), "only the channel with neither a target nor a cut is hidden");
	}

	/// Every refusal the daemon returns, in its own words, with the one sentence the operator reads for it.
	const REFUSALS: [(CutRefusal, &str, &str); 15] = [
		(CutRefusal::Loading, "Channels are still loading; retry the review shortly", "The LSP is still loading its channels, so no cut can be reviewed until it has finished."),
		(CutRefusal::NotOpen, "No open cut has this id: it is unknown or was reviewed already", "This cut is no longer open: it was already reviewed, or the LSP does not know it."),
		(CutRefusal::ChannelClosed, "The cut's channel is closed, so the cut cannot be reviewed", "The LSP finds no open channel for this cut, so the cut cannot be reviewed."),
		(
			CutRefusal::UpdatePending,
			"A balance correction on this channel is still being saved; retry the review after it",
			"The LSP is still saving a change to this channel's balances, so the cut cannot be reviewed until that is saved.",
		),
		(
			CutRefusal::CheckOpen,
			"A balance check is open on this channel; retry the review once it has ended",
			"A balance check is open on this channel, so the cut cannot be reviewed until that check has ended.",
		),
		(CutRefusal::NoPrice, "BTC price is unavailable; retry the review shortly", "The LSP has no current BTC price, so the cut cannot be reviewed until it has one."),
		(
			CutRefusal::NodeUnavailable,
			"The node did not list its channels; retry the review shortly",
			"The LSP could not read this channel's balance from its node, so nothing can be given back until it can.",
		),
		(
			CutRefusal::TradeAfterCut,
			"A trade was accepted on this channel after the cut, so the cut can only be confirmed",
			"A trade was accepted on this channel after the cut, so the cut can no longer be given back and can only be confirmed.",
		),
		(
			CutRefusal::EditAfterCut,
			"The channel was edited after the cut, so the cut can only be confirmed",
			"This stable channel was edited after the cut, so the cut can no longer be given back and can only be confirmed.",
		),
		(
			CutRefusal::TopUpPending,
			"A stability payment to this channel is not settled yet, so nothing is given back until it is; the cut can still be confirmed",
			"A stability payment to this channel has no outcome yet, so nothing can be given back until it has one.",
		),
		(
			CutRefusal::ReserveHidden,
			"The node does not show the user's balance while it is at or under the channel reserve, so nothing is given back until it is above the reserve; the cut can still be confirmed",
			"The node does not show the user's balance while it is at or under the channel reserve, so nothing can be given back until the balance is above the reserve.",
		),
		(
			CutRefusal::SpliceSuspected,
			"The node's balances for this channel do not add up to its value, as happens while a splice is not locked yet or a payment is still settling, so nothing is given back until they do; the cut can still be confirmed",
			"This channel's balances do not add up to its value, as happens while a splice is not locked yet or a payment is still settling, so nothing can be given back until they do.",
		),
		(
			CutRefusal::NotCovered,
			"Less than one cent of this cut can be given back out of the user's balance outside the stable part right now, so nothing is given back",
			"The LSP can give back less than one cent of this cut out of the user's balance outside the stable part right now, so it gives nothing back.",
		),
		(
			CutRefusal::BooksChanged,
			"The channel's saved books are not the ones this review read; retry the review",
			"The channel's saved target and backing do not match what the LSP is working with, so the cut cannot be reviewed right now.",
		),
		(CutRefusal::Failed, "The review could not be read or saved; nothing was changed", "The LSP could not read or save what this review needs, so nothing was changed."),
	];

	#[test]
	fn each_refusal_the_daemon_returns_reads_as_one_plain_sentence() {
		assert_eq!(REFUSALS.map(|(kind, _, _)| kind), CutRefusal::ALL, "every kind has its row here");
		for (kind, daemon_words, sentence) in REFUSALS {
			assert_eq!(kind.daemon_words(), daemon_words, "{kind:?}");
			assert_eq!(kind.sentence(), sentence, "{kind:?}");
			assert_eq!(cut_refusal_text(daemon_words), sentence, "{kind:?}: the daemon's words are read as their kind");
			assert_eq!(cut_refusal_text(&format!("  {daemon_words} ")), sentence, "{kind:?}");
			assert!(sentence.ends_with('.') && !sentence.contains(". "), "{kind:?} is one sentence: {sentence}");
			assert!(!sentence.contains('_') && !sentence.contains(&format!("{kind:?}")), "{kind:?} shows no code name: {sentence}");
			assert_eq!(REFUSALS.iter().filter(|(_, _, other)| *other == sentence).count(), 1, "{kind:?} has a sentence of its own");
		}
	}

	#[test]
	fn a_reason_this_app_does_not_know_is_shown_in_the_daemons_sentence_and_never_as_a_code() {
		let newer = "The channel is being spliced, so the cut cannot be reviewed until the splice locks";
		assert_eq!(cut_refusal_text(newer), newer, "a newer daemon's sentence is shown as it is");
		for code in ["trade_after_cut", "check_open", "TopUpPending", "", "   "] {
			assert_eq!(cut_refusal_text(code), UNKNOWN_REFUSAL, "{code:?}");
		}
		assert!(!UNKNOWN_REFUSAL.contains('_'));
	}

	#[test]
	fn the_refusal_table_names_every_refusal_in_the_daemons_source() {
		let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../stable-channels-lsp/src/stable_manager.rs");
		let source = std::fs::read_to_string(path).expect("the daemon's source sits beside this crate");
		let texts = source.split("impl CutRefusal {").nth(1).and_then(|rest| rest.split("\n}\n").next()).expect("the daemon's CutRefusal texts");
		let texts: Vec<&str> = texts.lines().filter_map(|line| line.trim().strip_prefix("Self::")?.split_once(" => \"")?.1.strip_suffix("\",")).collect();
		assert_eq!(texts.len(), CutRefusal::ALL.len(), "the daemon's refusals and this app's are not the same set: {texts:?}");
		for text in texts {
			assert!(CutRefusal::ALL.iter().any(|kind| kind.daemon_words() == text), "the daemon's refusal {text:?} has no sentence in this app");
		}
	}

	#[test]
	fn a_hidden_balance_and_a_listing_short_of_the_channels_value_each_read_as_their_own_reason() {
		for (kind, names) in [(CutRefusal::ReserveHidden, "at or under the channel reserve"), (CutRefusal::SpliceSuspected, "a splice is not locked yet or a payment is still settling")] {
			let sentence = cut_refusal_text(kind.daemon_words());
			assert_eq!(sentence, kind.sentence(), "{kind:?}");
			// Each names its own cause and what ends it, and neither says that under one cent is left to give back.
			assert!(sentence.contains(names) && sentence.contains("nothing can be given back until") && !sentence.contains("one cent"), "{kind:?}: {sentence}");
			assert!(kind.daemon_words().contains(names) && kind.daemon_words().ends_with("the cut can still be confirmed"), "{kind:?}");
			// The list shows such a cut as one that can only be confirmed, with that sentence.
			let cut = confirm_only_cut(4_117, kind);
			assert!(confirm_allowed(&cut) && !give_back_allowed(&cut), "{kind:?}");
			assert_eq!((give_back_refusal(&cut).as_deref(), blocked_text(&cut)), (Some(kind.sentence()), None), "{kind:?}");
		}
	}

	#[test]
	fn only_the_list_decides_which_choices_a_cut_takes() {
		let free = open_cut(4_117);
		assert!(confirm_allowed(&free) && give_back_allowed(&free));
		assert_eq!((blocked_text(&free), give_back_refusal(&free)), (None, None));
		assert_eq!(cut_state(&free), ("Can be given back", "success"));
		// What the daemon lists as confirm-only: for good after a trade or an edit, for now while nothing can be given back.
		for reason in [CutRefusal::TradeAfterCut, CutRefusal::EditAfterCut, CutRefusal::TopUpPending, CutRefusal::NodeUnavailable, CutRefusal::ReserveHidden, CutRefusal::SpliceSuspected, CutRefusal::NotCovered, CutRefusal::Failed] {
			let cut = confirm_only_cut(4_117, reason);
			assert!(confirm_allowed(&cut) && !give_back_allowed(&cut), "{reason:?}");
			// A read that failed behind the list attempted nothing, so it does not say that nothing was changed.
			let words = if reason == CutRefusal::Failed { LIST_FAILED_GIVE_BACK } else { reason.sentence() };
			assert_eq!(give_back_refusal(&cut).as_deref(), Some(words), "{reason:?}");
			assert_eq!(blocked_text(&cut), None, "{reason:?}");
			assert_eq!(cut_state(&cut), ("Can only be confirmed", "warning"), "{reason:?}");
		}
		// What it lists as taking no review at all.
		for reason in [CutRefusal::Loading, CutRefusal::UpdatePending, CutRefusal::CheckOpen, CutRefusal::NoPrice, CutRefusal::BooksChanged, CutRefusal::Failed] {
			let cut = blocked_cut(4_117, reason);
			assert!(!confirm_allowed(&cut) && !give_back_allowed(&cut), "{reason:?}");
			let words = if reason == CutRefusal::Failed { LIST_FAILED_REVIEW } else { reason.sentence() };
			assert_eq!(blocked_text(&cut).as_deref(), Some(words), "{reason:?}");
			assert_eq!(cut_state(&cut), ("Cannot be reviewed now", "muted"), "{reason:?}");
		}
		// Figures never open a give-back the list refused, and a give-back of nothing is none.
		let refused_with_figures = OpenStableCut { give_back_sats: 100_000, give_back_usd: 100.0, ..confirm_only_cut(4_117, CutRefusal::TradeAfterCut) };
		assert!(!give_back_allowed(&refused_with_figures));
		let blocked_with_figures = OpenStableCut { give_back_sats: 100_000, give_back_usd: 100.0, ..blocked_cut(4_117, CutRefusal::CheckOpen) };
		assert!(!give_back_allowed(&blocked_with_figures));
		let nothing = OpenStableCut { give_back_sats: 0, give_back_usd: 0.0, ..open_cut(4_117) };
		assert!(confirm_allowed(&nothing) && !give_back_allowed(&nothing));
		assert_eq!(give_back_refusal(&nothing).as_deref(), Some(NOTHING_TO_GIVE_BACK));
		assert_eq!(cut_state(&nothing), ("Can only be confirmed", "warning"));
		// The list's two sentences for a failed read are one sentence each, and neither claims a review was tried.
		assert_eq!(LIST_FAILED_REVIEW, "The LSP could not read what a review of this cut needs, so the cut cannot be reviewed right now.");
		assert_eq!(LIST_FAILED_GIVE_BACK, "The LSP could not read what a give-back of this cut needs, so nothing can be given back right now.");
		assert_eq!(cut_refusal_text(CutRefusal::Failed.daemon_words()), CutRefusal::Failed.sentence(), "a refused review still says nothing was changed");
	}

	#[test]
	fn a_cut_says_what_made_it_and_why_it_may_have_taken_too_much() {
		let cause = |source: &str, doubt: &str| cut_cause(&OpenStableCut { source: source.into(), doubt: doubt.into(), ..open_cut(4_117) });
		assert!(cause("balance_check", "").unwrap().contains("on two checks in a row"));
		assert_eq!(cause("balance_check", "splice_not_locked").unwrap(), "The balance check made this cut while a splice-out on the channel waited to lock.");
		assert_eq!(cause("forward", "payment_pending").unwrap(), "A payment out of the channel made this cut while another payment of the user's was pending. If that payment failed, its sats came back and the cut took too much.");
		for (doubt, says) in [("balances_unread", "could not read"), ("channel_not_in_report", "could not read"), ("balances_do_not_add_up", "did not add up")] {
			let text = cause("splice", doubt).unwrap();
			assert!(text.starts_with("A splice made this cut while") && text.contains(says), "{text}");
		}
		assert_eq!(cause("forward", "something_new").unwrap(), "A payment out of the channel made this cut.", "a doubt this version does not know is left out");
		assert_eq!((cause("", ""), cause("something_new", "")), (None, None), "nothing is claimed for a daemon that does not say");
	}

	#[test]
	fn a_give_back_preview_says_whether_it_is_the_whole_cut_or_part_of_it() {
		assert_eq!(give_back_preview(&open_cut(4_117)).as_deref(), Some("Giving it back now returns the whole cut: 100,000 sats ($100.00)."));
		// The user's own balance covers only part of it.
		let part = OpenStableCut { give_back_sats: 40_000, give_back_usd: 40.0, ..open_cut(4_117) };
		assert_eq!(
			give_back_preview(&part).as_deref(),
			Some("Giving it back now returns 40,000 sats ($40.00). That is part of the cut, which took 100,000 sats ($100.00). What is left out is not given back later: a cut is reviewed only once.")
		);
		// At a higher price every dollar the cut took comes back on fewer sats: that is the whole amount, not a part.
		let dearer = OpenStableCut { give_back_sats: 80_000, give_back_usd: 100.0, ..open_cut(4_117) };
		assert_eq!(give_back_preview(&dearer).as_deref(), Some("Giving it back now returns the whole $100.00 the cut took, on 80,000 sats at today's BTC price."));
		// So it is for a cut that emptied the target: its dollars stopped at the target while its sats ran past it.
		let emptied = OpenStableCut { usd_deducted: 50.0, expected_usd_after: 0.0, backing_sats_after: 0, give_back_sats: 50_000, give_back_usd: 50.0, ..open_cut(4_118) };
		assert_eq!(give_back_preview(&emptied).as_deref(), Some("Giving it back now returns the whole $50.00 the cut took, on 50,000 sats at today's BTC price."));
		// At a lower price every sat comes back for fewer dollars: that is a part.
		let cheaper = OpenStableCut { give_back_sats: 100_000, give_back_usd: 80.0, ..open_cut(4_117) };
		assert!(give_back_preview(&cheaper).unwrap().starts_with("Giving it back now returns 100,000 sats ($80.00). That is part of the cut, which took 100,000 sats ($100.00)."));
		// A cent short in dollars is a part, whatever the sats; less than a cent short is the whole, as dollars are shown to the cent.
		let a_cent_short = OpenStableCut { give_back_sats: 80_000, give_back_usd: 99.99, ..open_cut(4_117) };
		assert!(give_back_preview(&a_cent_short).unwrap().starts_with("Giving it back now returns 80,000 sats ($99.99). That is part of the cut, which took 100,000 sats ($100.00)."));
		let rounded = OpenStableCut { give_back_usd: 99.999_78, ..open_cut(4_117) };
		assert_eq!(give_back_preview(&rounded).as_deref(), Some("Giving it back now returns the whole cut: 100,000 sats ($100.00)."));
		let rounded_on_fewer = OpenStableCut { give_back_sats: 80_000, give_back_usd: 99.999_78, ..open_cut(4_117) };
		assert_eq!(give_back_preview(&rounded_on_fewer).as_deref(), Some("Giving it back now returns the whole $100.00 the cut took, on 80,000 sats at today's BTC price."));
		// Nothing is previewed for a give-back the list did not allow.
		for refused in [confirm_only_cut(4_117, CutRefusal::NotCovered), blocked_cut(4_117, CutRefusal::CheckOpen)] {
			assert_eq!(give_back_preview(&refused), None);
		}
	}

	#[test]
	fn a_listed_cut_says_when_what_it_took_at_which_price_and_what_it_left() {
		let listed = open_cut(4_117);
		assert_eq!(cut_when(&listed), local_datetime((CUT_AT_MS / 1000) as u64));
		assert_eq!(cut_taken_line(&listed), "Took 100,000 sats ($100.00) at a BTC price of $100,000.00");
		assert_eq!(cut_left_line(&listed), "Left a target of $900.00 on 900,000 sats of backing");
	}

	#[test]
	fn a_cut_that_took_the_whole_target_shows_the_exact_price_its_row_stored() {
		// The cut took the last $512.37 of the target with all 600,000 sats at $93,500; its dollars over its sats would say $85,395.
		let emptied = OpenStableCut { sats_deducted: 600_000, usd_deducted: 512.37, price_at_cut: 93_500.0, expected_usd_after: 0.0, backing_sats_after: 0, ..open_cut(4_118) };
		assert_eq!(cut_price_text(&emptied).as_deref(), Some("$93,500.00"));
		assert_eq!(cut_taken_line(&emptied), "Took 600,000 sats ($512.37) at a BTC price of $93,500.00");
		assert_eq!(cut_left_line(&emptied), "Left a target of $0.00 on 0 sats of backing");
	}

	#[test]
	fn a_cut_whose_row_stored_no_price_says_so_and_never_shows_a_price_of_zero() {
		// The list sends 0 for a row without a price; no other figure that is no price reads as one either.
		for no_price in [0.0, -93_500.0, f64::NAN, f64::INFINITY] {
			let priceless = OpenStableCut { price_at_cut: no_price, ..open_cut(4_119) };
			assert_eq!(cut_price_text(&priceless), None, "{no_price}");
			assert_eq!(cut_price_shown(&priceless), "Not recorded", "{no_price}");
			assert_eq!(cut_taken_line(&priceless), "Took 100,000 sats ($100.00); the BTC price was not recorded", "{no_price}");
		}
		assert_eq!(cut_price_shown(&open_cut(4_117)), "$100,000.00");
	}

	#[test]
	fn the_result_reads_from_the_figures_the_daemon_answered() {
		let given_back = CutReviewResult { choice: CutChoice::NotASpend, given_back_sats: 79_950, given_back_usd: 99.94, new_expected_usd: 999.94, new_backing_sats: 979_950 };
		assert_eq!(cut_result_text(&given_back), "Cut given back: 79,950 sats ($99.94). The target is now $999.94 and the backing 979,950 sats.");
		let confirmed = CutReviewResult { choice: CutChoice::Spend, given_back_sats: 0, given_back_usd: 0.0, new_expected_usd: 900.0, new_backing_sats: 900_000 };
		assert_eq!(cut_result_text(&confirmed), "Cut confirmed as the user's spend. The target stays at $900.00 and the backing at 900,000 sats.");
	}
}
