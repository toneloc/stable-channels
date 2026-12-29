//! Where the wallet gets its BTC/USD price. Only a trusted price moves money; an older one is for the screen.

use stable_channels::constants::PRICE_CACHE_REFRESH_SECS;
use stable_channels::price_feeds::{
    get_cached_price_no_fetch, get_fresh_cached_price_no_fetch, next_refresh_wait,
    refresh_cached_price,
};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

pub trait PriceSource: Send + Sync {
    /// Agreed by several exchanges, confirmed and under a minute old.
    fn trusted(&self) -> Option<f64>;
    /// The last accepted price, however old.
    fn last_known(&self) -> Option<f64>;
    /// Asks the exchanges again and returns how long to wait before the next time. Blocks.
    fn refresh(&self) -> Duration {
        Duration::from_secs(PRICE_CACHE_REFRESH_SECS)
    }
}

/// The shared price feed that the whole process uses.
pub struct LivePrice;

/// When the last price was accepted. The feed's own clock stands still while the computer sleeps.
static ACCEPTED: Mutex<Option<SystemTime>> = Mutex::new(None);

const TRUSTED_FOR: Duration = Duration::from_secs(60);

fn is_recent(at: SystemTime, now: SystemTime) -> bool {
    let age = now.duration_since(at);
    age.unwrap_or_else(|earlier| earlier.duration()) <= TRUSTED_FOR
}

fn trusted_at(price: f64, accepted: Option<SystemTime>, now: SystemTime) -> Option<f64> {
    let recent = accepted.is_some_and(|at| is_recent(at, now));
    Some(price).filter(|price| recent && *price > 0.0)
}

impl PriceSource for LivePrice {
    fn trusted(&self) -> Option<f64> {
        let accepted = *ACCEPTED.lock().unwrap_or_else(PoisonError::into_inner);
        trusted_at(
            get_fresh_cached_price_no_fetch(),
            accepted,
            SystemTime::now(),
        )
    }

    fn last_known(&self) -> Option<f64> {
        Some(get_cached_price_no_fetch()).filter(|price| *price > 0.0)
    }

    fn refresh(&self) -> Duration {
        // A failed refresh keeps the last price, which stops being trusted after a minute.
        if refresh_cached_price().is_ok() {
            *ACCEPTED.lock().unwrap_or_else(PoisonError::into_inner) = Some(SystemTime::now());
        }
        next_refresh_wait(PRICE_CACHE_REFRESH_SECS)
    }
}

/// A price set by hand, for tests.
#[derive(Default)]
pub struct ManualPrice {
    prices: Mutex<(Option<f64>, Option<f64>)>,
}

impl ManualPrice {
    pub fn new(price: f64) -> Self {
        let manual = Self::default();
        manual.set(Some(price));
        manual
    }

    /// None means the feeds are down; the last price stays known.
    pub fn set(&self, price: Option<f64>) {
        let mut prices = self.prices.lock().unwrap();
        *prices = (price, price.or(prices.1));
    }

    /// As in an app that was just started.
    pub fn forget(&self) {
        *self.prices.lock().unwrap() = (None, None);
    }
}

impl PriceSource for ManualPrice {
    fn trusted(&self) -> Option<f64> {
        self.prices.lock().unwrap().0
    }

    fn last_known(&self) -> Option<f64> {
        self.prices.lock().unwrap().1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_from_before_the_computer_slept_is_old() {
        let accepted = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for (seconds, recent) in [(0, true), (60, true), (61, false), (8 * 3_600, false)] {
            assert_eq!(
                is_recent(accepted, accepted + Duration::from_secs(seconds)),
                recent
            );
        }
        // A clock that was set back says nothing about the age.
        assert!(!is_recent(accepted, accepted - Duration::from_secs(61)));
    }

    #[test]
    fn the_live_price_needs_a_recent_answer() {
        assert_eq!(trusted_at(100_000.0, None, SystemTime::now()), None);
        let now = SystemTime::now();
        assert_eq!(trusted_at(100_000.0, Some(now), now), Some(100_000.0));
        assert_eq!(trusted_at(0.0, Some(now), now), None);
    }
}
