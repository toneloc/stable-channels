//! Setting up the assistant's CLI agents: finding them, and checking whether they can answer.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::assistant::{Availability, Method, Ollama, Plan};
use crate::models::CliModel;

/// How long a status check may take before the row reads "Couldn't check".
pub const CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// The most of a status check's output that is read.
const OUTPUT_CAP: usize = 64 * 1024;

fn is_executable(path: &Path) -> bool {
	let Ok(meta) = std::fs::metadata(path) else { return false };
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		meta.is_file() && meta.permissions().mode() & 0o111 != 0
	}
	#[cfg(not(unix))]
	meta.is_file()
}

/// CLIs whose arguments are all fixed: Windows runs a `.cmd` through cmd.exe, which refuses an argument with a line break.
const CMD_LAUNCHER_OK: [&str; 1] = ["codex"];

/// The file names a CLI can have on this OS; npm installs a `.cmd` launcher on Windows.
fn names(name: &str, os: &str) -> Vec<String> {
	match os {
		"windows" if CMD_LAUNCHER_OK.contains(&name) => vec![format!("{name}.exe"), format!("{name}.cmd")],
		"windows" => vec![format!("{name}.exe")],
		_ => vec![name.to_string()],
	}
}

/// Where installers put CLIs, for a GUI started without the shell's PATH.
pub fn usual_dirs(os: &str, home: Option<&Path>, appdata: Option<&Path>) -> Vec<PathBuf> {
	if os == "windows" {
		return appdata.map(|a| a.join("npm")).into_iter().chain(home.map(|h| h.join(".local").join("bin"))).collect();
	}
	let in_home = home.map(|h| vec![h.join(".local/bin"), h.join(".claude/local"), h.join(".npm-global/bin")]).unwrap_or_default();
	in_home.into_iter().chain([PathBuf::from("/usr/local/bin"), PathBuf::from("/opt/homebrew/bin")]).collect()
}

/// A CLI a desktop app ships inside itself: Codex comes with the ChatGPT app on macOS, through the launcher its package names.
pub fn app_bundled(name: &str, os: &str, home: Option<&Path>) -> Vec<PathBuf> {
	if os != "macos" || name != "codex" {
		return Vec::new();
	}
	let inside = Path::new("ChatGPT.app/Contents/Resources/codex-cli/bin/codex");
	mac_apps(home).map(|apps| apps.join(inside)).collect()
}

/// The folders macOS apps are installed in.
fn mac_apps(home: Option<&Path>) -> impl Iterator<Item = PathBuf> {
	std::iter::once(PathBuf::from("/Applications")).chain(home.map(|h| h.join("Applications")))
}

fn find_in(names: &[String], dirs: impl IntoIterator<Item = PathBuf>) -> Option<PathBuf> {
	dirs.into_iter().flat_map(|d| names.iter().map(move |n| d.join(n))).find(|p| is_executable(p))
}

/// The CLI a desktop app ships, which the app keeps up to date; else one on PATH, or in its installer's usual folder.
pub fn find_cli(name: &str) -> Option<PathBuf> {
	let os = std::env::consts::OS;
	if let Some(bundled) = app_bundled(name, os, dirs::home_dir().as_deref()).into_iter().find(|p| is_executable(p)) {
		return Some(bundled);
	}
	let on_path: Vec<PathBuf> = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default();
	let appdata = if os == "windows" { dirs::config_dir() } else { None };
	find_in(&names(name, os), on_path.into_iter().chain(usual_dirs(os, dirs::home_dir().as_deref(), appdata.as_deref())))
}

/// What a silent Ollama port means, from what is installed: the macOS app is opened, a lone command is run, and with neither there is nothing to start.
fn when_silent(found: Ollama, app: bool, command: bool) -> Ollama {
	match found {
		Ollama::NotRunning if app => Ollama::AppClosed,
		Ollama::NotRunning if !command => Ollama::NotInstalled,
		_ => found,
	}
}

/// Where Ollama's macOS app is installed.
fn ollama_apps(os: &str, home: Option<&Path>) -> Vec<PathBuf> {
	if os != "macos" {
		return Vec::new();
	}
	mac_apps(home).map(|apps| apps.join("Ollama.app")).collect()
}

