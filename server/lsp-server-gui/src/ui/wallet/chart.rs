//! The price card on the Home page. It is folded until someone opens it.

use dioxus::prelude::*;

use crate::format::format_usd;
use crate::platform::sleep_ms;
use crate::state::AppCtx;
use crate::ui::widgets::{Icon, SegBtn};
use crate::wallet::chart::{change, percent, picked_date, read_prices, slice, Period, Plot};
use crate::wallet::WalletCtx;

#[component]
pub fn PriceCard() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let mut prefs = ctx.prefs;
	let open = prefs.read().chart_open;
	let mut period = use_signal(Period::default);
	let mut picked = use_signal(|| None::<usize>);
	let plot = use_memo(move || {
		let prices = wallet.past_prices.read();
		let now = *ctx.now.peek() as i64;
		Plot::of(slice(prices.as_ref()?, period(), now), period())
	});
	let plot = plot.read();
	let plot = plot.as_ref().filter(|_| open);
	let live = wallet.snapshot.read().price.map(|price| price.usd);
	let at = plot.and_then(|plot| Some((picked()?, plot.points.get(picked()?)?)));
	let shown = at.map(|(_, point)| point.usd).or(live);
	let moved = plot.and_then(|plot| change(plot.points.first()?.usd, shown?));
	let below = match (at, plot) {
		(Some((_, point)), Some(plot)) => picked_date(*point, plot.daily),
		_ => period().label().to_string(),
	};
	let arrow = if open { "chevron-up" } else { "chevron-down" };
	rsx! {
		section { class: "card price",
			button {
				class: "price-head",
				"aria-expanded": if open { "true" } else { "false" },
				onclick: move |_| {
					picked.set(None);
					let open = prefs.peek().chart_open;
					prefs.write().chart_open = !open;
				},
				span { class: "price-badge", "₿" }
				span { class: "price-text",
					span { "BTC price" }
					if open {
						span { class: "muted small", "{below}" }
					}
				}
				span { class: "price-text end",
					strong { {shown.map_or("---".to_string(), format_usd)} }
					if let Some(moved) = moved {
						span { class: if moved < 0.0 { "small fall" } else { "small gain" }, "{percent(moved)}" }
					}
				}
				Icon { name: arrow, size: 16 }
			}
			if open {
				Reader {}
				match plot {
					Some(plot) => rsx! {
						Graph { plot: plot.clone(), rises: moved.is_none_or(|moved| moved >= 0.0), picked: at.map(|(index, _)| index), onpick: move |index| picked.set(index) }
					},
					None => rsx! {
						div { class: "price-empty", "Collecting price data..." }
					},
				}
				div { class: "seg price-periods",
					for each in Period::EACH {
						SegBtn {
							key: "{each.label()}",
							active: each == period(),
							onclick: move |_| {
								picked.set(None);
								period.set(each);
							},
							"{each.label()}"
						}
					}
				}
			}
		}
	}
}

/// Reads past prices for as long as the card is open.
#[component]
fn Reader() -> Element {
	let wallet = use_context::<WalletCtx>();
	use_future(move || async move {
		loop {
			// A read goes on when the card is folded meanwhile.
			dioxus::core::spawn_forever(read_prices(wallet));
			sleep_ms(60_000).await;
		}
	});
	rsx! {}
}

