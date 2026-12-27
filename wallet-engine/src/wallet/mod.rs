//! The wallet itself: it turns node events and the periodic check into changes of the books.

mod closing;
mod incoming;
mod lost;
mod moves;
mod onchain;
mod opening;
mod send;
mod stability;
mod trade;

pub use closing::{CloseRefusal, CloseReview, Closing, ClosingStep};
pub(crate) use lost::ASK_PROVIDER;
pub use moves::{MoveKind, MoveRefusal, Moving};
pub use opening::{own_lsp, OpenBlock, OpenOffer, OpenRefusal, Opening};
pub use send::{PaidFrom, SendReview};
pub use trade::TradePlaced;

use crate::explorer::Answers;
use crate::node::*;
use crate::price::PriceSource;
use crate::receive::{self, ReceiveOptions};
use crate::snapshot::{
    channel_snapshot, last_price, Notice, ShownPrice, WalletSnapshot, BACKED_UP,
};
use crate::store::{trades, Books, Opened, Result, WalletDb};
use serde_json::json;
use stable_channels::audit::audit_event;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// Unix seconds.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn unix_now() -> i64 {
    let since_1970 = SystemTime::now().duration_since(UNIX_EPOCH);
    since_1970.map_or(0, |time| time.as_secs() as i64)
}

/// The most events one call handles, so a request never waits behind a long queue.
const EVENTS_AT_ONCE: usize = 50;

/// Owns every change of the books. One thread calls it, so two changes never overlap.
pub struct Wallet {
    node: Arc<dyn Lightning>,
    db: Arc<WalletDb>,
    prices: Arc<dyn PriceSource>,
    clock: Clock,
    lsp_node_id: String,
    notices: Vec<Notice>,
    event_failures: u32,
    events_wait_until: i64,
    /// What the explorers last said a transaction should pay, in sat/vB.
    fee_rate: Option<f64>,
    look_now: bool,
    /// Every explorer said that it does not know the opening's transaction.
    opening_unseen: bool,
    /// Since when the node does not list the channel that is in the books.
    missing_since: Option<i64>,
    started_at: i64,
    /// The last move that was asked for since then.
    asked_move: Option<i64>,
    /// Only a new start may go on from here.
    ended: bool,
}

impl Wallet {
    pub fn new(
        node: Arc<dyn Lightning>,
        db: Arc<WalletDb>,
        prices: Arc<dyn PriceSource>,
        clock: Clock,
        lsp_node_id: String,
    ) -> Result<Self> {
        db.bind_node(&node.node_id())?;
        let started_at = clock();
        Ok(Self {
            node,
            db,
            prices,
            clock,
            lsp_node_id,
            notices: Vec::new(),
            event_failures: 0,
            events_wait_until: 0,
            fee_rate: None,
            look_now: false,
            opening_unseen: false,
            missing_since: None,
            started_at,
            asked_move: None,
            ended: false,
        })
    }

    pub fn has_ended(&self) -> bool {
        self.ended
    }

    /// Works through some of the node's waiting events and returns how many are done.
    pub fn handle_events(&mut self) -> usize {
        let mut done = 0;
        while done < EVENTS_AT_ONCE && self.now() >= self.events_wait_until {
            let Some(event) = self.node.next_event() else {
                break;
            };
            // An event is acknowledged only once it is saved; until then the node hands it out again.
            let saved = self
                .handle(&event)
                .map_err(|error| error.to_string())
                .and_then(|()| self.node.event_handled());
            match saved {
                Ok(()) => {
                    self.event_failures = 0;
                    done += 1;
                    self.run("apply_saved_work", Self::apply_saved_work);
                }
                Err(error) => {
                    self.event_failures += 1;
                    self.events_wait_until = self.now() + retry_wait(self.event_failures);
                    audit_event(
                        "EVENT_NOT_SAVED",
                        json!({"event": format!("{event:?}"), "error": error, "failures": self.event_failures}),
                    );
                }
            }
        }
        done
    }

