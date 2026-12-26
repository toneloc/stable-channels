//! The price chart: which prices it shows and how the line runs. The rules are those of the Android app.

use chrono::{DateTime, Datelike, Local, TimeZone};
use dioxus::prelude::*;
use wallet_engine::history::{PriceHistory, PricePoint};
use wallet_engine::money::usable_price;

use super::WalletCtx;
use crate::format::{format_sats, now_secs};
use crate::platform::aside;

const DAY: i64 = 86_400;
/// More points than this look the same.
pub const MOST_POINTS: usize = 200;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Period {
	Day,
	Week,
	Month,
	Months3,
	Months6,
	ThisYear,
	Year,
	Years2,
	Years5,
	Years10,
	#[default]
	All,
}

/// The prices of one period, oldest first.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Prices {
	pub points: Vec<PricePoint>,
	/// One a day, at midnight UTC. The others are one an hour.
	pub daily: bool,
}

impl Period {
	pub const EACH: [Self; 11] = [
		Self::Day,
		Self::Week,
		Self::Month,
		Self::Months3,
		Self::Months6,
		Self::ThisYear,
		Self::Year,
		Self::Years2,
		Self::Years5,
		Self::Years10,
		Self::All,
	];

	pub fn label(self) -> &'static str {
		match self {
			Self::Day => "1D",
			Self::Week => "1W",
			Self::Month => "1M",
			Self::Months3 => "3M",
			Self::Months6 => "6M",
			Self::ThisYear => "YTD",
			Self::Year => "1Y",
			Self::Years2 => "2Y",
			Self::Years5 => "5Y",
			Self::Years10 => "10Y",
			Self::All => "ALL",
		}
	}

	fn days(self, now: i64) -> i64 {
		match self {
			Self::Day => 1,
			Self::Week => 7,
			Self::Month => 30,
			Self::Months3 => 90,
			Self::Months6 => 180,
			Self::ThisYear => local(now).map_or(365, |date| i64::from(date.ordinal())),
			Self::Year => 365,
			Self::Years2 => 730,
			Self::Years5 => 1_825,
			Self::Years10 => 3_650,
			Self::All => 99_999,
		}
	}

	fn hourly(self) -> bool {
		matches!(self, Self::Day | Self::Week | Self::Month)
	}
}

/// The finer prices for a short period, and the other list where the right one has too few.
pub fn slice(history: &PriceHistory, period: Period, now: i64) -> Prices {
	let since = now - period.days(now) * DAY;
	let part = |all: &[PricePoint], daily| {
		let first = all.partition_point(|point| point.at < since);
		Prices { points: all[first..].to_vec(), daily }
	};
	let (hours, days) = (part(&history.hourly, false), part(&history.daily, true));
	let (right, other) = if period.hourly() { (hours, days) } else { (days, hours) };
	if right.points.len() < 2 && other.points.len() >= 2 {
		other
	} else {
		right
	}
}

/// Largest Triangle Three Buckets: fewer points that keep the peaks and valleys.
pub fn downsample(points: &[PricePoint], target: usize) -> Vec<PricePoint> {
	if points.len() <= target || target <= 2 {
		return points.to_vec();
	}
	let (inner, buckets) = (points.len() - 2, target - 2);
	// The bucket after the last one holds only the end.
	let start = |bucket: usize| if bucket > buckets { points.len() } else { 1 + bucket * inner / buckets };
	let mut kept = vec![points[0]];
	let mut last = points[0];
	for bucket in 0..buckets {
		let next = &points[start(bucket + 1)..start(bucket + 2)];
		let count = next.len() as f64;
		let x = next.iter().map(|point| point.at as f64).sum::<f64>() / count;
		let y = next.iter().map(|point| point.usd).sum::<f64>() / count;
		let area = |point: &PricePoint| {
			let (ax, ay) = (last.at as f64, last.usd);
			((ax - x) * (point.usd - ay) - (ax - point.at as f64) * (y - ay)).abs()
		};
		let own = &points[start(bucket)..start(bucket + 1)];
		let largest = own.iter().copied().reduce(|best, point| if area(&point) > area(&best) { point } else { best });
		if let Some(point) = largest {
			kept.push(point);
			last = point;
		}
	}
	kept.push(points[points.len() - 1]);
	kept
}

