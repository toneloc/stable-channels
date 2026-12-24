//! What each assistant tool prints: named fields only, with the meanings the GUI's own pages give them.
// The web build shows the Assistant page but can't run an agent, so it never calls these.
#![cfg_attr(not(feature = "native"), allow(dead_code))]

use std::collections::HashMap;

use sc_rest_client::ldk_server_grpc::api::{GetBalancesResponse, GetNodeInfoResponse};
use sc_rest_client::ldk_server_grpc::types::{Channel, ForwardedPayment, Network, Payment, Peer};
use sc_rest_client::sc_protos::revenue::{GetRevenueResponse, RevenueItem};
use sc_rest_client::sc_protos::stable::{ChannelLedgerEvent, ChannelLedgerOverview, ListChannelLedgerEventsResponse, SettlementPayment, StableChannelInfo};

use crate::format::{format_msat, format_sats, format_usd, relative_long};
use crate::health::{has_stable_position, is_failed_protocol_message, settlement, stable_drift, DriftLevel, Settlement, STABILITY_THRESHOLD_PERCENT, STABILITY_THRESHOLD_USD};
use crate::state::SettlementKind;
use crate::tools::{list_lines, Order};

const HIDDEN_IP: &str = "[ip hidden]";

/// Log text with IP addresses, byte lists, Lightning invoices and unlabelled 32-byte hex (preimages, secrets) hidden.
pub fn redact_log(text: &str) -> String {
	text.lines().map(|line| between_escapes(&hide_byte_lists(line), |part| hide_ips(&hide_secrets(&hide_invoices(part))))).collect::<Vec<_>>().join("\n")
}

/// The line with `hide` applied between its escapes (`\n`, `\u000b`, `\u{202e}`), whose letters would otherwise read as part of the word after them.
fn between_escapes(line: &str, hide: impl Fn(&str) -> String) -> String {
	let mut out = String::with_capacity(line.len());
	let (mut start, mut i) = (0, 0);
	while let Some(at) = line[i..].find('\\') {
		let len = escape_len(&line[i + at..]);
		if len > 1 {
			out.push_str(&hide(&line[start..i + at]));
			out.push_str(&line[i + at..i + at + len]);
			start = i + at + len;
		}
		i += at + len;
	}
	out.push_str(&hide(&line[start..]));
	out
}

/// How long the escape at the start of `rest` is; 1 for a backslash that starts none.
fn escape_len(rest: &str) -> usize {
	let b = rest.as_bytes();
	let hex = |from: usize, n: usize| b.len() >= from + n && b[from..from + n].iter().all(u8::is_ascii_hexdigit);
	match b.get(1) {
		Some(b'n' | b'r' | b't' | b'b' | b'f' | b'v' | b'0') => 2,
		Some(b'x') if hex(2, 2) => 4,
		Some(b'u') if hex(2, 4) => 6,
		Some(b'u') if b.get(2) == Some(&b'{') => match b[3..].iter().take(7).position(|&c| c == b'}') {
			Some(n) if n > 0 && hex(3, n) => n + 4,
			_ => 1,
		},
		_ => 1,
	}
}

fn word_char(c: u8) -> bool {
	c.is_ascii_alphanumeric() || c == b'_'
}

/// BOLT11 invoices carry the payment secret, so a whole invoice becomes "[invoice hidden]", also with other text joined in front.
fn hide_invoices(line: &str) -> String {
	let b = line.as_bytes();
	let mut out = String::with_capacity(line.len());
	let mut i = 0;
	while i < b.len() {
		if b[i].is_ascii_alphanumeric() {
			let len = b[i..].iter().take_while(|c| c.is_ascii_alphanumeric()).count();
			let word = line[i..i + len].to_ascii_lowercase();
			let invoice = ["lnbc", "lntb", "lnsb"].iter().filter_map(|p| word.find(p)).min().filter(|&at| word.len() - at >= 30 && word[at..].contains('1'));
			out.push_str(&line[i..i + invoice.unwrap_or(len)]);
			out.push_str(if invoice.is_some() { "[invoice hidden]" } else { "" });
			i += len;
			continue;
		}
		let ch = line[i..].chars().next().unwrap_or_default();
		out.push(ch);
		i += ch.len_utf8().max(1);
	}
	out
}

/// IPv4 and IPv6 addresses, with or without brackets and a port, become "[ip hidden]".
fn hide_ips(line: &str) -> String {
	let b = line.as_bytes();
	let mut out = String::with_capacity(line.len());
	let mut i = 0;
	while i < b.len() {
		// An unbracketed IPv6 address is a whole word of hex digits and at least two colons.
		if (b[i].is_ascii_hexdigit() || b[i] == b':') && (i == 0 || !(word_char(b[i - 1]) || b[i - 1] == b':' || b[i - 1] == b'.')) {
			let run = b[i..].iter().take_while(|c| c.is_ascii_hexdigit() || **c == b':' || **c == b'.').count();
			let token = line[i..i + run].trim_end_matches('.');
			let whole_word = b.get(i + run).is_none_or(|c| !word_char(*c));
			if whole_word && token.matches(':').count() >= 2 && token.bytes().any(|c| c.is_ascii_digit()) && token.parse::<std::net::Ipv6Addr>().is_ok() {
				out.push_str(HIDDEN_IP);
				i += token.len();
				continue;
			}
		}
		if b[i] == b'[' {
			if let Some(len) = b[i + 1..].iter().take(46).position(|&c| c == b']') {
				if line[i + 1..i + 1 + len].parse::<std::net::Ipv6Addr>().is_ok() {
					let mut end = i + len + 2;
					let port = if b.get(end) == Some(&b':') { b[end + 1..].iter().take_while(|c| c.is_ascii_digit()).count() } else { 0 };
					if port > 0 {
						end += 1 + port;
					}
					out.push_str(HIDDEN_IP);
					i = end;
					continue;
				}
			}
		}
		// An IPv4 address is hidden whatever is joined in front of it, and its port goes with it.
		if b[i].is_ascii_digit() {
			let run = b[i..].iter().take_while(|c| c.is_ascii_digit() || **c == b'.').count();
			let token = line[i..i + run].trim_end_matches('.');
			if token.parse::<std::net::Ipv4Addr>().is_ok() {
				out.push_str(HIDDEN_IP);
				i += token.len();
				let port = if b.get(i) == Some(&b':') { b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count() } else { 0 };
				let another_ip = b.get(i + 1 + port) == Some(&b'.') && b.get(i + 2 + port).is_some_and(u8::is_ascii_digit);
				if port > 0 && !another_ip {
					i += 1 + port;
				}
			} else {
				out.push_str(&line[i..i + run]);
				i += run;
			}
			continue;
		}
		let ch = line[i..].chars().next().unwrap_or_default();
		out.push(ch);
		i += ch.len_utf8().max(1);
	}
	out
}

/// Every run of 64 or more hex digits becomes "[hidden]", unless it is a public key or a label names it a hash, txid or id: LDK prints preimages and secrets as bare hex.
fn hide_secrets(line: &str) -> String {
	let lower = line.to_ascii_lowercase();
	let b = line.as_bytes();
	let mut out = String::with_capacity(line.len());
	let mut i = 0;
	while i < b.len() {
		let len = b[i..].iter().take_while(|c| c.is_ascii_hexdigit()).count();
		let public_key = len == 66 && (line[i..].starts_with("02") || line[i..].starts_with("03"));
		if len >= 64 && !public_key && !names_a_public_id(&lower[..i]) {
			out.push_str("[hidden]");
		} else if len > 0 {
			out.push_str(&line[i..i + len]);
		} else {
			let ch = line[i..].chars().next().unwrap_or_default();
			out.push(ch);
			i += ch.len_utf8().max(1);
			continue;
		}
		i += len;
	}
	out
}

/// A bracketed list of four or more byte values becomes "[bytes hidden]": LDK prints addresses and keys that way.
fn hide_byte_lists(line: &str) -> String {
	let mut out = String::with_capacity(line.len());
	let mut rest = line;
	while let Some(open) = rest.find('[') {
		out.push_str(&rest[..open]);
		let after = &rest[open + 1..];
		let inner = after.find(']').map(|close| &after[..close]);
		let bytes = inner.filter(|inner| {
			let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
			parts.len() >= 4 && parts.iter().all(|p| p.parse::<u8>().is_ok())
		});
		match bytes {
			Some(inner) => {
				out.push_str("[bytes hidden]");
				rest = &after[inner.len() + 1..];
			},
			None => {
				out.push('[');
				rest = after;
			},
		}
	}
	out.push_str(rest);
	out
}

