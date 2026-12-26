//! What the screen shows. It is a copy: nothing here can change the wallet.

use crate::money::{floor_cents, sell_limit, ChannelNumbers, SellLimit, Side};
use crate::node::{Broken, ChannelView, OnchainView, Outpoint};
use crate::receive::ReceiveOptions;
use crate::store::trades::Trade;
use crate::store::{Books, Result, WalletDb};
use crate::wallet::{Closing, MoveKind, Moving, OpenOffer, Opening};

/// Set once the recovery words are known to be written down.
pub(crate) const BACKED_UP: &str = "backed_up";
const LAST_TOTAL: &str = "last_total_sats";
const LAST_PRICE: &str = "last_price";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShownPrice {
    pub usd: f64,
    /// False while the feeds are down: good enough to look at, not to trade on.
    pub trusted: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ChannelSnapshot {
    pub ready: bool,
    pub usable: bool,
    /// The dollars that stay the same whatever bitcoin does.
    pub usd: f64,
    pub usd_sats: u64,
    pub btc_sats: u64,
    pub spendable_sats: u64,
    /// The largest payment the wallet can receive over Lightning.
    pub receivable_sats: u64,
    pub sell_limit: SellLimit,
    pub buy_max_cents: u64,
    pub channel_id: String,
    /// Both sides together.
    pub capacity_sats: u64,
    /// The part of the wallet's balance that stays in the channel until it closes.
    pub reserve_sats: u64,
    pub funding: Option<Outpoint>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct WalletSnapshot {
    pub price: Option<ShownPrice>,
    /// No price has arrived since the wallet started, so the one above is from before.
    pub price_waits: bool,
    /// Everything the wallet owns, in the channel and on-chain.
    pub total_sats: u64,
    pub channel: Option<ChannelSnapshot>,
    pub onchain: OnchainView,
    /// On its way back from a closed channel; part of the total, but not of the on-chain wallet yet.
    pub closing_sats: u64,
    /// The newest block, to count the confirmations of a payment.
    pub height: u32,
    /// A move between the chain and the channel that is not final yet.
    pub moving: Option<Moving>,
    pub open_offer: OpenOffer,
    /// An account that is being opened with on-chain money.
    pub opening: Option<Opening>,
    /// An account whose money is on its way back to the on-chain wallet.
    pub closing: Option<Closing>,
    pub lsp_connected: bool,
    /// The trade whose result is not known yet.
    pub open_trade: Option<Trade>,
    pub receive: ReceiveOptions,
    /// The user has written down the recovery words, or came with them.
    pub backed_up: bool,
}

/// Something that just happened, told once.
#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    /// The node broke and is started again.
    NodeBroke {
        why: Broken,
    },
    ChannelOpened,
    ChannelClosed,
    PaymentReceived {
        sats: u64,
    },
    PaymentSent {
        sats: u64,
    },
    /// The payment did not arrive, and its sats are back.
    PaymentNotSent {
        sats: u64,
    },
    TradeAccepted {
        side: Side,
        amount_usd: f64,
    },
    /// The LSP said no; the text is the wallet's own.
    TradeRejected {
        message: String,
    },
    /// The request never reached the LSP.
    TradeFailed {
        message: String,
    },
    /// Bitcoin is on its way to the on-chain wallet.
    DepositSeen {
        sats: u64,
    },
    MoveDone {
        kind: MoveKind,
        sats: u64,
    },
    /// Nothing was moved.
    MoveFailed {
        kind: MoveKind,
        sats: u64,
    },
    /// The account did not open; the text says why and that nothing was lost.
    OpeningFailed {
        message: String,
    },
    /// Money of an account from before this wallet was restored; it is on its way to the on-chain wallet.
    MoneyFound {
        sats: u64,
    },
    /// No answer yet. The trade must not be placed again.
    TradeUncertain,
}

impl WalletSnapshot {
    /// Keeps what the screen shows for the next start.
    pub(crate) fn remember(&self, db: &WalletDb) -> Result<()> {
        let price = self.price.map(|price| price.usd.to_string());
        for (key, now) in [
            (LAST_TOTAL, Some(self.total_sats.to_string())),
            (LAST_PRICE, price),
        ] {
            let Some(now) = now else { continue };
            if db.meta(key)?.as_ref() != Some(&now) {
                db.set_meta(key, &now)?;
            }
        }
        Ok(())
    }

    /// The last balance and price from the database, for the time before the node answers.
    pub fn before_start(db: &WalletDb, price: Option<ShownPrice>) -> Result<Self> {
        let backed_up = db.meta(BACKED_UP)?.is_some();
        let price = match price {
            Some(price) => Some(price),
            None => last_price(db)?,
        };
        let total = db.meta(LAST_TOTAL)?.and_then(|text| text.parse().ok());
        let Some(books) = db.books()? else {
            return Ok(Self {
                price,
                total_sats: total.unwrap_or(0),
                backed_up,
                ..Self::default()
            });
        };
        Ok(Self {
            price,
            total_sats: total.unwrap_or(books.receiver_sats),
            channel: Some(channel_snapshot(&books, None, None)),
            backed_up,
            ..Self::default()
        })
    }
}

/// The last price that was shown. It is old, so it never moves money.
pub(crate) fn last_price(db: &WalletDb) -> Result<Option<ShownPrice>> {
    let saved = db.meta(LAST_PRICE)?.and_then(|text| text.parse().ok());
    let usd: Option<f64> = match saved {
        Some(usd) => Some(usd),
        None => db.books()?.map(|books| books.last_price),
    };
    Ok(usd
        .filter(|usd| usd.is_finite() && *usd > 0.0)
        .map(|usd| ShownPrice {
            usd,
            trusted: false,
        }))
}

/// `live` is the node's view of the channel; without it the last seen balance stands in.
pub fn channel_snapshot(
    books: &Books,
    live: Option<&ChannelView>,
    price: Option<f64>,
) -> ChannelSnapshot {
    let receiver_sats = live.map_or(books.receiver_sats, |channel| channel.receiver_sats);
    let usd_sats = books.backing_sats.min(receiver_sats);
    let no_trade = SellLimit {
        max_cents: 0,
        lsp_limited: false,
    };
    ChannelSnapshot {
        ready: live.is_some_and(|channel| channel.ready),
        usable: live.is_some_and(|channel| channel.usable),
        usd: books.expected_usd,
        usd_sats,
        btc_sats: receiver_sats - usd_sats,
        spendable_sats: live.map_or(0, |channel| channel.spendable_sats),
        receivable_sats: live.map_or(0, |channel| channel.lsp_sats),
        sell_limit: match (live, price) {
            (Some(channel), Some(price)) => sell_limit(&numbers(books, channel), price),
            _ => no_trade,
        },
        buy_max_cents: floor_cents(books.expected_usd),
        channel_id: books.channel_id.clone(),
        capacity_sats: live.map_or(0, |channel| channel.value_sats),
        reserve_sats: live.map_or(0, |channel| {
            channel.receiver_sats.saturating_sub(channel.spendable_sats)
        }),
        funding: live.and_then(|channel| channel.funding.clone()),
    }
}

pub fn numbers(books: &Books, channel: &ChannelView) -> ChannelNumbers {
    ChannelNumbers {
        receiver_sats: channel.receiver_sats,
        spendable_sats: channel.spendable_sats,
        lsp_sats: channel.lsp_sats,
        backing_sats: books.backing_sats,
        expected_usd: books.expected_usd,
    }
}
