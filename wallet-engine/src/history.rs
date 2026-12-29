//! Past prices for the chart. Nothing here moves money.

use serde_json::Value;
use stable_channels::historical_prices::get_seed_prices;
use stable_channels::price_feeds::fetch_kraken_ohlc;
use std::collections::BTreeMap;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_secs(15);
const HOURLY_URL: &str = "https://api.kraken.com/0/public/OHLC?pair=XBTUSD&interval=60&since=";
const HOURLY_SECS: i64 = 30 * 24 * 3600;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PricePoint {
    pub at: i64,
    pub usd: f64,
}

/// Oldest first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PriceHistory {
    pub daily: Vec<PricePoint>,
    /// The last 30 days.
    pub hourly: Vec<PricePoint>,
}

impl PriceHistory {
    /// The prices that come with the app, up to early 2026.
    pub fn seed() -> Self {
        let mut history = Self::default();
        history.add_days(
            get_seed_prices()
                .into_iter()
                .map(|(day, _, _, _, close, _)| (day.to_string(), close)),
        );
        history
    }

    fn add_days(&mut self, days: impl IntoIterator<Item = (String, f64)>) {
        let mut all: BTreeMap<i64, f64> = self.daily.iter().map(|day| (day.at, day.usd)).collect();
        all.extend(days.into_iter().filter_map(|(day, usd)| {
            let at = day.parse::<chrono::NaiveDate>().ok()?;
            let at = at.and_hms_opt(0, 0, 0)?.and_utc().timestamp();
            real(usd).then_some((at, usd))
        }));
        self.daily = all
            .into_iter()
            .map(|(at, usd)| PricePoint { at, usd })
            .collect();
    }

    /// Fetches what is new. False when nothing could be fetched. Blocks.
    pub fn refresh(&mut self, now: i64) -> bool {
        let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).build();
        let days = fetch_kraken_ohlc(&agent, None).ok();
        let hours = agent
            .get(&format!("{HOURLY_URL}{}", now - HOURLY_SECS))
            .call()
            .ok()
            .and_then(|answer| answer.into_json::<Value>().ok())
            .and_then(|answer| parse_hourly(&answer));
        let fetched = days.is_some() || hours.is_some();
        if let Some(days) = days {
            self.add_days(
                days.into_iter()
                    .map(|(day, _, _, _, close, _)| (day, close)),
            );
        }
        if let Some(hours) = hours {
            self.hourly = hours;
        }
        fetched
    }
}

fn real(usd: f64) -> bool {
    usd.is_finite() && usd > 0.0
}

/// None when the answer is an error or holds no prices.
fn parse_hourly(answer: &Value) -> Option<Vec<PricePoint>> {
    if answer
        .get("error")?
        .as_array()
        .is_some_and(|errors| !errors.is_empty())
    {
        return None;
    }
    // The name of the list varies.
    let candles = answer.get("result")?.as_object()?.values();
    let candles = candles.filter_map(Value::as_array).next()?;
    let mut points: Vec<_> = candles
        .iter()
        .filter_map(|candle| {
            let at = candle.get(0)?.as_i64().filter(|at| *at > 0)?;
            let usd = candle.get(4)?.as_str()?.parse().ok()?;
            real(usd).then_some(PricePoint { at, usd })
        })
        .collect();
    points.sort_by_key(|point| point.at);
    Some(points)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_built_in_prices_are_in_order() {
        let history = PriceHistory::seed();
        assert_eq!(
            history.daily[0],
            PricePoint {
                at: 1_356_998_400,
                usd: 13.5
            }
        );
        assert!(history.daily.windows(2).all(|two| two[0].at < two[1].at));
        assert!(history.daily.len() > 1_000 && history.hourly.is_empty());
    }

    #[test]
    fn new_days_follow_the_built_in_ones_and_replace_the_same_day() {
        let mut history = PriceHistory::seed();
        let days = history.daily.len();
        let last = history.daily[days - 1];
        history.add_days([
            ("2026-03-05".to_string(), 1.0),
            ("2026-03-06".to_string(), 2.0),
            ("not a day".to_string(), 3.0),
            ("2026-03-07".to_string(), f64::NAN),
        ]);
        assert_eq!(history.daily.len(), days + 1);
        assert_eq!(
            history.daily[days - 1],
            PricePoint {
                at: last.at,
                usd: 1.0
            }
        );
        assert_eq!(
            history.daily[days],
            PricePoint {
                at: last.at + 86_400,
                usd: 2.0
            }
        );
    }

    #[test]
    fn hourly_candles_that_make_no_sense_are_left_out() {
        let candle = |at: i64, close: &str| json!([at, "1", "1", "1", close, "1", "1", 1]);
        let answer = json!({"error": [], "result": {
            "XXBTZUSD": [candle(7200, "101.5"), candle(3600, "100.0"), candle(0, "9"), candle(10_800, "no"), candle(14_400, "-1"), json!("odd"), json!([18_000])],
            "last": 14_400
        }});
        assert_eq!(
            parse_hourly(&answer),
            Some(vec![
                PricePoint {
                    at: 3600,
                    usd: 100.0
                },
                PricePoint {
                    at: 7200,
                    usd: 101.5
                }
            ])
        );
        assert_eq!(
            parse_hourly(&json!({"error": ["EGeneral:Too many requests"]})),
            None
        );
        assert_eq!(parse_hourly(&json!({"error": [], "result": {}})), None);
        assert_eq!(parse_hourly(&json!("odd")), None);
    }
}
