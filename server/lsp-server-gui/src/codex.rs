//! Runs the installed Codex CLI's app-server for the assistant, in its own home, locked down to the GUI's read-only tools.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;

use dioxus::prelude::{ReadableExt, Signal, WritableExt};

use crate::agent::{AgentEvent, Backend};
use crate::assistant::{Chat, Codex, CodexSignIn};
use crate::mcp::{McpServer, Runner};
use crate::models::{Asked, CliModel};

/// How long one request to the app-server may take.
const REQUEST_LIMIT: Duration = Duration::from_secs(30);
const STOPPED: &str = "Codex stopped.";
const NOT_ALLOWED: &str = "Not allowed here.";

type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

/// A JSON-RPC connection to `codex app-server`, one message per line; clones share it.
#[derive(Clone)]
pub struct Rpc {
	out: mpsc::UnboundedSender<String>,
	pending: Pending,
	next: Arc<AtomicU64>,
	notes: broadcast::Sender<Value>,
	closed: Arc<AtomicBool>,
}

/// The reply to a request from the app-server: approvals are declined and anything else is refused.
pub fn decline_reply(req: &Value) -> Value {
	let id = req.get("id").cloned().unwrap_or(Value::Null);
	match req.get("method").and_then(Value::as_str).unwrap_or("") {
		"item/commandExecution/requestApproval" | "item/fileChange/requestApproval" => json!({"id": id, "result": {"decision": "decline"}}),
		"execCommandApproval" | "applyPatchApproval" => json!({"id": id, "result": {"decision": {"denied": {"rejection": NOT_ALLOWED}}}}),
		_ => json!({"id": id, "error": {"code": -32601, "message": NOT_ALLOWED}}),
	}
}

impl Rpc {
	/// Speaks to an app-server over its output and input; requests it makes are declined and announced as `gui/declined`.
	pub fn over<R, W>(read: R, mut write: W) -> Rpc
	where
		R: AsyncRead + Unpin + Send + 'static,
		W: AsyncWrite + Unpin + Send + 'static,
	{
		let (out, mut lines) = mpsc::unbounded_channel::<String>();
		tokio::spawn(async move {
			// An empty line is `close`: the app-server sees its input end.
			while let Some(line) = lines.recv().await.filter(|l| !l.is_empty()) {
				if write.write_all(format!("{line}\n").as_bytes()).await.is_err() || write.flush().await.is_err() {
					break;
				}
			}
			let _ = write.shutdown().await;
		});
		let rpc = Rpc { out, pending: Pending::default(), next: Arc::new(AtomicU64::new(0)), notes: broadcast::channel(NOTES).0, closed: Arc::new(AtomicBool::new(false)) };
		let (out, pending, notes, closed) = (rpc.out.clone(), rpc.pending.clone(), rpc.notes.clone(), rpc.closed.clone());
		tokio::spawn(async move {
			let mut lines = BufReader::new(read).lines();
			while let Ok(Some(line)) = lines.next_line().await {
				let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
				match (msg.get("id"), msg.get("method").and_then(Value::as_str)) {
					(Some(_), Some(method)) => {
						let _ = out.send(decline_reply(&msg).to_string());
						let thread = msg.pointer("/params/threadId").cloned().unwrap_or(Value::Null);
						let _ = notes.send(json!({"method": "gui/declined", "params": {"request": method, "threadId": thread}}));
					},
					(Some(id), None) => {
						let waiting = id.as_u64().and_then(|id| pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id));
						if let Some(waiting) = waiting {
							let result = match msg.get("error") {
								Some(e) => Err(e.get("message").and_then(Value::as_str).unwrap_or("Codex refused the request.").to_string()),
								None => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
							};
							let _ = waiting.send(result);
						}
					},
					(None, Some(_)) => {
						let _ = notes.send(msg);
					},
					(None, None) => {},
				}
			}
			// Closed first, so a request added after the clear sees it; `gui/closed` ends every wait on a note.
			closed.store(true, Ordering::SeqCst);
			pending.lock().unwrap_or_else(PoisonError::into_inner).clear();
			let _ = notes.send(json!({"method": "gui/closed"}));
		});
		rpc
	}

	/// Sends a request and waits for its reply; an error reply or a stopped app-server is an error.
	pub async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
		let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
		let (tx, rx) = oneshot::channel();
		self.pending.lock().unwrap_or_else(PoisonError::into_inner).insert(id, tx);
		if self.closed() || self.out.send(json!({"method": method, "id": id, "params": params}).to_string()).is_err() {
			self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
			return Err(STOPPED.into());
		}
		match tokio::time::timeout(REQUEST_LIMIT, rx).await {
			Ok(Ok(result)) => result,
			Ok(Err(_)) => Err(STOPPED.into()),
			Err(_) => {
				self.pending.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
				Err(format!("Codex didn't answer {method} in time."))
			},
		}
	}

	/// Sends a notification, which gets no reply.
	pub fn notify(&self, method: &str) {
		let _ = self.out.send(json!({"method": method}).to_string());
	}

	/// Ends the app-server's input, which makes it exit; later requests fail.
	pub fn close(&self) {
		let _ = self.out.send(String::new());
	}

	/// Every notification from now on, including `gui/declined`, and `gui/closed` once the app-server's output ends.
	pub fn subscribe(&self) -> broadcast::Receiver<Value> {
		self.notes.subscribe()
	}

	/// True once the app-server's output has ended.
	pub fn closed(&self) -> bool {
		self.closed.load(Ordering::SeqCst)
	}
}

/// Codex features that give the model a tool or act on their own; all off, in the config file and in each thread.
pub const FEATURES_OFF: [&str; 33] = [
	"apps", "auth_elicitation", "browser_use", "browser_use_external", "browser_use_full_cdp_access", "computer_use", "daemon_auto_start",
	"goals", "hooks", "image_generation", "in_app_browser", "in_app_chat", "in_app_local_automation", "memories", "mentions_v2", "multi_agent", "multi_agent_v2", "plugins",
	"plugin_sharing", "realtime_conversation", "remote_plugin", "shell_snapshot", "shell_tool", "skill_mcp_dependency_install", "skill_search", "sleep_tool",
	"tool_call_mcp_elicitation", "tool_suggest", "unified_exec", "unified_exec_tty", "view_image", "workspace_dependencies", "worktrees",
];

/// Codex features the assistant needs: current models reach every tool, the GUI's included, through scripts, which run in the code-mode host with no network or shell, and can learn of the user's files only whether one exists; stopping an answer must also end its script.
pub const FEATURES_ON: [&str; 2] = ["code_mode_host", "code_mode_interrupt"];

/// Every feature the GUI sets, and what it sets it to.
fn features() -> impl Iterator<Item = (&'static str, bool)> {
	FEATURES_ON.iter().map(|f| (*f, true)).chain(FEATURES_OFF.iter().map(|f| (*f, false)))
}

/// The `config.toml` the GUI writes into its Codex home before every start.
pub fn config() -> String {
	let mut text = String::from(
		"model_provider = \"openai\"\ncli_auth_credentials_store = \"auto\"\nforced_login_method = \"chatgpt\"\napproval_policy = \"on-request\"\ndefault_permissions = \"sc\"\nweb_search = \"disabled\"\ncheck_for_update_on_startup = false\nproject_doc_max_bytes = 0\n\n[history]\npersistence = \"none\"\n\n[analytics]\nenabled = false\n\n[features]\n",
	);
	for (name, on) in features() {
		text.push_str(&format!("{name} = {on}\n"));
	}
	text.push_str("\n[permissions.sc.filesystem]\n\":minimal\" = \"read\"\n\n[agents]\nenabled = false\n");
	text
}

/// The GUI's own Codex home, so the terminal's `~/.codex` is never loaded or changed.
pub fn home() -> Option<PathBuf> {
	dirs::config_dir().map(|dir| dir.join("lsp-server-gui").join("codex"))
}

/// Makes the home private and writes the config, every time, so an edited one never runs.
pub fn prepare_home(home: &Path) -> std::io::Result<()> {
	crate::agent::create_private_dir(home)?;
	#[cfg(unix)]
	std::fs::set_permissions(home, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
	let path = home.join("config.toml");
	let mut options = std::fs::OpenOptions::new();
	options.write(true).create(true).truncate(true);
	#[cfg(unix)]
	std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
	std::io::Write::write_all(&mut options.open(&path)?, config().as_bytes())?;
	#[cfg(unix)]
	std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
	Ok(())
}

/// Deletes everything Codex wrote except its sign-in, which it seals in `secrets` on Windows, and the config; links are removed, never followed.
pub fn wipe(home: &Path) {
	let Ok(entries) = std::fs::read_dir(home) else { return };
	for entry in entries.flatten() {
		if matches!(entry.file_name().to_str(), Some("auth.json" | "secrets" | "config.toml")) {
			continue;
		}
		let path = entry.path();
		let _ = match std::fs::symlink_metadata(&path) {
			Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
			_ => std::fs::remove_file(&path),
		};
	}
}

/// Clears what a GUI that quit mid-chat left behind.
pub fn wipe_on_start() {
	if let Some(home) = home().filter(|h| h.is_dir()) {
		wipe(&home);
	}
}

/// Whether a `codex --version` number is older than the one this app was tested with; one it can't read isn't.
pub fn too_old(version: &str) -> bool {
	let numbers = |v: &str| -> Option<(u64, u64, u64)> {
		let mut parts = v.split('-').next()?.split('.').map(|p| p.parse::<u64>().ok());
		Some((parts.next()??, parts.next()??, parts.next()??))
	};
	match (numbers(version), numbers(crate::assistant::MIN_CODEX)) {
		(Some(have), Some(need)) => have < need,
		_ => false,
	}
}

/// The ChatGPT plan's name, for plans people buy; others show none.
fn plan_name(plan: &str) -> Option<&'static str> {
	Some(match plan {
		"free" => "Free",
		"go" => "Go",
		"plus" => "Plus",
		"pro" => "Pro",
		"prolite" => "Pro Lite",
		"team" => "Team",
		"business" => "Business",
		"enterprise" => "Enterprise",
		"edu" => "Edu",
		_ => return None,
	})
}