/// Whether the word right before a hex run (past punctuation and "Some") labels it a hash, txid, channel or id.
fn names_a_public_id(before: &str) -> bool {
	let mut rest = before;
	loop {
		rest = rest.trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '_'));
		let start = rest.bytes().rposition(|c| !(c.is_ascii_alphanumeric() || c == b'_')).map_or(0, |p| p + 1);
		let word = &rest[start..];
		if word != "some" {
			return word.ends_with("hash") || word.ends_with("txid") || word.ends_with("_id") || word == "id" || word == "channel" || word.ends_with("channelid") || word.ends_with("paymentid");
		}
		rest = &rest[..start];
	}
}

/// Unix seconds as "2026-12-14 10:20:30 UTC".
pub fn utc(ts: u64) -> String {
	use chrono::TimeZone;
	chrono::Utc.timestamp_opt(ts as i64, 0).single().map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string()).unwrap_or_else(|| ts.to_string())
}

fn sats(sats: u64) -> String {
	format!("{} sats", format_sats(sats))
}

/// The price, unless the daemon sent 0 for "no trusted price".
pub fn trusted(price: f64) -> Option<f64> {
	(price.is_finite() && price > 0.0).then_some(price)
}

const NO_PRICE: &str = "The LSP has no trusted BTC/USD price right now (its price feeds are stale, or paused after a large move). USD values and drift can't be worked out until it has one.";

pub fn price_view(price: f64) -> String {
	match trusted(price) {
		Some(price) => format!("BTC/USD price the LSP uses now: {}.", format_usd(price)),
		None => NO_PRICE.to_string(),
	}
}

pub fn node_view(n: &GetNodeInfoResponse, now: u64) -> String {
	let when = |ts: Option<u64>| ts.map(|t| format!("{} ({})", utc(t), relative_long(t, now))).unwrap_or_else(|| "never".to_string());
	let network = match n.network {
		x if x == Network::Bitcoin as i32 => "mainnet".to_string(),
		x if x == Network::Testnet as i32 => "testnet".to_string(),
		x if x == Network::Testnet4 as i32 => "testnet4".to_string(),
		x if x == Network::Signet as i32 => "signet".to_string(),
		x if x == Network::Regtest as i32 => "regtest".to_string(),
		other => format!("unknown ({other})"),
	};
	let block = match &n.current_best_block {
		Some(b) => format!("height {} (hash {})", b.height, b.block_hash),
		None => "unknown".to_string(),
	};
	[
		format!("Node id: {}", n.node_id),
		format!("Alias: {}", n.node_alias.as_deref().unwrap_or("none")),
		format!("Network: {network}"),
		format!("LDK Server version: {}", if n.version.is_empty() { "unknown" } else { &n.version }),
		format!("Best block: {block}"),
		format!("Lightning wallet last synced: {}", when(n.latest_lightning_wallet_sync_timestamp)),
		format!("On-chain wallet last synced: {}", when(n.latest_onchain_wallet_sync_timestamp)),
		format!("Fee rates last updated: {}", when(n.latest_fee_rate_cache_update_timestamp)),
		format!("Gossip snapshot (RGS) last applied: {}", when(n.latest_rgs_snapshot_timestamp)),
		format!("Node announcement last broadcast: {}", when(n.latest_node_announcement_broadcast_timestamp)),
	]
	.join("\n")
}

pub fn balances_view(b: &GetBalancesResponse) -> String {
	use crate::ui::balances::{lightning_balance_channel, lightning_balance_row};
	let fmt = |s: u64| sats(s);
	let mut lines = vec![
		format!("On-chain total: {} (everything the on-chain wallet tracks)", sats(b.total_onchain_balance_sats)),
		format!("On-chain spendable: {} (confirmed, and not kept as reserve)", sats(b.spendable_onchain_balance_sats)),
		format!("Anchor reserve: {} (kept on-chain so the node can fee-bump a force close of one of its channels)", sats(b.total_anchor_channels_reserve_sats)),
		format!("Lightning total: {} (claimable across all channels; not the same as what can be sent right now)", sats(b.total_lightning_balance_sats)),
	];
	for kind in b.lightning_balances.iter().filter_map(|l| l.balance_type.as_ref()) {
		let [label, _, amount, extra] = lightning_balance_row(kind, &fmt);
		let extra = if extra.is_empty() { String::new() } else { format!("; {extra}") };
		lines.push(format!("Lightning balance: {label}; channel {}; {amount}{extra}", lightning_balance_channel(kind)));
	}
	for kind in b.pending_balances_from_channel_closures.iter().filter_map(|p| p.balance_type.as_ref()) {
		lines.push(format!("Pending sweep from a closed channel: {}", sweep_text(kind)));
	}
	lines.join("\n")
}

/// A pending sweep with the Balances page's state names and full ids, so they can be looked up.
fn sweep_text(kind: &sc_rest_client::ldk_server_grpc::types::pending_sweep_balance::BalanceType) -> String {
	use sc_rest_client::ldk_server_grpc::types::pending_sweep_balance::BalanceType;
	let channel = |c: &Option<String>| c.as_ref().map(|c| format!("; channel {c}")).unwrap_or_default();
	match kind {
		BalanceType::PendingBroadcast(b) => format!("Pending broadcast{}; {}", channel(&b.channel_id), sats(b.amount_satoshis)),
		BalanceType::BroadcastAwaitingConfirmation(b) => format!("Awaiting confirmation{}; {}; txid {}; last broadcast at height {}", channel(&b.channel_id), sats(b.amount_satoshis), b.latest_spending_txid, b.latest_broadcast_height),
		BalanceType::AwaitingThresholdConfirmations(b) => format!("Awaiting more confirmations{}; {}; txid {}; confirmed at height {}", channel(&b.channel_id), sats(b.amount_satoshis), b.latest_spending_txid, b.confirmation_height),
	}
}

/// A forward's channel by the id channel_history takes, or its channel_id when LDK has none.
fn forward_channel(user_channel_id: &Option<String>, channel_id: &str) -> String {
	match user_channel_id.as_deref().filter(|id| !id.is_empty()) {
		Some(id) => format!("user_channel_id {id}"),
		None => format!("channel_id {channel_id}"),
	}
}

pub fn channels_view(channels: &[Channel], limit: usize) -> String {
	use crate::ui::channels::{channel_state, format_scid};
	let lines: Vec<String> = channels
		.iter()
		.map(|c| {
			let (state, _) = channel_state(c.is_channel_ready, c.is_usable, c.channel_shutdown_state, false);
			let scid = c.short_channel_id.map(format_scid).unwrap_or_else(|| "none yet".to_string());
			format!(
				"channel_id {}; user_channel_id {}; peer {}; state {state}; capacity {}; can send {}; can receive {}; opened by {}; {}; scid {scid}",
				c.channel_id,
				c.user_channel_id,
				c.counterparty_node_id,
				sats(c.channel_value_sats),
				sats(c.outbound_capacity_msat / 1000),
				sats(c.inbound_capacity_msat / 1000),
				if c.is_outbound { "us" } else { "the peer" },
				if c.is_announced { "public" } else { "private" },
			)
		})
		.collect();
	let state_of = |c: &&Channel| channel_state(c.is_channel_ready, c.is_usable, c.channel_shutdown_state, false).0;
	let count = |name: &str| channels.iter().filter(|c| state_of(c).starts_with(name)).count();
	let total = |f: fn(&Channel) -> u64| channels.iter().map(f).sum::<u64>();
	format!(
		"{} channels: {} Active, {} Inactive, {} Opening, {} Closing; capacity {} in all; this node can send {} and receive {} in all.\n\
		State: Active is ready and usable; Inactive is open but not usable (usually the peer is offline); Opening waits for the funding to confirm; Closing shows its stage. A splice in progress isn't shown here (see channel_history). channel_history takes the user_channel_id.\n{}",
		channels.len(),
		count("Active"),
		count("Inactive"),
		count("Opening"),
		count("Closing"),
		sats(total(|c| c.channel_value_sats)),
		sats(total(|c| c.outbound_capacity_msat) / 1000),
		sats(total(|c| c.inbound_capacity_msat) / 1000),
		list_lines("channels", &lines, limit, Order::Any, false)
	)
}

fn drift_words(level: DriftLevel) -> &'static str {
	match level {
		DriftLevel::AtPar => "at par",
		DriftLevel::Correcting => "being corrected",
		DriftLevel::OffTarget => "off target (stability may not be keeping up, for example the wallet is offline)",
	}
}

/// The drift of a channel when the price can be trusted.
fn channel_drift(c: &StableChannelInfo) -> Option<(f64, crate::health::Drift)> {
	Some((trusted(c.latest_price)?, stable_drift(c, None)?))
}

