//! Owner dashboard: how the business is going and what is happening right now.

use dioxus::prelude::*;

use crate::actions;
use crate::dashboard::{self, FeedEntry, Peg, Progress};
use crate::format::{format_usd, local_time, relative_short};
use crate::health::{self, Attention, Severity, Target};
use sc_rest_client::ldk_server_grpc::endpoints::{GET_BALANCES_PATH, LIST_CHANNELS_PATH};
use sc_rest_client::sc_protos::revenue::GET_REVENUE_PATH;
use sc_rest_client::sc_protos::stable::{LIST_CHANNEL_LEDGER_EVENTS_PATH, LIST_STABLE_CHANNELS_PATH};

use crate::state::{permission_for, ActiveTab, AppCtx, Data, Drawer, Op, RevenueWindow};
use crate::ui::open_drawer;
use crate::ui::revenue::{bounded, spent_untracked, totals};
use crate::ui::widgets::{no_access_text, Bubble, Card, Empty, Gate, Icon, NoAccess, Pill, RefreshBtn, Spinner, Stat};

const HELP_USERS: &str = "Channels with a USD target. Online wallets are connected now. New ones were added in the last 7 days.";
const HELP_STABILIZED: &str = "Total USD the LSP keeps stable, and whether every channel is at its peg.";
const HELP_NET: &str = "Fees earned minus fees paid in the last 7 days. Stability payments are not counted.";
const HELP_ROOM: &str = "How many more JIT channels the spendable on-chain balance can fund at your average JIT channel size.";
const HELP_ATTENTION: &str = "Things you may need to act on. Normal work underway is under In progress.";
const HELP_PROGRESS: &str = "Channels opening, splicing or closing, funds unlocking after a close, and channel transactions waiting to confirm.";
const HELP_ACTIVITY: &str = "One line per trade, stability payment or channel step. Successful syncs and reconnects are only in Channel history.";
const SHORT_LIST: usize = 15;
const LONG_LIST: usize = 60;

fn dashboard_ctx<'a>(data: &'a Data, feed: Option<&'a [FeedEntry]>, now: u64) -> dashboard::Ctx<'a> {
	dashboard::Ctx {
		now,
		best_height: data.node_info.as_ref().and_then(|n| n.current_best_block.as_ref()).map(|b| b.height),
		channels: data.channels.as_ref(),
		balances: data.balances.as_ref(),
		stable: data.stable_channels.as_ref(),
		feed,
		feed_has_more: data.activity_cursor.is_some(),
		aliases: &data.aliases,
	}
}

fn room_to_grow(data: &Data) -> Option<dashboard::Room> {
	Some(dashboard::room_to_grow(data.balances.as_ref()?, data.channels.as_ref()?))
}

/// What "Needs attention" lists, the most urgent first.
fn attention_items(
	data: &Data, dctx: &dashboard::Ctx, price: Option<f64>, room: Option<&dashboard::Room>, fmt: &dyn Fn(u64) -> String,
) -> Vec<Attention> {
	let snapshot = health::Snapshot {
		now: dctx.now,
		price,
		node_info: data.node_info.as_ref(),
		channels: data.channels.as_ref(),
		stable: data.stable_channels.as_ref(),
		peers: data.peers.as_ref(),
		payments: data.payments.as_ref(),
		aliases: &data.aliases,
	};
	let mut items = health::attention(&snapshot, &fmt);
	items.extend(dashboard::feed_attention(dctx, room, &fmt));
	items.sort_by_key(|item| item.severity);
	items
}

/// How many things need attention at the LSP and whether one is urgent. Nothing while the app is not connected.
pub fn attention_count(ctx: AppCtx) -> (usize, bool) {
	if !ctx.is_connected() {
		return (0, false);
	}
	let data = ctx.data.read();
	let feed = data.activity.as_ref().map(|a| dashboard::feed(&a.events));
	// Follows new data, not the clock that ticks every second.
	let dctx = dashboard_ctx(&data, feed.as_deref(), *ctx.now.peek());
	let items = attention_items(&data, &dctx, ctx.price_value(), room_to_grow(&data).as_ref(), &|sats| ctx.fmt_sats(sats));
	(items.len(), items.iter().any(|item| item.severity == Severity::Danger))
}