/// Codex's sign-in from `account/read`: only its kind and plan are kept, never the email.
pub fn parse_account(result: &Value) -> Codex {
	match result.get("account") {
		Some(Value::Null) => Codex::SignedOut,
		Some(account @ Value::Object(_)) => Codex::SignedIn(match account.get("type").and_then(Value::as_str) {
			Some("chatgpt") => CodexSignIn::ChatGpt(account.get("planType").and_then(Value::as_str).and_then(plan_name)),
			Some("apiKey") => CodexSignIn::ApiKey,
			_ => CodexSignIn::Other,
		}),
		_ => Codex::Unchecked,
	}
}

/// How long reading Codex's sign-in may take, start-up included.
const ACCOUNT_LIMIT: Duration = Duration::from_secs(10);

/// Whether this computer's Codex can answer: installed, new enough, and signed in; with the app-server that said so, for the caller to let go.
pub async fn status(cli: Option<PathBuf>, work: Option<PathBuf>) -> (Codex, Option<Rc<AppServer>>) {
	if cli.is_none() {
		return (Codex::NotInstalled, None);
	}
	if let Some(version) = crate::setup::codex_version(cli, work).await.filter(|v| too_old(v)) {
		return (Codex::TooOld(version), None);
	}
	let read = async {
		let server = shared().await?;
		let account = server.rpc.request("account/read", json!({})).await?;
		Ok::<_, String>((parse_account(&account), Some(server)))
	};
	tokio::time::timeout(ACCOUNT_LIMIT, read).await.ok().and_then(Result::ok).unwrap_or((Codex::Unchecked, None))
}

