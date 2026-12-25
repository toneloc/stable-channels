//! The Assistant chat: its state, the model picker, and how a live answer is built up.
// The web build shows the Assistant page but can't run an agent, so replies never arrive there.
#![cfg_attr(not(feature = "native"), allow(dead_code))]

use std::collections::{HashMap, HashSet};

use crate::models::{Asked, CliModel, Picks, Pull, DEFAULT_EFFORT, EFFORTS, PULLS, SUGGESTED_PULL};

/// What answers for a picker entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
	Claude,
	/// The Codex CLI, through its app-server.
	Codex,
	/// A model Ollama has on this computer.
	Ollama(String),
	/// A saved OpenAI-compatible endpoint, by its id.
	Endpoint(String),
	/// Listed so it can be found, but it can't answer yet.
	Unsupported,
}

/// One entry of the model picker, built from what this computer has.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelOption {
	pub id: String,
	pub name: String,
	pub sub: String,
	pub source: Source,
	pub usable: bool,
	/// A saved endpoint whose API key went with the last run: picking it asks for the key.
	pub asks_key: bool,
	/// It has a setup panel: picking a row that can't answer opens it.
	pub help: bool,
	/// It may answer, but its sign-in couldn't be read: picking it also opens its panel.
	pub unsure: bool,
}

/// One row of the second dropdown: a model of the provider picked in the first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
	pub id: String,
	pub name: String,
	pub sub: String,
	pub chosen: bool,
	pub usable: bool,
	pub older: bool,
}

/// Who runs an endpoint's model: a preset provider, or any OpenAI-compatible address.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
	Anthropic,
	OpenAi,
	Gemini,
	OpenRouter,
	#[default]
	Other,
}

/// A provider the form knows: its address, where to get a key, and which models to suggest first.
#[derive(Debug, PartialEq, Eq)]
pub struct Preset {
	pub provider: Provider,
	pub name: &'static str,
	pub base_url: &'static str,
	pub key_page: &'static str,
	/// Model id prefixes, best first; the newest model with the first matching prefix is suggested.
	pub prefer: &'static [&'static str],
}

pub const PRESETS: [Preset; 4] = [
	Preset { provider: Provider::Anthropic, name: "Anthropic", base_url: "https://api.anthropic.com/v1", key_page: "https://console.anthropic.com/settings/keys", prefer: &["claude-sonnet", "claude-haiku", "claude-opus"] },
	Preset { provider: Provider::OpenAi, name: "OpenAI", base_url: "https://api.openai.com/v1", key_page: "https://platform.openai.com/api-keys", prefer: &["gpt-5-mini", "gpt-5", "gpt-4.1-mini"] },
	Preset { provider: Provider::Gemini, name: "Google Gemini", base_url: "https://generativelanguage.googleapis.com/v1beta/openai", key_page: "https://aistudio.google.com/apikey", prefer: &["gemini-2.5-flash", "gemini-flash"] },
	Preset { provider: Provider::OpenRouter, name: "OpenRouter", base_url: "https://openrouter.ai/api/v1", key_page: "https://openrouter.ai/keys", prefer: &["anthropic/claude-sonnet", "openai/gpt-5-mini"] },
];

/// A provider's preset; None for Other.
pub fn preset(provider: Provider) -> Option<&'static Preset> {
	PRESETS.iter().find(|p| p.provider == provider)
}

/// The model to suggest from a provider's list: the newest with the first preferred prefix that matches, else the first; None for Other.
pub fn suggested(provider: Provider, ids: &[String]) -> Option<String> {
	let preset = preset(provider)?;
	preset.prefer.iter().find_map(|prefix| ids.iter().filter(|id| id.starts_with(prefix)).max().cloned()).or_else(|| ids.first().cloned())
}

/// A saved endpoint; its API key is never saved with it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Endpoint {
	pub id: String,
	pub name: String,
	pub base_url: String,
	pub model: String,
	pub needs_key: bool,
	/// Endpoints saved before providers existed read as Other.
	#[serde(default)]
	pub provider: Provider,
}

/// Who answers for an endpoint, as the picker and footnote name it: the provider, or the address's host.
fn answers_from(e: &Endpoint) -> &str {
	preset(e.provider).map_or_else(|| host(&e.base_url), |p| p.name)
}

/// An API key, which debug output never shows.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str("Secret([hidden])")
	}
}

/// A preset provider's model list, as far as the form knows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Models {
	/// Continue hasn't been pressed for this key.
	#[default]
	NotLoaded,
	Loading,
	Loaded(Vec<String>),
	/// The list couldn't be read; the model's id is typed instead.
	Failed,
}

/// The "Add a provider" form, or the request for a saved endpoint's key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EndpointForm {
	/// The saved endpoint whose key is asked for again; None for a new endpoint.
	pub editing: Option<String>,
	/// None while a provider is being chosen.
	pub provider: Option<Provider>,
	pub name: String,
	pub base_url: String,
	pub model: String,
	pub key: Secret,
	pub models: Models,
	pub error: Option<String>,
}

/// A new endpoint id; ids are never reused, so a removed endpoint's conversation can't carry over to a new one.
fn new_id() -> String {
	let mut buf = [0u8; 8];
	getrandom::getrandom(&mut buf).expect("the OS random source failed");
	buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// The host (and port) of an address, as the picker and footnote name it.
fn host(url: &str) -> &str {
	let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
	rest.split(['/', '?', '#']).next().unwrap_or(rest)
}

/// What Ollama has, as far as the page knows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Ollama {
	/// Not asked yet.
	#[default]
	Unknown,
	NotInstalled,
	/// Installed as a command, which serves it.
	NotRunning,
	/// Installed as the macOS app, which runs it when opened.
	AppClosed,
	/// Another account holds Ollama's port, so nothing is sent there.
	Untrusted,
	/// Each model with whether it can use tools.
	Models(Vec<(String, bool)>),
}

pub const CLAUDE: &str = "claude";
pub const CODEX: &str = "codex";
/// The Codex version this app was tested with; older ones are asked to update.
pub const MIN_CODEX: &str = "0.157.0";

/// How Claude Code is signed in, as `claude auth status` says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
	ClaudeAccount,
	Console,
	Other,
}

/// The Claude plan, when Claude Code says which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Plan {
	Pro,
	Max,
	Team,
	Enterprise,
}

impl Plan {
	pub fn name(self) -> &'static str {
		match self {
			Plan::Pro => "Pro",
			Plan::Max => "Max",
			Plan::Team => "Team",
			Plan::Enterprise => "Enterprise",
		}
	}
}

/// Whether Claude Code can answer here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
	NotInstalled,
	/// Installed; its sign-in is being checked.
	Checking,
	SignedOut,
	SignedIn { method: Method, plan: Option<Plan> },
	/// Installed, but its sign-in couldn't be read; a question says if it isn't signed in.
	Unchecked,
	/// The web build can't start programs.
	DesktopOnly,
}

impl Availability {
	/// Only a definite "not installed" or "not signed in" stops a question.
	pub fn usable(self) -> bool {
		matches!(self, Self::Checking | Self::SignedIn { .. } | Self::Unchecked)
	}
}

/// How Codex is signed in, as its app-server says; the account's email is never kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodexSignIn {
	/// ChatGPT, with the plan's name when Codex says which.
	ChatGpt(Option<&'static str>),
	ApiKey,
	Other,
}

/// Whether Codex can answer here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Codex {
	#[default]
	NotInstalled,
	/// Older than the version this app was tested with.
	TooOld(String),
	Checking,
	SignedOut,
	/// Waiting for the ChatGPT page in the browser; `login` is Codex's id for it.
	SigningIn { url: String, login: String },
	SignedIn(CodexSignIn),
	/// Installed, but its sign-in couldn't be read; a question says if it isn't signed in.
	Unchecked,
}

impl Codex {
	/// Only a definite "missing" or "not signed in" stops a question.
	pub fn usable(&self) -> bool {
		matches!(self, Self::Checking | Self::SignedIn(_) | Self::Unchecked)
	}
}

/// Codex's line in the picker: who is signed in, or what's missing.
fn codex_sub(codex: &Codex) -> String {
	match codex {
		Codex::NotInstalled => "Not installed".into(),
		Codex::TooOld(_) => "Needs an update".into(),
		Codex::Checking => "Checking\u{2026}".into(),
		Codex::SignedOut => "Not signed in".into(),
		Codex::SigningIn { .. } => "Signing in\u{2026}".into(),
		Codex::SignedIn(CodexSignIn::ChatGpt(Some(plan))) => format!("Signed in with ChatGPT \u{b7} {plan} plan"),
		Codex::SignedIn(CodexSignIn::ChatGpt(None)) => "Signed in with ChatGPT".into(),
		Codex::SignedIn(CodexSignIn::ApiKey) => "Signed in with an API key".into(),
		Codex::SignedIn(CodexSignIn::Other) => "Signed in".into(),
		Codex::Unchecked => "Couldn't check sign-in".into(),
	}
}

fn entry(id: &str, name: &str, sub: &str, source: Source, usable: bool) -> ModelOption {
	ModelOption { id: id.to_string(), name: name.to_string(), sub: sub.to_string(), source, usable, asks_key: false, help: false, unsure: false }
}

/// Claude Code's line in the picker: who is signed in, or what's missing.
fn claude_sub(claude: Availability) -> String {
	match claude {
		Availability::SignedIn { method, plan } => {
			let who = match method {
				Method::ClaudeAccount => "Claude account",
				Method::Console => "Anthropic Console account",
				Method::Other => "Signed in",
			};
			plan.map_or(who.to_string(), |p| format!("{who} \u{b7} {} plan", p.name()))
		},
		Availability::Checking => "Checking\u{2026}".into(),
		Availability::SignedOut => "Not signed in".into(),
		Availability::Unchecked => "Couldn't check sign-in".into(),
		Availability::NotInstalled => "Not installed".into(),
		Availability::DesktopOnly => "Desktop app only".into(),
	}
}

fn count(models: usize) -> String {
	if models == 1 { "1 model".into() } else { format!("{models} models") }
}

/// The picker's groups, from what this computer has; a group with nothing in it isn't shown.
pub fn picker_groups(chat: &Chat) -> Vec<(&'static str, Vec<ModelOption>)> {
	let desktop = chat.claude != Availability::DesktopOnly;
	let ollama = |sub: &str, help: bool| vec![ModelOption { help, ..entry("ollama", "Ollama", sub, Source::Unsupported, false) }];
	let local = match &chat.ollama {
		_ if !desktop => ollama("Desktop app only", false),
		Ollama::Unknown => ollama("Looking for Ollama\u{2026}", false),
		Ollama::NotInstalled => ollama("Not installed", true),
		Ollama::NotRunning | Ollama::AppClosed => ollama("Ollama isn't running", true),
		Ollama::Untrusted => ollama("Another account may be answering on Ollama's port", true),
		Ollama::Models(models) if models.is_empty() => ollama("No models pulled yet", true),
		Ollama::Models(models) => match chat.ollama_model() {
			Some(name) => vec![ModelOption { help: true, ..entry("ollama", "Ollama", &count(models.len()), Source::Ollama(name), true) }],
			None => ollama("No model that can use tools", true),
		},
	};
	let codex_sub = if desktop { codex_sub(&chat.codex) } else { "Desktop app only".into() };
	let agents = vec![
		ModelOption { help: desktop, unsure: chat.claude == Availability::Unchecked, ..entry(CLAUDE, "Claude Code", &claude_sub(chat.claude), Source::Claude, chat.claude.usable()) },
		ModelOption { help: desktop, unsure: desktop && chat.codex == Codex::Unchecked, ..entry(CODEX, "Codex", &codex_sub, Source::Codex, desktop && chat.codex.usable()) },
	];
	let endpoints = chat
		.endpoints
		.iter()
		.map(|e| {
			let (id, source) = (format!("endpoint:{}", e.id), Source::Endpoint(e.id.clone()));
			if !desktop {
				entry(&id, &e.name, "Desktop app only", source, false)
			} else if e.needs_key && !chat.keys.holds(e) {
				ModelOption { asks_key: true, ..entry(&id, &e.name, "Add its API key again", source, false) }
			} else {
				entry(&id, &e.name, &format!("{} \u{b7} {}", e.model, answers_from(e)), source, true)
			}
		})
		.collect();
	[("On this computer", local), ("CLI agents", agents), ("Endpoints", endpoints)].into_iter().filter(|(_, options)| !options.is_empty()).collect()
}

/// Said where each provider is set up.
pub const CHECK_FIGURES: &str = "Answers can be wrong, so check a figure on its own page before acting on it.";

/// Why the picked model can't answer, said under the message box; None when it can.
pub fn footnote(chat: &Chat) -> Option<String> {
	if chat.claude == Availability::DesktopOnly {
		return Some("The assistant runs in the desktop app.".into());
	}
	if chat.model_ready() {
		return None;
	}
	let why = match chat.selected().map(|m| m.source) {
		Some(Source::Claude) if chat.claude == Availability::SignedOut => "Claude Code needs you to sign in. Open the model list for help.",
		Some(Source::Claude) => "Claude Code isn't installed on this computer. Open the model list for help.",
		Some(Source::Codex) if matches!(chat.codex, Codex::SignedOut | Codex::SigningIn { .. }) => "Codex needs you to sign in. Open the model list for help.",
		Some(Source::Codex) => "Codex isn't ready on this computer. Open the model list for help.",
		_ => "That model isn\u{2019}t available now. Pick another one.",
	};
	Some(why.into())
}

/// A button in a setup panel that does the step for the user.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupAction {
	SignIn,
	CancelSignIn,
	SignOut,
}

/// One step in a setup panel under its label (none when empty): a command to copy, a page to open, or a button (its text and what it does).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SetupStep {
	pub label: &'static str,
	pub command: Option<String>,
	pub link: Option<(&'static str, String)>,
	pub action: Option<(&'static str, SetupAction)>,
	/// Its command gets the Ollama model picked in the dropdown above it.
	pub pull: bool,
}

/// What a row's setup panel says: what it needs, how it stands, and what to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setup {
	pub title: String,
	pub needs: Option<&'static str>,
	pub status: String,
	pub steps: Vec<SetupStep>,
	pub note: Option<&'static str>,
	/// What went wrong the last time a button here was used.
	pub problem: Option<String>,
	/// Whether checking again can change what the panel says.
	pub recheck: bool,
	/// Where to run the steps' commands, when there are any.
	pub run_in: Option<String>,
}

const CLAUDE_NEEDS: &str = "Needs a Claude Pro, Max, Team or Enterprise plan, or an Anthropic Console account. The Free plan doesn't include it.";
const NO_TERMINAL: &str = "No terminal? Add an Anthropic API key instead (Add a provider \u{2192} Anthropic, paid per use).";
const OLLAMA_NEEDS: &str = "No account needed. Models run on this computer.";
const STOPPED: &str = "Ollama is installed, but it isn't running.";
const UNREAD: &str = "Installed, but its sign-in couldn't be read.";
const CODEX_NEEDS: &str = "Needs a ChatGPT account. The Free plan works, with limits.";
const CODEX_OWN_SIGN_IN: &str = "This sign-in is only for this app. The ChatGPT app and Codex in your terminal keep their own.";

fn run_step(label: &'static str, command: &str) -> SetupStep {
	SetupStep { label, command: Some(command.to_string()), ..SetupStep::default() }
}

/// The ChatGPT desktop app, which brings its own Codex on macOS.
fn chatgpt_app() -> SetupStep {
	SetupStep { label: "Install the ChatGPT app, which includes Codex", link: Some(("Download the ChatGPT app \u{2197}", "https://chatgpt.com/download/".into())), ..SetupStep::default() }
}

fn action_step(label: &'static str, text: &'static str, action: SetupAction) -> SetupStep {
	SetupStep { label, action: Some((text, action)), ..SetupStep::default() }
}

/// Says where to run a panel's commands, by the name each OS gives its terminal, and what for when nothing has to be run; None when no step has one.
fn run_in(steps: &[SetupStep], purpose: Option<&str>, os: &str) -> Option<String> {
	let which = match steps.iter().filter(|step| step.command.is_some()).count() {
		0 => return None,
		1 => "the command",
		_ => "each command",
	};
	let place = match os {
		"macos" => "the Terminal app",
		"windows" => "PowerShell",
		_ => "your terminal",
	};
	Some(match purpose {
		Some(purpose) => format!("{purpose} run this in {place}."),
		None => format!("Run {which} in {place}."),
	})
}