#[component]
fn Graph(plot: Plot, rises: bool, picked: Option<usize>, onpick: EventHandler<Option<usize>>) -> Element {
	let last = plot.points.len() - 1;
	let step = 100.0 / last as f64;
	let place = picked.and_then(|index| plot.places.get(index).copied());
	rsx! {
		div { class: if rises { "price-graph" } else { "price-graph falls" },
			div {
				class: "price-plot",
				tabindex: "0",
				role: "img",
				"aria-label": "Bitcoin price. Use the arrow keys to read it.",
				onmouseleave: move |_| onpick.call(None),
				onblur: move |_| onpick.call(None),
				onkeydown: move |event| {
					let now = picked.unwrap_or(last);
					let next = match event.key() {
						Key::ArrowLeft => now.saturating_sub(1),
						Key::ArrowRight => (now + 1).min(last),
						_ => return,
					};
					event.prevent_default();
					onpick.call(Some(next));
				},
				svg { view_box: "0 0 100 100", preserve_aspect_ratio: "none", "aria-hidden": "true",
					defs {
						linearGradient { id: "price-fill", x1: "0", y1: "0", x2: "0", y2: "1",
							stop { class: "from", offset: "0" }
							stop { class: "to", offset: "1" }
						}
					}
					for y in [25, 50, 75] {
						line { key: "{y}", class: "grid", x1: "0", x2: "100", y1: "{y}", y2: "{y}" }
					}
					path { class: "area", d: "{plot.area}", fill: "url(#price-fill)" }
					path { class: "line", d: "{plot.line}" }
				}
				if let Some((x, y)) = place {
					span { class: "price-rule", style: "left: {x:.2}%;" }
					span { class: "price-dot", style: "left: {x:.2}%; top: {y:.2}%;" }
				}
				// One strip around every point, so the mouse needs no measuring.
				for index in 0..=last {
					span {
						key: "{index}",
						class: "price-strip",
						style: "left: {(index as f64 - 0.5) * step:.3}%; width: {step:.3}%;",
						onmouseenter: move |_| onpick.call(Some(index)),
					}
				}
			}
			div { class: "price-labels",
				for (index, label) in plot.prices.iter().enumerate() {
					span { key: "{index}", "{label}" }
				}
			}
			div { class: "price-dates",
				for (index, label) in plot.dates.iter().enumerate() {
					span { key: "{index}", "{label}" }
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;

	use super::*;
	use crate::wallet::fixtures::{account, app};
	use wallet_engine::history::{PriceHistory, PricePoint};

	thread_local! {
		static CTX: Cell<Option<(AppCtx, WalletCtx)>> = const { Cell::new(None) };
	}

	#[component]
	fn Probe(prices: Option<PriceHistory>, open: bool) -> Element {
		let ctx = use_context_provider(|| {
			let mut ctx = app();
			ctx.prefs.write().chart_open = open;
			ctx
		});
		let wallet = use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.snapshot.set(account());
			wallet.past_prices.set(prices.clone());
			wallet
		});
		CTX.with(|cell| cell.set(Some((ctx, wallet))));
		rsx! { PriceCard {} }
	}

	fn page(prices: Option<PriceHistory>, open: bool) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { prices, open });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	fn prices(first: f64) -> Option<PriceHistory> {
		let now = crate::format::now_secs() as i64;
		let daily = (0..10).map(|day| PricePoint { at: now - (9 - day) * 86_400, usd: first }).collect();
		Some(PriceHistory { daily, hourly: Vec::new() })
	}

	#[test]
	fn a_folded_card_shows_the_live_price_only() {
		let html = page(prices(50_000.0), false);
		assert!(html.contains("$100,000.00") && !html.contains("<svg view") && !html.contains("price-plot") && !html.contains('%'));
	}

	#[test]
	fn an_open_card_shows_the_line_and_the_change() {
		let html = page(prices(80_000.0), true);
		assert!(html.contains("price-plot") && html.contains("+25.00%") && !html.contains("falls"));
		assert_eq!(html.matches("price-strip").count(), 10);
		let html = page(prices(200_000.0), true);
		assert!(html.contains("-50.00%") && html.contains("falls"));
	}

	#[test]
	fn a_picked_point_shows_its_price_and_day() {
		#[component]
		fn One() -> Element {
			let points = |usd| PricePoint { at: 1_797_984_000, usd };
			let plot = Plot::of(crate::wallet::chart::Prices { points: vec![points(1.0), points(2.0), points(3.0)], daily: true }, Period::All);
			rsx! { Graph { plot: plot.unwrap(), rises: true, picked: Some(1), onpick: |_| {} } }
		}
		let mut dom = VirtualDom::new(One);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("price-rule") && html.contains("left: 50.00%; top: 50.96%;"), "{html}");
	}

	#[test]
	fn a_card_without_prices_says_so() {
		assert!(page(None, true).contains("Collecting price data..."));
	}
}
