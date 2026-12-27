//! The pages a new user sees before there is a wallet.

use dioxus::prelude::*;
use wallet_engine::engine::OpenMode;

use crate::state::AppCtx;
use crate::ui::widgets::{BrandMark, Icon};
use crate::ui::wallet::start::OldApp;
use crate::wallet::intro::{Intro, IntroPage};
use crate::wallet::{self, WalletCtx};

pub const PRIVACY_URL: &str = "https://stablechannels.com/privacy.html";
pub const SUPPORT_EMAIL: &str = "support@stablechannels.com";

/// Nothing is made on this computer before the last page.
#[component]
pub fn IntroPages(onrestore: EventHandler<()>) -> Element {
	let ctx = use_context::<AppCtx>();
	let mut intro = use_context::<WalletCtx>().intro;
	use_hook(|| {
		if ctx.prefs.peek().intro_done {
			intro.set(Intro::seen());
		}
	});
	let now = intro();
	let (title, text) = now.page.words();
	let number = now.page as usize;
	let count = IntroPage::EACH.len();
	rsx! {
		div { class: "start intro",
			div { class: "intro-top",
				if now.has_back() {
					button { class: "btn sm ghost", onclick: move |_| intro.write().back(), "Back" }
				}
				if now.page != IntroPage::Ready {
					button { class: "btn sm ghost skip", onclick: move |_| intro.write().skip(), "Skip" }
				}
			}
			div { class: "intro-page", key: "{title}",
				Art { page: now.page }
				h1 { "{title}" }
				p { "{text}" }
				if matches!(now.page, IntroPage::Welcome | IntroPage::Ready) {
					OldApp {}
				}
				if now.page == IntroPage::Welcome {
					Consent {}
				}
				if now.page == IntroPage::Ready {
					p { class: "small", "Need help? Email " a { href: "mailto:{SUPPORT_EMAIL}", "{SUPPORT_EMAIL}" } }
				}
			}
			div { class: "intro-foot",
				if !now.is_seen() {
					div { class: "beam", role: "img", "aria-label": "Page {number + 1} of {count}",
						for index in 0..count {
							span { key: "{index}", class: if index <= number { "on" } else { "" } }
						}
					}
				}
				if now.page == IntroPage::Ready {
					Choices { onrestore }
				} else {
					button { class: "btn primary block", onclick: move |_| intro.write().next(), "Continue" }
				}
				if !ctx.parts.read().lsp && matches!(now.page, IntroPage::Welcome | IntroPage::Ready) {
					button { class: "btn ghost block", onclick: move |_| ctx.add_lsp(), "I run an LSP and only want to manage it" }
				}
			}
		}
	}
}

#[component]
fn Choices(onrestore: EventHandler<()>) -> Element {
	let ctx = use_context::<AppCtx>();
	let wallet = use_context::<WalletCtx>();
	let ready = wallet.intro.read().may_start();
	let done = move || {
		let mut prefs = ctx.prefs;
		if !prefs.peek().intro_done {
			prefs.write().intro_done = true;
		}
	};
	rsx! {
		button { class: "btn primary block", disabled: !ready, onclick: move |_| {
				done();
				wallet::open(ctx, wallet, OpenMode::Create);
			},
			"Create wallet"
		}
		button { class: "btn block", disabled: !ready, onclick: move |_| {
				done();
				onrestore.call(());
			},
			"Restore wallet"
		}
	}
}

#[component]
fn Consent() -> Element {
	let mut intro = use_context::<WalletCtx>().intro;
	let now = intro();
	rsx! {
		label { class: "consent",
			input { r#type: "checkbox", checked: now.may_start(), onchange: move |e| intro.write().agree(e.checked()) }
			span {
				"I agree to the "
				a { href: PRIVACY_URL, target: "_blank", rel: "noopener noreferrer", "privacy policy and terms of service" }
				"."
			}
		}
		div { class: "consent-hint", role: "status", if now.nudged() { "Tick the box to continue" } }
	}
}

/// The picture on top of a page.
#[component]
fn Art(page: IntroPage) -> Element {
	let icon = match page {
		IntroPage::Welcome => return rsx! { div { class: "intro-art", BrandMark { height: 84 } } },
		IntroPage::Target => {
			return rsx! {
				div { class: "intro-art", "aria-hidden": "true",
					div { class: "intro-bar",
						span { "$60 in dollars" }
						span { "$40 in bitcoin" }
						i {}
						b {}
					}
				}
			};
		},
		IntroPage::Add => "arrow-down-left",
		IntroPage::Stay => "refresh",
		IntroPage::Control => "key",
		IntroPage::Ready => "check",
	};
	rsx! {
		div { class: "intro-art", "aria-hidden": "true",
			span { class: "intro-tile", Icon { name: icon, size: 44 } }
		}
	}
}
