//! A small MCP server inside the GUI, so a CLI agent can use the read-only tools with this session.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use crate::tools::{allowed, input_schema, Tool, TOOLS};

/// Runs one tool with its arguments; the GUI's version calls the daemon with the logged-in session.
pub type Runner = Arc<dyn Fn(&'static Tool, Value) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

fn tool_result(text: String, is_error: bool) -> Value {
	json!({"content": [{"type": "text", "text": text}], "isError": is_error})
}

/// Answers one JSON-RPC message; None for a notification, which gets no reply.
pub async fn handle<F, Fut>(req: &Value, allowed: &[&'static Tool], call: F) -> Option<Value>
where
	F: Fn(&'static Tool, Value) -> Fut,
	Fut: Future<Output = Result<String, String>>,
{
	let id = req.get("id")?.clone();
	let method = req.get("method").and_then(Value::as_str).unwrap_or("");
	let result = match method {
		"initialize" => {
			let version = req.pointer("/params/protocolVersion").and_then(Value::as_str).unwrap_or("2025-06-18");
			json!({"protocolVersion": version, "capabilities": {"tools": {}}, "serverInfo": {"name": "sc", "version": env!("CARGO_PKG_VERSION")}})
		},
		"ping" => json!({}),
		"tools/list" => json!({"tools": allowed.iter().map(|t| json!({"name": t.name, "description": t.description, "inputSchema": input_schema(t)})).collect::<Vec<_>>()}),
		"tools/call" => {
			let name = req.pointer("/params/name").and_then(Value::as_str).unwrap_or("");
			let args = req.pointer("/params/arguments").cloned().unwrap_or_else(|| json!({}));
			let (text, is_error) = call_tool(name, args, allowed, call).await;
			tool_result(text, is_error)
		},
		_ => return Some(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": format!("Method not found: {method}")}})),
	};
	Some(json!({"jsonrpc": "2.0", "id": id, "result": result}))
}

/// Runs one tool call if the token may use it: its text and whether it failed. Every backend refuses with these words.
pub async fn call_tool<F, Fut>(name: &str, args: Value, allowed: &[&'static Tool], call: F) -> (String, bool)
where
	F: Fn(&'static Tool, Value) -> Fut,
	Fut: Future<Output = Result<String, String>>,
{
	match (allowed.iter().find(|t| t.name == name), TOOLS.iter().find(|t| t.name == name)) {
		(Some(t), _) => match call(t, args).await {
			Ok(text) => (text, false),
			Err(error) => (error, true),
		},
		(None, Some(t)) => (format!("This token can't use {name}: it needs the {} permission.", crate::state::permission_for(t.route)), true),
		(None, None) => (format!("There is no tool called {name}."), true),
	}
}

/// Whether the request carries exactly `Bearer <secret>`, compared in constant time.
pub fn authorized(header: Option<&str>, secret: &str) -> bool {
	let Some(given) = header.and_then(|h| h.strip_prefix("Bearer ")) else { return false };
	if secret.is_empty() || given.len() != secret.len() {
		return false;
	}
	given.bytes().zip(secret.bytes()).fold(0u8, |acc, (a, b)| acc | (a ^ b)) == 0
}

struct ServerState {
	secret: String,
	allowed: Vec<&'static Tool>,
	run: Runner,
}

async fn post_mcp(State(state): State<Arc<ServerState>>, headers: HeaderMap, body: Bytes) -> Response {
	if !authorized(headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()), &state.secret) {
		return StatusCode::UNAUTHORIZED.into_response();
	}
	let Ok(req) = serde_json::from_slice::<Value>(&body) else {
		return StatusCode::BAD_REQUEST.into_response();
	};
	let run = state.run.clone();
	match handle(&req, &state.allowed, move |t, args| run(t, args)).await {
		Some(reply) => ([(header::CONTENT_TYPE, "application/json")], reply.to_string()).into_response(),
		None => StatusCode::ACCEPTED.into_response(),
	}
}

/// The running server; dropping it stops it.
pub struct McpServer {
	pub port: u16,
	_stop: oneshot::Sender<()>,
}

impl McpServer {
	/// Listens on a random loopback port and serves the tools this token may use.
	pub async fn start(run: Runner, perms: Vec<String>, secret: String) -> std::io::Result<McpServer> {
		let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
		let port = listener.local_addr()?.port();
		let state = Arc::new(ServerState { secret, allowed: allowed(&perms), run });
		let app = axum::Router::new().route("/mcp", post(post_mcp)).with_state(state);
		let (stop, stopped) = oneshot::channel::<()>();
		tokio::spawn(async move {
			let _ = axum::serve(listener, app).with_graceful_shutdown(async move {
				let _ = stopped.await;
			}).await;
		});
		Ok(McpServer { port, _stop: stop })
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::tools::TOOLS;
	use serde_json::json;
	use std::sync::Mutex;

	fn tool(name: &str) -> &'static Tool {
		TOOLS.iter().find(|t| t.name == name).unwrap()
	}

	async fn answer(req: Value, allowed: &[&'static Tool]) -> Option<Value> {
		handle(&req, allowed, |t: &'static Tool, args: Value| async move { if t.name == "peers" { Err("daemon unreachable".to_string()) } else { Ok(format!("{} with {args}", t.name)) } }).await
	}

	#[tokio::test]
	async fn initialize_echoes_the_protocol_version() {
		let reply = answer(json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {"protocolVersion": "2025-11-25", "capabilities": {}}}), &[]).await.unwrap();
		assert_eq!(reply["id"], 0);
		assert_eq!(reply["result"]["protocolVersion"], "2025-11-25");
		assert_eq!(reply["result"]["serverInfo"]["name"], "sc");
		assert!(reply["result"]["capabilities"]["tools"].is_object());
	}

	#[tokio::test]
	async fn notifications_get_no_reply() {
		assert_eq!(answer(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), &[]).await, None);
	}

	#[tokio::test]
	async fn only_allowed_tools_are_listed_or_run() {
		let allowed = [tool("price"), tool("peers")];
		let list = answer(json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"}), &allowed).await.unwrap();
		let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
		assert_eq!(names, ["price", "peers"]);
		assert_eq!(list["result"]["tools"][0]["inputSchema"]["type"], "object");
		let call = |name: &str| json!({"jsonrpc": "2.0", "id": "c", "method": "tools/call", "params": {"name": name, "arguments": {"limit": 5}}});
		let ok = answer(call("price"), &allowed).await.unwrap();
		assert_eq!(ok["result"]["isError"], false);
		assert_eq!(ok["result"]["content"][0]["text"], "price with {\"limit\":5}");
		let failed = answer(call("peers"), &allowed).await.unwrap();
		assert_eq!(failed["result"]["isError"], true);
		assert_eq!(failed["result"]["content"][0]["text"], "daemon unreachable");
		let locked = answer(call("ldk_log"), &allowed).await.unwrap();
		assert_eq!(locked["result"]["isError"], true);
		assert_eq!(locked["result"]["content"][0]["text"], "This token can't use ldk_log: it needs the admin permission.");
		let unknown = answer(call("read_file"), &allowed).await.unwrap();
		assert_eq!(unknown["result"]["content"][0]["text"], "There is no tool called read_file.");
	}

	#[tokio::test]
	async fn unknown_methods_are_refused() {
		for method in ["server/discover", "resources/list", "prompts/get"] {
			let reply = answer(json!({"jsonrpc": "2.0", "id": 7, "method": method}), &[]).await.unwrap();
			assert_eq!(reply["error"]["code"], -32601, "{method}");
			assert_eq!(reply["id"], 7);
		}
		let ping = answer(json!({"jsonrpc": "2.0", "id": 8, "method": "ping"}), &[]).await.unwrap();
		assert_eq!(ping["result"], json!({}));
	}

	#[test]
	fn the_secret_must_match_exactly() {
		let secret = "a1b2c3";
		assert!(authorized(Some("Bearer a1b2c3"), secret));
		assert!(!authorized(Some("Bearer a1b2c"), secret));
		assert!(!authorized(Some("Bearer a1b2c3 "), secret));
		assert!(!authorized(Some("a1b2c3"), secret));
		assert!(!authorized(Some("Bearer "), ""));
		assert!(!authorized(None, secret));
	}

	/// Sends one raw HTTP request and returns the status code and body.
	async fn http(port: u16, method: &str, auth: Option<&str>, body: &str) -> (u16, String) {
		use tokio::io::{AsyncReadExt, AsyncWriteExt};
		let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
		let auth = auth.map(|a| format!("Authorization: Bearer {a}\r\n")).unwrap_or_default();
		let request = format!("{method} /mcp HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\n{auth}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
		stream.write_all(request.as_bytes()).await.unwrap();
		let mut response = String::new();
		stream.read_to_string(&mut response).await.unwrap();
		let status = response.split(' ').nth(1).unwrap().parse().unwrap();
		(status, response.split("\r\n\r\n").nth(1).unwrap_or("").to_string())
	}

	#[tokio::test]
	async fn the_server_answers_on_loopback_and_rejects_a_missing_secret() {
		let calls = Arc::new(Mutex::new(Vec::new()));
		let seen = calls.clone();
		let run: Runner = Arc::new(move |t: &'static Tool, _args: Value| {
			seen.lock().unwrap().push(t.name);
			Box::pin(async move { Ok(format!("{} ok", t.name)) })
		});
		let server = McpServer::start(run, vec!["node:read".to_string()], "s3cret".to_string()).await.unwrap();
		let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
		assert_eq!(http(server.port, "POST", None, list).await.0, 401);
		assert_eq!(http(server.port, "POST", Some("wrong"), list).await.0, 401);
		let (status, body) = http(server.port, "POST", Some("s3cret"), list).await;
		assert_eq!(status, 200);
		assert!(body.contains("\"price\"") && !body.contains("\"payments\""));
		assert_eq!(http(server.port, "POST", Some("s3cret"), r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).await.0, 202);
		assert_eq!(http(server.port, "POST", Some("s3cret"), "not json").await.0, 400);
		assert_eq!(http(server.port, "GET", Some("s3cret"), "").await.0, 405);
		let (status, body) = http(server.port, "POST", Some("s3cret"), r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"price","arguments":{}}}"#).await;
		assert_eq!(status, 200);
		assert!(body.contains("price ok"));
		assert_eq!(*calls.lock().unwrap(), ["price"]);
		let port = server.port;
		drop(server);
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err(), "dropping the server closes the port");
	}
}