/// Only an https page is handed to the browser.
pub fn openable(url: &str) -> bool {
	url.starts_with("https://") && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Opens a page in the system browser: the desktop window hands any web address it is sent to over to the browser.
fn open_in_browser(url: &str) {
	if openable(url) {
		let target = serde_json::to_string(url).unwrap_or_default();
		let _ = dioxus::document::eval(&format!("window.location.href = {target};"));
	}
}

/// Waits for Codex to say how sign-in `login` ended: Ok when signed in, else Codex's reason.
pub async fn wait_login(notes: &mut broadcast::Receiver<Value>, login: &str) -> Result<(), String> {
	loop {
		match notes.recv().await {
			Ok(note) if note["method"] == "account/login/completed" && note["params"]["loginId"] == login => {
				if note["params"]["success"] == true {
					return Ok(());
				}
				return Err(note["params"]["error"].as_str().unwrap_or("Sign-in didn't finish.").to_string());
			},
			Ok(note) if note["method"] == "gui/closed" => return Err(STOPPED.into()),
			Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {},
			Err(broadcast::error::RecvError::Closed) => return Err(STOPPED.into()),
		}
	}
}

/// How long a sign-in may wait for the browser; Codex gives up sooner on its own.
const LOGIN_LIMIT: Duration = Duration::from_secs(15 * 60);
/// How long the system gets to bring the window forward before its icon asks for attention.
const FOCUS_WAIT: Duration = Duration::from_millis(500);

/// Codex's sign-in after a button, or Unchecked if it can't be read.
async fn reread(server: &AppServer) -> Codex {
	server.rpc.request("account/read", json!({})).await.map_or(Codex::Unchecked, |r| parse_account(&r))
}

/// How long Codex gets to list its models.
const MODELS_LIMIT: Duration = Duration::from_secs(10);

/// The models this sign-in can use, as Codex lists them; none if it can't say.
pub async fn models(rpc: &Rpc) -> Vec<CliModel> {
	match tokio::time::timeout(MODELS_LIMIT, rpc.request("model/list", json!({}))).await {
		Ok(Ok(result)) => crate::models::parse_codex_models(&result),
		_ => Vec::new(),
	}
}

/// Lists Codex's models for the second dropdown; a list it can't give leaves the last one.
pub async fn load_models(mut chat: Signal<Chat>, server: &AppServer) {
	let models = models(&server.rpc).await;
	if !models.is_empty() && matches!(chat.peek().codex, Codex::SignedIn(_)) {
		chat.write().codex_models = models;
	}
}

fn finish(mut chat: Signal<Chat>, codex: Codex, note: Option<String>) {
	chat.write().end_codex(codex, note);
}

/// Whether a sign-in that ended brings the window back: only one that worked, so a timeout or a cancel never takes the focus.
fn comes_back(ended: &Result<Result<(), String>, tokio::time::error::Elapsed>, cancelled: bool) -> bool {
	!cancelled && matches!(ended, Ok(Ok(())))
}

/// Raises this window over the browser; where the system won't allow that, its Dock or taskbar icon asks for attention.
async fn bring_to_front() {
	use dioxus::desktop::{tao::window::UserAttentionType, DesktopContext};
	let Some(window) = dioxus::core::try_consume_context::<DesktopContext>() else { return };
	window.set_minimized(false);
	window.set_focus();
	tokio::time::sleep(FOCUS_WAIT).await;
	// macOS ignores the request when the app is already in front.
	if cfg!(target_os = "macos") || !window.is_focused() {
		window.request_user_attention(Some(UserAttentionType::Informational));
	}
}

/// Starts Codex's own ChatGPT sign-in: the page opens in the browser and the row follows it to the end.
pub fn sign_in(mut chat: Signal<Chat>) {
	if !chat.write().begin_codex() {
		return;
	}
	// Not scope-bound: the panel may close while the browser is open.
	dioxus::core::spawn_forever(async move {
		let server = match shared().await {
			Ok(server) => server,
			Err(e) => return finish(chat, Codex::SignedOut, Some(format!("Couldn't start the sign-in: {e}"))),
		};
		let mut notes = server.rpc.subscribe();
		let started = server.rpc.request("account/login/start", json!({"type": "chatgpt"})).await;
		let page = started.as_ref().ok().and_then(|r| Some((r["authUrl"].as_str()?.to_string(), r["loginId"].as_str()?.to_string())));
		let Some((url, login)) = page else {
			let why = started.err().unwrap_or_else(|| "Codex didn't give a sign-in page.".into());
			let now = reread(&server).await;
			return finish(chat, now, Some(format!("Couldn't start the sign-in: {why}")));
		};
		chat.write().codex = Codex::SigningIn { url: url.clone(), login: login.clone() };
		open_in_browser(&url);
		let ended = tokio::time::timeout(LOGIN_LIMIT, wait_login(&mut notes, &login)).await;
		let cancelled = !matches!(&chat.peek().codex, Codex::SigningIn { login: l, .. } if *l == login);
		let back = comes_back(&ended, cancelled);
		let note = match ended {
			Ok(Ok(())) => None,
			_ if cancelled => None,
			Ok(Err(e)) => Some(format!("Sign-in didn't finish: {e}")),
			Err(_) => {
				let _ = server.rpc.request("account/login/cancel", json!({"loginId": login})).await;
				Some("Sign-in took too long, so it was stopped.".into())
			},
		};
		let now = reread(&server).await;
		finish(chat, now, note);
		if back {
			bring_to_front().await;
		}
		load_models(chat, &server).await;
	});
}

/// Stops a sign-in waiting in the browser; the row reads Checking until Codex confirms.
pub fn cancel_sign_in(mut chat: Signal<Chat>) {
	let Codex::SigningIn { login, .. } = chat.peek().codex.clone() else { return };
	// The sign-in's own task sees this and ends the sign-in.
	chat.write().codex = Codex::Checking;
	dioxus::core::spawn_forever(async move {
		if let Ok(server) = shared().await {
			let _ = server.rpc.request("account/login/cancel", json!({"loginId": login})).await;
		}
	});
}

/// Signs this app's Codex out; Codex in the terminal keeps its own sign-in.
pub fn sign_out(mut chat: Signal<Chat>) {
	if !chat.write().begin_codex() {
		return;
	}
	chat.write().codex = Codex::Checking;
	dioxus::core::spawn_forever(async move {
		let server = match shared().await {
			Ok(server) => server,
			Err(e) => return finish(chat, Codex::Unchecked, Some(format!("Couldn't sign out: {e}"))),
		};
		let note = server.rpc.request("account/logout", json!({})).await.err().map(|e| format!("Couldn't sign out: {e}"));
		let now = reread(&server).await;
		finish(chat, now, note);
	});
}

/// How many notes a subscriber can fall behind by before it misses some.
const NOTES: usize = 16_384;
pub const MISSED: &str = "Codex sent more than this app could follow, so the answer was stopped.";
pub const FORBIDDEN: &str = "Codex tried to use a tool this app doesn't allow, so the answer was stopped.";
const NOT_LOCKED_DOWN: &str = "This version of Codex doesn't keep to the assistant's limits, so it wasn't started. Update Codex or choose another model.";
const SIGNED_OUT: &str = "Codex is not signed in.";

/// A conversation for one chat: in-memory only, no writes and no reads of the user's files, every tool feature off, the GUI's tools over MCP with the secret in a header, and the model and effort that were chosen.
pub fn thread_params(work: &Path, port: u16, secret: &str, prompt: &str, asked: &Asked) -> Value {
	let features: serde_json::Map<String, Value> = features().map(|(name, on)| (name.to_string(), Value::Bool(on))).collect();
	let sc = json!({"url": format!("http://127.0.0.1:{port}/mcp"), "http_headers": {"Authorization": format!("Bearer {secret}")}, "default_tools_approval_mode": "approve", "startup_timeout_sec": 10});
	let mut params = json!({
		"cwd": work,
		"ephemeral": true,
		"approvalPolicy": "on-request",
		"developerInstructions": prompt,
		"config": {"mcp_servers": {"sc": sc}, "features": features, "agents": {"enabled": false}, "default_permissions": "sc", "permissions": {"sc": {"filesystem": {":minimal": "read"}}}, "web_search": "disabled", "history": {"persistence": "none"}},
	});
	if let Some(model) = &asked.model {
		params["model"] = json!(model);
	}
	if let Some(effort) = asked.effort {
		params["config"]["model_reasoning_effort"] = json!(effort);
	}
	params
}

/// Whether Codex runs this conversation under the GUI's own file rules; without them a script could test what is in any file.
fn locked_down(started: &Value) -> bool {
	started.pointer("/activePermissionProfile/id").is_some_and(|id| id == "sc")
}

/// The assistant's rules, and how Codex's scripts reach its tools.
fn instructions(token_name: &str, perms: &[String]) -> String {
	format!(
		"{}\nIf you run scripts with exec, call these tools there as tools.mcp__sc__NAME(args), such as tools.mcp__sc__node_info({{}}), and end every script before you answer. \
		Never call any other tool, such as apply_patch or the MCP resource tools: this app stops your answer if you do.",
		crate::tools::system_prompt(token_name, perms),
	)
}

/// One question to the conversation.
pub fn turn_params(thread: &str, text: &str) -> Value {
	json!({"threadId": thread, "input": [{"type": "text", "text": text, "text_elements": []}]})
}

/// What a note from the app-server means for the answer being built.
#[derive(Debug, PartialEq)]
pub enum Note {
	Events(Vec<AgentEvent>),
	/// The turn must end now, with this said.
	Stop(String),
	Ignore,
}

fn has_401(v: &Value) -> bool {
	match v {
		Value::Object(map) => map.iter().any(|(k, v)| (k == "httpStatusCode" && v == 401) || has_401(v)),
		Value::Array(items) => items.iter().any(has_401),
		_ => false,
	}
}

/// Reads one note for `thread`: messages and the GUI's own tool calls become events, and anything else Codex starts stops the turn.
pub fn to_events(note: &Value, thread: &str) -> Note {
	let params = &note["params"];
	let method = note["method"].as_str().unwrap_or("");
	if method == "gui/declined" {
		return if params["threadId"].is_null() || params["threadId"] == thread { Note::Stop(FORBIDDEN.into()) } else { Note::Ignore };
	}
	if params["threadId"] != thread {
		return Note::Ignore;
	}
	match method {
		"item/started" | "item/completed" => {
			let item = &params["item"];
			let kind = item["type"].as_str().unwrap_or("");
			// A script's calls arrive as items of their own, and Codex's resource reads name our server too, so the tool must be one of ours.
			let ours = kind == "mcpToolCall" && item["server"] == "sc" && crate::tools::TOOLS.iter().any(|t| item["tool"] == t.name);
			if !ours && !matches!(kind, "userMessage" | "agentMessage" | "reasoning" | "contextCompaction") {
				return Note::Stop(FORBIDDEN.into());
			}
			let id = item["id"].as_str().unwrap_or("").to_string();
			match (method, kind) {
				("item/completed", "agentMessage") => match item["text"].as_str() {
					Some(text) if !text.trim().is_empty() => Note::Events(vec![AgentEvent::Text(text.to_string())]),
					_ => Note::Ignore,
				},
				("item/started", "mcpToolCall") => Note::Events(vec![AgentEvent::ToolUse { id, name: format!("mcp__sc__{}", item["tool"].as_str().unwrap_or("")) }]),
				("item/completed", "mcpToolCall") => {
					let error = item["error"]["message"].as_str();
					let content = || item["result"]["content"].as_array().map(|parts| parts.iter().filter_map(|p| p["text"].as_str()).collect::<Vec<_>>().join("\n")).unwrap_or_default();
					let text = error.map_or_else(content, str::to_string);
					Note::Events(vec![AgentEvent::ToolResult { id, text, is_error: error.is_some() || item["status"] == "failed" }])
				},
				_ => Note::Ignore,
			}
		},
		"error" if has_401(&params["error"]) => Note::Stop(format!("{} (401).", SIGNED_OUT.trim_end_matches('.'))),
		"turn/completed" => {
			let turn = &params["turn"];
			let error = match turn["status"].as_str() {
				Some("completed") => None,
				Some("interrupted") => Some("Codex stopped the answer.".to_string()),
				_ => Some(turn["error"]["message"].as_str().unwrap_or("Codex couldn't answer.").to_string()),
			};
			Note::Events(vec![AgentEvent::Done { error }])
		},
		_ => Note::Ignore,
	}
}

/// A Codex conversation for one chat; dropping it stops the GUI's tool server and lets go of the app-server.
pub struct CodexSession {
	questions: mpsc::UnboundedSender<String>,
	rpc: Rpc,
	ended: Arc<AtomicBool>,
	_tools: McpServer,
	_server: Rc<AppServer>,
}

impl CodexSession {
	/// Starts a locked-down conversation on `server`, with an MCP server serving the tools `perms` allow.
	pub async fn start(server: Rc<AppServer>, work: &Path, run: Runner, perms: Vec<String>, token_name: &str, asked: &Asked) -> Result<(CodexSession, mpsc::UnboundedReceiver<AgentEvent>), String> {
		let rpc = server.rpc.clone();
		let fail = |e: String| format!("Couldn't start Codex: {e}");
		let account = rpc.request("account/read", json!({})).await.map_err(fail)?;
		if parse_account(&account) == Codex::SignedOut {
			return Err(SIGNED_OUT.into());
		}
		let secret = crate::agent::random_hex(32);
		let tools = McpServer::start(run, perms.clone(), secret.clone()).await.map_err(|e| fail(e.to_string()))?;
		let prompt = instructions(token_name, &perms);
		// Subscribed before the thread starts, so no note is missed.
		let notes = rpc.subscribe();
		let started = rpc.request("thread/start", thread_params(work, tools.port, &secret, &prompt, asked)).await.map_err(fail)?;
		if !locked_down(&started) {
			return Err(NOT_LOCKED_DOWN.into());
		}
		let thread = started.pointer("/thread/id").and_then(Value::as_str).ok_or_else(|| fail("it gave no conversation id".into()))?.to_string();
		let (questions, asked) = mpsc::unbounded_channel();
		let (events_tx, events) = mpsc::unbounded_channel();
		let ended = Arc::new(AtomicBool::new(false));
		tokio::spawn(drive(rpc.clone(), thread, notes, asked, events_tx, ended.clone()));
		Ok((CodexSession { questions, rpc, ended, _tools: tools, _server: server }, events))
	}
}

impl Backend for CodexSession {
	fn ask(&self, text: &str) {
		let _ = self.questions.send(text.to_string());
	}

	/// True once the app-server or the conversation has ended.
	fn exited(&self) -> bool {
		self.rpc.closed() || self.ended.load(Ordering::SeqCst)
	}
}

/// Runs the conversation: each question is a turn, its notes become events, and a turn that reaches for anything else is interrupted.
async fn drive(rpc: Rpc, thread: String, mut notes: broadcast::Receiver<Value>, mut asked: mpsc::UnboundedReceiver<String>, events: mpsc::UnboundedSender<AgentEvent>, ended: Arc<AtomicBool>) {
	let interrupt = |turn: String| rpc.request("turn/interrupt", json!({"threadId": thread, "turnId": turn}));
	let mut turn: Option<String> = None;
	loop {
		tokio::select! {
			question = asked.recv() => {
				let Some(text) = question else { break };
				match rpc.request("turn/start", turn_params(&thread, &text)).await {
					Ok(started) => turn = Some(started.pointer("/turn/id").and_then(Value::as_str).unwrap_or_default().to_string()),
					Err(e) => {
						let _ = events.send(AgentEvent::Done { error: Some(e) });
					},
				}
			},
			note = notes.recv() => {
				let note = match note {
					Ok(note) => note,
					// A skipped note may have been a tool starting, so the answer can't be trusted.
					Err(broadcast::error::RecvError::Lagged(_)) => json!({"method": "gui/missed"}),
					Err(broadcast::error::RecvError::Closed) => break,
				};
				if note["method"] == "gui/closed" {
					break;
				}
				let Some(current) = turn.clone() else { continue };
				if note["method"] == "gui/missed" {
					let _ = interrupt(current).await;
					turn = None;
					let _ = events.send(AgentEvent::Done { error: Some(MISSED.into()) });
					continue;
				}
				let of_turn = note["params"]["turnId"].as_str().or(note["params"]["turn"]["id"].as_str());
				if of_turn.is_some_and(|t| t != current) {
					continue;
				}
				match to_events(&note, &thread) {
					Note::Ignore => {},
					Note::Stop(why) => {
						let _ = interrupt(current).await;
						turn = None;
						let _ = events.send(AgentEvent::Done { error: Some(why) });
					},
					Note::Events(list) => {
						for event in list {
							if matches!(event, AgentEvent::Done { .. }) {
								turn = None;
							}
							let _ = events.send(event);
						}
					},
				}
			},
		}
	}
	// The chat let go mid-answer: the app-server may live on for a sign-in, so its turn is stopped too.
	if let Some(current) = turn {
		let _ = interrupt(current).await;
	}
	ended.store(true, Ordering::SeqCst);
}

/// How long the app-server gets to start, and to exit once its input ends.
const START_LIMIT: Duration = Duration::from_secs(10);
const EXIT_GRACE: Duration = Duration::from_secs(2);

thread_local! {
	/// The running app-server, while anything uses it.
	static SHARED: RefCell<Weak<AppServer>> = const { RefCell::new(Weak::new()) };
	/// One start at a time.
	static STARTING: Rc<tokio::sync::Mutex<()>> = Rc::new(tokio::sync::Mutex::new(()));
}

/// App-servers started and not yet stopped, by home; a home is wiped only when none is left. Process-wide, since stops run on any thread, and never a thread-local, since an app-server can drop while the thread's locals are torn down.
static RUNNING: Mutex<BTreeMap<PathBuf, usize>> = Mutex::new(BTreeMap::new());
/// How many stops and wipes are under way in the process; a new app-server waits until none is left, and waiting never takes one away from another waiter.
static WIPING: OnceLock<tokio::sync::watch::Sender<usize>> = OnceLock::new();

fn wiping() -> &'static tokio::sync::watch::Sender<usize> {
	WIPING.get_or_init(|| tokio::sync::watch::channel(0).0)
}

