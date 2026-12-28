//! The wallet inside the app: opens the engine, follows it and stops it.

pub mod amounts;
pub mod background;
pub mod backup;
pub mod bar;
pub mod chart;
pub mod close;
#[cfg(test)]
pub mod fixtures;
pub mod history;
pub mod home;
pub mod intro;
pub mod lsp;
pub mod onchain;
pub mod receive;
pub mod restore;
pub mod scan;
pub mod send;
pub mod settings;
pub mod trade;
pub mod words;

use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{oneshot, Notify};
use wallet_engine::config::EngineConfig;
use wallet_engine::engine::{Engine, OpenError, OpenMode, Phase, WalletHandle};
use wallet_engine::history::PriceHistory;
use wallet_engine::lock::LockError;
use wallet_engine::money::Side as TradeSide;
use wallet_engine::node::Broken;
use wallet_engine::price::{LivePrice, PriceSource};
use wallet_engine::seed::{SeedError, SeedVault};
use wallet_engine::snapshot::{Notice, ShownPrice, WalletSnapshot};
use wallet_engine::store::payments::Payment;
use wallet_engine::store::trades::Trade;
use wallet_engine::store::StoreError;
use wallet_engine::wallet::MoveKind;

use self::intro::Intro;
use self::backup::Backup;
use self::close::CloseForm;
use self::background::AtLogin;
use self::lsp::{LspForm, Provider};
use self::onchain::Confirm;
use self::receive::ReceiveForm;
use self::restore::RestoreForm;
use self::send::SendForm;
use self::settings::Setting;
use self::trade::TradeForm;
use crate::format::{format_amount_sats, format_usd};
use crate::lock::LockCtx;
use crate::platform::aside;
use crate::shell::{Dot, Side};
use crate::state::{AppCtx, ConnectionStatus, DisplayUnit};

#[derive(Clone, PartialEq, Debug)]
pub enum WalletState {
	/// There is none on this computer.
	None,
	Opening,
	Open(Phase),
	NotOpened(Problem),
	Closing,
}

/// How the wallet came to this computer, until it runs for the first time.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fresh {
	Created,
	Restored,
}

/// Why the wallet is not open and what helps.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Problem {
	pub title: &'static str,
	pub text: String,
	pub retry: bool,
	pub restore: bool,
	/// Set the damaged data aside and make it anew.
	pub repair: bool,
}

pub fn problem(error: &OpenError) -> Problem {
	const WORDS_HELP: &str = "Restore the wallet with your recovery phrase. Your bitcoin is still yours.";
	let folder = |error: &std::io::Error| {
		let text = format!("Check that the disk is not full and that you may write to it, then try again. Your bitcoin is safe. ({error})");
		("The wallet's folder can't be used", text, true, false)
	};
	let (title, text, retry, restore) = match error {
		OpenError::Lock(LockError::AlreadyOpen) => {
			("The wallet is already open", "Another copy of Stable Channels uses it. Close that one, then try again.".into(), true, false)
		},
		OpenError::Lock(LockError::Io(e))
		| OpenError::Folder(e)
		| OpenError::Store(StoreError::Io(e))
		| OpenError::Seed(SeedError::Io(e)) => folder(e),
		OpenError::Store(StoreError::NewerVersion) => {
			("Update Stable Channels", "A newer version of the app has used this wallet. Install the newest version to open it.".into(), false, false)
		},
		OpenError::Store(StoreError::Damaged) => {
			let text = "Your bitcoin is safe. A repair keeps the damaged file and starts new records. Your history starts empty, and your dollars show as bitcoin until your provider confirms them.";
			return Problem { title: "The wallet's records are damaged", text: text.into(), repair: true, ..Problem::default() };
		},
		OpenError::Store(StoreError::OtherWallet) => ("These records belong to another wallet", WORDS_HELP.into(), false, true),
		OpenError::Store(e) => ("The wallet's records can't be opened", format!("Your bitcoin is safe. Try again. ({e})"), true, false),
		OpenError::Seed(SeedError::NoWallet) => ("The wallet's recovery phrase is missing", WORDS_HELP.into(), false, true),
		OpenError::Seed(SeedError::Damaged | SeedError::BadWords) => {
			("The wallet's recovery phrase can't be read", WORDS_HELP.into(), false, true)
		},
		OpenError::Seed(SeedError::KeyMissing) => {
			let text = format!("Your system keychain has no key for this wallet. {WORDS_HELP}");
			("The wallet's key is missing", text, true, true)
		},
		OpenError::Seed(SeedError::KeyStoreUnavailable(e)) => {
			let text = format!("The key for your wallet is kept there. Unlock the keychain, then try again. ({e})");
			("Your system keychain can't be opened", text, true, false)
		},
		OpenError::Seed(SeedError::AlreadyExists) => {
			("There is already a wallet on this computer", "No new wallet was made. Try again to open the one you have.".into(), true, false)
		},
	};
	Problem { title, text, retry, restore, repair: false }
}

