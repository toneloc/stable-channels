//! Runs the installed Claude Code CLI for the assistant, locked down to the GUI's read-only tools.

use std::cell::{Cell, RefCell};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use dioxus::core::spawn_forever;
use dioxus::prelude::*;
use sc_rest_client::client::LspRestClient;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;

use crate::assistant::{Chat, Endpoint, Source, MAX_LOOKUPS, STARTS_OVER, TOO_MANY_LOOKUPS};
use crate::llm::{dialect_of, Dialect, LlmSession, Target, EMPTY, OLLAMA};
use crate::mcp::{McpServer, Runner};
use crate::models::Asked;
use crate::state::AppCtx;
use crate::tools::{LOCAL_MAX_RESULT, MAX_RESULT};

/// What Claude Code did, read from its stream-json output.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentEvent {
	Text(String),
	ToolUse { id: String, name: String },
	ToolResult { id: String, text: String, is_error: bool },
	/// The turn ended; `error` says why when it failed.
	Done { error: Option<String> },
}

fn str_of(v: &Value, key: &str) -> String {
	v.get(key).and_then(Value::as_str).unwrap_or("").to_string()
}

/// A tool result's text, whether it came as a string or as content blocks.
fn result_text(content: &Value) -> String {
	match content {
		Value::String(s) => s.clone(),
		Value::Array(blocks) => blocks.iter().filter_map(|b| b.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n"),
		_ => String::new(),
	}
}

/// Turns one line of Claude Code's output into events; lines it doesn't know give none.
pub fn parse_line(line: &str) -> Vec<AgentEvent> {
	let Ok(v) = serde_json::from_str::<Value>(line) else { return Vec::new() };
	let blocks = v.pointer("/message/content").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
	match v.get("type").and_then(Value::as_str) {
		Some("assistant") => blocks
			.iter()
			.filter_map(|b| match b.get("type").and_then(Value::as_str) {
				Some("text") => b.get("text").and_then(Value::as_str).map(|t| AgentEvent::Text(t.to_string())),
				Some("tool_use") => Some(AgentEvent::ToolUse { id: str_of(b, "id"), name: str_of(b, "name") }),
				_ => None,
			})
			.collect(),
		Some("user") => blocks
			.iter()
			.filter(|b| b.get("type").and_then(Value::as_str) == Some("tool_result"))
			.map(|b| AgentEvent::ToolResult { id: str_of(b, "tool_use_id"), text: result_text(&b["content"]), is_error: b["is_error"].as_bool().unwrap_or(false) })
			.collect(),
		Some("result") => {
			let failed = v["is_error"].as_bool().unwrap_or(false) || v["subtype"].as_str() != Some("success");
			let error = failed.then(|| match v["result"].as_str().map(str::trim) {
				Some(text) if !text.is_empty() => text.to_string(),
				_ => format!("Claude Code stopped: {}", v["subtype"].as_str().unwrap_or("unknown")),
			});
			vec![AgentEvent::Done { error }]
		},
		_ => Vec::new(),
	}
}

/// The arguments that run Claude Code headless with only our MCP server's tools, asking for the model and effort that were chosen.
pub fn command_args(mcp_config: &str, prompt: &str, asked: &Asked) -> Vec<String> {
	let base = [
		"-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose",
		"--tools", "", "--restricted", "--setting-sources", "", "--strict-mcp-config", "--mcp-config", mcp_config,
		"--allowedTools", "mcp__sc", "--permission-mode", "dontAsk", "--permission-prompts", "none",
		"--no-session-persistence", "--disable-slash-commands", "--append-system-prompt", prompt,
	];
	let chosen = [("--model", asked.model.as_deref()), ("--effort", asked.effort)].into_iter().filter_map(|(flag, value)| Some([flag, value?])).flatten();
	base.into_iter().chain(chosen).map(str::to_string).collect()
}

/// The MCP config file's contents; the secret lives here, never on the command line.
pub fn mcp_config(port: u16, secret: &str) -> String {
	json!({"mcpServers": {"sc": {"type": "http", "url": format!("http://127.0.0.1:{port}/mcp"), "headers": {"Authorization": format!("Bearer {secret}")}}}}).to_string()
}

/// One question as a stream-json input line.
pub fn user_line(text: &str) -> String {
	json!({"type": "user", "message": {"role": "user", "content": [{"type": "text", "text": text}]}}).to_string()
}

/// How the operator signs in to Claude Code: kept, while every other CLAUDE_CODE_ variable is a parent session's.
const LOGIN_VARS: [&str; 12] = [
	"CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX", "CLAUDE_CODE_USE_FOUNDRY",
	"CLAUDE_CODE_SKIP_BEDROCK_AUTH", "CLAUDE_CODE_SKIP_VERTEX_AUTH", "CLAUDE_CODE_SKIP_FOUNDRY_AUTH", "CLAUDE_CODE_CLIENT_CERT",
	"CLAUDE_CODE_CLIENT_KEY", "CLAUDE_CODE_CLIENT_KEY_PASSPHRASE", "CLAUDE_CODE_API_KEY_HELPER_TTL_MS", "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC",
];

/// The environment for claude, without the variables a parent Claude Code session sets.
pub fn child_env(vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
	vars.filter(|(k, _)| !matches!(k.as_str(), "CLAUDECODE" | "CLAUDE_PID" | "CLAUDE_EFFORT") && (!k.starts_with("CLAUDE_CODE_") || LOGIN_VARS.contains(&k.as_str()))).collect()
}

/// The environment for a CLI found at `cli`: `child_env`, with the CLI's own folder first on PATH, so an npm-installed CLI finds the `node` beside it when the GUI was opened from the Dock with a short PATH.
pub fn cli_env(cli: &Path, vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
	let mut env = child_env(vars);
	let Some(dir) = cli.parent().filter(|d| !d.as_os_str().is_empty()) else { return env };
	let is_path = |k: &str| if cfg!(windows) { k.eq_ignore_ascii_case("PATH") } else { k == "PATH" };
	let (key, old) = match env.iter().position(|(k, _)| is_path(k)) {
		Some(i) => env.remove(i),
		None => ("PATH".to_string(), String::new()),
	};
	let rest = std::env::split_paths(&old).filter(|p| !p.as_os_str().is_empty());
	match std::env::join_paths(std::iter::once(dir.to_path_buf()).chain(rest)).ok().and_then(|p| p.into_string().ok()) {
		Some(path) => env.push((key, path)),
		None if !old.is_empty() => env.push((key, old)),
		None => {},
	}
	env
}

/// The one folder claude runs in, so Claude Code keeps a single project folder for the assistant however often it starts.
pub fn work_dir() -> Option<PathBuf> {
	work_dir_in(dirs::cache_dir())
}

/// Never a shared temp folder: someone else could create it first and swap the MCP config claude reads.
fn work_dir_in(cache: Option<PathBuf>) -> Option<PathBuf> {
	cache.map(|c| c.join("lsp-server-gui").join("assistant"))
}

pub(crate) fn random_hex(bytes: usize) -> String {
	let mut buf = vec![0u8; bytes];
	getrandom::getrandom(&mut buf).expect("the OS random source failed");
	buf.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn create_private_dir(dir: &Path) -> std::io::Result<()> {
	let mut builder = std::fs::DirBuilder::new();
	builder.recursive(true);
	#[cfg(unix)]
	std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
	builder.create(dir)
}

/// Removes secret files a day old or more: they belong to a GUI that quit without cleaning up.
fn clear_stale(work: &Path) {
	let Ok(entries) = std::fs::read_dir(work) else { return };
	let day_ago = std::time::SystemTime::now() - Duration::from_secs(86_400);
	for entry in entries.flatten() {
		let name = entry.file_name().to_string_lossy().to_string();
		let old = entry.metadata().and_then(|m| m.modified()).is_ok_and(|t| t < day_ago);
		if name.starts_with("mcp-") && name.ends_with(".json") && old {
			let _ = std::fs::remove_file(entry.path());
		}
	}
}

fn write_private(path: &Path, text: &str) -> std::io::Result<()> {
	let mut options = std::fs::OpenOptions::new();
	options.write(true).create_new(true);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	std::io::Write::write_all(&mut options.open(path)?, text.as_bytes())
}

/// The last few KB of claude's error output, to explain an early exit.
pub(crate) async fn stderr_tail(mut stderr: tokio::process::ChildStderr) -> String {
	let mut tail = Vec::new();
	let mut chunk = [0u8; 4096];
	while let Ok(n) = stderr.read(&mut chunk).await {
		if n == 0 {
			break;
		}
		tail.extend_from_slice(&chunk[..n]);
		if tail.len() > 4096 {
			tail.drain(..tail.len() - 4096);
		}
	}
	String::from_utf8_lossy(&tail).trim().to_string()
}

/// One live conversation with a model, whatever runs it; dropping it ends the conversation.
pub trait Backend {
	/// Sends the next question; the answer arrives as events.
	fn ask(&self, text: &str);
	/// True once it can't answer any more.
	fn exited(&self) -> bool;
}

/// One running claude with its MCP server and secret file; dropping it stops claude and the server and deletes the file.
pub struct Session {
	config: PathBuf,
	_child: Child,
	input: mpsc::UnboundedSender<String>,
	exited: Arc<AtomicBool>,
	_server: McpServer,
}

impl Session {
	/// Starts claude in `work` (a private folder), with an MCP server serving the tools `perms` allow.
	pub async fn start(claude: &Path, work: &Path, run: Runner, perms: Vec<String>, token_name: &str, asked: &Asked) -> std::io::Result<(Session, mpsc::UnboundedReceiver<AgentEvent>)> {
		create_private_dir(work)?;
		let work = work.canonicalize()?;
		clear_stale(&work);
		let config = work.join(format!("mcp-{}.json", random_hex(8)));
		let started = Self::start_in(&work, &config, claude, run, perms, token_name, asked).await;
		if started.is_err() {
			let _ = std::fs::remove_file(&config);
		}
		started
	}

	async fn start_in(dir: &Path, config: &Path, claude: &Path, run: Runner, perms: Vec<String>, token_name: &str, asked: &Asked) -> std::io::Result<(Session, mpsc::UnboundedReceiver<AgentEvent>)> {
		let secret = random_hex(32);
		let server = McpServer::start(run, perms.clone(), secret.clone()).await?;
		write_private(config, &mcp_config(server.port, &secret))?;
		let prompt = crate::tools::system_prompt(token_name, &perms);
		let env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
		let mut child = Command::new(claude)
			.args(command_args(&config.to_string_lossy(), &prompt, asked))
			.current_dir(dir)
			.env_clear()
			.envs(cli_env(claude, env))
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.spawn()?;
		let (Some(mut stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take()) else {
			return Err(std::io::Error::other("claude started without its pipes"));
		};

		let (input, mut lines) = mpsc::unbounded_channel::<String>();
		tokio::spawn(async move {
			while let Some(line) = lines.recv().await {
				if stdin.write_all(format!("{line}\n").as_bytes()).await.is_err() || stdin.flush().await.is_err() {
					break;
				}
			}
		});

		let errors = tokio::spawn(stderr_tail(stderr));
		let (events_tx, events) = mpsc::unbounded_channel();
		let exited = Arc::new(AtomicBool::new(false));
		let flag = exited.clone();
		tokio::spawn(async move {
			let mut lines = BufReader::new(stdout).lines();
			while let Ok(Some(line)) = lines.next_line().await {
				for event in parse_line(&line) {
					if events_tx.send(event).is_err() {
						return;
					}
				}
			}
			let tail = tokio::time::timeout(Duration::from_secs(2), errors).await.ok().and_then(Result::ok).unwrap_or_default();
			flag.store(true, Ordering::SeqCst);
			let over = crate::assistant::STARTS_OVER;
			let error = if tail.is_empty() { format!("Claude Code stopped. {over}") } else { format!("Claude Code stopped: {tail}\n{over}") };
			let _ = events_tx.send(AgentEvent::Done { error: Some(error) });
		});

		Ok((Session { config: config.to_path_buf(), _child: child, input, exited, _server: server }, events))
	}
}

impl Backend for Session {
	fn ask(&self, text: &str) {
		let _ = self.input.send(user_line(text));
	}

	/// True once claude has closed its output.
	fn exited(&self) -> bool {
		self.exited.load(Ordering::SeqCst)
	}
}

impl Drop for Session {
	fn drop(&mut self) {
		// The fields go next: the child is killed on drop and the server stops.
		let _ = std::fs::remove_file(&self.config);
	}
}

/// Runs a tool against the daemon with the logged-in client.
pub fn runner(client: Arc<LspRestClient>, max: usize) -> Runner {
	Arc::new(move |tool, args| {
		let client = client.clone();
		Box::pin(async move { crate::tools::run(&client, tool.name, &args, max).await })
	})
}

/// Keeps a model or its script from flooding the LSP: how many lookups one answer has asked for, and a slot for each one running.
struct Lookups {
	asked: AtomicUsize,
	slots: tokio::sync::Semaphore,
}

impl Lookups {
	/// Lookups that run at the same time; the others wait.
	const AT_ONCE: usize = 4;

	fn new() -> Arc<Lookups> {
		Arc::new(Lookups { asked: AtomicUsize::new(0), slots: tokio::sync::Semaphore::new(Self::AT_ONCE) })
	}

	fn next_answer(&self) {
		self.asked.store(0, Ordering::SeqCst);
	}

	/// The same runner within these limits.
	fn limit(self: &Arc<Self>, run: Runner) -> Runner {
		let lookups = self.clone();
		Arc::new(move |tool, args| {
			let (lookups, run) = (lookups.clone(), run.clone());
			Box::pin(async move {
				if lookups.asked.fetch_add(1, Ordering::SeqCst) >= MAX_LOOKUPS {
					return Err(TOO_MANY_LOOKUPS.into());
				}
				let _slot = lookups.slots.acquire().await.map_err(|_| TOO_MANY_LOOKUPS.to_string())?;
				run(tool, args).await
			})
		})
	}
}

/// Where a model answering through the GUI's own tool loop lives; None for a CLI agent.
pub fn target_for(source: &Source, endpoints: &[Endpoint]) -> Option<Target> {
	match source {
		Source::Ollama(model) => Some(Target { base_url: OLLAMA.into(), model: model.clone(), dialect: Dialect::Ollama }),
		Source::Endpoint(id) => endpoints.iter().find(|e| &e.id == id).map(|e| Target { base_url: e.base_url.clone(), model: e.model.clone(), dialect: dialect_of(e.provider) }),
		Source::Claude | Source::Codex | Source::Unsupported => None,
	}
}

/// The server and key a model answering through the GUI's own tool loop needs; None for a CLI agent.
pub fn served(chat: &Chat, source: &Source) -> Option<(Target, Option<String>)> {
	let key = if let Source::Endpoint(id) = source { chat.key(id) } else { None };
	target_for(source, &chat.endpoints).map(|target| (target, key))
}

type Started = (Box<dyn Backend>, mpsc::UnboundedReceiver<AgentEvent>);

/// Starts whatever answers for this picker entry, with the tools this token allows.
async fn start_backend(source: &Source, served: Option<(Target, Option<String>)>, asked: &Asked, run: Runner, perms: Vec<String>, token: &str) -> Result<Started, String> {
	if let Some((target, key)) = served {
		let (session, events) = LlmSession::start(target, key, run, perms, token)?;
		return Ok((Box::new(session), events));
	}
	match source {
		Source::Claude => {
			let claude = crate::setup::find_cli("claude").ok_or("Claude Code isn't installed on this computer.")?;
			let work = work_dir().ok_or("There's no cache folder on this computer to run Claude Code in.")?;
			let (session, events) = Session::start(&claude, &work, run, perms, token, asked).await.map_err(|e| format!("Couldn't start Claude Code: {e}"))?;
			Ok((Box::new(session), events))
		},
		Source::Codex => {
			let work = work_dir().ok_or("There's no cache folder on this computer to run Codex in.")?;
			let server = crate::codex::shared().await?;
			let (session, events) = crate::codex::CodexSession::start(server, &work, run, perms, token, asked).await?;
			Ok((Box::new(session), events))
		},
		_ => Err("That model can't answer yet.".into()),
	}
}

/// How long one answer may take before it is stopped.
pub const TURN_LIMIT: Duration = Duration::from_secs(5 * 60);

struct Live {
	/// The turn that started it, which makes it unique.
	id: u64,
	/// The conversation it belongs to.
	generation: u64,
	/// The provider and model answering, so another one never reuses it.
	model_id: String,
	/// The server and key it talks to, so a changed endpoint never reuses it.
	served: Option<(Target, Option<String>)>,
	session: Box<dyn Backend>,
	lookups: Arc<Lookups>,
	/// Out while a turn is reading it.
	events: Option<mpsc::UnboundedReceiver<AgentEvent>>,
}

impl Live {
	/// Whether the next question may go to this session: same chat, same model, same server and key, and it is idle and alive.
	fn serves(&self, generation: u64, model_id: &str, served: &Option<(Target, Option<String>)>) -> bool {
		self.generation == generation && self.model_id == model_id && &self.served == served && self.events.is_some() && !self.session.exited()
	}

	/// Asks the next question, with its own lookups and its own time: a chat can stay open for days.
	fn ask(&self, question: &str, now: &str) {
		self.lookups.next_answer();
		self.session.ask(&format!("The time is {now}.\n\n{question}"));
	}
}

/// How an answer went; one that ended without any words after its lookups has to say so.
fn ending(error: Option<String>, answered: bool) -> Result<(), String> {
	match error {
		Some(error) => Err(error),
		None if !answered => Err(EMPTY.into()),
		None => Ok(()),
	}
}

thread_local! {
	static LIVE: RefCell<Option<Live>> = const { RefCell::new(None) };
	static TURN: Cell<u64> = const { Cell::new(0) };
}

fn current(turn: u64) -> bool {
	TURN.with(Cell::get) == turn
}

/// Asks Claude Code and streams the answer into the chat; follow-ups reuse the conversation's session.
pub fn ask(chat: Signal<Chat>, ctx: AppCtx, generation: u64, question: String) {
	let turn = TURN.with(|t| {
		t.set(t.get() + 1);
		t.get()
	});
	let source = chat.peek().selected().map(|m| m.source);
	spawn_forever(async move {
		let result = answer(chat, ctx, generation, turn, &question).await;
		if current(turn) {
			let (error, check_again) = match (result.err(), &source) {
				(Some(error), Some(source)) => {
					let (error, again) = crate::assistant::sign_in_again(source, error);
					(Some(error), again)
				},
				(error, _) => (error, false),
			};
			let mut chat = chat;
			chat.write().end_reply(generation, error);
			// Signed out: the session ends so the next question starts with the new sign-in, and the row is checked again.
			if check_again {
				let old = LIVE.with(|l| l.borrow_mut().take());
				drop(old);
				crate::setup::check(chat);
			}
		}
	});
}

/// Stops any answer on its way and ends the session.
pub fn stop() {
	TURN.with(|t| t.set(t.get() + 1));
	let old = LIVE.with(|l| l.borrow_mut().take());
	drop(old);
}

fn drop_live(id: u64) {
	let old = LIVE.with(|l| {
		let mut l = l.borrow_mut();
		if l.as_ref().is_some_and(|live| live.id == id) { l.take() } else { None }
	});
	drop(old);
}

async fn answer(mut chat: Signal<Chat>, ctx: AppCtx, generation: u64, turn: u64, question: &str) -> Result<(), String> {
	let model = chat.peek().selected().filter(|m| m.usable).ok_or("That model can't answer now. Pick another one.")?;
	let target = served(&chat.peek(), &model.source);
	let (key, asked) = (chat.peek().model_key(), chat.peek().asked());
	let reuse = LIVE.with(|l| l.borrow().as_ref().is_some_and(|live| live.serves(generation, &key, &target)));
	if !reuse {
		let old = LIVE.with(|l| l.borrow_mut().take());
		drop(old);
		let client = ctx.client().ok_or("Not connected to the LSP.")?;
		let (perms, token) = {
			let conn = ctx.conn.peek();
			(conn.permissions(), conn.token_name())
		};
		let lookups = Lookups::new();
		let local = target.as_ref().is_some_and(|(t, _)| t.dialect == Dialect::Ollama);
		let run = lookups.limit(runner(client, if local { LOCAL_MAX_RESULT } else { MAX_RESULT }));
		let (session, events) = start_backend(&model.source, target.clone(), &asked, run, perms, &token).await?;
		if !current(turn) {
			return Ok(());
		}
		LIVE.with(|l| *l.borrow_mut() = Some(Live { id: turn, generation, model_id: key, served: target, session, lookups, events: Some(events) }));
	}
	let (id, mut events) = LIVE.with(|l| {
		let mut l = l.borrow_mut();
		let live = l.as_mut().expect("a session was just found or started");
		live.ask(question, &chrono::Utc::now().format("%Y-%m-%d %H:%M UTC").to_string());
		(live.id, live.events.take().expect("no other turn is reading"))
	});
	let deadline = tokio::time::Instant::now() + TURN_LIMIT;
	let mut answered = false;
	loop {
		let event = match tokio::time::timeout_at(deadline, events.recv()).await {
			Ok(Some(event)) => event,
			Ok(None) => {
				drop_live(id);
				return Err(format!("{} stopped. {STARTS_OVER}", model.name));
			},
			Err(_) => {
				drop_live(id);
				return Err(crate::assistant::TIMED_OUT.into());
			},
		};
		if !current(turn) {
			return Ok(());
		}
		match event {
			AgentEvent::Text(text) => {
				answered |= !text.trim().is_empty();
				chat.write().add_text(generation, &text);
			},
			AgentEvent::ToolUse { id: call, name } => {
				answered = false;
				if !chat.write().add_step(generation, &call, &name) {
					drop_live(id);
					return Err(TOO_MANY_LOOKUPS.into());
				}
			},
			AgentEvent::ToolResult { id, text, is_error } => chat.write().finish_step(generation, &id, &text, is_error),
			AgentEvent::Done { error } => {
				let alive = LIVE.with(|l| {
					let mut l = l.borrow_mut();
					match l.as_mut() {
						Some(live) if live.id == id && !live.session.exited() => {
							live.events = Some(events);
							true
						},
						_ => false,
					}
				});
				if !alive {
					drop_live(id);
				}
				return ending(error, answered);
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// A backend that says when it was dropped.
	struct FakeBackend(Arc<AtomicBool>);

	impl Backend for FakeBackend {
		fn ask(&self, _text: &str) {}

		fn exited(&self) -> bool {
			false
		}
	}

	impl Drop for FakeBackend {
		fn drop(&mut self) {
			self.0.store(true, Ordering::SeqCst);
		}
	}

	#[test]
	fn each_provider_gets_its_dialect() {
		use crate::assistant::{Provider, Source};
		for (provider, dialect) in [(Provider::Anthropic, Dialect::Anthropic), (Provider::OpenAi, Dialect::Responses), (Provider::Gemini, Dialect::OpenAi), (Provider::OpenRouter, Dialect::OpenAi), (Provider::Other, Dialect::OpenAi)] {
			let saved = [Endpoint { id: "1".into(), name: "n".into(), base_url: "https://example.com/v1".into(), model: "m".into(), needs_key: true, provider }];
			assert_eq!(target_for(&Source::Endpoint("1".into()), &saved).unwrap().dialect, dialect, "{provider:?}");
		}
	}

	#[test]
	fn each_model_gets_its_own_backend() {
		use crate::assistant::Source;
		use crate::llm::{Dialect, Target, OLLAMA};
		use crate::assistant::Endpoint;
		let saved = [Endpoint { id: "1".into(), name: "OpenAI".into(), base_url: "https://api.openai.com/v1".into(), model: "gpt-4o-mini".into(), needs_key: true, provider: crate::assistant::Provider::Other }];
		assert_eq!(target_for(&Source::Ollama("llama3.2:latest".into()), &saved), Some(Target { base_url: OLLAMA.into(), model: "llama3.2:latest".into(), dialect: Dialect::Ollama }));
		assert_eq!(target_for(&Source::Endpoint("1".into()), &saved), Some(Target { base_url: "https://api.openai.com/v1".into(), model: "gpt-4o-mini".into(), dialect: Dialect::OpenAi }));
		assert_eq!(target_for(&Source::Endpoint("2".into()), &saved), None, "a removed endpoint");
		assert_eq!(target_for(&Source::Claude, &saved), None, "Claude Code runs as its own program");
		assert_eq!(target_for(&Source::Unsupported, &saved), None);
		let mut chat = Chat { endpoints: saved.to_vec(), ..Chat::default() };
		assert_eq!(served(&chat, &Source::Endpoint("1".into())).unwrap().1, None, "no key yet");
		chat.select("endpoint:1");
		chat.form.as_mut().unwrap().key = crate::assistant::Secret("sk-live-123".into());
		chat.submit_form(|_| Ok(()));
		let (target, key) = served(&chat, &Source::Endpoint("1".into())).unwrap();
		assert_eq!((target.base_url.as_str(), key.as_deref()), ("https://api.openai.com/v1", Some("sk-live-123")), "the endpoint's key goes with it");
		assert_eq!(served(&chat, &Source::Ollama("llama3.2:latest".into())).unwrap().1, None, "Ollama gets no key");
		assert_eq!(served(&chat, &Source::Claude), None);
	}

	#[test]
	fn a_live_conversation_is_reused_only_by_the_same_model_server_and_key() {
		let (_tx, events) = mpsc::unbounded_channel();
		let at = |url: &str, key: &str| Some((Target { base_url: url.into(), model: "m".into(), dialect: Dialect::OpenAi }, Some(key.to_string())));
		let live = Live { id: 1, generation: 3, model_id: "endpoint:a".into(), served: at("https://a.example/v1", "sk-a"), session: Box::new(FakeBackend(Default::default())), lookups: Lookups::new(), events: Some(events) };
		assert!(live.serves(3, "endpoint:a", &at("https://a.example/v1", "sk-a")));
		assert!(!live.serves(4, "endpoint:a", &at("https://a.example/v1", "sk-a")), "another chat");
		assert!(!live.serves(3, "endpoint:b", &at("https://a.example/v1", "sk-a")), "another model");
		assert!(!live.serves(3, "endpoint:a", &at("https://b.example/v1", "sk-a")), "another server");
		assert!(!live.serves(3, "endpoint:a", &at("https://a.example/v1", "sk-b")), "another key");
		assert!(!live.serves(3, "endpoint:a", &None));
		let busy = Live { events: None, ..live };
		assert!(!busy.serves(3, "endpoint:a", &at("https://a.example/v1", "sk-a")), "a turn is reading it");
	}

	/// A backend that keeps what it was asked.
	struct Asking(Arc<std::sync::Mutex<Vec<String>>>);

	impl Backend for Asking {
		fn ask(&self, text: &str) {
			self.0.lock().unwrap().push(text.to_string());
		}

		fn exited(&self) -> bool {
			false
		}
	}

	/// A chat can stay open for days, and "today" must mean the day of the question.
	#[test]
	fn every_question_carries_its_own_time() {
		let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
		let live = Live { id: 1, generation: 1, model_id: "claude".into(), served: None, session: Box::new(Asking(asked.clone())), lookups: Lookups::new(), events: None };
		live.lookups.asked.store(MAX_LOOKUPS, Ordering::SeqCst);
		live.ask("Did any payments fail today?", "2026-12-23 10:00 UTC");
		assert_eq!(live.lookups.asked.load(Ordering::SeqCst), 0, "and its own lookups");
		live.ask("And now?", "2026-12-24 15:00 UTC");
		assert_eq!(*asked.lock().unwrap(), ["The time is 2026-12-23 10:00 UTC.\n\nDid any payments fail today?", "The time is 2026-12-24 15:00 UTC.\n\nAnd now?"]);
	}

	#[test]
	fn an_answer_that_ends_without_words_says_so() {
		assert_eq!(ending(None, true), Ok(()));
		assert_eq!(ending(None, false), Err(EMPTY.to_string()));
		assert_eq!(ending(Some("Codex stopped the answer.".into()), false), Err("Codex stopped the answer.".to_string()));
	}

	#[tokio::test]
	async fn one_answer_gets_so_many_lookups_and_a_few_at_a_time() {
		let (running, most, ran) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
		let counted: Runner = {
			let (running, most, ran) = (running.clone(), most.clone(), ran.clone());
			Arc::new(move |_, _| {
				let (running, most, ran) = (running.clone(), most.clone(), ran.clone());
				Box::pin(async move {
					most.fetch_max(running.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
					tokio::task::yield_now().await;
					running.fetch_sub(1, Ordering::SeqCst);
					ran.fetch_add(1, Ordering::SeqCst);
					Ok("fine".into())
				})
			})
		};
		let lookups = Lookups::new();
		let run = lookups.limit(counted);
		let price = crate::tools::TOOLS.iter().find(|t| t.name == "price").unwrap();
		let flood = || async { futures_util::future::join_all((0..MAX_LOOKUPS + 50).map(|_| run(price, serde_json::json!({})))).await };
		let refused = flood().await.into_iter().filter(|r| r.as_ref().is_err_and(|e| e == TOO_MANY_LOOKUPS)).count();
		assert_eq!((ran.load(Ordering::SeqCst), refused), (MAX_LOOKUPS, 50));
		assert_eq!(most.load(Ordering::SeqCst), Lookups::AT_ONCE);
		assert!(run(price, serde_json::json!({})).await.is_err(), "a script left running gets no more");
		lookups.next_answer();
		assert!(run(price, serde_json::json!({})).await.is_ok(), "the next question starts afresh");
	}

	#[test]
	fn stop_drops_any_backend() {
		let dropped = Arc::new(AtomicBool::new(false));
		let (_tx, events) = mpsc::unbounded_channel();
		LIVE.with(|l| *l.borrow_mut() = Some(Live { id: 1, generation: 1, model_id: "ollama:m".into(), served: None, session: Box::new(FakeBackend(dropped.clone())), lookups: Lookups::new(), events: Some(events) }));
		stop();
		assert!(dropped.load(Ordering::SeqCst), "Stop ends whatever model was answering");
		assert!(LIVE.with(|l| l.borrow().is_none()));
	}

	#[test]
	fn the_command_line_keeps_every_lockdown_flag() {
		let args = command_args("/tmp/sc-assistant-1/mcp.json", "Answer briefly.", &Asked::default());
		let pair = |flag: &str, value: &str| args.windows(2).any(|w| w[0] == flag && w[1] == value);
		assert_eq!(args[0], "-p");
		assert!(pair("--tools", ""), "no built-in tools");
		assert!(pair("--setting-sources", ""), "no user, project or local settings");
		assert!(pair("--mcp-config", "/tmp/sc-assistant-1/mcp.json"));
		assert!(pair("--allowedTools", "mcp__sc"));
		assert!(pair("--permission-mode", "dontAsk"));
		assert!(pair("--permission-prompts", "none"));
		assert!(pair("--input-format", "stream-json") && pair("--output-format", "stream-json"));
		assert!(pair("--append-system-prompt", "Answer briefly."));
		for flag in ["--strict-mcp-config", "--restricted", "--no-session-persistence", "--disable-slash-commands", "--verbose"] {
			assert!(args.iter().any(|a| a == flag), "{flag}");
		}
		assert!(!args.iter().any(|a| a == "--bare" || a.contains("bypass") || a == "--dangerously-skip-permissions"));
	}

	#[test]
	fn a_chosen_model_and_effort_are_asked_for_by_name() {
		assert!(!command_args("/m.json", "prompt", &Asked::default()).iter().any(|a| a == "--model" || a == "--effort"), "no choice leaves it to Claude Code");
		let args = command_args("/m.json", "prompt", &Asked { model: Some("sonnet".into()), effort: Some("high") });
		assert!(args.windows(2).any(|w| w[0] == "--model" && w[1] == "sonnet"));
		assert!(args.windows(2).any(|w| w[0] == "--effort" && w[1] == "high"));
	}

	#[test]
	fn the_secret_is_not_on_the_command_line() {
		let secret = "5ec7e7a1b2c3d4e5f60718293a4b5c6d";
		let config: serde_json::Value = serde_json::from_str(&mcp_config(41234, secret)).unwrap();
		assert_eq!(config["mcpServers"]["sc"]["type"], "http");
		assert_eq!(config["mcpServers"]["sc"]["url"], "http://127.0.0.1:41234/mcp");
		assert_eq!(config["mcpServers"]["sc"]["headers"]["Authorization"], format!("Bearer {secret}"));
		let args = command_args("/tmp/sc-assistant-1/mcp.json", "prompt", &Asked::default());
		assert!(!args.iter().any(|a| a.contains(secret)));
	}

	#[test]
	fn claude_variables_are_dropped_from_the_child_env() {
		let vars = ["PATH=/usr/bin", "HOME=/home/op", "CLAUDECODE=1", "CLAUDE_PID=4242", "CLAUDE_EFFORT=high", "CLAUDE_CODE_ENTRYPOINT=cli", "CLAUDE_CODE_SESSION_ID=abc", "CLAUDE_CODE_SSE_PORT=5123", "CLAUDE_CONFIG_DIR=/home/op/.claude-work", "ANTHROPIC_BASE_URL=https://proxy.example", "CLAUDE_CODE_OAUTH_TOKEN=sk-ant-oat01-x", "CLAUDE_CODE_USE_BEDROCK=1", "CLAUDE_CODE_USE_VERTEX=1"];
		let env = child_env(vars.iter().map(|v| {
			let (k, val) = v.split_once('=').unwrap();
			(k.to_string(), val.to_string())
		}));
		let names: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
		assert_eq!(names, ["PATH", "HOME", "CLAUDE_CONFIG_DIR", "ANTHROPIC_BASE_URL", "CLAUDE_CODE_OAUTH_TOKEN", "CLAUDE_CODE_USE_BEDROCK", "CLAUDE_CODE_USE_VERTEX"], "the login's own settings stay");
	}

	#[test]
	fn a_cli_runs_with_its_own_folder_first_on_path() {
		let vars = |path: Option<&str>| path.map(|p| ("PATH".to_string(), p.to_string())).into_iter().chain([("HOME".to_string(), "/h".to_string()), ("CLAUDECODE".to_string(), "1".to_string())]);
		let path_of = |env: Vec<(String, String)>| env.into_iter().find(|(k, _)| k == "PATH").map(|(_, v)| v);
		assert_eq!(path_of(cli_env(Path::new("/opt/homebrew/bin/codex"), vars(Some("/usr/bin:/bin")))).as_deref(), Some("/opt/homebrew/bin:/usr/bin:/bin"));
		assert_eq!(path_of(cli_env(Path::new("/opt/homebrew/bin/codex"), vars(None))).as_deref(), Some("/opt/homebrew/bin"), "a GUI with no PATH at all");
		assert_eq!(path_of(cli_env(Path::new("codex"), vars(Some("/usr/bin")))).as_deref(), Some("/usr/bin"), "a bare name leaves PATH alone");
		let names: Vec<String> = cli_env(Path::new("/x/codex"), vars(Some("/usr/bin"))).into_iter().map(|(k, _)| k).collect();
		assert_eq!(names, ["HOME", "PATH"], "child_env's filtering still applies");
	}

	/// An npm-installed CLI is a `#!/usr/bin/env node` script: it starts only if its folder's `node` is found.
	#[cfg(unix)]
	#[test]
	fn a_node_script_cli_finds_the_node_beside_it() {
		let dir = std::env::temp_dir().join(format!("sc-cli-env-{}-{}", std::process::id(), random_hex(4)));
		std::fs::create_dir_all(&dir).unwrap();
		crate::setup::write_script(&dir.join("fakenode"), "echo ran-by-fakenode");
		let cli = dir.join("codex");
		std::fs::write(&cli, "#!/usr/bin/env fakenode\n").unwrap();
		std::fs::set_permissions(&cli, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
		let run = |env: Vec<(String, String)>| std::process::Command::new(&cli).env_clear().envs(env).output().unwrap();
		let short = || [("PATH".to_string(), "/usr/bin:/bin".to_string())].into_iter();
		assert!(!run(child_env(short())).status.success(), "without its folder on PATH, env can't find the interpreter");
		let out = run(cli_env(&cli, short()));
		assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "ran-by-fakenode");
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn the_assistant_folder_never_falls_back_to_a_shared_temp_folder() {
		assert_eq!(work_dir_in(Some(PathBuf::from("/home/op/.cache"))), Some(PathBuf::from("/home/op/.cache/lsp-server-gui/assistant")));
		assert_eq!(work_dir_in(None), None);
	}

	#[test]
	fn the_user_line_is_one_json_message() {
		let line = user_line("Which channels\nare below par?");
		assert!(!line.contains('\n'));
		let v: serde_json::Value = serde_json::from_str(&line).unwrap();
		assert_eq!(v["type"], "user");
		assert_eq!(v["message"]["role"], "user");
		assert_eq!(v["message"]["content"][0]["text"], "Which channels\nare below par?");
	}

	const INIT: &str = r#"{"type":"system","subtype":"init","cwd":"/tmp/sc-assistant-9f","session_id":"6c1f","tools":["mcp__sc__price","mcp__sc__balances"],"mcp_servers":[{"name":"sc","status":"connected"}],"model":"claude-opus-5-5","permissionMode":"dontAsk","apiKeySource":"none"}"#;
	const TOOL_USE: &str = r#"{"type":"assistant","message":{"id":"msg_01","role":"assistant","content":[{"type":"thinking","thinking":"I should check the price.","signature":"x"},{"type":"tool_use","id":"toolu_01Ab","name":"mcp__sc__price","input":{}}]},"session_id":"6c1f"}"#;
	const TOOL_RESULT: &str = r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_01Ab","type":"tool_result","content":[{"type":"text","text":"GetPriceResponse { price: 97412.5 }"}],"is_error":false}]},"session_id":"6c1f"}"#;
	const TEXT: &str = r#"{"type":"assistant","message":{"id":"msg_02","role":"assistant","content":[{"type":"text","text":"The LSP prices BTC at **$97,412**."}]},"session_id":"6c1f"}"#;
	const RATE: &str = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed"},"session_id":"6c1f"}"#;
	const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"duration_ms":5210,"num_turns":2,"result":"The LSP prices BTC at **$97,412**.","session_id":"6c1f","total_cost_usd":0.021,"permission_denials":[]}"#;

	#[test]
	fn stream_events_become_agent_events() {
		let events: Vec<AgentEvent> = [INIT, TOOL_USE, TOOL_RESULT, TEXT, RATE, RESULT].iter().flat_map(|l| parse_line(l)).collect();
		assert_eq!(
			events,
			[
				AgentEvent::ToolUse { id: "toolu_01Ab".into(), name: "mcp__sc__price".into() },
				AgentEvent::ToolResult { id: "toolu_01Ab".into(), text: "GetPriceResponse { price: 97412.5 }".into(), is_error: false },
				AgentEvent::Text("The LSP prices BTC at **$97,412**.".into()),
				AgentEvent::Done { error: None },
			]
		);
		let plain = r#"{"type":"user","message":{"role":"user","content":[{"tool_use_id":"toolu_02","type":"tool_result","content":"This token can't use payments.","is_error":true}]}}"#;
		assert_eq!(parse_line(plain), [AgentEvent::ToolResult { id: "toolu_02".into(), text: "This token can't use payments.".into(), is_error: true }]);
	}

	#[test]
	fn garbage_and_unknown_lines_are_ignored() {
		for line in ["", "not json", "[1,2]", r#"{"type":"stream_event"}"#, r#"{"type":"assistant","message":{"content":"plain"}}"#, r#"{"type":"assistant","message":{"content":[{"type":"text"}]}}"#] {
			assert!(parse_line(line).is_empty(), "{line}");
		}
	}

	#[test]
	fn an_error_result_ends_with_its_text() {
		let failed = r#"{"type":"result","subtype":"success","is_error":true,"result":"Invalid API key · Please run /login"}"#;
		assert_eq!(parse_line(failed), [AgentEvent::Done { error: Some("Invalid API key · Please run /login".into()) }]);
		let turns = r#"{"type":"result","subtype":"error_max_turns","is_error":false}"#;
		assert_eq!(parse_line(turns), [AgentEvent::Done { error: Some("Claude Code stopped: error_max_turns".into()) }]);
	}

	#[cfg(unix)]
	mod session {
		use super::super::*;
		use crate::mcp::Runner;
		use std::os::unix::fs::PermissionsExt;
		use std::path::PathBuf;
		use std::sync::Arc;

		/// A shell script that stands in for claude: it waits for a question, then prints canned lines.
		fn fake_claude(dir: &Path, body: &str) -> PathBuf {
			let path = dir.join("claude");
			crate::setup::write_script(&path, body);
			path
		}

		/// A fresh folder for the fake claude; the test removes it.
		fn scratch() -> PathBuf {
			let dir = std::env::temp_dir().join(format!("sc-agent-test-{}", random_hex(8)));
			std::fs::create_dir(&dir).unwrap();
			dir
		}

		fn no_tools() -> Runner {
			Arc::new(|_, _| Box::pin(async { Err("not used".to_string()) }))
		}

		async fn until_done(events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
			let mut seen = Vec::new();
			loop {
				let event = tokio::time::timeout(std::time::Duration::from_secs(10), events.recv()).await.expect("no event in 10 s").expect("channel closed");
				let done = matches!(event, AgentEvent::Done { .. });
				seen.push(event);
				if done {
					return seen;
				}
			}
		}

		#[tokio::test]
		async fn a_fake_claude_session_streams_a_tool_call_and_an_answer() {
			let bin = scratch();
			let script = format!(
				"read question\nprintf '%s\\n' '{}' '{}' '{}' '{}' '{}'\nwhile read more; do :; done",
				super::INIT,
				super::TOOL_USE,
				super::TOOL_RESULT,
				super::TEXT,
				super::RESULT
			);
			let claude = fake_claude(&bin, &script);
			let work = bin.join("work");
			let (session, mut events) = Session::start(&claude, &work, no_tools(), vec!["node:read".into()], "night-shift", &Asked::default()).await.unwrap();
			let config = session.config.clone();
			assert_eq!(config.parent(), Some(work.canonicalize().unwrap().as_path()));
			assert_eq!(std::fs::metadata(&config).unwrap().permissions().mode() & 0o777, 0o600);
			assert_eq!(std::fs::metadata(&work).unwrap().permissions().mode() & 0o777, 0o700);
			session.ask("What price does the LSP use?");
			let seen = until_done(&mut events).await;
			assert!(matches!(&seen[0], AgentEvent::ToolUse { name, .. } if name == "mcp__sc__price"));
			assert!(matches!(&seen[1], AgentEvent::ToolResult { is_error: false, .. }));
			assert!(matches!(&seen[2], AgentEvent::Text(t) if t.contains("$97,412")));
			assert_eq!(seen[3], AgentEvent::Done { error: None });
			assert_eq!(seen.len(), 4);
			assert!(!session.exited());
			drop(session);
			assert!(!config.exists(), "the secret goes with the session, even with no runtime turn left");
			assert!(work.exists());
			std::fs::remove_dir_all(bin).unwrap();
		}

		#[tokio::test]
		async fn a_fake_claude_that_dies_reports_its_error() {
			let bin = scratch();
			let claude = fake_claude(&bin, "read question\necho 'Error: Claude Code is not logged in. Run claude to sign in.' >&2\nexit 1");
			let (session, mut events) = Session::start(&claude, &bin.join("work"), no_tools(), vec![], "ops", &Asked::default()).await.unwrap();
			session.ask("hi");
			let seen = until_done(&mut events).await;
			match &seen[..] {
				[AgentEvent::Done { error: Some(e) }] => assert!(e.contains("not logged in"), "{e}"),
				other => panic!("{other:?}"),
			}
			assert!(session.exited());
			std::fs::remove_dir_all(bin).unwrap();
		}

		#[tokio::test]
		async fn secret_files_left_by_a_crash_are_cleared() {
			let bin = scratch();
			let work = bin.join("work");
			std::fs::create_dir(&work).unwrap();
			let stale = work.join("mcp-0123456789abcdef.json");
			let fresh = work.join("mcp-fedcba9876543210.json");
			let other = work.join("notes.json");
			for f in [&stale, &fresh, &other] {
				std::fs::write(f, "{}").unwrap();
			}
			let two_days_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 86_400);
			std::fs::File::options().write(true).open(&stale).unwrap().set_modified(two_days_ago).unwrap();
			std::fs::File::options().write(true).open(&other).unwrap().set_modified(two_days_ago).unwrap();
			let claude = fake_claude(&bin, "while read line; do :; done");
			let (session, _events) = Session::start(&claude, &work, no_tools(), vec![], "ops", &Asked::default()).await.unwrap();
			assert!(!stale.exists(), "a day-old secret file is from a GUI that quit without cleaning up");
			assert!(fresh.exists(), "a recent one may belong to another open GUI");
			assert!(other.exists(), "only our own files are touched");
			drop(session);
			std::fs::remove_dir_all(bin).unwrap();
		}

		/// Spawns the real claude against a fake price tool; run by hand: it signs in with your login and costs a few cents.
		#[tokio::test]
		#[ignore]
		async fn real_claude_answers_with_an_mcp_tool() {
			let claude = crate::setup::find_cli("claude").expect("claude is not installed");
			let runner: Runner = Arc::new(|tool, _| Box::pin(async move { if tool.name == "price" { Ok(crate::tool_views::price_view(12_345.67)) } else { Err("unexpected".into()) } }));
			let (session, mut events) = Session::start(&claude, &work_dir().unwrap(), runner, vec!["node:read".into()], "night-shift", &Asked::default()).await.unwrap();
			session.ask("What BTC price does the LSP use right now? Use the price tool.");
			let seen = until_done(&mut events).await;
			eprintln!("{seen:#?}");
			assert!(seen.iter().any(|e| matches!(e, AgentEvent::ToolUse { name, .. } if name == "mcp__sc__price")));
			assert!(seen.iter().any(|e| matches!(e, AgentEvent::Text(t) if t.contains("12,345") || t.contains("12345"))));
			assert_eq!(seen.last(), Some(&AgentEvent::Done { error: None }));
			session.ask("And what can't this token see? One short sentence.");
			let seen = until_done(&mut events).await;
			eprintln!("{seen:#?}");
			assert!(seen.iter().any(|e| matches!(e, AgentEvent::Text(t) if t.contains("payments"))), "the second turn sees the system prompt");
			drop(session);
			// Claude Code keeps a folder per working folder, named after its path with every other character made '-'.
			let name: String = work_dir().unwrap().canonicalize().unwrap().to_string_lossy().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
			let project = dirs::home_dir().unwrap().join(".claude/projects").join(name);
			let saved = std::fs::read_dir(&project).map(|d| d.flatten().filter(|e| e.path().extension().is_some_and(|x| x == "jsonl")).count()).unwrap_or(0);
			assert_eq!(saved, 0, "no transcript is saved in {project:?}");
		}
	}
}
