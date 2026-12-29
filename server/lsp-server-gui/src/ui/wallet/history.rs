//! The History page: orders and payments, and the details of one.

use dioxus::prelude::*;

use crate::state::AppCtx;
use crate::ui::widgets::{Bubble, CopyBtn, Empty, Pill, SegBtn, SidePanel};
use crate::format::truncate_id;
use crate::wallet::history::{order_details, order_line, payment_details, payment_line, Detail};
use crate::wallet::{WalletCtx, HISTORY_PAGE};

#[component]
pub fn History() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let mut limit = wallet.history_rows;
	let (mut orders, mut open) = (wallet.history_orders, wallet.history_open);
	// Every visit starts with the newest ones.
	use_drop(move || {
		limit.set(HISTORY_PAGE);
		open.set(None);
	});
	let mut show = move |which: bool| {
		orders.set(which);
		limit.set(HISTORY_PAGE);
	};
	let records = wallet.records.read();
	let snapshot = wallet.snapshot.read();
	let now = *ctx.now.read();
	let (lines, empty, hint): (Vec<_>, _, _) = if orders() {
		let lines = records.trades.iter().take(limit()).map(|trade| order_line(trade, now)).collect();
		(lines, "No orders", "Convert BTC to see orders here.")
	} else {
		let line = |payment| payment_line(payment, snapshot.height, snapshot.price, now);
		(records.payments.iter().take(limit()).map(line).collect(), "No payments", "Send or receive payments to see history here.")
	};
	let more = if orders() { records.trades.len() } else { records.payments.len() } > limit();
	let details = open.read().as_ref().and_then(|id| {
		if orders() {
			records.trades.iter().find(|trade| trade.trade_id == *id).map(|trade| ("Order details", order_details(trade)))
		} else {
			let payment = records.payments.iter().find(|payment| payment.payment_id == *id)?;
			Some(("Payment details", payment_details(payment, snapshot.height, snapshot.price)))
		}
	});
	rsx! {
		div { class: "history-head",
			h1 { class: "wallet-title", "History" }
			div { class: "seg",
				SegBtn { active: orders(), onclick: move |_| show(true), "Orders" }
				SegBtn { active: !orders(), onclick: move |_| show(false), "Payments" }
			}
		}
		if records.failed {
			div { class: "notice warning",
				span { "Your history couldn't be loaded." }
				button { class: "btn sm", onclick: move |_| wallet.read_again(), "Refresh" }
			}
		}
		if lines.is_empty() {
			if !records.failed {
				Empty { icon: "clock", title: empty, hint }
			}
		} else {
			section { class: "card flush history",
				for line in lines {
					button {
						key: "{line.id}",
						class: "history-row",
						onclick: {
							let id = line.id.clone();
							move |_| open.set(Some(id.clone()))
						},
						Bubble { icon: line.icon, tone: line.tone }
						span { class: "history-text",
							strong { "{line.title}" }
							span { class: "muted small", "{line.sub}" }
						}
						span { class: "history-text end",
							strong { class: if line.amount.starts_with('+') { "gain" } else { "" }, "{line.amount}" }
							Pill { tone: line.status_tone, "{line.status}" }
						}
					}
				}
			}
			if more {
				button {
					class: "btn",
					onclick: move |_| {
						limit += HISTORY_PAGE;
						wallet.read_again();
					},
					"Show more"
				}
			}
		}
		if let Some((title, details)) = details {
			SidePanel { title, onclose: move |_| open.set(None),
				div { class: "check-rows",
					for detail in details {
						DetailRow { key: "{detail.label}", detail }
					}
				}
			}
		}
	}
}

#[component]
fn DetailRow(detail: Detail) -> Element {
	let shown = if detail.copy { truncate_id(&detail.value, 10, 10) } else { detail.value.clone() };
	rsx! {
		div {
			span { "{detail.label}" }
			strong { class: if detail.copy { "history-id" } else { "" },
				"{shown}"
				if detail.copy {
					CopyBtn { value: detail.value.clone() }
				}
				if let Some(link) = &detail.link {
					a { class: "small", href: "{link}", target: "_blank", rel: "noopener noreferrer", "Open in browser" }
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use super::*;
	use crate::wallet::fixtures::{account, app, payment, trade};
	use crate::wallet::Records;
	use wallet_engine::store::trades::Trade;

	thread_local! {
		static WALLET: Cell<Option<WalletCtx>> = const { Cell::new(None) };
	}

	#[component]
	fn Probe(records: Records) -> Element {
		use_context_provider(app);
		let wallet = use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.snapshot.set(account());
			wallet.records.set(records.clone());
			wallet
		});
		WALLET.with(|cell| cell.set(Some(wallet)));
		rsx! { History {} }
	}

	fn page(records: Records) -> (VirtualDom, String) {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { records });
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		(dom, html)
	}

	fn many(count: usize) -> Vec<Trade> {
		(0..count).map(|index| Trade { trade_id: format!("trade-{index}"), ..trade("accepted") }).collect()
	}

	#[test]
	fn an_empty_history_says_how_to_start() {
		let (_, html) = page(Records::default());
		assert!(html.contains("No orders") && html.contains("Convert BTC to see orders here."));
	}

	#[test]
	fn orders_come_first() {
		let records = Records { trades: many(1), payments: vec![payment("lightning", "completed", None)], failed: false };
		let (_, html) = page(records);
		assert!(html.contains("USD → BTC") && !html.contains("Lightning"));
		assert!(!html.contains("Show more"));
	}

	#[test]
	fn a_long_history_is_shown_in_parts() {
		let (mut dom, html) = page(Records { trades: many(101), ..Records::default() });
		assert_eq!(html.matches("history-row").count(), 100);
		assert!(html.contains("Show more"));
		let mut wallet = WALLET.with(|cell| cell.get()).unwrap();
		dom.in_scope(ScopeId::ROOT, || wallet.history_rows += HISTORY_PAGE);
		dom.render_immediate(&mut dioxus::core::NoOpMutations);
		let html = dioxus_ssr::render(&dom);
		assert_eq!(html.matches("history-row").count(), 101);
		assert!(!html.contains("Show more"));
	}

	#[test]
	fn a_row_opens_its_details_and_they_stay_current() {
		let (mut dom, _) = page(Records { payments: vec![payment("lightning", "pending", None)], ..Records::default() });
		let mut wallet = WALLET.with(|cell| cell.get()).unwrap();
		dom.in_scope(ScopeId::ROOT, || {
			wallet.history_orders.set(false);
			wallet.history_open.set(Some("aa".into()));
		});
		dom.render_immediate(&mut dioxus::core::NoOpMutations);
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("Payment details") && html.matches("Pending").count() == 2);
		dom.in_scope(ScopeId::ROOT, || wallet.records.write().payments[0].status = "completed".into());
		dom.render_immediate(&mut dioxus::core::NoOpMutations);
		assert_eq!(dioxus_ssr::render(&dom).matches("Completed").count(), 2);
	}

	#[test]
	fn a_failed_read_can_be_repeated() {
		let (_, html) = page(Records { failed: true, ..Records::default() });
		assert!(html.contains("be loaded") && html.contains("Refresh") && !html.contains("No orders"));
		let (_, html) = page(Records { failed: true, trades: many(2), ..Records::default() });
		assert_eq!(html.matches("history-row").count(), 2, "what was read before stays");
	}
}