/// How a channel's books stand when there is something to say.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Books {
	Disagree,
	Checking,
	Unchecked,
}

/// What the Stable Channels page's Books column warns of; None when the books agree or the LSP keeps none.
fn books(c: &StableChannelInfo) -> Option<(Books, String)> {
	use crate::ui::stable_channels::{gap_words, BOOKS_STALE_AFTER_MS};
	let state = c.books_state.as_deref()?;
	let gap = c.books_gap_sats.unwrap_or(0);
	let time = |ms: i64| utc(u64::try_from(ms / 1000).unwrap_or(0));
	let now_ms = i64::try_from(crate::format::now_secs()).unwrap_or(i64::MAX).saturating_mul(1000);
	if let Some(at) = c.books_checked_at_ms.filter(|at| now_ms.saturating_sub(*at) >= BOOKS_STALE_AFTER_MS) {
		let then = if state == "paused" { format!(", when {}", gap_words(c.books_gap_kind.as_deref(), gap)) } else { String::new() };
		return Some((Books::Unchecked, format!("books not checked since {}{then}", time(at))));
	}
	match state {
		"paused" => {
			let since = c.books_gap_since_ms.map(|ms| format!(" since {}", time(ms))).unwrap_or_default();
			Some((Books::Disagree, format!("books disagree{since}: {}", gap_words(c.books_gap_kind.as_deref(), gap))))
		},
		"watching" => Some((Books::Checking, format!("books being checked, {} apart", sats(gap)))),
		_ => None,
	}
}

fn stable_line(c: &StableChannelInfo, shared_price: Option<f64>) -> String {
	let mut parts = vec![format!("channel_id {}", c.channel_id), format!("user_channel_id {}", c.user_channel_id), format!("customer {}", c.counterparty), format!("target {}", format_usd(c.expected_usd)), format!("backing {}", sats(c.expected_msats / 1000))];
	match channel_drift(c) {
		Some((price, d)) => {
			// Like the page, a drift that rounds to zero has no sign.
			let percent = format!("{:.2}", d.percent);
			let (sign, side) = match () {
				_ if percent == "0.00" => ("", "on target"),
				_ if d.usd < 0.0 => ("-", "below target"),
				_ => ("+", "above target"),
			};
			let at = if shared_price == Some(price) { String::new() } else { format!(" at {}", format_usd(price)) };
			parts.push(format!("value {}{at}", format_usd(d.value_usd)));
			parts.push(format!("drift {sign}{} ({percent}%), {side}, {}", format_usd(d.usd.abs()), drift_words(d.level)));
			parts.push(match settlement(&d, c.expected_usd, price) {
				Settlement::NotYet { headroom_usd } => format!("next: none ({} headroom)", format_usd(headroom_usd)),
				Settlement::LspPays { sats: n } => format!("next: the LSP sends about {} to the user", sats(n)),
				Settlement::UserPays { sats: n } => format!("next: the user's wallet sends about {} to the LSP", sats(n)),
			});
		},
		None => parts.push("drift unknown (no trusted price)".to_string()),
	}
	parts.extend(books(c).map(|(_, words)| words));
	if c.is_stable_receiver {
		parts.push("this node is the stable receiver".to_string());
	}
	if !c.note.is_empty() {
		parts.push(format!("operator note \"{}\"", c.note));
	}
	if c.created_at > 0 {
		parts.push(format!("since {}", utc(c.created_at as u64)));
	}
	parts.join("; ")
}

/// Books that disagree first, then furthest from target, so a cut drops the channels that need nothing.
fn worst_first(c: &StableChannelInfo) -> (bool, u8, i64) {
	let agree = !books(c).is_some_and(|(state, _)| state == Books::Disagree);
	match channel_drift(c) {
		Some((_, d)) => {
			let rank = match d.level {
				DriftLevel::OffTarget => 0,
				DriftLevel::Correcting => 1,
				DriftLevel::AtPar => 2,
			};
			(agree, rank, -(d.percent * 1_000_000.0) as i64)
		},
		None => (agree, 3, 0),
	}
}

pub fn stable_view(channels: &[StableChannelInfo], limit: usize) -> String {
	let (mut with, without): (Vec<&StableChannelInfo>, Vec<&StableChannelInfo>) = channels.iter().partition(|c| has_stable_position(c));
	with.sort_by_key(|c| worst_first(c));
	let drifts: Vec<Option<crate::health::Drift>> = with.iter().map(|c| channel_drift(c).map(|(_, d)| d)).collect();
	let shared_price = with.iter().find_map(|c| channel_drift(c).map(|(price, _)| price));
	let past = |below: bool| drifts.iter().flatten().filter(|d| d.level != DriftLevel::AtPar && (d.usd < 0.0) == below).count();
	let states: Vec<Books> = channels.iter().filter_map(|c| books(c).map(|(state, _)| state)).collect();
	let count = |state: Books| states.iter().filter(|s| **s == state).count();
	let books_summary = if channels.iter().any(|c| c.books_state.is_some()) {
		format!("\nThe LSP's books disagree with the live balance on {} of all {} channels, {} more are being checked and {} went unchecked lately. Those that disagree come first.", count(Books::Disagree), channels.len(), count(Books::Checking), count(Books::Unchecked))
	} else {
		String::new()
	};
	let summary = format!(
		"{} stable channels with a USD target ({} in all): {} below and {} above target past the threshold, {} at par, {} with drift unknown.{}\n\
		Backing is the bitcoin held for the target; it moves with trades and stability payments, not with the price. A stability payment is due once drift passes the threshold: {} or {}% of the target, whichever is larger; headroom is the drift left before one. This node is the stable provider unless a line says otherwise. Furthest from target first.{books_summary}",
		with.len(),
		format_usd(with.iter().map(|c| c.expected_usd).sum()),
		past(true),
		past(false),
		drifts.iter().flatten().filter(|d| d.level == DriftLevel::AtPar).count(),
		drifts.iter().filter(|d| d.is_none()).count(),
		shared_price.map(|p| format!(" Values use the LSP's price of {}.", format_usd(p))).unwrap_or_default(),
		format_usd(STABILITY_THRESHOLD_USD),
		STABILITY_THRESHOLD_PERCENT,
	);
	let lines: Vec<String> = with.into_iter().map(|c| stable_line(c, shared_price)).collect();
	let mut text = format!("{summary}\n{}", list_lines("stable channels with a USD target", &lines, limit, Order::Any, false));
	if !without.is_empty() {
		let ids: Vec<String> = without.iter().map(|c| books(c).map_or_else(|| c.channel_id.clone(), |(_, words)| format!("{} ({words})", c.channel_id))).collect();
		text.push_str(&format!("\nChannels the LSP tracks without a USD target (bitcoin only): {}", ids.join(", ")));
	}
	text
}

fn payment_line(p: &Payment, kinds: &HashMap<String, SettlementKind>) -> String {
	use crate::ui::payments::{direction_label, format_payment_kind, payment_hash, payment_type_label_str, status_style};
	use sc_rest_client::ldk_server_grpc::types::payment_kind::Kind;
	let kind = p.kind.as_ref().map(format_payment_kind).unwrap_or_else(|| "Unknown".to_string());
	let status = if is_failed_protocol_message(p.status, p.direction, p.amount_msat) {
		"failed protocol message (a balance sync or trade reply that didn't arrive; not a lost payment)"
	} else {
		status_style(p.status).0
	};
	let mut parts = vec![
		format!("id {}", p.payment_id),
		format!("type {}", payment_type_label_str(&kind, kinds.get(&p.payment_id).copied())),
		format!("direction {}", direction_label(p.direction)),
		format!("status {status}"),
		p.amount_msat.map(|m| format!("amount {}", format_msat(m))).unwrap_or_else(|| "amount unknown".to_string()),
	];
	if let Some(fee) = p.fee_paid_msat {
		parts.push(format!("fee paid {}", format_msat(fee)));
	}
	parts.push(format!("updated {}", utc(p.latest_update_timestamp)));
	if let Some(k) = &p.kind {
		let hash = payment_hash(k);
		if !hash.is_empty() {
			parts.push(format!("{} {hash}", if matches!(k.kind, Some(Kind::Onchain(_))) { "txid" } else { "payment hash" }));
		}
	}
	parts.join("; ")
}