#[component]
pub fn Overview() -> Element {
	let ctx = use_context::<AppCtx>();
	// Grouping the feed parses every event; do it when the feed changes, not on every clock tick.
	let feed_memo = use_memo(move || ctx.data.read().activity.as_ref().map(|a| dashboard::feed(&a.events)));
	if !ctx.is_connected() {
		return rsx! { Gate {} };
	}
	// Recent activity starts at 24 h; "Show more" widens it to 7 days and pages the feed.
	let extended = ctx.view.read().activity_extended;
	let now = *ctx.now.read();
	let price = ctx.price_value();
	let fmt = |sats: u64| ctx.fmt_sats(sats);
	let data = ctx.data.read();
	let feed_entries = feed_memo.read();
	let dctx = dashboard_ctx(&data, feed_entries.as_deref(), now);
	let users = data.stable_channels.as_ref().map(|s| dashboard::stable_users(s, data.peers.as_ref(), now));
	let peg = data.stable_channels.as_ref().map(|s| dashboard::stabilized(s, price));
	let week = data.revenue_week.as_ref().map(|r| (totals(&r.lines), spent_untracked(&r.untracked), r.partial));
	let week_sub_error = data.revenue_week_error.as_ref().map(|_| {
		if data.revenue_week_unsupported { "Revenue needs a newer LSP" } else { "Revenue unavailable right now" }
	});
	let room = room_to_grow(&data);
	let items = attention_items(&data, &dctx, price, room.as_ref(), &fmt);
	let progress = dashboard::in_progress(&dctx, &fmt);
	let window_ms = if extended { dashboard::WEEK_MS } else { dashboard::DAY_MS };
	let recent: Option<Vec<FeedEntry>> = feed_entries.as_ref().map(|f| {
		dashboard::recent_activity(f, now as i64 * 1_000, window_ms)
			.into_iter()
			.take(if extended { LONG_LIST } else { SHORT_LIST })
			.cloned()
			.collect()
	});
	let peers_of: Vec<String> = recent.iter().flatten().map(|e| dctx.name_for(e)).collect();
	let activity_error = data.activity_error.clone();
	let activity_unsupported = activity_error.as_deref().is_some_and(dashboard::needs_newer_daemon);
	let activity_more = data.activity_cursor.is_some();
	let loading = data.channels.is_none() || data.balances.is_none();
	let count = items.len();
	let count_tone = if items.iter().any(|i| i.severity == Severity::Danger) { "danger" } else { "warning" };
	drop(data);
	drop(feed_entries);
	let busy = [Op::NodeInfo, Op::Balances, Op::Channels, Op::ListStableChannels, Op::Peers, Op::Payments, Op::RevenueWeek, Op::ActivityFeed]
		.iter()
		.any(|op| ctx.busy(*op));
	let feed_busy = ctx.busy(Op::ActivityFeed);
	let refresh_all = move |_| {
		actions::fetch_node_info(ctx);
		actions::fetch_balances(ctx);
		actions::fetch_channels(ctx);
		actions::fetch_stable_channels(ctx);
		// The sidebar lists Queued splice-ins only while one is live, so a manual refresh checks the queue too.
		actions::fetch_queued_splices(ctx);
		actions::fetch_peers(ctx);
		actions::refresh_first_payments_page(ctx);
		actions::fetch_revenue_week(ctx);
		// A manual refresh reloads the newest page; older pages come back through "Load older".
		actions::fetch_activity_feed(ctx, false);
	};
	let show_more = move |_| {
		let mut view = ctx.view;
		if !view.peek().activity_extended {
			view.write().activity_extended = true;
		}
		actions::fetch_activity_feed(ctx, true);
	};
	let open_revenue_week = move |_| {
		let mut view = ctx.view;
		view.write().revenue_window = RevenueWindow::Week;
		let mut nav = ctx.nav;
		nav.write().active_tab = ActiveTab::Revenue;
		actions::fetch_revenue(ctx, false);
	};
	let dash = || "—".to_string();
	let users_sub = users.as_ref().map(|u| {
		let online = u.online.map(|n| n.to_string()).unwrap_or_else(dash);
		format!("{online} online · +{} new this week", u.new_this_week)
	});
	let peg_sub = peg.map(|(_, peg)| match peg {
		Peg::AtPar => "all at peg".to_string(),
		Peg::SettlementsDue(n) => format!("{n} stability payment{} due", if n == 1 { "" } else { "s" }),
		Peg::OffTarget(n) => format!("{n} off target"),
	});
	let (week_value, week_sub) = match (&week, week_sub_error) {
		// Unknown fee categories make spent a floor and net a ceiling; say so rather than show a number.
		(Some(((earned, spent, net), spent_unknown, partial)), _) => (
			bounded(ctx, *net, *spent_unknown),
			format!(
				"earned {} · spent {}{}{}{}",
				ctx.fmt_msat(*earned),
				if *spent_unknown { "\u{2265} " } else { "" },
				ctx.fmt_msat(*spent),
				if *spent_unknown { " · some fees not tracked" } else { "" },
				if *partial { " · partial history" } else { "" },
			),
		),
		(None, Some(e)) => (dash(), e.to_string()),
		(None, None) => (dash(), String::new()),
	};
	let feed_title = if activity_unsupported { "Activity needs a newer LSP" } else { "Activity feed unavailable" };
	let (room_value, room_sub) = match &room {
		Some(r) => match (r.channels, r.avg_jit_sats) {
			(Some(n), Some(avg)) => (
				format!("~{n} more channel{}", if n == 1 { "" } else { "s" }),
				format!("at your average JIT size of {} · {} on-chain", ctx.fmt_sats(avg), ctx.fmt_sats(r.spendable_sats)),
			),
			_ => (ctx.fmt_sats(r.spendable_sats), "no JIT channels yet".to_string()),
		},
		None => (dash(), String::new()),
	};
	// Each card follows its own data's permission: a card the token can't read names what it needs.
	let locked = |route: &str| (dash(), no_access_text(permission_for(route)));
	let (users_value, users_sub) = if ctx.can(LIST_STABLE_CHANNELS_PATH) {
		(users.as_ref().map(|u| u.count.to_string()).unwrap_or_else(dash), users_sub.unwrap_or_default())
	} else {
		locked(LIST_STABLE_CHANNELS_PATH)
	};
	let (peg_value, peg_sub) = if ctx.can(LIST_STABLE_CHANNELS_PATH) {
		(peg.map(|(usd, _)| format_usd(usd)).unwrap_or_else(dash), peg_sub.unwrap_or_default())
	} else {
		locked(LIST_STABLE_CHANNELS_PATH)
	};
	let can_revenue = ctx.can(GET_REVENUE_PATH);
	let (room_value, room_sub) = match [GET_BALANCES_PATH, LIST_CHANNELS_PATH].into_iter().find(|route| !ctx.can(route)) {
		Some(route) => locked(route),
		None => (room_value, room_sub),
	};
	let can_feed = ctx.can(LIST_CHANNEL_LEDGER_EVENTS_PATH);

	rsx! {
		div { class: "row end",
			RefreshBtn { busy, onclick: refresh_all, label: "Refresh all", op: Op::Channels }
		}
		div { class: "grid-4",
			Stat { title: "Stable users", help: HELP_USERS, value: users_value, sub: users_sub }
			Stat { title: "Stabilized", help: HELP_STABILIZED, value: peg_value, sub: peg_sub }
			if can_revenue {
				Stat { title: "Net this week", help: HELP_NET, value: week_value, sub: week_sub, onclick: open_revenue_week }
			} else {
				Stat { title: "Net this week", help: HELP_NET, value: dash(), sub: no_access_text(permission_for(GET_REVENUE_PATH)) }
			}
			Stat { title: "Room to grow", help: HELP_ROOM, value: room_value, sub: room_sub }
		}
		Card {
			title: "Needs attention",
			help: HELP_ATTENTION,
			actions: rsx! {
				if count > 0 {
					Pill { tone: count_tone, "{count}" }
				}
			},
			if loading && busy {
				div { class: "empty", Spinner { large: true } }
			} else if items.is_empty() {
				Empty { icon: "check", title: "All clear", hint: "Nothing needs attention right now." }
			} else {
				div { class: "attention-list",
					for (i, item) in items.into_iter().enumerate() {
						AttentionRow { key: "{i}", item }
					}
				}
			}
		}
		if !progress.is_empty() {
			Card { title: "In progress", help: HELP_PROGRESS,
				div { class: "attention-list",
					for (i, item) in progress.into_iter().enumerate() {
						ProgressRow { key: "{i}", item }
					}
				}
			}
		}
		Card {
			title: "Recent activity",
			help: HELP_ACTIVITY,
			sub: if extended { "Last 7 days across every channel" } else { "Last 24 hours across every channel" },
			class: "flush",
			match (can_feed, recent, activity_error) {
				(false, _, _) => rsx! {
					NoAccess { permission: permission_for(LIST_CHANNEL_LEDGER_EVENTS_PATH) }
				},
				(true, None, Some(error)) => rsx! {
					Empty { icon: "list", title: feed_title, hint: error }
				},
				(true, None, None) => rsx! {
					div { class: "empty", Spinner { large: true } }
				},
				(true, Some(list), error) => rsx! {
					if let Some(error) = error {
						div { class: "small danger", style: "padding: 10px 16px;", "Couldn't refresh: {error}" }
					}
					if list.is_empty() {
						Empty { icon: "list", title: "Nothing happened in this window", hint: "Trades, stability payments and channel changes show here." }
					}
					for (i, entry) in list.into_iter().enumerate() {
						ActivityRow { key: "{entry.channel}-{entry.entry.key}", entry, peer: peers_of[i].clone(), now }
					}
					if !extended || activity_more {
						div { class: "row", style: "padding: 12px 16px;",
							button { class: "btn sm", disabled: feed_busy, onclick: show_more,
								if feed_busy { Spinner {} } else { Icon { name: "chevron-down", size: 14 } }
								if extended { "Load older" } else { "Show more" }
							}
						}
					}
				},
			}
		}
	}
}