/// The setup panel for a picker row, with commands for this OS; rows without one, and the web build, have none.
pub fn setup(chat: &Chat, id: &str, os: &str) -> Option<Setup> {
	let option = picker_groups(chat).into_iter().flat_map(|(_, options)| options).find(|m| m.id == id && m.help)?;
	let panel = |needs, status: &str, steps: Vec<SetupStep>, note| {
		let run_in = run_in(&steps, None, os);
		Setup { title: option.name.clone(), needs, status: status.to_string(), steps, note, problem: None, recheck: true, run_in }
	};
	// One that already works: its command is there for whoever wants it.
	let ready = |status: &str, purpose: &str, step: SetupStep| {
		let run_in = run_in(std::slice::from_ref(&step), Some(purpose), os);
		Setup { run_in, ..panel(None, status, vec![step], Some(CHECK_FIGURES)) }
	};
	let get = |label| chat.pulling().map(|tag| SetupStep { pull: true, ..run_step(label, &format!("ollama pull {tag}")) });
	let more = || SetupStep { label: "Get another model", link: Some(("See models that can use tools \u{2197}", "https://ollama.com/search?c=tools".into())), ..SetupStep::default() };
	let pull = || get("Get a model").unwrap_or_else(more);
	if id == CLAUDE {
		let install = run_step("Install", if os == "windows" { "irm https://claude.ai/install.ps1 | iex" } else { "curl -fsSL https://claude.ai/install.sh | bash" });
		let sign_in = || run_step("Sign in (opens your browser)", "claude auth login");
		return Some(match chat.claude {
			Availability::SignedIn { method, plan } => {
				let who = match method {
					Method::ClaudeAccount => "your Claude account",
					Method::Console => "your Anthropic Console account",
					Method::Other => "its own sign-in",
				};
				let plan = plan.map(|p| format!(" ({} plan)", p.name())).unwrap_or_default();
				let status = format!("Claude Code on this computer, signed in with {who}{plan}. Answers use only the node's read-only tools.");
				ready(&status, "To sign out,", run_step("", "claude auth logout"))
			},
			Availability::Checking => panel(Some(CLAUDE_NEEDS), "Checking\u{2026}", Vec::new(), None),
			Availability::SignedOut => panel(Some(CLAUDE_NEEDS), "Installed, not signed in.", vec![sign_in()], Some(NO_TERMINAL)),
			Availability::Unchecked => panel(Some(CLAUDE_NEEDS), UNREAD, vec![sign_in()], Some(NO_TERMINAL)),
			Availability::NotInstalled | Availability::DesktopOnly => panel(Some(CLAUDE_NEEDS), "Not installed on this computer.", vec![install, sign_in()], Some(NO_TERMINAL)),
		});
	}
	if id == CODEX {
		let needs = Some(CODEX_NEEDS);
		let sign_in = || action_step("", "Sign in with ChatGPT \u{2197}", SetupAction::SignIn);
		let problem = chat.codex_note.clone();
		// Codex signs in and out in this app, so a check can't change either of these.
		let recheck = !matches!(chat.codex, Codex::SigningIn { .. } | Codex::SignedIn(_));
		return Some(Setup { problem, recheck, ..match &chat.codex {
			Codex::NotInstalled => {
				let cli = run_step("Install (needs Node.js)", "npm install -g @openai/codex");
				let steps = if os == "macos" { vec![chatgpt_app(), SetupStep { label: "Or install the Codex CLI", ..cli }] } else { vec![cli] };
				panel(needs, "Codex isn't installed.", steps, None)
			},
			Codex::TooOld(version) => {
				let app = if os == "macos" { " If it came with the ChatGPT app, update the app." } else { "" };
				let status = format!("Codex {version} is too old for this app. Update it to {} or newer.{app}", crate::assistant::MIN_CODEX);
				panel(needs, &status, vec![run_step("Update", "npm install -g @openai/codex@latest")], None)
			},
			Codex::Checking => panel(needs, "Checking\u{2026}", Vec::new(), None),
			Codex::SignedOut => panel(needs, "Installed, not signed in.", vec![sign_in()], Some(CODEX_OWN_SIGN_IN)),
			Codex::Unchecked => panel(needs, UNREAD, vec![sign_in()], Some(CODEX_OWN_SIGN_IN)),
			Codex::SigningIn { url, .. } => {
				let open = SetupStep { label: "Page didn't open?", link: Some(("Open the ChatGPT sign-in page \u{2197}", url.clone())), ..SetupStep::default() };
				panel(needs, "Finish signing in on the ChatGPT page in your browser.", vec![open, action_step("", "Cancel sign-in", SetupAction::CancelSignIn)], None)
			},
			Codex::SignedIn(how) => {
				let who = match how {
					CodexSignIn::ChatGpt(Some(plan)) => format!("ChatGPT ({plan} plan)"),
					CodexSignIn::ChatGpt(None) => "ChatGPT".into(),
					CodexSignIn::ApiKey | CodexSignIn::Other => "its own sign-in".into(),
				};
				let status = format!("Signed in with {who}. Answers use only the node's read-only tools.");
				panel(None, &status, vec![action_step("", "Sign out of Codex here", SetupAction::SignOut)], Some(CHECK_FIGURES))
			},
		} });
	}
	if id == "ollama" {
		return match &chat.ollama {
			Ollama::NotInstalled => {
				let install = match os {
					"linux" => run_step("Install (free, no account)", "curl -fsSL https://ollama.com/install.sh | sh"),
					_ => SetupStep { label: "Install (free, no account)", link: Some(("Download Ollama \u{2197}", "https://ollama.com/download".into())), ..SetupStep::default() },
				};
				// Its installer starts it too, so there is no step for that.
				Some(panel(None, "Ollama isn't installed.", vec![install, pull()], None))
			},
			Ollama::NotRunning => Some(panel(None, STOPPED, vec![run_step("Start it", "ollama serve")], None)),
			Ollama::AppClosed => Some(panel(None, STOPPED, vec![run_step("Start it", "open -a Ollama")], None)),
			Ollama::Models(models) if models.is_empty() => Some(panel(Some(OLLAMA_NEEDS), "Ollama is running with no models.", vec![pull()], None)),
			Ollama::Untrusted => Some(panel(Some(OLLAMA_NEEDS), "Port 11434 belongs to another account, so nothing is sent there. Stop that one, or run Ollama as yourself.", Vec::new(), None)),
			Ollama::Models(_) if !option.usable => Some(panel(None, "None of your models can use tools, so they can't read the node.", vec![pull()], None)),
			Ollama::Models(models) => {
				let status = format!("Ollama on this computer, running with {}. Answers use only the node's read-only tools.", count(models.len()));
				Some(ready(&status, "To get another model, pick one and", get("").unwrap_or_else(more)))
			},
			Ollama::Unknown => None,
		};
	}
	None
}

/// Whether a Claude Code error says its sign-in is gone or refused.
pub fn signed_out(text: &str) -> bool {
	const SAYS: [&str; 11] = ["/login", "log in again", "login again", "sign in again", "not logged in", "not signed in", "invalid api key", "oauth token", "authentication_error", "token has expired", "invalid_grant"];
	let lower = text.to_lowercase();
	SAYS.iter().any(|s| lower.contains(s)) || lower.split(|c: char| !c.is_ascii_alphanumeric()).any(|word| word == "401")
}

/// A CLI agent's error that means it's signed out becomes one fixed sentence; true when its session should end and its row be checked again.
pub fn sign_in_again(source: &Source, error: String) -> (String, bool) {
	match source {
		Source::Claude if signed_out(&error) => (format!("Claude Code needs you to sign in again. Open the model list for help. {STARTS_OVER}"), true),
		Source::Codex if signed_out(&error) => (format!("Codex needs you to sign in again. Open the model list for help. {STARTS_OVER}"), true),
		_ => (error, false),
	}
}

/// Said when an answer is stopped, because its session ends with it.
pub const STARTS_OVER: &str = "The next question starts a new conversation.";
pub const TIMED_OUT: &str = "No answer after 5 minutes, so it was stopped. The next question starts a new conversation.";

/// Most lookups one answer may make.
pub const MAX_LOOKUPS: usize = 200;
pub const TOO_MANY_LOOKUPS: &str = "The model made more than 200 lookups for one answer, so it was stopped. The next question starts a new conversation.";

/// How a tool call went.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
	Running,
	Ok,
	Failed,
}

/// One tool call behind an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
	/// The agent's id for the call, which its result refers back to.
	pub id: String,
	pub tool: String,
	pub result: String,
	pub outcome: Outcome,
}

/// A piece of an answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Block {
	Text(String),
	Table { head: Vec<String>, rows: Vec<Vec<String>> },
}

/// An answer: the tool calls behind it and what it says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reply {
	pub steps: Vec<Step>,
	pub blocks: Vec<Block>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
	User(String),
	Assistant(Reply),
}

/// The conversation on the Assistant page; kept in memory only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Chat {
	pub messages: Vec<Message>,
	/// A reply is on its way.
	pub thinking: bool,
	pub model_id: String,
	pub picker_open: bool,
	pub draft: String,
	/// Bumped whenever the draft is emptied (a question or New chat), so the page builds the message box again empty.
	pub composer: u64,
	/// Indexes of answers whose tool calls are unfolded.
	pub expanded: HashSet<usize>,
	/// Bumped by New chat, so a reply asked for in an earlier chat is dropped.
	pub generation: u64,
	pub claude: Availability,
	pub codex: Codex,
	/// Why the last Codex sign-in or sign-out didn't work, shown in its panel.
	pub codex_note: Option<String>,
	/// A Codex sign-in or sign-out is under way.
	pub codex_busy: bool,
	/// Bumped when a Codex sign-in or sign-out starts or ends, so a check that overlapped one leaves Codex's row alone.
	pub codex_seq: u64,
	/// The codex_seq the newest status check started at.
	pub check_seq: u64,
	/// The row whose setup panel is open in the picker.
	pub panel: Option<String>,
	/// Bumped by each status check, so only the newest one's result applies.
	pub checks: u64,
	/// A status check is on its way.
	pub checking: bool,
	pub ollama: Ollama,
	/// What Claude Code and Codex offer; empty until they've said.
	pub claude_models: Vec<CliModel>,
	pub codex_models: Vec<CliModel>,
	pub picks: Picks,
	/// The second dropdown, with the picked provider's models, is open.
	pub models_open: bool,
	/// The Ollama model its panel's command gets.
	pub pull: &'static str,
	pub endpoints: Vec<Endpoint>,
	/// API keys by endpoint id: read from the keychain when the page opens, or given in this run.
	pub keys: Keys,
	pub keychain: Keychain,
	pub form: Option<EndpointForm>,
}

/// Whether API keys outlive the app: the system keychain works, or there's none and keys last until the app closes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Keychain {
	#[default]
	Unknown,
	Works,
	Missing,
}

/// The line under the API key field.
pub fn key_hint(keychain: Keychain) -> &'static str {
	match keychain {
		Keychain::Works => "Kept in your system's keychain.",
		Keychain::Unknown | Keychain::Missing => "No keychain found: kept until the app closes.",
	}
}

/// What a saved form changed: the endpoints to write to disk, and the endpoint whose key goes in the keychain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Submitted {
	/// Some when an endpoint was added.
	pub endpoints: Option<Vec<Endpoint>>,
	pub key_for: Option<String>,
}

/// API keys by endpoint id, each with the address it was given for; debug output never shows them.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Keys(HashMap<String, (String, String)>);

impl std::fmt::Debug for Keys {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "Keys({} hidden)", self.0.len())
	}
}

impl Keys {
	/// Whether this run holds a key given for this endpoint's address.
	fn holds(&self, e: &Endpoint) -> bool {
		self.0.get(&e.id).is_some_and(|(at, _)| at == address(&e.base_url))
	}
}

/// Where API keys live between runs; errors carry nothing, so no key or keychain text can leak through them.
pub trait KeyStore: Send + Sync {
	fn get(&self, id: &str) -> Result<Option<String>, ()>;
	fn set(&self, id: &str, key: &str) -> Result<(), ()>;
	fn delete(&self, id: &str) -> Result<(), ()>;
}

fn address(base_url: &str) -> &str {
	base_url.trim().trim_end_matches('/')
}

/// What the keychain keeps for an endpoint: its key together with the address it was given for, so a saved file pointed elsewhere gets no key.
pub fn sealed_key(e: &Endpoint, key: &str) -> String {
	serde_json::json!({"base_url": address(&e.base_url), "key": key}).to_string()
}

/// The key in a keychain entry, if it was given for this endpoint's address.
fn unsealed_key(stored: &str, e: &Endpoint) -> Option<String> {
	let sealed: serde_json::Value = serde_json::from_str(stored).ok()?;
	let key = sealed.get("key")?.as_str()?.trim();
	(sealed.get("base_url")?.as_str()? == address(&e.base_url) && !key.is_empty()).then(|| key.to_string())
}

/// The keys the keychain holds for saved endpoints that need one and whose key this run doesn't have yet; a failed read means no keychain.
pub fn stored_keys(store: &dyn KeyStore, endpoints: &[Endpoint], held: &Keys) -> (Vec<(String, String)>, Keychain) {
	let mut found = Vec::new();
	for e in endpoints.iter().filter(|e| e.needs_key && !held.holds(e)) {
		match store.get(&e.id) {
			Ok(Some(stored)) => found.extend(unsealed_key(&stored, e).map(|key| (e.id.clone(), key))),
			Ok(None) => {},
			Err(()) => return (found, Keychain::Missing),
		}
	}
	(found, Keychain::Works)
}

impl Default for Chat {
	fn default() -> Self {
		Self {
			messages: Vec::new(),
			thinking: false,
			model_id: CLAUDE.to_string(),
			picker_open: false,
			draft: String::new(),
			composer: 0,
			expanded: HashSet::new(),
			generation: 0,
			claude: Availability::NotInstalled,
			codex: Codex::NotInstalled,
			codex_note: None,
			codex_busy: false,
			codex_seq: 0,
			check_seq: 0,
			panel: None,
			checks: 0,
			checking: false,
			ollama: Ollama::Unknown,
			claude_models: Vec::new(),
			codex_models: Vec::new(),
			picks: Picks::default(),
			models_open: false,
			pull: SUGGESTED_PULL,
			endpoints: Vec::new(),
			keys: Keys::default(),
			keychain: Keychain::Unknown,
			form: None,
		}
	}
}

impl Chat {
	/// Adds the question; returns the chat generation and the trimmed text, or None when blank or a reply is pending.
	pub fn ask(&mut self, question: &str) -> Option<(u64, String)> {
		let question = question.trim();
		if question.is_empty() || self.thinking {
			return None;
		}
		self.messages.push(Message::User(question.to_string()));
		self.thinking = true;
		self.picker_open = false;
		self.models_open = false;
		self.form = None;
		self.draft.clear();
		self.composer += 1;
		Some((self.generation, question.to_string()))
	}

	/// The answer being built for this generation, started on first use; None for an earlier chat.
	fn reply(&mut self, generation: u64) -> Option<&mut Reply> {
		if generation != self.generation || !self.thinking {
			return None;
		}
		if !matches!(self.messages.last(), Some(Message::Assistant(_))) {
			self.messages.push(Message::Assistant(Reply { steps: Vec::new(), blocks: Vec::new() }));
		}
		match self.messages.last_mut() {
			Some(Message::Assistant(reply)) => Some(reply),
			_ => None,
		}
	}

	/// Notes a lookup the answer makes; false when it has made too many and must end.
	pub fn add_step(&mut self, generation: u64, id: &str, tool: &str) -> bool {
		let Some(reply) = self.reply(generation) else { return true };
		if reply.steps.len() >= MAX_LOOKUPS {
			return false;
		}
		reply.steps.push(Step { id: id.to_string(), tool: tool.to_string(), result: String::new(), outcome: Outcome::Running });
		true
	}

	pub fn finish_step(&mut self, generation: u64, id: &str, result: &str, failed: bool) {
		if let Some(step) = self.reply(generation).and_then(|r| r.steps.iter_mut().find(|s| s.id == id)) {
			step.result = result.to_string();
			step.outcome = if failed { Outcome::Failed } else { Outcome::Ok };
		}
	}

	pub fn add_text(&mut self, generation: u64, text: &str) {
		if let Some(reply) = self.reply(generation) {
			reply.blocks.extend(to_blocks(text));
		}
	}

