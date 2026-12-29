//! The app password: what it guards, where it is kept and when the app locks itself. It covers the screen, the wallet keeps running behind it.

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use serde::{Deserialize, Serialize};
use wallet_engine::password::Password;
use wallet_engine::seed::{parse_words, KeyStore, SeedVault};

use crate::platform::aside;
use crate::state::AppCtx;
use crate::{actions, owner};

const ACCOUNT: &str = "app-lock";
const SMALLEST_PASSWORD: usize = 6;
/// The choices for locking an app that nobody uses.
pub const IDLE_MINUTES: [u32; 4] = [1, 5, 15, 60];
const FREE_TRIES: u32 = 5;
const FIRST_WAIT_SECS: u64 = 30;
const LONGEST_WAIT_SECS: u64 = 15 * 60;

/// Kept as a whole in the system keychain, so nobody turns the lock off by editing a file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LockSettings {
	pub password: Password,
	/// Asks when the app starts and after a while without use.
	pub app_lock: bool,
	/// Asks before the wallet pays or moves bitcoin.
	pub payments: bool,
	/// Asks before a trade. Off at first, as on Android.
	#[serde(default)]
	pub trades: bool,
	pub idle_minutes: u32,
}

pub fn load(keys: &dyn KeyStore) -> Result<Option<LockSettings>, String> {
	match keys.load(ACCOUNT) {
		Ok(Some(saved)) => serde_json::from_slice(&saved).map(Some).map_err(|_| "The saved app password is damaged.".to_string()),
		Ok(None) => Ok(None),
		Err(error) => Err(error.to_string()),
	}
}

pub fn save(keys: &dyn KeyStore, settings: &LockSettings) -> Result<(), String> {
	let text = serde_json::to_vec(settings).map_err(|e| e.to_string())?;
	keys.save(ACCOUNT, &text).map_err(|e| e.to_string())
}

pub fn remove(keys: &dyn KeyStore) -> Result<(), String> {
	keys.remove(ACCOUNT).map_err(|e| e.to_string())
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum LockState {
	/// The keychain has not answered yet.
	#[default]
	Reading,
	/// There is no password.
	Off,
	Open,
	Locked,
	/// There is a password, and the keychain does not give it out.
	Unreadable(String),
}

impl LockState {
	/// `hint`: the settings file remembers a lock.
	pub fn at_start(read: &Result<Option<LockSettings>, String>, hint: bool) -> Self {
		match read {
			Ok(Some(settings)) if settings.app_lock => Self::Locked,
			Ok(Some(_)) => Self::Open,
			Ok(None) => Self::Off,
			Err(error) if hint => Self::Unreadable(error.clone()),
			Err(_) => Self::Off,
		}
	}

	/// Nothing of the app may be seen or used.
	pub fn covers(&self, hint: bool) -> bool {
		match self {
			Self::Reading => hint,
			Self::Off | Self::Open => false,
			Self::Locked | Self::Unreadable(_) => true,
		}
	}
}

/// Makes guessing slow. A restart of the app forgets it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Tries {
	wrong: u32,
	until: Option<Instant>,
}

impl Tries {
	pub fn wrong(&mut self, now: Instant) {
		self.wrong += 1;
		if let Some(doubled) = self.wrong.checked_sub(FREE_TRIES) {
			let secs = FIRST_WAIT_SECS.saturating_mul(1 << doubled.min(10)).min(LONGEST_WAIT_SECS);
			self.until = Some(now + Duration::from_secs(secs));
		}
	}

	/// The seconds until the next try.
	pub fn wait(&self, now: Instant) -> Option<u64> {
		let left = self.until?.checked_duration_since(now)?;
		Some(left.as_millis().div_ceil(1000) as u64).filter(|secs| *secs > 0)
	}

	pub fn right(&mut self) {
		*self = Self::default();
	}
}

/// When somebody last used the app, by the clock on the wall: other clocks stand still while the computer sleeps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Idle {
	seen: i64,
}

impl Idle {
	pub fn new(now: i64) -> Self {
		Self { seen: now }
	}

	pub fn touch(&mut self, now: i64) {
		self.seen = now;
	}

	pub fn is_over(&mut self, now: i64, minutes: u32) -> bool {
		self.seen = self.seen.min(now);
		now - self.seen >= i64::from(minutes) * 60
	}
}