/// Follows an attention or progress item to its tab, side panel or history.
fn go(ctx: AppCtx, target: Target) {
	let mut nav = ctx.nav;
	match target {
		Target::Channel(id) => {
			nav.write().active_tab = ActiveTab::Channels;
			open_drawer(ctx, Drawer::Channel(id));
		},
		Target::History(id) => actions::open_channel_ledger(ctx, id),
		Target::FailedPayments => {
			let mut view = ctx.view;
			{
				let mut v = view.write();
				v.payment_status = 2;
				v.payment_filter.clear();
				v.payment_direction = -1;
				v.payment_type.clear();
			}
			nav.write().active_tab = ActiveTab::Payments;
		},
		Target::Peers => nav.write().active_tab = ActiveTab::Peers,
		Target::Balances => nav.write().active_tab = ActiveTab::Balances,
		Target::NodeInfo => nav.write().active_tab = ActiveTab::NodeInfo,
	}
}

#[component]
fn AttentionRow(item: Attention) -> Element {
	let ctx = use_context::<AppCtx>();
	let (icon, tone) = match item.severity {
		Severity::Danger => ("alert", "red"),
		Severity::Warning => ("alert", "orange"),
		Severity::Info => ("info", "blue"),
	};
	let target = item.target.clone();
	rsx! {
		div { class: "attention",
			Bubble { icon, tone, small: true }
			div { class: "grow stack tight", style: "gap: 2px;",
				span { class: "strong", "{item.title}" }
				span { class: "small muted", "{item.detail}" }
			}
			button { class: "btn sm", onclick: move |_| go(ctx, target.clone()), "View" Icon { name: "chevron-right", size: 14 } }
		}
	}
}

