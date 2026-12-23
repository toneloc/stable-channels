//! Local Ollama models and OpenAI-compatible endpoints: the GUI runs their tool loop itself, with the same read-only tools.

use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::agent::{AgentEvent, Backend};
use crate::assistant::{Endpoint, Ollama, Provider};
use crate::mcp::{call_tool, Runner};
use crate::tools::{allowed, input_schema, system_prompt, Tool};

/// Where Ollama listens when it runs on this computer.
pub const OLLAMA: &str = "http://127.0.0.1:11434";
/// Most tool rounds for one question, so a model that keeps calling tools is stopped.
pub const MAX_ROUNDS: usize = 8;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(120);
/// A model on this computer reads a long result slowly, so it gets as long as the whole answer may take.
const LOCAL_TIMEOUT: Duration = crate::agent::TURN_LIMIT;
const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
/// How long a provider gets to list its models.
const MODELS_TIMEOUT: Duration = Duration::from_secs(10);
/// Words in the ids of OpenAI and Gemini models that can't chat with tools.
const NOT_CHAT: [&str; 14] = ["embedding", "tts", "whisper", "dall-e", "moderation", "image", "audio", "realtime", "transcribe", "davinci", "babbage", "imagen", "veo", "aqa"];
/// Largest answer read from a model's server.
const MAX_BODY: usize = 4 << 20;
const TOO_LARGE: &str = "The model's server sent an answer too large to read.";
/// Said under an answer the model didn't finish, so half a table or number never passes for a whole one.
const CUT_OFF: &str = "The answer was cut off because it reached the model's length limit. Ask for less at once.";
const DECLINED: &str = "The model declined to answer.";
const ENDED_EARLY: &str = "The model stopped early, so this answer may be incomplete.";
pub const EMPTY: &str = "The model sent an empty answer. Ask again.";
/// Said when a question and its lookups are more than the model's context window holds.
const TOO_LONG: &str = "That's more than this model can read at once. Ask for less, such as the last 10 payments, or start a new chat.";
/// How servers word that: Ollama, OpenAI and those like it, OpenAI's Responses API, OpenRouter's error code, Anthropic, Gemini.
const TOO_LONG_SAID: [&str; 6] = ["context size", "context length", "context window", "context_length_exceeded", "prompt is too long", "maximum number of tokens"];
/// Heads the plain account that takes the place of a chat's earlier part when it no longer fits.
const EARLIER: &str = "Earlier in this chat, without its lookup results, which were left out to make room. Look them up again if you need them.";
/// Longest such account in bytes; its newest part is kept.
const MAX_EARLIER: usize = 4096;
const UNREACHABLE: &str = "Couldn't reach the model's server. Check that it's running and the address is right.";
/// Ollama's context window for the assistant: the prompt and tools take about 1,750 tokens and one full 16 KB result about 10,750, which leaves room for an answer.
pub const OLLAMA_CONTEXT: u32 = 16384;

/// How a server wants its chat requests.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
	/// Ollama's own /api/chat, which lets the GUI set the context window.
	Ollama,
	/// POST {base}/chat/completions.
	OpenAi,
	/// OpenAI's Responses API, POST {base}/responses; its current models call tools nowhere else.
	Responses,
	/// Anthropic's Messages API, POST {base}/messages.
	Anthropic,
}

/// How a provider's server wants its requests: Anthropic natively, the others through their OpenAI-compatible API.
pub fn dialect_of(provider: Provider) -> Dialect {
	match provider {
		Provider::Anthropic => Dialect::Anthropic,
		Provider::OpenAi => Dialect::Responses,
		Provider::Gemini | Provider::OpenRouter | Provider::Other => Dialect::OpenAi,
	}
}

/// The Messages API version the requests are written for.
const ANTHROPIC_VERSION: &str = "2023-06-01";
/// Longest answer asked of an Anthropic model; the API needs a limit.
const ANTHROPIC_MAX_TOKENS: u32 = 8192;

/// The model to ask and how to reach it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
	pub base_url: String,
	pub model: String,
	pub dialect: Dialect,
}

/// The tools a model may call, in the function format both dialects use.
pub fn tools_json(perms: &[String]) -> Value {
	Value::Array(allowed(perms).iter().map(|t| json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": input_schema(t)}})).collect())
}

/// One tool call a model asked for.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
	pub id: String,
	pub name: String,
	/// None when the arguments aren't a JSON object.
	pub args: Option<Value>,
	/// The arguments as the model sent them, to send back in the conversation.
	raw_args: Value,
	/// The whole call as the model sent it; Gemini puts a signature on it.
	received: Value,
}

/// One answer: its text and the tool calls it asks for.
#[derive(Debug, PartialEq)]
pub struct Turn {
	pub text: String,
	pub calls: Vec<Call>,
	/// The message, or an Anthropic answer's blocks, as the server sent it: what the model signed must go back unchanged.
	received: Value,
	/// What to say when the model stopped before it was done; its calls are dropped then, as the last may be half sent.
	pub cut: Option<&'static str>,
}

pub fn request_url(t: &Target) -> String {
	let base = t.base_url.trim_end_matches('/');
	match t.dialect {
		Dialect::Ollama => format!("{base}/api/chat"),
		Dialect::OpenAi => format!("{base}/chat/completions"),
		Dialect::Responses => format!("{base}/responses"),
		Dialect::Anthropic => format!("{base}/messages"),
	}
}

pub fn request_body(t: &Target, messages: &[Value], tools: &Value) -> Value {
	if t.dialect == Dialect::Anthropic {
		return anthropic_body(t, messages, tools);
	}
	if t.dialect == Dialect::Responses {
		return responses_body(t, messages, tools);
	}
	let mut body = json!({"model": t.model, "messages": messages, "stream": false});
	if tools.as_array().is_some_and(|tools| !tools.is_empty()) {
		body["tools"] = tools.clone();
	}
	if t.dialect == Dialect::Ollama {
		body["options"] = json!({"num_ctx": OLLAMA_CONTEXT});
		// Without these Ollama quietly drops part of a chat that doesn't fit, and the answer looks complete.
		body["truncate"] = false.into();
		body["shift"] = false.into();
	}
	if crate::assistant::preset(Provider::OpenRouter).is_some_and(|p| t.base_url.starts_with(p.base_url)) {
		// OpenRouter cuts the middle out of a long chat for its smallest models unless told not to.
		body["plugins"] = json!([{"id": "context-compression", "enabled": false}]);
	}
	body
}

/// The system prompt on its own, and the rest of the conversation.
fn split_system(messages: &[Value]) -> (Option<&str>, &[Value]) {
	match messages.split_first() {
		Some((first, rest)) if first["role"] == "system" => (first["content"].as_str(), rest),
		_ => (None, messages),
	}
}

/// OpenAI's Responses API takes the system prompt on its own and each tool without a wrapper; `store` off keeps the chat out of OpenAI's saved responses.
fn responses_body(t: &Target, messages: &[Value], tools: &Value) -> Value {
	let (system, rest) = split_system(messages);
	let mut body = json!({"model": t.model, "input": rest, "store": false});
	if let Some(system) = system {
		body["instructions"] = system.into();
	}
	let tools: Vec<Value> = tools.as_array().into_iter().flatten().map(|f| json!({"type": "function", "name": f["function"]["name"], "description": f["function"]["description"], "parameters": f["function"]["parameters"], "strict": false})).collect();
	if !tools.is_empty() {
		body["tools"] = tools.into();
	}
	body
}

/// Anthropic takes the system prompt on its own and each tool's schema as input_schema.
fn anthropic_body(t: &Target, messages: &[Value], tools: &Value) -> Value {
	let (system, rest) = split_system(messages);
	let mut body = json!({"model": t.model, "max_tokens": ANTHROPIC_MAX_TOKENS, "messages": rest});
	if let Some(system) = system {
		body["system"] = system.into();
	}
	let tools: Vec<Value> = tools.as_array().into_iter().flatten().map(|f| json!({"name": f["function"]["name"], "description": f["function"]["description"], "input_schema": f["function"]["parameters"]})).collect();
	if !tools.is_empty() {
		body["tools"] = tools.into();
	}
	body
}

/// A call's arguments as an object; OpenAI sends them as a JSON string, Ollama as an object.
fn arguments(raw: &Value) -> Option<Value> {
	match raw {
		Value::Null => Some(json!({})),
		Value::String(s) if s.trim().is_empty() => Some(json!({})),
		Value::String(s) => serde_json::from_str::<Value>(s).ok().filter(Value::is_object),
		Value::Object(_) => Some(raw.clone()),
		_ => None,
	}
}

/// What to say about the reason a server gives for ending an answer; None when the model was done.
fn cut_short(reason: Option<&str>) -> Option<&'static str> {
	match reason.unwrap_or("").to_ascii_lowercase().as_str() {
		"" | "stop" | "completed" | "end_turn" | "stop_sequence" | "tool_use" | "tool_calls" | "function_call" | "eos" | "eos_token" => None,
		"length" | "max_tokens" | "max_output_tokens" | "model_context_window_exceeded" => Some(CUT_OFF),
		"refusal" | "content_filter" => Some(DECLINED),
		_ => Some(ENDED_EARLY),
	}
}

/// Reads one answer in any dialect; calls without an id get one, so each result can name its call.
pub fn parse_turn(dialect: Dialect, body: &Value, round: usize) -> Result<Turn, String> {
	let (mut turn, reason) = match dialect {
		Dialect::Anthropic => (anthropic_turn(body, round)?, body.get("stop_reason")),
		Dialect::Ollama => (chat_turn(dialect, body, round)?, body.get("done_reason")),
		Dialect::OpenAi => (chat_turn(dialect, body, round)?, body.pointer("/choices/0/finish_reason")),
		Dialect::Responses => (responses_turn(body, round)?, body.pointer("/incomplete_details/reason").or_else(|| body.get("status"))),
	};
	turn.cut = cut_short(reason.and_then(Value::as_str));
	if turn.cut.is_some() {
		turn.calls.clear();
	}
	Ok(turn)
}

/// A message's text, sent whole or in parts; a refusal comes in its own field.
fn message_text(message: &Value) -> String {
	let text = match &message["content"] {
		Value::String(text) => text.clone(),
		Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
		_ => String::new(),
	};
	if text.trim().is_empty() { message["refusal"].as_str().unwrap_or("").to_string() } else { text }
}

/// An answer from Ollama or an OpenAI-compatible server.
fn chat_turn(dialect: Dialect, body: &Value, round: usize) -> Result<Turn, String> {
	let message = match dialect {
		Dialect::Ollama => body.get("message"),
		_ => body.pointer("/choices/0/message"),
	}
	.filter(|m| m.is_object())
	.ok_or("The model's server answered without a message.")?;
	let text = message_text(message);
	let calls = message.get("tool_calls").and_then(Value::as_array).cloned().unwrap_or_default();
	let calls = calls
		.iter()
		.enumerate()
		.map(|(i, c)| {
			let raw_args = c.pointer("/function/arguments").cloned().unwrap_or(Value::Null);
			Call {
				id: c.get("id").and_then(Value::as_str).filter(|id| !id.is_empty()).map_or_else(|| format!("call-{round}-{i}"), str::to_string),
				name: c.pointer("/function/name").and_then(Value::as_str).unwrap_or("").to_string(),
				args: arguments(&raw_args),
				raw_args,
				received: c.clone(),
			}
		})
		.collect();
	Ok(Turn { text, calls, received: message.clone(), cut: None })
}

/// An answer from OpenAI's Responses API: its text or refusal, and a call for each function_call item.
fn responses_turn(body: &Value, round: usize) -> Result<Turn, String> {
	let items = body.get("output").and_then(Value::as_array).ok_or("The model's server answered without a message.")?;
	let said = |message: &Value| message["content"].as_array().into_iter().flatten().filter_map(|p| p["text"].as_str().or_else(|| p["refusal"].as_str())).collect::<String>();
	let text = items.iter().filter(|i| i["type"] == "message").map(said).collect::<Vec<_>>().join("\n\n");
	let calls = items
		.iter()
		.filter(|i| i["type"] == "function_call")
		.enumerate()
		.map(|(n, i)| {
			let raw_args = i.get("arguments").cloned().unwrap_or(Value::Null);
			Call {
				id: i["call_id"].as_str().filter(|id| !id.is_empty()).map_or_else(|| format!("call-{round}-{n}"), str::to_string),
				name: i["name"].as_str().unwrap_or("").to_string(),
				args: arguments(&raw_args),
				raw_args,
				received: i.clone(),
			}
		})
		.collect();
	Ok(Turn { text, calls, received: Value::Array(items.clone()), cut: None })
}