/// Ollama's state: what answered on its port, or what is installed when nothing did.
async fn ollama_status() -> Ollama {
	let (os, home) = (std::env::consts::OS, dirs::home_dir());
	let found = crate::llm::ollama_models(crate::llm::OLLAMA).await;
	let app = ollama_apps(os, home.as_deref()).iter().any(|app| app.is_dir());
	// Ollama's Windows installer uses a folder of its own.
	let windows = home.filter(|_| os == "windows").map(|h| h.join("AppData/Local/Programs/Ollama"));
	let command = find_cli("ollama").is_some() || find_in(&names("ollama", os), windows).is_some();
	when_silent(found, app, command)
}

/// Checks Claude Code, Codex and Ollama again, off the UI thread; only the newest check's result is kept.
pub fn check(mut chat: dioxus::prelude::Signal<crate::assistant::Chat>) {
	use dioxus::prelude::{ReadableExt, WritableExt};
	let (claude, codex) = (find_cli("claude"), find_cli("codex"));
	let round = chat.write().start_check(claude.is_some(), codex.is_some());
	if !chat.peek().checking {
		return;
	}
	// Not scope-bound: the page may close before the CLIs answer.
	dioxus::core::spawn_forever(async move {
		let work = crate::agent::work_dir();
		let (signed_in, (codex, server), ollama) = tokio::join!(claude_status(claude.clone(), work.clone()), crate::codex::status(codex, work.clone()), ollama_status());
		chat.write().apply_check(round, signed_in, codex, ollama);
		// Listed once a run, and again after a Codex sign-in; the rows are usable meanwhile.
		let claude_list = async {
			let wanted = matches!(signed_in, Availability::SignedIn { .. } | Availability::Unchecked) && chat.peek().claude_models.is_empty();
			let (Some(cli), Some(work), true) = (claude, work, wanted) else { return };
			let models = claude_models(&cli, &work, MODELS_LIMIT).await;
			if !models.is_empty() {
				let mut chat = chat;
				chat.write().claude_models = models;
			}
		};
		let codex_list = async {
			let Some(server) = server.filter(|_| chat.peek().codex_models.is_empty()) else { return };
			crate::codex::load_models(chat, &server).await;
		};
		tokio::join!(claude_list, codex_list);
	});
}

/// A CLI with fixed arguments, run from the private assistant folder, whose output is read and which stops when dropped.
fn command(cli: &Path, args: &[&str], work: &Path) -> Option<tokio::process::Command> {
	crate::agent::create_private_dir(work).ok()?;
	let env = std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
	let mut command = tokio::process::Command::new(cli);
	command.args(args).current_dir(work).env_clear().envs(crate::agent::cli_env(cli, env)).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
	Some(command)
}

/// Runs a CLI with fixed arguments and returns what it printed, whatever its exit code; None if it couldn't start or took too long.
async fn run(cli: &Path, args: &[&str], work: &Path, limit: Duration) -> Option<String> {
	let mut child = command(cli, args, work)?.stdin(Stdio::null()).spawn().ok()?;
	let stdout = child.stdout.take()?;
	let mut out = Vec::new();
	tokio::time::timeout(limit, stdout.take(OUTPUT_CAP as u64).read_to_end(&mut out)).await.ok()?.ok()?;
	Some(String::from_utf8_lossy(&out).into_owned())
}

/// Whether Claude Code is signed in, from `claude auth status --json`; only the method and plan are kept.
pub fn parse_claude_status(stdout: &str) -> Availability {
	let Ok(v) = serde_json::from_str::<Value>(stdout.trim()) else { return Availability::Unchecked };
	match v.get("loggedIn").and_then(Value::as_bool) {
		Some(false) => Availability::SignedOut,
		Some(true) => {
			let method = match v.get("authMethod").and_then(Value::as_str) {
				Some("claude.ai") => Method::ClaudeAccount,
				Some(m) if m.contains("console") => Method::Console,
				_ => Method::Other,
			};
			let plan = match v.get("subscriptionType").and_then(Value::as_str) {
				Some("pro") => Some(Plan::Pro),
				Some("max") => Some(Plan::Max),
				Some("team") => Some(Plan::Team),
				Some("enterprise") => Some(Plan::Enterprise),
				_ => None,
			};
			Availability::SignedIn { method, plan }
		},
		None => Availability::Unchecked,
	}
}