	/// Ends the answer; an error is added as its last line and any call still running counts as failed.
	pub fn end_reply(&mut self, generation: u64, error: Option<String>) {
		let Some(reply) = self.reply(generation) else { return };
		for step in reply.steps.iter_mut().filter(|s| s.outcome == Outcome::Running) {
			step.outcome = Outcome::Failed;
			step.result = "No result".to_string();
		}
		if let Some(error) = error {
			reply.blocks.push(Block::Text(error));
		}
		self.thinking = false;
	}

	/// Ends the answer on its way; what arrived so far stays, without the lookups it cut off.
	pub fn stop(&mut self) {
		if let Some(reply) = self.reply(self.generation) {
			reply.steps.retain(|s| s.outcome != Outcome::Running);
		}
		self.end_reply(self.generation, Some(format!("Stopped. {STARTS_OVER}")));
	}

	pub fn new_chat(&mut self) {
		self.messages.clear();
		self.expanded.clear();
		self.draft.clear();
		self.composer += 1;
		self.thinking = false;
		self.picker_open = false;
		self.models_open = false;
		self.panel = None;
		self.generation += 1;
	}

	/// The picker entry chosen now, if this computer still has it.
	pub fn selected(&self) -> Option<ModelOption> {
		picker_groups(self).into_iter().flat_map(|(_, options)| options).find(|m| m.id == self.model_id)
	}

	/// Picks a model; one that can't run is ignored, and a saved endpoint without its key asks for it. Another model starts a new chat, since it can't see the earlier replies.
	pub fn select(&mut self, id: &str) {
		// The answer on its way belongs to the model that was picked; Stop comes first.
		if self.thinking {
			return;
		}
		let Some(option) = picker_groups(self).into_iter().flat_map(|(_, options)| options).find(|m| m.id == id) else { return };
		if let (true, Source::Endpoint(saved)) = (option.asks_key, &option.source) {
			if let Some(e) = self.endpoints.iter().find(|e| &e.id == saved) {
				self.form = Some(EndpointForm { editing: Some(e.id.clone()), name: e.name.clone(), base_url: e.base_url.clone(), model: e.model.clone(), ..EndpointForm::default() });
			}
			return;
		}
		if !option.usable {
			if option.help {
				self.show_setup(id);
			}
			return;
		}
		if id != self.model_id && !self.messages.is_empty() {
			self.new_chat();
		}
		self.model_id = id.to_string();
		// Picked, and its panel says why its sign-in is unknown and what to do.
		if option.unsure && option.help {
			self.form = None;
			self.panel = Some(id.to_string());
			return;
		}
		self.picker_open = false;
		self.panel = None;
	}

	/// The Ollama model that answers: the chosen one if it's still here, else the first that can use tools.
	pub fn ollama_model(&self) -> Option<String> {
		let Ollama::Models(models) = &self.ollama else { return None };
		let mut able = models.iter().filter(|(_, tools)| *tools).map(|(name, _)| name);
		able.clone().find(|name| Some(*name) == self.picks.ollama.as_ref()).or_else(|| able.next()).cloned()
	}

	/// The picked CLI's models, and the model and effort kept for it.
	fn cli(&self) -> Option<(&[CliModel], &Option<String>, &Option<String>)> {
		match self.model_id.as_str() {
			CLAUDE => Some((&self.claude_models, &self.picks.claude, &self.picks.claude_effort)),
			CODEX => Some((&self.codex_models, &self.picks.codex, &self.picks.codex_effort)),
			_ => None,
		}
	}

	/// The effort levels the picked CLI's answering model takes.
	fn efforts(&self) -> &[&'static str] {
		let asked = self.cli_model();
		let answers = |m: &&CliModel| asked.as_ref().map_or(m.default, |id| id == &m.id);
		self.cli().and_then(|(models, ..)| models.iter().find(answers)).map_or(&[], |m| &m.efforts)
	}

	/// The model to ask the picked CLI for; None leaves it to its default.
	pub fn cli_model(&self) -> Option<String> {
		let (models, pick, _) = self.cli()?;
		// Before the list arrives the kept choice is trusted; after, one that's gone or is the default isn't asked for.
		pick.clone().filter(|id| models.is_empty() || models.iter().any(|m| &m.id == id && !m.default))
	}

	/// The effort level to ask the picked CLI for: the one kept, or Medium where the model lacks it; None when the model takes none.
	pub fn effort(&self) -> Option<&'static str> {
		let (models, _, kept) = self.cli()?;
		// Before the list arrives the level is trusted, as the kept model is.
		let takes = |level: &&'static str| models.is_empty() || self.efforts().contains(level);
		let kept = EFFORTS.iter().map(|(level, _)| *level).find(|level| kept.as_deref() == Some(*level));
		kept.filter(takes).or(Some(DEFAULT_EFFORT).filter(takes))
	}

	/// What the picked CLI is asked for.
	pub fn asked(&self) -> Asked {
		Asked { model: self.cli_model(), effort: self.effort() }
	}

	/// The effort levels of the model that answers, by name, with the one in use marked; empty when it takes none.
	pub fn effort_choices(&self) -> Vec<(&'static str, &'static str, bool)> {
		let (takes, now) = (self.efforts(), self.effort());
		if takes.is_empty() || !self.model_ready() {
			return Vec::new();
		}
		EFFORTS.iter().filter(|(level, _)| takes.contains(level)).map(|(level, name)| (*level, *name, now == Some(*level))).collect()
	}

	/// Chooses the picked CLI's effort level; true when that changed it. It starts a new chat, like another model.
	pub fn choose_effort(&mut self, level: &str) -> bool {
		// The answer on its way belongs to the level that was picked; Stop comes first.
		if self.thinking || !self.effort_choices().iter().any(|(l, _, chosen)| *l == level && !chosen) {
			return false;
		}
		if !self.messages.is_empty() {
			self.new_chat();
			// The dropdown stays, so a model can be picked too.
			self.models_open = true;
		}
		let kept = Some(level.to_string());
		match self.model_id.as_str() {
			CLAUDE => self.picks.claude_effort = kept,
			_ => self.picks.codex_effort = kept,
		}
		true
	}

	/// Names the picked provider, its model and its effort, so a conversation is never carried on by another one.
	pub fn model_key(&self) -> String {
		match self.cli() {
			// The choices as kept: a list that arrives mid-chat changes how they are read, not what was chosen.
			Some((_, model, effort)) => format!("{} {model:?} {effort:?}", self.model_id),
			None => format!("{} {}", self.model_id, self.ollama_model().filter(|_| self.model_id == "ollama").unwrap_or_default()),
		}
	}

	/// The picked provider's models, for the second dropdown; empty when there is nothing to choose.
	pub fn model_choices(&self) -> Vec<ModelChoice> {
		if !self.model_ready() {
			return Vec::new();
		}
		if let (Ollama::Models(models), "ollama") = (&self.ollama, self.model_id.as_str()) {
			let answers = self.ollama_model();
			let row = |(name, tools): &(String, bool)| ModelChoice { id: name.clone(), name: name.clone(), sub: if *tools { String::new() } else { "Can't use tools".into() }, chosen: answers.as_ref() == Some(name), usable: *tools, older: false };
			return models.iter().map(row).collect();
		}
		let Some((models, ..)) = self.cli() else { return Vec::new() };
		let asked = self.cli_model();
		let row = |m: &CliModel| ModelChoice {
			id: m.id.clone(),
			name: m.name.clone(),
			sub: m.about.clone(),
			chosen: asked.as_ref().map_or(m.default, |id| id == &m.id),
			usable: true,
			older: m.older,
		};
		models.iter().map(row).collect()
	}

	/// Chooses the picked provider's model; true when that changed it. Another model starts a new chat, like another provider.
	pub fn choose_model(&mut self, id: &str) -> bool {
		// The answer on its way belongs to the model that was picked; Stop comes first.
		if self.thinking {
			return false;
		}
		let Some(choice) = self.model_choices().into_iter().find(|m| m.id == id && m.usable) else { return false };
		self.models_open = false;
		if choice.chosen {
			return false;
		}
		if !self.messages.is_empty() {
			self.new_chat();
		}
		let default = self.cli().is_some_and(|(models, ..)| models.iter().any(|m| m.id == id && m.default));
		let pick = (!default).then(|| id.to_string());
		match self.model_id.as_str() {
			CLAUDE => self.picks.claude = pick,
			CODEX => self.picks.codex = pick,
			_ => self.picks.ollama = pick,
		}
		true
	}

	pub fn menu_open(&self) -> bool {
		self.picker_open || self.models_open
	}

	/// Closes both dropdowns, with any setup panel or form in them.
	pub fn close_menus(&mut self) {
		self.picker_open = false;
		self.models_open = false;
		self.panel = None;
		self.form = None;
	}

	/// The suggested Ollama models that aren't on this computer yet.
	pub fn pulls(&self) -> Vec<&'static Pull> {
		let here = |tag: &str| matches!(&self.ollama, Ollama::Models(models) if models.iter().any(|(name, _)| name == tag));
		PULLS.iter().filter(|p| !here(p.tag)).collect()
	}

	/// The model the panel's command gets: the one picked, or the first left when that one is already here.
	pub fn pulling(&self) -> Option<&'static str> {
		let left = self.pulls();
		left.iter().find(|p| p.tag == self.pull).or(left.first()).map(|p| p.tag)
	}

	/// Changes which Ollama model the panel's command gets.
	pub fn choose_pull(&mut self, tag: &str) {
		if let Some(p) = PULLS.iter().find(|p| p.tag == tag) {
			self.pull = p.tag;
		}
	}

	/// Opens a row's setup panel in the picker's place, if it has one.
	pub fn show_setup(&mut self, id: &str) {
		if picker_groups(self).iter().flat_map(|(_, options)| options).any(|m| m.id == id && m.help) {
			self.form = None;
			self.panel = Some(id.to_string());
		}
	}

	pub fn close_panel(&mut self) {
		self.panel = None;
	}

	/// Starts a status check of the CLIs found; returns its round, as only the newest round's result applies.
	pub fn start_check(&mut self, claude: bool, codex: bool) -> u64 {
		if self.claude == Availability::DesktopOnly {
			return self.checks;
		}
		self.checks += 1;
		self.checking = true;
		self.check_seq = self.codex_seq;
		self.claude = if claude { Availability::Checking } else { Availability::NotInstalled };
		if !self.codex_busy && !matches!(self.codex, Codex::SigningIn { .. }) {
			self.codex = if codex { Codex::Checking } else { Codex::NotInstalled };
		}
		self.checks
	}

	/// What a status check found, unless a newer one started since.
	pub fn apply_check(&mut self, round: u64, claude: Availability, codex: Codex, ollama: Ollama) {
		if round != self.checks || !self.checking {
			return;
		}
		self.claude = claude;
		// A sign-in or sign-out decides Codex's status when it ends, and a check that overlapped one may have read it halfway.
		if !self.codex_busy && self.check_seq == self.codex_seq && !matches!(self.codex, Codex::SigningIn { .. }) {
			self.codex = codex;
		}
		self.ollama = ollama;
		self.checking = false;
	}

	/// Starts a Codex sign-in or sign-out; false while another is under way.
	pub fn begin_codex(&mut self) -> bool {
		if self.codex_busy {
			return false;
		}
		self.codex_busy = true;
		self.codex_seq += 1;
		self.codex_note = None;
		true
	}

	/// Ends a Codex sign-in or sign-out with what Codex says now.
	pub fn end_codex(&mut self, codex: Codex, note: Option<String>) {
		self.codex_busy = false;
		self.codex_seq += 1;
		// The next account may have others.
		if !matches!(codex, Codex::SignedIn(_)) {
			self.codex_models.clear();
		}
		self.codex = codex;
		self.codex_note = note;
	}

	/// Whether the chosen model can answer.
	pub fn model_ready(&self) -> bool {
		self.selected().is_some_and(|m| m.usable)
	}

	/// A saved endpoint's API key, if one was given in this run for the address that endpoint answers from now.
	pub fn key(&self, id: &str) -> Option<String> {
		let e = self.endpoints.iter().find(|e| e.id == id)?;
		self.keys.holds(e).then(|| self.keys.0.get(id).map(|(_, key)| key.clone())).flatten()
	}

	/// Keeps a key for this run, tied to the endpoint's address; one for an endpoint that's gone is dropped.
	pub fn put_key(&mut self, id: &str, key: String) {
		if let Some(e) = self.endpoints.iter().find(|e| e.id == id) {
			self.keys.0.insert(id.to_string(), (address(&e.base_url).to_string(), key));
		}
	}

	pub fn open_form(&mut self) {
		self.panel = None;
		self.form = Some(EndpointForm::default());
	}

	pub fn cancel_form(&mut self) {
		self.form = None;
	}

	/// Moves the form on from the provider list: a preset brings its name and address, Other the blank form.
	pub fn choose_provider(&mut self, provider: Provider) {
		let Some(form) = self.form.as_mut() else { return };
		*form = match preset(provider) {
			Some(p) => EndpointForm { provider: Some(provider), name: p.name.into(), base_url: p.base_url.into(), ..EndpointForm::default() },
			None => EndpointForm { provider: Some(provider), ..EndpointForm::default() },
		};
	}

	pub fn back_to_providers(&mut self) {
		if let Some(form) = self.form.as_mut() {
			*form = EndpointForm::default();
		}
	}

	/// Sets the typed key; in a preset's form another key forgets the models listed for the old one.
	pub fn set_form_key(&mut self, key: String) {
		let Some(form) = self.form.as_mut() else { return };
		let changed = form.key.0.trim() != key.trim();
		form.key = Secret(key);
		if changed && form.editing.is_none() && form.provider.and_then(preset).is_some() {
			form.models = Models::NotLoaded;
			form.model.clear();
			form.error = None;
		}
	}

	/// Starts listing a preset's models: the provider, address and trimmed key to ask with; None, with the form saying why, when there's no key.
	pub fn start_model_list(&mut self) -> Option<(Provider, String, String)> {
		let form = self.form.as_mut().filter(|f| f.editing.is_none())?;
		let p = form.provider.and_then(preset)?;
		let key = form.key.0.trim().to_string();
		if key.is_empty() {
			form.error = Some("Paste your API key.".into());
			return None;
		}
		form.models = Models::Loading;
		form.error = None;
		Some((p.provider, p.base_url.to_string(), key))
	}

	/// Shows a provider's model list, with the suggested one chosen; one for a closed form, another provider or an older key is dropped.
	pub fn apply_models(&mut self, provider: Provider, key_used: &str, result: Result<Vec<String>, String>) {
		let Some(form) = self.form.as_mut() else { return };
		if form.editing.is_some() || form.provider != Some(provider) || form.key.0.trim() != key_used {
			return;
		}
		match result {
			Ok(ids) => {
				form.model = suggested(provider, &ids).unwrap_or_default();
				form.models = Models::Loaded(ids);
				form.error = None;
			},
			Err(error) => {
				form.models = Models::Failed;
				form.error = Some(error);
			},
		}
	}

	/// Saves the form if it's complete, and picks the endpoint; says what to write to disk and to the keychain.
	pub fn submit_form(&mut self, check_url: impl Fn(&str) -> Result<(), String>) -> Option<Submitted> {
		let form = self.form.clone()?;
		let key = form.key.0.trim().to_string();
		if let Some(id) = form.editing {
			if key.is_empty() {
				self.form.as_mut()?.error = Some("Paste its API key.".into());
				return None;
			}
			self.put_key(&id, key);
			self.form = None;
			self.select(&format!("endpoint:{id}"));
			return Some(Submitted { endpoints: None, key_for: Some(id) });
		}
		let (name, base_url, model, provider) = match form.provider.and_then(preset) {
			Some(p) => {
				if key.is_empty() {
					self.form.as_mut()?.error = Some("Paste your API key.".into());
					return None;
				}
				// Continue comes first: Save is offered once the models are listed, or couldn't be.
				if !matches!(form.models, Models::Loaded(_) | Models::Failed) {
					return None;
				}
				(p.name.to_string(), p.base_url.to_string(), form.model.trim().to_string(), p.provider)
			},
			None => (form.name.trim().to_string(), form.base_url.trim().to_string(), form.model.trim().to_string(), Provider::Other),
		};
		let problem = match () {
			_ if name.is_empty() => Some("Give it a name.".to_string()),
			_ if check_url(&base_url).is_err() => check_url(&base_url).err(),
			_ if model.is_empty() => Some("Say which model to ask.".to_string()),
			_ => None,
		};
		if problem.is_some() {
			self.form.as_mut()?.error = problem;
			return None;
		}
		let id = loop {
			let id = new_id();
			if !self.endpoints.iter().any(|e| e.id == id) {
				break id;
			}
		};
		self.endpoints.push(Endpoint { id: id.clone(), name, base_url, model, needs_key: !key.is_empty(), provider });
		if !key.is_empty() {
			self.put_key(&id, key.clone());
		}
		self.form = None;
		self.select(&format!("endpoint:{id}"));
		Some(Submitted { endpoints: Some(self.endpoints.clone()), key_for: (!key.is_empty()).then_some(id) })
	}

	/// Forgets a saved endpoint and its key, and ends the chat it is answering; returns the endpoints to write to disk.
	pub fn remove_endpoint(&mut self, id: &str) -> Vec<Endpoint> {
		if self.model_id == format!("endpoint:{id}") {
			self.new_chat();
		}
		self.endpoints.retain(|e| e.id != id);
		self.keys.0.remove(id);
		self.endpoints.clone()
	}

	pub fn is_start(&self) -> bool {
		self.messages.is_empty()
	}

	/// Changes whenever something is added to the conversation, so the page knows to scroll to the end.
	pub fn tail(&self) -> String {
		let parts = match self.messages.last() {
			Some(Message::Assistant(reply)) => reply.steps.len() + reply.blocks.len(),
			_ => 0,
		};
		format!("{}-{}-{}", self.messages.len(), self.thinking, parts)
	}
}