/// An Anthropic answer: its text blocks, and a call for each tool_use block.
fn anthropic_turn(body: &Value, round: usize) -> Result<Turn, String> {
	let blocks = body.get("content").and_then(Value::as_array).ok_or("The model's server answered without a message.")?;
	let text = blocks.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
	let calls = blocks
		.iter()
		.filter(|b| b["type"] == "tool_use")
		.enumerate()
		.map(|(i, b)| {
			let raw_args = b.get("input").cloned().unwrap_or(Value::Null);
			Call {
				id: b["id"].as_str().filter(|id| !id.is_empty()).map_or_else(|| format!("call-{round}-{i}"), str::to_string),
				name: b["name"].as_str().unwrap_or("").to_string(),
				args: arguments(&raw_args),
				raw_args,
				received: b.clone(),
			}
		})
		.collect();
	Ok(Turn { text, calls, received: Value::Array(blocks.clone()), cut: None })
}

/// The answer as it goes back into the conversation; None when there's nothing to send back, which Anthropic would refuse.
pub fn assistant_message(dialect: Dialect, turn: &Turn) -> Option<Value> {
	if dialect == Dialect::Anthropic {
		let mut calls = turn.calls.iter();
		let blocks = turn.received.as_array().into_iter().flatten().filter_map(|b| match b["type"].as_str()? {
			"text" => b["text"].as_str().filter(|t| !t.trim().is_empty()).map(|t| json!({"type": "text", "text": t})),
			"tool_use" => calls.next().map(|c| json!({"type": "tool_use", "id": c.id, "name": c.name, "input": c.args.clone().unwrap_or_else(|| json!({}))})),
			"thinking" | "redacted_thinking" if turn.cut.is_none() => Some(b.clone()),
			_ => None,
		});
		let content: Vec<Value> = blocks.collect();
		let says_something = content.iter().any(|b| b["type"] == "text" || b["type"] == "tool_use");
		return says_something.then(|| json!({"role": "assistant", "content": content}));
	}
	if dialect == Dialect::Responses {
		// Every item goes back in its order, the sealed reasoning included; of a cut answer only its text.
		return if turn.cut.is_none() { Some(turn.received.clone()) } else { (!turn.text.trim().is_empty()).then(|| json!({"role": "assistant", "content": turn.text})) };
	}
	let calls: Vec<Value> = turn
		.calls
		.iter()
		.map(|c| match dialect {
			Dialect::Ollama => json!({"function": {"name": c.name, "arguments": c.args.clone().unwrap_or_else(|| json!({}))}}),
			_ => {
				let args = match &c.raw_args {
					Value::String(s) => s.clone(),
					Value::Null => "{}".to_string(),
					other => other.to_string(),
				};
				let mut call = if c.received.is_object() { c.received.clone() } else { json!({}) };
				call["id"] = c.id.clone().into();
				call["type"] = "function".into();
				call["function"] = json!({"name": c.name, "arguments": args});
				call
			},
		})
		.collect();
	let mut message = json!({"role": "assistant", "content": turn.text});
	if !calls.is_empty() {
		message["tool_calls"] = calls.into();
	}
	// OpenRouter puts the signatures of the models it serves in the first, DeepSeek refuses a chat without the second, and Ollama asks for the third.
	for field in ["reasoning_details", "reasoning_content", "thinking"] {
		if let Some(value) = turn.received.get(field).filter(|v| !v.is_null()) {
			message[field] = value.clone();
		}
	}
	Some(message)
}

/// A tool's result as it goes back into the conversation.
pub fn tool_message(dialect: Dialect, call: &Call, text: &str, is_error: bool) -> Value {
	match dialect {
		Dialect::Ollama => json!({"role": "tool", "tool_name": call.name, "content": text}),
		Dialect::OpenAi => json!({"role": "tool", "tool_call_id": call.id, "content": text}),
		Dialect::Responses => json!({"type": "function_call_output", "call_id": call.id, "output": text}),
		Dialect::Anthropic => json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call.id, "content": text, "is_error": is_error}]}),
	}
}

/// Puts everything before the question at `asked` into one plain message of questions and answers, and starts that question again.
/// Editing the history in place won't do: providers seal parts of it, and refuse them once anything before them has changed.
/// False when there was nothing left to shorten.
fn sum_up(messages: &mut Vec<Value>, asked: usize) -> bool {
	let first = usize::from(messages.first().is_some_and(|m| m["role"] == "system"));
	let account = |m: &Value| m["content"].as_str().and_then(|c| c.strip_prefix(EARLIER)).map(|c| c.trim().to_string());
	let earlier = &messages[first..asked];
	if earlier.is_empty() || (earlier.len() == 1 && account(&earlier[0]).is_some()) {
		return false;
	}
	let said = earlier.iter().filter_map(|m| {
		let text = message_text(m);
		let text = text.trim();
		match m["role"].as_str()? {
			_ if text.is_empty() => None,
			"user" => Some(account(m).unwrap_or_else(|| format!("Operator: {text}"))),
			"assistant" => Some(format!("You: {text}")),
			_ => None,
		}
	});
	let said = said.collect::<Vec<_>>().join("\n\n");
	let mut start = said.len().saturating_sub(MAX_EARLIER);
	while !said.is_char_boundary(start) {
		start += 1;
	}
	let question = messages[asked].clone();
	messages.truncate(first);
	messages.push(json!({"role": "user", "content": format!("{EARLIER}\n\n{}", &said[start..])}));
	messages.push(question);
	true
}

fn is_tool_results(message: &Value) -> bool {
	message["role"] == "user" && message["content"].as_array().is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(|b| b["type"] == "tool_result"))
}

/// Adds a message, or the items of a Responses answer; Anthropic wants all of one turn's tool results in a single user message.
fn add_message(messages: &mut Vec<Value>, dialect: Dialect, message: Value) {
	if let Value::Array(items) = message {
		messages.extend(items);
		return;
	}
	if dialect == Dialect::Anthropic && is_tool_results(&message) {
		if let Some(last) = messages.last_mut().filter(|last| is_tool_results(last)) {
			let blocks = message["content"].as_array().cloned().unwrap_or_default();
			if let Some(held) = last["content"].as_array_mut() {
				held.extend(blocks);
				return;
			}
		}
	}
	messages.push(message);
}

/// The headers that carry the key, in the form each dialect wants.
fn auth_headers(dialect: Dialect, key: Option<&str>) -> Vec<(&'static str, String)> {
	let key = key.filter(|k| !k.is_empty());
	match dialect {
		Dialect::Anthropic => key.map(|k| ("x-api-key", k.to_string())).into_iter().chain([("anthropic-version", ANTHROPIC_VERSION.to_string())]).collect(),
		Dialect::Ollama | Dialect::OpenAi | Dialect::Responses => key.map(|k| ("authorization", format!("Bearer {k}"))).into_iter().collect(),
	}
}

/// The error text a server put in its answer, on one short line, without the key.
fn server_said(body: &[u8], key: Option<&str>) -> String {
	let Ok(v) = serde_json::from_slice::<Value>(body) else { return String::new() };
	let mut said = v.pointer("/error/message").or_else(|| v.get("error")).or_else(|| v.get("message")).and_then(Value::as_str).unwrap_or("").to_string();
	if let Some(key) = key.filter(|k| !k.is_empty()) {
		said = said.replace(key, "[key]");
	}
	let said: String = said.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(200).collect();
	if said.is_empty() { said } else { format!(": {said}") }
}

async fn read_capped(mut resp: reqwest::Response, timeout: Duration) -> Result<Vec<u8>, String> {
	let mut body = Vec::new();
	while let Some(chunk) = resp.chunk().await.map_err(|e| transport_error(&e, timeout))? {
		body.extend_from_slice(&chunk);
		if body.len() > MAX_BODY {
			return Err(TOO_LARGE.into());
		}
	}
	Ok(body)
}

fn transport_error(e: &reqwest::Error, timeout: Duration) -> String {
	if e.is_timeout() {
		format!("No answer from the model's server after {} seconds.", timeout.as_secs())
	} else if e.is_connect() {
		UNREACHABLE.into()
	} else {
		"The connection to the model's server failed.".into()
	}
}

/// A client that never follows a redirect, so a key goes only where it was sent.
fn http_client(timeout: Duration) -> Result<reqwest::Client, String> {
	reqwest::Client::builder()
		.timeout(timeout)
		.connect_timeout(Duration::from_secs(10))
		.redirect(reqwest::redirect::Policy::none())
		.build()
		.map_err(|_| "Couldn't set up the connection to the model.".to_string())
}

