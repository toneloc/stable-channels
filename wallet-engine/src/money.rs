//! The wallet's money rules as plain functions: no node, no database, no clock.

use stable_channels::constants::{
    MAX_TRADE_QUOTE_DEVIATION_PERCENT, SATS_IN_BTC, STABILITY_THRESHOLD_PERCENT,
    STABILITY_THRESHOLD_USD, STABLE_CHANNEL_TRADE_FEE_RATE,
};
use stable_channels::stabilization::{client_backing_limit, trade_fee_sats, SellSnapshot};
use stable_channels::stable::{normalize_trade_expected_usd, trade_backing_after_delta};

/// The LSP's side must be worth at least this share of the USD side, because it pays the user when the price falls.
const MIN_LSP_FUNDING_PERCENT: f64 = 10.0;
const SAME_TARGET_USD: f64 = 1e-9;

/// The channel as the money rules see it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ChannelNumbers {
    /// The wallet's whole balance, its channel reserve included.
    pub receiver_sats: u64,
    /// What the wallet can send, its channel reserve left out.
    pub spendable_sats: u64,
    /// What the LSP can send to the wallet.
    pub lsp_sats: u64,
    pub backing_sats: u64,
    pub expected_usd: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    /// USD to BTC.
    Buy,
    /// BTC to USD.
    Sell,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Buy => "buy",
            Side::Sell => "sell",
        }
    }
}

/// The most that can move from BTC to USD now, and whether the LSP's side is what limits it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SellLimit {
    pub max_cents: u64,
    pub lsp_limited: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TradePlan {
    pub side: Side,
    pub amount_usd: f64,
    pub amount_btc: f64,
    pub fee_usd: f64,
    pub fee_msat: u64,
    pub old_expected_usd: f64,
    pub new_expected_usd: f64,
    pub old_backing_sats: u64,
    pub new_backing_sats: u64,
    pub price: f64,
}

/// Why a trade was refused on this computer, before anything was signed or sent.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum TradeRefusal {
    #[error("There is no open channel to trade in yet.")]
    NoChannel,
    #[error("Stable Channels is offline right now. Try again when the connection is back.")]
    LspOffline,
    #[error("Your last trade is still waiting for its result. Do not place it again.")]
    Unresolved,
    #[error("Your balance is still settling after the last payment. Try again in a few minutes.")]
    Settling,
    #[error("The price moved since you reviewed this trade. Review it again.")]
    PriceMoved,
    #[error("The trade could not be sent, so no fee was paid. Try again.")]
    NotSent,
    #[error("The trade could not be saved, so nothing was sent.")]
    NotSaved,
    #[error("Enter a valid amount and try again.")]
    NoAmount,
    #[error("A fresh BTC/USD price is needed before trading. Try again in a moment.")]
    NoPrice,
    #[error("That is more than your USD balance. Reduce the amount.")]
    MoreThanUsd,
    #[error("{}", limit_message(.0))]
    AboveLimit(SellLimit),
    #[error("This trade is too small. Trade at least ${min_usd:.2}{}.", if *.or_everything { ", or your whole USD balance" } else { "" })]
    TooSmall { min_usd: f64, or_everything: bool },
    #[error("Your balance cannot cover this trade and its fee. Reduce the amount.")]
    FeeAboveBalance,
    #[error("Settle the current stability adjustment, then retry this trade.")]
    SettlementRequired,
    #[error("This trade cannot keep the current USD balance safe. Try another amount.")]
    Unsafe,
}

fn limit_message(limit: &SellLimit) -> String {
    if limit.lsp_limited && limit.max_cents == 0 {
        return "BTC → USD is unavailable right now. Stable Channels needs more funds on its side of your Lightning account.".to_string();
    }
    let why = if limit.lsp_limited {
        "Limited by Stable Channels’ available funding."
    } else {
        "Keeps a small BTC reserve in the channel."
    };
    format!(
        "Maximum additional trade: ${:.2}\n{why}",
        limit.max_cents as f64 / 100.0
    )
}

pub fn usable_price(price: f64) -> bool {
    price.is_finite() && price > 0.0
}

/// Whole cents in a dollar amount, never rounded up.
pub fn floor_cents(usd: f64) -> u64 {
    if usd.is_finite() && usd > 0.0 {
        (usd * 100.0 + 1e-9).floor() as u64
    } else {
        0
    }
}

pub fn lsp_backs(lsp_sats: u64, target_usd: f64, price: f64) -> bool {
    // Multiplied out, so a side of exactly the needed share is not lost to a division.
    lsp_sats as f64 * price * 100.0 >= target_usd * MIN_LSP_FUNDING_PERCENT * SATS_IN_BTC as f64
}

/// The USD side after selling this many cents of bitcoin, the fee taken out of the amount.
fn sell_target(expected_usd: f64, cents: u64) -> f64 {
    let amount = cents as f64 / 100.0;
    normalize_trade_expected_usd(expected_usd + (amount - amount * STABLE_CHANNEL_TRADE_FEE_RATE))
}