/// A smooth line through all points, straight between fewer than four.
pub fn line_path(points: &[(f64, f64)]) -> String {
	let Some((first, rest)) = points.split_first() else { return String::new() };
	let mut path = format!("M{:.2} {:.2}", first.0, first.1);
	if points.len() < 4 {
		for (x, y) in rest {
			path.push_str(&format!("L{x:.2} {y:.2}"));
		}
		return path;
	}
	let last = points.len() - 1;
	for index in 0..last {
		let (before, from, to, after) =
			(points[index.saturating_sub(1)], points[index], points[index + 1], points[(index + 2).min(last)]);
		path.push_str(&format!(
			"C{:.2} {:.2} {:.2} {:.2} {:.2} {:.2}",
			from.0 + (to.0 - before.0) / 4.0,
			from.1 + (to.1 - before.1) / 4.0,
			to.0 - (after.0 - from.0) / 4.0,
			to.1 - (after.1 - from.1) / 4.0,
			to.0,
			to.1
		));
	}
	path
}

/// In percent. None when one of the prices is missing.
pub fn change(first: f64, now: f64) -> Option<f64> {
	(usable_price(first) && usable_price(now)).then(|| (now - first) / first * 100.0)
}

/// Whole percents from a thousand on.
pub fn percent(change: f64) -> String {
	if change < 1_000.0 {
		return format!("{change:+.2}%");
	}
	format!("+{}%", format_sats(change.round() as u64))
}

/// Everything the graph draws. Places are in percent from the top left.
#[derive(Clone, PartialEq, Debug)]
pub struct Plot {
	pub points: Vec<PricePoint>,
	pub daily: bool,
	pub places: Vec<(f64, f64)>,
	pub line: String,
	pub area: String,
	/// From the top down.
	pub prices: [String; 5],
	pub dates: Vec<String>,
}

impl Plot {
	/// None with fewer than two prices.
	pub fn of(prices: Prices, period: Period) -> Option<Self> {
		let points = downsample(&prices.points, MOST_POINTS);
		if points.len() < 2 {
			return None;
		}
		let (low, high) = points.iter().fold((f64::MAX, f64::MIN), |(low, high), point| (low.min(point.usd), high.max(point.usd)));
		let (low, high) = (low * 0.98, high * 1.02);
		let last = points.len() - 1;
		let places: Vec<_> = points
			.iter()
			.enumerate()
			.map(|(index, point)| (index as f64 / last as f64 * 100.0, (high - point.usd) / (high - low) * 100.0))
			.collect();
		let line = line_path(&places);
		let step = (high - low) / 4.0;
		let dates = [0, last / 4, last / 2, last * 3 / 4, last];
		let mut dates: Vec<usize> = dates.to_vec();
		dates.dedup();
		Some(Self {
			area: format!("{line}L100.00 100L0 100Z"),
			prices: [4, 3, 2, 1, 0].map(|index| axis_price(low + step * f64::from(index), step)),
			dates: dates.into_iter().map(|index| axis_date(points[index], prices.daily, period)).collect(),
			daily: prices.daily,
			points,
			places,
			line,
		})
	}
}

fn axis_price(usd: f64, step: f64) -> String {
	match usd {
		// Whole thousands would repeat.
		_ if usd >= 1_000.0 && step < 2_000.0 => format!("${:.1}K", usd / 1_000.0),
		_ if usd >= 1_000.0 => format!("${}K", (usd / 1_000.0) as u64),
		_ => format!("${}", usd as u64),
	}
}

fn local(at: i64) -> Option<DateTime<Local>> {
	Local.timestamp_opt(at, 0).single()
}