/// The version in `codex --version`, if it looks like one.
pub fn parse_codex_version(stdout: &str) -> Option<String> {
	let looks_right = |t: &&str| t.len() <= 20 && t.starts_with(|c: char| c.is_ascii_digit()) && t.contains('.') && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-');
	stdout.lines().next()?.split_whitespace().find(looks_right).map(str::to_string)
}

/// Claude Code's sign-in status, run from the private assistant folder.
pub async fn claude_status(cli: Option<PathBuf>, work: Option<PathBuf>) -> Availability {
	let Some(cli) = cli else { return Availability::NotInstalled };
	let Some(work) = work else { return Availability::Unchecked };
	run(&cli, &["auth", "status", "--json"], &work, CHECK_TIMEOUT).await.map_or(Availability::Unchecked, |out| parse_claude_status(&out))
}

/// How long Claude Code gets to list its models.
const MODELS_LIMIT: Duration = Duration::from_secs(20);
/// The most of its answer that is read.
const MODELS_CAP: u64 = 1024 * 1024;

/// The models this sign-in can use, as Claude Code lists them; asking uses no tokens. None if it can't say in time.
pub async fn claude_models(cli: &Path, work: &Path, limit: Duration) -> Vec<CliModel> {
	const ARGS: [&str; 14] = [
		"-p", "--input-format", "stream-json", "--output-format", "stream-json", "--verbose", "--tools", "", "--restricted", "--setting-sources", "",
		"--strict-mcp-config", "--no-session-persistence", "--disable-slash-commands",
	];
	const ASK: &[u8] = b"{\"type\":\"control_request\",\"request_id\":\"models\",\"request\":{\"subtype\":\"initialize\"}}\n";
	let ask = async {
		let mut child = command(cli, &ARGS, work)?.stdin(Stdio::piped()).spawn().ok()?;
		// Kept open: Claude Code ends when its input does.
		let mut stdin = child.stdin.take()?;
		stdin.write_all(ASK).await.ok()?;
		stdin.flush().await.ok()?;
		let mut lines = BufReader::new(child.stdout.take()?.take(MODELS_CAP)).lines();
		while let Some(line) = lines.next_line().await.ok()? {
			let answer = serde_json::from_str::<Value>(&line).ok().filter(|v| v["type"] == "control_response");
			if let Some(answer) = answer {
				return Some(crate::models::parse_claude_models(&answer));
			}
		}
		None
	};
	tokio::time::timeout(limit, ask).await.ok().flatten().unwrap_or_default()
}

/// The installed Codex's version, when it says one.
pub async fn codex_version(cli: Option<PathBuf>, work: Option<PathBuf>) -> Option<String> {
	run(&cli?, &["--version"], &work?, CHECK_TIMEOUT).await.as_deref().and_then(parse_codex_version)
}

/// Writes an executable test file as given, from a separate `sh`, so no thread here holds it open for writing when another test's child execs it (ETXTBSY).
#[cfg(all(test, unix))]
pub(crate) fn write_program(path: &Path, text: &str) {
	use std::io::Write;
	let mut sh = std::process::Command::new("/bin/sh").args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"]).arg(path).stdin(Stdio::piped()).spawn().unwrap();
	sh.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
	assert!(sh.wait().unwrap().success());
}

