//! The wallet's side of the app.

mod bar;
mod chart;
mod history;
mod home;
mod intro;
mod onchain;
pub mod parts;
mod quit;
mod receive;
mod restore;
mod send;
mod settings;
mod start;
mod trade;

pub use quit::CloseDialogs;

use dioxus::prelude::*;
use wallet_engine::engine::Phase;

use crate::shell::Side;
use crate::state::AppCtx;
use crate::ui::widgets::Icon;
use crate::wallet::restore::begin;
use crate::wallet::{amount, wallet_dot, Fresh, Problem, WalletCtx, WalletDialog, WalletPage, WalletState};
#[cfg(test)]
use crate::wallet::Asking;

#[component]
pub fn WalletSide() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	// This side stays in the page while the other one is shown.
	use_effect(move || {
		if ctx.side() == Side::Lsp {
			wallet.hide_words();
		}
	});
	let onrestore = move |_| begin(wallet);
	let state = wallet.state.read().clone();
	if wallet.restore.read().is_some() && state != WalletState::Opening {
		return rsx! { restore::Restore {} };
	}
	match state {
		WalletState::None => rsx! { intro::IntroPages { onrestore } },
		WalletState::Opening => {
			let text = match *wallet.fresh.read() {
				Some(Fresh::Created) => "Creating your wallet",
				Some(Fresh::Restored) => "Restoring your wallet",
				None => "Opening your wallet",
			};
			rsx! { start::Wait { text } }
		},
		WalletState::Closing => rsx! { start::Wait { text: "Closing your wallet" } },
		WalletState::NotOpened(problem) => rsx! { start::Trouble { problem, onrestore } },
		WalletState::Open(Phase::Failed { reason }) => rsx! { start::Trouble { problem: stopped(&reason), onrestore } },
		WalletState::Open(Phase::Damaged) => rsx! { start::Trouble { problem: damaged(), onrestore } },
		// It ends itself to use another provider and opens again at once.
		WalletState::Open(Phase::Stopped) if wallet.lsp.read().busy => rsx! { start::Wait { text: "Restarting your wallet" } },
		WalletState::Open(Phase::Stopped) => rsx! { start::Trouble { problem: stopped(""), onrestore } },
		WalletState::Open(_) => rsx! { Pages {} },
	}
}

/// The node's own data, broken or an old copy. Without it only the provider can end the account.
fn damaged() -> Problem {
	let text = "It is damaged, or too old because this computer was restored from a backup. Your bitcoin is not lost. A repair keeps the old data and starts new data. Your provider then closes the account, and its bitcoin comes back to your on-chain account. That can take a day or longer.";
	Problem { title: "Your account's data can't be used", text: text.into(), retry: true, repair: true, ..Problem::default() }
}

fn stopped(reason: &str) -> Problem {
	let reason = if reason.is_empty() { String::new() } else { format!(" ({reason})") };
	let text = format!("Your bitcoin is safe. Open the wallet again to keep your dollars steady.{reason}");
	Problem { title: "The wallet stopped", text, retry: true, ..Default::default() }
}

#[component]
fn Dialogs() -> Element {
	let wallet = use_context::<WalletCtx>();
	let dialog = wallet.dialog.read().clone();
	match dialog {
		Some(WalletDialog::Trade { .. }) => rsx! { trade::TradeDialog {} },
		Some(WalletDialog::Send) => rsx! { send::SendDialog {} },
		Some(WalletDialog::Receive) => rsx! { receive::ReceiveDialog {} },
		Some(WalletDialog::CloseAccount) => rsx! { settings::account::CloseDialog {} },
		Some(dialog) => rsx! { onchain::OnchainDialog { dialog } },
		None => rsx! {},
	}
}