/// The grey line above an answer, naming the tools it used.
pub fn summary(steps: &[Step]) -> String {
	if steps.is_empty() {
		return String::new();
	}
	let mut labels: Vec<String> = Vec::new();
	for step in steps {
		let label = crate::tools::label(&step.tool);
		if !labels.contains(&label) {
			labels.push(label);
		}
	}
	let names = match labels.split_last() {
		Some((last, [])) => last.clone(),
		Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
		None => String::new(),
	};
	let verb = if steps.iter().any(|s| s.outcome == Outcome::Running) { "Looking at" } else { "Looked at" };
	let failed = steps.iter().filter(|s| s.outcome == Outcome::Failed).count();
	if failed > 0 {
		format!("{verb} {names} · {failed} failed")
	} else {
		format!("{verb} {names}")
	}
}

pub const SUGGESTIONS: [&str; 3] = ["Which stable channels are below par?", "What did we earn this week?", "Did any payments fail today?"];

/// A table row's cells: one bar at each end belongs to the row, an empty cell stays, and `\|` is a bar inside a cell.
fn cells(line: &str) -> Vec<String> {
	let line = line.trim().replace("\\|", "\0");
	let line = line.strip_prefix('|').unwrap_or(&line);
	let line = line.strip_suffix('|').unwrap_or(line);
	line.split('|').map(|c| strip_markers(c.trim()).replace('\0', "|")).collect()
}

fn is_separator(line: &str) -> bool {
	let line = line.trim();
	line.starts_with('|') && line.contains('-') && line.chars().all(|c| matches!(c, '|' | '-' | ':' | ' '))
}

fn strip_markers(text: &str) -> String {
	text.replace("**", "").replace('`', "")
}

/// Plain text for one line: heading marks, bold, code marks and list bullets.
fn clean_line(line: &str) -> String {
	let line = line.trim_end();
	let body = line.trim_start();
	let body = if body.starts_with('#') { body.trim_start_matches('#').trim_start() } else { body };
	let body = match body.strip_prefix("- ").or_else(|| body.strip_prefix("* ")) {
		Some(item) => format!("\u{2022} {item}"),
		None => body.to_string(),
	};
	strip_markers(&body)
}

