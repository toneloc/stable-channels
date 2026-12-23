use dioxus::prelude::*;

use crate::actions;
use crate::format::{format_sats, format_usd, local_datetime};
use crate::health::{stable_drift, Drift};
use sc_rest_client::sc_protos::stable::{EDIT_STABLE_CHANNEL_PATH, LIST_STABLE_CHANNELS_PATH};

use crate::state::{permission_for, AppCtx, Drawer, Op};
use crate::ui::channels::drift_pill;
use crate::ui::open_drawer;
use crate::ui::widgets::{Amount, Card, Empty, Field, Gate, Icon, NoAccess, Peer, Pill, RefreshBtn, Spinner, TextInput, Th};

const HELP_CHANNEL_ID: &str = "ID of the channel whose target you set.";
const HELP_DRIFT: &str =
	"Backing at the latest price, and its drift from the USD target. Green is above, red is below. Open the channel to see when a stability payment is due.";
const HELP_COUNTERPARTY: &str = "The peer's node ID.";
const HELP_LOCATION: &str = "Country and IP the user's wallet last connected from. Tor and VPN users show their exit, not their real location.";
const HELP_STABLE_USD: &str = "The USD value this channel is kept at.";
const HELP_BACKING: &str = "Bitcoin that backs the USD target.";
const HELP_ROLE: &str = "Whether this side is acting as the stable-value receiver or provider.";
const HELP_NOTE: &str = "Your note for this channel. Don't put secrets here.";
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

/// Rows to list, positions only unless `show_all`, and how many channels without a target are hidden.
fn visible_rows(rows: Vec<StableRow>, show_all: bool) -> (Vec<StableRow>, usize) {
	if show_all {
		return (rows, 0);
	}
	let total = rows.len();
	let shown: Vec<StableRow> = rows.into_iter().filter(|r| r.expected_usd > 0.0).collect();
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
	let rows: Option<Vec<StableRow>> = ctx.data.read().stable_channels.as_ref().map(|resp| {
		resp.channels
			.iter()
			.map(|ch| StableRow {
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
			})
			.collect()
	});
	let total_usd: f64 = rows.as_ref().map(|r| r.iter().map(|r| r.expected_usd).sum()).unwrap_or(0.0);
	let users = rows.as_ref().map(|r| r.iter().filter(|r| r.expected_usd > 0.0).count()).unwrap_or(0);
	let unpositioned = rows.as_ref().map(|r| r.len() - users).unwrap_or(0);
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
			td { class: "right num", style: "color: var(--green-text); font-weight: 700;", "{format_usd(row.expected_usd)}" }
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

#[cfg(test)]
mod tests {
	use super::*;
	use crate::state::{Connection, Forms, Nav, Prefs};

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
}