pub fn new_password(first: &str, second: &str) -> Result<(), &'static str> {
	if first.trim().chars().count() < SMALLEST_PASSWORD {
		return Err("Use at least 6 characters.");
	}
	if first != second {
		return Err("The passwords are not the same.");
	}
	Ok(())
}

/// What the password is asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Guard {
	/// Always, when there is one.
	Secret,
	/// When it is switched on for payments.
	Payment,
	/// When it is switched on for trades.
	Trade,
}

type Act = Box<dyn FnOnce()>;

/// The lock as the screens see it.
#[derive(Clone, Copy)]
pub struct LockCtx {
	pub state: Signal<LockState>,
	pub settings: Signal<Option<LockSettings>>,
	/// The settings file remembers a lock, until the keychain has answered.
	pub hint: Signal<bool>,
	pub tries: Signal<Tries>,
	/// A password is being checked or saved.
	pub busy: Signal<bool>,
	pub error: Signal<Option<String>>,
	/// Something waits for the password.
	pub asking: Signal<Option<Guard>>,
	/// The dialog for a new password is open.
	pub choosing: Signal<bool>,
	act: CopyValue<Option<Act>>,
	idle: CopyValue<Idle>,
	keys: CopyValue<Arc<dyn KeyStore>>,
}

impl LockCtx {
	/// Must run inside a component. There is no lock until [`start`](Self::start) has looked.
	pub fn new(keys: Arc<dyn KeyStore>) -> Self {
		Self {
			state: Signal::new(LockState::Off),
			settings: Signal::new(None),
			hint: Signal::new(false),
			tries: Signal::new(Tries::default()),
			busy: Signal::new(false),
			error: Signal::new(None),
			asking: Signal::new(None),
			choosing: Signal::new(false),
			act: CopyValue::new(None),
			idle: CopyValue::new(Idle::new(now())),
			keys: CopyValue::new(keys),
		}
	}

	pub fn covers(&self) -> bool {
		self.state.read().covers(*self.hint.read())
	}

	/// Reads the settings, then goes on with `then`: the wallet asks the keychain only after the lock did.
	pub fn start(mut self, hint: bool, then: impl FnOnce() + 'static) {
		self.hint.set(hint);
		self.state.set(LockState::Reading);
		spawn_forever(async move {
			self.read().await;
			then();
		});
	}

	/// After the keychain did not answer.
	pub fn read_again(self) {
		spawn_forever(self.read());
	}

	async fn read(mut self) {
		let keys = self.keys.peek().clone();
		let read = aside(move || load(&*keys)).await.unwrap_or_else(|| Err("The keychain did not answer.".into()));
		let state = LockState::at_start(&read, *self.hint.peek());
		self.settings.set(read.ok().flatten());
		self.state.set(state);
	}

	/// Runs `act` once: at once when nothing has to be asked, otherwise after the right password.
	pub fn guard(mut self, what: Guard, act: impl FnOnce() + 'static) {
		let state = self.state.peek().clone();
		let asks = self.settings.peek().as_ref().is_some_and(|settings| match what {
			Guard::Secret => true,
			Guard::Payment => settings.payments,
			Guard::Trade => settings.trades,
		});
		match state {
			LockState::Off => act(),
			LockState::Open if !asks => act(),
			LockState::Open => {
				self.act.set(Some(Box::new(act)));
				self.error.set(None);
				self.asking.set(Some(what));
			},
			// Nobody can click behind a lock, and before the keychain has answered nobody knows whether to ask.
			LockState::Reading | LockState::Locked | LockState::Unreadable(_) => {},
		}
	}

	/// Leaves the question without doing what it was about.
	pub fn never_mind(mut self) {
		self.act.set(None);
		self.asking.set(None);
		self.error.set(None);
	}

	/// Opens the app or runs what waits, when the password is right.
	pub fn answer(mut self, text: String) {
		let Some(settings) = self.settings.peek().clone() else { return };
		if *self.busy.peek() || self.tries.peek().wait(Instant::now()).is_some() {
			return;
		}
		self.busy.set(true);
		self.error.set(None);
		spawn_forever(async move {
			let right = aside(move || settings.password.matches(&text)).await.unwrap_or(false);
			self.busy.set(false);
			if !right {
				self.tries.write().wrong(Instant::now());
				self.error.set(Some("Wrong password.".into()));
				return;
			}
			self.tries.write().right();
			self.idle.write().touch(now());
			if *self.state.peek() == LockState::Locked {
				self.state.set(LockState::Open);
			}
			// Gone when the question was closed or the app locked itself in the meantime.
			let act = self.act.write().take();
			self.asking.set(None);
			if let Some(act) = act {
				act();
			}
		});
	}