/// `write_program` for a plain `sh` script.
#[cfg(all(test, unix))]
pub(crate) fn write_script(path: &Path, body: &str) {
	write_program(path, &format!("#!/bin/sh\n{body}\n"));
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::assistant::{Availability, Method, Ollama, Plan};
	use serde_json::{json, Value};

	/// What claude 2.1 prints when signed in with a Claude account; the email and org must never be kept.
	const SIGNED_IN_JSON: &str = r#"{"loggedIn":true,"authMethod":"claude.ai","apiProvider":"firstParty","analyticsDisabled":false,"projectsDirectory":"/home/op/.claude/projects","configDirectory":"/home/op/.claude","loginExpiresAt":"2027-01-19T10:00:00.000Z","consoleProfileSignInOffered":false,"consoleProfileSignInFirst":false,"email":"operator@example.org","orgId":"8c1d2e3f-0000-4a5b-9c8d-7e6f5a4b3c2d","orgName":"Example Org","subscriptionType":"max","storedClaudeAiLogin":true,"planTier":"max_20x","storedLoginOrganizationUuid":"8c1d2e3f-0000-4a5b-9c8d-7e6f5a4b3c2d"}"#;
	const SIGNED_OUT_JSON: &str = r#"{"loggedIn":false,"authMethod":"none","apiProvider":"firstParty","analyticsDisabled":false,"loginExpiresAt":null,"consoleProfileSignInOffered":true}"#;

	#[test]
	fn only_the_sign_in_and_plan_are_kept() {
		use Availability::*;
		assert_eq!(parse_claude_status(SIGNED_IN_JSON), SignedIn { method: Method::ClaudeAccount, plan: Some(Plan::Max) });
		let with = |method: &str, plan: Value| {
			let mut v: Value = serde_json::from_str(SIGNED_IN_JSON).unwrap();
			v["authMethod"] = json!(method);
			v["subscriptionType"] = plan;
			parse_claude_status(&v.to_string())
		};
		assert_eq!(with("console", json!("pro")), SignedIn { method: Method::Console, plan: Some(Plan::Pro) });
		assert_eq!(with("something_new", json!("enterprise")), SignedIn { method: Method::Other, plan: Some(Plan::Enterprise) });
		assert_eq!(with("claude.ai", json!("team")), SignedIn { method: Method::ClaudeAccount, plan: Some(Plan::Team) });
		assert_eq!(with("claude.ai", json!("free")), SignedIn { method: Method::ClaudeAccount, plan: None }, "an unknown plan shows none");
		assert_eq!(with("claude.ai", Value::Null), SignedIn { method: Method::ClaudeAccount, plan: None });
		assert_eq!(parse_claude_status(SIGNED_OUT_JSON), SignedOut);
		for junk in ["", "not json", "{}", r#"{"loggedIn":"yes"}"#, "[true]"] {
			assert_eq!(parse_claude_status(junk), Unchecked, "{junk}");
		}
	}

	#[test]
	fn codex_versions() {
		assert_eq!(parse_codex_version("codex-cli 0.157.0\n").as_deref(), Some("0.157.0"));
		assert_eq!(parse_codex_version("codex-cli 0.158.0-alpha.2").as_deref(), Some("0.158.0-alpha.2"));
		let long = format!("codex-cli {}0", "1.".repeat(15));
		for junk in ["codex-cli", "", "codex 1.2.3; rm -rf", "codex-cli v", long.as_str()] {
			assert_eq!(parse_codex_version(junk), None, "{junk}");
		}
	}

	#[cfg(unix)]
	fn fake(dir: &Path, name: &str, body: &str) -> PathBuf {
		let path = dir.join(name);
		write_script(&path, body);
		path
	}

	#[cfg(unix)]
	fn scratch(name: &str) -> PathBuf {
		let dir = std::env::temp_dir().join(format!("sc-gui-setup-{name}-{}", std::process::id()));
		std::fs::create_dir_all(dir.join("work")).unwrap();
		dir
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn fake_clis_are_checked() {
		use Availability::*;
		let dir = scratch("fakes");
		let work = Some(dir.join("work"));
		let prints = |json: &str, code: u8| format!("cat <<'EOF'\n{json}\nEOF\nexit {code}");
		let signed_in = fake(&dir, "claude-in", &prints(SIGNED_IN_JSON, 0));
		assert_eq!(claude_status(Some(signed_in), work.clone()).await, SignedIn { method: Method::ClaudeAccount, plan: Some(Plan::Max) });
		let signed_out = fake(&dir, "claude-out", &prints(SIGNED_OUT_JSON, 1));
		assert_eq!(claude_status(Some(signed_out), work.clone()).await, SignedOut, "signed out exits 1 and still says so");
		let strict = fake(&dir, "claude-strict", r#"[ "$*" = "auth status --json" ] && [ -z "$CLAUDECODE" ] && [ "$(pwd)" = "$EXPECT_PWD" -o -z "$EXPECT_PWD" ] && echo '{"loggedIn":false}'"#);
		assert_eq!(claude_status(Some(strict), work.clone()).await, SignedOut, "fixed arguments, and no parent session's variables");
		let codex = fake(&dir, "codex", r#"[ "$*" = "--version" ] && echo 'codex-cli 0.157.0'"#);
		assert_eq!(codex_version(Some(codex), work.clone()).await.as_deref(), Some("0.157.0"));
		let odd = fake(&dir, "codex-odd", "echo 'something else'");
		assert_eq!(codex_version(Some(odd), work.clone()).await, None, "installed, version unknown");
		assert_eq!(claude_status(None, work.clone()).await, NotInstalled);
		assert_eq!(codex_version(None, work).await, None);
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn claude_code_lists_its_models_without_a_question() {
		let dir = scratch("models");
		let work = dir.join("work");
		let answer = r#"{"type":"control_response","response":{"subtype":"success","request_id":"models","response":{"models":[{"value":"default","resolvedModel":"o"},{"value":"opus","resolvedModel":"o","displayName":"Opus 5.6","description":""},{"value":"haiku","resolvedModel":"h","displayName":"Haiku 5.5","description":""}]}}}"#;
		let script = format!("printf '%s\\n' \"$@\" > \"$0.args\"\nread -r line\necho \"$line\" > \"$0.asked\"\necho '{{\"type\":\"system\"}}'\necho '{answer}'\nsleep 30");
		let cli = fake(&dir, "claude-models", &script);
		let models = claude_models(&cli, &work, std::time::Duration::from_secs(5)).await;
		assert_eq!(models.iter().map(|m| (m.id.as_str(), m.default)).collect::<Vec<_>>(), [("opus", true), ("haiku", false)]);
		let asked: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("claude-models.asked")).unwrap()).unwrap();
		assert_eq!((asked["type"].as_str(), asked["request"]["subtype"].as_str()), (Some("control_request"), Some("initialize")), "no question is sent");
		let args = std::fs::read_to_string(dir.join("claude-models.args")).unwrap();
		for flag in ["--tools", "--restricted", "--setting-sources", "--strict-mcp-config", "--no-session-persistence", "--disable-slash-commands"] {
			assert!(args.lines().any(|a| a == flag), "{flag}");
		}
		let hung = fake(&dir, "claude-hung-models", "sleep 30");
		let started = std::time::Instant::now();
		assert!(claude_models(&hung, &work, std::time::Duration::from_millis(300)).await.is_empty());
		assert!(started.elapsed() < std::time::Duration::from_secs(3), "took {:?}", started.elapsed());
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[tokio::test]
	#[ignore = "needs a signed-in Claude Code; uses no tokens"]
	async fn real_claude_code_lists_its_models() {
		let cli = find_cli("claude").expect("claude is installed");
		let work = crate::agent::work_dir().unwrap();
		let models = claude_models(&cli, &work, MODELS_LIMIT).await;
		println!("{models:#?}");
		assert_eq!(models.iter().filter(|m| m.default).count(), 1);
		assert!(models.iter().any(|m| m.name.contains("Haiku")) && models.iter().any(|m| m.older));
	}

	#[cfg(unix)]
	#[tokio::test]
	async fn a_hung_status_check_gives_up_in_time() {
		let dir = scratch("hung");
		let work = dir.join("work");
		let hung = fake(&dir, "claude-hung", "sleep 30");
		let started = std::time::Instant::now();
		assert_eq!(run(&hung, &["auth", "status", "--json"], &work, std::time::Duration::from_millis(300)).await, None);
		assert!(started.elapsed() < std::time::Duration::from_secs(3), "took {:?}", started.elapsed());
		let chatty = fake(&dir, "claude-chatty", "head -c 1048576 /dev/zero | tr '\\0' 'a'");
		let out = run(&chatty, &[], &work, std::time::Duration::from_secs(5)).await.expect("it printed");
		assert_eq!(out.len(), OUTPUT_CAP);
		assert_eq!(parse_claude_status(&out), Availability::Unchecked);
		let _ = std::fs::remove_dir_all(&dir);
	}

	#[test]
	fn a_silent_ollama_is_closed_stopped_or_not_installed() {
		assert_eq!(when_silent(Ollama::NotRunning, true, true), Ollama::AppClosed, "the app also installs the command");
		assert_eq!(when_silent(Ollama::NotRunning, false, true), Ollama::NotRunning);
		assert_eq!(when_silent(Ollama::NotRunning, false, false), Ollama::NotInstalled);
		for answered in [Ollama::Untrusted, Ollama::Models(vec![])] {
			assert_eq!(when_silent(answered.clone(), false, false), answered, "one that answers is there, wherever it is installed");
		}
	}

	#[test]
	fn the_ollama_app_is_looked_for_on_macos_only() {
		let home = Path::new("/Users/me");
		assert_eq!(ollama_apps("macos", Some(home)), [PathBuf::from("/Applications/Ollama.app"), home.join("Applications/Ollama.app")]);
		assert!(ollama_apps("linux", Some(home)).is_empty() && ollama_apps("windows", Some(home)).is_empty());
	}

	#[test]
	fn codex_from_the_chatgpt_app_on_macos_only() {
		let mac: Vec<String> = app_bundled("codex", "macos", Some(Path::new("/Users/op"))).iter().map(|p| p.display().to_string()).collect();
		assert_eq!(mac, ["/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex", "/Users/op/Applications/ChatGPT.app/Contents/Resources/codex-cli/bin/codex"]);
		assert!(app_bundled("codex", "linux", Some(Path::new("/h"))).is_empty());
		assert!(app_bundled("codex", "windows", Some(Path::new("C:\\h"))).is_empty());
		assert!(app_bundled("claude", "macos", Some(Path::new("/Users/op"))).is_empty(), "Claude Code is only ever the CLI");
	}

	#[test]
	fn usual_dirs_per_os() {
		let linux: Vec<String> = usual_dirs("linux", Some(Path::new("/h")), None).iter().map(|p| p.display().to_string()).collect();
		assert_eq!(linux, ["/h/.local/bin", "/h/.claude/local", "/h/.npm-global/bin", "/usr/local/bin", "/opt/homebrew/bin"]);
		let windows = usual_dirs("windows", Some(Path::new("C:\\h")), Some(Path::new("C:\\a")));
		assert_eq!(windows, [Path::new("C:\\a").join("npm"), Path::new("C:\\h").join(".local").join("bin")]);
		assert_eq!(names("codex", "windows"), ["codex.exe", "codex.cmd"]);
		assert_eq!(names("codex", "linux"), ["codex"]);
		assert_eq!(names("claude", "windows"), ["claude.exe"], "a .cmd can't take Claude Code's multi-line prompt argument");
	}

	#[cfg(unix)]
	#[test]
	fn a_cli_in_a_usual_folder_is_found_without_path() {
		use std::os::unix::fs::PermissionsExt;
		let home = std::env::temp_dir().join(format!("sc-gui-find-cli-{}", std::process::id()));
		let bin = home.join(".npm-global/bin");
		std::fs::create_dir_all(&bin).unwrap();
		std::fs::write(bin.join("codex"), "#!/bin/sh\n").unwrap();
		std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o755)).unwrap();
		std::fs::write(bin.join("claude"), "not a program").unwrap();
		std::fs::set_permissions(bin.join("claude"), std::fs::Permissions::from_mode(0o644)).unwrap();
		let dirs = || usual_dirs("linux", Some(&home), None);
		assert_eq!(find_in(&names("codex", "linux"), dirs()), Some(bin.join("codex")));
		assert_eq!(find_in(&names("claude", "linux"), dirs()), None, "a file that can't run isn't the CLI");
		let _ = std::fs::remove_dir_all(&home);
	}
}