pub fn wallet_dot(state: &WalletState, snapshot: &WalletSnapshot) -> Dot {
	let (tone, label) = match state {
		WalletState::None => ("", "Not set up"),
		WalletState::Opening | WalletState::Open(Phase::Starting) => ("warning", "Syncing"),
		WalletState::Open(Phase::Retrying { local: false, .. }) => ("warning", "Offline"),
		WalletState::Open(Phase::Retrying { .. } | Phase::Broken { .. }) => ("warning", "Restarting"),
		WalletState::Open(Phase::Running) if snapshot.channel.is_some() && !snapshot.lsp_connected => ("warning", "Reconnecting"),
		// The first price takes a few seconds after the start.
		WalletState::Open(Phase::Running) if snapshot.price.is_none() || snapshot.price_waits => ("warning", "Syncing"),
		WalletState::Open(Phase::Running) if !snapshot.price.is_some_and(|price| price.trusted) => ("warning", "Price paused"),
		WalletState::Open(Phase::Running) => ("success", "Online"),
		WalletState::Open(Phase::Failed { .. } | Phase::Damaged | Phase::Stopped) | WalletState::NotOpened(_) => ("danger", "Needs attention"),
		WalletState::Closing => ("", "Closing"),
	};
	Dot { tone, label }
}

/// Dollars at the last known price, or sats when there is none.
pub fn amount(sats: u64, price: Option<ShownPrice>) -> String {
	let unit = if price.is_some() { DisplayUnit::Usd } else { DisplayUnit::Sats };
	format_amount_sats(sats, unit, price.map(|price| price.usd))
}

pub fn broken_text(why: Broken) -> &'static str {
	match why {
		Broken::NotSaved => "The wallet can't save its data. Check that this computer's disk has free space",
		Broken::Crashed => "Something went wrong in the wallet. It starts again by itself",
	}
}

/// What a notice says, and whether it is about something that went wrong.
pub fn notice_text(notice: &Notice, price: Option<ShownPrice>) -> (String, bool) {
	let amount = |sats: u64| amount(sats, price);
	let good = |text: String| (text, false);
	let bad = |text: String| (text, true);
	match notice {
		Notice::NodeBroke { why } => bad(broken_text(*why).into()),
		Notice::ChannelOpened => good("Your account is open".into()),
		Notice::ChannelClosed => good("Your account was closed. Its bitcoin is on its way to your on-chain wallet".into()),
		Notice::PaymentReceived { sats } => good(format!("Payment received: {}", amount(*sats))),
		Notice::PaymentSent { sats } => good(format!("Payment sent: {}", amount(*sats))),
		Notice::PaymentNotSent { sats } => {
			bad(format!("Your payment of {} did not arrive. The money is back in your wallet", amount(*sats)))
		},
		Notice::TradeAccepted { side, amount_usd } => {
			let did = match side {
				TradeSide::Buy => "bought",
				TradeSide::Sell => "sold",
			};
			good(format!("You {did} {} of bitcoin", format_usd(*amount_usd)))
		},
		Notice::TradeRejected { message } | Notice::TradeFailed { message } | Notice::OpeningFailed { message } => bad(message.clone()),
		Notice::DepositSeen { sats } => good(format!("Bitcoin is on its way to you: {}", amount(*sats))),
		Notice::MoveDone { kind: MoveKind::In, sats } => good(format!("{} is now in your account", amount(*sats))),
		Notice::MoveDone { kind: MoveKind::Out, sats } => good(format!("{} left your account", amount(*sats))),
		Notice::MoveDone { kind: MoveKind::Provider, .. } => good("Your account has a new size. Your money is unchanged".into()),
		Notice::MoveFailed { kind: MoveKind::In, sats } => bad(format!("{} could not be moved. It is still on-chain", amount(*sats))),
		Notice::MoveFailed { kind: MoveKind::Out, sats } => bad(format!("{} could not be moved. It is still in your account", amount(*sats))),
		Notice::MoveFailed { kind: MoveKind::Provider, .. } => {
			bad("The size of your account did not change. Your money is unchanged".into())
		},
		Notice::MoneyFound { sats } => {
			good(format!("{} of an earlier account was found. It is on its way to your on-chain wallet", amount(*sats)))
		},
		Notice::TradeUncertain => bad("There is no answer to your trade yet. Don't place it again".into()),
	}
}

/// The same for the system's notifications, which others see too while the app is locked.
fn system_text(notice: &Notice, price: Option<ShownPrice>, locked: bool) -> String {
	let private = match notice {
		_ if !locked => return notice_text(notice, price).0,
		Notice::NodeBroke { why } => broken_text(*why),
		Notice::PaymentReceived { .. } => "Payment received",
		Notice::DepositSeen { .. } | Notice::MoneyFound { .. } => "Bitcoin is on its way to you",
		Notice::PaymentSent { .. } => "Payment sent",
		Notice::PaymentNotSent { .. } => "A payment did not arrive. The money is back in your wallet",
		Notice::ChannelOpened => "Your account is open",
		Notice::ChannelClosed => "Your account was closed",
		Notice::TradeAccepted { .. } => "Your trade is done",
		Notice::TradeRejected { .. } | Notice::TradeFailed { .. } => "Your trade was not done",
		Notice::TradeUncertain => "There is no answer to your trade yet",
		Notice::OpeningFailed { .. } => "Your account did not open",
		Notice::MoveDone { .. } => "Your account has a new size",
		Notice::MoveFailed { .. } => "The size of your account did not change",
	};
	private.to_string()
}

/// `focused`: the window is in front of the user, who sees the message there on the wallet's side.
fn tells_system(focused: bool, side: Side, wanted: bool) -> bool {
	wanted && !(focused && side == Side::Wallet)
}