	/// False when there is nothing to lock with.
	fn lock(mut self) -> bool {
		if *self.state.peek() != LockState::Open {
			return false;
		}
		self.never_mind();
		self.choosing.set(false);
		self.error.set(None);
		self.state.set(LockState::Locked);
		true
	}

	/// Somebody uses the app, or with `used` false the clock ticks. True when that is too late and it has to lock.
	fn is_late(mut self, used: bool) -> bool {
		let settings = self.settings.peek();
		let minutes = settings.as_ref().filter(|settings| settings.app_lock).map(|settings| settings.idle_minutes);
		let late = minutes.is_some_and(|minutes| self.idle.write().is_over(now(), minutes));
		if used && !late {
			self.idle.write().touch(now());
		}
		late
	}

	/// Saves other settings with the same password, or removes the lock.
	pub fn change(mut self, new: Option<LockSettings>) {
		if self.busy.replace(true) {
			return;
		}
		self.error.set(None);
		spawn_forever(async move {
			let (keys, saved) = (self.keys.peek().clone(), new.clone());
			let done = aside(move || match &saved {
				Some(settings) => save(&*keys, settings),
				None => remove(&*keys),
			});
			let done = done.await.unwrap_or_else(|| Err("not finished".into()));
			self.busy.set(false);
			match done {
				Ok(()) => {
					self.state.set(if new.is_some() { LockState::Open } else { LockState::Off });
					self.idle.write().touch(now());
					self.settings.set(new);
					self.choosing.set(false);
				},
				Err(error) => self.error.set(Some(format!("Your system keychain did not save this: {error}"))),
			}
		});
	}

	/// The first password switches the app lock and the question before payments on, a later one leaves all switches as they are.
	pub fn choose(mut self, first: String, second: String) {
		if *self.busy.peek() {
			return;
		}
		if let Err(why) = new_password(&first, &second) {
			self.error.set(Some(why.into()));
			return;
		}
		self.busy.set(true);
		spawn_forever(async move {
			let password = aside(move || Password::new(&first)).await;
			self.busy.set(false);
			let Some(password) = password else { return };
			// The app may have locked itself in the meantime.
			if !*self.choosing.peek() {
				return;
			}
			let new = match self.settings.peek().clone() {
				Some(settings) => LockSettings { password, ..settings },
				None => LockSettings { password, app_lock: true, payments: true, trades: false, idle_minutes: 5 },
			};
			self.change(Some(new));
		});
	}

	/// The recovery phrase of the wallet in `folder` proves that it is the owner.
	pub fn forgotten(mut self, folder: PathBuf, phrase: String) {
		if *self.busy.peek() {
			return;
		}
		let keys = self.keys.peek().clone();
		let is_owner = parse_words(&phrase).is_ok_and(|words| SeedVault::new(folder, keys).holds(&words));
		if is_owner {
			self.tries.write().right();
			self.change(None);
		} else {
			self.error.set(Some("This is not the recovery phrase of the wallet on this computer.".into()));
		}
	}

	/// Without a wallet, a token of the LSP proves it. The app then goes on as after a start.
	pub fn forgotten_with_token(self, ctx: AppCtx, token: String) {
		self.remove_after(async move {
			let login = aside(owner::kept_login).await.unwrap_or_else(|| Err("not finished".into()))?;
			owner::prove(login.ok_or("This app has no login any more. Go back and try again.")?, token.trim().to_string()).await?;
			actions::start_over(ctx);
			Ok(())
		});
	}

	/// For an app without any login: there is nothing to prove and nothing to protect.
	pub fn forgotten_without_login(self, ctx: AppCtx) {
		self.remove_after(async move {
			if aside(owner::kept_login).await.unwrap_or_else(|| Err("not finished".into()))?.is_some() {
				return Err("This app signs in to an LSP by now. Go back and try again.".into());
			}
			if actions::sign_out(ctx).await { Ok(()) } else { Err("The login could not be removed, so the password stays.".into()) }
		});
	}