/// `kinds` is None when the settlement records couldn't be read.
pub fn payments_view(payments: &[Payment], kinds: Option<&HashMap<String, SettlementKind>>, limit: usize, more: bool) -> String {
	let protocol = |p: &&Payment| is_failed_protocol_message(p.status, p.direction, p.amount_msat);
	let count = |f: &dyn Fn(&&Payment) -> bool| payments.iter().filter(f).count();
	let summary = format!(
		"Read {} payments: {} succeeded, {} pending, {} failed, {} failed protocol message; {} inbound, {} outbound.",
		payments.len(),
		count(&|p| p.status == 1),
		count(&|p| p.status == 0),
		count(&|p| p.status == 2 && !protocol(p)),
		count(&protocol),
		count(&|p| p.direction == 0),
		count(&|p| p.direction == 1),
	);
	let unlabelled = if kinds.is_none() { "\nWhich payments were Stability, Trade or Sync couldn't be looked up, so their types here are the plain Lightning ones." } else { "" };
	let none = HashMap::new();
	let lines: Vec<String> = payments.iter().map(|p| payment_line(p, kinds.unwrap_or(&none))).collect();
	format!("{summary}{unlabelled}\n{}", list_lines("payments", &lines, limit, Order::NewestFirst, more))
}

pub fn forwards_view(forwards: &[ForwardedPayment], limit: usize, more: bool) -> String {
	let msat = |m: Option<u64>| m.map(format_msat).unwrap_or_else(|| "unknown".to_string());
	let lines: Vec<String> = forwards
		.iter()
		.map(|f| {
			let mut parts = vec![
				utc(f.forwarded_at_timestamp),
				format!("in {} from {}", forward_channel(&f.prev_user_channel_id, &f.prev_channel_id), f.prev_node_id.as_deref().unwrap_or("unknown peer")),
				format!("out {} to {}", forward_channel(&f.next_user_channel_id, &f.next_channel_id), f.next_node_id.as_deref().unwrap_or("unknown peer")),
				format!("amount in {}", msat(f.inbound_amount_forwarded_msat)),
				format!("amount out {}", msat(f.outbound_amount_forwarded_msat)),
				match f.skimmed_fee_msat.filter(|s| *s > 0) {
					Some(skimmed) => format!("fee earned {} ({} of it skimmed as a JIT fee)", msat(f.total_fee_earned_msat), format_msat(skimmed)),
					None => format!("fee earned {}", msat(f.total_fee_earned_msat)),
				},
			];
			if f.claim_from_onchain_tx {
				parts.push("claimed on-chain".to_string());
			}
			parts.join("; ")
		})
		.collect();
	let known: Vec<u64> = forwards.iter().filter_map(|f| f.total_fee_earned_msat).collect();
	let fees = format_msat(known.iter().sum());
	let total = if known.len() == forwards.len() {
		format!("Fees earned across the {} forwards read: {fees}.", forwards.len())
	} else {
		format!("Fees earned: {fees} across {} of the {} forwards read; the other {} have no fee recorded.", known.len(), forwards.len(), forwards.len() - known.len())
	};
	format!("{}\n{total}\n{}", crate::ui::forwarded_payments::RECENT_WINDOW_NOTE, list_lines("forwarded payments", &lines, limit, Order::NewestFirst, more))
}

fn snapshot_text(snapshot: &sc_rest_client::sc_protos::stable::AccountingSnapshot) -> String {
	crate::ledger::snapshot_rows(snapshot).into_iter().map(|(label, value)| format!("{label} {value}")).collect::<Vec<_>>().join(", ")
}

fn event_line(e: &ChannelLedgerEvent) -> String {
	let mut parts = vec![
		utc((e.occurred_at_ms / 1000).max(0) as u64),
		crate::ledger::human_summary(e),
		format!("category {}", e.category),
		format!("status {}", e.status),
		format!("record {}", crate::ledger::completeness_label(&e.completeness)),
	];
	if let Some(amount) = crate::ledger::event_amount_msat(e) {
		parts.push(format!("amount {}", format_msat(amount)));
	}
	if let Some(after) = e.after.as_ref().map(snapshot_text).filter(|t| !t.is_empty()) {
		parts.push(format!("after: {after}"));
	}
	parts.join("; ")
}

fn overview_line(o: &ChannelLedgerOverview) -> String {
	let latest = o.latest_accounting.as_ref().map(snapshot_text).filter(|t| !t.is_empty()).map(|t| format!(": {t}")).unwrap_or_default();
	format!("Overview: {} events in all, {} match; {}{latest}", o.total_events, o.matching_events, crate::ledger::latest_state_caption(o))
}

pub fn history_view(resp: &ListChannelLedgerEventsResponse, limit: usize) -> String {
	let lines: Vec<String> = resp.events.iter().map(event_line).collect();
	let mut text = list_lines("events", &lines, limit, Order::OldestFirst, resp.next_cursor.is_some());
	if let Some(o) = &resp.overview {
		text.push('\n');
		text.push_str(&overview_line(o));
	}
	text
}

pub fn peers_view(peers: &[Peer], limit: usize) -> String {
	let lines: Vec<String> = peers
		.iter()
		.map(|p| {
			let connected = if p.is_connected { "connected now" } else { "not connected" };
			let kept = if p.is_persisted { "reconnects after restarts" } else { "not kept across restarts" };
			format!("node {}; {connected}; {kept}", p.node_id)
		})
		.collect();
	let connected = peers.iter().filter(|p| p.is_connected).count();
	format!(
		"{} peers: {connected} connected now, {} not connected.\nNetwork addresses are left out: for customer wallets they are home IP addresses.\n{}",
		peers.len(),
		peers.len() - connected,
		list_lines("peers", &lines, limit, Order::Any, false)
	)
}

pub fn settlements_view(settlements: &[SettlementPayment], limit: usize) -> String {
	let mut kinds: Vec<&str> = vec!["stability", "trade", "sync", "refund"];
	let mut others: Vec<&str> = settlements.iter().map(|s| s.kind.as_str()).filter(|k| !kinds.contains(k)).collect();
	others.sort_unstable();
	others.dedup();
	kinds.extend(others);
	let counts: Vec<String> = kinds.iter().map(|k| format!("{k} {}", settlements.iter().filter(|s| s.kind == *k).count())).collect();
	let lines: Vec<String> = settlements.iter().map(|s| format!("payment {}; kind {}", s.payment_id, s.kind)).collect();
	// The counts go last: an oldest-first cut keeps the end.
	format!("{}\n{} settlement records: {}.", list_lines("settlement records", &lines, limit, Order::OldestFirst, false), settlements.len(), counts.join(", "))
}

/// Audit lines compacted the way the Audit log page shows them, then redacted.
pub fn audit_view(text: &str) -> String {
	let compact: Vec<String> = text.lines().map(crate::ui::audit_log::format_audit_line).collect();
	redact_log(&compact.join("\n"))
}

fn revenue_item_line(item: &RevenueItem) -> String {
	use crate::ui::revenue::{category_label, refund_label};
	let mut parts = vec![
		format!("{}{}", utc(item.occurred_at.max(0) as u64), if item.approximate_time { " (approximate)" } else { "" }),
		category_label(&item.category).to_string(),
		format!("direction {}", item.direction),
		format!("amount {}", format_msat(item.amount_msat)),
	];
	for (label, value) in [("node", &item.node_id), ("user_channel_id", &item.user_channel_id), ("payment", &item.payment_id), ("txid", &item.txid)] {
		if !value.is_empty() {
			parts.push(format!("{label} {value}"));
		}
	}
	if item.trade_rejected {
		parts.push("on a rejected trade".to_string());
	}
	if let Some(refund) = refund_label(item) {
		parts.push(refund.to_string());
	}
	parts.join("; ")
}

