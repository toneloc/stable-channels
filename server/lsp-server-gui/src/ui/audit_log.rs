use dioxus::prelude::*;

use crate::actions;
use crate::format::{is_unsafe_to_show, one_line};
use sc_rest_client::sc_protos::stable::AUDIT_LOG_PATH;

use crate::state::{permission_for, AppCtx, Op};
use crate::ui::log_view::{LogKind, LogView};
use crate::ui::widgets::{Empty, Icon, NoAccess, Spinner, TextInput};

/// Render one audit JSON line (`{ts,event,data}`) as a compact single line, whatever its values hold. Non-JSON returns as it is, on one line.
pub fn format_audit_line(line: &str) -> String {
	let v: serde_json::Value = match serde_json::from_str(line) {
		Ok(v) => v,
		Err(_) => return one_line(line).into_owned(),
	};
	let ts = v.get("ts").and_then(|t| t.as_str()).unwrap_or("");
	let event = v.get("event").and_then(|e| e.as_str()).unwrap_or("?");
	let data = v.get("data");

	let mut kv: Vec<String> = Vec::new();
	if let Some(obj) = data.and_then(|d| d.as_object()) {
		for (k, val) in obj {
			kv.push(format!("{}={}", k, compact_val(val)));
		}
	}
	kv.sort();

	let force = event == "CHANNEL_CLOSED"
		&& data
			.and_then(|d| d.get("reason_kind"))
			.and_then(|k| k.as_str())
			.map(|k| k.contains("FORCE_CLOSED"))
			.unwrap_or(false);
	let marker = if force { "⚠ " } else { "" };

	let formatted = if kv.is_empty() {
		format!("{}  {}{}", ts, marker, event)
	} else {
		format!("{}  {}{}  {}", ts, marker, event, kv.join(" "))
	};
	one_line(&formatted).into_owned()
}

/// A value as one field of the line: a string that is not a plain word goes in quotes with its own quotes and backslashes escaped, so it cannot pass as another field.
fn compact_val(v: &serde_json::Value) -> String {
	match v {
		serde_json::Value::String(s) if is_plain_word(s) => s.clone(),
		serde_json::Value::String(s) => format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\"")),
		serde_json::Value::Null => "null".to_string(),
		other => other.to_string(),
	}
}

/// Whether a string reads as one word that needs no quotes: not empty, with no space, quote, equals sign, backslash or character shown as an escape.
fn is_plain_word(s: &str) -> bool {
	!s.is_empty() && !s.contains(|c: char| c.is_whitespace() || matches!(c, '"' | '=' | '\\') || is_unsafe_to_show(c))
}

/// "Lines:" field plus Refresh, shared by both log tabs.
#[component]
pub fn LogToolbar(lines: String, loading: bool, oninput: EventHandler<String>, onrefresh: EventHandler<MouseEvent>) -> Element {
	// A bigger number in the box gets this many lines, so the label says where the limit is.
	let max = crate::format::format_sats(u64::from(actions::MAX_LOG_LINES));
	rsx! {
		div { class: "row",
			span { class: "field-label", "Lines (max {max})" }
			div { style: "width: 90px;", TextInput { value: lines, small: true, oninput: move |v| oninput.call(v) } }
			button { class: "btn sm", disabled: loading, onclick: move |e| onrefresh.call(e),
				if loading { Spinner {} } else { Icon { name: "refresh", size: 14 } }
				"Refresh"
			}
		}
	}
}