/// One stop under way; it is counted done when its task ends or is dropped unrun.
struct Wiping;

impl Wiping {
	fn start() -> Wiping {
		wiping().send_modify(|n| *n += 1);
		Wiping
	}
}

impl Drop for Wiping {
	fn drop(&mut self) {
		wiping().send_modify(|n| *n = n.saturating_sub(1));
	}
}

/// One running `codex app-server`; dropping it ends its input, stops it, and wipes its home once no other is running.
pub struct AppServer {
	pub rpc: Rpc,
	child: Option<Child>,
	home: Option<PathBuf>,
	errors: Option<JoinHandle<String>>,
}

impl AppServer {
	/// Starts `codex app-server` in `work` with its home at `home`; its only argument is fixed and everything else goes over its input.
	pub async fn start(cli: &Path, home: &Path, work: &Path) -> Result<AppServer, String> {
		let fail = |e: std::io::Error| format!("Couldn't start Codex: {e}");
		prepare_home(home).map_err(fail)?;
		crate::agent::create_private_dir(work).map_err(fail)?;
		let env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
		let mut child = Command::new(cli)
			.arg("app-server")
			.current_dir(work)
			.env_clear()
			.envs(crate::agent::cli_env(cli, env))
			.env("CODEX_HOME", home)
			.stdin(Stdio::piped())
			.stdout(Stdio::piped())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.map_err(fail)?;
		*RUNNING.lock().unwrap_or_else(PoisonError::into_inner).entry(home.to_path_buf()).or_default() += 1;
		let (stdin, stdout, stderr) = (child.stdin.take(), child.stdout.take(), child.stderr.take());
		let errors = stderr.map(|e| tokio::spawn(crate::agent::stderr_tail(e)));
		let rpc = match (stdout, stdin) {
			(Some(stdout), Some(stdin)) => Rpc::over(stdout, stdin),
			_ => Rpc::over(tokio::io::empty(), tokio::io::sink()),
		};
		let mut server = AppServer { rpc, child: Some(child), home: Some(home.to_path_buf()), errors };
		let hello = json!({"clientInfo": {"name": "lsp_server_gui", "title": "LSP Server GUI", "version": env!("CARGO_PKG_VERSION")}, "capabilities": null});
		let started = match tokio::time::timeout(START_LIMIT, server.rpc.request("initialize", hello)).await {
			Ok(result) => result.map(|_| ()),
			Err(_) => Err("it didn't answer in time".to_string()),
		};
		if let Err(e) = started {
			return Err(format!("Couldn't start Codex: {}", server.stop_for_error(e).await));
		}
		server.rpc.notify("initialized");
		Ok(server)
	}

	/// An app-server that is only a connection, for tests.
	#[cfg(test)]
	pub fn detached(rpc: Rpc) -> AppServer {
		AppServer { rpc, child: None, home: None, errors: None }
	}

	/// Stops a failed start and explains it with the end of its error output, if it said anything.
	async fn stop_for_error(&mut self, error: String) -> String {
		self.rpc.close();
		if let Some(child) = self.child.as_mut() {
			if tokio::time::timeout(EXIT_GRACE, child.wait()).await.is_err() {
				let _ = child.start_kill();
			}
		}
		let tail = match self.errors.take() {
			Some(errors) => tokio::time::timeout(EXIT_GRACE, errors).await.ok().and_then(Result::ok).unwrap_or_default(),
			None => String::new(),
		};
		if tail.is_empty() { error } else { tail }
	}
}

impl Drop for AppServer {
	fn drop(&mut self) {
		self.rpc.close();
		let (Some(mut child), Some(home)) = (self.child.take(), self.home.take()) else { return };
		// Without a runtime the child is killed as it drops, and the next start wipes the home.
		let Ok(runtime) = tokio::runtime::Handle::try_current() else {
			stopped(&home);
			return;
		};
		let pending = Wiping::start();
		let stop = async move {
			let _pending = pending;
			if tokio::time::timeout(EXIT_GRACE, child.wait()).await.is_err() {
				let _ = child.start_kill();
				let _ = tokio::time::timeout(EXIT_GRACE, child.wait()).await;
			}
			if stopped(&home) {
				let _ = tokio::task::spawn_blocking(move || wipe(&home)).await;
			}
		};
		runtime.spawn(stop);
	}
}

/// Counts one app-server in `home` as stopped; true when it was the last one there.
fn stopped(home: &Path) -> bool {
	let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
	let left = running.get(home).map_or(0, |n| n.saturating_sub(1));
	if left == 0 {
		running.remove(home);
	} else {
		running.insert(home.to_path_buf(), left);
	}
	left == 0
}

/// The running app-server, or a new one once any earlier one has stopped and its home is wiped.
async fn shared_with(cli: &Path, home: &Path, work: &Path) -> Result<Rc<AppServer>, String> {
	let live = || SHARED.with(|s| s.borrow().upgrade()).filter(|s| !s.rpc.closed());
	if let Some(server) = live() {
		return Ok(server);
	}
	let gate = STARTING.with(Rc::clone);
	let _one_at_a_time = gate.lock().await;
	if let Some(server) = live() {
		return Ok(server);
	}
	wiped().await;
	let server = Rc::new(AppServer::start(cli, home, work).await?);
	SHARED.with(|s| *s.borrow_mut() = Rc::downgrade(&server));
	Ok(server)
}

/// The app-server for this computer's Codex, started if none is running.
pub async fn shared() -> Result<Rc<AppServer>, String> {
	let cli = crate::setup::find_cli("codex").ok_or("Codex isn't installed on this computer.")?;
	let home = home().ok_or("There's no config folder on this computer for Codex.")?;
	let work = crate::agent::work_dir().ok_or("There's no cache folder on this computer to run Codex in.")?;
	shared_with(&cli, &home, &work).await
}