/// Revenue in words, with the Revenue page's rules: stability is not revenue, an untracked fee makes spent a floor and net a ceiling.
pub fn revenue_view(resp: &GetRevenueResponse, days: i64, limit: usize) -> String {
	use crate::ui::revenue::{line, spent_untracked, totals, SNAPSHOT_OLD_SECS, SPENT};
	let (earned, spent, net) = totals(&resp.lines);
	let ceiling = spent_untracked(&resp.untracked);
	let (trade_n, trade) = line(&resp.lines, "trade_fee");
	let (rejected_n, _) = line(&resp.lines, "trade_fee_rejected");
	let (routing_n, routing) = line(&resp.lines, "routing_fee");
	let (_, jit) = line(&resp.lines, "jit_fee");
	let (got_n, got) = line(&resp.lines, "stability_in");
	let (paid_n, paid) = line(&resp.lines, "stability_out");
	let spent_parts: Vec<String> = SPENT
		.iter()
		.filter_map(|c| {
			if resp.untracked.iter().any(|u| u == c) {
				return Some(format!("{c} not tracked on this node"));
			}
			let (n, msat) = line(&resp.lines, c);
			(n > 0 || msat > 0).then(|| format!("{c} {} ({n})", format_msat(msat)))
		})
		.collect();
	let spent_line = if spent_parts.is_empty() { format!("Spent {}.", format_msat(spent)) } else { format!("Spent {}{}: {}.", if ceiling { "at least " } else { "" }, format_msat(spent), spent_parts.join(", ")) };
	let mut text = format!(
		"Revenue for the last {days} days, counted the way the Revenue page counts it:\n\
		Earned {}: trade fees {} over {trade_n} trades ({rejected_n} of them on rejected trades), routing fees {} over {routing_n} forwards, JIT fees {}.\n\
		{spent_line}\nNet {}{}{}.\n\
		Stability payments are not revenue: received {} ({got_n}), paid {} ({paid_n}).",
		format_msat(earned),
		format_msat(trade),
		format_msat(routing),
		format_msat(jit),
		if ceiling { "at most " } else { "" },
		if net < 0 { "-" } else { "" },
		format_msat(u64::try_from(net.unsigned_abs()).unwrap_or(u64::MAX)),
		format_msat(got),
		format_msat(paid),
	);
	if resp.snapshot_at > 0 {
		let old = crate::format::now_secs() as i64 - resp.snapshot_at > SNAPSHOT_OLD_SECS;
		let missing = if old { " The LSP hasn't updated them since, so newer movements are missing." } else { "" };
		text.push_str(&format!("\nTotals as of {}.{missing}", utc(resp.snapshot_at as u64)));
	}
	if resp.partial {
		text.push_str("\nTotals for this window miss older movements: the LSP keeps a year of routing fees, the newest 50,000 movements and a capped payment scan.");
	}
	let items: Vec<String> = resp.items.iter().map(revenue_item_line).collect();
	format!("{text}\n{}", list_lines("items", &items, limit, Order::NewestFirst, resp.next_cursor.is_some()))
}

#[cfg(test)]
mod tests {
	use super::*;
	use sc_rest_client::ldk_server_grpc::types::{
		lightning_balance, payment_kind::Kind, pending_sweep_balance, BestBlock, Bolt11, BroadcastAwaitingConfirmation, ClaimableOnChannelClose, LightningBalance, PaymentKind, PendingSweepBalance, Spontaneous,
	};
	use sc_rest_client::sc_protos::revenue::{RevenueItem, RevenueLine};
	use sc_rest_client::sc_protos::stable::{AccountingSnapshot, ChannelLedgerEvent, ChannelLedgerOverview, PeerLocation};

	const IP: &str = "203.0.113.9";
	const PREIMAGE: &str = "5a17c0de5a17c0de5a17c0de5a17c0de5a17c0de5a17c0de5a17c0de5a17c0de";
	const HASH: &str = "9f3b1c2d9f3b1c2d9f3b1c2d9f3b1c2d9f3b1c2d9f3b1c2d9f3b1c2d9f3b1c2d";

	#[test]
	fn logs_hide_ips_and_preimages() {
		let invoice = format!("lntbs10u1p{}", "qpzry9x8gf2tvdw0s3jn54khce6mua7l".repeat(4));
		let log = format!(
			"Connecting to peer: 02ab@{IP}:9735\npeer [2001:db8::1]:9735 gone, also {IP}.\nClaiming inbound HTLC with preimage {PREIMAGE}\npayment_secret: {PREIMAGE}\nPaymentPreimage({PREIMAGE}) and payment_preimage: Some({PREIMAGE})\naddr:{IP}:9735 mapped ::ffff:{IP} here, remote 2001:db8::7 port\nInvoice created: {invoice}\nHave preimage and want to fulfill HTLC with payment hash {HASH}\n[ldk_server::api::bolt11_receive:42] fee::cache ok\n[lightning::ln::channelmanager:123] ok payment_hash {HASH} v0.3.0 10:20:30 2026-12-14T10:20:30.123Z"
		);
		let out = redact_log(&log);
		assert!(!out.contains(IP) && !out.contains("2001:db8") && !out.contains(PREIMAGE) && !out.contains("lntbs10u1p"), "{out}");
		assert!(out.contains("02ab@[ip hidden]") && out.contains("also [ip hidden]."), "{out}");
		assert!(out.contains("addr:[ip hidden]") && out.contains("mapped [ip hidden] here") && out.contains("remote [ip hidden] port"), "{out}");
		assert!(out.contains("Invoice created: [invoice hidden]"), "{out}");
		assert!(out.contains(&format!("payment hash {HASH}")), "a labelled hash stays: {out}");
		assert!(out.contains("[ldk_server::api::bolt11_receive:42] fee::cache ok"), "{out}");
		assert!(out.ends_with(&format!("[lightning::ln::channelmanager:123] ok payment_hash {HASH} v0.3.0 10:20:30 2026-12-14T10:20:30.123Z")), "{out}");
		let audit = format!("{{\"ts\":\"2026-12-14T10:00:00Z\",\"event\":\"PEER_SEEN\",\"data\":{{\"addr\":\"{IP}:1\"}}}}");
		let out = audit_view(&audit);
		assert!(out.contains("PEER_SEEN") && !out.contains(IP) && !out.contains('{'), "audit lines are compacted like the page, then redacted: {out}");
	}

	#[test]
	fn nothing_private_shows_behind_an_escape_or_joined_text() {
		let invoice = format!("lntbs10u1p{}", "qpzry9x8gf2tvdw0s3jn54khce6mua7l".repeat(4));
		let private = [format!("{IP}:9735"), IP.to_string(), "[2001:db8::7]:9735".into(), "2001:db8::7".into(), PREIMAGE.into(), invoice.clone(), invoice.to_uppercase()];
		let shown = |out: &str, value: &str| out.contains(value.trim_start_matches('[').split(']').next().unwrap()) || out.contains(IP);
		for value in &private {
			// Escapes as Rust and JSON write them, one inside the other too.
			for before in ["\\n", "\\t", "\\r\\n", "\\\\n", "\\0", "\\b", "\\f", "\\u000b", "\\u{b}", "\\u{202e}", "\\x0b", "\\\"", "\\"] {
				let out = redact_log(&format!("error=\"failed{before}{value}{before}then\""));
				assert!(!shown(&out, value), "{before} {value}: {out}");
				assert!(out.starts_with(&format!("error=\"failed{before}")) && out.ends_with(&format!("{before}then\"")), "the text around it stays: {out}");
			}
			// A value as the daemon logs it, at the top and nested.
			for space in ["\n", "\t", "\r\n", "\u{b}", "\u{2028}"] {
				let text = format!("failed{space}{value}");
				let out = audit_view(&serde_json::json!({"ts": "2026-12-14T10:00:00Z", "event": "X", "data": {"error": text, "nested": {"deep": [text]}}}).to_string());
				assert!(out.contains("failed") && !shown(&out, value), "{space:?} {value}: {out}");
			}
		}
		for joined in [format!("9735:{IP}"), format!("10:00:01:{IP}:9735"), format!("ip{IP}"), format!("ip_{IP}:9735,"), format!("x.{IP}"), format!("{IP}:{IP}"), format!("bolt11{invoice}"), format!("to_{invoice}")] {
			let out = redact_log(&joined);
			assert!(!out.contains(IP) && !out.contains("qpzry9x8"), "{joined}: {out}");
		}
		assert_eq!(redact_log(&format!("9735:{IP}:9735, ok")), "9735:[ip hidden], ok");
		for kept in ["10:20:30 v0.3.0 1.2.3.4.5 12.50 0.7.0-rc3 256.1.1.1", "C:\\new\\table\\u12 \\u{zz} \\x 100\\", "lnbc1short lno1offer lightning::ln::c1 fee::cache\\u", "caf\u{e9} \u{1f642}\\u{1f642}\\n\u{e9}"] {
			assert_eq!(redact_log(kept), kept);
		}
	}