#[component]
pub fn AuditLog() -> Element {
	let ctx = use_context::<AppCtx>();
	if !ctx.can(AUDIT_LOG_PATH) {
		return rsx! { div { class: "card", NoAccess { permission: permission_for(AUDIT_LOG_PATH) } } };
	}
	let mut forms = ctx.forms;
	let lines = forms.read().audit_log.max_lines.clone();
	let loading = ctx.busy(Op::AuditLog);
	let log = ctx.data.read().audit_log.as_ref().map(|r| r.content.clone());
	rsx! {
		div { class: "card stack", style: "gap: 14px;",
			LogToolbar { lines, loading, oninput: move |v| forms.write().audit_log.max_lines = v, onrefresh: move |_| actions::fetch_audit_log(ctx) }
			match log {
				Some(content) if content.is_empty() => rsx! { Empty { icon: "file", title: "No audit events yet" } },
				Some(content) => {
					let formatted = content.lines().map(format_audit_line).collect::<Vec<_>>().join("\n");
					rsx! { LogView { kind: LogKind::Audit, text: formatted } }
				},
				None => rsx! { Empty { icon: "file", title: "No audit log loaded", hint: "Click Refresh to load" } },
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn force_close_line_has_marker_and_fields() {
		let line = r#"{"ts":"2026-06-29T14:12:48Z","event":"CHANNEL_CLOSED","data":{"channel_id":"5a9c","closure_initiator":"REMOTE","reason_kind":"COUNTERPARTY_FORCE_CLOSED"}}"#;
		let out = format_audit_line(line);
		assert!(out.contains("⚠"));
		assert!(out.contains("CHANNEL_CLOSED"));
		assert!(out.contains("closure_initiator=REMOTE"));
		assert!(out.contains("reason_kind=COUNTERPARTY_FORCE_CLOSED"));
	}

	#[test]
	fn plain_event_has_no_marker() {
		let line = r#"{"ts":"t","event":"TRADE_APPLIED","data":{"expected_usd":44.38}}"#;
		let out = format_audit_line(line);
		assert!(out.contains("TRADE_APPLIED"));
		assert!(out.contains("expected_usd=44.38"));
		assert!(!out.contains("⚠"));
	}

	#[test]
	fn the_lines_box_says_the_most_lines_a_log_returns() {
		fn toolbar() -> Element {
			rsx! { LogToolbar { lines: "250000", loading: false, oninput: |_| {}, onrefresh: |_| {} } }
		}
		let mut dom = VirtualDom::new(toolbar);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("Lines (max 10,000)"), "{html}");
	}

	#[test]
	fn non_json_passes_through() {
		assert_eq!(format_audit_line("not json at all"), "not json at all");
		assert_eq!(format_audit_line("not json\rat all\u{2028}"), "not json\\rat all\\u{2028}");
	}

	/// A record whose `user_channel_id` holds what would read as a second record.
	const FORGED: &str = "2026-10-19T10:00:01Z  PAYMENT_SETTLED  amount_msat=1000000000 direction=inbound payment_id=forged";

	fn record_with(value: &str) -> String {
		serde_json::json!({ "ts": "2026-10-19T10:00:00Z", "event": "TRADE_INVALID_AMOUNT", "data": { "expected_usd": -1.0, "user_channel_id": value } }).to_string()
	}

	#[test]
	fn a_value_with_a_line_break_stays_inside_its_own_record() {
		for line_break in ["\n", "\r", "\r\n", "\u{85}", "\u{2028}", "\u{2029}", "\u{b}", "\u{c}"] {
			let out = format_audit_line(&record_with(&format!("attacker{line_break}{FORGED}")));
			assert!(out.starts_with("2026-10-19T10:00:00Z  TRADE_INVALID_AMOUNT  expected_usd=-1.0 user_channel_id=\"attacker\\"), "{out}");
			assert!(out.ends_with("payment_id=forged\""), "the whole value sits in one pair of quotes: {out}");
			assert!(!out.contains(|c: char| is_unsafe_to_show(c)), "{out:?}");
		}
		assert_eq!(format_audit_line(&record_with("a\nb")), "2026-10-19T10:00:00Z  TRADE_INVALID_AMOUNT  expected_usd=-1.0 user_channel_id=\"a\\nb\"");
	}

	#[test]
	fn a_value_cannot_pass_as_another_field() {
		let field = |value: &str| format_audit_line(&record_with(value)).rsplit_once("user_channel_id=").unwrap().1.to_string();
		assert_eq!(field("42"), "42", "a plain word stays as it is");
		assert_eq!(field("x status=ok"), "\"x status=ok\"");
		for space in ['\u{a0}', '\u{2003}', '\u{3000}'] {
			assert_eq!(field(&format!("x{space}status")), format!("\"x{space}status\""), "any kind of space counts");
		}
		assert_eq!(field("\"x"), "\"\\\"x\"", "a quote alone is enough");
		assert_eq!(field("a=b"), "\"a=b\"");
		assert_eq!(field(""), "\"\"");
		// Its own quotes and backslashes are escaped, so the quotes around it close once.
		assert_eq!(field("x\" status=\"ok"), "\"x\\\" status=\\\"ok\"");
		assert_eq!(field("x\\"), "\"x\\\\\"");
		assert_eq!(field("a\\nb"), "\"a\\\\nb\"", "a backslash and an n are not a line break");
		assert_eq!(field("a\u{202e}b"), "\"a\\u{202e}b\"");
	}

	#[test]
	fn names_and_nested_values_stay_on_the_line_too() {
		let record = serde_json::json!({ "ts": "t\n1", "event": "E\u{2028}1", "data": { "k\n1": { "inner": "a\u{2029}b\nc" }, "list": ["x y", "z\u{202e}"] } }).to_string();
		assert_eq!(format_audit_line(&record), "t\\n1  E\\u{2028}1  k\\n1={\"inner\":\"a\\u{2029}b\\nc\"} list=[\"x y\",\"z\\u{202e}\"]");
	}

	mod shown {
		use super::*;
		use crate::state::{Connection, Forms, Nav, Prefs};
		use crate::ui::ldk_log::LdkLog;
		use sc_rest_client::sc_protos::stable::LogResponse;

		#[component]
		fn Harness(audit: String, ldk: String, filter: String) -> Element {
			let ctx = use_context_provider(|| AppCtx::new(Connection::signed_in("admin", &["admin"]), Forms::default(), Nav::default(), Prefs::default(), false));
			use_hook(move || {
				let (mut data, mut view) = (ctx.data, ctx.view);
				data.write().audit_log = Some(LogResponse { content: audit.clone() });
				data.write().ldk_log = Some(LogResponse { content: ldk.clone() });
				view.write().audit_view.filter = filter.clone();
				view.write().ldk_view.filter = filter.clone();
			});
			rsx! {
				AuditLog {}
				LdkLog {}
			}
		}

		/// The text of the two log panes, audit first, as a browser would get it.
		fn panes(audit: &str, ldk: &str, filter: &str) -> (String, String) {
			let mut dom = VirtualDom::new_with_props(Harness, HarnessProps { audit: audit.into(), ldk: ldk.into(), filter: filter.into() });
			dom.rebuild_in_place();
			let html = dioxus_ssr::render(&dom);
			// A log with nothing in it has no pane.
			let pane = |id: &str| {
				let Some((_, rest)) = html.split_once(&format!("id=\"{id}\"")) else { return String::new() };
				let text = rest.split_once('>').unwrap().1.split_once("</pre>").unwrap().0;
				text.replace("&quot;", "\"").replace("&#34;", "\"").replace("&amp;", "&")
			};
			(pane("audit-log-view"), pane("ldk-log-view"))
		}

		#[test]
		fn the_audit_pane_shows_and_filters_a_forged_record_as_part_of_the_real_one() {
			let log = format!("{}\n{}", record_with(&format!("attacker\n{FORGED}")), r#"{"ts":"t2","event":"TRADE_APPLIED","data":{}}"#);
			let (audit, _) = panes(&log, "", "");
			assert_eq!(audit.lines().count(), 2, "{audit}");
			assert!(audit.lines().next().unwrap().starts_with("2026-10-19T10:00:00Z  TRADE_INVALID_AMOUNT  "), "{audit}");
			// The filter finds the forged text only on the line of the record that carries it.
			let (filtered, _) = panes(&log, "", "PAYMENT_SETTLED");
			assert_eq!(filtered.lines().count(), 1, "{filtered}");
			assert!(filtered.starts_with("2026-10-19T10:00:00Z  TRADE_INVALID_AMOUNT  ") && filtered.contains("user_channel_id=\"attacker\\n2026-10-19T10:00:01Z  PAYMENT_SETTLED"), "{filtered}");
		}

		#[test]
		fn the_ldk_pane_keeps_each_line_of_the_log_one_line() {
			// The second line ends as a Windows log would write it.
			let log = "2026-10-19 10:00:00 INFO peer said: hi\u{2028}2026-10-19 10:00:01 INFO forged\rline\u{202e}\r\n2026-10-19 10:00:02 INFO next\r\n";
			let first = "2026-10-19 10:00:00 INFO peer said: hi\\u{2028}2026-10-19 10:00:01 INFO forged\\rline\\u{202e}";
			let (_, ldk) = panes("", log, "");
			assert_eq!(ldk, format!("{first}\n2026-10-19 10:00:02 INFO next"));
			// The filter shows the same escaped line, whole.
			let (_, filtered) = panes("", log, "forged");
			assert_eq!(filtered, first);
		}
	}

	#[test]
	fn empty_data_has_no_trailing_separator() {
		let line = r#"{"ts":"t","event":"TRADE_PARSE_PAYLOAD_FAILED","data":{}}"#;
		let out = format_audit_line(line);
		assert_eq!(out, "t  TRADE_PARSE_PAYLOAD_FAILED");
	}
}