/// The page, and below it the way to the other one.
#[component]
fn Pages() -> Element {
	let wallet = use_context::<WalletCtx>();
	let page = *wallet.page.read();
	rsx! {
		div { class: "wallet-page",
			match page {
				WalletPage::Home => rsx! { home::Home {} },
				WalletPage::History => rsx! { history::History {} },
				WalletPage::Settings => rsx! { settings::Settings {} },
			}
		}
		nav { class: "wallet-tabs", "aria-label": "Wallet",
			for (to, icon, label) in [(WalletPage::Home, "home", "Home"), (WalletPage::History, "clock", "History"), (WalletPage::Settings, "sliders", "Settings")] {
				button {
					key: "{label}",
					class: if to == page { "on" } else { "" },
					"aria-current": (to == page).then_some("page"),
					onclick: move |_| {
						let mut page = wallet.page;
						if to == WalletPage::Settings {
							// A second click leads back to the list.
							wallet.open_setting(None);
						}
						page.set(to);
					},
					Icon { name: icon, size: 18 }
					"{label}"
				}
			}
		}
		Dialogs {}
	}
}

/// The wallet in the LSP's sidebar.
#[component]
pub fn WalletCard() -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let snapshot = wallet.snapshot.read();
	let dot = wallet_dot(&wallet.state.read(), &snapshot);
	rsx! {
		button { class: "wallet-card", onclick: move |_| ctx.show(Side::Wallet),
			span { class: "field-label", "Stable Channels Wallet" }
			strong { "{amount(snapshot.total_sats, snapshot.price)}" }
			span { class: "wallet-card-state", span { class: "dot {dot.tone}" } "{dot.label}" }
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::shell::Parts;
	use crate::state::{Connection, Forms, Nav, Prefs};
	use crate::wallet::intro::Intro;
	use crate::wallet::restore::{RestoreForm, Step};
	use wallet_engine::node::Broken;
	use wallet_engine::restore::Found;
	use wallet_engine::snapshot::{ChannelSnapshot, ShownPrice, WalletSnapshot};

	#[component]
	fn Probe(parts: Parts, state: WalletState, card: bool, #[props(default = Some(100_000.0))] usd: Option<f64>) -> Element {
		use_context_provider(|| {
			let mut ctx = AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false);
			ctx.parts.set(parts);
			ctx
		});
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.state.set(state.clone());
			wallet.snapshot.set(WalletSnapshot {
				price: usd.map(|usd| ShownPrice { usd, trusted: true }),
				total_sats: 50_000,
				lsp_connected: true,
				channel: Some(ChannelSnapshot {
					ready: true,
					usable: true,
					usd: 30.0,
					usd_sats: 30_000,
					btc_sats: 12_000,
					spendable_sats: 40_000,
					receivable_sats: 0,
					sell_limit: wallet_engine::money::SellLimit { max_cents: 0, lsp_limited: false },
					buy_max_cents: 0,
					..Default::default()
				}),
				onchain: wallet_engine::node::OnchainView { total_sats: 8_000, ..Default::default() },
				..Default::default()
			});
			wallet
		});
		if card { rsx! { WalletCard {} } } else { rsx! { WalletSide {} } }
	}

	#[component]
	fn RestoreProbe(parts: Parts, step: Step, phrase: &'static str, focused: Option<usize>) -> Element {
		use_context_provider(|| {
			let mut ctx = AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false);
			ctx.parts.set(parts);
			ctx
		});
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.snapshot.set(crate::wallet::fixtures::account());
			let mut form = RestoreForm::new(0);
			form.type_words(phrase, 0, 0);
			(form.step, form.focused) = (step, focused);
			wallet.restore.set(Some(form));
			wallet
		});
		rsx! { WalletSide {} }
	}

	fn restoring(parts: Parts, step: Step, phrase: &'static str, focused: Option<usize>) -> String {
		let mut dom = VirtualDom::new_with_props(RestoreProbe, RestoreProbeProps { parts, step, phrase, focused });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn restoring_over_a_wallet_says_what_happens_to_it() {
		for (parts, warns) in [(NOTHING, false), (LSP, false), (WALLET, true)] {
			let html = restoring(parts, Step::Typing, "", None);
			assert!(html.contains("paste your full recovery phrase into any box"));
			assert_eq!(html.contains("This replaces the wallet on this computer"), warns);
			assert_eq!(html.contains("I have the recovery phrase of that wallet"), warns);
		}
	}

	#[test]
	fn a_restore_says_which_lsp_is_asked() {
		let html = restoring(NOTHING, Step::Typing, "", None);
		assert!(html.contains("only ask the Stable Channels LSP") && html.contains("If you used another LSP"));
	}

	#[component]
	fn OldAppProbe(old: bool, restoring: bool, seen: bool) -> Element {
		use_context_provider(|| {
			let prefs = Prefs { intro_done: seen, ..Default::default() };
			AppCtx::new(Connection::new(), Forms::default(), Nav::default(), prefs, false)
		});
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.old_app.set(old);
			wallet.restore.set(restoring.then(|| RestoreForm::new(0)));
			wallet
		});
		rsx! { WalletSide {} }
	}

	#[test]
	fn the_old_wallet_is_named_before_a_new_one_is_made() {
		// The first page, the page with both choices and the page for the words.
		for (restoring, seen) in [(false, false), (false, true), (true, true)] {
			for old in [true, false] {
				let mut dom = VirtualDom::new_with_props(OldAppProbe, OldAppProbeProps { old, restoring, seen });
				dom.rebuild_in_place();
				let html = dioxus_ssr::render(&dom);
				assert_eq!(html.contains("close that channel in the old version first"), old, "{restoring} {seen}");
				assert_eq!(html.contains("releases/tag/v0.9.9"), old);
			}
		}
	}

	#[test]
	fn the_word_boxes_help_and_keep_quiet() {
		let html = restoring(NOTHING, Step::Typing, "ab", Some(0));
		assert_eq!(html.matches("aria-label=\"Word ").count(), 12);
		for off in ["autocomplete=\"off\"", "autocorrect=\"off\"", "autocapitalize=\"off\"", "spellcheck=\"false\""] {
			assert_eq!(html.matches(off).count(), 12, "{off}");
		}
		assert!(["abandon", "ability", "able", "about"].iter().all(|word| html.contains(&format!(">{word}<"))));
		let left = restoring(NOTHING, Step::Typing, "ab", None);
		assert!(!left.contains(">ability<") && left.contains("not in the word list"));
	}

	#[test]
	fn an_open_account_is_not_closed_by_accident() {
		const PHRASE: &str = "legal winner thank year wave sausage worth useful legal winner thank yellow";
		let html = restoring(NOTHING, Step::Ask(Found::AccountOpen), PHRASE, None);
		assert!(html.contains("still has an open account") && html.contains("Restore anyway") && html.contains("Cancel"));
		let html = restoring(NOTHING, Step::Ask(Found::Unknown), PHRASE, None);
		assert!(html.contains("check for an open account") && html.contains("Continue anyway"));
		assert!(restoring(NOTHING, Step::Looking, PHRASE, None).contains("Restoring..."));
	}

	fn page(parts: Parts, state: WalletState) -> String {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { parts, state, card: false, usd: Some(100_000.0) });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	const NOTHING: Parts = Parts { wallet: false, lsp: false };
	const WALLET: Parts = Parts { wallet: true, lsp: false };
	const LSP: Parts = Parts { wallet: false, lsp: true };

	#[component]
	fn IntroProbe(parts: Parts, intro: Intro, seen: bool) -> Element {
		use_context_provider(|| {
			let prefs = Prefs { intro_done: seen, ..Default::default() };
			let mut ctx = AppCtx::new(Connection::new(), Forms::default(), Nav::default(), prefs, false);
			ctx.parts.set(parts);
			ctx
		});
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.intro.set(intro);
			wallet
		});
		rsx! { WalletSide {} }
	}

	fn intro(parts: Parts, intro: Intro, seen: bool) -> String {
		let mut dom = VirtualDom::new_with_props(IntroProbe, IntroProbeProps { parts, intro, seen });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn a_new_user_agrees_first_and_then_chooses() {
		let html = intro(NOTHING, Intro::default(), false);
		assert!(html.contains("Your keys, your bitcoin.") && html.contains("https://stablechannels.com/privacy.html"));
		assert!(html.contains("Skip") && html.contains("Page 1 of 6") && html.contains("I run an LSP"));
		assert!(!html.contains("Create wallet") && !html.contains("Tick the box") && !html.contains(">Back<"));
		let mut asked = Intro::default();
		asked.next();
		assert!(intro(NOTHING, asked, false).contains("Tick the box to continue"));
		let mut ready = Intro::default();
		ready.agree(true);
		ready.skip();
		let html = intro(NOTHING, ready, false);
		assert!(html.contains("Create wallet") && html.contains("Restore wallet") && html.contains("support@stablechannels.com"));
		assert!(html.contains(">Back<") && !html.contains("Skip"));
		assert!(!intro(LSP, ready, false).contains("I run an LSP"), "an operator has the switch");
	}

	#[test]
	fn the_intro_is_shown_once() {
		let html = intro(NOTHING, Intro::default(), true);
		assert!(html.contains("Create wallet") && !html.contains(">Back<") && !html.contains("Page 6"));
	}

	#[test]
	fn a_new_wallet_says_what_is_going_on() {
		for (fresh, text) in [(None, "Opening your wallet"), (Some(Fresh::Created), "Creating your wallet"), (Some(Fresh::Restored), "Restoring your wallet")] {
			assert!(fresh_page(WalletState::Opening, fresh).contains(text));
		}
		let failed = || WalletState::NotOpened(Problem { title: "Full", text: "The disk is full.".into(), retry: true, ..Default::default() });
		assert!(fresh_page(failed(), Some(Fresh::Created)).contains(">Back<"));
		assert!(!fresh_page(failed(), None).contains(">Back<"));
	}

	#[component]
	fn FreshProbe(state: WalletState, fresh: Option<Fresh>) -> Element {
		use_context_provider(|| AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false));
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.state.set(state.clone());
			wallet.fresh.set(fresh);
			wallet
		});
		rsx! { WalletSide {} }
	}

	fn fresh_page(state: WalletState, fresh: Option<Fresh>) -> String {
		let mut dom = VirtualDom::new_with_props(FreshProbe, FreshProbeProps { state, fresh });
		dom.rebuild_in_place();
		dioxus_ssr::render(&dom)
	}

	#[test]
	fn opening_shows_that_it_works() {
		assert!(page(WALLET, WalletState::Opening).contains("Opening your wallet"));
		assert!(page(WALLET, WalletState::Closing).contains("Closing your wallet"));
	}

	#[test]
	fn the_home_page_shows_the_money_and_the_state() {
		for (phase, state) in [(Phase::Starting, "Syncing"), (Phase::Running, "Online")] {
			let html = page(WALLET, WalletState::Open(phase));
			for text in ["$50.00", "$30.00", "$12.00", state] {
				assert!(html.contains(text), "{text} is missing");
			}
			assert!(!html.contains("internet connection"));
		}
		let html = page(WALLET, WalletState::Open(Phase::Retrying { reason: "fees: timeout".into(), local: false, seconds: 8 }));
		assert!(html.contains("$50.00"), "the last balance stays in view");
		assert!(html.contains("Check your internet connection"));
		let html = page(WALLET, WalletState::Open(Phase::Retrying { reason: "no space".into(), local: true, seconds: 8 }));
		assert!(html.contains("disk has free space") && html.contains("every 8 seconds") && !html.contains("internet connection"));
		for (why, text) in [(Broken::NotSaved, "Check that this computer's disk has free space"), (Broken::Crashed, "Something went wrong in the wallet")] {
			let html = page(WALLET, WalletState::Open(Phase::Broken { why, seconds: 8 }));
			assert!(html.contains("$50.00") && html.contains("Restarting"));
			assert!(html.replace("&#39;", "'").contains(text), "{text} is missing");
			assert!(!html.contains("internet connection"));
		}
	}

	#[test]
	fn without_a_price_the_balance_is_shown_in_bitcoin() {
		let props = ProbeProps { parts: WALLET, state: WalletState::Open(Phase::Running), card: false, usd: None };
		let mut dom = VirtualDom::new_with_props(Probe, props);
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("Fetching price...") && html.contains("0.00 050 000 BTC"));
	}

	thread_local! {
		static SIDES: std::cell::Cell<Option<(AppCtx, WalletCtx)>> = const { std::cell::Cell::new(None) };
	}

	#[component]
	fn SidesProbe() -> Element {
		let ctx = use_context_provider(|| {
			let mut ctx = AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false);
			ctx.parts.set(Parts { wallet: true, lsp: true });
			ctx
		});
		let wallet = use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.backup.set(crate::wallet::fixtures::phrase_shown());
			wallet
		});
		use_hook(|| SIDES.with(|cell| cell.set(Some((ctx, wallet)))));
		rsx! { WalletSide {} }
	}

	/// Both sides stay in the page, so the words have to be taken out of it.
	#[test]
	fn the_words_are_hidden_when_the_other_side_is_shown() {
		let mut dom = VirtualDom::new(SidesProbe);
		dom.rebuild_in_place();
		let (ctx, wallet) = SIDES.with(|cell| cell.get()).unwrap();
		let turn = |dom: &mut VirtualDom, side| {
			dom.in_scope(ScopeId::ROOT, || ctx.show(side));
			dom.process_events();
			dom.render_immediate(&mut dioxus::core::NoOpMutations);
			dom.process_events();
			*wallet.backup.peek() == crate::wallet::fixtures::phrase_shown()
		};
		assert!(turn(&mut dom, crate::shell::Side::Wallet));
		assert!(!turn(&mut dom, crate::shell::Side::Lsp));
	}

	#[test]
	fn a_problem_offers_only_what_helps() {
		for (retry, restore) in [(true, false), (false, true), (true, true), (false, false)] {
			let html = page(WALLET, WalletState::NotOpened(Problem { title: "Locked", text: "Unlock it.".into(), retry, restore, repair: false }));
			assert!(html.contains("Locked") && html.contains("Unlock it."));
			assert_eq!((html.contains("Try again"), html.contains("Restore a wallet")), (retry, restore));
			assert!(!html.contains("Create wallet"), "a new wallet never hides the old one");
		}
		for phase in [Phase::Stopped, Phase::Failed { reason: "disk full".into() }] {
			let html = page(WALLET, WalletState::Open(phase));
			assert!(html.contains("The wallet stopped") && html.contains("Try again"));
		}
	}

	#[test]
	fn damaged_data_can_be_repaired() {
		let html = page(WALLET, WalletState::NotOpened(Problem { title: "Damaged", repair: true, ..Default::default() }));
		assert!(html.contains(r#"class="btn primary">Repair<"#) && !html.contains("Try again"), "{html}");
		let html = page(WALLET, WalletState::Open(Phase::Damaged));
		assert!(html.contains("Your account") && html.contains("closes the account"), "{html}");
		assert!(html.contains("restored from a backup"), "an old copy is not damaged: {html}");
		assert!(html.contains(r#"class="btn">Repair<"#) && html.contains(r#"class="btn primary">Try again<"#), "{html}");
	}

	#[component]
	fn DialogProbe(asking: Option<Asking>, tray: bool) -> Element {
		use_context_provider(|| AppCtx::new(Connection::new(), Forms::default(), Nav::default(), Prefs::default(), false));
		use_context_provider(|| {
			let mut wallet = WalletCtx::new();
			wallet.asking.set(asking);
			wallet.tray.set(tray);
			wallet
		});
		rsx! { CloseDialogs {} }
	}

	#[test]
	fn closing_the_app_explains_itself() {
		let dialog = |asking, tray| {
			let mut dom = VirtualDom::new_with_props(DialogProbe, DialogProbeProps { asking, tray });
			dom.rebuild_in_place();
			dioxus_ssr::render(&dom)
		};
		assert!(!dialog(None, true).contains("button"));
		let place = if cfg!(target_os = "macos") { "menu bar" } else { "tray" };
		let first = dialog(Some(Asking::FirstClose), true);
		assert!(first.contains("Stable Channels keeps running") && first.contains(place));
		assert!(first.contains("Keep running") && first.contains(">Quit<"));
		assert!(!dialog(Some(Asking::FirstClose), false).contains(place), "it is only minimised there");
		let quit = dialog(Some(Asking::Quit("A trade is waiting for its answer.")), true);
		assert!(quit.contains("A trade is waiting for its answer.") && quit.contains("Quit anyway"));
	}

	#[test]
	fn the_lsp_side_shows_the_wallets_balance() {
		let mut dom = VirtualDom::new_with_props(Probe, ProbeProps { parts: WALLET, state: WalletState::Open(Phase::Running), card: true, usd: Some(100_000.0) });
		dom.rebuild_in_place();
		let html = dioxus_ssr::render(&dom);
		assert!(html.contains("Stable Channels Wallet") && html.contains("$50.00") && html.contains("Online"));
	}
}