/// Waits for every stop and wipe under way.
async fn wiped() {
	let _ = wiping().subscribe().wait_for(|n| *n == 0).await;
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::{json, Value};
	use std::path::{Path, PathBuf};
	use std::rc::Rc;
	use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};

	/// The app-server's end of a pair of pipes: lines it was sent, and a way to write back.
	struct Peer {
		lines: tokio::io::Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>,
		out: tokio::io::WriteHalf<DuplexStream>,
	}

	impl Peer {
		async fn next(&mut self) -> Value {
			let line = tokio::time::timeout(std::time::Duration::from_secs(5), self.lines.next_line()).await.expect("a line in time").unwrap().expect("a line");
			serde_json::from_str(&line).unwrap()
		}

		async fn send(&mut self, v: Value) {
			self.out.write_all(format!("{v}\n").as_bytes()).await.unwrap();
		}
	}

	fn pair() -> (Rpc, Peer) {
		let (ours, theirs) = tokio::io::duplex(1 << 16);
		let (read, write) = tokio::io::split(ours);
		let (their_read, their_write) = tokio::io::split(theirs);
		(Rpc::over(read, write), Peer { lines: BufReader::new(their_read).lines(), out: their_write })
	}

	#[tokio::test]
	async fn requests_get_their_own_replies() {
		let (rpc, mut peer) = pair();
		let (a, b) = (rpc.clone(), rpc.clone());
		let first = tokio::spawn(async move { a.request("account/read", json!({})).await });
		let one = peer.next().await;
		let second = tokio::spawn(async move { b.request("config/read", json!({})).await });
		let two = peer.next().await;
		assert_eq!((one["method"].as_str(), two["method"].as_str()), (Some("account/read"), Some("config/read")));
		assert!(two["id"].as_u64() > one["id"].as_u64(), "ids rise");
		peer.send(json!({"id": two["id"], "result": {"which": 2}})).await;
		peer.send(json!({"id": one["id"], "result": {"which": 1}})).await;
		assert_eq!(first.await.unwrap(), Ok(json!({"which": 1})));
		assert_eq!(second.await.unwrap(), Ok(json!({"which": 2})));
	}

	#[tokio::test]
	async fn an_error_reply_is_an_error() {
		let (rpc, mut peer) = pair();
		let asked = tokio::spawn(async move { rpc.request("thread/start", json!({})).await });
		let req = peer.next().await;
		peer.send(json!({"id": req["id"], "error": {"code": -32600, "message": "boom"}})).await;
		assert_eq!(asked.await.unwrap(), Err("boom".to_string()));
	}

	#[tokio::test]
	async fn a_closed_peer_fails_pending_requests_at_once() {
		let (rpc, mut peer) = pair();
		let waiting = rpc.clone();
		let asked = tokio::spawn(async move { waiting.request("account/read", json!({})).await });
		peer.next().await;
		drop(peer);
		let result = tokio::time::timeout(std::time::Duration::from_secs(2), asked).await.expect("fails well before the request limit").unwrap();
		assert!(result.is_err());
		assert!(rpc.closed());
		assert!(rpc.request("account/read", json!({})).await.is_err(), "a closed peer fails new requests too");
	}

	#[tokio::test]
	async fn notifications_reach_every_subscriber() {
		let (rpc, mut peer) = pair();
		let (mut a, mut b) = (rpc.subscribe(), rpc.subscribe());
		peer.send(json!({"method": "turn/started", "params": {"threadId": "T1"}})).await;
		assert_eq!(a.recv().await.unwrap()["method"], "turn/started");
		assert_eq!(b.recv().await.unwrap()["params"]["threadId"], "T1");
		drop(peer);
		assert_eq!(a.recv().await.unwrap(), json!({"method": "gui/closed"}), "the end of its output is announced");
	}

	#[tokio::test]
	async fn every_server_request_is_declined() {
		let (rpc, mut peer) = pair();
		let mut notes = rpc.subscribe();
		let asks = [
			("item/commandExecution/requestApproval", json!({"result": {"decision": "decline"}})),
			("item/fileChange/requestApproval", json!({"result": {"decision": "decline"}})),
			("execCommandApproval", json!({"result": {"decision": {"denied": {"rejection": "Not allowed here."}}}})),
			("applyPatchApproval", json!({"result": {"decision": {"denied": {"rejection": "Not allowed here."}}}})),
			("item/tool/requestUserInput", json!({"error": {"code": -32601, "message": "Not allowed here."}})),
		];
		for (i, (method, reply)) in asks.iter().enumerate() {
			peer.send(json!({"id": 100 + i, "method": method, "params": {"threadId": "T1", "turnId": "U1"}})).await;
			let mut expected = reply.clone();
			expected["id"] = json!(100 + i);
			assert_eq!(peer.next().await, expected, "{method}");
			let note = notes.recv().await.unwrap();
			assert_eq!(note, json!({"method": "gui/declined", "params": {"request": method, "threadId": "T1"}}));
		}
		drop(rpc);
	}

	#[tokio::test]
	async fn closing_ends_its_input() {
		let (rpc, mut peer) = pair();
		rpc.close();
		let end = tokio::time::timeout(std::time::Duration::from_secs(2), peer.lines.next_line()).await.expect("input ends").unwrap();
		assert_eq!(end, None);
		assert!(rpc.request("account/read", json!({})).await.is_err());
	}

	/// A fresh folder for one test.
	fn scratch(name: &str) -> PathBuf {
		static N: AtomicU64 = AtomicU64::new(0);
		let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos();
		let dir = std::env::temp_dir().join(format!("sc-codex-{name}-{}-{nanos}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
		std::fs::create_dir_all(&dir).unwrap();
		dir
	}

	fn listing(dir: &Path) -> Vec<String> {
		let mut names: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
		names.sort();
		names
	}

	#[test]
	fn the_config_turns_every_tool_off() {
		let c = config();
		for name in FEATURES_OFF {
			assert!(c.contains(&format!("\n{name} = false\n")), "{name}");
		}
		for name in FEATURES_ON {
			assert!(c.contains(&format!("\n{name} = true\n")) && !FEATURES_OFF.contains(&name), "{name}");
		}
		assert!(c.ends_with("\n[agents]\nenabled = false\n"), "no other agents, in a section of its own");
		for line in ["persistence = \"none\"", "web_search = \"disabled\"", "default_permissions = \"sc\"", "\":minimal\" = \"read\"", "forced_login_method = \"chatgpt\"", "approval_policy = \"on-request\"", "cli_auth_credentials_store = \"auto\"", "check_for_update_on_startup = false"] {
			assert!(c.lines().any(|l| l == line), "{line}");
		}
		assert!(!c.contains("sandbox_mode"), "the read-only sandbox lets a script test what is in any file");
		assert!(c.contains("\n[permissions.sc.filesystem]\n\":minimal\" = \"read\"\n"));
		assert!(c.find("[features]").unwrap() < c.find("\nshell_tool = false").unwrap(), "the features are under [features]");
		assert!(c.find("[history]").unwrap() < c.find("persistence").unwrap());
	}

	#[test]
	fn wipe_keeps_only_the_sign_in_and_config() {
		let home = scratch("wipe");
		for file in ["auth.json", "config.toml", "logs_2.sqlite", "logs_2.sqlite-wal", "installation_id"] {
			std::fs::write(home.join(file), "x").unwrap();
		}
		for dir in ["skills/.system", ".tmp", "secrets"] {
			std::fs::create_dir_all(home.join(dir)).unwrap();
			std::fs::write(home.join(dir).join("a"), "x").unwrap();
		}
		#[cfg(unix)]
		let outside = scratch("wipe-outside");
		#[cfg(unix)]
		{
			std::fs::write(outside.join("keep"), "x").unwrap();
			std::os::unix::fs::symlink(&outside, home.join("link")).unwrap();
		}
		wipe(&home);
		assert_eq!(listing(&home), ["auth.json", "config.toml", "secrets"], "on Windows Codex keeps the sign-in sealed in secrets");
		assert_eq!(listing(&home.join("secrets")), ["a"]);
		#[cfg(unix)]
		{
			assert!(outside.join("keep").exists(), "a link is removed, not followed");
			let _ = std::fs::remove_dir_all(&outside);
		}
		let _ = std::fs::remove_dir_all(&home);
	}

	#[test]
	fn prepare_home_is_private_and_rewrites_the_config() {
		let base = scratch("prepare");
		let home = base.join("codex");
		std::fs::create_dir_all(&home).unwrap();
		std::fs::write(home.join("config.toml"), "approval_policy = \"never\"\n").unwrap();
		std::fs::write(home.join("auth.json"), "signed in").unwrap();
		prepare_home(&home).unwrap();
		assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), config());
		assert_eq!(std::fs::read_to_string(home.join("auth.json")).unwrap(), "signed in");
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			assert_eq!(std::fs::metadata(&home).unwrap().permissions().mode() & 0o777, 0o700);
			assert_eq!(std::fs::metadata(home.join("config.toml")).unwrap().permissions().mode() & 0o777, 0o600);
		}
		let _ = std::fs::remove_dir_all(&base);
	}

	/// A stand-in for codex: it records how it was started, leaves a file in its home, answers every request with an empty result, and runs `at_exit` once its input ends.
	#[cfg(unix)]
	fn fake_codex(base: &Path, at_exit: &str) -> PathBuf {
		let rec = base.join("rec");
		std::fs::create_dir_all(&rec).unwrap();
		let r = rec.display();
		let path = base.join("codex");
		crate::setup::write_script(&path, &format!(r#"printf '%s\n' "$*" > {r}/args
printf '%s\n' "$CODEX_HOME" > {r}/home
pwd -P > {r}/pwd
echo x >> {r}/starts
n=$(wc -l < {r}/starts | tr -d ' ')
echo junk > "$CODEX_HOME/junk$n"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  [ -n "$id" ] && printf '{{"id":%s,"result":{{}}}}\n' "$id"
done
{at_exit}"#));
		path
	}

	#[cfg(unix)]
	fn starts(base: &Path) -> usize {
		std::fs::read_to_string(base.join("rec/starts")).map_or(0, |s| s.lines().count())
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn a_fake_app_server_starts_with_fixed_arguments_and_its_own_home() {
		let base = scratch("start");
		let (home, work) = (base.join("home"), base.join("work"));
		let server = AppServer::start(&fake_codex(&base, ""), &home, &work).await.unwrap();
		let read = |f: &str| std::fs::read_to_string(base.join("rec").join(f)).unwrap().trim().to_string();
		assert_eq!(read("args"), "app-server");
		assert_eq!(read("home"), home.display().to_string());
		assert_eq!(read("pwd"), work.canonicalize().unwrap().display().to_string());
		assert_eq!(std::fs::read_to_string(home.join("config.toml")).unwrap(), config());
		drop(server);
		wiped().await;
		let _ = std::fs::remove_dir_all(&base);
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn one_app_server_is_shared_and_wiped_after_the_last_user() {
		let base = scratch("shared");
		let (home, work) = (base.join("home"), base.join("work"));
		let cli = fake_codex(&base, "");
		let a = shared_with(&cli, &home, &work).await.unwrap();
		let b = shared_with(&cli, &home, &work).await.unwrap();
		assert!(Rc::ptr_eq(&a, &b), "a running app-server is reused");
		assert_eq!(starts(&base), 1);
		assert!(home.join("junk1").exists());
		drop(a);
		assert!(home.join("junk1").exists(), "still in use");
		drop(b);
		wiped().await;
		assert_eq!(listing(&home), ["config.toml"], "the last user gone, only the config is left");
		let c = shared_with(&cli, &home, &work).await.unwrap();
		assert_eq!(starts(&base), 2);
		drop(c);
		wiped().await;
		let _ = std::fs::remove_dir_all(&base);
	}

	/// A stop runs on whichever worker picks it up, so the count of running app-servers must be the process's, not that thread's.
	#[cfg(unix)]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_home_in_use_is_not_wiped_when_another_app_server_stops_on_a_worker() {
		let base = scratch("workers");
		let (home, work) = (base.join("home"), base.join("work"));
		let cli = fake_codex(&base, "");
		let a = AppServer::start(&cli, &home, &work).await.unwrap();
		let b = AppServer::start(&cli, &home, &work).await.unwrap();
		drop(a);
		wiped().await;
		assert!(home.join("junk1").exists() && home.join("junk2").exists(), "b still runs in this home");
		drop(b);
		wiped().await;
		assert_eq!(listing(&home), ["config.toml"]);
		let _ = std::fs::remove_dir_all(&base);
	}

	#[tokio::test]
	async fn only_a_sign_in_that_worked_brings_the_window_back() {
		let late = tokio::time::timeout(Duration::ZERO, std::future::pending::<Result<(), String>>()).await;
		assert!(late.is_err());
		assert!(!comes_back(&late, false), "a timeout");
		assert!(!comes_back(&Ok(Err("denied".into())), false), "a refusal");
		assert!(!comes_back(&Ok(Ok(())), true), "a cancelled sign-in");
		assert!(comes_back(&Ok(Ok(())), false), "a sign-in that worked");
	}

	/// A wait that gives up (a timed-out check) leaves the stop for the next waiter, so a start never overlaps a wipe.
	#[cfg(unix)]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_wait_that_gives_up_leaves_the_stop_for_the_next_waiter() {
		let base = scratch("gives-up");
		let (home, work) = (base.join("home"), base.join("work"));
		let a = AppServer::start(&fake_codex(&base, "sleep 0.5"), &home, &work).await.unwrap();
		drop(a);
		assert!(tokio::time::timeout(Duration::from_millis(50), wiped()).await.is_err(), "the stop is still running");
		wiped().await;
		assert_eq!(listing(&home), ["config.toml"], "the second wait saw the wipe through");
		let _ = std::fs::remove_dir_all(&base);
	}

	/// The GUI quitting mid-chat drops the app-server while its thread's locals are torn down; that must not touch another thread-local and abort.
	#[cfg(unix)]
	#[test]
	fn an_app_server_dropped_as_its_thread_ends_stops_and_wipes() {
		thread_local! {
			static HELD: RefCell<Option<AppServer>> = const { RefCell::new(None) };
		}
		let base = scratch("exit");
		let (home, work) = (base.join("home"), base.join("work"));
		let cli = fake_codex(&base, "");
		let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap()));
		let (h, w) = (home.clone(), work.clone());
		std::thread::spawn(move || {
			// Like the GUI's main thread: inside the runtime until the very end.
			std::mem::forget(runtime.enter());
			let server = runtime.block_on(AppServer::start(&cli, &h, &w)).unwrap();
			HELD.with(|held| *held.borrow_mut() = Some(server));
			// This module's thread-locals first used after HELD, so they are torn down before it.
			runtime.block_on(wiped());
			let _ = SHARED.with(|s| s.borrow().upgrade());
		})
		.join()
		.expect("the thread ended without a panic");
		runtime.block_on(wiped());
		assert_eq!(listing(&home), ["config.toml"]);
		let _ = std::fs::remove_dir_all(&base);
	}

	/// Runs this computer's real Codex in a throwaway home: no sign-in and no network needed.
	#[tokio::test]
	#[ignore]
	async fn real_codex_starts_signed_out_in_its_own_home() {
		let cli = crate::setup::find_cli("codex").expect("codex is installed");
		let base = scratch("real");
		let (home, work) = (base.join("home"), base.join("work"));
		let server = AppServer::start(&cli, &home, &work).await.unwrap();
		let account = server.rpc.request("account/read", json!({})).await.unwrap();
		assert_eq!(parse_account(&account), Codex::SignedOut);
		let models = models(&server.rpc).await;
		println!("{:?}", models.iter().map(|m| (&m.name, m.default)).collect::<Vec<_>>());
		assert_eq!(models.iter().filter(|m| m.default).count(), 1);
		assert!(listing(&home).len() > 1, "Codex wrote its own files");
		drop(server);
		wiped().await;
		assert_eq!(listing(&home), ["config.toml"]);
		let _ = std::fs::remove_dir_all(&base);
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn a_start_waits_for_a_pending_wipe() {
		let base = scratch("pending");
		let (home, work) = (base.join("home"), base.join("work"));
		let cli = fake_codex(&base, "sleep 0.3");
		let a = shared_with(&cli, &home, &work).await.unwrap();
		drop(a);
		let b = shared_with(&cli, &home, &work).await.unwrap();
		assert!(!home.join("junk1").exists(), "the old app-server's home was wiped before the new one started");
		assert!(home.join("junk2").exists(), "the new app-server's files are left alone");
		drop(b);
		wiped().await;
		let _ = std::fs::remove_dir_all(&base);
	}

	#[test]
	fn codex_versions_older_than_tested_need_an_update() {
		for (version, old) in [("0.156.9", true), ("0.9.0", true), ("0.157.0", false), ("0.200.1", false), ("1.0.0", false), ("0.157.0-alpha.2", false), ("garbage", false), ("", false)] {
			assert_eq!(too_old(version), old, "{version}");
		}
	}

	#[test]
	fn only_the_sign_in_kind_and_plan_are_kept() {
		use crate::assistant::{Codex, CodexSignIn};
		let signed_in = parse_account(&json!({"account": {"type": "chatgpt", "email": "op@example.com", "planType": "plus"}, "requiresOpenaiAuth": true}));
		assert_eq!(signed_in, Codex::SignedIn(CodexSignIn::ChatGpt(Some("Plus"))));
		assert!(!format!("{signed_in:?}").contains("op@example.com"));
		assert_eq!(parse_account(&json!({"account": null, "requiresOpenaiAuth": true})), Codex::SignedOut);
		assert_eq!(parse_account(&json!({"account": {"type": "apiKey"}})), Codex::SignedIn(CodexSignIn::ApiKey));
		assert_eq!(parse_account(&json!({"account": {"type": "amazonBedrock", "usesCodexManagedCredentials": false}})), Codex::SignedIn(CodexSignIn::Other));
		assert_eq!(parse_account(&json!({"account": {"type": "chatgpt", "planType": "ent26"}})), Codex::SignedIn(CodexSignIn::ChatGpt(None)));
		for (plan, name) in [("free", "Free"), ("go", "Go"), ("pro", "Pro"), ("prolite", "Pro Lite"), ("team", "Team"), ("business", "Business"), ("enterprise", "Enterprise"), ("edu", "Edu")] {
			assert_eq!(parse_account(&json!({"account": {"type": "chatgpt", "planType": plan}})), Codex::SignedIn(CodexSignIn::ChatGpt(Some(name))));
		}
		assert_eq!(parse_account(&json!({})), Codex::Unchecked);
		assert_eq!(parse_account(&json!({"account": "odd"})), Codex::Unchecked);
	}

	#[test]
	fn only_https_sign_in_pages_are_opened() {
		assert!(openable("https://auth.openai.com/oauth/authorize?response_type=code&state=abc"));
		for url in ["http://auth.openai.com/", "javascript:alert(1)", "file:///etc/passwd", "https://a b", "https://a\nb", "", "HTTPS://x"] {
			assert!(!openable(url), "{url}");
		}
	}

	#[tokio::test]
	async fn a_login_completes_only_for_its_own_id() {
		let (rpc, mut peer) = pair();
		let mut notes = rpc.subscribe();
		let done = |id: &str, success: bool, error: Value| json!({"method": "account/login/completed", "params": {"loginId": id, "success": success, "error": error, "onboardingEntrypoint": null}});
		peer.send(json!({"method": "account/updated", "params": {}})).await;
		peer.send(done("other", false, json!("not ours"))).await;
		peer.send(done("L1", true, Value::Null)).await;
		assert_eq!(wait_login(&mut notes, "L1").await, Ok(()));
		peer.send(done("L2", false, json!("Login timed out"))).await;
		assert_eq!(wait_login(&mut notes, "L2").await, Err("Login timed out".to_string()));
		peer.send(done("L3", false, Value::Null)).await;
		assert!(wait_login(&mut notes, "L3").await.is_err(), "a failure without a reason is still a failure");
		drop(peer);
		assert!(wait_login(&mut notes, "L4").await.is_err(), "a stopped app-server ends the wait");
		drop(rpc);
	}

	#[test]
	fn the_thread_is_locked_down() {
		let work = Path::new("/home/op/.cache/lsp-server-gui/assistant");
		let p = thread_params(work, 4242, "s3cr3t-token", "You answer questions about the node.", &Asked::default());
		assert!(p.get("model").is_none() && p["config"].get("model_reasoning_effort").is_none(), "no choice leaves it to Codex");
		let chosen = thread_params(work, 1, "s", "p", &Asked { model: Some("gpt-6-luna".into()), effort: Some("high") });
		assert_eq!((&chosen["model"], &chosen["config"]["model_reasoning_effort"]), (&json!("gpt-6-luna"), &json!("high")));
		assert_eq!(p["cwd"], json!(work));
		assert_eq!((p["ephemeral"].clone(), p["approvalPolicy"].clone()), (json!(true), json!("on-request")));
		assert!(p.get("sandbox").is_none(), "naming a sandbox would win over the stricter file rules");
		assert_eq!((&p["config"]["default_permissions"], &p["config"]["permissions"]), (&json!("sc"), &json!({"sc": {"filesystem": {":minimal": "read"}}})));
		assert_eq!(p["developerInstructions"], "You answer questions about the node.");
		let sc = &p["config"]["mcp_servers"]["sc"];
		assert_eq!(sc["url"], "http://127.0.0.1:4242/mcp");
		assert_eq!(sc["http_headers"]["Authorization"], "Bearer s3cr3t-token");
		assert_eq!(sc["default_tools_approval_mode"], "approve");
		assert_eq!(p.to_string().matches("s3cr3t-token").count(), 1, "the secret is only in the header");
		for name in FEATURES_OFF {
			assert_eq!(p["config"]["features"][name], json!(false), "{name}");
		}
		// Current models reach every tool through scripts, which need the script host, and a stopped answer must end its script.
		for name in ["code_mode_host", "code_mode_interrupt"] {
			assert_eq!(p["config"]["features"][name], json!(true), "{name}");
		}
		assert_eq!(p["config"]["agents"], json!({"enabled": false}), "no other agents");
		assert_eq!((p["config"]["web_search"].clone(), p["config"]["history"]["persistence"].clone()), (json!("disabled"), json!("none")));
		assert_eq!(turn_params("T1", "hi"), json!({"threadId": "T1", "input": [{"type": "text", "text": "hi", "text_elements": []}]}));
	}

	/// Codex sums up a long chat on its own; taken for a forbidden tool, it would end every later answer too.
	#[test]
	fn codex_may_sum_up_a_long_chat() {
		for event in ["item/started", "item/completed"] {
			assert_eq!(to_events(&item(event, json!({"type": "contextCompaction", "id": "K1"})), "T1"), Note::Ignore, "{event}");
		}
	}

	#[test]
	fn a_codex_that_ignores_the_file_rules_is_refused() {
		assert!(locked_down(&json!({"thread": {"id": "T1"}, "activePermissionProfile": {"id": "sc", "extends": null}})));
		for other in [json!({"thread": {"id": "T1"}}), json!({"activePermissionProfile": null, "sandbox": {"type": "readOnly"}}), json!({"activePermissionProfile": {"id": ":workspace"}})] {
			assert!(!locked_down(&other), "{other}");
		}
	}

	fn item(event: &str, item: Value) -> Value {
		json!({"method": event, "params": {"item": item, "threadId": "T1", "turnId": "U1"}})
	}

	fn sc_call(status: &str, result: Value, error: Value) -> Value {
		json!({"type": "mcpToolCall", "id": "C1", "server": "sc", "tool": "node_info", "status": status, "arguments": {}, "result": result, "error": error})
	}

	fn done(status: &str, error: Value) -> Value {
		json!({"method": "turn/completed", "params": {"threadId": "T1", "turn": {"id": "U1", "items": [], "status": status, "error": error}}})
	}

	#[test]
	fn codex_items_become_agent_events() {
		use crate::agent::AgentEvent::*;
		let events = |note: &Value| to_events(note, "T1");
		assert_eq!(events(&item("item/completed", json!({"type": "agentMessage", "id": "M1", "text": "Two channels are below par."}))), Note::Events(vec![Text("Two channels are below par.".into())]));
		assert_eq!(events(&item("item/completed", json!({"type": "agentMessage", "id": "M1", "text": "  "}))), Note::Ignore);
		assert_eq!(events(&item("item/started", sc_call("inProgress", Value::Null, Value::Null))), Note::Events(vec![ToolUse { id: "C1".into(), name: "mcp__sc__node_info".into() }]));
		let ok = sc_call("completed", json!({"content": [{"type": "text", "text": "alias NODE"}, {"type": "text", "text": "height 1"}]}), Value::Null);
		assert_eq!(events(&item("item/completed", ok)), Note::Events(vec![ToolResult { id: "C1".into(), text: "alias NODE\nheight 1".into(), is_error: false }]));
		let failed = sc_call("failed", Value::Null, json!({"message": "daemon unreachable"}));
		assert_eq!(events(&item("item/completed", failed)), Note::Events(vec![ToolResult { id: "C1".into(), text: "daemon unreachable".into(), is_error: true }]));
		for quiet in ["reasoning", "userMessage", "agentMessage"] {
			assert_eq!(events(&item("item/started", json!({"type": quiet, "id": "X"}))), Note::Ignore, "{quiet}");
		}
		let mut other_thread = item("item/started", json!({"type": "commandExecution", "id": "X"}));
		other_thread["params"]["threadId"] = json!("T2");
		assert_eq!(events(&other_thread), Note::Ignore);
		assert_eq!(events(&done("completed", Value::Null)), Note::Events(vec![Done { error: None }]));
		assert_eq!(events(&done("failed", json!({"message": "usage limit reached"}))), Note::Events(vec![Done { error: Some("usage limit reached".into()) }]));
		assert_eq!(events(&done("failed", Value::Null)), Note::Events(vec![Done { error: Some("Codex couldn't answer.".into()) }]));
		assert_eq!(events(&done("interrupted", Value::Null)), Note::Events(vec![Done { error: Some("Codex stopped the answer.".into()) }]));
		assert_eq!(events(&json!({"method": "turn/started", "params": {"threadId": "T1", "turn": {"id": "U1"}}})), Note::Ignore);
	}

	#[test]
	fn anything_else_stops_the_turn() {
		let stop = Note::Stop(FORBIDDEN.into());
		for kind in ["commandExecution", "fileChange", "webSearch", "imageView", "dynamicToolCall", "collabAgentToolCall", "imageGeneration", "futureTool"] {
			assert_eq!(to_events(&item("item/started", json!({"type": kind, "id": "X"})), "T1"), stop, "{kind}");
			assert_eq!(to_events(&item("item/completed", json!({"type": kind, "id": "X"})), "T1"), stop, "{kind} completed");
		}
		let mut other = sc_call("inProgress", Value::Null, Value::Null);
		other["server"] = json!("other");
		assert_eq!(to_events(&item("item/started", other), "T1"), stop, "only the GUI's own server");
		// What a script's own calls look like: resource reads name our server too, but are not one of its tools.
		for (server, tool) in [("sc", "read_mcp_resource"), ("codex", "list_mcp_resources"), ("codex", "node_info"), ("sc", "")] {
			for event in ["item/started", "item/completed"] {
				let call = json!({"type": "mcpToolCall", "id": "exec-1", "server": server, "tool": tool, "status": "inProgress", "arguments": {}});
				assert_eq!(to_events(&item(event, call), "T1"), stop, "{server} {tool} {event}");
			}
		}
		assert_eq!(to_events(&item("item/started", json!({"id": "X"})), "T1"), stop, "an item without a type");
		for thread in [json!("T1"), Value::Null] {
			assert_eq!(to_events(&json!({"method": "gui/declined", "params": {"request": "item/commandExecution/requestApproval", "threadId": thread}}), "T1"), stop);
		}
	}

	#[test]
	fn every_node_tool_is_allowed_from_a_script() {
		for tool in &crate::tools::TOOLS {
			let call = json!({"type": "mcpToolCall", "id": "exec-1", "server": "sc", "tool": tool.name, "status": "inProgress", "arguments": {}});
			assert_eq!(to_events(&item("item/started", call), "T1"), Note::Events(vec![crate::agent::AgentEvent::ToolUse { id: "exec-1".into(), name: format!("mcp__sc__{}", tool.name) }]));
		}
	}

	#[test]
	fn codex_is_told_how_to_call_the_tools() {
		let perms = vec!["*".to_string()];
		let told = instructions("admin", &perms);
		assert!(told.starts_with(&crate::tools::system_prompt("admin", &perms)), "the same rules as every other model");
		assert!(told.contains("tools.mcp__sc__") && told.contains("any other tool"), "{told}");
	}

	#[test]
	fn a_401_while_answering_means_signed_out() {
		let note = json!({"method": "error", "params": {"error": {"message": "Reconnecting... 2/5", "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": 401}}}, "willRetry": true, "threadId": "T1", "turnId": "U1"}});
		let Note::Stop(why) = to_events(&note, "T1") else { panic!("a 401 stops the turn") };
		assert!(crate::assistant::signed_out(&why), "{why}");
		let busy = json!({"method": "error", "params": {"error": {"message": "Reconnecting... 1/5", "codexErrorInfo": {"responseStreamDisconnected": {"httpStatusCode": 503}}}, "willRetry": true, "threadId": "T1", "turnId": "U1"}});
		assert_eq!(to_events(&busy, "T1"), Note::Ignore, "other errors wait for the turn's own end");
	}

	#[tokio::test]
	async fn codex_is_asked_for_its_models() {
		let (rpc, mut peer) = pair();
		let asking = rpc.clone();
		let asked = tokio::spawn(async move { models(&asking).await });
		let req = tokio::time::timeout(Duration::from_secs(2), peer.next()).await.expect("it asked");
		assert_eq!(req["method"], "model/list");
		peer.send(json!({"id": req["id"], "result": {"data": [{"id": "gpt-6-luna", "model": "gpt-6-luna", "displayName": "GPT-6-Luna", "description": "Fast.", "hidden": false, "isDefault": true}]}})).await;
		let models = asked.await.unwrap();
		assert_eq!(models.iter().map(|m| m.name.as_str()).collect::<Vec<_>>(), ["GPT-6-Luna"]);
	}

	/// A stand-in app-server on the other end of a pipe: it answers the calls a session makes, and plays `notes` after each `turn/start`.
	/// `flood` notes arrive before the `turn/start` reply, more than a subscriber can hold when it's large.
	fn fake_peer(peer: Peer, account: Value, notes: Vec<Value>, flood: usize) -> Arc<Mutex<Vec<Value>>> {
		fake_peer_with(peer, account, notes, flood, json!({"id": "sc", "extends": null}))
	}

	fn fake_peer_with(mut peer: Peer, account: Value, notes: Vec<Value>, flood: usize, profile: Value) -> Arc<Mutex<Vec<Value>>> {
		let seen = Arc::new(Mutex::new(Vec::new()));
		let log = seen.clone();
		tokio::spawn(async move {
			while let Ok(Some(line)) = peer.lines.next_line().await {
				let msg: Value = serde_json::from_str(&line).unwrap();
				log.lock().unwrap().push(msg.clone());
				let Some(id) = msg.get("id").cloned() else { continue };
				let result = match msg["method"].as_str() {
					Some("account/read") => json!({"account": account, "requiresOpenaiAuth": true}),
					Some("thread/start") => json!({"thread": {"id": "T1"}, "model": "gpt-test", "activePermissionProfile": profile}),
					Some("turn/start") => json!({"turn": {"id": "U1", "status": "inProgress", "items": []}}),
					_ => json!({}),
				};
				if msg["method"] == "turn/start" {
					for _ in 0..flood {
						peer.send(json!({"method": "item/agentMessage/delta", "params": {"threadId": "T1", "turnId": "U1", "itemId": "M1", "delta": "x"}})).await;
					}
				}
				peer.send(json!({"id": id, "result": result})).await;
				if msg["method"] == "turn/start" {
					for note in &notes {
						peer.send(note.clone()).await;
					}
				}
			}
		});
		seen
	}

	fn tools() -> crate::mcp::Runner {
		Arc::new(|_, _| Box::pin(async { Ok("unused".to_string()) }))
	}

	async fn until_done(events: &mut mpsc::UnboundedReceiver<crate::agent::AgentEvent>) -> Vec<crate::agent::AgentEvent> {
		let mut got = Vec::new();
		loop {
			let event = tokio::time::timeout(std::time::Duration::from_secs(5), events.recv()).await.expect("an event in time").expect("the session is alive");
			let end = matches!(event, crate::agent::AgentEvent::Done { .. });
			got.push(event);
			if end {
				return got;
			}
		}
	}

	#[tokio::test]
	async fn a_session_without_the_file_rules_does_not_start() {
		let (rpc, peer) = pair();
		let seen = fake_peer_with(peer, json!({"type": "chatgpt"}), vec![], 0, Value::Null);
		let work = scratch("rules");
		let started = CodexSession::start(Rc::new(AppServer::detached(rpc)), &work, tools(), vec!["node:read".into()], "ops", &Asked::default()).await;
		assert_eq!(started.err().as_deref(), Some(NOT_LOCKED_DOWN));
		assert!(seen.lock().unwrap().iter().all(|m| m["method"] != "turn/start"));
	}

	#[tokio::test]
	async fn a_session_answers_and_stops_at_a_forbidden_item() {
		use crate::agent::{AgentEvent::*, Backend};
		let chatgpt = json!({"type": "chatgpt", "email": "op@example.com", "planType": "plus"});
		let answer = vec![
			item("item/started", json!({"type": "userMessage", "id": "Q1"})),
			item("item/started", sc_call("inProgress", Value::Null, Value::Null)),
			item("item/completed", sc_call("completed", json!({"content": [{"type": "text", "text": "alias NODE"}]}), Value::Null)),
			item("item/completed", json!({"type": "agentMessage", "id": "M1", "text": "The alias is NODE."})),
			done("completed", Value::Null),
		];
		let (rpc, peer) = pair();
		let seen = fake_peer(peer, chatgpt.clone(), answer, 0);
		let work = scratch("session");
		let (session, mut events) = CodexSession::start(Rc::new(AppServer::detached(rpc)), &work, tools(), vec!["node:read".into()], "ops", &Asked::default()).await.unwrap();
		session.ask("What's the alias?");
		assert_eq!(until_done(&mut events).await, [ToolUse { id: "C1".into(), name: "mcp__sc__node_info".into() }, ToolResult { id: "C1".into(), text: "alias NODE".into(), is_error: false }, Text("The alias is NODE.".into()), Done { error: None }]);
		assert!(!session.exited());
		let start = seen.lock().unwrap().iter().find(|m| m["method"] == "thread/start").cloned().unwrap();
		let header = start["params"]["config"]["mcp_servers"]["sc"]["http_headers"]["Authorization"].as_str().unwrap().to_string();
		let secret = header.strip_prefix("Bearer ").unwrap();
		assert_eq!(secret.len(), 64);
		assert_eq!(start.to_string().matches(secret).count(), 1, "the secret is only in the header");
		assert!(start["params"]["developerInstructions"].as_str().unwrap().contains("tools.mcp__sc__"), "told how to reach the tools");

		let (rpc, peer) = pair();
		let seen = fake_peer(peer, chatgpt, vec![item("item/started", json!({"type": "commandExecution", "id": "X1", "command": "cat /etc/hostname"}))], 0);
		let (session, mut events) = CodexSession::start(Rc::new(AppServer::detached(rpc)), &work, tools(), vec!["node:read".into()], "ops", &Asked::default()).await.unwrap();
		session.ask("Run cat /etc/hostname");
		assert_eq!(until_done(&mut events).await, [Done { error: Some(FORBIDDEN.into()) }]);
		let interrupts: Vec<Value> = seen.lock().unwrap().iter().filter(|m| m["method"] == "turn/interrupt").map(|m| m["params"].clone()).collect();
		assert_eq!(interrupts, [json!({"threadId": "T1", "turnId": "U1"})]);
		let _ = std::fs::remove_dir_all(&work);
	}

	#[tokio::test]
	async fn missed_notes_stop_the_answer() {
		use crate::agent::{AgentEvent::*, Backend};
		let (rpc, peer) = pair();
		let seen = fake_peer(peer, json!({"type": "chatgpt", "planType": "plus"}), vec![done("completed", Value::Null)], NOTES + 100);
		let work = scratch("missed");
		let (session, mut events) = CodexSession::start(Rc::new(AppServer::detached(rpc)), &work, tools(), vec!["node:read".into()], "ops", &Asked::default()).await.unwrap();
		session.ask("hi");
		assert_eq!(until_done(&mut events).await, [Done { error: Some(MISSED.into()) }], "a skipped note may have been a tool");
		assert!(seen.lock().unwrap().iter().any(|m| m["method"] == "turn/interrupt"));
		let _ = std::fs::remove_dir_all(&work);
	}

	#[tokio::test]
	async fn a_signed_out_codex_does_not_start_a_thread() {
		let (rpc, peer) = pair();
		let seen = fake_peer(peer, Value::Null, Vec::new(), 0);
		let work = scratch("signed-out");
		let started = CodexSession::start(Rc::new(AppServer::detached(rpc)), &work, tools(), vec!["node:read".into()], "ops", &Asked::default()).await;
		assert_eq!(started.err().as_deref(), Some("Codex is not signed in."));
		assert!(seen.lock().unwrap().iter().all(|m| m["method"] != "thread/start"));
		let _ = std::fs::remove_dir_all(&work);
	}

	#[tokio::test]
	async fn garbage_lines_are_skipped() {
		let (rpc, mut peer) = pair();
		let asked = tokio::spawn(async move { rpc.request("account/read", json!({})).await });
		let req = peer.next().await;
		peer.out.write_all(b"WARNING: not json\n").await.unwrap();
		peer.send(json!({"id": req["id"], "result": {"account": null}})).await;
		assert_eq!(asked.await.unwrap(), Ok(json!({"account": null})));
	}
}