	#[test]
	fn unlabelled_secrets_and_byte_addresses_are_hidden() {
		let node = format!("02{}", "ab".repeat(32));
		let trace = [
			format!("[lightning::ln::channelmanager:3580] Handling event PaymentClaimed {{ receiver_node_id: Some({node}), payment_hash: {HASH}, onion_fields: Some(RecipientOnionFields {{ payment_secret: None, payment_metadata: None, custom_tlvs: [] }}), amount_msat: 1000, purpose: SpontaneousPayment({PREIMAGE}) }}"),
			"[lightning::ln::peer_handler:1718] Enqueueing message Init(Init { features: [0, 8], networks: None, remote_network_address: Some(TcpIpV4 { addr: [203, 0, 113, 9], port: 49576 }) })".to_string(),
			"remote_network_address: Some(TcpIpV6 { addr: [32, 1, 13, 184, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1], port: 9735 })".to_string(),
			format!("claimed {PREIMAGE} and PaymentSecret({:?})", [7u8; 32]),
		];
		let out = redact_log(&trace.join("\n"));
		assert!(!out.contains(PREIMAGE) && !out.contains("203, 0, 113, 9") && !out.contains("32, 1, 13, 184") && !out.contains("7, 7, 7, 7"), "{out}");
		for kept in [format!("payment_hash: {HASH}"), format!("receiver_node_id: Some({node})"), "[lightning::ln::peer_handler:1718]".into(), "port: 49576".into(), "features: [0, 8]".into(), "amount_msat: 1000".into()] {
			assert!(out.contains(&kept), "{kept} in {out}");
		}
		let ids = format!("payment_id={HASH} txid {HASH} ChannelId({HASH}) block_hash: {HASH} id {HASH}");
		assert_eq!(redact_log(&ids), ids, "labelled ids stay");
	}

	#[test]
	fn every_secret_after_the_word_is_hidden() {
		let other = "77".repeat(32);
		for line in [
			format!("preimage: 0x{PREIMAGE}"),
			format!("secret key: {PREIMAGE}"),
			format!("payment_preimage: Some(PaymentPreimage({PREIMAGE}))"),
			format!("PaymentSecret is {PREIMAGE}"),
			format!("preimage {other}, then {PREIMAGE}"),
		] {
			let out = redact_log(&line);
			assert!(!out.contains(PREIMAGE) && !out.contains(&other), "{out}");
		}
		let out = redact_log(&format!("preimage {PREIMAGE} for payment_hash: Some(PaymentHash({HASH})) via channel {other}, txid {other}"));
		assert!(!out.contains(PREIMAGE) && out.contains(HASH) && out.matches(&other).count() == 2, "{out}");
	}

	#[test]
	fn price_zero_means_no_trusted_price() {
		assert_eq!(price_view(97_123.45), "BTC/USD price the LSP uses now: $97,123.45.");
		for paused in [0.0, -1.0, f64::NAN] {
			let text = price_view(paused);
			assert!(text.contains("no trusted BTC/USD price") && !text.contains('$'), "{text}");
		}
	}

	#[test]
	fn node_info_names_its_fields() {
		let now = 1_797_000_000;
		let node = GetNodeInfoResponse {
			node_id: "02aa11".into(),
			current_best_block: Some(BestBlock { block_hash: "00000000beef".into(), height: 2_001_234 }),
			latest_lightning_wallet_sync_timestamp: Some(now - 120),
			network: 3,
			node_alias: Some("sc-lsp".into()),
			version: "0.1.0".into(),
			listening_addresses: vec!["0.0.0.0:9735".into()],
			node_uris: vec![format!("02aa11@{IP}:9735")],
			..Default::default()
		};
		let text = node_view(&node, now);
		for want in ["Node id: 02aa11", "Alias: sc-lsp", "Network: signet", "Best block: height 2001234", "Lightning wallet last synced: 2026-", "(2 minutes ago)", "On-chain wallet last synced: never"] {
			assert!(text.contains(want), "{want} in {text}");
		}
		assert!(!text.contains(IP) && !text.contains("0.0.0.0"), "{text}");
	}

	#[test]
	fn balances_use_the_page_labels() {
		let balances = GetBalancesResponse {
			total_onchain_balance_sats: 1_500_000,
			spendable_onchain_balance_sats: 1_200_000,
			total_anchor_channels_reserve_sats: 25_000,
			total_lightning_balance_sats: 800_000,
			pending_balances_from_channel_closures: vec![PendingSweepBalance {
				balance_type: Some(pending_sweep_balance::BalanceType::BroadcastAwaitingConfirmation(BroadcastAwaitingConfirmation {
					channel_id: Some(HASH.into()),
					latest_broadcast_height: 2_001_200,
					latest_spending_txid: PREIMAGE.into(),
					amount_satoshis: 12_000,
				})),
			}],
			lightning_balances: vec![LightningBalance {
				balance_type: Some(lightning_balance::BalanceType::ClaimableOnChannelClose(ClaimableOnChannelClose {
					channel_id: "c1chan77".into(),
					amount_satoshis: 800_000,
					..Default::default()
				})),
			}],
			..Default::default()
		};
		let text = balances_view(&balances);
		for want in ["On-chain spendable: 1,200,000 sats", "Anchor reserve: 25,000 sats", "Lightning total: 800,000 sats", "not the same as what can be sent", "Claimable on channel close", "channel c1chan77", &format!("channel {HASH}"), &format!("txid {PREIMAGE}"), "12,000 sats"] {
			assert!(text.contains(want), "{want} in {text}");
		}
	}

	#[test]
	fn channels_show_state_and_liquidity() {
		let channel = Channel {
			channel_id: "chan-aaa".into(),
			user_channel_id: "1111".into(),
			counterparty_node_id: "03bb22".into(),
			channel_value_sats: 2_000_000,
			outbound_capacity_msat: 1_500_000_000,
			inbound_capacity_msat: 480_000_000,
			is_outbound: true,
			is_channel_ready: true,
			is_usable: false,
			..Default::default()
		};
		let text = channels_view(&[channel], 50);
		for want in ["channel_id chan-aaa", "peer 03bb22", "state Inactive", "capacity 2,000,000 sats", "can send 1,500,000 sats", "can receive 480,000 sats", "opened by us", "1 channels: 0 Active, 1 Inactive"] {
			assert!(text.contains(want), "{want} in {text}");
		}
	}

	fn hex_id(prefix: &str, i: usize) -> String {
		format!("{prefix}{i:0>62}")
	}

	#[test]
	fn fifty_forwards_fit_in_one_result() {
		let forwards: Vec<ForwardedPayment> = (0..50)
			.map(|i| ForwardedPayment {
				id: hex_id("fd", i),
				prev_channel_id: hex_id("ci", i),
				next_channel_id: hex_id("co", i),
				prev_node_id: Some(hex_id("0305", i)),
				next_node_id: Some(hex_id("0306", i)),
				inbound_amount_forwarded_msat: Some(1_234_567_890),
				prev_user_channel_id: Some(format!("{}{i:0>3}", &"160934218745018292848203994412883450471"[..36])),
				next_user_channel_id: Some(format!("{}{i:0>3}", &"174054388214499302848292810547812439061"[..36])),
				outbound_amount_forwarded_msat: Some(1_234_000_000),
				total_fee_earned_msat: Some(567_890),
				skimmed_fee_msat: Some(12_345),
				forwarded_at_timestamp: 1_797_000_000,
				..Default::default()
			})
			.collect();
		let text = crate::tools::cap(forwards_view(&forwards, 50, true), Order::NewestFirst);
		assert!(!text.contains("[Cut") && text.contains(&format!("{}049", &"160934218745018292848203994412883450471"[..36])), "{}", text.len());
	}

	#[test]
	fn printed_ids_are_the_ones_other_tools_take() {
		const UID: &str = "160934218745018292848203994412883450471";
		let channel = Channel { channel_id: hex_id("ch", 1), user_channel_id: UID.into(), counterparty_node_id: hex_id("0302", 1), ..Default::default() };
		let channels = channels_view(&[channel], 50);
		assert!(channels.contains(&format!("user_channel_id {UID};")) && channels.contains("channel_history takes the user_channel_id"), "{channels}");
		let mut stable_channel = stable(&hex_id("ab", 1), 100.0, 100_000, 100_000.0);
		stable_channel.user_channel_id = UID.into();
		assert!(stable_view(&[stable_channel], 50).contains(&format!("user_channel_id {UID};")));
		let payment = Payment { payment_id: HASH.into(), status: 1, direction: 1, ..Default::default() };
		let record = SettlementPayment { payment_id: HASH.into(), kind: "stability".into() };
		assert!(payments_view(&[payment], Some(&HashMap::new()), 50, false).contains(&format!("id {HASH};")));
		assert!(settlements_view(&[record], 50).contains(&format!("payment {HASH};")));
		let identifier = crate::tools::TOOLS.iter().find(|t| t.name == "channel_history").unwrap().params[0].description;
		assert!(identifier.starts_with("The channel's user_channel_id, as channels and stable_channels print it"), "{identifier}");
	}