/// A daily price belongs to a calendar day, so it is not moved into the local time zone.
fn date(point: PricePoint, daily: bool, format: &str) -> String {
	let text = if daily {
		DateTime::from_timestamp(point.at, 0).map(|date| date.format(format).to_string())
	} else {
		local(point.at).map(|date| date.format(format).to_string())
	};
	text.unwrap_or_default()
}

fn axis_date(point: PricePoint, daily: bool, period: Period) -> String {
	let format = match period {
		Period::Day if !daily => "%H:%M",
		Period::Day | Period::Week | Period::Month | Period::Months3 => "%-d %b",
		Period::Months6 | Period::ThisYear | Period::Year => "%b",
		_ => "%Y",
	};
	date(point, daily, format)
}

pub fn picked_date(point: PricePoint, daily: bool) -> String {
	date(point, daily, if daily { "%-d %b %Y" } else { "%-d %b %Y, %H:%M" })
}

/// How long read prices are good for, and the wait after a read that did not work.
const FRESH_SECS: u64 = 3_600;
const RETRY_SECS: u64 = 300;

/// Reads past prices when the ones on screen are old. The ones that come with the app are there at once.
pub async fn read_prices(wallet: WalletCtx) {
	let (mut prices, mut due) = (wallet.past_prices, wallet.past_prices_due);
	if prices.peek().is_none() {
		if let Some(seed) = aside(PriceHistory::seed).await {
			prices.set(Some(seed));
		}
	}
	let now = now_secs();
	if now < *due.peek() {
		return;
	}
	due.set(now + RETRY_SECS);
	let mut new = prices.peek().clone().unwrap_or_default();
	if let Some((new, true)) = aside(move || {
		let read = new.refresh(now as i64);
		(new, read)
	})
	.await
	{
		prices.set(Some(new));
		due.set(now + FRESH_SECS);
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// 23 Dec 2026, 12:00 UTC.
	const NOW: i64 = 1_798_027_200;

	fn points(count: i64, step: i64, usd: impl Fn(i64) -> f64) -> Vec<PricePoint> {
		(0..count).map(|index| PricePoint { at: NOW - (count - 1 - index) * step, usd: usd(index) }).collect()
	}

	fn history() -> PriceHistory {
		PriceHistory { daily: points(4_000, DAY, |day| 1_000.0 + day as f64), hourly: points(720, 3_600, |hour| 90_000.0 + hour as f64) }
	}

	#[test]
	fn every_period_starts_where_it_should() {
		assert_eq!(Period::EACH.map(Period::label), ["1D", "1W", "1M", "3M", "6M", "YTD", "1Y", "2Y", "5Y", "10Y", "ALL"]);
		let counts = Period::EACH.map(|period| {
			let prices = slice(&history(), period, NOW);
			(prices.points.len(), prices.daily)
		});
		let daily = |count| (count, true);
		assert_eq!(counts[..3], [(25, false), (169, false), (720, false)]);
		assert_eq!((counts[3], counts[4], counts[6]), (daily(91), daily(181), daily(366)));
		assert_eq!((counts[7], counts[8], counts[9], counts[10]), (daily(731), daily(1_826), daily(3_651), daily(4_000)));
		assert!((357..=359).contains(&counts[5].0), "since the first of January: {:?}", counts[5]);
	}

	#[test]
	fn missing_prices_come_from_the_other_list() {
		let no_hours = PriceHistory { hourly: Vec::new(), ..history() };
		let week = slice(&no_hours, Period::Week, NOW);
		assert_eq!((week.points.len(), week.daily), (8, true));
		let no_days = PriceHistory { daily: Vec::new(), ..history() };
		assert!(!slice(&no_days, Period::Year, NOW).daily);
		assert_eq!(slice(&PriceHistory::default(), Period::All, NOW).points, []);
	}

	#[test]
	fn thinning_keeps_both_ends_and_a_spike() {
		let all = points(3_000, DAY, |day| if day == 1_234 { 500_000.0 } else { 100.0 });
		let few = downsample(&all, MOST_POINTS);
		assert_eq!(few.len(), MOST_POINTS);
		assert_eq!((few.first(), few.last()), (all.first(), all.last()));
		assert!(few.iter().any(|point| point.usd == 500_000.0));
		assert!(few.windows(2).all(|pair| pair[0].at < pair[1].at));
		assert_eq!(downsample(&all[..50], MOST_POINTS).len(), 50);
	}

	#[test]
	fn the_line_goes_through_the_first_and_last_point() {
		assert_eq!(line_path(&[(0.0, 10.0), (100.0, 20.0)]), "M0.00 10.00L100.00 20.00");
		let path = line_path(&[(0.0, 1.0), (30.0, 2.0), (60.0, 3.0), (100.0, 4.0)]);
		assert!(path.starts_with("M0.00 1.00C") && path.ends_with("100.00 4.00"), "{path}");
		assert_eq!(path.matches('C').count(), 3);
		assert_eq!(line_path(&[]), "");
	}

	#[test]
	fn the_change_needs_two_real_prices() {
		assert_eq!(change(100.0, 150.0), Some(50.0));
		assert_eq!(change(100.0, 75.0), Some(-25.0));
		for (first, now) in [(0.0, 1.0), (1.0, 0.0), (f64::NAN, 1.0), (1.0, f64::INFINITY)] {
			assert_eq!(change(first, now), None);
		}
	}

	#[test]
	fn a_large_change_is_readable() {
		assert_eq!(percent(25.0), "+25.00%");
		assert_eq!(percent(-3.456), "-3.46%");
		assert_eq!(percent(740_640.74), "+740,641%");
	}

	#[test]
	fn a_plot_has_five_prices_and_dates() {
		let plot = Plot::of(slice(&history(), Period::All, NOW), Period::All).unwrap();
		assert_eq!(plot.points.len(), MOST_POINTS);
		assert_eq!((plot.prices.len(), plot.dates.len()), (5, 5));
		assert_eq!(plot.prices[0], "$5.1K", "the highest first");
		assert_eq!(plot.dates[4], "2026");
		assert!(plot.places.iter().all(|(x, y)| (0.0..=100.0).contains(x) && (0.0..=100.0).contains(y)));
		assert!(plot.area.starts_with(&plot.line) && plot.area.ends_with("L100.00 100L0 100Z"));
		assert_eq!(Plot::of(Prices::default(), Period::All), None);
	}

	#[test]
	fn close_prices_get_different_labels() {
		let day = Prices { points: points(24, 3_600, |hour| 95_000.0 + hour as f64), daily: false };
		let mut labels = Plot::of(day, Period::Day).unwrap().prices.to_vec();
		assert!(labels.iter().all(|label| label.starts_with("$9") && label.contains('.')), "{labels:?}");
		labels.dedup();
		assert_eq!(labels.len(), 5);
	}

	#[test]
	fn a_flat_price_is_a_line_in_the_middle() {
		let flat = Prices { points: points(3, DAY, |_| 100.0), daily: true };
		let plot = Plot::of(flat, Period::Week).unwrap();
		assert!(plot.places.iter().all(|(_, y)| (*y - 50.0).abs() < 1.0));
	}

	#[test]
	fn dates_fit_the_period() {
		let day = PricePoint { at: 1_797_984_000, usd: 1.0 };
		assert_eq!(axis_date(day, true, Period::Months3), "23 Dec");
		assert_eq!(axis_date(day, true, Period::Year), "Dec");
		assert_eq!(axis_date(day, true, Period::Years5), "2026");
		assert_eq!(picked_date(day, true), "23 Dec 2026", "a day is the same day everywhere");
		assert!(axis_date(day, false, Period::Day).contains(':'));
		assert!(picked_date(day, false).contains(':'));
	}
}