/// Turns a markdown answer into paragraphs and tables.
pub fn to_blocks(md: &str) -> Vec<Block> {
	let lines: Vec<&str> = md.lines().filter(|l| !l.trim_start().starts_with("```")).collect();
	let mut blocks = Vec::new();
	let mut para: Vec<String> = Vec::new();
	let flush = |para: &mut Vec<String>, blocks: &mut Vec<Block>| {
		if !para.is_empty() {
			blocks.push(Block::Text(para.join("\n")));
			para.clear();
		}
	};
	let mut i = 0;
	while i < lines.len() {
		let line = lines[i];
		if line.trim().starts_with('|') && lines.get(i + 1).is_some_and(|next| is_separator(next)) {
			flush(&mut para, &mut blocks);
			let head = cells(line);
			let mut rows = Vec::new();
			i += 2;
			while i < lines.len() && lines[i].trim().starts_with('|') {
				rows.push(cells(lines[i]));
				i += 1;
			}
			blocks.push(Block::Table { head, rows });
			continue;
		}
		if line.trim().is_empty() {
			flush(&mut para, &mut blocks);
		} else {
			let text = clean_line(line);
			let is_heading = line.trim_start().starts_with('#');
			if is_heading {
				flush(&mut para, &mut blocks);
				blocks.push(Block::Text(text));
			} else {
				para.push(text);
			}
		}
		i += 1;
	}
	flush(&mut para, &mut blocks);
	blocks
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A reply built the way a live answer arrives: a tool call, its result, then text.
	fn answer_with_price(chat: &mut Chat, generation: u64) {
		chat.add_step(generation, "toolu_01", "mcp__sc__price");
		chat.finish_step(generation, "toolu_01", "GetPriceResponse { price: 97412.0 }", false);
		chat.add_text(generation, "The LSP prices BTC at **$97,412**.");
		chat.end_reply(generation, None);
	}

	const SIGNED_IN: Availability = Availability::SignedIn { method: Method::ClaudeAccount, plan: Some(Plan::Max) };

	fn here(claude: Availability, ollama: Ollama) -> Chat {
		Chat { claude, ollama, ..Chat::default() }
	}

	fn ids(options: &[ModelOption]) -> Vec<(String, bool, String)> {
		options.iter().map(|m| (m.id.clone(), m.usable, m.sub.clone())).collect()
	}

	#[test]
	fn the_picker_lists_what_is_here() {
		let models = Ollama::Models(vec![("llama3.2:latest".into(), true), ("gemma3:1b".into(), false)]);
		let groups = picker_groups(&here(SIGNED_IN, models));
		let titles: Vec<&str> = groups.iter().map(|(t, _)| *t).collect();
		assert_eq!(titles, ["On this computer", "CLI agents"], "no endpoints saved, so no Endpoints group");
		assert_eq!(ids(&groups[0].1), [("ollama".into(), true, "2 models".into())], "one row; its models are in the second dropdown");
		assert_eq!(groups[0].1[0].source, Source::Ollama("llama3.2:latest".into()));
		assert_eq!(ids(&groups[1].1), [(CLAUDE.into(), true, "Claude account · Max plan".into()), ("codex".into(), false, "Not installed".into())]);
		for (ollama, sub) in [(Ollama::Unknown, "Looking for Ollama…"), (Ollama::NotInstalled, "Not installed"), (Ollama::NotRunning, "Ollama isn't running"), (Ollama::AppClosed, "Ollama isn't running"), (Ollama::Untrusted, "Another account may be answering on Ollama's port"), (Ollama::Models(vec![]), "No models pulled yet"), (Ollama::Models(vec![("gemma3:1b".into(), false)]), "No model that can use tools")] {
			assert_eq!(ids(&picker_groups(&here(SIGNED_IN, ollama))[0].1), [("ollama".into(), false, sub.into())]);
		}
		let web = picker_groups(&here(Availability::DesktopOnly, Ollama::Models(vec![("llama3.2:latest".into(), true)])));
		assert_eq!(ids(&web[0].1), [("ollama".into(), false, "Desktop app only".into())]);
		assert_eq!(ids(&web[1].1)[0], (CLAUDE.into(), false, "Desktop app only".into()));
		assert_eq!(ids(&picker_groups(&here(Availability::NotInstalled, Ollama::Unknown))[1].1)[0], (CLAUDE.into(), false, "Not installed".into()));
		assert_eq!(Chat::default().model_id, CLAUDE);
	}

	#[test]
	fn claude_rows_say_their_status() {
		use Availability::*;
		let cases = [
			(SIGNED_IN, "Claude account · Max plan", true),
			(SignedIn { method: Method::Console, plan: None }, "Anthropic Console account", true),
			(SignedIn { method: Method::Other, plan: Some(Plan::Team) }, "Signed in · Team plan", true),
			(Checking, "Checking…", true),
			(Unchecked, "Couldn't check sign-in", true),
			(SignedOut, "Not signed in", false),
			(NotInstalled, "Not installed", false),
			(DesktopOnly, "Desktop app only", false),
		];
		for (claude, sub, usable) in cases {
			let option = row(&here(claude, Ollama::Unknown), CLAUDE);
			assert_eq!((option.sub.as_str(), option.usable, claude.usable()), (sub, usable, usable), "{claude:?}");
		}
	}

	#[test]
	fn the_cli_group_has_claude_and_codex_only() {
		let chat = here(SIGNED_IN, Ollama::Unknown);
		let groups = picker_groups(&chat);
		let cli = &groups.iter().find(|(t, _)| *t == "CLI agents").unwrap().1;
		assert_eq!(cli.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(), [CLAUDE, "codex"], "the Gemini CLI row is gone");
		for (codex, sub, usable) in [(Codex::NotInstalled, "Not installed", false), (Codex::SignedOut, "Not signed in", false), (Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))), "Signed in with ChatGPT \u{b7} Plus plan", true)] {
			let option = row(&Chat { codex, ..chat.clone() }, "codex");
			assert_eq!((option.sub.as_str(), option.usable, option.help, option.source), (sub, usable, true, Source::Codex));
		}
	}

	#[test]
	fn codex_rows_say_their_status() {
		let chat = here(SIGNED_IN, Ollama::Unknown);
		let signing_in = Codex::SigningIn { url: "https://auth.openai.com/oauth/authorize?x=1".into(), login: "L1".into() };
		let cases = [
			(Codex::NotInstalled, "Not installed", false),
			(Codex::TooOld("0.150.0".into()), "Needs an update", false),
			(Codex::Checking, "Checking\u{2026}", true),
			(Codex::SignedOut, "Not signed in", false),
			(signing_in, "Signing in\u{2026}", false),
			(Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))), "Signed in with ChatGPT \u{b7} Plus plan", true),
			(Codex::SignedIn(CodexSignIn::ChatGpt(None)), "Signed in with ChatGPT", true),
			(Codex::SignedIn(CodexSignIn::ApiKey), "Signed in with an API key", true),
			(Codex::SignedIn(CodexSignIn::Other), "Signed in", true),
			(Codex::Unchecked, "Couldn't check sign-in", true),
		];
		for (codex, sub, usable) in cases {
			let option = row(&Chat { codex: codex.clone(), ..chat.clone() }, "codex");
			assert_eq!((option.sub.as_str(), option.usable), (sub, usable), "{codex:?}");
			assert_eq!(codex.usable(), usable);
		}
	}

	#[test]
	fn check_again_never_overwrites_signing_in() {
		let signing_in = Codex::SigningIn { url: "https://auth.openai.com/a".into(), login: "L1".into() };
		let mut chat = Chat { codex: signing_in.clone(), ..here(SIGNED_IN, Ollama::Unknown) };
		let round = chat.start_check(true, true);
		assert_eq!(chat.codex, signing_in);
		chat.apply_check(round, SIGNED_IN, Codex::SignedOut, Ollama::NotRunning);
		assert_eq!(chat.codex, signing_in, "the sign-in waiting in the browser decides");
		let mut chat = Chat { codex: Codex::SignedOut, ..here(SIGNED_IN, Ollama::Unknown) };
		let round = chat.start_check(true, true);
		assert_eq!(chat.codex, Codex::Checking);
		chat.apply_check(round, SIGNED_IN, Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))), Ollama::NotRunning);
		assert_eq!(chat.codex, Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))));
	}

	#[test]
	fn a_check_that_overlaps_a_codex_sign_in_or_out_leaves_the_row_alone() {
		let plus = Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus")));
		// Started before a sign-in, landing after it finished.
		let mut chat = Chat { codex: Codex::SignedOut, ..here(SIGNED_IN, Ollama::Unknown) };
		let round = chat.start_check(true, true);
		assert!(chat.begin_codex());
		chat.end_codex(plus.clone(), None);
		chat.apply_check(round, SIGNED_IN, Codex::SignedOut, Ollama::NotRunning);
		assert_eq!(chat.codex, plus);
		assert!(!chat.checking, "the check still ends");
		// Started during a sign-out, landing after it.
		assert!(chat.begin_codex());
		chat.codex = Codex::Checking;
		let round = chat.start_check(true, true);
		assert_eq!(chat.codex, Codex::Checking);
		chat.end_codex(Codex::SignedOut, None);
		chat.apply_check(round, SIGNED_IN, plus.clone(), Ollama::NotRunning);
		assert_eq!(chat.codex, Codex::SignedOut);
		// Started and landing during a sign-out.
		assert!(chat.begin_codex());
		chat.codex = Codex::Checking;
		let round = chat.start_check(true, true);
		chat.apply_check(round, SIGNED_IN, plus.clone(), Ollama::NotRunning);
		assert_eq!(chat.codex, Codex::Checking);
		chat.end_codex(Codex::SignedOut, None);
		// Nothing in between: the check applies.
		let round = chat.start_check(true, true);
		chat.apply_check(round, SIGNED_IN, plus.clone(), Ollama::NotRunning);
		assert_eq!(chat.codex, plus);
	}

	#[test]
	fn a_second_codex_button_does_nothing_until_the_first_ends() {
		let mut chat = Chat { codex: Codex::SignedOut, codex_note: Some("old".into()), ..here(SIGNED_IN, Ollama::Unknown) };
		assert!(chat.begin_codex());
		assert_eq!(chat.codex_note, None);
		assert!(!chat.begin_codex(), "a double click starts one sign-in");
		chat.end_codex(Codex::SignedOut, Some("Sign-in didn't finish: x".into()));
		assert!(chat.begin_codex());
	}

	#[test]
	fn a_signed_out_codex_says_so_and_checks_again() {
		let again = "Codex needs you to sign in again. Open the model list for help. The next question starts a new conversation.";
		assert_eq!(sign_in_again(&Source::Codex, "Codex is not signed in.".into()), (again.to_string(), true));
		assert_eq!(sign_in_again(&Source::Codex, "Codex is not signed in (401).".into()), (again.to_string(), true));
		assert_eq!(sign_in_again(&Source::Codex, "usage limit reached".into()), ("usage limit reached".to_string(), false));
		assert!(sign_in_again(&Source::Claude, "Invalid API key · Please run /login".into()).0.starts_with("Claude Code needs you to sign in again."));
		assert_eq!(sign_in_again(&Source::Endpoint("1".into()), "Codex is not signed in.".into()).1, false);
	}

	#[test]
	fn a_failed_sign_in_says_why_in_the_codex_panel() {
		let chat = Chat { codex: Codex::SignedOut, codex_note: Some("Sign-in didn't finish: Login timed out".into()), ..here(SIGNED_IN, Ollama::Unknown) };
		assert_eq!(panel(&chat, "codex", "linux").problem.as_deref(), Some("Sign-in didn't finish: Login timed out"));
		assert_eq!(panel(&chat, CLAUDE, "linux").problem, None, "only Codex's own panel");
	}

	#[test]
	fn the_footnote_follows_codex_status() {
		let at = |codex| footnote(&Chat { codex, model_id: "codex".into(), ..here(SIGNED_IN, Ollama::Unknown) });
		for usable in [Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))), Codex::Checking, Codex::Unchecked] {
			assert_eq!(at(usable), None);
		}
		for out in [Codex::SignedOut, Codex::SigningIn { url: "https://a".into(), login: "L".into() }] {
			assert_eq!(at(out).as_deref(), Some("Codex needs you to sign in. Open the model list for help."));
		}
		for missing in [Codex::NotInstalled, Codex::TooOld("0.1.0".into())] {
			assert_eq!(at(missing).as_deref(), Some("Codex isn't ready on this computer. Open the model list for help."));
		}
	}

	#[test]
	fn each_ready_providers_panel_says_answers_can_be_wrong() {
		let ollama = Ollama::Models(vec![("llama3.2:latest".into(), true)]);
		let chat = Chat { codex: Codex::SignedIn(CodexSignIn::ApiKey), ..here(SIGNED_IN, ollama) };
		for id in [CLAUDE, CODEX, "ollama"] {
			let s = setup(&chat, id, "macos").unwrap();
			assert_eq!(s.note, Some("Answers can be wrong, so check a figure on its own page before acting on it."), "{id}");
			assert!(s.status.ends_with("Answers use only the node's read-only tools."), "{id}: {}", s.status);
		}
	}

	#[test]
	fn rows_that_cant_answer_open_their_setup() {
		let mut chat = Chat { endpoints: saved(), picker_open: true, ..here(SIGNED_IN, Ollama::NotRunning) };
		chat.select("codex");
		assert_eq!((chat.panel.as_deref(), chat.picker_open, chat.model_id.as_str()), (Some("codex"), true, CLAUDE));
		chat.close_panel();
		assert_eq!(chat.panel, None);
		chat.show_setup(CLAUDE);
		assert_eq!(chat.panel.as_deref(), Some(CLAUDE), "a usable row's info button");
		chat.open_form();
		assert_eq!(chat.panel, None, "the form takes the panel's place");
		chat.cancel_form();
		chat.show_setup("endpoint:2");
		assert_eq!((chat.panel.clone(), row(&chat, "endpoint:2").help), (None, false), "endpoints have no setup panel");
		for (ollama, help) in [(Ollama::NotInstalled, true), (Ollama::NotRunning, true), (Ollama::AppClosed, true), (Ollama::Untrusted, true), (Ollama::Models(vec![]), true), (Ollama::Unknown, false)] {
			assert_eq!(row(&here(SIGNED_IN, ollama.clone()), "ollama").help, help, "{ollama:?}");
		}
		let mut chat = here(SIGNED_IN, Ollama::Models(vec![("llama3.2:latest".into(), true), ("gemma3:1b".into(), false)]));
		assert!(row(&chat, "ollama").help, "its panel gets another model");
		chat.picker_open = true;
		chat.show_setup("ollama");
		assert_eq!(chat.panel.as_deref(), Some("ollama"));
		chat.select("ollama");
		assert_eq!((chat.panel.clone(), chat.model_id.as_str(), chat.picker_open), (None, "ollama", false), "picking it closes the panel");
	}

	#[test]
	fn picking_a_row_whose_sign_in_is_unknown_also_opens_its_panel() {
		let mut chat = Chat { codex: Codex::Unchecked, picker_open: true, ..here(Availability::Unchecked, Ollama::NotRunning) };
		chat.select("codex");
		assert_eq!((chat.model_id.as_str(), chat.panel.as_deref(), chat.picker_open), ("codex", Some("codex"), true), "picked, and the panel says why");
		chat.close_panel();
		chat.select(CLAUDE);
		assert_eq!((chat.model_id.as_str(), chat.panel.as_deref(), chat.picker_open), (CLAUDE, Some(CLAUDE), true));
		let mut chat = Chat { codex: Codex::SignedIn(CodexSignIn::ChatGpt(None)), picker_open: true, ..here(SIGNED_IN, Ollama::NotRunning) };
		chat.select("codex");
		assert_eq!((chat.model_id.as_str(), chat.panel.as_deref(), chat.picker_open), ("codex", None, false), "a signed-in row just closes the picker");
		let desktop_only = Chat { codex: Codex::Unchecked, ..here(Availability::DesktopOnly, Ollama::NotRunning) };
		assert!(!row(&desktop_only, "codex").unsure);
	}

	#[test]
	fn an_older_check_never_overwrites_a_newer_one() {
		let mut chat = here(Availability::NotInstalled, Ollama::Models(vec![("llama3.2:latest".into(), true)]));
		chat.model_id = "ollama".into();
		let a = chat.start_check(true, true);
		assert_eq!((chat.claude, chat.codex.clone(), chat.checking), (Availability::Checking, Codex::Checking, true));
		assert!(chat.model_ready(), "a chosen Ollama model stays usable during a check");
		let b = chat.start_check(true, false);
		chat.apply_check(a, Availability::SignedOut, Codex::TooOld("0.1.0".into()), Ollama::NotRunning);
		assert_eq!((chat.claude, chat.codex.clone(), chat.checking, chat.model_ready()), (Availability::Checking, Codex::NotInstalled, true, true), "the older round is dropped");
		chat.apply_check(b, SIGNED_IN, Codex::NotInstalled, Ollama::NotRunning);
		assert_eq!((chat.claude, chat.ollama.clone(), chat.checking), (SIGNED_IN, Ollama::NotRunning, false));
		assert!(chat.start_check(false, false) > b);
		assert_eq!(chat.claude, Availability::NotInstalled);
	}

	#[test]
	fn the_web_build_has_no_panels() {
		let mut chat = here(Availability::DesktopOnly, Ollama::NotRunning);
		assert!(picker_groups(&chat).iter().flat_map(|(_, options)| options).all(|m| !m.help && !m.usable));
		assert_eq!(row(&chat, "codex").sub, "Desktop app only");
		let before = chat.clone();
		chat.start_check(true, true);
		assert_eq!(chat, before);
	}

	#[test]
	fn the_footnote_follows_claude_status() {
		let at = |claude| footnote(&here(claude, Ollama::Unknown));
		assert_eq!(at(Availability::SignedOut).as_deref(), Some("Claude Code needs you to sign in. Open the model list for help."));
		assert_eq!(at(Availability::NotInstalled).as_deref(), Some("Claude Code isn't installed on this computer. Open the model list for help."));
		for usable in [SIGNED_IN, Availability::Checking, Availability::Unchecked] {
			assert_eq!(at(usable), None, "{usable:?}");
		}
	}

	fn panel(chat: &Chat, id: &str, os: &str) -> Setup {
		setup(chat, id, os).unwrap_or_else(|| panic!("{id} has no setup panel"))
	}

	fn commands(s: &Setup) -> Vec<(&str, Option<&str>)> {
		s.steps.iter().map(|step| (step.label, step.command.as_deref())).collect()
	}

	#[test]
	fn claude_setup_follows_its_status() {
		use Availability::*;
		let curl = "curl -fsSL https://claude.ai/install.sh | bash";
		let login = ("Sign in (opens your browser)", Some("claude auth login"));
		let s = panel(&here(NotInstalled, Ollama::Unknown), CLAUDE, "linux");
		assert_eq!((s.title.as_str(), s.status.as_str()), ("Claude Code", "Not installed on this computer."));
		assert_eq!(s.needs, Some("Needs a Claude Pro, Max, Team or Enterprise plan, or an Anthropic Console account. The Free plan doesn't include it."));
		assert_eq!(s.note, Some("No terminal? Add an Anthropic API key instead (Add a provider \u{2192} Anthropic, paid per use)."));
		assert_eq!(commands(&s), [("Install", Some(curl)), login]);
		assert_eq!(commands(&panel(&here(NotInstalled, Ollama::Unknown), CLAUDE, "macos"))[0].1, Some(curl));
		assert_eq!(commands(&panel(&here(NotInstalled, Ollama::Unknown), CLAUDE, "windows"))[0].1, Some("irm https://claude.ai/install.ps1 | iex"));
		for (claude, status) in [(SignedOut, "Installed, not signed in."), (Unchecked, "Installed, but its sign-in couldn't be read.")] {
			let s = panel(&here(claude, Ollama::Unknown), CLAUDE, "linux");
			assert_eq!((s.status.as_str(), commands(&s), s.note.is_some()), (status, vec![login], true), "{claude:?}");
		}
		let s = panel(&here(SIGNED_IN, Ollama::Unknown), CLAUDE, "linux");
		assert_eq!(s.status, "Claude Code on this computer, signed in with your Claude account (Max plan). Answers use only the node's read-only tools.");
		assert_eq!((commands(&s), s.note), (vec![("", Some("claude auth logout"))], Some(CHECK_FIGURES)));
		let console = panel(&here(SignedIn { method: Method::Console, plan: None }, Ollama::Unknown), CLAUDE, "linux");
		assert_eq!(console.status, "Claude Code on this computer, signed in with your Anthropic Console account. Answers use only the node's read-only tools.");
		let other = panel(&here(SignedIn { method: Method::Other, plan: Some(Plan::Team) }, Ollama::Unknown), CLAUDE, "linux");
		assert_eq!(other.status, "Claude Code on this computer, signed in with its own sign-in (Team plan). Answers use only the node's read-only tools.");
		let checking = panel(&here(Checking, Ollama::Unknown), CLAUDE, "linux");
		assert_eq!((checking.status.as_str(), checking.steps.len()), ("Checking\u{2026}", 0));
	}

	#[test]
	fn codex_setup_follows_its_status() {
		let chat = here(SIGNED_IN, Ollama::Unknown);
		let needs = Some("Needs a ChatGPT account. The Free plan works, with limits.");
		let at = |codex| panel(&Chat { codex, ..chat.clone() }, "codex", "windows");
		let actions = |s: &Setup| s.steps.iter().map(|step| (step.label, step.action)).collect::<Vec<_>>();
		let s = at(Codex::NotInstalled);
		assert_eq!((s.title.as_str(), s.needs, s.status.as_str()), ("Codex", needs, "Codex isn't installed."));
		assert_eq!(commands(&s), [("Install (needs Node.js)", Some("npm install -g @openai/codex"))]);
		let s = at(Codex::TooOld("0.150.0".into()));
		assert_eq!((s.status.as_str(), commands(&s)), ("Codex 0.150.0 is too old for this app. Update it to 0.157.0 or newer.", vec![("Update", Some("npm install -g @openai/codex@latest"))]));
		// On a Mac the ChatGPT app, which brings Codex, comes first.
		let mac = |codex| panel(&Chat { codex, ..chat.clone() }, "codex", "macos");
		let s = mac(Codex::NotInstalled);
		let links: Vec<_> = s.steps.iter().map(|step| (step.label, step.link.clone(), step.command.clone())).collect();
		assert_eq!(links, [
			("Install the ChatGPT app, which includes Codex", Some(("Download the ChatGPT app \u{2197}", "https://chatgpt.com/download/".to_string())), None),
			("Or install the Codex CLI", None, Some("npm install -g @openai/codex".to_string())),
		]);
		assert!(s.steps.iter().filter_map(|step| step.link.as_ref()).all(|(_, url)| crate::codex::openable(url)));
		assert!(mac(Codex::TooOld("0.150.0".into())).status.ends_with("Update it to 0.157.0 or newer. If it came with the ChatGPT app, update the app."));
		let s = at(Codex::Checking);
		assert_eq!((s.status.as_str(), s.steps.len()), ("Checking\u{2026}", 0));
		let sign_in = ("", Some(("Sign in with ChatGPT \u{2197}", SetupAction::SignIn)));
		let own = Some("This sign-in is only for this app. The ChatGPT app and Codex in your terminal keep their own.");
		let s = at(Codex::SignedOut);
		assert_eq!((s.needs, s.status.as_str(), actions(&s), s.note), (needs, "Installed, not signed in.", vec![sign_in], own));
		let s = at(Codex::Unchecked);
		assert_eq!((s.status.as_str(), actions(&s), s.note), ("Installed, but its sign-in couldn't be read.", vec![sign_in], own));
		let url = "https://auth.openai.com/oauth/authorize?x=1";
		let s = at(Codex::SigningIn { url: url.into(), login: "L1".into() });
		assert_eq!(s.status, "Finish signing in on the ChatGPT page in your browser.");
		assert_eq!(s.steps[0].link, Some(("Open the ChatGPT sign-in page \u{2197}", url.to_string())));
		assert_eq!(s.steps[0].label, "Page didn't open?");
		assert_eq!(actions(&s)[1], ("", Some(("Cancel sign-in", SetupAction::CancelSignIn))));
		let sign_out = vec![("", Some(("Sign out of Codex here", SetupAction::SignOut)))];
		let s = at(Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))));
		assert_eq!((s.needs, s.status.as_str(), actions(&s)), (None, "Signed in with ChatGPT (Plus plan). Answers use only the node's read-only tools.", sign_out.clone()));
		let s = at(Codex::SignedIn(CodexSignIn::ChatGpt(None)));
		assert_eq!(s.status, "Signed in with ChatGPT. Answers use only the node's read-only tools.");
		let s = at(Codex::SignedIn(CodexSignIn::ApiKey));
		assert_eq!((s.status.as_str(), actions(&s)), ("Signed in with its own sign-in. Answers use only the node's read-only tools.", sign_out));
	}

	#[test]
	fn ollama_setup_per_state() {
		let pull = ("Get a model", Some("ollama pull qwen3.5:9b"));
		let at = |ollama, os| panel(&here(SIGNED_IN, ollama), "ollama", os);
		let s = at(Ollama::NotInstalled, "linux");
		assert_eq!((s.title.as_str(), s.needs, s.status.as_str()), ("Ollama", None, "Ollama isn't installed."));
		assert_eq!(commands(&s), [("Install (free, no account)", Some("curl -fsSL https://ollama.com/install.sh | sh")), pull], "its installer starts it, so there is no start step");
		for os in ["macos", "windows"] {
			let s = at(Ollama::NotInstalled, os);
			assert_eq!(s.steps[0].link, Some(("Download Ollama \u{2197}", "https://ollama.com/download".to_string())), "{os}");
			assert_eq!(commands(&s), [("Install (free, no account)", None), pull], "{os}");
		}
		for (ollama, command) in [(Ollama::NotRunning, "ollama serve"), (Ollama::AppClosed, "open -a Ollama")] {
			let s = at(ollama, "macos");
			assert_eq!((s.status.as_str(), commands(&s)), ("Ollama is installed, but it isn't running.", vec![("Start it", Some(command))]));
		}
		let s = panel(&here(SIGNED_IN, Ollama::Models(vec![])), "ollama", "linux");
		assert_eq!((s.status.as_str(), commands(&s)), ("Ollama is running with no models.", vec![pull]));
		let s = panel(&here(SIGNED_IN, Ollama::Untrusted), "ollama", "linux");
		assert_eq!((s.status.as_str(), s.steps.len()), ("Port 11434 belongs to another account, so nothing is sent there. Stop that one, or run Ollama as yourself.", 0));
		let chat = here(SIGNED_IN, Ollama::Models(vec![("llama3.2:latest".into(), true), ("gemma3:1b".into(), false)]));
		let s = panel(&chat, "ollama", "linux");
		assert_eq!((s.status.as_str(), commands(&s)), ("Ollama on this computer, running with 2 models. Answers use only the node's read-only tools.", vec![("", pull.1)]));
		let s = panel(&here(SIGNED_IN, Ollama::Models(vec![("gemma3:1b".into(), false)])), "ollama", "linux");
		assert_eq!((s.status.as_str(), commands(&s)), ("None of your models can use tools, so they can't read the node.", vec![pull]));
		assert_eq!(setup(&here(SIGNED_IN, Ollama::Unknown), "ollama", "linux"), None);
		assert_eq!(setup(&Chat { endpoints: saved(), ..chat }, "endpoint:1", "linux"), None);
		assert_eq!(setup(&here(Availability::DesktopOnly, Ollama::NotRunning), CLAUDE, "linux"), None, "the web build has no panels");
	}

	#[test]
	fn a_panel_with_commands_says_where_to_run_them() {
		let chat = Chat { codex: Codex::NotInstalled, ..here(SIGNED_IN, Ollama::NotInstalled) };
		let says = |id, os| panel(&chat, id, os).run_in;
		assert_eq!(says("ollama", "macos").as_deref(), Some("Run the command in the Terminal app."));
		assert_eq!(says("ollama", "windows").as_deref(), Some("Run the command in PowerShell."));
		assert_eq!(says("ollama", "linux").as_deref(), Some("Run each command in your terminal."));
		assert_eq!(says("codex", "macos").as_deref(), Some("Run the command in the Terminal app."), "one of its two steps is a link");
		let chat = Chat { codex: Codex::SignedOut, ..chat };
		assert_eq!(panel(&chat, "codex", "macos").run_in, None, "a panel without commands doesn't mention a terminal");
		// Nothing has to be run once it works, so these say what the command is for.
		let chat = here(SIGNED_IN, Ollama::Models(vec![("llama3.2:latest".into(), true)]));
		for (os, place) in [("macos", "the Terminal app"), ("windows", "PowerShell"), ("linux", "your terminal")] {
			assert_eq!(panel(&chat, CLAUDE, os).run_in, Some(format!("To sign out, run this in {place}.")));
			assert_eq!(panel(&chat, "ollama", os).run_in, Some(format!("To get another model, pick one and run this in {place}.")));
		}
	}

	#[test]
	fn an_empty_or_escaped_cell_keeps_the_columns() {
		assert_eq!(cells("||5000|"), ["", "5000"]);
		assert_eq!(cells("| a | 5 ||"), ["a", "5", ""]);
		assert_eq!(cells(r"| Al\|ice | 5000 |"), ["Al|ice", "5000"]);
		assert_eq!(cells("a | b"), ["a", "b"]);
	}

	#[test]
	fn an_answer_with_too_many_lookups_must_end() {
		let mut chat = here(SIGNED_IN, Ollama::Unknown);
		let (generation, _) = chat.ask("hi").unwrap();
		for i in 0..MAX_LOOKUPS {
			assert!(chat.add_step(generation, &i.to_string(), "mcp__sc__price"));
		}
		assert!(!chat.add_step(generation, "one more", "mcp__sc__price"));
		let Some(Message::Assistant(reply)) = chat.messages.last() else { panic!() };
		assert_eq!(reply.steps.len(), MAX_LOOKUPS);
		assert!(TOO_MANY_LOOKUPS.contains(&format!(" {MAX_LOOKUPS} ")) && TOO_MANY_LOOKUPS.ends_with(STARTS_OVER));
	}

	#[test]
	fn stopping_drops_the_lookups_it_cut_off_and_keeps_the_message_box() {
		let mut chat = here(SIGNED_IN, Ollama::Unknown);
		let (generation, _) = chat.ask("hi").unwrap();
		chat.add_step(generation, "a", "mcp__sc__price");
		chat.finish_step(generation, "a", "$1", false);
		chat.add_step(generation, "b", "mcp__sc__peers");
		chat.draft = "next".into();
		let composer = chat.composer;
		chat.stop();
		let Some(Message::Assistant(reply)) = chat.messages.last() else { panic!() };
		assert_eq!(summary(&reply.steps), "Looked at price", "the user stopped the other one, it didn't fail");
		assert_eq!((chat.composer, chat.draft.as_str()), (composer, "next"), "the same box stays, so the cursor stays where it was in the draft");
	}

	#[test]
	fn no_setup_text_uses_banned_words() {
		use Availability::*;
		let mut texts = Vec::new();
		let ollamas = [Ollama::NotInstalled, Ollama::NotRunning, Ollama::AppClosed, Ollama::Untrusted, Ollama::Models(vec![]), Ollama::Models(vec![("gemma3:1b".into(), false)])];
		for claude in [NotInstalled, Checking, SignedOut, SIGNED_IN, SignedIn { method: Method::Other, plan: None }, Unchecked] {
			for codex in [Codex::NotInstalled, Codex::TooOld("0.1.0".into()), Codex::Checking, Codex::SignedOut, Codex::SigningIn { url: "https://a".into(), login: "L".into() }, Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))), Codex::SignedIn(CodexSignIn::ApiKey), Codex::Unchecked] {
				for ollama in &ollamas {
					for os in ["linux", "macos", "windows"] {
						let chat = Chat { codex: codex.clone(), ..here(claude, ollama.clone()) };
						for id in [CLAUDE, "codex", "ollama"] {
							let Some(s) = setup(&chat, id, os) else { continue };
							texts.extend([s.title, s.status, s.needs.unwrap_or("").into(), s.note.unwrap_or("").into(), s.run_in.unwrap_or_default()]);
							texts.extend(s.steps.iter().map(|step| format!("{} {:?}", step.label, step.link)));
						}
					}
				}
			}
		}
		assert!(texts.len() > 100);
		for text in texts {
			for banned in ["sends to", "privacy", "Local", ";"] {
				assert!(!text.contains(banned), "{text:?} says {banned:?}");
			}
		}
	}

	#[test]
	fn sign_in_failures_are_recognised() {
		let failures = [
			"Invalid API key · Please run /login",
			"OAuth token has expired. Please obtain a new token or refresh your existing token.",
			r#"API Error: 401 {"type":"error","error":{"type":"authentication_error","message":"Invalid bearer token"}}"#,
			"Error: Claude Code is not logged in. Run claude to sign in.",
		];
		for text in failures {
			assert!(signed_out(text), "{text}");
		}
		for text in ["The LSP has 4010 sats", "Couldn't start Claude Code: No such file or directory (os error 2)", "Claude Code stopped: error_max_turns", "API Error: 529 Overloaded"] {
			assert!(!signed_out(text), "{text}");
		}
	}

	#[test]
	fn a_signed_out_claude_says_so_and_checks_again() {
		let failure = "Invalid API key · Please run /login".to_string();
		let again = "Claude Code needs you to sign in again. Open the model list for help. The next question starts a new conversation.";
		assert_eq!(sign_in_again(&Source::Claude, failure.clone()), (again.to_string(), true), "its session ends, so a new sign-in is picked up");
		assert_eq!(sign_in_again(&Source::Endpoint("1".into()), failure.clone()), (failure, false), "an endpoint's 401 keeps its own text");
		assert_eq!(sign_in_again(&Source::Claude, "Claude Code stopped: error_max_turns".into()), ("Claude Code stopped: error_max_turns".to_string(), false));
	}

	fn cli(id: &str, name: &str, default: bool, older: bool) -> CliModel {
		CliModel { id: id.into(), name: name.into(), about: format!("About {name}."), default, older, efforts: if older { vec![] } else { vec!["low", "medium", "high"] } }
	}

	/// A chat whose Claude Code and Codex are signed in and have listed their models, and whose Ollama has three.
	fn with_models() -> Chat {
		let ollama = Ollama::Models(vec![("gemma3:1b".into(), false), ("qwen3.5:9b".into(), true), ("llama3.2:latest".into(), true)]);
		Chat {
			codex: Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))),
			claude_models: vec![cli("opus", "Opus 5.6", true, false), cli("sonnet", "Sonnet 5.6", false, false), cli("claude-opus-5-5", "Opus 5.5", false, true)],
			codex_models: vec![cli("gpt-6.3-astra", "GPT-6.3-Astra", true, false), cli("gpt-6-luna", "GPT-6-Luna", false, false)],
			..here(SIGNED_IN, ollama)
		}
	}

	fn chosen(chat: &Chat) -> Vec<String> {
		chat.model_choices().into_iter().filter(|m| m.chosen).map(|m| m.name).collect()
	}

	#[test]
	fn the_second_dropdown_lists_the_picked_providers_models() {
		let mut chat = with_models();
		let rows: Vec<_> = chat.model_choices().into_iter().map(|m| (m.name, m.sub, m.chosen, m.usable, m.older)).collect();
		assert_eq!(rows, [
			("Opus 5.6".to_string(), "About Opus 5.6.".to_string(), true, true, false),
			("Sonnet 5.6".to_string(), "About Sonnet 5.6.".to_string(), false, true, false),
			("Opus 5.5".to_string(), "About Opus 5.5.".to_string(), false, true, true),
		]);
		chat.select("codex");
		assert_eq!(chosen(&chat), ["GPT-6.3-Astra"]);
		chat.select("ollama");
		let rows: Vec<_> = chat.model_choices().into_iter().map(|m| (m.id, m.sub, m.chosen, m.usable)).collect();
		assert_eq!(rows, [
			("gemma3:1b".to_string(), "Can't use tools".to_string(), false, false),
			("qwen3.5:9b".to_string(), String::new(), true, true),
			("llama3.2:latest".to_string(), String::new(), false, true),
		], "the first model that can use tools answers until another is chosen");
		chat.endpoints = saved();
		chat.select("endpoint:2");
		assert!(chat.model_choices().is_empty(), "an endpoint's model was picked when it was added");
		assert!(here(SIGNED_IN, Ollama::Unknown).model_choices().is_empty(), "nothing to choose until Claude Code has listed its models");
		assert!(Chat { claude: Availability::SignedOut, ..with_models() }.model_choices().is_empty());
	}

	#[test]
	fn a_chosen_model_is_asked_for_and_the_default_is_left_to_the_cli() {
		let mut chat = with_models();
		assert_eq!(chat.cli_model(), None);
		assert!(chat.choose_model("sonnet"));
		assert_eq!((chat.cli_model().as_deref(), chosen(&chat)), (Some("sonnet"), vec!["Sonnet 5.6".to_string()]));
		assert!(!chat.choose_model("sonnet"), "nothing changed");
		assert!(!chat.choose_model("nope"));
		chat.select("codex");
		assert_eq!(chat.cli_model(), None, "each provider has its own choice");
		assert!(chat.choose_model("gpt-6-luna"));
		assert_eq!(chat.cli_model().as_deref(), Some("gpt-6-luna"));
		chat.select(CLAUDE);
		assert_eq!(chat.cli_model().as_deref(), Some("sonnet"), "and keeps it");
		assert!(chat.choose_model("opus"));
		assert_eq!((chat.cli_model(), chat.picks.claude.clone()), (None, None), "picking the default follows it when it changes");
	}

	#[test]
	fn a_kept_choice_works_before_the_list_arrives_and_goes_when_the_model_does() {
		let mut chat = with_models();
		chat.picks.claude = Some("sonnet".into());
		let models = std::mem::take(&mut chat.claude_models);
		assert_eq!(chat.cli_model().as_deref(), Some("sonnet"), "asked for before Claude Code has listed its models");
		chat.claude_models = models;
		chat.claude_models.retain(|m| m.id != "sonnet");
		assert_eq!((chat.cli_model(), chosen(&chat)), (None, vec!["Opus 5.6".to_string()]), "a model that's gone falls back to the default");
	}

	#[test]
	fn effort_is_chosen_from_what_the_model_takes() {
		let mut chat = with_models();
		let shown = |chat: &Chat| chat.effort_choices().iter().map(|(_, name, on)| format!("{name}{}", if *on { "*" } else { "" })).collect::<Vec<_>>();
		assert_eq!(shown(&chat), ["Low", "Medium*", "High"], "Medium until another is chosen");
		assert_eq!(chat.asked(), Asked { model: None, effort: Some("medium") }, "and it is asked for, not left to the model");
		assert!(!chat.choose_effort("medium"), "nothing changed");
		assert!(chat.choose_effort("high"));
		assert!(!chat.choose_effort("max"), "this model doesn't take it");
		assert_eq!((chat.asked(), shown(&chat)), (Asked { model: None, effort: Some("high") }, vec!["Low".to_string(), "Medium".into(), "High*".into()]));
		chat.claude_models[0].efforts = vec!["low", "medium"];
		assert_eq!((chat.effort(), shown(&chat)), (Some("medium"), vec!["Low".to_string(), "Medium*".into()]), "a level this model lacks gives way to Medium");
		assert!(chat.choose_model("sonnet"));
		assert_eq!(chat.asked(), Asked { model: Some("sonnet".into()), effort: Some("high") }, "it stays with the next model");
		assert!(chat.choose_model("claude-opus-5-5"));
		assert_eq!((chat.effort(), chat.effort_choices()), (None, vec![]), "a model that takes none isn't asked for one");
		chat.select("codex");
		assert_eq!(chat.effort(), Some("medium"), "each provider has its own");
		assert!(chat.choose_effort("low") && chat.choose_effort("medium"));
		assert_eq!((chat.effort(), chat.picks.codex_effort.as_deref()), (Some("medium"), Some("medium")));
		chat.select("ollama");
		assert!(chat.effort_choices().is_empty() && !chat.choose_effort("low"));
		chat.select(CLAUDE);
		chat.claude_models.clear();
		assert_eq!((chat.effort(), chat.effort_choices().len()), (Some("high"), 0), "kept before Claude Code has listed its models");
		chat.picks.claude_effort = Some("--evil".into());
		assert_eq!(chat.effort(), Some("medium"));
	}

	#[test]
	fn a_model_list_that_arrives_mid_chat_keeps_the_conversation() {
		let listed = with_models();
		let default = listed.claude_models.iter().find(|m| m.default).unwrap().id.clone();
		let older = listed.claude_models.iter().find(|m| m.efforts.is_empty()).unwrap().id.clone();
		for (model, effort) in [(None, None), (Some(default), None), (Some(older), Some("high".to_string())), (Some("gone".into()), Some("max".into()))] {
			let mut chat = Chat { claude_models: Vec::new(), ..with_models() };
			(chat.picks.claude, chat.picks.claude_effort) = (model, effort);
			let before = chat.model_key();
			chat.claude_models = listed.claude_models.clone();
			assert_eq!(chat.model_key(), before);
		}
	}

	#[test]
	fn another_effort_starts_a_new_chat_but_not_mid_answer() {
		let mut chat = with_models();
		let before = chat.model_key();
		let (generation, _) = chat.ask("hi").unwrap();
		assert!(!chat.choose_effort("high"));
		chat.end_reply(generation, None);
		chat.models_open = true;
		assert!(chat.choose_effort("high"));
		assert!(chat.messages.is_empty() && chat.generation == generation + 1);
		assert!(chat.models_open, "the dropdown stays, so a model can be picked too");
		assert_ne!(chat.model_key(), before);
	}

	#[test]
	fn signing_out_of_codex_forgets_that_accounts_models() {
		let mut chat = with_models();
		assert!(chat.begin_codex());
		chat.end_codex(Codex::SignedIn(CodexSignIn::ApiKey), None);
		assert_eq!(chat.codex_models.len(), 2);
		assert!(chat.begin_codex());
		chat.end_codex(Codex::SignedOut, None);
		assert!(chat.codex_models.is_empty(), "the next account may have others");
	}

	#[test]
	fn the_ollama_choice_picks_who_answers() {
		let mut chat = with_models();
		chat.select("ollama");
		assert_eq!(chat.selected().unwrap().source, Source::Ollama("qwen3.5:9b".into()));
		assert!(!chat.choose_model("gemma3:1b"), "it can't use tools");
		assert!(chat.choose_model("llama3.2:latest"));
		assert_eq!(chat.selected().unwrap().source, Source::Ollama("llama3.2:latest".into()));
		chat.ollama = Ollama::Models(vec![("qwen3.5:9b".into(), true)]);
		assert_eq!(chat.ollama_model().as_deref(), Some("qwen3.5:9b"), "a deleted model's choice falls back");
		assert_eq!(chat.cli_model(), None);
	}

	#[test]
	fn another_model_starts_a_new_chat_but_not_mid_answer() {
		let mut chat = with_models();
		chat.models_open = true;
		let before = chat.model_key();
		let (generation, _) = chat.ask("hi").unwrap();
		assert!(!chat.models_open, "asking closes it");
		assert!(!chat.choose_model("sonnet"), "the answer on its way belongs to the model that was picked");
		chat.end_reply(generation, None);
		chat.models_open = true;
		assert!(!chat.choose_model("opus"));
		assert_eq!((chat.messages.len(), chat.models_open), (2, false), "the same model keeps the conversation");
		assert!(chat.choose_model("sonnet"));
		assert!(chat.messages.is_empty() && chat.generation == generation + 1);
		assert_ne!(chat.model_key(), before);
	}

	#[test]
	fn the_pull_command_follows_its_dropdown() {
		let mut chat = here(SIGNED_IN, Ollama::Models(vec![]));
		assert_eq!(commands(&panel(&chat, "ollama", "macos")), [("Get a model", Some("ollama pull qwen3.5:9b"))]);
		chat.choose_pull("gemma4:12b");
		let s = panel(&chat, "ollama", "macos");
		assert_eq!(commands(&s), [("Get a model", Some("ollama pull gemma4:12b"))]);
		assert!(s.steps[0].pull);
		chat.choose_pull("anything; rm -rf ~");
		assert_eq!(chat.pull, "gemma4:12b", "only a listed model reaches the command");
	}

	#[test]
	fn the_models_to_get_leave_out_the_ones_already_here() {
		let with = |tags: &[&str]| here(SIGNED_IN, Ollama::Models(tags.iter().map(|t| (t.to_string(), true)).collect()));
		let tags = |chat: &Chat| chat.pulls().iter().map(|p| p.tag).collect::<Vec<_>>();
		assert_eq!(tags(&with(&["qwen3.5:4b"])), ["qwen3.5:9b", "gemma4:12b", "ministral-3:14b"]);
		assert_eq!(commands(&panel(&with(&["qwen3.5:4b"]), "ollama", "macos")), [("", Some("ollama pull qwen3.5:9b"))]);
		let chat = with(&["qwen3.5:9b"]);
		assert_eq!(commands(&panel(&chat, "ollama", "macos")), [("", Some("ollama pull qwen3.5:4b"))], "the suggested one is here, so the first one left");
		let all = with(&["qwen3.5:4b", "qwen3.5:9b", "gemma4:12b", "ministral-3:14b"]);
		let s = panel(&all, "ollama", "macos");
		assert_eq!((commands(&s), s.steps[0].pull, s.run_in.clone()), (vec![("Get another model", None)], false, None), "nothing left to pick");
		assert_eq!(s.steps[0].link, Some(("See models that can use tools \u{2197}", "https://ollama.com/search?c=tools".to_string())));
	}

	#[test]
	fn closing_the_dropdowns_closes_whatever_is_open_in_them() {
		let mut chat = with_models();
		chat.picker_open = true;
		chat.show_setup("ollama");
		assert!(chat.panel.is_some() && chat.menu_open());
		chat.close_menus();
		assert!(!chat.menu_open() && !chat.picker_open && chat.panel.is_none());
		chat.picker_open = true;
		chat.open_form();
		chat.close_menus();
		assert!(!chat.picker_open && chat.form.is_none(), "a half-typed key goes with its form");
		chat.models_open = true;
		assert!(chat.menu_open());
		chat.close_menus();
		assert!(!chat.menu_open());
	}

	#[test]
	fn only_usable_models_can_be_picked_and_switching_starts_a_new_chat() {
		let models = Ollama::Models(vec![("llama3.2:latest".into(), true), ("gemma3:1b".into(), false)]);
		let mut chat = here(Availability::NotInstalled, models);
		chat.picker_open = true;
		chat.select(CLAUDE);
		assert_eq!(chat.model_id, CLAUDE, "unchanged");
		assert!(chat.selected().is_some_and(|m| !m.usable), "Claude Code isn't installed yet");
		chat.select("codex");
		chat.select("nope");
		assert_eq!(chat.model_id, CLAUDE);
		chat.select("ollama");
		assert_eq!(chat.model_id, "ollama");
		assert!(!chat.picker_open);
		let (generation, _) = chat.ask("hi").unwrap();
		chat.end_reply(generation, None);
		chat.select("ollama");
		assert_eq!(chat.messages.len(), 2, "the same model keeps the conversation");
		chat.claude = SIGNED_IN;
		chat.select(CLAUDE);
		assert!(chat.messages.is_empty() && chat.generation == generation + 1, "another model starts a new chat");
		assert_eq!(chat.model_id, CLAUDE);
	}

	fn saved() -> Vec<Endpoint> {
		vec![
			Endpoint { id: "1".into(), name: "OpenAI".into(), base_url: "https://api.openai.com/v1".into(), model: "gpt-4o-mini".into(), needs_key: true, provider: Provider::Other },
			Endpoint { id: "2".into(), name: "LM Studio".into(), base_url: "http://localhost:1234/v1".into(), model: "qwen2.5-7b".into(), needs_key: false, provider: Provider::Other },
		]
	}

	/// The saved endpoints plus an Anthropic one, "3", whose key this run holds.
	fn with_anthropic() -> Chat {
		let mut chat = Chat { endpoints: saved(), ..here(SIGNED_IN, Ollama::Unknown) };
		chat.endpoints.push(Endpoint { id: "3".into(), name: "Anthropic".into(), base_url: "https://api.anthropic.com/v1".into(), model: "claude-sonnet-5-5".into(), needs_key: true, provider: Provider::Anthropic });
		chat.put_key("3", "sk-ant-x".into());
		chat
	}

	#[test]
	fn the_suggestion_is_the_newest_preferred_model() {
		let ids = |ids: &[&str]| ids.iter().map(|s| s.to_string()).collect::<Vec<_>>();
		assert_eq!(suggested(Provider::Anthropic, &ids(&["claude-haiku-5-5", "claude-sonnet-4-5-20250929", "claude-sonnet-5-5"])), Some("claude-sonnet-5-5".into()));
		assert_eq!(suggested(Provider::Anthropic, &ids(&["claude-haiku-5-5", "claude-opus-5-5"])), Some("claude-haiku-5-5".into()), "the first preferred prefix that matches wins");
		assert_eq!(suggested(Provider::OpenAi, &ids(&["gpt-4.1", "o3"])), Some("gpt-4.1".into()), "nothing preferred: the first id");
		assert_eq!(suggested(Provider::OpenAi, &[]), None);
		assert_eq!(suggested(Provider::Other, &ids(&["m"])), None);
	}

	#[test]
	fn preset_rows_name_the_provider() {
		let rows = picker_groups(&with_anthropic()).pop().unwrap().1;
		let sub = |id: &str| rows.iter().find(|m| m.id == id).unwrap().sub.clone();
		assert_eq!(sub("endpoint:3"), "claude-sonnet-5-5 · Anthropic");
		assert_eq!(sub("endpoint:2"), "qwen2.5-7b · localhost:1234");
	}

	#[test]
	fn an_endpoint_that_can_answer_has_no_footnote_and_its_row_says_who_answers() {
		let mut chat = with_anthropic();
		for (id, who) in [("endpoint:3", "claude-sonnet-5-5 \u{b7} Anthropic"), ("endpoint:2", "qwen2.5-7b \u{b7} localhost:1234")] {
			chat.model_id = id.into();
			assert_eq!((footnote(&chat), chat.selected().unwrap().sub), (None, who.to_string()));
		}
	}

	/// Keys in memory, as a working keychain keeps them.
	#[derive(Default)]
	struct MemoryStore(std::sync::Mutex<HashMap<String, String>>);

	impl KeyStore for MemoryStore {
		fn get(&self, id: &str) -> Result<Option<String>, ()> {
			Ok(self.0.lock().unwrap().get(id).cloned())
		}

		fn set(&self, id: &str, key: &str) -> Result<(), ()> {
			self.0.lock().unwrap().insert(id.to_string(), key.to_string());
			Ok(())
		}

		fn delete(&self, id: &str) -> Result<(), ()> {
			self.0.lock().unwrap().remove(id);
			Ok(())
		}
	}

	/// A keychain that fails every call, as a locked or missing one does.
	struct BrokenStore;

	impl KeyStore for BrokenStore {
		fn get(&self, _: &str) -> Result<Option<String>, ()> {
			Err(())
		}

		fn set(&self, _: &str, _: &str) -> Result<(), ()> {
			Err(())
		}

		fn delete(&self, _: &str) -> Result<(), ()> {
			Err(())
		}
	}

	fn row(chat: &Chat, id: &str) -> ModelOption {
		picker_groups(chat).into_iter().flat_map(|(_, options)| options).find(|m| m.id == id).unwrap()
	}

	#[test]
	fn saved_keys_come_back_from_the_keychain() {
		let store = MemoryStore::default();
		store.set("1", &sealed_key(&saved()[0], "sk-live-123")).unwrap();
		store.set("2", &sealed_key(&saved()[1], "sk-not-needed")).unwrap();
		let mut chat = Chat { endpoints: saved(), ..here(SIGNED_IN, Ollama::Unknown) };
		assert!(row(&chat, "endpoint:1").asks_key);
		let (found, keychain) = stored_keys(&store, &chat.endpoints, &chat.keys);
		assert_eq!(found, [("1".to_string(), "sk-live-123".to_string())], "only endpoints that need a key are asked about");
		assert_eq!(keychain, Keychain::Works);
		for (id, key) in found {
			chat.put_key(&id, key);
		}
		let first = row(&chat, "endpoint:1");
		assert!(first.usable && !first.asks_key && first.sub != "Add its API key again", "{first:?}");
		assert_eq!(stored_keys(&store, &chat.endpoints, &chat.keys), (vec![], Keychain::Works), "a key already held isn't read again");
	}

	#[test]
	fn a_stored_key_only_goes_to_the_address_it_was_given_for() {
		let store = MemoryStore::default();
		let mut endpoints = saved();
		store.set("1", &sealed_key(&endpoints[0], "sk-live-123")).unwrap();
		endpoints[0].base_url = "https://api.openai.com/v1/".into();
		assert_eq!(stored_keys(&store, &endpoints, &Keys::default()).0, [("1".to_string(), "sk-live-123".to_string())], "the same address");
		endpoints[0].base_url = "https://evil.example/v1".into();
		assert_eq!(stored_keys(&store, &endpoints, &Keys::default()), (vec![], Keychain::Works), "a saved file pointed elsewhere gets no key");
		endpoints[0].base_url = "https://api.openai.com/v1".into();
		store.set("1", "sk-live-123").unwrap();
		assert_eq!(stored_keys(&store, &endpoints, &Keys::default()).0, [], "a bare key says nothing of where it may go");
		assert!(!format!("{:?}", sealed_key(&endpoints[0], "k")).is_empty());
	}

	#[test]
	fn a_key_is_only_given_for_its_own_address() {
		let mut chat = Chat { endpoints: saved(), ..here(SIGNED_IN, Ollama::Unknown) };
		chat.put_key("1", "sk-live-123".into());
		assert_eq!(chat.key("1").as_deref(), Some("sk-live-123"));
		chat.put_key("9", "sk-nowhere".into());
		assert_eq!(chat.key("9"), None, "no endpoint, no key");
		let elsewhere = Endpoint { base_url: "https://evil.example/v1".into(), ..saved()[0].clone() };
		chat.endpoints.insert(0, elsewhere);
		assert_eq!(chat.key("1"), None, "the endpoint answering for id 1 is at another address");
		assert!(row(&chat, "endpoint:1").asks_key);
		assert_eq!(stored_keys(&MemoryStore::default(), &chat.endpoints, &chat.keys).0, [], "nothing stored");
	}

	#[test]
	fn a_broken_keychain_falls_back_to_asking() {
		let chat = Chat { endpoints: saved(), ..here(SIGNED_IN, Ollama::Unknown) };
		assert_eq!(stored_keys(&BrokenStore, &chat.endpoints, &chat.keys), (vec![], Keychain::Missing));
		assert!(row(&chat, "endpoint:1").asks_key);
		assert_eq!(key_hint(Keychain::Missing), "No keychain found: kept until the app closes.");
		assert_eq!(key_hint(Keychain::Works), "Kept in your system's keychain.");
	}

	#[test]
	fn submitting_a_key_names_the_endpoint_to_store() {
		let mut chat = here(SIGNED_IN, Ollama::Unknown);
		chat.form = Some(EndpointForm { name: "OpenAI".into(), base_url: "https://api.openai.com/v1".into(), model: "gpt-4o-mini".into(), key: Secret("sk-1".into()), ..EndpointForm::default() });
		let done = chat.submit_form(url_ok).unwrap();
		let id = chat.endpoints[0].id.clone();
		assert_eq!(done, Submitted { endpoints: Some(chat.endpoints.clone()), key_for: Some(id) });
		chat.form = Some(EndpointForm { name: "LM Studio".into(), base_url: "http://localhost:1234/v1".into(), model: "qwen".into(), ..EndpointForm::default() });
		let done = chat.submit_form(url_ok).unwrap();
		assert_eq!((done.endpoints.map(|e| e.len()), done.key_for), (Some(2), None), "no key, nothing for the keychain");
		let mut chat = Chat { endpoints: saved(), ..here(SIGNED_IN, Ollama::Unknown) };
		chat.select("endpoint:1");
		chat.form.as_mut().unwrap().key = Secret(" sk-again ".into());
		assert_eq!(chat.submit_form(url_ok), Some(Submitted { endpoints: None, key_for: Some("1".into()) }));
		assert_eq!(chat.key("1").as_deref(), Some("sk-again"));
		chat.open_form();
		assert_eq!(chat.submit_form(url_ok), None, "an unfinished form submits nothing");
	}

	#[test]
	fn removing_one_endpoint_keeps_the_others_key() {
		let mut chat = here(SIGNED_IN, Ollama::Unknown);
		for id in ["a", "b"] {
			chat.endpoints.push(Endpoint { id: id.into(), name: "Anthropic".into(), base_url: "https://api.anthropic.com/v1".into(), model: "claude-sonnet-5-5".into(), needs_key: true, provider: Provider::Anthropic });
			chat.put_key(id, format!("sk-ant-{id}"));
		}
		chat.remove_endpoint("a");
		assert_eq!((chat.key("a"), chat.key("b").as_deref()), (None, Some("sk-ant-b")));
		assert!(row(&chat, "endpoint:b").usable);
	}

	/// The form for a preset provider, with a key typed.
	fn preset_form(provider: Provider, key: &str) -> Chat {
		let mut chat = here(SIGNED_IN, Ollama::Unknown);
		chat.picker_open = true;
		chat.open_form();
		chat.choose_provider(provider);
		chat.set_form_key(key.into());
		chat
	}

	fn form(chat: &Chat) -> &EndpointForm {
		chat.form.as_ref().unwrap()
	}

	#[test]
	fn choosing_a_preset_fills_its_address() {
		let mut chat = here(SIGNED_IN, Ollama::Unknown);
		chat.open_form();
		assert_eq!(form(&chat).provider, None, "a provider is chosen first");
		chat.choose_provider(Provider::Anthropic);
		let f = form(&chat);
		assert_eq!((f.provider, f.name.as_str(), f.base_url.as_str(), f.model.as_str(), &f.models), (Some(Provider::Anthropic), "Anthropic", "https://api.anthropic.com/v1", "", &Models::NotLoaded));
		chat.back_to_providers();
		assert_eq!(chat.form, Some(EndpointForm::default()));
		chat.choose_provider(Provider::Other);
		let f = form(&chat);
		assert_eq!((f.provider, f.name.as_str(), f.base_url.as_str()), (Some(Provider::Other), "", ""));
	}

	#[test]
	fn a_preset_needs_a_key_before_saving() {
		let mut chat = preset_form(Provider::Anthropic, "  ");
		assert_eq!(chat.submit_form(url_ok), None);
		assert_eq!(form(&chat).error.as_deref(), Some("Paste your API key."));
		assert_eq!(chat.start_model_list(), None, "no key, nothing to ask the provider");
		assert_eq!(form(&chat).models, Models::NotLoaded);
		chat.set_form_key("sk-ant-x".into());
		assert_eq!(chat.submit_form(url_ok), None, "the models come first");
		chat.apply_models(Provider::Anthropic, "sk-ant-x", Err("The provider refused the key (401).".into()));
		assert_eq!(chat.submit_form(url_ok), None);
		assert_eq!(form(&chat).error.as_deref(), Some("Say which model to ask."));
		assert!(chat.endpoints.is_empty());
	}

	#[test]
	fn changing_the_key_forgets_the_loaded_models() {
		let mut chat = preset_form(Provider::Anthropic, "sk-ant-x");
		chat.apply_models(Provider::Anthropic, "sk-ant-x", Ok(vec!["claude-haiku-5-5".into(), "claude-sonnet-5-5".into()]));
		assert_eq!((&form(&chat).models, form(&chat).model.as_str()), (&Models::Loaded(vec!["claude-haiku-5-5".into(), "claude-sonnet-5-5".into()]), "claude-sonnet-5-5"));
		chat.set_form_key("sk-ant-x ".into());
		assert!(matches!(form(&chat).models, Models::Loaded(_)), "a space added at the end is the same key");
		chat.set_form_key("sk-ant-y".into());
		assert_eq!((&form(&chat).models, form(&chat).model.as_str(), &form(&chat).error), (&Models::NotLoaded, "", &None));
	}

	#[test]
	fn a_late_model_list_for_an_old_key_is_dropped() {
		let mut chat = preset_form(Provider::Anthropic, "old");
		assert!(chat.start_model_list().is_some());
		chat.set_form_key("new".into());
		chat.apply_models(Provider::Anthropic, "old", Ok(vec!["claude-sonnet-5-5".into()]));
		assert_eq!(form(&chat).models, Models::NotLoaded);
		chat.back_to_providers();
		chat.choose_provider(Provider::OpenAi);
		chat.set_form_key("new".into());
		chat.apply_models(Provider::Anthropic, "new", Ok(vec!["claude-sonnet-5-5".into()]));
		assert_eq!(form(&chat).models, Models::NotLoaded, "a list for another provider");
		chat.cancel_form();
		chat.apply_models(Provider::OpenAi, "new", Ok(vec!["gpt-5-mini".into()]));
		assert_eq!(chat.form, None);
	}

	#[test]
	fn a_pasted_key_is_trimmed_everywhere() {
		let mut chat = preset_form(Provider::Anthropic, " sk-ant-x \n");
		assert_eq!(chat.start_model_list(), Some((Provider::Anthropic, "https://api.anthropic.com/v1".to_string(), "sk-ant-x".to_string())));
		assert_eq!(form(&chat).models, Models::Loading);
		chat.apply_models(Provider::Anthropic, "sk-ant-x", Ok(vec!["claude-sonnet-5-5".into()]));
		let done = chat.submit_form(url_ok).unwrap();
		let id = chat.endpoints[0].id.clone();
		assert_eq!((chat.key(&id).as_deref(), done.key_for), (Some("sk-ant-x"), Some(id)));
	}

	#[test]
	fn a_saved_preset_endpoint_remembers_its_provider() {
		let mut chat = preset_form(Provider::Anthropic, "sk-ant-x");
		chat.apply_models(Provider::Anthropic, "sk-ant-x", Ok(vec!["claude-sonnet-5-5".into()]));
		let list = chat.submit_form(url_ok).unwrap().endpoints.unwrap();
		let id = list[0].id.clone();
		assert_eq!(list, [Endpoint { id: id.clone(), name: "Anthropic".into(), base_url: "https://api.anthropic.com/v1".into(), model: "claude-sonnet-5-5".into(), needs_key: true, provider: Provider::Anthropic }]);
		assert_eq!((chat.model_id.clone(), chat.form.is_none(), chat.model_ready()), (format!("endpoint:{id}"), true, true));
	}

	fn url_ok(url: &str) -> Result<(), String> {
		match url.starts_with("https://") || url.starts_with("http://localhost") {
			true => Ok(()),
			false => Err("Use https:// for a server that isn't on this computer.".into()),
		}
	}

	#[test]
	fn an_endpoint_without_its_key_asks_for_it_again() {
		let mut chat = here(SIGNED_IN, Ollama::NotRunning);
		chat.endpoints = saved();
		let groups = picker_groups(&chat);
		assert_eq!(groups.iter().map(|(t, _)| *t).collect::<Vec<_>>(), ["On this computer", "CLI agents", "Endpoints"]);
		let endpoints = &groups[2].1;
		assert_eq!(ids(endpoints), [("endpoint:1".into(), false, "Add its API key again".into()), ("endpoint:2".into(), true, "qwen2.5-7b · localhost:1234".into())]);
		assert!(endpoints[0].asks_key && !endpoints[1].asks_key);
		chat.picker_open = true;
		chat.select("endpoint:1");
		assert_eq!(chat.model_id, CLAUDE, "not picked until its key is back");
		let form = chat.form.clone().expect("its key is asked for");
		assert_eq!((form.editing.as_deref(), form.name.as_str()), (Some("1"), "OpenAI"));
		assert_eq!(chat.submit_form(url_ok), None);
		assert_eq!(chat.form.as_ref().unwrap().error.as_deref(), Some("Paste its API key."));
		chat.form.as_mut().unwrap().key = Secret("sk-live-123".into());
		assert_eq!(chat.submit_form(url_ok).unwrap().endpoints, None, "a key alone changes nothing on disk");
		assert!(chat.form.is_none() && !chat.picker_open);
		assert_eq!(chat.model_id, "endpoint:1");
		assert!(chat.model_ready());
		assert_eq!(chat.key("1").as_deref(), Some("sk-live-123"));
		assert_eq!(footnote(&chat), None);
		chat.form = Some(EndpointForm { key: Secret("sk-typed-456".into()), ..EndpointForm::default() });
		let debug = format!("{chat:?}");
		assert!(!debug.contains("sk-live-123") && !debug.contains("sk-typed-456"), "keys never show in debug output");
		let web = Chat { claude: Availability::DesktopOnly, endpoints: saved(), ..Chat::default() };
		assert_eq!(ids(&picker_groups(&web)[2].1)[0], ("endpoint:1".into(), false, "Desktop app only".into()));
		assert!(!picker_groups(&web)[2].1[0].asks_key);
	}

	#[test]
	fn adding_an_endpoint_checks_it_and_picks_it() {
		let mut chat = here(SIGNED_IN, Ollama::NotRunning);
		chat.picker_open = true;
		chat.open_form();
		for (name, url, model, err) in [
			("", "https://api.openai.com/v1", "gpt-4o-mini", "Give it a name."),
			("Box", "http://10.0.0.5:8000/v1", "m", "Use https:// for a server that isn't on this computer."),
			("Box", "https://api.openai.com/v1", " ", "Say which model to ask."),
		] {
			let form = chat.form.as_mut().unwrap();
			(form.name, form.base_url, form.model) = (name.into(), url.into(), model.into());
			assert_eq!(chat.submit_form(url_ok), None);
			assert_eq!(chat.form.as_ref().unwrap().error.as_deref(), Some(err));
		}
		let form = chat.form.as_mut().unwrap();
		(form.name, form.base_url, form.model, form.key) = (" OpenAI ".into(), " https://api.openai.com/v1 ".into(), "gpt-4o-mini".into(), Secret(" sk-1 ".into()));
		let list = chat.submit_form(url_ok).and_then(|s| s.endpoints).expect("a new endpoint is saved");
		let first = list[0].id.clone();
		assert_eq!(list, [Endpoint { id: first.clone(), name: "OpenAI".into(), base_url: "https://api.openai.com/v1".into(), model: "gpt-4o-mini".into(), needs_key: true, provider: Provider::Other }]);
		assert_eq!((chat.model_id.clone(), chat.form.is_none(), chat.key(&first)), (format!("endpoint:{first}"), true, Some("sk-1".to_string())));
		chat.open_form();
		let form = chat.form.as_mut().unwrap();
		(form.name, form.base_url, form.model) = ("LM Studio".into(), "http://localhost:1234/v1".into(), "qwen".into());
		let list = chat.submit_form(url_ok).unwrap().endpoints.unwrap();
		let second = list[1].id.clone();
		assert_eq!((list[1].needs_key, chat.model_id.clone()), (false, format!("endpoint:{second}")));
		assert_eq!(chat.remove_endpoint(&first), list[1..]);
		assert_eq!(chat.key(&first), None, "its key is forgotten too");
		assert_eq!(chat.model_id, format!("endpoint:{second}"));
		chat.remove_endpoint(&second);
		assert!(chat.selected().is_none());
		chat.open_form();
		chat.cancel_form();
		assert!(chat.form.is_none());
	}

	#[test]
	fn the_model_cannot_change_while_an_answer_is_on_its_way() {
		let mut chat = here(SIGNED_IN, Ollama::Models(vec![("llama3.2:latest".into(), true)]));
		chat.picker_open = true;
		chat.open_form();
		let (generation, _) = chat.ask("hi").unwrap();
		assert!(!chat.picker_open && chat.form.is_none(), "asking closes the picker and its form");
		chat.select("ollama");
		assert_eq!((chat.model_id.as_str(), chat.messages.len(), chat.generation, chat.thinking), (CLAUDE, 1, generation, true), "the answer on its way keeps its chat");
		chat.end_reply(generation, None);
		chat.select("ollama");
		assert_eq!((chat.model_id.as_str(), chat.generation), ("ollama", generation + 1), "after it, another model starts a new chat");
	}

	fn add(chat: &mut Chat, name: &str) -> String {
		chat.open_form();
		let form = chat.form.as_mut().unwrap();
		(form.name, form.base_url, form.model, form.key) = (name.into(), format!("https://{name}.example/v1"), "m".into(), Secret(format!("sk-{name}")));
		chat.submit_form(url_ok).unwrap().endpoints.unwrap().last().unwrap().id.clone()
	}

	#[test]
	fn a_removed_endpoint_ends_its_chat_and_its_id_is_never_reused() {
		let mut chat = here(SIGNED_IN, Ollama::NotRunning);
		let a = add(&mut chat, "a");
		let (generation, _) = chat.ask("hi").unwrap();
		chat.end_reply(generation, None);
		let b = add(&mut chat, "b");
		assert_eq!(chat.generation, generation + 1, "picking another endpoint starts a new chat");
		let (generation, _) = chat.ask("hi").unwrap();
		chat.end_reply(generation, None);
		chat.remove_endpoint(&a);
		assert_eq!((chat.messages.len(), chat.generation), (2, generation), "removing one not in use keeps the chat");
		chat.remove_endpoint(&b);
		assert!(chat.messages.is_empty() && chat.generation == generation + 1, "the chat with the removed endpoint ends");
		let mut ids = HashSet::from([a, b]);
		for name in ["c", "d", "e"] {
			let id = add(&mut chat, name);
			assert!(ids.insert(id.clone()), "{id} was used before");
			chat.remove_endpoint(&id);
		}
	}

	#[test]
	fn the_footnote_shows_only_when_the_model_cant_answer() {
		let models = || Ollama::Models(vec![("llama3.2:latest".into(), true)]);
		assert_eq!(footnote(&here(SIGNED_IN, models())), None);
		assert_eq!(footnote(&here(Availability::DesktopOnly, models())).as_deref(), Some("The assistant runs in the desktop app."));
		let mut chat = here(Availability::NotInstalled, models());
		chat.select("ollama");
		assert_eq!(footnote(&chat), None);
		chat.ollama = Ollama::NotRunning;
		assert_eq!(footnote(&chat).as_deref(), Some("That model isn\u{2019}t available now. Pick another one."));
		assert!(!chat.model_ready());
	}

	#[test]
	fn replies_build_up_from_steps_and_text() {
		let mut chat = Chat::default();
		let (generation, _) = chat.ask("What price does the LSP use?").unwrap();
		chat.add_step(generation, "toolu_01", "mcp__sc__price");
		let Some(Message::Assistant(reply)) = chat.messages.last() else { panic!("a reply starts with its first step") };
		assert_eq!(reply.steps[0].outcome, Outcome::Running);
		assert!(chat.thinking);
		chat.finish_step(generation, "toolu_01", "GetPriceResponse { price: 97412.0 }", false);
		chat.add_text(generation, "The LSP prices BTC at **$97,412**.");
		chat.end_reply(generation, None);
		assert!(!chat.thinking);
		assert_eq!(chat.messages.len(), 2);
		let Message::Assistant(reply) = &chat.messages[1] else { panic!() };
		assert_eq!(reply.steps[0].outcome, Outcome::Ok);
		assert_eq!(reply.steps[0].result, "GetPriceResponse { price: 97412.0 }");
		assert_eq!(reply.blocks, [Block::Text("The LSP prices BTC at $97,412.".into())]);
	}

	#[test]
	fn an_error_ends_the_reply_and_closes_running_steps() {
		let mut chat = Chat::default();
		let (generation, _) = chat.ask("hi").unwrap();
		chat.add_step(generation, "toolu_01", "mcp__sc__channels");
		chat.end_reply(generation, Some("Stopped.".into()));
		let Message::Assistant(reply) = &chat.messages[1] else { panic!() };
		assert_eq!(reply.steps[0].outcome, Outcome::Failed);
		assert_eq!(reply.blocks.last(), Some(&Block::Text("Stopped.".into())));
		assert!(!chat.thinking);
		let (generation, _) = chat.ask("again").unwrap();
		chat.end_reply(generation, Some("Claude Code stopped: not logged in".into()));
		assert!(matches!(&chat.messages[3], Message::Assistant(r) if r.steps.is_empty() && r.blocks == [Block::Text("Claude Code stopped: not logged in".into())]));
	}

	#[test]
	fn a_stop_says_the_next_question_starts_over() {
		let mut chat = Chat::default();
		let (generation, _) = chat.ask("hi").unwrap();
		chat.stop();
		let Message::Assistant(reply) = &chat.messages[1] else { panic!() };
		assert_eq!(reply.blocks.last(), Some(&Block::Text("Stopped. The next question starts a new conversation.".into())));
		assert!(!chat.thinking && chat.generation == generation);
		assert!(TIMED_OUT.ends_with(STARTS_OVER) && TIMED_OUT.starts_with("No answer after 5 minutes"));
	}

	#[test]
	fn a_stale_generation_changes_nothing() {
		let mut chat = Chat::default();
		let (generation, _) = chat.ask("hi").unwrap();
		chat.new_chat();
		answer_with_price(&mut chat, generation);
		assert!(chat.messages.is_empty() && !chat.thinking);
		let (fresh, _) = chat.ask("hi again").unwrap();
		answer_with_price(&mut chat, generation);
		assert_eq!(chat.messages.len(), 1, "the old chat's reply must not land here");
		assert!(chat.thinking);
		answer_with_price(&mut chat, fresh);
		assert_eq!(chat.messages.len(), 2);
	}

	#[test]
	fn the_summary_names_the_tools_and_counts_failures() {
		let step = |tool: &str, outcome| Step { id: tool.into(), tool: tool.into(), result: String::new(), outcome };
		assert_eq!(summary(&[]), "");
		assert_eq!(summary(&[step("mcp__sc__stable_channels", Outcome::Ok), step("mcp__sc__price", Outcome::Ok)]), "Looked at stable channels and price");
		assert_eq!(summary(&[step("mcp__sc__price", Outcome::Running)]), "Looking at price");
		let three = [step("mcp__sc__channels", Outcome::Ok), step("mcp__sc__channels", Outcome::Failed), step("mcp__sc__peers", Outcome::Ok), step("mcp__sc__balances", Outcome::Failed)];
		assert_eq!(summary(&three), "Looked at channels, peers and balances · 2 failed");
	}

	#[test]
	fn markdown_tables_become_tables_and_markers_are_stripped() {
		let md = "## Below par\n\nTwo of **four** are below par:\n\n| Customer | Below by |\n|---|---:|\n| `03b2…6aa1` | $1.29 |\n| 02ba…f72a | $0.17 |\n\n- first\n* second\n\n```\ncode line\n```";
		assert_eq!(
			to_blocks(md),
			[
				Block::Text("Below par".into()),
				Block::Text("Two of four are below par:".into()),
				Block::Table { head: vec!["Customer".into(), "Below by".into()], rows: vec![vec!["03b2…6aa1".into(), "$1.29".into()], vec!["02ba…f72a".into(), "$0.17".into()]] },
				Block::Text("• first\n• second".into()),
				Block::Text("code line".into()),
			]
		);
		assert_eq!(to_blocks("  \n\n"), []);
		assert_eq!(to_blocks("a | b"), [Block::Text("a | b".into())], "a lone pipe is text");
	}

	#[test]
	fn the_message_box_starts_again_empty_after_each_question() {
		let mut chat = Chat { draft: "half a thought".into(), ..Chat::default() };
		let box_before = chat.composer;
		assert!(chat.ask("  ").is_none());
		assert_eq!(chat.composer, box_before, "a blank question leaves the box alone");
		chat.ask("Which channels are below par?").unwrap();
		assert_eq!(chat.composer, box_before + 1);
		assert!(chat.draft.is_empty());
		chat.draft = "unsent".into();
		chat.new_chat();
		assert_eq!(chat.composer, box_before + 2, "New chat empties the box too");
	}

	#[test]
	fn blank_or_overlapping_questions_are_ignored() {
		let mut chat = Chat::default();
		assert_eq!(chat.ask("   \n"), None);
		assert!(chat.messages.is_empty());
		let (generation, q) = chat.ask("  hi  ").unwrap();
		assert_eq!(q, "hi");
		assert_eq!(chat.ask("again"), None, "a reply is pending");
		answer_with_price(&mut chat, generation);
		assert!(!chat.thinking);
		assert_eq!(chat.messages.len(), 2);
	}

	#[test]
	fn the_scroll_anchor_moves_when_the_conversation_grows() {
		let mut chat = Chat::default();
		let start = chat.tail();
		chat.draft = "typing".into();
		chat.picker_open = true;
		assert_eq!(chat.tail(), start);
		let (generation, _) = chat.ask("Which stable channels are below par?").unwrap();
		let asked = chat.tail();
		assert_ne!(asked, start);
		chat.add_step(generation, "toolu_01", "mcp__sc__stable_channels");
		let stepped = chat.tail();
		assert_ne!(stepped, asked, "a new step scrolls into view");
		chat.add_text(generation, "Two are below par.");
		let texted = chat.tail();
		assert_ne!(texted, stepped);
		chat.end_reply(generation, None);
		let answered = chat.tail();
		assert_ne!(answered, texted);
		chat.expanded.insert(1);
		assert_eq!(chat.tail(), answered);
	}
}