	#[test]
	fn fifty_channels_fit_in_one_result() {
		let channels: Vec<Channel> = (0..50)
			.map(|i| Channel { channel_id: hex_id("ch", i), user_channel_id: format!("{}{i:0>3}", &"160934218745018292848203994412883450471"[..36]), counterparty_node_id: hex_id("0302", i), channel_value_sats: 2_000_000, outbound_capacity_msat: 1_234_567_000, inbound_capacity_msat: 765_432_000, is_channel_ready: true, is_usable: true, short_channel_id: Some(2_001_234 << 40), ..Default::default() })
			.collect();
		let text = crate::tools::cap(channels_view(&channels, 50), Order::Any);
		assert!(!text.contains("[Cut") && text.contains(&hex_id("ch", 49)) && text.contains("50 channels: 50 Active"), "{}", text.len());
	}

	fn stable(channel_id: &str, expected_usd: f64, backing_sats: u64, price: f64) -> StableChannelInfo {
		StableChannelInfo {
			channel_id: channel_id.into(),
			user_channel_id: format!("u-{channel_id}"),
			counterparty: format!("03{channel_id}"),
			expected_usd,
			expected_msats: backing_sats * 1000,
			latest_price: price,
			recent_locations: vec![PeerLocation { ip: IP.into(), country_name: "Elbonia".into(), ..Default::default() }],
			..Default::default()
		}
	}