#[component]
fn ProgressRow(item: Progress) -> Element {
	let ctx = use_context::<AppCtx>();
	let target = item.target.clone();
	rsx! {
		div { class: "attention",
			Bubble { icon: item.icon, tone: "blue", small: true }
			div { class: "grow stack tight", style: "gap: 2px;",
				span { class: "strong", "{item.title}" }
				if let Some((stages, current)) = item.stages {
					div { class: "stages",
						for (i, stage) in stages.iter().enumerate() {
							span { key: "{stage}", class: if i < current { "stage done" } else if i == current { "stage now" } else { "stage" }, "{stage}" }
						}
					}
				}
				span { class: "small muted", "{item.detail}" }
			}
			button { class: "btn sm", onclick: move |_| go(ctx, target.clone()), "View" Icon { name: "chevron-right", size: 14 } }
		}
	}
}

/// One feed line: time, peer, what happened; click opens that channel's history.
#[component]
fn ActivityRow(entry: FeedEntry, peer: String, now: u64) -> Element {
	let ctx = use_context::<AppCtx>();
	let at = (entry.entry.occurred_at_ms / 1_000).max(0) as u64;
	let when = if now.saturating_sub(at) < 86_400 { local_time(at) } else { relative_short(at, now) };
	let channel = entry.channel.clone();
	// Events with no channel reference have no history to open.
	let linked = !channel.is_empty();
	let (tone, text) = if entry.entry.failed { ("danger", entry.entry.summary.clone()) } else { ("", entry.entry.summary.clone()) };
	rsx! {
		div { class: if linked { "hist-row feed-row" } else { "hist-row feed-row static" }, onclick: move |_| {
			if linked {
				actions::open_channel_ledger(ctx, channel.clone());
			}
		},
			span { class: "hist-time num", "{when}" }
			span { class: "hist-summary",
				span { class: "strong", "{peer}" }
				" · "
				span { class: tone, "{text}" }
			}
			span { class: "hist-amount num",
				if let Some(msat) = entry.entry.amount_msat.filter(|m| *m >= 1_000) {
					"{ctx.fmt_msat(msat)}"
				}
			}
			span {
				if linked {
					Icon { name: "chevron-right", size: 14 }
				}
			}
		}
	}
}