	/// Removes the password once `proof` is there.
	fn remove_after(mut self, proof: impl Future<Output = Result<(), String>> + 'static) {
		if self.busy.replace(true) {
			return;
		}
		self.error.set(None);
		spawn_forever(async move {
			let proof = proof.await;
			self.busy.set(false);
			match proof {
				Ok(()) => {
					self.tries.write().right();
					self.change(None);
				},
				Err(why) => self.error.set(Some(why)),
			}
		});
	}
}

fn now() -> i64 {
	crate::format::now_secs() as i64
}

/// Hides everything and forgets the recovery words that are shown or typed.
pub fn lock_now(wallet: crate::wallet::WalletCtx) {
	if wallet.lock.lock() {
		wallet.hide_words();
		crate::wallet::restore::clear_words(wallet);
	}
}

/// Somebody moved the mouse, pressed a key or came back to the window.
pub fn used(wallet: crate::wallet::WalletCtx) {
	if wallet.lock.is_late(true) {
		lock_now(wallet);
	}
}

/// Locks an app that nobody uses, and keeps the settings file's memory of the lock right.
pub fn use_lock(ctx: crate::state::AppCtx, wallet: crate::wallet::WalletCtx) {
	use_future(move || async move {
		loop {
			crate::platform::sleep_ms(1000).await;
			if wallet.lock.is_late(false) {
				lock_now(wallet);
			}
		}
	});
	use_effect(move || {
		let has_lock = match *wallet.lock.state.read() {
			LockState::Off => false,
			LockState::Open | LockState::Locked => true,
			LockState::Reading | LockState::Unreadable(_) => return,
		};
		let (mut prefs, mut hint) = (ctx.prefs, wallet.lock.hint);
		if prefs.peek().has_lock != has_lock {
			prefs.write().has_lock = has_lock;
		}
		hint.set(has_lock);
	});
}

#[cfg(test)]
pub mod fixtures {
	use super::*;
	use wallet_engine::seed::MemoryKeyStore;

	pub const PASSWORD: &str = "hunter22";