	fn line_of<'a>(text: &'a str, id: &str) -> &'a str {
		text.lines().find(|l| l.contains(&format!("channel_id {id};"))).unwrap_or_else(|| panic!("{id} in {text}"))
	}

	#[test]
	fn below_par_comes_from_the_drift_rule() {
		let channels = [stable("below", 100.0, 99_000, 100_000.0), stable("par", 100.0, 100_000, 100_000.0), stable("btconly", 0.0, 0, 100_000.0)];
		let text = stable_view(&channels, 50);
		let below = line_of(&text, "below");
		for want in ["target $100.00", "backing 99,000 sats", "value $99.00", "below target", "the LSP sends about 1,000 sats"] {
			assert!(below.contains(want), "{want} in {below}");
		}
		assert!(text.contains("2 stable channels with a USD target ($200.00 in all): 1 below and 0 above target past the threshold, 1 at par, 0 with drift unknown"), "{text}");
		assert!(line_of(&text, "par").contains("at par"), "{text}");
		assert!(text.contains("without a USD target") && text.contains("btconly"), "{text}");
		assert!(!text.contains(IP) && !text.contains("Elbonia"), "{text}");
	}

	#[test]
	fn books_that_disagree_or_go_unchecked_are_told_and_come_first() {
		let now_ms = crate::format::now_secs() as i64 * 1000;
		let books = |id: &str, target: f64, state: &str, gap: u64, kind: Option<&str>, checked_ms_ago: i64| StableChannelInfo {
			books_state: Some(state.into()),
			books_gap_sats: Some(gap),
			books_gap_kind: kind.map(str::to_string),
			books_gap_since_ms: (gap > 0).then_some(1_797_000_000_000),
			books_checked_at_ms: Some(now_ms - checked_ms_ago),
			..stable(id, target, if target > 0.0 { 100_000 } else { 0 }, 100_000.0)
		};
		let old = 45 * 60 * 1000;
		let channels = [books("fine", 100.0, "ok", 0, None, 0), books("old", 100.0, "ok", 0, None, old), books("less", 100.0, "paused", 60_000, Some("balance"), 0), books("new", 100.0, "watching", 500, None, 0), books("plain", 0.0, "paused", 7_000, Some("surplus"), 0)];
		let text = stable_view(&channels, 50);
		assert!(line_of(&text, "less").contains("books disagree since 2026-") && line_of(&text, "less").contains("UTC: the user holds 60,000 sats less than the books"), "{text}");
		assert!(line_of(&text, "new").contains("books being checked, 500 sats apart"), "{text}");
		assert!(line_of(&text, "old").contains("books not checked since "), "{text}");
		assert!(!line_of(&text, "fine").contains("books"), "{text}");
		assert!(text.contains("plain (books disagree since ") && text.contains("the user holds 7,000 sats more than the books)"), "{text}");
		assert!(text.contains("The LSP's books disagree with the live balance on 2 of all 5 channels, 1 more are being checked and 1 went unchecked lately."), "{text}");
		assert!(text.lines().find(|l| l.starts_with("channel_id ")).unwrap().contains("channel_id less;"), "a cut never drops it: {text}");
		let without = stable_view(&[stable("none", 100.0, 100_000, 100_000.0)], 50);
		assert!(!without.contains("books disagree") && !without.contains("The LSP's books"), "an LSP that sends no books says nothing of them: {without}");
	}

	#[test]
	fn a_loss_and_part_of_a_sat_read_right() {
		let line = |category: &str, total_msat| RevenueLine { category: category.into(), count: 1, total_msat, ..Default::default() };
		let text = revenue_view(&GetRevenueResponse { lines: vec![line("routing_fee", 1_213), line("close_fee", 2_500_000)], ..Default::default() }, 7, 50);
		assert!(text.contains("Earned 1.213 sats:") && text.contains("Net -2,498.787 sats.") && !text.contains("msat"), "{text}");
	}

	#[test]
	fn revenue_says_how_old_its_totals_are() {
		let now = crate::format::now_secs() as i64;
		let at = |snapshot_at: i64| revenue_view(&GetRevenueResponse { snapshot_at, ..Default::default() }, 7, 50);
		let fresh = at(now - 60);
		assert!(fresh.contains(&format!("Totals as of {}.", utc(now as u64 - 60))) && !fresh.contains("missing"), "{fresh}");
		assert!(at(now - 7200).contains("The LSP hasn't updated them since, so newer movements are missing."));
		assert!(!at(0).contains("as of"), "an unknown time isn't 1970");
	}

	#[test]
	fn no_trusted_price_means_no_drift() {
		let text = stable_view(&[stable("paused", 100.0, 99_000, 0.0)], 50);
		assert!(line_of(&text, "paused").contains("drift unknown") && !text.contains("value $") && !text.contains("$0.00"), "{text}");
	}

	#[test]
	fn a_drift_that_rounds_to_zero_has_no_sign() {
		let text = stable_view(&[stable("even", 100.0, 99_999, 100_000.0)], 50);
		let even = line_of(&text, "even");
		assert!(even.contains("drift $0.00 (0.00%)") && even.contains("at par") && !even.contains("below target"), "{even}");
	}

	#[test]
	fn fifty_stable_channels_fit_worst_first() {
		let mut channels: Vec<StableChannelInfo> = (0..48).map(|i| stable(&hex_id("ab", i), 100.0, 100_000, 100_000.0)).collect();
		channels.insert(20, stable(&hex_id("cd", 1), 100.0, 90_000, 100_000.0));
		channels.push(stable(&hex_id("ef", 2), 100.0, 101_000, 100_000.0));
		for (i, c) in channels.iter_mut().enumerate() {
			c.counterparty = hex_id("0303", i);
			c.user_channel_id = format!("{}{i:0>3}", &"160934218745018292848203994412883450471"[..36]);
		}
		let text = crate::tools::cap(stable_view(&channels, 500), Order::Any);
		assert!(!text.contains("[Cut"), "fits: {} bytes", text.len());
		let first = text.lines().find(|l| l.starts_with("channel_id ")).unwrap();
		assert!(first.contains(&hex_id("cd", 1)), "the furthest from target comes first: {first}");
		assert!(text.contains("1 below and 1 above target past the threshold, 48 at par"), "{text}");
	}

	#[test]
	fn payments_use_the_page_labels_and_hide_secrets() {
		let kind = |k| Some(PaymentKind { kind: Some(k) });
		let payments = vec![
			Payment {
				payment_id: "pay-bolt11".into(),
				kind: kind(Kind::Bolt11(Bolt11 { hash: HASH.into(), preimage: Some(PREIMAGE.into()), secret: Some(vec![7u8; 32].into()), ..Default::default() })),
				amount_msat: Some(5_000_000),
				fee_paid_msat: Some(1_000),
				direction: 1,
				status: 1,
				latest_update_timestamp: 1_797_000_000,
			},
			Payment { payment_id: "pay-sync".into(), kind: kind(Kind::Spontaneous(Spontaneous { hash: "11".repeat(32), preimage: Some(PREIMAGE.into()), ..Default::default() })), amount_msat: Some(1), direction: 1, status: 2, ..Default::default() },
			Payment { payment_id: "pay-stab".into(), kind: kind(Kind::Spontaneous(Spontaneous { hash: "22".repeat(32), preimage: None, ..Default::default() })), amount_msat: Some(2_000_000), direction: 1, status: 1, ..Default::default() },
		];
		let kinds = HashMap::from([("pay-stab".to_string(), SettlementKind::Stability)]);
		assert!(payments_view(&payments, None, 50, false).contains("couldn't be looked up"));
		let text = payments_view(&payments, Some(&kinds), 50, false);
		assert!(!text.contains("couldn't be looked up"));
		let line = |id: &str| text.lines().find(|l| l.contains(&format!("id {id};"))).unwrap_or_else(|| panic!("{id} in {text}")).to_string();
		for want in ["type BOLT11", "direction Outbound", "status Succeeded", "amount 5,000 sats", "fee paid 1 sats", "payment hash 9f3b", "2026-"] {
			assert!(line("pay-bolt11").contains(want), "{want} in {}", line("pay-bolt11"));
		}
		assert!(line("pay-sync").contains("protocol message"), "{}", line("pay-sync"));
		assert!(text.contains("Read 3 payments: 2 succeeded, 0 pending, 0 failed, 1 failed protocol message; 0 inbound, 3 outbound."), "{text}");
		assert!(line("pay-stab").contains("type Stability"), "{}", line("pay-stab"));
		assert!(!text.contains(PREIMAGE) && !text.contains("secret"), "{text}");
	}

	#[test]
	fn forwards_say_how_long_ldk_keeps_them() {
		let forward = ForwardedPayment {
			id: "fwd-1".into(),
			prev_channel_id: "chan-in".into(),
			next_channel_id: "chan-out".into(),
			prev_node_id: Some("03in".into()),
			next_node_id: Some("03out".into()),
			inbound_amount_forwarded_msat: Some(10_001_000),
			outbound_amount_forwarded_msat: Some(10_000_000),
			total_fee_earned_msat: Some(1_000),
			skimmed_fee_msat: Some(400),
			forwarded_at_timestamp: 1_797_000_000,
			..Default::default()
		};
		let text = forwards_view(&[forward.clone()], 50, true);
		for want in ["in channel_id chan-in from 03in", "out channel_id chan-out to 03out", "fee earned 1 sats", "1 or more", "about two hours", "Fees earned across the 1 forwards read: 1 sats."] {
			assert!(text.contains(want), "{want} in {text}");
		}
		assert!(text.find("about two hours") < text.find("in channel"), "the note comes first, so a cut never drops it: {text}");
		let linked = ForwardedPayment { prev_user_channel_id: Some("160934218745018292848203994412883450471".into()), next_user_channel_id: Some("42".into()), total_fee_earned_msat: None, ..forward.clone() };
		let text = forwards_view(&[linked, forward.clone()], 50, false);
		assert!(text.contains("in user_channel_id 160934218745018292848203994412883450471 from 03in; out user_channel_id 42 to 03out"), "{text}");
		assert!(text.contains("Fees earned: 1 sats across 1 of the 2 forwards read; the other 1 have no fee recorded."), "{text}");
		assert!(text.contains("fee earned 1 sats (0.400 sats of it skimmed as a JIT fee)") && !text.contains("JIT fee skimmed"), "{text}");
	}

	#[test]
	fn history_reads_like_the_timeline() {
		let event = |id: i64, event_type: &str, after: Option<AccountingSnapshot>| ChannelLedgerEvent {
			id,
			event_type: event_type.into(),
			category: "stable".into(),
			status: "completed".into(),
			completeness: "observed".into(),
			occurred_at_ms: 1_797_000_000_000 + id,
			after,
			detail_json: format!("{{\"peer_ip\":\"{IP}\"}}"),
			..Default::default()
		};
		let snapshot = AccountingSnapshot { expected_usd: Some(50.0), backing_sats: Some(50_000), native_sats: Some(10_000), btc_price: Some(100_000.0), ..Default::default() };
		let resp = ListChannelLedgerEventsResponse {
			events: vec![event(1, "CHANNEL_READY_TRACKED", None), event(2, "TRADE_APPLIED", Some(snapshot))],
			next_cursor: Some("older".into()),
			overview: Some(ChannelLedgerOverview { total_events: 40, matching_events: 40, latest_accounting_source: "channels".into(), ..Default::default() }),
		};
		let text = history_view(&resp, 50);
		for want in ["2 or more events", "Channel ready", "Stable target changed", "Stable target $50.00", "Overview: 40 events"] {
			assert!(text.contains(want), "{want} in {text}");
		}
		assert!(text.find("Channel ready") < text.find("Stable target changed") && text.rfind("Overview") > text.find("Stable target changed"), "oldest first, overview last: {text}");
		assert!(!text.contains(IP) && !text.contains("peer_ip"), "raw details stay home: {text}");
	}

	#[test]
	fn settlement_records_count_each_kind() {
		let record = |id: &str, kind: &str| SettlementPayment { payment_id: id.into(), kind: kind.into() };
		let records = [record("p1", "sync"), record("p2", "stability"), record("p3", "sync"), record("p4", "trade"), record("p5", "refund"), record("p6", "sync"), record("p7", "stability")];
		let text = settlements_view(&records, 2);
		assert!(text.ends_with("payment p7; kind stability\n7 settlement records: stability 2, trade 1, sync 3, refund 1."), "{text}");
		assert!(text.contains("Showing the newest 2 of 7 settlement records, oldest first:\npayment p6; kind sync"), "{text}");
		let many: Vec<SettlementPayment> = (0..500).map(|i| record(&hex_id("aa", i), "trade")).collect();
		let cut = crate::tools::cap(settlements_view(&many, 500), Order::OldestFirst);
		assert!(cut.contains("[Cut") && cut.contains("500 settlement records: stability 0, trade 500"), "the counts survive a cut");
	}

	#[test]
	fn peers_never_show_addresses() {
		let peers = [Peer { node_id: "03peer".into(), address: format!("{IP}:49576"), is_connected: true, is_persisted: false }];
		let text = peers_view(&peers, 50);
		assert!(text.contains("03peer") && text.contains("connected now") && !text.contains(IP), "{text}");
		let many: Vec<Peer> = (0..500).map(|i| Peer { node_id: hex_id("0304", i), is_connected: i % 5 == 0, ..Default::default() }).collect();
		let cut = crate::tools::cap(peers_view(&many, 500), Order::Any);
		assert!(cut.starts_with("500 peers: 100 connected now, 400 not connected."), "{}", &cut[..200]);
	}

	#[test]
	fn revenue_reads_like_the_revenue_page() {
		let line = |category: &str, count, total_msat| RevenueLine { category: category.into(), count, total_msat, ..Default::default() };
		let item = RevenueItem { occurred_at: 1_797_000_000, category: "trade_fee".into(), direction: "in".into(), amount_msat: 40_000, node_id: "03cust".into(), payment_id: "pay-x".into(), trade_rejected: true, ..Default::default() };
		let resp = GetRevenueResponse {
			lines: vec![line("trade_fee", 4, 40_000), line("trade_fee_rejected", 1, 10_000), line("routing_fee", 3, 3_000), line("stability_in", 2, 900_000), line("stability_out", 1, 500_000), line("close_fee", 1, 2_000)],
			partial: true,
			untracked: vec!["onchain_fee".into()],
			items: vec![item],
			next_cursor: Some("older".into()),
			..Default::default()
		};
		let text = revenue_view(&resp, 7, 50);
		assert!(text.contains("Earned 43 sats: trade fees 40 sats over 4 trades (1 of them on rejected trades), routing fees 3 sats over 3 forwards, JIT fees 0 sats."), "{text}");
		assert!(text.contains("Spent at least 2 sats: close_fee 2 sats (1), onchain_fee not tracked on this node."), "{text}");
		assert!(text.contains("Net at most 41 sats."), "{text}");
		assert!(text.contains("Stability payments are not revenue: received 900 sats (2), paid 500 sats (1)."), "{text}");
		assert!(text.contains("Totals for this window miss older movements"), "{text}");
		assert!(text.contains("Showing the newest 1 of 1 or more items:"), "{text}");
		assert!(text.contains("on a rejected trade") && text.contains("pay-x") && !text.contains("RevenueItem"), "{text}");
		let tracked = GetRevenueResponse { lines: vec![line("trade_fee", 1, 1_000)], ..Default::default() };
		let text = revenue_view(&tracked, 7, 50);
		assert!(text.contains("Spent 0 sats.") && text.contains("Net 1 sats.") && !text.contains("miss older"), "{text}");
	}

	#[test]
	fn no_tool_output_uses_debug_dumps() {
		for (file, source) in [("tool_views.rs", include_str!("tool_views.rs")), ("tools.rs", include_str!("tools.rs"))] {
			let code = &source[..source.find("#[cfg(test)]").unwrap()];
			assert!(!code.contains(":?}") && !code.contains(":#?}"), "{file} prints a Debug dump");
		}
	}
}