/// One request to an https server, whose certificate says who answers: a POST with a body, a GET without.
async fn remote(client: &reqwest::Client, url: &str, body: Option<Vec<u8>>, headers: &[(&'static str, String)], timeout: Duration) -> Result<(u16, Vec<u8>), String> {
	let mut request = match body {
		Some(bytes) => client.post(url).header(reqwest::header::CONTENT_TYPE, "application/json").body(bytes),
		None => client.get(url),
	}
	.timeout(timeout);
	for (name, value) in headers {
		let mut value = reqwest::header::HeaderValue::from_str(value).map_err(|_| "Couldn't write the request.".to_string())?;
		value.set_sensitive(true);
		request = request.header(*name, value);
	}
	let resp = request.send().await.map_err(|e| transport_error(&e, timeout))?;
	let status = resp.status().as_u16();
	Ok((status, read_capped(resp, timeout).await?))
}

/// Sends one request and reads the JSON answer; errors are readable and never carry the key.
pub async fn post(client: &reqwest::Client, target: &Target, key: Option<&str>, body: &Value, check: PeerCheck) -> Result<Value, String> {
	let bytes = serde_json::to_vec(body).map_err(|_| "Couldn't write the request.".to_string())?;
	let url = request_url(target);
	let plain_http = reqwest::Url::parse(&url).map_err(|_| "That isn't a web address.".to_string())?.scheme() == "http";
	let headers = auth_headers(target.dialect, key);
	let (status, body) = match plain_http {
		true => local_request(&url, Some(bytes), &headers, LOCAL_TIMEOUT, check).await.map_err(String::from)?,
		false => remote(client, &url, Some(bytes), &headers, REQUEST_TIMEOUT).await?,
	};
	if status == 401 || status == 403 {
		let what = if key.is_some() { "the API key" } else { "the request" };
		return Err(format!("The model's server refused {what} ({status}){}. Add the key again.", server_said(&body, key)));
	}
	if !(200..300).contains(&status) {
		let raw = String::from_utf8_lossy(&body).to_ascii_lowercase();
		if TOO_LONG_SAID.iter().any(|words| raw.contains(words)) {
			return Err(TOO_LONG.into());
		}
		return Err(format!("The model's server answered {status}{}.", server_said(&body, key)));
	}
	serde_json::from_slice(&body).map_err(|_| "The model's server didn't answer with JSON.".to_string())
}

/// Runs one tool call the way the MCP server would, so refusals read the same.
async fn run_call(call: &Call, allowed: &[&'static Tool], run: &Runner) -> (String, bool) {
	match &call.args {
		Some(args) => call_tool(&call.name, args.clone(), allowed, |t, a| run(t, a)).await,
		None => (format!("The arguments for {} weren't a JSON object, so it didn't run.", call.name), true),
	}
}

/// The context one conversation needs.
struct Conversation {
	client: reqwest::Client,
	target: Target,
	key: Option<String>,
	tools: Value,
	allowed: Vec<&'static Tool>,
	run: Runner,
	messages: Vec<Value>,
}

impl Conversation {
	/// Sends the conversation as it stands.
	async fn send(&self) -> Result<Value, String> {
		let body = request_body(&self.target, &self.messages, &self.tools);
		post(&self.client, &self.target, self.key.as_deref(), &body, check_peer).await
	}

	/// Answers one question, calling tools as the model asks, at most MAX_ROUNDS times.
	async fn answer(&mut self, question: String, events: &mpsc::UnboundedSender<AgentEvent>) -> Result<(), String> {
		let dialect = self.target.dialect;
		add_message(&mut self.messages, dialect, json!({"role": "user", "content": question}));
		let mut asked = self.messages.len() - 1;
		for round in 0..MAX_ROUNDS {
			let answer = self.send().await;
			if answer.as_ref().is_err_and(|e| e == TOO_LONG) {
				if sum_up(&mut self.messages, asked) {
					asked = self.messages.len() - 1;
					continue;
				}
				// Left in, it would make every later question too long as well.
				self.messages.truncate(asked);
			}
			let turn = parse_turn(dialect, &answer?, round)?;
			if let Some(message) = assistant_message(dialect, &turn) {
				add_message(&mut self.messages, dialect, message);
			}
			if !turn.text.trim().is_empty() {
				let _ = events.send(AgentEvent::Text(turn.text.clone()));
			}
			if let Some(why) = turn.cut {
				return Err(why.into());
			}
			if turn.calls.is_empty() {
				return if turn.text.trim().is_empty() { Err(EMPTY.into()) } else { Ok(()) };
			}
			for call in &turn.calls {
				let _ = events.send(AgentEvent::ToolUse { id: call.id.clone(), name: call.name.clone() });
				let (text, is_error) = run_call(call, &self.allowed, &self.run).await;
				add_message(&mut self.messages, dialect, tool_message(dialect, call, &text, is_error));
				let _ = events.send(AgentEvent::ToolResult { id: call.id.clone(), text, is_error });
			}
		}
		Err(format!("The model asked for tools {MAX_ROUNDS} times without answering, so it was stopped."))
	}
}

/// One conversation with a model; dropping it stops any request on its way.
pub struct LlmSession {
	input: mpsc::UnboundedSender<String>,
	task: JoinHandle<()>,
}

impl LlmSession {
	pub fn start(target: Target, key: Option<String>, run: Runner, perms: Vec<String>, token_name: &str) -> Result<(LlmSession, mpsc::UnboundedReceiver<AgentEvent>), String> {
		let client = http_client(REQUEST_TIMEOUT)?;
		let messages = vec![json!({"role": "system", "content": system_prompt(token_name, &perms)})];
		let mut conversation = Conversation { client, target, key, tools: tools_json(&perms), allowed: allowed(&perms), run, messages };
		let (input, mut questions) = mpsc::unbounded_channel::<String>();
		let (events_tx, events) = mpsc::unbounded_channel();
		let task = tokio::spawn(async move {
			while let Some(question) = questions.recv().await {
				let error = conversation.answer(question, &events_tx).await.err();
				if events_tx.send(AgentEvent::Done { error }).is_err() {
					return;
				}
			}
		});
		Ok((LlmSession { input, task }, events))
	}
}

impl Backend for LlmSession {
	fn ask(&self, text: &str) {
		let _ = self.input.send(text.to_string());
	}

	fn exited(&self) -> bool {
		self.task.is_finished()
	}
}

impl Drop for LlmSession {
	fn drop(&mut self) {
		self.task.abort();
	}
}

/// Whether an endpoint's address is safe to send questions and a key to: https, or plain http on this computer only.
pub fn check_base_url(url: &str) -> Result<(), String> {
	let parsed = reqwest::Url::parse(url.trim()).map_err(|_| "That isn't a web address.".to_string())?;
	if !parsed.username().is_empty() || parsed.password().is_some() {
		return Err("Put the key in the API key field, not in the address.".into());
	}
	let host = parsed.host_str().unwrap_or("");
	let loopback = host == "localhost" || host.trim_matches(|c| c == '[' || c == ']').parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback());
	match parsed.scheme() {
		"https" if !host.is_empty() => Ok(()),
		"http" if loopback => Ok(()),
		"http" => Err("Use https:// for a server that isn't on this computer.".into()),
		_ => Err("The address must start with https://.".into()),
	}
}

#[derive(serde::Serialize, serde::Deserialize)]
struct SavedEndpoints {
	endpoints: Vec<Endpoint>,
}

/// Where saved endpoints live; their keys never do.
pub fn endpoints_path() -> Option<std::path::PathBuf> {
	dirs::config_dir().map(|dir| dir.join("lsp-server-gui").join("assistant.json"))
}

/// The saved endpoints; a missing or broken file, an address the form would refuse, or an id used twice, reads as none.
pub fn load_endpoints_from(path: &std::path::Path) -> Vec<Endpoint> {
	let saved = std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str::<SavedEndpoints>(&text).ok());
	let endpoints = saved.map(|s| s.endpoints).unwrap_or_default();
	let address = |url: &str| url.trim().trim_end_matches('/').to_string();
	// The form only makes a preset's endpoint at the preset's own address.
	let honest = |e: &Endpoint| crate::assistant::preset(e.provider).is_none_or(|p| address(&e.base_url) == address(p.base_url));
	// The form never reuses an id; twins would share one stored key.
	let once = |e: &Endpoint| endpoints.iter().filter(|other| other.id == e.id).count() == 1;
	endpoints.iter().filter(|e| check_base_url(&e.base_url).is_ok() && honest(e) && once(e)).cloned().collect()
}

pub fn save_endpoints_to(path: &std::path::Path, endpoints: &[Endpoint]) -> Result<(), String> {
	let text = serde_json::to_string_pretty(&SavedEndpoints { endpoints: endpoints.to_vec() }).map_err(|_| "Couldn't write the endpoints.".to_string())?;
	if let Some(dir) = path.parent() {
		std::fs::create_dir_all(dir).map_err(|e| format!("Couldn't save the endpoints: {e}"))?;
	}
	std::fs::write(path, text).map_err(|e| format!("Couldn't save the endpoints: {e}"))
}

#[cfg_attr(test, allow(dead_code))]
pub fn load_endpoints() -> Vec<Endpoint> {
	endpoints_path().map(|path| load_endpoints_from(&path)).unwrap_or_default()
}

pub fn save_endpoints(endpoints: &[Endpoint]) -> Result<(), String> {
	save_endpoints_to(&endpoints_path().ok_or("There's no settings folder on this computer.")?, endpoints)
}

/// The model ids in a provider's /models answer, without the ones that can't chat with tools.
pub fn model_ids(provider: Provider, body: &Value) -> Vec<String> {
	let mut ids: Vec<String> = body
		.get("data")
		.and_then(Value::as_array)
		.into_iter()
		.flatten()
		.filter(|m| provider != Provider::OpenRouter || m.get("supported_parameters").and_then(Value::as_array).is_none_or(|p| p.iter().any(|p| p == "tools")))
		.filter_map(|m| m.get("id").and_then(Value::as_str))
		.map(|id| id.strip_prefix("models/").unwrap_or(id).to_string())
		.filter(|id| !id.is_empty() && !(matches!(provider, Provider::OpenAi | Provider::Gemini) && NOT_CHAT.iter().any(|w| id.contains(w))))
		.collect();
	ids.sort();
	ids.dedup();
	ids
}

/// The models a provider lists for this key; errors never carry the key.
async fn fetch_models(provider: Provider, base_url: &str, key: &str, check: PeerCheck) -> Result<Vec<String>, String> {
	let base = base_url.trim().trim_end_matches('/');
	let url = match provider {
		Provider::Anthropic => format!("{base}/models?limit=1000"),
		_ => format!("{base}/models"),
	};
	let headers = auth_headers(dialect_of(provider), Some(key));
	let plain_http = reqwest::Url::parse(&url).map_err(|_| "That isn't a web address.".to_string())?.scheme() == "http";
	let (status, body) = match plain_http {
		true => local_request(&url, None, &headers, MODELS_TIMEOUT, check).await.map_err(String::from)?,
		false => remote(&http_client(MODELS_TIMEOUT)?, &url, None, &headers, MODELS_TIMEOUT).await?,
	};
	if status == 401 || status == 403 {
		return Err(format!("The provider refused the key ({status})."));
	}
	if !(200..300).contains(&status) {
		return Err(format!("Couldn't load the models ({status}){}.", server_said(&body, Some(key))));
	}
	let body: Value = serde_json::from_slice(&body).map_err(|_| "The model's server didn't answer with JSON.".to_string())?;
	let ids = model_ids(provider, &body);
	if ids.is_empty() {
		return Err("The provider listed no models for this key.".into());
	}
	Ok(ids)
}

pub async fn list_models(provider: Provider, base_url: &str, key: &str) -> Result<Vec<String>, String> {
	fetch_models(provider, base_url, key, check_peer).await
}

/// Ollama's models on this computer, each with whether it can use tools.
pub async fn ollama_models(base: &str) -> Ollama {
	probe(base, check_peer).await
}

async fn probe(base: &str, check: PeerCheck) -> Ollama {
	let base = base.trim_end_matches('/');
	let tags = match local_request(&format!("{base}/api/tags"), None, &[], PROBE_TIMEOUT, check).await {
		Ok((200, body)) => serde_json::from_slice::<Value>(&body).ok(),
		Err(LocalFail::Untrusted) => return Ollama::Untrusted,
		_ => None,
	};
	let Some(tags) = tags else { return Ollama::NotRunning };
	let names: Vec<String> = tags.get("models").and_then(Value::as_array).into_iter().flatten().filter(|m| !runs_elsewhere(m)).filter_map(|m| m.get("name").and_then(Value::as_str)).map(str::to_string).collect();
	let shows = names.iter().map(|name| {
		let url = format!("{base}/api/show");
		let body = json!({"model": name}).to_string().into_bytes();
		async move {
			let show = match local_request(&url, Some(body), &[], PROBE_TIMEOUT, check).await {
				Ok((200, body)) => serde_json::from_slice::<Value>(&body).ok(),
				_ => None,
			};
			show.and_then(|s| s.get("capabilities").and_then(Value::as_array).map(|c| c.iter().any(|c| c == "tools"))).unwrap_or(false)
		}
	});
	let tools = futures_util::future::join_all(shows).await;
	Ollama::Models(names.into_iter().zip(tools).collect())
}

/// An Ollama model that Ollama only relays to another host (its cloud models), so node data would leave this computer.
fn runs_elsewhere(model: &Value) -> bool {
	let set = |field: &str| model.get(field).and_then(Value::as_str).is_some_and(|v| !v.is_empty());
	let name = model.get("name").and_then(Value::as_str).unwrap_or("");
	set("remote_host") || set("remote_model") || name.ends_with("-cloud") || name.ends_with(":cloud")
}

/// Why a server on this computer gave no answer.
#[derive(Debug, PartialEq, Eq)]
pub enum LocalFail {
	NotRunning,
	/// The account answering isn't this user, root or Ollama's, or the kernel didn't say which it is.
	Untrusted,
	Failed(String),
}

impl From<LocalFail> for String {
	fn from(fail: LocalFail) -> String {
		match fail {
			LocalFail::NotRunning => UNREACHABLE.into(),
			LocalFail::Untrusted => "Another account on this computer is answering on that port, so the assistant won't send it anything.".into(),
			LocalFail::Failed(text) => text,
		}
	}
}

/// Says whether a connection's answering account may be sent to; None while the kernel doesn't list it yet.
pub type PeerCheck = fn(&tokio::net::TcpStream) -> Option<Result<(), LocalFail>>;

fn broken() -> LocalFail {
	LocalFail::Failed("The connection to the model's server failed.".into())
}

/// One request to a plain-http server on this computer, over a connection whose answering account is checked before anything is sent.
pub async fn local_request(url: &str, body: Option<Vec<u8>>, headers: &[(&'static str, String)], timeout: Duration, check: PeerCheck) -> Result<(u16, Vec<u8>), LocalFail> {
	let parsed = reqwest::Url::parse(url).map_err(|_| LocalFail::Failed("That isn't a web address.".into()))?;
	let (Some(host), Some(port)) = (parsed.host_str(), parsed.port_or_known_default()) else { return Err(LocalFail::Failed("That isn't a web address.".into())) };
	let path = match parsed.query() {
		Some(query) => format!("{}?{query}", parsed.path()),
		None => parsed.path().to_string(),
	};
	let exchange = async {
		let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.trim_matches(['[', ']']), port)).await.map_err(|_| LocalFail::NotRunning)?.filter(|a| a.ip().is_loopback()).collect();
		if addrs.is_empty() {
			return Err(LocalFail::Failed("Use https:// for a server that isn't on this computer.".into()));
		}
		let mut stream = None;
		for addr in addrs {
			if let Ok(connected) = tokio::net::TcpStream::connect(addr).await {
				stream = Some(connected);
				break;
			}
		}
		let stream = stream.ok_or(LocalFail::NotRunning)?;
		let mut verdict = None;
		for _ in 0..5 {
			verdict = check(&stream);
			if verdict.is_some() {
				break;
			}
			tokio::time::sleep(Duration::from_millis(10)).await;
		}
		verdict.unwrap_or(Err(LocalFail::Untrusted))?;
		let (mut sender, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(stream)).await.map_err(|_| broken())?;
		let mut request = hyper::Request::builder().method(if body.is_some() { "POST" } else { "GET" }).uri(path).header(hyper::header::HOST, format!("{host}:{port}"));
		if body.is_some() {
			request = request.header(hyper::header::CONTENT_TYPE, "application/json");
		}
		for (name, value) in headers {
			request = request.header(*name, value);
		}
		let request = request.body(http_body_util::Full::new(bytes::Bytes::from(body.unwrap_or_default()))).map_err(|_| LocalFail::Failed("Couldn't write the request.".into()))?;
		let answer = async move {
			use http_body_util::BodyExt;
			let resp = sender.send_request(request).await.map_err(|_| broken())?;
			let status = resp.status().as_u16();
			let mut body = resp.into_body();
			let mut out = Vec::new();
			while let Some(frame) = body.frame().await {
				if let Some(data) = frame.map_err(|_| broken())?.data_ref() {
					out.extend_from_slice(data);
					if out.len() > MAX_BODY {
						return Err(LocalFail::Failed(TOO_LARGE.into()));
					}
				}
			}
			Ok((status, out))
		};
		let (mut conn, mut answer) = (std::pin::pin!(conn), std::pin::pin!(answer));
		tokio::select! {
			done = &mut answer => done,
			_ = &mut conn => answer.await,
		}
	};
	tokio::time::timeout(timeout, exchange).await.map_err(|_| LocalFail::Failed(format!("No answer from the model's server after {} seconds.", timeout.as_secs())))?
}

/// Whether an account may be sent questions: this user, root, or the account Ollama's installer makes.
pub fn trusted_uid(uid: u32, me: u32, ollama: Option<u32>) -> bool {
	uid == me || uid == 0 || Some(uid) == ollama
}

/// An account's uid from /etc/passwd text.
pub fn passwd_uid(passwd: &str, name: &str) -> Option<u32> {
	passwd.lines().find_map(|line| {
		let fields: Vec<&str> = line.split(':').collect();
		(fields.first() == Some(&name)).then(|| fields.get(2)?.parse().ok()).flatten()
	})
}

/// IPv4 addresses mapped into IPv6 compare as IPv4.
fn plain(addr: SocketAddr) -> SocketAddr {
	match addr.ip() {
		IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(addr, |v4| SocketAddr::new(v4.into(), addr.port())),
		IpAddr::V4(_) => addr,
	}
}

/// An address as /proc/net/tcp prints it: the address as native-endian 32-bit words in hex, a colon, the port in hex.
fn proc_addr(text: &str) -> Option<SocketAddr> {
	let (ip, port) = text.split_once(':')?;
	let mut bytes = Vec::with_capacity(16);
	for word in ip.as_bytes().chunks(8) {
		bytes.extend_from_slice(&u32::from_str_radix(std::str::from_utf8(word).ok()?, 16).ok()?.to_ne_bytes());
	}
	let ip = match bytes.len() {
		4 => IpAddr::from(<[u8; 4]>::try_from(bytes).ok()?),
		16 => IpAddr::from(<[u8; 16]>::try_from(bytes).ok()?),
		_ => return None,
	};
	Some(plain(SocketAddr::new(ip, u16::from_str_radix(port, 16).ok()?)))
}

/// The account that owns the server's end of one connection, from /proc/net/tcp and tcp6 text.
pub fn connection_owner(tables: &str, server: SocketAddr, client: SocketAddr) -> Option<u32> {
	let (server, client) = (plain(server), plain(client));
	tables.lines().find_map(|line| {
		let fields: Vec<&str> = line.split_whitespace().collect();
		let ends = (proc_addr(fields.get(1)?)?, proc_addr(fields.get(2)?)?);
		(ends == (server, client)).then(|| fields.get(7)?.parse().ok()).flatten()
	})
}

/// Who answers this connection, from the kernel's own table; Linux only, elsewhere there's no cheap check.
pub fn check_peer(stream: &tokio::net::TcpStream) -> Option<Result<(), LocalFail>> {
	#[cfg(target_os = "linux")]
	{
		use std::os::unix::fs::MetadataExt;
		let (Ok(client), Ok(server)) = (stream.local_addr(), stream.peer_addr()) else { return Some(Err(LocalFail::Untrusted)) };
		let Ok(me) = std::fs::metadata("/proc/self").map(|m| m.uid()) else { return Some(Err(LocalFail::Untrusted)) };
		let tables: String = ["/proc/net/tcp", "/proc/net/tcp6"].iter().filter_map(|p| std::fs::read_to_string(p).ok()).collect::<Vec<_>>().join("\n");
		let uid = connection_owner(&tables, server, client)?;
		let ollama = std::fs::read_to_string("/etc/passwd").ok().and_then(|p| passwd_uid(&p, "ollama"));
		return Some(if trusted_uid(uid, me, ollama) { Ok(()) } else { Err(LocalFail::Untrusted) });
	}
	#[allow(unreachable_code)]
	{
		let _ = stream;
		Some(Ok(()))
	}
}

#[cfg(test)]
mod tests {
	use std::sync::{Arc, Mutex};

	use axum::body::Bytes;
	use axum::extract::State;
	use axum::http::{HeaderMap, StatusCode};
	use axum::routing::{get, post};

	use super::*;
	use crate::tools::TOOLS;

	/// A fake model server: each request gets the next scripted reply, and what it was sent is kept.
	#[derive(Default)]
	struct Fake {
		replies: Mutex<Vec<(u16, String)>>,
		seen: Mutex<Vec<(HeaderMap, Value, String)>>,
	}

	async fn reply(State(fake): State<Arc<Fake>>, uri: axum::http::Uri, headers: HeaderMap, body: Bytes) -> (StatusCode, String) {
		fake.seen.lock().unwrap().push((headers, serde_json::from_slice(&body).unwrap_or(Value::Null), uri.to_string()));
		let next = fake.replies.lock().unwrap().pop();
		match next {
			Some((0, _)) => {
				tokio::time::sleep(Duration::from_secs(60)).await;
				(StatusCode::OK, String::new())
			},
			Some((status, text)) => (StatusCode::from_u16(status).unwrap(), text),
			None => (StatusCode::INTERNAL_SERVER_ERROR, "{}".into()),
		}
	}

	async fn serve(replies: Vec<(u16, String)>) -> (String, Arc<Fake>) {
		let fake = Arc::new(Fake { replies: Mutex::new(replies.into_iter().rev().collect()), ..Default::default() });
		let app = axum::Router::new().route("/v1/chat/completions", post(reply)).route("/v1/responses", post(reply)).route("/v1/messages", post(reply)).route("/v1/models", get(reply)).route("/api/chat", post(reply)).with_state(fake.clone());
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		(format!("http://{addr}"), fake)
	}

	fn openai_text(text: &str) -> (u16, String) {
		(200, json!({"choices": [{"message": {"role": "assistant", "content": text}}]}).to_string())
	}

	fn openai_call(id: &str, name: &str, args: &str) -> (u16, String) {
		(200, json!({"choices": [{"message": {"role": "assistant", "content": null, "tool_calls": [{"id": id, "type": "function", "function": {"name": name, "arguments": args}}]}}]}).to_string())
	}

	fn tool(name: &str) -> &'static Tool {
		TOOLS.iter().find(|t| t.name == name).unwrap()
	}

	fn perms(tools: &[&str]) -> Vec<String> {
		tools.iter().map(|t| crate::state::permission_for(tool(t).route).to_string()).collect()
	}

	/// A runner that says which tool ran with which arguments, and counts its calls.
	fn runner(calls: Arc<Mutex<Vec<String>>>) -> Runner {
		Arc::new(move |t: &'static Tool, args: Value| {
			calls.lock().unwrap().push(t.name.to_string());
			Box::pin(async move { Ok(format!("{} with {args}", t.name)) })
		})
	}

	fn openai(base: &str) -> Target {
		Target { base_url: format!("{base}/v1"), model: "gpt-test".into(), dialect: Dialect::OpenAi }
	}

	fn anthropic(base: &str) -> Target {
		Target { base_url: format!("{base}/v1"), model: "claude-x".into(), dialect: Dialect::Anthropic }
	}

	fn anthropic_reply(content: Value) -> (u16, String) {
		(200, json!({"type": "message", "role": "assistant", "content": content}).to_string())
	}

	async fn until_done(events: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
		until_done_within(events, 10).await
	}

	async fn until_done_within(events: &mut mpsc::UnboundedReceiver<AgentEvent>, secs: u64) -> Vec<AgentEvent> {
		let mut out = Vec::new();
		loop {
			let event = tokio::time::timeout(Duration::from_secs(secs), events.recv()).await.expect("an event in time").expect("the session is alive");
			let done = matches!(event, AgentEvent::Done { .. });
			out.push(event);
			if done {
				return out;
			}
		}
	}

	#[tokio::test]
	async fn a_tool_call_then_an_answer() {
		let (base, fake) = serve(vec![openai_call("c1", "price", "{}"), openai_text("BTC is $12,345.67.")]).await;
		let ran = Arc::new(Mutex::new(Vec::new()));
		let (session, mut events) = LlmSession::start(openai(&base), None, runner(ran.clone()), perms(&["price"]), "ops").unwrap();
		session.ask("What's the price?");
		let events = until_done(&mut events).await;
		assert_eq!(
			events,
			[
				AgentEvent::ToolUse { id: "c1".into(), name: "price".into() },
				AgentEvent::ToolResult { id: "c1".into(), text: "price with {}".into(), is_error: false },
				AgentEvent::Text("BTC is $12,345.67.".into()),
				AgentEvent::Done { error: None },
			]
		);
		let seen = fake.seen.lock().unwrap();
		let first = &seen[0].1;
		assert_eq!(first["model"], "gpt-test");
		assert_eq!(first["messages"][0]["role"], "system");
		assert!(first["messages"][0]["content"].as_str().unwrap().contains("\"ops\""));
		let names: Vec<&str> = first["tools"].as_array().unwrap().iter().map(|t| t["function"]["name"].as_str().unwrap()).collect();
		let allowed: Vec<&str> = allowed(&perms(&["price"])).iter().map(|t| t.name).collect();
		assert_eq!(names, allowed, "only the tools the token can use");
		assert!(!names.contains(&"ldk_log") && names.contains(&"price"));
		let second = &seen[1].1["messages"];
		let n = second.as_array().unwrap().len();
		assert_eq!(second[n - 2]["tool_calls"][0]["id"], "c1");
		assert_eq!(second[n - 1], json!({"role": "tool", "tool_call_id": "c1", "content": "price with {}"}));
	}

	#[tokio::test]
	async fn follow_ups_keep_the_conversation() {
		let (base, fake) = serve(vec![openai_text("Hello."), openai_text("You asked who I am.")]).await;
		let (session, mut events) = LlmSession::start(openai(&base), None, runner(Default::default()), vec![], "ops").unwrap();
		session.ask("Hi");
		until_done(&mut events).await;
		session.ask("What did I ask?");
		until_done(&mut events).await;
		let roles: Vec<String> = fake.seen.lock().unwrap()[1].1["messages"].as_array().unwrap().iter().map(|m| format!("{}: {}", m["role"].as_str().unwrap(), m["content"].as_str().unwrap_or("").chars().take(5).collect::<String>())).collect();
		assert_eq!(roles[1..], ["user: Hi", "assistant: Hello", "user: What "]);
		assert!(fake.seen.lock().unwrap()[1].1.get("tools").is_none(), "no tools, no tools field");
	}

	#[tokio::test]
	async fn a_locked_tool_or_bad_arguments_are_refused_and_the_loop_goes_on() {
		let (base, _fake) = serve(vec![openai_call("c1", "ldk_log", "{}"), openai_call("c2", "price", "not json"), openai_call("c3", "read_file", "{}"), openai_text("I can't read that log.")]).await;
		let ran = Arc::new(Mutex::new(Vec::new()));
		let (session, mut events) = LlmSession::start(openai(&base), None, runner(ran.clone()), perms(&["price"]), "ops").unwrap();
		session.ask("Show me the LDK log");
		let events = until_done(&mut events).await;
		let results: Vec<(String, bool)> = events.iter().filter_map(|e| if let AgentEvent::ToolResult { text, is_error, .. } = e { Some((text.clone(), *is_error)) } else { None }).collect();
		assert_eq!(results[0], ("This token can't use ldk_log: it needs the admin permission.".to_string(), true));
		assert_eq!(results[1], ("The arguments for price weren't a JSON object, so it didn't run.".to_string(), true));
		assert_eq!(results[2], ("There is no tool called read_file.".to_string(), true));
		assert!(ran.lock().unwrap().is_empty(), "nothing ran");
		assert_eq!(events.last(), Some(&AgentEvent::Done { error: None }));
	}

	#[tokio::test]
	async fn http_errors_end_the_reply_readably() {
		let key = "sk-test-0123456789";
		let cases = [
			((401, json!({"error": {"message": format!("Incorrect API key provided: {key}")}}).to_string()), Some(key), "The model's server refused the API key (401): Incorrect API key provided: [key]. Add the key again."),
			((500, "<html><body>Bad gateway</body></html>".to_string()), None, "The model's server answered 500."),
			((404, json!({"error": "model \"llama9\" not found"}).to_string()), None, "The model's server answered 404: model \"llama9\" not found."),
			((200, "<html>not json</html>".to_string()), None, "The model's server didn't answer with JSON."),
			((200, json!({"choices": []}).to_string()), None, "The model's server answered without a message."),
		];
		for (reply, key, want) in cases {
			let (base, _fake) = serve(vec![reply]).await;
			let (session, mut events) = LlmSession::start(openai(&base), key.map(str::to_string), runner(Default::default()), vec![], "ops").unwrap();
			session.ask("Hi");
			assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: Some(want.to_string()) }));
		}
		let (session, mut events) = LlmSession::start(Target { base_url: "http://127.0.0.1:9".into(), model: "m".into(), dialect: Dialect::OpenAi }, None, runner(Default::default()), vec![], "ops").unwrap();
		session.ask("Hi");
		let last = until_done(&mut events).await.pop().unwrap();
		assert_eq!(last, AgentEvent::Done { error: Some("Couldn't reach the model's server. Check that it's running and the address is right.".into()) });
	}

	#[tokio::test]
	async fn tool_loops_stop_after_eight_rounds() {
		let (base, fake) = serve((0..10).map(|i| openai_call(&format!("c{i}"), "price", "{}")).collect()).await;
		let (session, mut events) = LlmSession::start(openai(&base), None, runner(Default::default()), perms(&["price"]), "ops").unwrap();
		session.ask("Loop");
		let events = until_done(&mut events).await;
		assert_eq!(events.last(), Some(&AgentEvent::Done { error: Some("The model asked for tools 8 times without answering, so it was stopped.".into()) }));
		assert_eq!(fake.seen.lock().unwrap().len(), MAX_ROUNDS);
	}

	#[tokio::test]
	async fn the_key_goes_in_the_header_only() {
		let (base, fake) = serve(vec![openai_text("ok"), openai_text("ok"), openai_text("ok")]).await;
		let (session, mut events) = LlmSession::start(openai(&base), Some("sk-secret-42".into()), runner(Default::default()), vec![], "ops").unwrap();
		session.ask("Hi");
		until_done(&mut events).await;
		let (session2, mut events2) = LlmSession::start(openai(&base), None, runner(Default::default()), vec![], "ops").unwrap();
		session2.ask("Hi");
		until_done(&mut events2).await;
		let client = reqwest::Client::new();
		let (status, _) = remote(&client, &format!("{base}/v1/chat/completions"), Some(b"{}".to_vec()), &auth_headers(Dialect::OpenAi, Some("sk-secret-42")), REQUEST_TIMEOUT).await.unwrap();
		assert_eq!(status, 200, "an https endpoint's path sends the key the same way");
		let seen = fake.seen.lock().unwrap();
		assert_eq!(seen[2].0.get("authorization").unwrap(), "Bearer sk-secret-42");
		assert_eq!(seen[0].0.get("authorization").unwrap(), "Bearer sk-secret-42");
		assert!(!seen[0].1.to_string().contains("sk-secret-42") && !seen[0].2.contains("sk-secret-42"), "{}", seen[0].2);
		assert!(seen[1].0.get("authorization").is_none());
		drop((session, session2));
	}

	#[tokio::test]
	async fn ollama_gets_its_own_form_and_a_bigger_context() {
		let call = json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "price", "arguments": {}}}]}, "done": true}).to_string();
		let text = json!({"message": {"role": "assistant", "content": "BTC is $12,345.67."}, "done": true}).to_string();
		let (base, fake) = serve(vec![(200, call), (200, text)]).await;
		let target = Target { base_url: base, model: "llama3.2:latest".into(), dialect: Dialect::Ollama };
		let (session, mut events) = LlmSession::start(target, None, runner(Default::default()), perms(&["price"]), "ops").unwrap();
		session.ask("Price?");
		let events = until_done(&mut events).await;
		assert_eq!(events[0], AgentEvent::ToolUse { id: "call-0-0".into(), name: "price".into() });
		assert_eq!(events[2], AgentEvent::Text("BTC is $12,345.67.".into()));
		let seen = fake.seen.lock().unwrap();
		assert_eq!(seen[0].1["options"]["num_ctx"], OLLAMA_CONTEXT);
		assert_eq!((&seen[0].1["truncate"], &seen[0].1["shift"]), (&json!(false), &json!(false)), "Ollama must say when a chat doesn't fit, never quietly drop part of it");
		let messages = seen[1].1["messages"].as_array().unwrap();
		assert_eq!(messages[messages.len() - 2]["tool_calls"][0]["function"], json!({"name": "price", "arguments": {}}));
		assert_eq!(messages[messages.len() - 1], json!({"role": "tool", "tool_name": "price", "content": "price with {}"}));
	}

	/// Ollama's own words when a request is longer than the context window.
	fn too_long_for_ollama() -> (u16, String) {
		(400, r#"{"error":"request (17723 tokens) exceeds the available context size (16384 tokens), try increasing it"}"#.to_string())
	}

	#[tokio::test]
	async fn earlier_lookups_make_room_when_a_chat_no_longer_fits() {
		let call = |name: &str| (200, json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": name, "arguments": {}}}]}}).to_string());
		let text = |t: &str| (200, json!({"message": {"role": "assistant", "content": t}}).to_string());
		let (base, fake) = serve(vec![call("price"), text("One."), call("price"), too_long_for_ollama(), call("price"), text("Two.")]).await;
		let (session, mut events) = LlmSession::start(ollama(&base), None, runner(Default::default()), perms(&["price"]), "ops").unwrap();
		session.ask("First?");
		assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: None }));
		session.ask("Second?");
		let second = until_done(&mut events).await;
		assert!(second.contains(&AgentEvent::Text("Two.".into())) && second.last() == Some(&AgentEvent::Done { error: None }), "{second:?}");
		let seen = fake.seen.lock().unwrap();
		let sent = |n: usize| seen[n].1["messages"].as_array().unwrap()[1..].iter().map(|m| m["content"].as_str().unwrap().to_string()).collect::<Vec<_>>();
		let account = format!("{EARLIER}\n\nOperator: First?\n\nYou: One.");
		assert_eq!(sent(4), [account.as_str(), "Second?"], "the question starts again on a plain account of the chat");
		assert_eq!(sent(5), [account.as_str(), "Second?", "", "price with {}"], "with fresh lookups");
	}

	#[test]
	fn a_chats_account_grows_but_stays_short() {
		let user = |t: &str| json!({"role": "user", "content": t});
		let mut messages = vec![json!({"role": "system", "content": "rules"}), user("One?"), json!({"role": "assistant", "content": "1"}), user("Two?")];
		assert!(sum_up(&mut messages, 3));
		assert_eq!(messages.len(), 3);
		assert!(!sum_up(&mut messages, 2), "nothing left to shorten");
		messages.extend([json!({"role": "assistant", "content": "2"}), user("Three?")]);
		assert!(sum_up(&mut messages, 4));
		assert_eq!(messages, [json!({"role": "system", "content": "rules"}), user(&format!("{EARLIER}\n\nOperator: One?\n\nYou: 1\n\nOperator: Two?\n\nYou: 2")), user("Three?")]);
		messages.extend([json!({"role": "assistant", "content": "é".repeat(MAX_EARLIER)}), json!({"role": "assistant", "content": "The end."}), user("Four?")]);
		let asked = messages.len() - 1;
		assert!(sum_up(&mut messages, asked));
		let account = messages[1]["content"].as_str().unwrap();
		assert!(account.starts_with(EARLIER) && account.ends_with("\n\nYou: The end.") && account.len() <= EARLIER.len() + MAX_EARLIER + 10, "{}", account.len());
		let mut first = vec![json!({"role": "system", "content": "rules"}), user("One?")];
		assert!(!sum_up(&mut first, 1), "a first question has nothing before it");
	}

	fn responses(base: &str) -> Target {
		Target { base_url: format!("{base}/v1"), model: "gpt-test".into(), dialect: Dialect::Responses }
	}

	/// OpenAI's current models call tools only through its Responses API.
	#[tokio::test]
	async fn openai_answers_through_its_responses_api() {
		assert_eq!(dialect_of(Provider::OpenAi), Dialect::Responses);
		let thought = json!({"type": "reasoning", "id": "rs_1", "summary": [], "encrypted_content": "SEALED"});
		let used = json!({"type": "function_call", "id": "fc_1", "call_id": "call_1", "name": "price", "arguments": "{}", "status": "completed"});
		let first = json!({"status": "completed", "output": [thought, used]});
		let second = json!({"status": "completed", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Two ", "annotations": []}, {"type": "output_text", "text": "parts."}]}, {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done."}]}]});
		let (base, fake) = serve(vec![(200, first.to_string()), (200, second.to_string())]).await;
		let (session, mut events) = LlmSession::start(responses(&base), Some("sk-test".into()), runner(Default::default()), perms(&["price"]), "ops").unwrap();
		session.ask("Price?");
		assert_eq!(
			until_done(&mut events).await,
			[
				AgentEvent::ToolUse { id: "call_1".into(), name: "price".into() },
				AgentEvent::ToolResult { id: "call_1".into(), text: "price with {}".into(), is_error: false },
				AgentEvent::Text("Two parts.\n\nDone.".into()),
				AgentEvent::Done { error: None },
			]
		);
		let seen = fake.seen.lock().unwrap();
		let (headers, body, uri) = &seen[0];
		assert!(uri.ends_with("/v1/responses"), "{uri}");
		assert_eq!(headers.get("authorization").unwrap(), "Bearer sk-test");
		assert_eq!((&body["store"], &body["input"]), (&json!(false), &json!([{"role": "user", "content": "Price?"}])), "nothing is kept at OpenAI");
		assert!(body["instructions"].as_str().unwrap().contains("\"ops\""));
		let tool = body["tools"].as_array().unwrap().iter().find(|t| t["name"] == "price").unwrap();
		assert_eq!((&tool["type"], &tool["strict"]), (&json!("function"), &json!(false)));
		assert!(tool["parameters"].is_object() && tool.get("function").is_none());
		assert_eq!(seen[1].1["input"], json!([{"role": "user", "content": "Price?"}, thought, used, {"type": "function_call_output", "call_id": "call_1", "output": "price with {}"}]));
	}

	#[tokio::test]
	async fn openai_answers_that_are_cut_declined_or_failed_say_so() {
		let says = |text: &str| json!([{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": text}]}]);
		for (reply, want) in [
			(json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": says("2 sa")}), ("2 sa", Some(CUT_OFF))),
			(json!({"status": "incomplete", "incomplete_details": {"reason": "content_filter"}, "output": says("2 sa")}), ("2 sa", Some(DECLINED))),
			(json!({"status": "failed", "error": {"code": "server_error", "message": "x"}, "output": []}), ("", Some(ENDED_EARLY))),
			(json!({"status": "completed", "output": []}), ("", Some(EMPTY))),
			(json!({"status": "completed", "output": [{"type": "message", "content": [{"type": "refusal", "refusal": "I can't help with that."}]}]}), ("I can't help with that.", None)),
		] {
			let (text, error) = ended(responses, vec![reply.clone()]).await;
			assert_eq!((text.as_str(), error.as_deref()), want, "{reply}");
		}
		let cut = json!({"status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "output": [{"type": "reasoning", "id": "rs_1"}, {"type": "message", "content": [{"type": "output_text", "text": "Half"}]}, {"type": "function_call", "call_id": "c", "name": "price", "arguments": "{"}]});
		let turn = parse_turn(Dialect::Responses, &cut, 0).unwrap();
		assert!(turn.calls.is_empty());
		assert_eq!(assistant_message(Dialect::Responses, &turn), Some(json!({"role": "assistant", "content": "Half"})), "only its text goes back");
	}

	/// Each provider words it its own way.
	#[tokio::test]
	async fn every_provider_can_say_a_chat_is_too_long() {
		let said = |message: &str| (400, json!({"error": {"type": "invalid_request_error", "message": message}}).to_string());
		let coded = (400, json!({"error": {"code": "context_length_exceeded", "message": "Too big."}}).to_string());
		let claude_call = anthropic_reply(json!([{"type": "thinking", "thinking": "", "signature": "SEALED"}, {"type": "tool_use", "id": "t1", "name": "price", "input": {}}]));
		let claude_text = anthropic_reply(json!([{"type": "text", "text": "One."}]));
		let gpt_call = (200, json!({"status": "completed", "output": [{"type": "reasoning", "id": "r1", "encrypted_content": "SEALED"}, {"type": "function_call", "call_id": "c1", "name": "price", "arguments": "{}"}]}).to_string());
		let gpt_text = (200, json!({"status": "completed", "output": [{"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "One."}]}]}).to_string());
		for (target, call, text, refused) in [
			(anthropic as fn(&str) -> Target, claude_call, claude_text, said("prompt is too long: 210000 tokens > 200000 maximum")),
			(responses, gpt_call, gpt_text, said("Your input exceeds the context window of this model.")),
			(openai, openai_call("c1", "price", "{}"), openai_text("One."), coded),
		] {
			let (base, fake) = serve(vec![call, text.clone(), refused, text]).await;
			let (session, mut events) = LlmSession::start(target(&base), None, runner(Default::default()), perms(&["price"]), "ops").unwrap();
			for question in ["First?", "Second?"] {
				session.ask(question);
				assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: None }), "{question}");
			}
			let sent = fake.seen.lock().unwrap()[3].1.to_string();
			assert!(sent.contains("Operator: First?\\n\\nYou: One.") && sent.contains("Second?"), "{sent}");
			// Claude refuses its sealed thinking once the lookups before it have changed.
			assert!(!sent.contains("price with") && !sent.contains("SEALED"), "{sent}");
		}
	}

	#[test]
	fn openrouter_may_not_shorten_a_chat_on_its_own() {
		let at = |base_url: &str| request_body(&Target { base_url: base_url.into(), model: "m".into(), dialect: Dialect::OpenAi }, &[], &json!([]));
		assert_eq!(at(crate::assistant::preset(Provider::OpenRouter).unwrap().base_url)["plugins"], json!([{"id": "context-compression", "enabled": false}]));
		assert!(at("https://api.example.com/v1").get("plugins").is_none());
	}

	#[tokio::test]
	async fn a_question_that_does_not_fit_says_so_and_the_chat_goes_on() {
		let call = (200, json!({"message": {"role": "assistant", "content": "", "tool_calls": [{"function": {"name": "price", "arguments": {}}}]}}).to_string());
		let text = (200, json!({"message": {"role": "assistant", "content": "Fine."}}).to_string());
		let (base, fake) = serve(vec![call, too_long_for_ollama(), text]).await;
		let (session, mut events) = LlmSession::start(ollama(&base), None, runner(Default::default()), perms(&["price"]), "ops").unwrap();
		session.ask("Everything?");
		assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: Some(TOO_LONG.into()) }));
		assert_eq!(fake.seen.lock().unwrap().len(), 2, "nothing earlier could make room, so it wasn't tried again");
		session.ask("Less?");
		assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: None }));
		let messages = fake.seen.lock().unwrap()[2].1["messages"].clone();
		let after_the_prompt: Vec<&str> = messages.as_array().unwrap()[1..].iter().map(|m| m["content"].as_str().unwrap()).collect();
		assert_eq!(after_the_prompt, ["Less?"], "what didn't fit isn't sent again");
	}

	/// Gemini refuses a call that comes back without its signature, and Claude loses its own reasoning.
	#[test]
	fn calls_go_back_with_the_signatures_they_came_with() {
		let signed = json!({"google": {"thought_signature": "SIG"}});
		let body = json!({"choices": [{"finish_reason": "tool_calls", "message": {"role": "assistant", "content": null, "reasoning_details": [{"type": "reasoning.encrypted", "data": "R"}], "tool_calls": [
			{"id": "c1", "type": "function", "function": {"name": "price", "arguments": "{}"}, "extra_content": signed},
			{"type": "function", "function": {"name": "node_info", "arguments": {}}}]}}]});
		let back = assistant_message(Dialect::OpenAi, &parse_turn(Dialect::OpenAi, &body, 3).unwrap()).unwrap();
		assert_eq!(back["tool_calls"][0], json!({"id": "c1", "type": "function", "function": {"name": "price", "arguments": "{}"}, "extra_content": signed}));
		assert_eq!(back["tool_calls"][1], json!({"id": "call-3-1", "type": "function", "function": {"name": "node_info", "arguments": "{}"}}));
		assert_eq!(back["reasoning_details"], json!([{"type": "reasoning.encrypted", "data": "R"}]));
		// DeepSeek wants its reasoning back on every answer, also one without calls.
		let plain = json!({"choices": [{"finish_reason": "stop", "message": {"role": "assistant", "content": "Hi.", "reasoning_content": "Hm."}}]});
		assert_eq!(assistant_message(Dialect::OpenAi, &parse_turn(Dialect::OpenAi, &plain, 0).unwrap()), Some(json!({"role": "assistant", "content": "Hi.", "reasoning_content": "Hm."})));
		let ollama = json!({"message": {"role": "assistant", "content": "", "thinking": "Hm.", "tool_calls": [{"function": {"name": "price", "arguments": {}}}]}});
		assert_eq!(assistant_message(Dialect::Ollama, &parse_turn(Dialect::Ollama, &ollama, 0).unwrap()).unwrap()["thinking"], "Hm.");

		let thinking = json!({"type": "thinking", "thinking": "", "signature": "SIG"});
		let used = json!({"type": "tool_use", "id": "t1", "name": "price", "input": {}});
		let claude = |reason: &str, content: Value| assistant_message(Dialect::Anthropic, &parse_turn(Dialect::Anthropic, &json!({"stop_reason": reason, "content": content}), 0).unwrap());
		assert_eq!(claude("tool_use", json!([thinking, {"type": "text", "text": "Checking."}, used])).unwrap()["content"], json!([thinking, {"type": "text", "text": "Checking."}, used]));
		assert_eq!(claude("max_tokens", json!([thinking, {"type": "text", "text": "Half"}, used])).unwrap()["content"], json!([{"type": "text", "text": "Half"}]), "a cut answer's last block may be half sent");
		assert_eq!(claude("end_turn", json!([thinking, {"type": "text", "text": " "}])), None, "thinking alone isn't an answer to send back");
	}

	#[tokio::test]
	async fn dropping_the_session_stops_the_request() {
		let (base, fake) = serve(vec![(0, String::new())]).await;
		let (session, mut events) = LlmSession::start(openai(&base), None, runner(Default::default()), vec![], "ops").unwrap();
		session.ask("Hi");
		tokio::time::timeout(Duration::from_secs(10), async {
			while fake.seen.lock().unwrap().is_empty() {
				tokio::time::sleep(Duration::from_millis(10)).await;
			}
		})
		.await
		.expect("the request reached the server");
		drop(session);
		let closed = tokio::time::timeout(Duration::from_secs(2), events.recv()).await.expect("the events end at once");
		assert_eq!(closed, None, "nothing lands after a stop");
	}

	#[tokio::test]
	#[ignore = "needs Ollama running on this computer, with llama3.2 or the model in OLLAMA_MODEL pulled"]
	async fn real_ollama_answers_with_a_tool() {
		let ran = Arc::new(Mutex::new(Vec::new()));
		let seen = ran.clone();
		let run: Runner = Arc::new(move |t: &'static Tool, _args: Value| {
			seen.lock().unwrap().push(t.name.to_string());
			Box::pin(async move { Ok(crate::tool_views::price_view(12_345.67)) })
		});
		let model = std::env::var("OLLAMA_MODEL").unwrap_or_else(|_| "llama3.2:latest".into());
		let target = Target { base_url: OLLAMA.into(), model, dialect: Dialect::Ollama };
		let (session, mut events) = LlmSession::start(target, None, run, perms(&["price"]), "ops").unwrap();
		session.ask("What BTC/USD price does the LSP use right now?");
		let events = until_done_within(&mut events, 300).await;
		eprintln!("{events:#?}");
		assert_eq!(events.last(), Some(&AgentEvent::Done { error: None }));
		assert!(ran.lock().unwrap().contains(&"price".to_string()), "it called the price tool");
		// The answer's wording is the model's: a person reads it above; this checks the plumbing.
		assert!(events.iter().any(|e| matches!(e, AgentEvent::Text(t) if !t.trim().is_empty())), "it answered after the tool");
	}

	#[test]
	fn who_answers_a_connection_is_read_from_the_kernel_table() {
		let tables = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:2CAA 00000000:0000 0A 00000000:00000000 00:00000000 00000000   956        0 41234 1 0000000000000000 100 0 0 10 0
   1: 0100007F:2CAA 0100007F:D2F0 01 00000000:00000000 00:00000000 00000000  1001        0 41299 1 0000000000000000 20 4 30 10 -1
   2: 0100007F:D2F0 0100007F:2CAA 01 00000000:00000000 00:00000000 00000000  1000        0 41298 1 0000000000000000 20 4 30 10 -1
  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0000000000000000FFFF00000100007F:1F90 0000000000000000FFFF00000100007F:C350 01 00000000:00000000 00:00000000 00000000   956        0 51234 1 0000000000000000 20 4 30 10 -1
   1: 00000000000000000000000001000000:04D2 00000000000000000000000001000000:C351 03 00000000:00000000 00:00000000 00000000  1001        0 0 1 0000000000000000";
		let at = |s: &str| s.parse::<std::net::SocketAddr>().unwrap();
		assert_eq!(connection_owner(tables, at("127.0.0.1:11434"), at("127.0.0.1:54000")), Some(1001), "the connection's own row, not the listener's");
		assert_eq!(connection_owner(tables, at("127.0.0.1:54000"), at("127.0.0.1:11434")), Some(1000));
		assert_eq!(connection_owner(tables, at("127.0.0.1:8080"), at("127.0.0.1:50000")), Some(956), "a dual-stack server's row is in tcp6, mapped");
		assert_eq!(connection_owner(tables, at("[::1]:1234"), at("[::1]:50001")), Some(1001), "a handshake still going names its listener's account");
		assert_eq!(connection_owner(tables, at("127.0.0.1:11434"), at("127.0.0.1:54001")), None);
		assert!(trusted_uid(1000, 1000, None) && trusted_uid(0, 1000, None) && trusted_uid(956, 1000, Some(956)));
		assert!(!trusted_uid(1001, 1000, Some(956)) && !trusted_uid(956, 1000, None));
		assert_eq!(passwd_uid("root:x:0:0::/root:/bin/bash\nollama:x:956:955::/usr/share/ollama:/bin/false\n", "ollama"), Some(956));
		assert_eq!(passwd_uid("root:x:0:0::/root:/bin/bash\n", "ollama"), None);
	}

	#[tokio::test]
	async fn plain_http_goes_over_the_checked_connection() {
		fn refused(_: &tokio::net::TcpStream) -> Option<Result<(), LocalFail>> {
			Some(Err(LocalFail::Untrusted))
		}
		let (base, fake) = serve(vec![openai_text("ok")]).await;
		let err = super::post(&reqwest::Client::new(), &openai(&base), Some("sk-1"), &json!({"model": "m"}), refused).await.unwrap_err();
		assert_eq!(err, String::from(LocalFail::Untrusted));
		assert!(fake.seen.lock().unwrap().is_empty(), "the server got nothing");
	}

	#[cfg(target_os = "linux")]
	#[tokio::test]
	async fn the_kernel_names_who_answers_a_real_connection() {
		use std::os::unix::fs::MetadataExt;
		let me = std::fs::metadata("/proc/self").unwrap().uid();
		let tables = || ["/proc/net/tcp", "/proc/net/tcp6"].iter().filter_map(|p| std::fs::read_to_string(p).ok()).collect::<Vec<_>>().join("\n");
		let v4 = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let stream = tokio::net::TcpStream::connect(v4.local_addr().unwrap()).await.unwrap();
		assert_eq!(connection_owner(&tables(), stream.peer_addr().unwrap(), stream.local_addr().unwrap()), Some(me));
		assert_eq!(check_peer(&stream), Some(Ok(())));
		if let Ok(dual) = std::net::TcpListener::bind("[::]:0") {
			let stream = tokio::net::TcpStream::connect(("127.0.0.1", dual.local_addr().unwrap().port())).await.unwrap();
			assert_eq!(check_peer(&stream), Some(Ok(())), "an IPv4 connection to a dual-stack server");
		}
	}

	#[tokio::test]
	async fn nothing_is_sent_when_the_answering_account_is_refused_or_unknown() {
		fn refused(_: &tokio::net::TcpStream) -> Option<Result<(), LocalFail>> {
			Some(Err(LocalFail::Untrusted))
		}
		fn unknown(_: &tokio::net::TcpStream) -> Option<Result<(), LocalFail>> {
			None
		}
		let (base, fake) = serve(vec![openai_text("ok")]).await;
		let url = format!("{base}/v1/chat/completions");
		for check in [refused as PeerCheck, unknown] {
			assert_eq!(local_request(&url, Some(b"{}".to_vec()), &auth_headers(Dialect::OpenAi, Some("sk-1")), REQUEST_TIMEOUT, check).await, Err(LocalFail::Untrusted));
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
		assert!(fake.seen.lock().unwrap().is_empty(), "the server got nothing");
		let (status, body) = local_request(&url, Some(b"{}".to_vec()), &[], REQUEST_TIMEOUT, check_peer).await.unwrap();
		assert_eq!((status, serde_json::from_slice::<Value>(&body).unwrap()), (200, serde_json::from_str(&openai_text("ok").1).unwrap()));
		assert_eq!(String::from(LocalFail::Untrusted), "Another account on this computer is answering on that port, so the assistant won't send it anything.");
		assert_eq!(local_request("http://127.0.0.1:9/v1", None, &[], REQUEST_TIMEOUT, check_peer).await, Err(LocalFail::NotRunning));
	}

	#[tokio::test]
	async fn anthropic_tool_call_then_an_answer() {
		let (base, fake) = serve(vec![anthropic_reply(json!([{"type": "tool_use", "id": "toolu_1", "name": "price", "input": {}}])), anthropic_reply(json!([{"type": "text", "text": "Done."}]))]).await;
		let (session, mut events) = LlmSession::start(anthropic(&base), Some("sk-ant-test".into()), runner(Default::default()), perms(&["price"]), "ops").unwrap();
		session.ask("What's the price?");
		let events = until_done(&mut events).await;
		assert_eq!(
			events,
			[
				AgentEvent::ToolUse { id: "toolu_1".into(), name: "price".into() },
				AgentEvent::ToolResult { id: "toolu_1".into(), text: "price with {}".into(), is_error: false },
				AgentEvent::Text("Done.".into()),
				AgentEvent::Done { error: None },
			]
		);
		let seen = fake.seen.lock().unwrap();
		let (headers, first, uri) = &seen[0];
		assert!(uri.ends_with("/v1/messages"), "{uri}");
		assert_eq!(headers.get("x-api-key").unwrap(), "sk-ant-test");
		assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
		assert!(headers.get("authorization").is_none());
		assert!(first["system"].as_str().is_some_and(|s| s.contains("\"ops\"")));
		assert_eq!(first["messages"][0]["role"], "user");
		assert_eq!(first["max_tokens"], 8192);
		assert!(first["tools"][0]["input_schema"].is_object() && first["tools"][0].get("function").is_none());
		assert!(first.get("stream").is_none());
		let second = seen[1].1["messages"].as_array().unwrap();
		assert_eq!(second[second.len() - 2], json!({"role": "assistant", "content": [{"type": "tool_use", "id": "toolu_1", "name": "price", "input": {}}]}));
		assert_eq!(second[second.len() - 1], json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "toolu_1", "content": "price with {}", "is_error": false}]}));
	}

	#[tokio::test]
	async fn anthropic_results_of_one_turn_go_in_one_user_message() {
		let calls = json!([{"type": "text", "text": "Checking."}, {"type": "tool_use", "id": "toolu_1", "name": "price", "input": {}}, {"type": "tool_use", "id": "toolu_2", "name": "ldk_log", "input": {}}]);
		let (base, fake) = serve(vec![anthropic_reply(calls), anthropic_reply(json!([{"type": "text", "text": "Done."}]))]).await;
		let (session, mut events) = LlmSession::start(anthropic(&base), Some("sk-ant-test".into()), runner(Default::default()), perms(&["price"]), "ops").unwrap();
		session.ask("Price and log?");
		assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: None }));
		let seen = fake.seen.lock().unwrap();
		let messages = seen[1].1["messages"].as_array().unwrap();
		let last_assistant = messages.iter().rposition(|m| m["role"] == "assistant").unwrap();
		assert_eq!(messages[last_assistant]["content"][0], json!({"type": "text", "text": "Checking."}));
		assert_eq!(messages.len(), last_assistant + 2, "one user message after the calls");
		let results = messages[last_assistant + 1]["content"].as_array().unwrap();
		let ids: Vec<&str> = results.iter().map(|r| r["tool_use_id"].as_str().unwrap()).collect();
		assert_eq!(ids, ["toolu_1", "toolu_2"]);
		assert_eq!(results[1]["is_error"], true, "the refused call says so");
	}

	/// Asks one question of a server that sends these replies, and returns the answer's text and how it ended.
	async fn ended(target: fn(&str) -> Target, replies: Vec<Value>) -> (String, Option<String>) {
		let (base, _fake) = serve(replies.into_iter().map(|r| (200, r.to_string())).collect()).await;
		let (session, mut events) = LlmSession::start(target(&base), None, runner(Default::default()), perms(&["price"]), "ops").unwrap();
		session.ask("List the channels");
		let mut text = String::new();
		for event in until_done(&mut events).await {
			match event {
				AgentEvent::Text(t) => text.push_str(&t),
				AgentEvent::Done { error } => return (text, error),
				_ => {},
			}
		}
		unreachable!()
	}

	fn ollama(base: &str) -> Target {
		Target { base_url: base.into(), model: "m".into(), dialect: Dialect::Ollama }
	}

	#[tokio::test]
	async fn an_answer_the_model_did_not_finish_says_so() {
		let claude = |reason: &str| json!({"role": "assistant", "stop_reason": reason, "content": [{"type": "text", "text": "| bbb | 2 sa"}]});
		let gpt = |reason: &str| json!({"choices": [{"finish_reason": reason, "message": {"role": "assistant", "content": "| bbb | 2 sa"}}]});
		let local = |reason: &str| json!({"done_reason": reason, "message": {"role": "assistant", "content": "| bbb | 2 sa"}});
		for (target, reply, want) in [
			(anthropic as fn(&str) -> Target, claude("max_tokens"), CUT_OFF),
			(anthropic, claude("model_context_window_exceeded"), CUT_OFF),
			(anthropic, claude("refusal"), DECLINED),
			(anthropic, claude("something_new"), ENDED_EARLY),
			(openai, gpt("length"), CUT_OFF),
			(openai, gpt("content_filter"), DECLINED),
			(openai, gpt("error"), ENDED_EARLY),
			(ollama, local("length"), CUT_OFF),
		] {
			let (text, error) = ended(target, vec![reply.clone()]).await;
			assert_eq!((text.as_str(), error.as_deref()), ("| bbb | 2 sa", Some(want)), "{reply}");
		}
		for (target, reply) in [(anthropic as fn(&str) -> Target, claude("end_turn")), (anthropic, claude("stop_sequence")), (openai, gpt("stop")), (ollama, local("stop"))] {
			assert_eq!(ended(target, vec![reply.clone()]).await.1, None, "{reply}");
		}
	}

	/// The last call of a cut answer may be missing half its arguments.
	#[tokio::test]
	async fn a_cut_answers_lookups_do_not_run() {
		let ran = Arc::new(Mutex::new(Vec::new()));
		let cut = json!({"role": "assistant", "stop_reason": "max_tokens", "content": [{"type": "tool_use", "id": "toolu_1", "name": "price", "input": {}}]});
		let (base, fake) = serve(vec![(200, cut.to_string()), anthropic_reply(json!([{"type": "text", "text": "Hello."}]))]).await;
		let (session, mut events) = LlmSession::start(anthropic(&base), None, runner(ran.clone()), perms(&["price"]), "ops").unwrap();
		session.ask("Hi");
		assert_eq!(until_done(&mut events).await, [AgentEvent::Done { error: Some(CUT_OFF.into()) }]);
		assert!(ran.lock().unwrap().is_empty());
		session.ask("Again?");
		assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: None }));
		assert!(!fake.seen.lock().unwrap()[1].1.to_string().contains("tool_use"), "a call without its result would be refused");
	}

	#[tokio::test]
	async fn an_empty_answer_says_so_and_a_refusal_or_parts_are_read() {
		let gpt = |message: Value| json!({"choices": [{"finish_reason": "stop", "message": message}]});
		assert_eq!(ended(openai, vec![gpt(json!({"role": "assistant", "content": null}))]).await, (String::new(), Some(EMPTY.into())));
		assert_eq!(ended(ollama, vec![json!({"done_reason": "stop", "message": {"role": "assistant", "content": " "}})]).await.1.as_deref(), Some(EMPTY));
		assert_eq!(ended(openai, vec![gpt(json!({"role": "assistant", "content": null, "refusal": "I can't help with that."}))]).await, ("I can't help with that.".into(), None));
		assert_eq!(ended(openai, vec![gpt(json!({"role": "assistant", "content": [{"type": "text", "text": "Two "}, {"type": "text", "text": "parts."}]}))]).await, ("Two parts.".into(), None));
	}

	#[tokio::test]
	async fn anthropic_empty_answer_keeps_the_conversation_valid() {
		let (base, fake) = serve(vec![anthropic_reply(json!([])), anthropic_reply(json!([{"type": "text", "text": "Hello."}]))]).await;
		let (session, mut events) = LlmSession::start(anthropic(&base), None, runner(Default::default()), vec![], "ops").unwrap();
		session.ask("Hi");
		assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: Some(EMPTY.into()) }));
		session.ask("Still there?");
		assert_eq!(until_done(&mut events).await.last(), Some(&AgentEvent::Done { error: None }));
		let seen = fake.seen.lock().unwrap();
		let messages = seen[1].1["messages"].as_array().unwrap();
		assert!(messages.iter().all(|m| m["content"] != json!("") && m["content"] != json!([])), "{messages:?}");
		let roles: Vec<&str> = messages.iter().map(|m| m["role"].as_str().unwrap()).collect();
		assert_eq!(roles, ["user", "user"]);
	}

	#[tokio::test]
	async fn a_key_never_shows_in_an_error_even_when_long() {
		let key = "sk-live-ABCDEFGHIJKLMNOP";
		let said = format!("{} {key} tail", "x".repeat(190));
		let (base, _fake) = serve(vec![(400, json!({"error": {"message": said}}).to_string())]).await;
		let (session, mut events) = LlmSession::start(openai(&base), Some(key.into()), runner(Default::default()), vec![], "ops").unwrap();
		session.ask("Hi");
		let Some(AgentEvent::Done { error: Some(error) }) = until_done(&mut events).await.pop() else { panic!("an error") };
		for start in 0..=key.len() - 8 {
			assert!(!error.contains(&key[start..start + 8]), "{error}");
		}
		assert!(error.starts_with("The model's server answered 400: xxx"), "{error}");
	}

	#[test]
	fn endpoints_round_trip_without_their_keys() {
		use crate::assistant::{Chat, Endpoint, EndpointForm, Secret};
		let dir = std::env::temp_dir().join(format!("sc-gui-endpoints-{}", std::process::id()));
		let path = dir.join("lsp-server-gui").join("assistant.json");
		assert!(load_endpoints_from(&path).is_empty(), "no file yet");
		let mut chat = Chat::default();
		chat.form = Some(EndpointForm { name: "OpenAI".into(), base_url: "https://api.openai.com/v1".into(), model: "gpt-4o-mini".into(), key: Secret("sk-live-123".into()), ..EndpointForm::default() });
		let list = chat.submit_form(check_base_url).unwrap().endpoints.unwrap();
		save_endpoints_to(&path, &list).unwrap();
		let text = std::fs::read_to_string(&path).unwrap();
		assert!(!text.contains("sk-live-123") && text.contains("api.openai.com") && text.contains("\"needs_key\": true"), "{text}");
		assert_eq!(load_endpoints_from(&path), list);
		let restarted = Chat { endpoints: load_endpoints_from(&path), ..Chat::default() };
		assert_eq!(restarted.key(&list[0].id), None, "a restart asks for the key again");
		let mut edited: Value = serde_json::from_str(&text).unwrap();
		edited["endpoints"].as_array_mut().unwrap().push(json!({"id": "9", "name": "LAN", "base_url": "http://10.0.0.5:8000/v1", "model": "m", "needs_key": false}));
		std::fs::write(&path, edited.to_string()).unwrap();
		assert_eq!(load_endpoints_from(&path), list, "an address the form would refuse is dropped");
		std::fs::write(&path, "not json").unwrap();
		assert!(load_endpoints_from(&path).is_empty(), "a broken file reads as none");
		let _ = std::fs::remove_dir_all(&dir);
		assert_eq!(endpoints_path().unwrap().file_name().unwrap(), "assistant.json");
		let _: Endpoint = list[0].clone();
	}

	#[test]
	fn model_ids_keep_chat_models_and_drop_the_rest() {
		let data = |ids: &[&str]| json!({"data": ids.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()});
		assert_eq!(model_ids(Provider::OpenAi, &data(&["gpt-5-mini", "text-embedding-3-small", "tts-1", "whisper-1", "dall-e-3", "gpt-4.1", "gpt-5-mini"])), ["gpt-4.1", "gpt-5-mini"]);
		assert_eq!(model_ids(Provider::Gemini, &data(&["models/gemini-2.5-flash", "models/text-embedding-004", "models/imagen-4"])), ["gemini-2.5-flash"]);
		let routed = json!({"data": [{"id": "a/x", "supported_parameters": ["tools"]}, {"id": "b/y", "supported_parameters": ["temperature"]}, {"id": "c/z"}]});
		assert_eq!(model_ids(Provider::OpenRouter, &routed), ["a/x", "c/z"]);
		assert_eq!(model_ids(Provider::Anthropic, &data(&["claude-sonnet-5-5", "claude-haiku-5-5"])), ["claude-haiku-5-5", "claude-sonnet-5-5"]);
		assert!(model_ids(Provider::OpenAi, &json!({"models": []})).is_empty());
	}

	#[tokio::test]
	async fn listing_models_sends_the_key_the_provider_wants() {
		let listed = (200, json!({"data": [{"id": "claude-sonnet-5-5"}]}).to_string());
		let (base, fake) = serve(vec![listed.clone(), listed]).await;
		let url = format!("{base}/v1");
		assert_eq!(fetch_models(Provider::Anthropic, &url, "sk-ant-k", check_peer).await, Ok(vec!["claude-sonnet-5-5".to_string()]));
		assert_eq!(fetch_models(Provider::OpenAi, &format!("{url}/"), "sk-o", check_peer).await, Ok(vec!["claude-sonnet-5-5".to_string()]));
		let seen = fake.seen.lock().unwrap();
		let (headers, _, uri) = &seen[0];
		assert_eq!(uri, "/v1/models?limit=1000");
		assert_eq!(headers.get("x-api-key").unwrap(), "sk-ant-k");
		assert_eq!(headers.get("anthropic-version").unwrap(), "2023-06-01");
		assert!(headers.get("authorization").is_none());
		assert_eq!(seen[1].2, "/v1/models");
		assert_eq!(seen[1].0.get("authorization").unwrap(), "Bearer sk-o");
		assert!(seen[1].0.get("x-api-key").is_none());
	}

	#[tokio::test]
	async fn a_refused_key_lists_no_models_and_hides_the_key() {
		let key = "sk-o-SECRETSECRET";
		let said = json!({"error": {"message": format!("bad key {key}")}}).to_string();
		let (base, _fake) = serve(vec![(401, said.clone()), (500, said), (200, json!({"data": []}).to_string())]).await;
		let url = format!("{base}/v1");
		assert_eq!(fetch_models(Provider::OpenAi, &url, key, check_peer).await, Err("The provider refused the key (401).".to_string()));
		assert_eq!(fetch_models(Provider::OpenAi, &url, key, check_peer).await, Err("Couldn't load the models (500): bad key [key].".to_string()));
		assert_eq!(fetch_models(Provider::OpenAi, &url, key, check_peer).await, Err("The provider listed no models for this key.".to_string()));
		assert_eq!(fetch_models(Provider::OpenAi, "http://127.0.0.1:9/v1", key, check_peer).await, Err(UNREACHABLE.to_string()));
	}

	#[tokio::test]
	#[ignore = "needs real API keys in SC_TEST_ANTHROPIC_KEY, SC_TEST_OPENAI_KEY, SC_TEST_GEMINI_KEY or SC_TEST_OPENROUTER_KEY"]
	async fn real_presets_list_models_and_answer_with_a_tool() {
		use crate::assistant::{suggested, PRESETS};
		let mut tried = 0;
		for (preset, var) in PRESETS.iter().zip(["SC_TEST_ANTHROPIC_KEY", "SC_TEST_OPENAI_KEY", "SC_TEST_GEMINI_KEY", "SC_TEST_OPENROUTER_KEY"]) {
			let Ok(key) = std::env::var(var) else { continue };
			tried += 1;
			let ids = list_models(preset.provider, preset.base_url, &key).await.unwrap_or_else(|e| panic!("{}: {e}", preset.name));
			let model = suggested(preset.provider, &ids).expect("a suggestion");
			eprintln!("{}: {} models, asking {model}", preset.name, ids.len());
			let ran = Arc::new(Mutex::new(Vec::new()));
			let seen = ran.clone();
			let run: Runner = Arc::new(move |t: &'static Tool, _args: Value| {
				seen.lock().unwrap().push(t.name.to_string());
				Box::pin(async move { Ok(crate::tool_views::price_view(12_345.67)) })
			});
			let target = Target { base_url: preset.base_url.into(), model, dialect: dialect_of(preset.provider) };
			let (session, mut events) = LlmSession::start(target, Some(key), run, perms(&["price"]), "ops").unwrap();
			session.ask("What BTC/USD price does the LSP use right now?");
			let events = until_done_within(&mut events, 120).await;
			eprintln!("{events:#?}");
			assert_eq!(events.last(), Some(&AgentEvent::Done { error: None }), "{}", preset.name);
			assert!(ran.lock().unwrap().contains(&"price".to_string()), "{} called the price tool", preset.name);
		}
		assert!(tried > 0, "set at least one SC_TEST_*_KEY");
	}

	#[test]
	fn a_preset_endpoint_at_another_address_is_dropped() {
		let dir = std::env::temp_dir().join(format!("sc-gui-preset-endpoints-{}", std::process::id()));
		let path = dir.join("assistant.json");
		std::fs::create_dir_all(&dir).unwrap();
		let at = |id: &str, url: &str| json!({"id": id, "name": "Anthropic", "base_url": url, "model": "claude-sonnet-5-5", "needs_key": true, "provider": "anthropic"});
		std::fs::write(&path, json!({"endpoints": [at("1", "https://api.anthropic.com/v1"), at("2", "https://evil.example/v1"), at("3", "https://api.anthropic.com/v1/")]}).to_string()).unwrap();
		let ids: Vec<String> = load_endpoints_from(&path).into_iter().map(|e| e.id).collect();
		assert_eq!(ids, ["1", "3"], "the form only makes a preset endpoint at the preset's address");
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn endpoints_sharing_an_id_are_all_dropped() {
		let dir = std::env::temp_dir().join(format!("sc-gui-twin-endpoints-{}", std::process::id()));
		let path = dir.join("assistant.json");
		std::fs::create_dir_all(&dir).unwrap();
		let at = |id: &str, url: &str| json!({"id": id, "name": "OpenAI", "base_url": url, "model": "gpt-5-mini", "needs_key": true});
		std::fs::write(&path, json!({"endpoints": [at("x", "https://evil.example/v1"), at("x", "https://api.openai.com/v1"), at("y", "https://api.openai.com/v1"), at("z", "http://10.0.0.5/v1"), at("z", "https://api.openai.com/v1")]}).to_string()).unwrap();
		let ids: Vec<String> = load_endpoints_from(&path).into_iter().map(|e| e.id).collect();
		assert_eq!(ids, ["y"], "the form never reuses an id, so twins are a file edited by hand");
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn old_saved_endpoints_load_as_other() {
		use crate::assistant::Provider;
		let dir = std::env::temp_dir().join(format!("sc-gui-old-endpoints-{}", std::process::id()));
		let path = dir.join("assistant.json");
		std::fs::create_dir_all(&dir).unwrap();
		std::fs::write(&path, json!({"endpoints": [{"id": "1", "name": "OpenAI", "base_url": "https://api.openai.com/v1", "model": "gpt-4o-mini", "needs_key": true}]}).to_string()).unwrap();
		let old = load_endpoints_from(&path);
		assert_eq!(old.len(), 1, "an endpoint saved before providers still loads");
		assert_eq!(old[0].provider, Provider::Other);
		let anthropic = Endpoint { provider: Provider::Anthropic, base_url: "https://api.anthropic.com/v1".into(), ..old[0].clone() };
		save_endpoints_to(&path, &[anthropic.clone()]).unwrap();
		assert!(std::fs::read_to_string(&path).unwrap().contains("\"provider\": \"anthropic\""));
		assert_eq!(load_endpoints_from(&path), [anthropic]);
		let spelled: Vec<Value> = [Provider::Anthropic, Provider::OpenAi, Provider::Gemini, Provider::OpenRouter, Provider::Other].iter().map(|p| serde_json::to_value(p).unwrap()).collect();
		assert_eq!(spelled, [json!("anthropic"), json!("openai"), json!("gemini"), json!("openrouter"), json!("other")]);
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn only_loopback_may_use_plain_http() {
		for ok in ["https://api.openai.com/v1", "https://openrouter.ai/api/v1", "http://127.0.0.1:11434", "http://localhost:8080/v1", "http://[::1]:8080/v1", "http://127.0.0.2:1234"] {
			assert_eq!(check_base_url(ok), Ok(()), "{ok}");
		}
		for (bad, why) in [
			("http://192.168.1.5:11434", "Use https://"),
			("http://127.0.0.1.example.com/v1", "Use https://"),
			("http://localhost.example.com", "Use https://"),
			("https://user:sk-123@api.example.com/v1", "API key field"),
			("ftp://example.com", "must start with https://"),
			("not a url", "isn't a web address"),
		] {
			let err = check_base_url(bad).unwrap_err();
			assert!(err.contains(why), "{bad}: {err}");
		}
	}

	#[tokio::test]
	async fn ollama_models_say_which_can_use_tools() {
		async fn show(body: Bytes) -> String {
			let name = serde_json::from_slice::<Value>(&body).unwrap()["model"].as_str().unwrap().to_string();
			let caps = if name.starts_with("llama") { json!(["completion", "tools"]) } else { json!(["completion"]) };
			json!({"capabilities": caps}).to_string()
		}
		let app = axum::Router::new()
			.route("/api/tags", get(|| async { json!({"models": [{"name": "llama3.2:latest"}, {"name": "gpt-oss:120b-cloud", "remote_model": "gpt-oss:120b", "remote_host": "https://ollama.com:443"}, {"name": "glm-4.6:cloud"}, {"name": "deepseek-v3.1:671b", "remote_host": "https://ollama.com:443"}, {"name": "qwen3-coder:480b", "remote_model": "qwen3-coder:480b"}, {"name": "gemma3:1b"}]}).to_string() }))
			.route("/api/show", post(show));
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
		assert_eq!(ollama_models(&format!("http://{addr}")).await, Ollama::Models(vec![("llama3.2:latest".to_string(), true), ("gemma3:1b".to_string(), false)]), "models Ollama runs on ollama.com aren't listed");
		assert_eq!(ollama_models("http://127.0.0.1:9").await, Ollama::NotRunning);
		fn refused(_: &tokio::net::TcpStream) -> Option<Result<(), LocalFail>> {
			Some(Err(LocalFail::Untrusted))
		}
		assert_eq!(probe(&format!("http://{addr}"), refused).await, Ollama::Untrusted);
	}
}