    /// The periodic check.
    pub fn tick(&mut self) {
        // One failing step must not keep the next ones from running.
        let steps: [(&str, fn(&mut Self) -> Result<()>); 14] = [
            ("adopt_channel", Self::adopt_channel),
            ("remember_seen", |wallet| wallet.remember_seen()),
            ("settle_lost", Self::settle_lost),
            ("settle_opening", Self::settle_opening),
            ("settle_closes", Self::settle_closes),
            ("settle_moves", Self::settle_moves),
            ("record_onchain", Self::record_onchain),
            ("resolve_stability", |wallet| wallet.resolve_stability()),
            ("resolve_sends", Self::resolve_sends),
            ("apply_saved_work", Self::apply_saved_work),
            ("resolve_trade", Self::resolve_trade),
            ("repair_overflow", |wallet| wallet.repair_overflow()),
            ("rebuild_backing", |wallet| wallet.rebuild_backing()),
            ("check_stability", |wallet| wallet.check_stability()),
        ];
        for (name, step) in steps {
            self.run(name, step);
        }
    }

    /// Runs a step whose work is already saved: if it fails, the next check tries again.
    fn run(&mut self, name: &str, step: fn(&mut Self) -> Result<()>) {
        if let Err(error) = step(self) {
            audit_event(
                "CHECK_FAILED",
                json!({"step": name, "error": error.to_string()}),
            );
        }
    }

    pub fn snapshot(&self) -> Result<WalletSnapshot> {
        let onchain = self.onchain_now()?;
        let channel = self
            .open_channel()?
            .map(|(books, live)| channel_snapshot(&books, Some(&live), self.prices.trusted()));
        let in_channel = channel
            .as_ref()
            .map_or(0, |channel| channel.usd_sats + channel.btc_sats);
        let closing_sats = self.closing_sats()?;
        let moving_sats = self.moving_in_sats()? + self.opening_sats()?;
        Ok(WalletSnapshot {
            price: self.shown_price()?,
            price_waits: self.prices.last_known().is_none(),
            total_sats: in_channel + onchain.total_sats + closing_sats + moving_sats,
            channel,
            onchain,
            closing_sats,
            height: self.node.height(),
            moving: self.moving()?,
            open_offer: self.open_offer()?,
            opening: self.opening()?,
            closing: self.closing()?,
            lsp_connected: self.node.lsp_connected(),
            receive: self.receive_options(),
            backed_up: self.db.meta(BACKED_UP)?.is_some(),
            open_trade: match self.db.books()? {
                Some(books) => self
                    .db
                    .read(|conn| trades::open_trade(conn, &books.user_channel_id))?,
                None => None,
            },
        })
    }

    /// Asks for a look at the chain without waiting for the next round.
    pub fn look_at_the_chain(&mut self) {
        self.look_now = true;
    }

    pub fn take_look_now(&mut self) -> bool {
        std::mem::take(&mut self.look_now)
    }

    /// Takes over what the explorers said and what the node read meanwhile.
    pub fn learn_from_the_chain(&mut self, answers: Answers) {
        if let Err(error) = self.chain_answers(answers) {
            audit_event("CHAIN_NOT_SAVED", json!({"error": error.to_string()}));
        }
        self.run("settle_closes", Self::settle_closes);
        self.run("record_onchain", Self::record_onchain);
    }

    pub fn trusted_price(&self) -> Option<f64> {
        self.prices.trusted()
    }