/// Tells the user through the system when the wallet is not in front.
fn tell_system(ctx: AppCtx, wallet: WalletCtx, text: impl FnOnce(bool) -> String) {
	if tells_system(*wallet.focused.peek(), ctx.side_peek(), ctx.prefs.peek().notify) {
		let locked = wallet.lock.state.peek().covers(*wallet.lock.hint.peek());
		crate::notify::show(text(locked));
	}
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Asking {
	/// The window was closed for the first time.
	FirstClose,
	/// Quit was chosen while this was going on.
	Quit(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum WalletPage {
	#[default]
	Home,
	History,
	Settings,
}

/// What is open on top of the page.
#[derive(Clone, PartialEq, Debug)]
pub enum WalletDialog {
	Send,
	Receive,
	/// `cents` comes from the balance bar.
	Trade { side: TradeSide, cents: Option<u64> },
	/// All on-chain bitcoin into the account.
	Move { sats: u64 },
	/// The amount is the one that is agreed to.
	OpenAccount { sats: u64, fee_sats: u64, high_fee: bool },
	CancelOpening,
	SpeedUp { txid: String },
	CloseAccount,
}

/// The newest rows of the wallet's history.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct Records {
	pub payments: Vec<Payment>,
	pub trades: Vec<Trade>,
	/// The last read did not work. The rows are from the one before.
	pub failed: bool,
}

/// So many rows of the history are added at a time.
pub const HISTORY_PAGE: usize = 100;
/// Read in any case, so a payment on its way is found behind many settlements.
const NEWEST: usize = 500;

/// The wallet as the screens see it.
#[derive(Clone, Copy)]
pub struct WalletCtx {
	pub page: Signal<WalletPage>,
	/// The open page of the Settings.
	pub setting: Signal<Option<Setting>>,
	pub dialog: Signal<Option<WalletDialog>>,
	pub trade: Signal<TradeForm>,
	pub send: Signal<SendForm>,
	pub receive: Signal<ReceiveForm>,
	pub confirm: Signal<Confirm>,
	pub close: Signal<CloseForm>,
	pub backup: Signal<Backup>,
	pub lsp: Signal<LspForm>,
	pub at_login: Signal<AtLogin>,
	pub provider: Signal<Option<Provider>>,
	/// The window is the one the user works in.
	pub focused: Signal<bool>,
	pub records: Signal<Records>,
	/// How many rows the history shows.
	pub history_rows: Signal<usize>,
	/// For the chart, once it was open.
	pub past_prices: Signal<Option<PriceHistory>>,
	/// When they are read again.
	pub past_prices_due: Signal<u64>,
	pub history_orders: Signal<bool>,
	/// The order or payment whose details are open.
	pub history_open: Signal<Option<String>>,
	/// Asks for the records to be read again.
	news: Signal<Arc<Notify>>,
	/// Whether the balance is shown in bitcoin.
	pub in_btc: Signal<bool>,
	/// Counts the payments that arrived, so each one is shown on the balance.
	pub arrived: Signal<u32>,
	pub intro: Signal<Intro>,
	/// The page for recovery words, while it is open.
	pub restore: Signal<Option<RestoreForm>>,
	pub fresh: Signal<Option<Fresh>>,
	/// The old desktop wallet is still on this computer.
	pub old_app: Signal<bool>,
	pub state: Signal<WalletState>,
	pub snapshot: Signal<WalletSnapshot>,
	/// A question about closing the app.
	pub asking: Signal<Option<Asking>>,
	/// Whether the icon beside the clock could be made.
	pub tray: Signal<bool>,
	pub lock: LockCtx,
	handle: Signal<Option<Arc<WalletHandle>>>,
}

impl WalletCtx {
	/// Must run inside a component.
	pub fn new() -> Self {
		Self {
			page: Signal::new(WalletPage::Home),
			setting: Signal::new(None),
			dialog: Signal::new(None),
			trade: Signal::new(TradeForm::default()),
			send: Signal::new(SendForm::default()),
			receive: Signal::new(ReceiveForm::default()),
			confirm: Signal::new(Confirm::default()),
			close: Signal::new(CloseForm::default()),
			backup: Signal::new(Backup::default()),
			lsp: Signal::new(LspForm::default()),
			at_login: Signal::new(AtLogin::default()),
			provider: Signal::new(None),
			focused: Signal::new(true),
			records: Signal::new(Records::default()),
			history_rows: Signal::new(HISTORY_PAGE),
			past_prices: Signal::new(None),
			past_prices_due: Signal::new(0),
			history_orders: Signal::new(true),
			history_open: Signal::new(None),
			news: Signal::new(Arc::new(Notify::new())),
			in_btc: Signal::new(false),
			arrived: Signal::new(0),
			intro: Signal::new(Intro::default()),
			restore: Signal::new(None),
			fresh: Signal::new(None),
			old_app: Signal::new(crate::files::has_old_wallet()),
			state: Signal::new(WalletState::None),
			snapshot: Signal::new(WalletSnapshot::default()),
			asking: Signal::new(None),
			tray: Signal::new(false),
			lock: LockCtx::new(crate::files::key_store()),
			handle: Signal::new(None),
		}
	}

	pub fn ask_for(mut self, dialog: WalletDialog) {
		let price = self.snapshot.peek().price;
		match dialog {
			WalletDialog::Send => self.send.set(SendForm::new(price)),
			WalletDialog::Receive => self.receive.set(ReceiveForm::new(price)),
			WalletDialog::Trade { side, cents } => self.trade.set(TradeForm::new(side, cents)),
			WalletDialog::CloseAccount => self.close.set(CloseForm::default()),
			_ => self.confirm.set(Confirm::default()),
		}
		self.dialog.set(Some(dialog));
	}

	pub fn read_again(&self) {
		self.news.peek().notify_one();
	}

	pub fn close_dialog(mut self) {
		self.dialog.set(None);
	}

	/// Someone who waits for a payment sees it on the Home page. Anything else that is open stays.
	fn money_arrived(mut self) {
		if *self.dialog.peek() == Some(WalletDialog::Receive) {
			self.dialog.set(None);
			self.page.set(WalletPage::Home);
		}
		self.arrived += 1;
	}

	/// Back to the choice between a new wallet and an old one.
	pub fn start_over(mut self) {
		self.fresh.set(None);
		self.state.set(WalletState::None);
	}

	pub fn is_running(&self) -> bool {
		use Phase::{Broken, Retrying, Running, Starting};
		matches!(*self.state.peek(), WalletState::Opening | WalletState::Open(Starting | Retrying { .. } | Broken { .. } | Running))
	}

	pub fn handle(&self) -> Option<Arc<WalletHandle>> {
		self.handle.peek().clone()
	}
}

/// Opens the wallet of this computer.
pub fn open(ctx: AppCtx, wallet: WalletCtx, mode: OpenMode) {
	let Some(dir) = crate::files::wallet_dir() else { return };
	open_with(ctx, wallet, EngineConfig::standard(dir), Arc::new(LivePrice), mode);
}

/// After a problem. A wallet that could not be made is made again, unless there is one by now.
pub fn try_again(ctx: AppCtx, wallet: WalletCtx) {
	let exists = || crate::files::wallet_dir().is_some_and(|dir| SeedVault::new(dir, crate::files::key_store()).exists());
	let again = *wallet.fresh.peek() == Some(Fresh::Created) && !exists();
	open(ctx, wallet, if again { OpenMode::Create } else { OpenMode::Existing });
}

fn open_with(ctx: AppCtx, wallet: WalletCtx, config: EngineConfig, prices: Arc<dyn PriceSource>, mode: OpenMode) {
	let (mut state, mut handle, mut parts) = (wallet.state, wallet.handle, ctx.parts);
	if *state.peek() == WalletState::Opening {
		return;
	}
	let (mut fresh, mut restore, mut provider) = (wallet.fresh, wallet.restore, wallet.provider);
	fresh.set(match mode {
		OpenMode::Create => Some(Fresh::Created),
		OpenMode::Restore(_) => Some(Fresh::Restored),
		OpenMode::Existing | OpenMode::Repair => None,
	});
	state.set(WalletState::Opening);
	handle.set(None);
	spawn_forever(async move {
		// The keychain may ask the user first, and a wallet that still runs needs a moment to stop.
		let opened = aside(move || {
			// Held until it is open, so an app that ends now waits for it and stops it.
			let mut running = running();
			if let Some(old) = running.take() {
				old.quit();
			}
			let opened = Arc::new(Engine::open(config, mode, crate::files::key_store(), prices)?);
			*running = Some(opened.clone());
			Ok::<_, OpenError>(opened)
		});
		match opened.await {
			Some(Ok(opened)) => {
				parts.write().wallet = true;
				restore.set(None);
				handle.set(Some(opened.clone()));
				provider.set(Some(Provider::of(&opened)));
				follow(ctx, wallet, opened);
			},
			Some(Err(error)) => {
				let problem = problem(&error);
				// The words are still there for another try.
				if let Some(form) = restore.write().as_mut() {
					form.failed(&problem.text);
				}
				state.set(WalletState::NotOpened(problem));
			},
			None => state.set(WalletState::Open(Phase::Stopped)),
		}
	});
}

/// The wallet ended and nothing starts it again. `reopens`: it only changes its provider.
fn ended_alone(phase: &Phase, reopens: bool) -> bool {
	matches!(phase, Phase::Failed { .. } | Phase::Damaged) || (*phase == Phase::Stopped && !reopens)
}

/// Copies what the wallet reports to the screen until it is replaced by another one.
fn follow(mut ctx: AppCtx, wallet: WalletCtx, handle: Arc<WalletHandle>) {
	let (mut phases, mut snapshots, mut notices) = (handle.phase(), handle.snapshot(), handle.notices());
	let mine = Arc::downgrade(&handle);
	let current = move || wallet.handle.peek().as_ref().is_some_and(|now| std::ptr::eq(Arc::as_ptr(now), mine.as_ptr()));
	let (is_current, still_current, reads) = (current.clone(), current.clone(), current.clone());
	// A new one, because the reader of an earlier wallet may still wait at the old one.
	let (mut news_of, news) = (wallet.news, Arc::new(Notify::new()));
	news_of.set(news.clone());
	news.notify_one();
	let (mut records, reader) = (wallet.records, Arc::downgrade(&handle));
	spawn_forever(async move {
		loop {
			// Some changes are only in the records, so they are read now and then without news as well.
			let _ = tokio::time::timeout(Duration::from_secs(15), news.notified()).await;
			if !reads() {
				return;
			}
			let Some(reader) = reader.upgrade() else { return };
			// One more than is shown tells whether there are more.
			let count = NEWEST.max(*wallet.history_rows.peek() + 1);
			let read = aside(move || {
				Ok::<_, StoreError>(Records { payments: reader.payments(count)?, trades: reader.trades(count)?, failed: false })
			});
			let new = read.await.and_then(Result::ok);
			if !reads() {
				return;
			}
			let new = new.unwrap_or_else(|| Records { failed: true, ..records.peek().clone() });
			if *records.peek() != new {
				records.set(new);
			}
		}
	});
	let (mut state, mut snapshot, mut fresh) = (wallet.state, wallet.snapshot, wallet.fresh);
	let mut greet = move |phase: &Phase| {
		if *phase == Phase::Running && fresh.take().is_some() {
			ctx.tell(Side::Wallet, "Your wallet is ready", false);
		}
	};
	state.set(WalletState::Open(phases.borrow_and_update().clone()));
	greet(&phases.borrow());
	snapshot.set(snapshots.borrow_and_update().clone());
	spawn_forever(async move {
		while phases.changed().await.is_ok() && current() {
			// Someone who closes the app sees that, not each step of it.
			if *state.peek() != WalletState::Closing {
				let phase = phases.borrow_and_update().clone();
				greet(&phase);
				if ended_alone(&phase, wallet.lsp.peek().busy) {
					tell_system(ctx, wallet, |_| "Your wallet has stopped. Open it to see why".into());
				}
				state.set(WalletState::Open(phase));
			}
		}
	});
	spawn_forever(async move {
		while snapshots.changed().await.is_ok() && is_current() {
			let new = snapshots.borrow_and_update().clone();
			if *snapshot.peek() != new {
				snapshot.set(new);
				wallet.read_again();
			}
		}
	});
	spawn_forever(async move {
		loop {
			match notices.recv().await {
				Ok(notice) if still_current() => {
					if matches!(notice, Notice::PaymentReceived { .. } | Notice::DepositSeen { .. }) {
						wallet.money_arrived();
					}
					wallet.read_again();
					let price = snapshot.peek().price;
					let (text, is_error) = notice_text(&notice, price);
					tell_system(ctx, wallet, |locked| system_text(&notice, price, locked));
					ctx.tell(Side::Wallet, text, is_error);
				},
				// Too many at once: the history has them all.
				Err(RecvError::Lagged(_)) => {},
				_ => break,
			}
		}
	});
}

/// The wallet that runs, for the end of the app, when no screen is left to ask.
static RUNNING: Mutex<Option<Arc<WalletHandle>>> = Mutex::new(None);

/// Stops the wallet that runs and waits until it has saved everything. True when nothing runs any more. Blocks.
pub fn stop_running() -> bool {
	let deadline = Instant::now() + Duration::from_secs(20);
	loop {
		match RUNNING.try_lock() {
			Ok(mut running) => return running.take().is_none_or(|handle| handle.quit()),
			Err(TryLockError::Poisoned(error)) => return error.into_inner().take().is_none_or(|handle| handle.quit()),
			// It is just opening; the keychain may wait for an answer that never comes.
			Err(TryLockError::WouldBlock) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
			Err(TryLockError::WouldBlock) => return false,
		}
	}
}

/// Stops the wallet and ends the LSP session, side by side and without the page, which may be paused.
/// The answer comes when the app can end.
pub fn shut_down(ctx: AppCtx, wallet: WalletCtx) -> oneshot::Receiver<()> {
	let (mut state, mut handle, mut conn) = (wallet.state, wallet.handle, ctx.conn);
	state.set(WalletState::Closing);
	handle.set(None);
	let client = {
		let mut conn = conn.write();
		conn.status = ConnectionStatus::Disconnected;
		conn.retry_at = None;
		conn.client.take()
	};
	let (reply, done) = oneshot::channel();
	std::thread::spawn(move || {
		let logout = std::thread::spawn(move || {
			let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
			if let (Some(client), Ok(runtime)) = (client, runtime) {
				let _ = runtime.block_on(async { tokio::time::timeout(Duration::from_secs(3), client.logout()).await });
			}
		});
		// First, so it happens even when the wallet needs long to stop.
		crate::platform::clear_secret(None);
		stop_running();
		let _ = logout.join();
		let _ = reply.send(());
	});
	done
}

fn running() -> MutexGuard<'static, Option<Arc<WalletHandle>>> {
	RUNNING.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
	use std::cell::Cell;
	use std::io;

	use super::*;
	use std::sync::LazyLock;
	use crate::state::{Connection, Forms, Nav, Prefs};
	use wallet_engine::price::ManualPrice;

	fn io_error() -> io::Error {
		io::Error::new(io::ErrorKind::PermissionDenied, "permission denied")
	}

	#[test]
	fn every_way_opening_can_fail_says_what_to_do() {
		let table: [(OpenError, &str, bool, bool); 15] = [
			(LockError::AlreadyOpen.into(), "The wallet is already open", true, false),
			(LockError::Io(io_error()).into(), "The wallet's folder can't be used", true, false),
			(OpenError::Folder(io_error()), "The wallet's folder can't be used", true, false),
			(StoreError::Io(io_error()).into(), "The wallet's folder can't be used", true, false),
			(SeedError::Io(io_error()).into(), "The wallet's folder can't be used", true, false),
			(StoreError::Invalid("x".into()).into(), "The wallet's records can't be opened", true, false),
			(StoreError::NoChannel.into(), "The wallet's records can't be opened", true, false),
			(StoreError::Damaged.into(), "The wallet's records are damaged", false, false),
			(StoreError::NewerVersion.into(), "Update Stable Channels", false, false),
			(StoreError::OtherWallet.into(), "These records belong to another wallet", false, true),
			(SeedError::NoWallet.into(), "The wallet's recovery phrase is missing", false, true),
			(SeedError::KeyMissing.into(), "The wallet's key is missing", true, true),
			(SeedError::Damaged.into(), "The wallet's recovery phrase can't be read", false, true),
			(SeedError::KeyStoreUnavailable("locked".into()).into(), "Your system keychain can't be opened", true, false),
			(SeedError::AlreadyExists.into(), "There is already a wallet on this computer", true, false),
		];
		for (error, title, retry, restore) in table {
			let shown = problem(&error);
			assert_eq!((shown.title, shown.retry, shown.restore), (title, retry, restore), "{error:?}");
			assert_eq!(shown.repair, matches!(error, OpenError::Store(StoreError::Damaged)));
			assert!(shown.text.len() > 20 && !shown.text.contains(';'), "{}", shown.text);
		}
	}

	#[test]
	fn the_dot_tells_the_wallets_state() {
		let snapshot = |price: Option<bool>, lsp_connected: bool, channel: bool| WalletSnapshot {
			price: price.map(|trusted| ShownPrice { usd: 100_000.0, trusted }),
			lsp_connected,
			channel: channel.then(|| wallet_engine::snapshot::ChannelSnapshot {
				ready: true,
				usable: lsp_connected,
				usd: 10.0,
				usd_sats: 10_000,
				btc_sats: 0,
				spendable_sats: 9_000,
				receivable_sats: 0,
				sell_limit: wallet_engine::money::SellLimit { max_cents: 0, lsp_limited: false },
				buy_max_cents: 0,
				..Default::default()
			}),
			..Default::default()
		};
		let good = || snapshot(Some(true), true, true);
		let broken = || Problem { title: "x", retry: true, ..Default::default() };
		let retrying = Phase::Retrying { reason: "x".into(), local: false, seconds: 4 };
		let table = [
			(WalletState::None, good(), ("", "Not set up")),
			(WalletState::Opening, good(), ("warning", "Syncing")),
			(WalletState::Open(Phase::Starting), good(), ("warning", "Syncing")),
			(WalletState::Open(retrying), good(), ("warning", "Offline")),
			(WalletState::Open(Phase::Retrying { reason: "x".into(), local: true, seconds: 4 }), good(), ("warning", "Restarting")),
			(WalletState::Open(Phase::Broken { why: Broken::Crashed, seconds: 4 }), good(), ("warning", "Restarting")),
			(WalletState::Open(Phase::Running), good(), ("success", "Online")),
			(WalletState::Open(Phase::Running), snapshot(Some(true), false, true), ("warning", "Reconnecting")),
			(WalletState::Open(Phase::Running), snapshot(Some(true), false, false), ("success", "Online")),
			(WalletState::Open(Phase::Running), snapshot(Some(false), true, true), ("warning", "Price paused")),
			(WalletState::Open(Phase::Running), snapshot(None, true, true), ("warning", "Syncing")),
			(
				WalletState::Open(Phase::Running),
				WalletSnapshot { price_waits: true, ..snapshot(Some(false), true, true) },
				("warning", "Syncing"),
			),
			(WalletState::Open(Phase::Failed { reason: "x".into() }), good(), ("danger", "Needs attention")),
			(WalletState::Open(Phase::Damaged), good(), ("danger", "Needs attention")),
			(WalletState::Open(Phase::Stopped), good(), ("danger", "Needs attention")),
			(WalletState::NotOpened(broken()), good(), ("danger", "Needs attention")),
			(WalletState::Closing, good(), ("", "Closing")),
		];
		for (state, snapshot, (tone, label)) in table {
			assert_eq!(wallet_dot(&state, &snapshot), Dot { tone, label }, "{state:?}");
		}
	}

	/// Closing the window hides a wallet that runs, or will by itself.
	#[test]
	fn a_wallet_that_starts_again_still_runs() {
		use Phase::{Broken as Broke, Damaged, Failed, Retrying, Running, Starting, Stopped};
		let mut dom = VirtualDom::new(|| rsx! {});
		dom.rebuild_in_place();
		dom.in_scope(ScopeId::ROOT, || {
			let mut wallet = WalletCtx::new();
			let reason = || "x".to_string();
			for phase in [Starting, Running, Retrying { reason: reason(), local: false, seconds: 4 }, Broke { why: Broken::NotSaved, seconds: 4 }] {
				wallet.state.set(WalletState::Open(phase.clone()));
				assert!(wallet.is_running(), "{phase:?}");
			}
			for phase in [Stopped, Damaged, Failed { reason: reason() }] {
				wallet.state.set(WalletState::Open(phase.clone()));
				assert!(!wallet.is_running(), "{phase:?}");
			}
		});
	}

	/// With a closed window only a notification tells that nobody keeps the dollars steady any more.
	#[test]
	fn a_wallet_that_ended_by_itself_is_announced() {
		let failed = || Phase::Failed { reason: "x".into() };
		for (phase, reopens, ended) in [
			(failed(), false, true),
			(Phase::Damaged, false, true),
			(Phase::Stopped, false, true),
			(Phase::Stopped, true, false),
			(failed(), true, true),
			(Phase::Running, false, false),
			(Phase::Broken { why: Broken::Crashed, seconds: 4 }, false, false),
		] {
			assert_eq!(ended_alone(&phase, reopens), ended, "{phase:?} {reopens}");
		}
	}

	#[test]
	fn every_notice_has_words() {
		let price = Some(ShownPrice { usd: 100_000.0, trusted: true });
		let message = || "The price moved.".to_string();
		let table = [
			(Notice::ChannelOpened, "Your account is open", false),
			(Notice::NodeBroke { why: Broken::NotSaved }, "The wallet can't save its data. Check that this computer's disk has free space", true),
			(Notice::NodeBroke { why: Broken::Crashed }, "Something went wrong in the wallet. It starts again by itself", true),
			(Notice::ChannelClosed, "Your account was closed. Its bitcoin is on its way to your on-chain wallet", false),
			(Notice::PaymentReceived { sats: 12_340 }, "Payment received: $12.34", false),
			(Notice::PaymentSent { sats: 12_340 }, "Payment sent: $12.34", false),
			(Notice::PaymentNotSent { sats: 12_340 }, "Your payment of $12.34 did not arrive. The money is back in your wallet", true),
			(Notice::TradeAccepted { side: TradeSide::Buy, amount_usd: 5.0 }, "You bought $5.00 of bitcoin", false),
			(Notice::TradeAccepted { side: TradeSide::Sell, amount_usd: 5.0 }, "You sold $5.00 of bitcoin", false),
			(Notice::TradeRejected { message: message() }, "The price moved.", true),
			(Notice::TradeFailed { message: message() }, "The price moved.", true),
			(Notice::OpeningFailed { message: message() }, "The price moved.", true),
			(Notice::DepositSeen { sats: 12_340 }, "Bitcoin is on its way to you: $12.34", false),
			(Notice::MoveDone { kind: MoveKind::In, sats: 12_340 }, "$12.34 is now in your account", false),
			(Notice::MoveDone { kind: MoveKind::Out, sats: 12_340 }, "$12.34 left your account", false),
			(Notice::MoveDone { kind: MoveKind::Provider, sats: 0 }, "Your account has a new size. Your money is unchanged", false),
			(Notice::MoveFailed { kind: MoveKind::In, sats: 12_340 }, "$12.34 could not be moved. It is still on-chain", true),
			(Notice::MoveFailed { kind: MoveKind::Out, sats: 12_340 }, "$12.34 could not be moved. It is still in your account", true),
			(Notice::MoveFailed { kind: MoveKind::Provider, sats: 0 }, "The size of your account did not change. Your money is unchanged", true),
			(Notice::MoneyFound { sats: 12_340 }, "$12.34 of an earlier account was found. It is on its way to your on-chain wallet", false),
			(Notice::TradeUncertain, "There is no answer to your trade yet. Don't place it again", true),
		];
		for (notice, text, is_error) in table {
			assert_eq!(notice_text(&notice, price), (text.to_string(), is_error), "{notice:?}");
			assert_eq!(system_text(&notice, price, false), text);
			let private = system_text(&notice, price, true);
			assert!(!private.is_empty() && !private.contains(['$', '1', '5']), "{private}");
		}
		let (text, _) = notice_text(&Notice::PaymentReceived { sats: 12_340 }, None);
		assert_eq!(text, "Payment received: 12,340 sats", "without a price the amount is in sats");
	}

	#[test]
	fn the_system_is_told_only_when_nobody_looks() {
		for (focused, side, wanted, tells) in [
			(true, Side::Wallet, true, false),
			(true, Side::Lsp, true, true),
			(false, Side::Wallet, true, true),
			(false, Side::Lsp, true, true),
			(false, Side::Wallet, false, false),
			(true, Side::Lsp, false, false),
		] {
			assert_eq!(tells_system(focused, side, wanted), tells, "{focused} {side:?} {wanted}");
		}
	}

	thread_local! {
		static PROBE: Cell<Option<(AppCtx, WalletCtx)>> = const { Cell::new(None) };
	}

	#[component]
	fn Probe() -> Element {
		let ctx = use_context_provider(|| AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false));
		let wallet = use_context_provider(WalletCtx::new);
		PROBE.with(|probe| probe.set(Some((ctx, wallet))));
		rsx! {}
	}

	#[test]
	fn a_payment_that_arrives_closes_only_the_page_that_waits_for_it() {
		let mut dom = VirtualDom::new(Probe);
		dom.rebuild_in_place();
		let (_, mut wallet) = PROBE.with(|probe| probe.get()).unwrap();
		dom.in_scope(ScopeId::ROOT, || {
			wallet.page.set(WalletPage::History);
			wallet.ask_for(WalletDialog::Send);
			wallet.money_arrived();
			assert_eq!(wallet.dialog.peek().clone(), Some(WalletDialog::Send));
			assert_eq!(*wallet.page.peek(), WalletPage::History, "nobody is moved away from what they do");
			wallet.ask_for(WalletDialog::Receive);
			wallet.money_arrived();
			assert_eq!(wallet.dialog.peek().clone(), None);
			assert_eq!((*wallet.page.peek(), *wallet.arrived.peek()), (WalletPage::Home, 2));
		});
	}

	/// Runs the page until the wallet is in a state, or fails after a minute.
	fn until(dom: &mut VirtualDom, wallet: WalletCtx, reached: impl Fn(&WalletState) -> bool) {
		// One for all calls, like in the app: a timer does not outlive its runtime.
		static RUNTIME: LazyLock<tokio::runtime::Runtime> =
			LazyLock::new(|| tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap());
		RUNTIME.block_on(async {
			for _ in 0..600 {
				if dom.in_scope(ScopeId::ROOT, || reached(&wallet.state.peek())) {
					return;
				}
				let _ = tokio::time::timeout(Duration::from_millis(100), dom.wait_for_work()).await;
				dom.process_events();
			}
			panic!("stays at {:?}", dom.in_scope(ScopeId::ROOT, || wallet.state.peek().clone()));
		});
	}

	/// The app has one wallet, so only one test at a time runs one.
	static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

	/// A wallet that reaches nobody.
	fn alone(dir: &std::path::Path) -> EngineConfig {
		let mut config = EngineConfig::standard(dir.join("wallet"));
		config.chain_urls = vec!["http://127.0.0.1:1".into()];
		config.gossip_url = None;
		config.lsp_url = None;
		config.lsp.address = "127.0.0.1:1".parse().unwrap();
		config
	}

	#[test]
	fn quitting_stops_the_wallet_and_ends_the_session() {
		let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|error| error.into_inner());
		let dir = tempfile::tempdir().unwrap();
		let config = alone(dir.path());
		let mut dom = VirtualDom::new(Probe);
		dom.rebuild_in_place();
		let (ctx, wallet) = PROBE.with(|probe| probe.get()).unwrap();
		dom.in_scope(ScopeId::ROOT, || {
			let mut conn = ctx.conn;
			conn.set(Connection::signed_in("ops", &["admin"]));
			conn.write().client = Some(crate::actions::tests::test_client());
			open_with(ctx, wallet, config, Arc::new(ManualPrice::new(1.0)), OpenMode::Create);
		});
		until(&mut dom, wallet, |state| matches!(state, WalletState::Open(Phase::Retrying { .. })));
		// The page of a hidden window may be paused, so nothing here lets the page run.
		let done = dom.in_scope(ScopeId::ROOT, || shut_down(ctx, wallet));
		assert!(done.blocking_recv().is_ok());
		dom.in_scope(ScopeId::ROOT, || {
			assert_eq!(*wallet.state.peek(), WalletState::Closing);
			assert!(running().is_none(), "the engine is stopped");
			assert!(ctx.client().is_none(), "the LSP session is over");
		});
		let vault = wallet_engine::lock::WalletLock::acquire(&dir.path().join("wallet"));
		assert!(vault.is_ok(), "the folder is free for the next start");
	}

	#[test]
	fn the_words_stay_until_the_wallet_is_restored() {
		const WORDS: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";
		let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|error| error.into_inner());
		let dir = tempfile::tempdir().unwrap();
		let config = alone(dir.path());
		let mut dom = VirtualDom::new(Probe);
		dom.rebuild_in_place();
		let (ctx, wallet) = PROBE.with(|probe| probe.get()).unwrap();
		let mut form = wallet.restore;
		let restore = |dom: &mut VirtualDom| {
			dom.in_scope(ScopeId::ROOT, || {
				open_with(ctx, wallet, config.clone(), Arc::new(ManualPrice::new(1.0)), OpenMode::Restore(WORDS.into()));
			})
		};
		dom.in_scope(ScopeId::ROOT, || {
			form.set(Some(RestoreForm::new(0)));
			form.write().as_mut().unwrap().type_words(WORDS, 0, 0);
		});
		let other_copy = wallet_engine::lock::WalletLock::acquire(&config.data_dir).unwrap();
		restore(&mut dom);
		until(&mut dom, wallet, |state| matches!(state, WalletState::NotOpened(_)));
		dom.in_scope(ScopeId::ROOT, || {
			let form = form.peek();
			let form = form.as_ref().unwrap();
			assert!(form.error.as_ref().unwrap().contains("Another copy") && form.may_restore(false));
		});
		drop(other_copy);
		restore(&mut dom);
		until(&mut dom, wallet, |state| matches!(state, WalletState::Open(_)));
		dom.in_scope(ScopeId::ROOT, || {
			assert!(form.peek().is_none() && wallet.snapshot.peek().backed_up);
			assert_eq!(*wallet.fresh.peek(), Some(Fresh::Restored), "it has not run yet");
		});
		assert!(stop_running());
	}

	#[test]
	fn a_wallet_opens_reports_and_stops() {
		let _alone = ONE_AT_A_TIME.lock().unwrap_or_else(|error| error.into_inner());
		let dir = tempfile::tempdir().unwrap();
		let config = alone(dir.path());
		let mut dom = VirtualDom::new(Probe);
		dom.rebuild_in_place();
		let (ctx, wallet) = PROBE.with(|probe| probe.get()).unwrap();
		for mode in [OpenMode::Create, OpenMode::Existing] {
			let price = Arc::new(ManualPrice::new(100_000.0));
			dom.in_scope(ScopeId::ROOT, || {
				open_with(ctx, wallet, config.clone(), price, mode);
				assert_eq!(*wallet.state.peek(), WalletState::Opening);
			});
			until(&mut dom, wallet, |state| matches!(state, WalletState::Open(Phase::Retrying { .. })));
			dom.in_scope(ScopeId::ROOT, || {
				assert!(ctx.parts.peek().wallet && wallet.handle().is_some());
				assert!(!wallet.provider.peek().as_ref().unwrap().is_own);
				assert_eq!(wallet.snapshot.peek().price.map(|price| price.usd), Some(100_000.0));
			});
			assert!(stop_running());
			assert!(stop_running(), "a second stop does nothing");
			let db = wallet_engine::store::WalletDb::open(&config.data_dir).unwrap();
			db.write(|tx| wallet_engine::store::payments::save_send(tx, &fixtures::payment("lightning", "completed", None))).unwrap();
		}
		until(&mut dom, wallet, |state| *state == WalletState::Open(Phase::Stopped));
		let before = Instant::now();
		until(&mut dom, wallet, |_| wallet.records.peek().payments.len() == 1);
		assert!(before.elapsed() < Duration::from_secs(5), "the history is read at once");
		let words = OpenMode::Create;
		dom.in_scope(ScopeId::ROOT, || open_with(ctx, wallet, config.clone(), Arc::new(ManualPrice::new(1.0)), words));
		until(&mut dom, wallet, |state| matches!(state, WalletState::NotOpened(_)));
	}
}