fn sell_snapshot(channel: &ChannelNumbers, price: f64) -> SellSnapshot {
    SellSnapshot {
        receiver_sats: channel.receiver_sats,
        spendable_sats: channel.spendable_sats,
        backing_sats: channel.backing_sats,
        expected_usd: channel.expected_usd,
        price,
    }
}

pub fn sell_limit(channel: &ChannelNumbers, price: f64) -> SellLimit {
    let snapshot = sell_snapshot(channel, price);
    let own_max = snapshot.max_order_cents();
    let backed = |cents| {
        lsp_backs(
            channel.lsp_sats,
            sell_target(channel.expected_usd, cents),
            price,
        )
    };
    if own_max == 0 || backed(own_max) {
        return SellLimit {
            max_cents: own_max,
            lsp_limited: false,
        };
    }
    let (mut low, mut high) = (0, own_max);
    while low < high {
        let mid = high - (high - low) / 2;
        if backed(mid) {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    SellLimit {
        max_cents: if snapshot.accepts(low) { low } else { 0 },
        lsp_limited: true,
    }
}

/// The smallest whole-cent order the LSP accepts, with room for its price being the allowed 0.5 % away.
pub fn min_trade_usd(price: f64) -> f64 {
    let usd = 100.0 * price
        / SATS_IN_BTC as f64
        / (1.0 - MAX_TRADE_QUOTE_DEVIATION_PERCENT / 100.0)
        / (1.0 - STABLE_CHANNEL_TRADE_FEE_RATE);
    // The next cent strictly above, so an order that lands exactly on the limit can't fall short.
    ((usd * 100.0 + 1e-6).floor() + 1.0) / 100.0
}

/// Whether the price left the 0.5 % band around the one the user reviewed.
pub fn quote_moved(reviewed: f64, live: f64) -> bool {
    if !usable_price(reviewed) || !usable_price(live) {
        return true;
    }
    (live - reviewed).abs() / reviewed * 100.0 > MAX_TRADE_QUOTE_DEVIATION_PERCENT + 1e-9
}

/// What the user sees before a trade; the exact amounts are worked out when it is placed.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TradePreview {
    pub amount_usd: f64,
    pub fee_usd: f64,
    /// The amount without the fee, in both units.
    pub gets_usd: f64,
    pub gets_sats: u64,
}

pub fn trade_preview(cents: u64, price: f64) -> TradePreview {
    let amount_usd = cents as f64 / 100.0;
    let fee_usd = amount_usd * STABLE_CHANNEL_TRADE_FEE_RATE;
    let gets_usd = amount_usd - fee_usd;
    let gets_sats = if usable_price(price) {
        (gets_usd / price * SATS_IN_BTC as f64 + 1e-6).floor() as u64
    } else {
        0
    };
    TradePreview {
        amount_usd,
        fee_usd,
        gets_usd,
        gets_sats,
    }
}

/// Everything a trade will change, worked out before anything is signed.
pub fn plan_trade(
    channel: &ChannelNumbers,
    side: Side,
    cents: u64,
    price: f64,
) -> Result<TradePlan, TradeRefusal> {
    if cents == 0 {
        return Err(TradeRefusal::NoAmount);
    }
    if !usable_price(price) || !channel.expected_usd.is_finite() || channel.expected_usd < 0.0 {
        return Err(TradeRefusal::NoPrice);
    }
    let amount_usd = cents as f64 / 100.0;
    let fee_usd = amount_usd * STABLE_CHANNEL_TRADE_FEE_RATE;
    let (new_expected_usd, amount_btc) = match side {
        Side::Buy => {
            if cents > floor_cents(channel.expected_usd) {
                return Err(TradeRefusal::MoreThanUsd);
            }
            let left = normalize_trade_expected_usd((channel.expected_usd - amount_usd).max(0.0));
            (left, (amount_usd - fee_usd) / price)
        }
        Side::Sell => {
            let target = sell_target(channel.expected_usd, cents);
            (
                target,
                (amount_usd / price * SATS_IN_BTC as f64).ceil() / SATS_IN_BTC as f64,
            )
        }
    };
    if side == Side::Sell {
        let limit = sell_limit(channel, price);
        if cents > limit.max_cents {
            return Err(TradeRefusal::AboveLimit(limit));
        }
    }
    let fee_sats = trade_fee_sats(channel.expected_usd, new_expected_usd, price)
        .ok_or(TradeRefusal::NoPrice)?;
    if fee_sats == 0 && new_expected_usd != 0.0 {
        return Err(TradeRefusal::TooSmall {
            min_usd: min_trade_usd(price),
            or_everything: side == Side::Buy,
        });
    }
    if side == Side::Sell && !sell_snapshot(channel, price).accepts(cents) {
        return Err(TradeRefusal::Unsafe);
    }
    let (Some(after_fee), Some(spendable)) = (
        channel.receiver_sats.checked_sub(fee_sats),
        channel.spendable_sats.checked_sub(fee_sats),
    ) else {
        return Err(TradeRefusal::FeeAboveBalance);
    };
    let new_backing_sats = trade_backing_after_delta(
        after_fee,
        channel.backing_sats,
        channel.expected_usd,
        new_expected_usd,
        price,
    )
    // Closing or shrinking the USD side past its backing is only blocked by a settlement that is due.
    .ok_or(if side == Side::Buy {
        TradeRefusal::SettlementRequired
    } else {
        TradeRefusal::Unsafe
    })?;
    if side == Side::Sell
        && client_backing_limit(spendable).is_none_or(|limit| new_backing_sats > limit)
    {
        return Err(TradeRefusal::AboveLimit(sell_limit(channel, price)));
    }
    Ok(TradePlan {
        side,
        amount_usd,
        amount_btc,
        fee_usd,
        // The request rides on this payment, so even a free one carries 1 msat.
        fee_msat: (fee_sats * 1000).max(1),
        old_expected_usd: channel.expected_usd,
        new_expected_usd,
        old_backing_sats: channel.backing_sats,
        new_backing_sats,
        price,
    })
}

/// The backing after an accepted trade: the trade's own change on top of the backing as it is now,
/// so a stability payment that landed meanwhile stays in the books.
pub fn accepted_backing(
    new: u64,
    old: u64,
    current: u64,
    old_expected: f64,
    current_expected: f64,
) -> u64 {
    if new == 0 || (current_expected - old_expected).abs() > SAME_TARGET_USD {
        return new;
    }
    match (current + new).checked_sub(old) {
        Some(rebased) if rebased > 0 => rebased,
        // No backing under a live target would stop stability payments.
        _ => new,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct SyncInput {
    pub target_usd: f64,
    /// The LSP's own figure: it may only lower the wallet's, and shows whether `live_sats` is the balance it signed for.
    pub peer_backing: u64,
    pub live_sats: u64,
    pub price: Option<f64>,
    pub expected_usd: f64,
    pub backing_sats: u64,
    /// The sync answers a send whose deduction is still open here.
    pub answers_waiting_send: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SyncOutcome {
    Backing(u64),
    NeedsPrice,
    /// The channel does not show the balance yet.
    Retry,
}

/// Whether the LSP signed for this balance: it signs only what fits the balance it sees, give or take a sat of
/// rounding. When its number fits here too, it has already booked every payment that is missing from this balance.
fn signed_for(live_sats: u64, peer_backing: u64) -> bool {
    peer_backing <= live_sats.saturating_add(1)
}

/// Cuts a backing to the balance, but only to one the LSP signed for. Any other cut would count the missing sats
/// twice, because the next sync takes them too.
pub fn within_balance(backing: u64, live_sats: u64, peer_backing: u64) -> u64 {
    if signed_for(live_sats, peer_backing) {
        backing.min(live_sats)
    } else {
        backing
    }
}

/// The wallet's own backing for a target the LSP signed. It is above `live_sats` while the balance is not the one
/// the LSP signed for.
pub fn sync_backing(sync: &SyncInput) -> SyncOutcome {
    let or_retry = |backing: u64| {
        if backing > 0 {
            SyncOutcome::Backing(backing)
        } else {
            SyncOutcome::Retry
        }
    };
    let within = |backing: u64| within_balance(backing, sync.live_sats, sync.peer_backing);
    let lowest = within(sync.backing_sats.min(sync.peer_backing));
    if sync.target_usd == 0.0 {
        return SyncOutcome::Backing(lowest);
    }
    // A newer payment is missing from this balance: target and backing move together, and `repair_overflow` books it.
    let late =
        !signed_for(sync.live_sats, sync.peer_backing) && sync.target_usd > sync.expected_usd;
    if sync.answers_waiting_send && sync.peer_backing > 0 && !late {
        return or_retry(lowest);
    }
    if sync.backing_sats > 0 && sync.target_usd == sync.expected_usd {
        return or_retry(within(sync.backing_sats));
    }
    let Some(price) = sync.price.filter(|price| usable_price(*price)) else {
        return SyncOutcome::NeedsPrice;
    };
    if let Some(backing) = trade_backing_after_delta(
        sync.live_sats,
        sync.backing_sats,
        sync.expected_usd,
        sync.target_usd,
        price,
    ) {
        return SyncOutcome::Backing(backing);
    }
    // The LSP already decided this, so it is followed as far as the balance goes instead of refused.
    let sats = |usd: f64| (usd / price * SATS_IN_BTC as f64).floor() as u64;
    let backing = sats(sync.target_usd)
        .saturating_add(sync.backing_sats)
        .saturating_sub(sats(sync.expected_usd));
    // A target that falls by more than the wallet holds for it leaves what both sides still hold.
    or_retry(match within(backing) {
        0 => lowest,
        backing => backing,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StabilityAction {
    Stable,
    /// Below par: the LSP owes the wallet.
    WaitForLsp,
    Pay {
        sats: u64,
    },
}

/// Compares only the sats that hold the USD side with its target, never the user's bitcoin.
pub fn stability_action(expected_usd: f64, backing_sats: u64, price: f64) -> StabilityAction {
    if backing_sats == 0 || !usable_price(price) || !expected_usd.is_finite() {
        return StabilityAction::Stable;
    }
    let drift_usd = backing_sats as f64 / SATS_IN_BTC as f64 * price - expected_usd;
    // Nine decimals of a dollar, so exactly 25 cents counts as 25 cents.
    let size = (drift_usd.abs() * 1e9).round() / 1e9;
    // The floor keeps what is left behind a closed USD side from hiding inside the band.
    let percent = size / expected_usd.max(0.01) * 100.0;
    if size < STABILITY_THRESHOLD_USD || percent < STABILITY_THRESHOLD_PERCENT {
        return StabilityAction::Stable;
    }
    if drift_usd < 0.0 {
        return StabilityAction::WaitForLsp;
    }
    let sats = ((drift_usd / price * SATS_IN_BTC as f64) + 1e-6).floor() as u64;
    StabilityAction::Pay {
        sats: sats.min(backing_sats),
    }
}

/// Backing for a USD side that has none recorded; without it the side would never settle.
pub fn unset_backing(
    expected_usd: f64,
    backing_sats: u64,
    live_sats: u64,
    price: f64,
) -> Option<u64> {
    if backing_sats > 0 || expected_usd < 0.01 || !usable_price(price) {
        return None;
    }
    Some(((expected_usd / price * SATS_IN_BTC as f64) as u64).min(live_sats))
        .filter(|sats| *sats > 0)
}

/// The backing after a stability payment from the LSP: up to the target, the rest is the user's bitcoin.
/// It is not capped at the live balance, which may already miss a withdrawal the books have yet to see.
pub fn stability_credit(
    backing_sats: u64,
    expected_usd: f64,
    price: f64,
    sats: u64,
) -> Option<u64> {
    if !usable_price(price) || !expected_usd.is_finite() || expected_usd < 0.0 || sats == 0 {
        return None;
    }
    let target = (expected_usd / price * SATS_IN_BTC as f64) as u64;
    Some(
        backing_sats
            .saturating_add(sats)
            .min(target)
            .max(backing_sats),
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Overflow {
    pub expected_usd: f64,
    pub backing_sats: u64,
    pub usd_deducted: f64,
}

/// The books after the balance fell below the backing: bitcoin was spent first, the rest came from the USD side.
pub fn overflow(
    expected_usd: f64,
    backing_sats: u64,
    live_sats: u64,
    price: f64,
) -> Option<Overflow> {
    if backing_sats <= live_sats || !usable_price(price) {
        return None;
    }
    let missing_usd = (backing_sats - live_sats) as f64 / SATS_IN_BTC as f64 * price;
    let usd_deducted = missing_usd.min(expected_usd.max(0.0));
    Some(Overflow {
        expected_usd: expected_usd - usd_deducted,
        backing_sats: live_sats,
        usd_deducted,
    })
}

/// Whether a spend would use sats that already belong to the LSP.
pub fn spend_takes_lsp_sats(channel: &ChannelNumbers, price: f64, spend_sats: u64) -> bool {
    if !matches!(
        stability_action(channel.expected_usd, channel.backing_sats, price),
        StabilityAction::Pay { .. }
    ) {
        return false;
    }
    let bitcoin_sats = channel.receiver_sats.saturating_sub(channel.backing_sats);
    let from_usd_side = spend_sats.saturating_sub(bitcoin_sats) as f64 / SATS_IN_BTC as f64 * price;
    // Spending the USD side lowers its target first; only what goes past the target is the LSP's.
    from_usd_side > channel.expected_usd + SAME_TARGET_USD
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_preview_shows_the_fee_and_what_is_left() {
        let buy = trade_preview(1_000, 100_000.0);
        assert_eq!((buy.amount_usd, buy.fee_usd), (10.0, 0.1));
        assert_eq!((buy.gets_sats, buy.gets_usd), (9_900, 9.9));
        let cent = trade_preview(1, 100_000.0);
        assert_eq!(cent.gets_sats, 9, "rounded down, never up");
        assert_eq!(trade_preview(1_000, 0.0).gets_sats, 0);
        assert_eq!(trade_preview(1_000, f64::NAN).gets_sats, 0);
    }

    const PRICE: f64 = 100_000.0;

    fn channel(
        receiver_sats: u64,
        spendable_sats: u64,
        backing_sats: u64,
        expected_usd: f64,
    ) -> ChannelNumbers {
        ChannelNumbers {
            receiver_sats,
            spendable_sats,
            lsp_sats: 10_000_000,
            backing_sats,
            expected_usd,
        }
    }

    #[test]
    fn the_shared_limits_apply_when_the_lsp_has_enough() {
        let cases: Vec<serde_json::Value> = serde_json::from_str(include_str!(
            "../../tests/fixtures/stabilization-limits.json"
        ))
        .unwrap();
        assert!(cases.len() > 5);
        for case in cases {
            let sats = |key: &str| case[key].as_u64().unwrap();
            let numbers = channel(
                sats("receiver_sats"),
                sats("spendable_sats"),
                sats("backing_sats"),
                case["expected_usd"].as_f64().unwrap(),
            );
            let price = case["price"].as_f64().unwrap();
            let max = sats("max_cents");
            assert_eq!(
                sell_limit(&numbers, price),
                SellLimit {
                    max_cents: max,
                    lsp_limited: false
                },
                "{case}"
            );
            if max > 0 {
                plan_trade(&numbers, Side::Sell, max, price).unwrap();
            }
            let above = plan_trade(&numbers, Side::Sell, max + 1, price);
            assert_eq!(
                above,
                Err(TradeRefusal::AboveLimit(SellLimit {
                    max_cents: max,
                    lsp_limited: false
                })),
                "{case}"
            );
        }
    }

    #[test]
    fn the_lsp_side_must_hold_ten_percent_of_the_usd_side() {
        assert!(lsp_backs(10_000, 100.0, PRICE));
        assert!(!lsp_backs(9_999, 100.0, PRICE));
        assert!(!lsp_backs(10_000, 100.01, PRICE));
        assert!(!lsp_backs(0, 0.01, PRICE));
    }

    #[test]
    fn the_lsp_side_caps_a_sell() {
        let mut numbers = ChannelNumbers {
            lsp_sats: 0,
            ..channel(100_000, 100_000, 0, 0.0)
        };
        let none = SellLimit {
            max_cents: 0,
            lsp_limited: true,
        };
        assert_eq!(sell_limit(&numbers, PRICE), none);
        let refused = plan_trade(&numbers, Side::Sell, 100, PRICE).unwrap_err();
        assert_eq!(refused, TradeRefusal::AboveLimit(none));
        assert_eq!(refused.to_string(), "BTC → USD is unavailable right now. Stable Channels needs more funds on its side of your Lightning account.");

        // $2.00 on the LSP's side carries a USD side of $20.00.
        numbers.lsp_sats = 2_000;
        let limit = sell_limit(&numbers, PRICE);
        assert!(
            limit.lsp_limited && (2_000..=2_030).contains(&limit.max_cents),
            "{limit:?}"
        );
        plan_trade(&numbers, Side::Sell, limit.max_cents, PRICE).unwrap();
        let refused = plan_trade(&numbers, Side::Sell, limit.max_cents + 1, PRICE).unwrap_err();
        assert!(
            refused
                .to_string()
                .ends_with("Limited by Stable Channels’ available funding."),
            "{refused}"
        );

        // USD already held counts toward what the LSP's side has to carry.
        let holding = ChannelNumbers {
            backing_sats: 15_000,
            expected_usd: 15.0,
            ..numbers
        };
        assert!((495..=510).contains(&sell_limit(&holding, PRICE).max_cents));
        // Buying bitcoin back lowers the USD side, so the LSP's side never blocks it.
        plan_trade(
            &ChannelNumbers {
                lsp_sats: 0,
                ..holding
            },
            Side::Buy,
            500,
            PRICE,
        )
        .unwrap();
    }

    #[test]
    fn a_sell_is_planned_with_its_fee_out_of_the_amount() {
        let plan = plan_trade(
            &channel(200_000, 195_000, 50_000, 50.0),
            Side::Sell,
            1_000,
            PRICE,
        )
        .unwrap();
        assert_eq!(
            (plan.old_expected_usd, plan.old_backing_sats),
            (50.0, 50_000)
        );
        assert!((plan.new_expected_usd - 59.9).abs() < 1e-9);
        // The protocol works the fee out from the two targets and drops the part of a sat.
        assert_eq!(plan.fee_msat, 99_000);
        assert!((plan.fee_usd - 0.1).abs() < 1e-9);
        assert_eq!(plan.new_backing_sats, 59_900);
        assert!((plan.amount_btc - 0.0001).abs() < 1e-12);
    }

    #[test]
    fn a_buy_can_empty_the_usd_side() {
        let numbers = channel(200_000, 195_000, 50_000, 50.004);
        let plan = plan_trade(&numbers, Side::Buy, 5_000, PRICE).unwrap();
        assert_eq!(
            (plan.new_expected_usd, plan.new_backing_sats),
            (0.0, 0),
            "less than a cent left is nothing left"
        );
        assert!((plan.amount_btc - 0.000495).abs() < 1e-12);
        assert_eq!(
            plan_trade(&numbers, Side::Buy, 5_001, PRICE),
            Err(TradeRefusal::MoreThanUsd)
        );
    }

    #[test]
    fn a_full_buy_waits_for_a_settlement_that_is_due() {
        // 51,000 sats back $50.00: $1.00 is owed to the LSP and must settle before the USD side closes.
        let owed = channel(200_000, 195_000, 51_000, 50.0);
        assert_eq!(
            plan_trade(&owed, Side::Buy, 5_000, PRICE),
            Err(TradeRefusal::SettlementRequired)
        );
        plan_trade(&owed, Side::Buy, 1_000, PRICE).unwrap();
    }

    #[test]
    fn a_trade_whose_fee_is_less_than_a_sat_is_too_small_unless_it_closes_the_usd_side() {
        let numbers = channel(200_000, 195_000, 5, 0.01);
        let refused = plan_trade(&numbers, Side::Sell, 9, PRICE).unwrap_err();
        assert!(matches!(refused, TradeRefusal::TooSmall { .. }));
        assert_eq!(
            refused.to_string(),
            "This trade is too small. Trade at least $0.11."
        );
        let closing = plan_trade(&numbers, Side::Buy, 1, PRICE).unwrap();
        assert_eq!((closing.new_expected_usd, closing.fee_msat), (0.0, 1));
        assert_eq!(min_trade_usd(PRICE), 0.11);
    }

    #[test]
    fn a_trade_needs_an_amount_a_price_and_room_for_the_fee() {
        let numbers = channel(200_000, 195_000, 50_000, 50.0);
        assert_eq!(
            plan_trade(&numbers, Side::Buy, 0, PRICE),
            Err(TradeRefusal::NoAmount)
        );
        for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                plan_trade(&numbers, Side::Buy, 100, bad),
                Err(TradeRefusal::NoPrice)
            );
        }
        let empty = ChannelNumbers {
            spendable_sats: 9,
            ..numbers
        };
        assert_eq!(
            plan_trade(&empty, Side::Buy, 1_000, PRICE),
            Err(TradeRefusal::FeeAboveBalance)
        );
    }

    #[test]
    fn a_moved_price_needs_a_new_review() {
        assert!(!quote_moved(100_000.0, 100_500.0));
        assert!(quote_moved(100_000.0, 100_501.0));
        assert!(quote_moved(100_000.0, 99_499.0));
        assert!(quote_moved(0.0, 100_000.0));
    }

    #[test]
    fn an_accepted_trade_keeps_a_stability_payment_made_meanwhile() {
        // Buy $10 of $100: 100,000 to 90,000 sats, with payments of either direction in between.
        assert_eq!(
            accepted_backing(90_000, 100_000, 100_000, 100.0, 100.0),
            90_000
        );
        assert_eq!(
            accepted_backing(90_000, 100_000, 80_000, 100.0, 100.0),
            70_000
        );
        assert_eq!(
            accepted_backing(90_000, 100_000, 122_500, 100.0, 100.0),
            112_500
        );
        // A full exit stays at zero, and a rebase never leaves a live target without backing.
        assert_eq!(accepted_backing(0, 100_000, 105_000, 100.0, 100.0), 0);
        assert_eq!(
            accepted_backing(10_000, 100_000, 85_000, 100.0, 100.0),
            10_000
        );
        assert_eq!(
            accepted_backing(90_000, 100_000, 10_000, 100.0, 100.0),
            90_000
        );
        // A send in between moved the target itself.
        assert_eq!(
            accepted_backing(90_000, 100_000, 50_000, 100.0, 50.0),
            90_000
        );
        assert_eq!(
            accepted_backing(90_000, 100_000, 80_000, 100.0, 100.0 + 5e-10),
            70_000
        );
    }

    fn sync(target_usd: f64) -> SyncInput {
        SyncInput {
            target_usd,
            peer_backing: 60_000,
            live_sats: 200_000,
            price: Some(PRICE),
            expected_usd: 50.0,
            backing_sats: 51_000,
            answers_waiting_send: false,
        }
    }

    #[test]
    fn a_sync_moves_the_backing_by_the_change_only() {
        // $1.00 of unsettled drift survives a change of the target.
        assert_eq!(sync_backing(&sync(60.0)), SyncOutcome::Backing(60_999));
        assert_eq!(sync_backing(&sync(40.0)), SyncOutcome::Backing(41_000));
        assert_eq!(
            sync_backing(&SyncInput {
                price: None,
                ..sync(60.0)
            }),
            SyncOutcome::NeedsPrice
        );
        // An LSP decision above the live balance is followed as far as the balance goes.
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 55_000,
                live_sats: 55_000,
                ..sync(60.0)
            }),
            SyncOutcome::Backing(55_000)
        );
        // This balance is not the one the LSP signed for, so the backing still moves by the whole change.
        for live_sats in [55_000, 0] {
            assert_eq!(
                sync_backing(&SyncInput {
                    live_sats,
                    ..sync(60.0)
                }),
                SyncOutcome::Backing(60_999)
            );
        }
    }

    #[test]
    fn a_backing_is_cut_only_to_the_balance_the_lsp_signed_for() {
        let lower = SyncInput {
            live_sats: 30_000,
            ..sync(40.0)
        };
        for (peer_backing, backing) in [
            (30_000, 30_000),
            (30_001, 30_000),
            // The rest is hidden and may come back, or a newer payment took it and its own sync is on the way.
            (30_002, 41_000),
        ] {
            assert_eq!(
                sync_backing(&SyncInput {
                    peer_backing,
                    ..lower
                }),
                SyncOutcome::Backing(backing),
                "{peer_backing}"
            );
        }
    }

    #[test]
    fn the_answer_to_an_open_send_takes_the_lower_backing_unless_a_newer_payment_is_missing() {
        for (target, live_sats, backing) in [
            (60.0, 200_000, 51_000),
            (40.0, 200_000, 45_000),
            // The balance is short, but the LSP's own number is still the lower one.
            (40.0, 30_000, 45_000),
            (60.0, 30_000, 60_999),
        ] {
            let answer = SyncInput {
                peer_backing: if target > 50.0 { 60_000 } else { 45_000 },
                live_sats,
                answers_waiting_send: true,
                ..sync(target)
            };
            assert_eq!(
                sync_backing(&answer),
                SyncOutcome::Backing(backing),
                "${target} beside {live_sats} sats"
            );
        }
    }

    #[test]
    fn a_target_that_falls_by_more_than_the_backing_keeps_what_both_still_hold() {
        // The wallet held fewer sats behind its dollars than the LSP before the LSP lowered the target.
        for (expected, target, own, peer, live, backing) in [
            (5.5, 2.5, 2_500, 2_500, 2_500, 2_500),
            (5.5, 2.5, 2_500, 2_500, 150_000, 2_500),
            (10.0, 1.0, 5_000, 1_000, 150_000, 1_000),
            (10.0, 4.0, 3_000, 4_000, 150_000, 3_000),
        ] {
            let outcome = sync_backing(&SyncInput {
                target_usd: target,
                peer_backing: peer,
                live_sats: live,
                price: Some(100_000.0),
                expected_usd: expected,
                backing_sats: own,
                answers_waiting_send: false,
            });
            assert_eq!(
                outcome,
                SyncOutcome::Backing(backing),
                "${expected} to ${target} beside {live} sats"
            );
        }
    }

    #[test]
    fn a_give_back_brings_the_wallet_to_the_lsps_target() {
        // The LSP's price, then the target, backing and live sats after its cut, then the sats it gives back.
        for (price, target, backing, live, given) in [
            (100_000.0, 900.0, 900_000, 1_000_000, 100_000),
            (102_000.0, 900.0, 900_000, 1_000_000, 98_039),
            (98_000.0, 900.0, 900_000, 1_000_000, 100_000),
            (64_250.5, 412.37, 641_817, 700_000, 31_415),
            (100_000.0, 5.0, 5_000, 50_000, 1),
            (87_431.25, 0.0, 0, 250_000, 114_375),
        ] {
            let outcome = sync_backing(&SyncInput {
                target_usd: target + given as f64 / SATS_IN_BTC as f64 * price,
                peer_backing: backing + given,
                live_sats: live,
                price: Some(price),
                expected_usd: target,
                backing_sats: backing,
                answers_waiting_send: false,
            });
            let SyncOutcome::Backing(moved) = outcome else {
                panic!("{outcome:?} at {price}");
            };
            // Both targets are floored at the wallet's own price, so one sat may differ.
            assert!(
                moved.abs_diff(backing + given) <= 1,
                "{moved} sats at {price}"
            );
            assert!(moved > backing && moved <= live);
        }
    }

    #[test]
    fn an_unchanged_target_keeps_the_backing_without_a_price() {
        let same = SyncInput {
            price: None,
            ..sync(50.0)
        };
        assert_eq!(sync_backing(&same), SyncOutcome::Backing(51_000));
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 40_000,
                live_sats: 40_000,
                ..same
            }),
            SyncOutcome::Backing(40_000)
        );
        assert_eq!(
            sync_backing(&SyncInput {
                live_sats: 40_000,
                ..same
            }),
            SyncOutcome::Backing(51_000)
        );
    }

    #[test]
    fn a_zero_target_takes_the_lowest_backing() {
        let closing = SyncInput {
            price: None,
            ..sync(0.0)
        };
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 0,
                ..closing
            }),
            SyncOutcome::Backing(0)
        );
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 700,
                ..closing
            }),
            SyncOutcome::Backing(700)
        );
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 60_000,
                ..closing
            }),
            SyncOutcome::Backing(51_000)
        );
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 301,
                live_sats: 300,
                ..closing
            }),
            SyncOutcome::Backing(300)
        );
    }

    #[test]
    fn an_absurd_target_from_the_lsp_stops_at_the_live_balance() {
        let absurd = SyncInput {
            target_usd: f64::MAX,
            ..sync(30.0)
        };
        assert_eq!(
            sync_backing(&absurd),
            SyncOutcome::Backing(absurd.live_sats)
        );
    }

    #[test]
    fn an_answer_to_a_waiting_send_takes_the_lowest_backing() {
        let answer = SyncInput {
            price: None,
            answers_waiting_send: true,
            peer_backing: 30_000,
            ..sync(30.0)
        };
        assert_eq!(sync_backing(&answer), SyncOutcome::Backing(30_000));
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 90_000,
                ..answer
            }),
            SyncOutcome::Backing(51_000)
        );
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 20_001,
                live_sats: 20_000,
                ..answer
            }),
            SyncOutcome::Backing(20_000)
        );
        // Without the LSP's own figure it is an ordinary sync.
        assert_eq!(
            sync_backing(&SyncInput {
                peer_backing: 0,
                ..answer
            }),
            SyncOutcome::NeedsPrice
        );
    }

    #[test]
    fn the_lsp_is_paid_only_what_the_backing_gained() {
        assert_eq!(
            stability_action(50.0, 50_000, PRICE),
            StabilityAction::Stable
        );
        assert_eq!(
            stability_action(50.0, 50_249, PRICE),
            StabilityAction::Stable,
            "under 25 cents"
        );
        assert_eq!(
            stability_action(50.0, 50_250, PRICE),
            StabilityAction::Pay { sats: 250 }
        );
        assert_eq!(
            stability_action(50.0, 50_000, 110_000.0),
            StabilityAction::Pay { sats: 4_545 }
        );
        assert_eq!(
            stability_action(50.0, 50_000, 90_000.0),
            StabilityAction::WaitForLsp
        );
        // 25 cents on $300 is under 0.1 %.
        assert_eq!(
            stability_action(300.0, 300_250, PRICE),
            StabilityAction::Stable
        );
        // A closed USD side settles what is left of its backing, and an unset one never pays.
        assert_eq!(
            stability_action(0.0, 1_000, PRICE),
            StabilityAction::Pay { sats: 1_000 }
        );
        assert_eq!(stability_action(0.0, 0, PRICE), StabilityAction::Stable);
        assert_eq!(stability_action(50.0, 0, PRICE), StabilityAction::Stable);
        assert_eq!(
            stability_action(50.0, 60_000, f64::NAN),
            StabilityAction::Stable
        );
    }

    #[test]
    fn a_missing_backing_is_rebuilt_from_the_target() {
        assert_eq!(unset_backing(50.0, 0, 200_000, PRICE), Some(50_000));
        assert_eq!(unset_backing(50.0, 0, 30_000, PRICE), Some(30_000));
        assert_eq!(unset_backing(50.0, 1, 200_000, PRICE), None);
        assert_eq!(unset_backing(0.0, 0, 200_000, PRICE), None);
        assert_eq!(unset_backing(50.0, 0, 0, PRICE), None);
        assert_eq!(unset_backing(50.0, 0, 200_000, 0.0), None);
    }

    #[test]
    fn a_credit_goes_toward_the_target_and_the_rest_is_bitcoin() {
        assert_eq!(stability_credit(45_000, 50.0, PRICE, 3_000), Some(48_000));
        assert_eq!(stability_credit(45_000, 50.0, PRICE, 9_000), Some(50_000));
        assert_eq!(stability_credit(52_000, 50.0, PRICE, 3_000), Some(52_000));
        assert_eq!(stability_credit(45_000, 50.0, 0.0, 3_000), None);
        assert_eq!(stability_credit(45_000, 50.0, PRICE, 0), None);
    }

    #[test]
    fn a_spend_beyond_bitcoin_lowers_the_usd_side() {
        assert_eq!(overflow(50.0, 50_000, 50_000, PRICE), None);
        assert_eq!(overflow(50.0, 50_000, 40_000, 0.0), None);
        let cut = overflow(50.0, 50_000, 40_000, PRICE).unwrap();
        assert_eq!(
            (cut.expected_usd, cut.backing_sats, cut.usd_deducted),
            (40.0, 40_000, 10.0)
        );
        let all = overflow(5.0, 50_000, 10_000, PRICE).unwrap();
        assert_eq!(
            (all.expected_usd, all.backing_sats, all.usd_deducted),
            (0.0, 10_000, 5.0)
        );
    }

    #[test]
    fn sats_owed_to_the_lsp_cannot_be_spent() {
        // $10.00 of USD held by 20,000 sats: $10.00 of it belongs to the LSP.
        let owed = channel(50_000, 50_000, 20_000, 10.0);
        assert!(!spend_takes_lsp_sats(&owed, PRICE, 30_000));
        assert!(!spend_takes_lsp_sats(&owed, PRICE, 40_000));
        assert!(spend_takes_lsp_sats(&owed, PRICE, 40_002));
        assert!(!spend_takes_lsp_sats(
            &channel(50_000, 50_000, 10_000, 10.0),
            PRICE,
            50_000
        ));
    }
}