    pub fn receive_options(&self) -> ReceiveOptions {
        // A first payment would open a second account beside this one.
        if self.db.open_opening().is_ok_and(|open| open.is_some()) {
            return ReceiveOptions::NotReady;
        }
        receive::options(
            &self.node.channels(),
            &self.lsp_node_id,
            self.prices.trusted(),
        )
    }

    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    fn handle(&mut self, event: &NodeEvent) -> Result<()> {
        match event {
            NodeEvent::ChannelReady { .. } => {
                self.adopt_channel()?;
                // A close can come before the next check and must know the new funding.
                self.remember_seen()?;
                self.settle_opening()?;
                self.settle_moves()
            }
            NodeEvent::SpliceNegotiated {
                user_channel_id,
                funding,
            } => self.splice_negotiated(user_channel_id, funding),
            NodeEvent::SpliceFailed { user_channel_id } => self.splice_failed(user_channel_id),
            NodeEvent::ChannelPending {
                user_channel_id,
                funding,
            } => self.channel_pending(user_channel_id, funding),
            NodeEvent::ChannelClosed {
                user_channel_id,
                channel_id,
                agreed,
                reason,
            } => {
                if self.opening_closed(user_channel_id, channel_id, *agreed, reason)? {
                    return Ok(());
                }
                self.channel_closed(user_channel_id, *agreed, reason)
            }
            NodeEvent::PaymentSucceeded {
                payment_id,
                fee_msat,
            } => {
                if self.stability_landed(payment_id)? || self.trade_fee_paid(payment_id)? {
                    return Ok(());
                }
                self.payment_sent(payment_id, *fee_msat)
            }
            NodeEvent::PaymentFailed { payment_id, reason } => {
                if self.stability_failed(payment_id)?
                    || self.trade_fee_failed(payment_id, reason.as_deref())?
                {
                    return Ok(());
                }
                self.payment_failed(payment_id)
            }
            NodeEvent::PaymentReceived {
                payment_id,
                amount_msat,
                records,
            } => self.payment_received(payment_id, *amount_msat, records),
            other => {
                audit_event("NODE_EVENT", json!({"event": format!("{other:?}")}));
                Ok(())
            }
        }
    }

    /// Starts books for the ready channel with our LSP, also when its event was missed.
    fn adopt_channel(&mut self) -> Result<()> {
        let channels = self.node.channels();
        let Some(channel) = channels
            .iter()
            .find(|channel| channel.ready && channel.counterparty == self.lsp_node_id)
        else {
            return Ok(());
        };
        let books = Books {
            user_channel_id: channel.user_channel_id.clone(),
            channel_id: channel.channel_id.clone(),
            lsp_node_id: self.lsp_node_id.clone(),
            expected_usd: 0.0,
            backing_sats: 0,
            sync_version: 0,
            receiver_sats: channel.receiver_sats,
            last_price: self.prices.last_known().unwrap_or(0.0),
            last_payment_at: 0,
        };
        if self.db.open_books(&books, self.now())? == Opened::New {
            self.notices.push(Notice::ChannelOpened);
            self.remember_seen()?;
        }
        Ok(())
    }

    fn remember_seen(&self) -> Result<()> {
        if let Some((books, live)) = self.open_channel()? {
            self.db.remember_seen(
                &books.user_channel_id,
                live.receiver_sats,
                self.prices.last_known(),
                live.funding.as_ref(),
            )?;
        }
        Ok(())
    }

    /// The books and the node's view of the same channel; None unless both are there.
    fn open_channel(&self) -> Result<Option<(Books, ChannelView)>> {
        let Some(books) = self.db.books()? else {
            return Ok(None);
        };
        let live = self
            .node
            .channels()
            .into_iter()
            .find(|channel| channel.user_channel_id == books.user_channel_id);
        Ok(live.map(|live| (books, live)))
    }

    fn shown_price(&self) -> Result<Option<ShownPrice>> {
        let trusted = self
            .prices
            .trusted()
            .map(|usd| ShownPrice { usd, trusted: true });
        let known = trusted.or(self.prices.last_known().map(|usd| ShownPrice {
            usd,
            trusted: false,
        }));
        match known {
            Some(price) => Ok(Some(price)),
            None => last_price(&self.db),
        }
    }

    fn now(&self) -> i64 {
        (self.clock)()
    }
}