	/// A lock with the password [`PASSWORD`], in a keychain of its own.
	pub fn locked_with(mut lock: LockCtx, state: LockState, payments: bool) -> Arc<MemoryKeyStore> {
		let keys = Arc::new(MemoryKeyStore::default());
		let settings = LockSettings { password: Password::with_rounds(PASSWORD, 10), app_lock: true, payments, trades: false, idle_minutes: 5 };
		save(&*keys, &settings).unwrap();
		lock.keys.set(keys.clone());
		lock.settings.set(Some(settings));
		lock.state.set(state);
		keys
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use wallet_engine::seed::{KeyStoreError, MemoryKeyStore};

	fn settings() -> LockSettings {
		LockSettings { password: Password::with_rounds("hunter22", 10), app_lock: true, payments: false, trades: true, idle_minutes: 5 }
	}

	struct Shut;

	impl KeyStore for Shut {
		fn load(&self, _: &str) -> Result<Option<Vec<u8>>, KeyStoreError> {
			Err(KeyStoreError("locked".into()))
		}
		fn save(&self, _: &str, _: &[u8]) -> Result<(), KeyStoreError> {
			Err(KeyStoreError("locked".into()))
		}
		fn remove(&self, _: &str) -> Result<(), KeyStoreError> {
			Err(KeyStoreError("locked".into()))
		}
	}

	#[test]
	fn the_settings_come_back_from_the_keychain() {
		let keys = MemoryKeyStore::default();
		assert_eq!(load(&keys), Ok(None));
		save(&keys, &settings()).unwrap();
		let read = load(&keys).unwrap().unwrap();
		assert!(read.password.matches("hunter22"));
		assert_eq!((read.app_lock, read.payments, read.trades, read.idle_minutes), (true, false, true, 5));
		remove(&keys).unwrap();
		assert_eq!(load(&keys), Ok(None));
		assert!(save(&Shut, &settings()).is_err() && remove(&Shut).is_err());
		// Something else in its place is not the same as no lock.
		keys.save(ACCOUNT, b"hello").unwrap();
		assert!(load(&keys).is_err());
	}

	#[test]
	fn a_lock_saved_before_trades_had_a_switch_still_opens() {
		let keys = MemoryKeyStore::default();
		let mut old = serde_json::to_value(settings()).unwrap();
		old.as_object_mut().unwrap().remove("trades").unwrap();
		keys.save(ACCOUNT, old.to_string().as_bytes()).unwrap();
		let read = load(&keys).unwrap().unwrap();
		assert!(read.password.matches("hunter22") && !read.trades);
	}

	#[test]
	fn what_the_app_starts_with() {
		let only_payments = LockSettings { app_lock: false, payments: true, ..settings() };
		let table = [
			(Ok(Some(settings())), true, LockState::Locked),
			// The settings file is gone, the lock is not.
			(Ok(Some(settings())), false, LockState::Locked),
			(Ok(Some(only_payments)), true, LockState::Open),
			(Ok(None), false, LockState::Off),
			(Ok(None), true, LockState::Off),
			(Err("shut".to_string()), true, LockState::Unreadable("shut".to_string())),
			// Many computers have no keychain and never had a lock.
			(Err("shut".to_string()), false, LockState::Off),
		];
		for (read, hint, state) in table {
			assert_eq!(LockState::at_start(&read, hint), state, "{read:?} {hint}");
		}
	}

	#[test]
	fn only_open_and_off_show_the_app() {
		assert!(!LockState::Off.covers(true) && !LockState::Open.covers(true));
		assert!(LockState::Locked.covers(false) && LockState::Unreadable("x".into()).covers(false));
		assert!(LockState::Reading.covers(true));
		assert!(!LockState::Reading.covers(false), "nobody without a lock waits for the keychain");
	}

	#[test]
	fn wrong_tries_cost_more_and_more_time() {
		let start = Instant::now();
		let at = |secs: u64| start + Duration::from_secs(secs);
		let mut tries = Tries::default();
		for _ in 0..5 {
			assert_eq!(tries.wait(start), None);
			tries.wrong(start);
		}
		let mut now = 0;
		for expected in [30, 60, 120, 240, 480, 900, 900] {
			assert_eq!(tries.wait(at(now)), Some(expected));
			assert_eq!(tries.wait(at(now + expected - 1)), Some(1));
			now += expected;
			assert_eq!(tries.wait(at(now)), None);
			tries.wrong(at(now));
		}
		tries.right();
		assert_eq!(tries.wait(at(now)), None);
		tries.wrong(at(now));
		assert_eq!(tries.wait(at(now)), None, "it starts from the beginning");
	}

	#[test]
	fn an_idle_app_locks_itself() {
		let mut idle = Idle::new(1_000);
		assert!(!idle.is_over(1_299, 5));
		assert!(idle.is_over(1_300, 5));
		// The computer slept.
		assert!(idle.is_over(90_000, 5));
		idle.touch(90_000);
		assert!(!idle.is_over(90_100, 5));
		// The clock was set back: it counts from there.
		assert!(!idle.is_over(500, 5));
		assert!(!idle.is_over(799, 5));
		assert!(idle.is_over(800, 5));
	}

	#[test]
	fn a_new_password_is_checked_before_it_counts() {
		assert_eq!(new_password("12345", "12345"), Err("Use at least 6 characters."));
		assert_eq!(new_password("hunter22", "hunter23"), Err("The passwords are not the same."));
		assert_eq!(new_password("      ", "      "), Err("Use at least 6 characters."));
		assert_eq!(new_password("hunter22", "hunter22"), Ok(()));
		assert_eq!(new_password("ä🔑bcde", "ä🔑bcde"), Ok(()));
	}

	use std::cell::{Cell, RefCell};
	use std::rc::Rc;
	use std::sync::LazyLock;

	thread_local! {
		static PROBE: Cell<Option<crate::wallet::WalletCtx>> = const { Cell::new(None) };
	}

	#[component]
	fn Probe() -> Element {
		let wallet = use_context_provider(crate::wallet::WalletCtx::new);
		PROBE.with(|probe| probe.set(Some(wallet)));
		rsx! {}
	}

	/// Lets the page work until `reached`.
	fn until(dom: &mut VirtualDom, reached: impl Fn() -> bool) {
		static RUNTIME: LazyLock<tokio::runtime::Runtime> =
			LazyLock::new(|| tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap());
		RUNTIME.block_on(async {
			for _ in 0..300 {
				if dom.in_scope(ScopeId::ROOT, &reached) {
					return;
				}
				let _ = tokio::time::timeout(Duration::from_millis(100), dom.wait_for_work()).await;
				dom.process_events();
			}
			panic!("never happens");
		});
	}

	fn started(state: LockState, payments: bool) -> (VirtualDom, crate::wallet::WalletCtx, Arc<MemoryKeyStore>) {
		let mut dom = VirtualDom::new(Probe);
		dom.rebuild_in_place();
		let wallet = PROBE.with(|probe| probe.get()).unwrap();
		let keys = dom.in_scope(ScopeId::ROOT, || fixtures::locked_with(wallet.lock, state, payments));
		(dom, wallet, keys)
	}

	/// Counts how often an action ran.
	fn counter() -> (Rc<RefCell<u32>>, impl Fn() -> Box<dyn FnOnce()>) {
		let count = Rc::new(RefCell::new(0));
		let ran = count.clone();
		(count, move || {
			let ran = ran.clone();
			Box::new(move || *ran.borrow_mut() += 1)
		})
	}

	#[test]
	fn an_action_waits_for_the_password_and_runs_once() {
		let (mut dom, wallet, _) = started(LockState::Open, true);
		let lock = wallet.lock;
		let (count, act) = counter();
		dom.in_scope(ScopeId::ROOT, || {
			lock.guard(Guard::Payment, act());
			// A second click asks the same question again.
			lock.guard(Guard::Payment, act());
			assert_eq!((*lock.asking.peek(), *count.borrow()), (Some(Guard::Payment), 0));
			lock.answer("hunter2".into());
		});
		until(&mut dom, || lock.error.peek().is_some());
		assert_eq!(*count.borrow(), 0);
		dom.in_scope(ScopeId::ROOT, || lock.answer(fixtures::PASSWORD.into()));
		until(&mut dom, || lock.asking.peek().is_none());
		assert_eq!(*count.borrow(), 1);
		dom.in_scope(ScopeId::ROOT, || lock.answer(fixtures::PASSWORD.into()));
		until(&mut dom, || !*lock.busy.peek());
		assert_eq!(*count.borrow(), 1, "nothing waits any more");
	}

	#[test]
	fn what_is_asked_depends_on_the_switches() {
		let table = [
			(LockState::Off, false, false, Guard::Secret, 1),
			(LockState::Open, false, true, Guard::Payment, 1),
			(LockState::Open, false, false, Guard::Secret, 0),
			(LockState::Open, true, false, Guard::Payment, 0),
			(LockState::Open, true, false, Guard::Trade, 1),
			(LockState::Open, false, true, Guard::Trade, 0),
			(LockState::Reading, true, false, Guard::Payment, 0),
			(LockState::Locked, false, false, Guard::Payment, 0),
			(LockState::Locked, false, false, Guard::Trade, 0),
			(LockState::Unreadable(String::new()), false, false, Guard::Secret, 0),
		];
		for (state, payments, trades, what, runs) in table {
			let (dom, mut wallet, _) = started(state.clone(), payments);
			let (count, act) = counter();
			dom.in_scope(ScopeId::ROOT, || {
				wallet.lock.settings.write().as_mut().unwrap().trades = trades;
				wallet.lock.guard(what, act());
			});
			assert_eq!(*count.borrow(), runs, "{state:?} {payments} {trades} {what:?}");
		}
	}

	#[test]
	fn every_action_that_needs_it_asks_before_it_starts() {
		use crate::wallet::{backup, close, fixtures as wallets, lsp, onchain, restore, send, trade, WalletDialog};
		let ctx = |dom: &VirtualDom| dom.in_scope(ScopeId::ROOT, wallets::app);
		let (dom, mut wallet, _) = started(LockState::Open, true);
		let app = ctx(&dom);
		let mut lock = wallet.lock;
		dom.in_scope(ScopeId::ROOT, || {
			let asked = |what: Guard| {
				assert_eq!(*wallet.lock.asking.peek(), Some(what));
				wallet.lock.never_mind();
			};
			wallet.send.write().step = send::SendStep::Check(wallets::send_review());
			send::send(wallet);
			asked(Guard::Payment);
			assert!(matches!(wallet.send.peek().step, send::SendStep::Check(_)), "still on the check step");
			for side in [wallet_engine::money::Side::Buy, wallet_engine::money::Side::Sell] {
				let checked = trade::TradeStep::Check { cents: 1_000, price: 100_000.0 };
				wallet.trade.set(trade::TradeForm { step: checked.clone(), ..trade::TradeForm::new(side, None) });
				trade::place(wallet);
				assert_ne!(wallet.trade.peek().step, checked, "it asks only when its own switch is on");
				assert_eq!(*wallet.lock.asking.peek(), None);
				wallet.trade.write().step = checked.clone();
				lock.settings.write().as_mut().unwrap().trades = true;
				trade::place(wallet);
				assert_eq!(wallet.trade.peek().step, checked, "still on the check step");
				asked(Guard::Trade);
				lock.settings.write().as_mut().unwrap().trades = false;
			}
			for dialog in [WalletDialog::Move { sats: 5_000 }, WalletDialog::OpenAccount { sats: 5_000, fee_sats: 1, high_fee: false }] {
				wallet.ask_for(dialog);
				onchain::confirm(wallet);
				asked(Guard::Payment);
				assert!(!wallet.confirm.peek().busy);
			}
			wallet.close.write().reviewed(Ok(wallets::close_review(false)));
			close::close(wallet);
			asked(Guard::Secret);
			assert!(!wallet.close.peek().busy);
			wallet.backup.set(wallets::phrase_shown());
			wallet.hide_words();
			backup::reveal(wallet);
			asked(Guard::Secret);
			assert!(!wallet.backup.peek().busy);
			restore::begin(wallet);
			restore::restore(app, wallet);
			asked(Guard::Secret);
			assert_eq!(wallet.restore.peek().as_ref().unwrap().step, restore::Step::Typing);
			wallet.lsp.write().node_id = "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798@a.example.com:9735".into();
			lsp::switch(app, wallet);
			asked(Guard::Secret);
			lsp::back_to_standard(app, wallet);
			asked(Guard::Secret);
			assert!(!wallet.lsp.peek().busy);
		});
	}

	#[test]
	fn locking_forgets_the_words_on_the_screen() {
		use crate::wallet::{fixtures as wallets, restore};
		let (dom, mut wallet, _) = started(LockState::Open, false);
		dom.in_scope(ScopeId::ROOT, || {
			wallet.backup.set(wallets::phrase_shown());
			restore::begin(wallet);
			wallet.restore.write().as_mut().unwrap().type_words("legal winner", 0, 0);
			lock_now(wallet);
			assert!(wallet.lock.covers());
			assert!(wallet.backup.peek().shown(true).is_none());
			assert!(wallet.restore.peek().as_ref().unwrap().entry.is_empty());
		});
	}

	#[test]
	fn a_question_that_was_closed_runs_nothing() {
		let (mut dom, wallet, _) = started(LockState::Open, true);
		let lock = wallet.lock;
		let (count, act) = counter();
		let leave: [fn(LockCtx); 2] = [LockCtx::never_mind, |lock| assert!(lock.lock())];
		for leave in leave {
			dom.in_scope(ScopeId::ROOT, || {
				lock.guard(Guard::Secret, act());
				lock.answer(fixtures::PASSWORD.into());
				leave(lock);
				assert_eq!(*lock.asking.peek(), None);
			});
			until(&mut dom, || !*lock.busy.peek());
		}
		assert_eq!(*count.borrow(), 0);
	}

	#[test]
	fn five_wrong_passwords_make_it_wait() {
		let (mut dom, wallet, _) = started(LockState::Locked, false);
		let lock = wallet.lock;
		for _ in 0..FREE_TRIES {
			dom.in_scope(ScopeId::ROOT, || lock.answer("wrong".into()));
			until(&mut dom, || !*lock.busy.peek());
		}
		dom.in_scope(ScopeId::ROOT, || {
			lock.answer(fixtures::PASSWORD.into());
			assert!(!*lock.busy.peek() && *lock.state.peek() == LockState::Locked, "not even looked at");
		});
	}

	#[test]
	fn it_locks_when_nobody_uses_it() {
		let (dom, wallet, _) = started(LockState::Open, false);
		let mut lock = wallet.lock;
		dom.in_scope(ScopeId::ROOT, || {
			used(wallet);
			assert!(!lock.is_late(false));
			lock.idle.set(Idle::new(now() - 5 * 60));
			assert!(lock.is_late(false));
			// The first move of the mouse after a night does not count as use.
			used(wallet);
			assert_eq!(*lock.state.peek(), LockState::Locked);
			lock.state.set(LockState::Open);
			lock.settings.write().as_mut().unwrap().app_lock = false;
			used(wallet);
			assert_eq!(*lock.state.peek(), LockState::Open, "switched off");
		});
	}

	#[test]
	fn a_password_is_set_changed_and_removed() {
		let (mut dom, wallet, keys) = started(LockState::Off, false);
		let mut lock = wallet.lock;
		remove(&*keys).unwrap();
		dom.in_scope(ScopeId::ROOT, || {
			lock.settings.set(None);
			lock.choosing.set(true);
			lock.choose("short".into(), "short".into());
			assert_eq!(lock.error.peek().as_deref(), Some("Use at least 6 characters."));
			lock.choose("first one".into(), "first one".into());
		});
		until(&mut dom, || *lock.state.peek() == LockState::Open);
		let saved = load(&*keys).unwrap().unwrap();
		assert!(saved.password.matches("first one") && saved.app_lock && saved.payments && !saved.trades);
		dom.in_scope(ScopeId::ROOT, || {
			assert!(!*lock.choosing.peek());
			lock.change(Some(LockSettings { payments: false, trades: true, ..saved }));
		});
		until(&mut dom, || !*lock.busy.peek());
		dom.in_scope(ScopeId::ROOT, || {
			lock.choosing.set(true);
			lock.choose("second one".into(), "second one".into());
		});
		until(&mut dom, || !*lock.choosing.peek());
		let saved = load(&*keys).unwrap().unwrap();
		assert!(saved.password.matches("second one") && !saved.payments && saved.trades, "the switches stay");
		dom.in_scope(ScopeId::ROOT, || lock.change(None));
		until(&mut dom, || *lock.state.peek() == LockState::Off);
		assert_eq!(load(&*keys), Ok(None));
	}

	#[test]
	fn a_keychain_that_does_not_save_changes_nothing() {
		let (mut dom, wallet, _) = started(LockState::Open, true);
		let mut lock = wallet.lock;
		dom.in_scope(ScopeId::ROOT, || {
			lock.keys.set(Arc::new(Shut));
			lock.change(None);
		});
		until(&mut dom, || !*lock.busy.peek());
		dom.in_scope(ScopeId::ROOT, || {
			assert!(lock.error.peek().as_ref().unwrap().contains("did not save this: "));
			assert!(*lock.state.peek() == LockState::Open && lock.settings.peek().is_some());
		});
	}

	#[test]
	fn without_a_wallet_the_password_goes_only_after_the_proof() {
		let (mut dom, wallet, keys) = started(LockState::Locked, true);
		let lock = wallet.lock;
		dom.in_scope(ScopeId::ROOT, || lock.remove_after(async { Err("This token has no admin rights.".into()) }));
		until(&mut dom, || lock.error.peek().is_some());
		dom.in_scope(ScopeId::ROOT, || {
			assert!(*lock.state.peek() == LockState::Locked && !*lock.busy.peek());
			assert!(load(&*keys).unwrap().is_some(), "the password stays");
			lock.remove_after(async { Ok(()) });
		});
		until(&mut dom, || *lock.state.peek() == LockState::Off);
		assert_eq!(load(&*keys), Ok(None));
	}

	#[test]
	fn the_recovery_phrase_removes_a_forgotten_password() {
		const WORDS: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";
		const OTHER: &str = "abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon abandon about";
		let folder = tempfile::tempdir().unwrap();
		let (mut dom, wallet, keys) = started(LockState::Locked, true);
		let lock = wallet.lock;
		SeedVault::new(folder.path().into(), keys.clone()).import(WORDS).unwrap();
		for wrong in [OTHER, "hello", ""] {
			dom.in_scope(ScopeId::ROOT, || {
				lock.forgotten(folder.path().into(), wrong.into());
				assert!(lock.error.peek().is_some() && lock.covers(), "{wrong}");
			});
		}
		dom.in_scope(ScopeId::ROOT, || lock.forgotten(folder.path().into(), format!("  {}", WORDS.to_uppercase())));
		until(&mut dom, || *lock.state.peek() == LockState::Off);
		assert_eq!(load(&*keys), Ok(None));
	}

	#[test]
	fn the_start_reads_the_lock_before_anything_else() {
		let (mut dom, wallet, _) = started(LockState::Off, false);
		let lock = wallet.lock;
		let (count, act) = counter();
		dom.in_scope(ScopeId::ROOT, || {
			lock.start(true, act());
			assert!(lock.covers(), "covered from the first picture on");
		});
		assert_eq!(*count.borrow(), 0);
		until(&mut dom, || *lock.state.peek() == LockState::Locked);
		until(&mut dom, || *count.borrow() == 1);
	}
}