/// Seconds before an event that could not be saved is tried again.
fn retry_wait(failures: u32) -> i64 {
    (1i64 << (failures.clamp(1, 6) - 1)).min(30)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::fake::{channel_closed, lsp_channel, FakeNode, LSP};
    use crate::price::ManualPrice;
    use crate::store::{Change, StoreError};
    use std::sync::atomic::{AtomicI64, Ordering};

    pub const START: i64 = 1_800_000_000;

    /// A wallet on a fake node with $50.00 held by 50,000 of its 200,000 sats, at $100,000.
    pub struct Rig {
        pub node: Arc<FakeNode>,
        pub db: Arc<WalletDb>,
        pub price: Arc<ManualPrice>,
        pub now: Arc<AtomicI64>,
        pub wallet: Wallet,
    }

    impl Rig {
        pub fn empty() -> Self {
            let node = Arc::new(FakeNode::default());
            let db = Arc::new(WalletDb::open_in_memory().unwrap());
            let price = Arc::new(ManualPrice::new(100_000.0));
            let now = Arc::new(AtomicI64::new(START));
            node.with(|state| {
                state.last_chain_check = Some(START as u64);
                state.lsp_connected = true;
            });
            let wallet = Self::wallet(&node, &db, &price, &now);
            Self {
                node,
                db,
                price,
                now,
                wallet,
            }
        }

        pub fn with_channel() -> Self {
            let mut rig = Self::empty();
            rig.node
                .with(|state| state.channels.push(lsp_channel(200_000, 500_000)));
            rig.push(NodeEvent::ChannelReady {
                user_channel_id: "7".to_string(),
            });
            rig.set_books(50.0, 50_000);
            rig.wallet.take_notices();
            rig
        }

        fn wallet(
            node: &Arc<FakeNode>,
            db: &Arc<WalletDb>,
            price: &Arc<ManualPrice>,
            now: &Arc<AtomicI64>,
        ) -> Wallet {
            let clock = now.clone();
            let clock: Clock = Arc::new(move || clock.load(Ordering::Relaxed));
            Wallet::new(
                node.clone(),
                db.clone(),
                price.clone(),
                clock,
                LSP.to_string(),
            )
            .unwrap()
        }

        /// The app starts again on the same data.
        pub fn restart(&mut self) {
            self.wallet = Self::wallet(&self.node, &self.db, &self.price, &self.now);
        }

        pub fn set_books(&self, expected_usd: f64, backing_sats: u64) {
            self.db
                .change_books("7", "TEST_SETUP", self.time(), |_, books| {
                    books.expected_usd = expected_usd;
                    books.backing_sats = backing_sats;
                    Ok(Change::Write((), serde_json::Value::Null))
                })
                .unwrap();
        }

        pub fn time(&self) -> i64 {
            self.now.load(Ordering::Relaxed)
        }

        pub fn wait(&self, seconds: i64) {
            let now = self.now.fetch_add(seconds, Ordering::Relaxed) + seconds;
            self.node
                .with(|state| state.last_chain_check = Some(now as u64));
        }

        pub fn push(&mut self, event: NodeEvent) {
            self.node.push(event);
            self.wallet.handle_events();
        }

        pub fn books(&self) -> Books {
            self.db.books().unwrap().unwrap()
        }

        /// Both sides signed a new size of the channel, which is not final yet.
        pub fn splice(&mut self, byte: &str) {
            self.push(NodeEvent::SpliceNegotiated {
                user_channel_id: "7".to_string(),
                funding: crate::fake::outpoint(byte, 1),
            });
        }

        /// The new size is final.
        pub fn splice_final(&mut self, byte: &str, receiver_sats: u64) {
            self.node.set_balance(receiver_sats);
            let funding = crate::fake::outpoint(byte, 1);
            self.node
                .with(|state| state.channels[0].funding = Some(funding));
            self.wallet.tick();
        }

        /// The USD target and the sats that hold it.
        pub fn sides(&self) -> (f64, u64) {
            let books = self.books();
            (books.expected_usd, books.backing_sats)
        }

        pub fn unhandled(&self) -> usize {
            self.node.state.lock().unwrap().events.len()
        }
    }

    #[test]
    fn a_ready_channel_opens_the_books_once() {
        let mut rig = Rig::empty();
        rig.node
            .with(|state| state.channels.push(lsp_channel(200_000, 500_000)));
        let ready = NodeEvent::ChannelReady {
            user_channel_id: "7".to_string(),
        };
        rig.push(ready.clone());
        let books = rig.books();
        assert_eq!(
            (books.expected_usd, books.backing_sats, books.receiver_sats),
            (0.0, 0, 200_000)
        );
        assert_eq!(
            (books.channel_id, books.lsp_node_id),
            ("aa".repeat(32), LSP.to_string())
        );
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelOpened]);
        rig.set_books(50.0, 50_000);
        rig.push(ready);
        assert_eq!(rig.sides(), (50.0, 50_000));
        assert_eq!(rig.wallet.take_notices(), []);
        assert_eq!(rig.unhandled(), 0);
    }

    #[test]
    fn a_channel_with_someone_else_gets_no_books() {
        let mut rig = Rig::empty();
        let stranger = ChannelView {
            counterparty: "03other".to_string(),
            ..lsp_channel(200_000, 0)
        };
        rig.node.with(|state| state.channels.push(stranger));
        rig.push(NodeEvent::ChannelReady {
            user_channel_id: "7".to_string(),
        });
        rig.wallet.tick();
        assert_eq!(rig.db.books().unwrap(), None);
        assert_eq!(rig.unhandled(), 0);
    }

    #[test]
    fn a_channel_whose_event_was_missed_gets_its_books_at_the_next_check() {
        let mut rig = Rig::empty();
        rig.node.with(|state| {
            state.channels.push(ChannelView {
                ready: false,
                ..lsp_channel(0, 0)
            })
        });
        rig.wallet.tick();
        assert_eq!(rig.db.books().unwrap(), None, "not while it is opening");
        rig.node
            .with(|state| state.channels[0] = lsp_channel(200_000, 500_000));
        rig.wallet.tick();
        assert_eq!(rig.books().receiver_sats, 200_000);
    }

    #[test]
    fn a_closed_channel_closes_the_books() {
        let mut rig = Rig::with_channel();
        rig.node.with(|state| state.channels.clear());
        rig.push(channel_closed("7", true));
        assert_eq!(rig.db.books().unwrap(), None);
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
        assert_eq!(rig.wallet.snapshot().unwrap().channel, None);
        rig.push(channel_closed("7", true));
        assert_eq!(rig.wallet.take_notices(), []);
    }

    #[test]
    fn an_event_is_acknowledged_only_after_it_is_saved() {
        let mut rig = Rig::with_channel();
        rig.db
            .read(|conn| Ok(conn.execute_batch("PRAGMA query_only = ON")?))
            .unwrap();
        rig.push(channel_closed("7", true));
        assert_eq!(rig.unhandled(), 1);
        // Tried again after 1 s, then 2 s, not on every call.
        rig.db
            .read(|conn| Ok(conn.execute_batch("PRAGMA query_only = OFF")?))
            .unwrap();
        rig.wallet.handle_events();
        assert_eq!(rig.unhandled(), 1);
        rig.wait(1);
        rig.wallet.handle_events();
        assert_eq!(rig.unhandled(), 0);
        assert_eq!(rig.db.books().unwrap(), None);
    }

    #[test]
    fn the_wait_after_a_failed_save_doubles_up_to_half_a_minute() {
        assert_eq!([1, 2, 3, 5, 6, 60].map(retry_wait), [1, 2, 4, 16, 30, 30]);
    }

    #[test]
    fn a_lost_acknowledgement_changes_nothing_twice() {
        let mut rig = Rig::with_channel();
        rig.node.with(|state| state.lost_acks = 1);
        rig.push(channel_closed("7", true));
        assert_eq!(rig.unhandled(), 1);
        assert_eq!(rig.wallet.take_notices(), [Notice::ChannelClosed]);
        rig.restart();
        rig.wallet.handle_events();
        assert_eq!(rig.unhandled(), 0);
        assert_eq!(rig.wallet.take_notices(), []);
    }

    #[test]
    fn the_snapshot_parts_add_up_to_the_balance() {
        let rig = Rig::with_channel();
        rig.node.with(|state| {
            state.onchain = OnchainView {
                total_sats: 30_000,
                spendable_sats: 5_000,
            };
            state.closing_parts = vec![ClosingPart {
                channel_id: None,
                sats: 2_000,
                state: ClosingState::Sweep { txid: None },
            }];
        });
        let snapshot = rig.wallet.snapshot().unwrap();
        let channel = snapshot.channel.unwrap();
        assert_eq!(
            (channel.usd, channel.usd_sats, channel.btc_sats),
            (50.0, 50_000, 150_000)
        );
        assert_eq!(channel.usd_sats + channel.btc_sats, 200_000);
        assert_eq!(
            (snapshot.closing_sats, snapshot.total_sats),
            (2_000, 232_000)
        );
        assert_eq!(
            snapshot.price,
            Some(ShownPrice {
                usd: 100_000.0,
                trusted: true
            })
        );
        assert_eq!(channel.buy_max_cents, 5_000);
        assert!(channel.sell_limit.max_cents > 14_000);
        assert!(snapshot.lsp_connected);
        assert_eq!(
            snapshot.receive,
            ReceiveOptions::Channel { max_sats: 500_000 }
        );
    }

    #[test]
    fn the_snapshot_says_what_can_be_received() {
        let rig = Rig::empty();
        let receive = || rig.wallet.snapshot().unwrap().receive;
        assert_eq!(
            receive(),
            ReceiveOptions::FirstPayment {
                max_sats: Some(100_000)
            }
        );
        rig.price.set(None);
        assert_eq!(receive(), ReceiveOptions::FirstPayment { max_sats: None });
        rig.node.with(|state| {
            state.channels.push(ChannelView {
                ready: false,
                ..lsp_channel(0, 0)
            })
        });
        assert_eq!(receive(), ReceiveOptions::NotReady);
        assert_eq!(WalletSnapshot::default().receive, ReceiveOptions::NotReady);
    }

    #[test]
    fn a_stale_price_is_shown_but_offers_no_trade() {
        let rig = Rig::with_channel();
        rig.price.set(None);
        let snapshot = rig.wallet.snapshot().unwrap();
        assert_eq!(
            snapshot.price,
            Some(ShownPrice {
                usd: 100_000.0,
                trusted: false
            })
        );
        let channel = snapshot.channel.unwrap();
        assert_eq!(channel.sell_limit.max_cents, 0);
        assert_eq!(channel.usd, 50.0);
    }

    #[test]
    fn the_price_of_the_last_time_stands_in_until_there_is_a_new_one() {
        let rig = Rig::empty();
        rig.price.forget();
        assert_eq!(rig.wallet.snapshot().unwrap().price, None);
        let before = WalletSnapshot {
            price: Some(ShownPrice {
                usd: 90_000.0,
                trusted: true,
            }),
            ..WalletSnapshot::default()
        };
        before.remember(&rig.db).unwrap();
        let old = ShownPrice {
            usd: 90_000.0,
            trusted: false,
        };
        let shown = || {
            let now = rig.wallet.snapshot().unwrap();
            (now.price.unwrap(), now.price_waits)
        };
        assert_eq!(shown(), (old, true));
        let new = |trusted| ShownPrice {
            usd: 100_000.0,
            trusted,
        };
        rig.price.set(Some(100_000.0));
        assert_eq!(shown(), (new(true), false));
        rig.price.set(None);
        assert_eq!(shown(), (new(false), false));
    }

    #[test]
    fn the_last_balance_shows_before_the_node_is_up() {
        let mut rig = Rig::with_channel();
        rig.node.set_balance(190_000);
        rig.wallet.tick();
        let snapshot = WalletSnapshot::before_start(&rig.db, None).unwrap();
        let channel = snapshot.channel.unwrap();
        assert_eq!((channel.usd_sats, channel.btc_sats), (50_000, 140_000));
        assert!(!channel.ready && !snapshot.lsp_connected);
        assert_eq!(snapshot.total_sats, 190_000);
        assert_eq!(
            snapshot.price,
            Some(ShownPrice {
                usd: 100_000.0,
                trusted: false
            })
        );
        assert_eq!(
            WalletSnapshot::before_start(&WalletDb::open_in_memory().unwrap(), None).unwrap(),
            WalletSnapshot::default()
        );
    }

    #[test]
    fn a_wallet_never_opens_the_books_of_other_words() {
        let rig = Rig::with_channel();
        rig.db.set_meta("node_id", "02someone").unwrap();
        let clock: Clock = Arc::new(|| START);
        let other = Wallet::new(
            rig.node.clone(),
            rig.db.clone(),
            rig.price.clone(),
            clock,
            LSP.to_string(),
        );
        assert!(matches!(other, Err(StoreError::OtherWallet)));
    }
}
