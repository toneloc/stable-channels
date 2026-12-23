//! Which model answers: what Claude Code and Codex offer, the choices kept between runs, and the Ollama models to suggest.
// The web build shows the Assistant page but can't run an agent, so it never lists models.
#![cfg_attr(not(feature = "native"), allow(dead_code))]

use serde_json::Value;

/// A model Claude Code or Codex offers, as it lists them itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliModel {
	/// What the CLI is asked for.
	pub id: String,
	pub name: String,
	pub about: String,
	/// The one it uses when it isn't asked for any.
	pub default: bool,
	/// From an earlier generation, listed under the current ones.
	pub older: bool,
	/// The effort levels it takes, of the ones in `EFFORTS`.
	pub efforts: Vec<&'static str>,
}

/// The effort levels offered, lowest first, with the names shown.
pub const EFFORTS: [(&str, &str); 5] = [("low", "Low"), ("medium", "Medium"), ("high", "High"), ("xhigh", "X-high"), ("max", "Max")];

/// The level in use until another is chosen.
pub const DEFAULT_EFFORT: &str = "medium";

/// What a CLI is asked for: a model and an effort level, each left to it when None.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Asked {
	pub model: Option<String>,
	pub effort: Option<&'static str>,
}

/// The model chosen for each provider; None follows its default.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Picks {
	pub claude: Option<String>,
	pub codex: Option<String>,
	pub ollama: Option<String>,
	pub claude_effort: Option<String>,
	pub codex_effort: Option<String>,
}

/// An Ollama model to suggest: all can use tools and fit a normal laptop. Sizes are rounded, as Ollama's differ between computers.
#[derive(Debug, PartialEq, Eq)]
pub struct Pull {
	pub tag: &'static str,
	pub label: &'static str,
}

pub const PULLS: [Pull; 4] = [
	Pull { tag: "qwen3.5:4b", label: "Qwen 3.5 4B \u{b7} 4 GB" },
	Pull { tag: "qwen3.5:9b", label: "Qwen 3.5 9B \u{b7} 7 GB \u{b7} suggested" },
	Pull { tag: "gemma4:12b", label: "Gemma 4 12B \u{b7} 8 GB" },
	Pull { tag: "ministral-3:14b", label: "Ministral 3 14B \u{b7} 9 GB" },
];
pub const SUGGESTED_PULL: &str = "qwen3.5:9b";

/// Whether text can be a model's id; anything else, a flag above all, never reaches a command line.
pub fn is_model_id(id: &str) -> bool {
	id.len() <= 200 && id.starts_with(|c: char| c.is_ascii_alphanumeric()) && id.chars().all(|c| c.is_ascii_alphanumeric() || "._-:/[]@".contains(c))
}

/// The levels a CLI lists for a model, as names or as objects with one; levels that hand work to other agents or run on for long aren't offered.
fn efforts(listed: &Value) -> Vec<&'static str> {
	let listed = listed.as_array().map(Vec::as_slice).unwrap_or(&[]);
	let has = |level: &str| listed.iter().any(|e| e == level || e["reasoningEffort"] == level);
	EFFORTS.iter().map(|(level, _)| *level).filter(|level| has(level)).collect()
}

/// The models in Claude Code's answer to `initialize`.
pub fn parse_claude_models(line: &Value) -> Vec<CliModel> {
	let text = |m: &Value, key: &str| m.get(key).and_then(Value::as_str).unwrap_or("").to_string();
	let rows = line.pointer("/response/response/models").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
	let default = rows.iter().find(|m| m["value"] == "default");
	// The default row only points at another one, so that one is marked instead.
	let resolved = default.map(|m| text(m, "resolvedModel")).filter(|r| !r.is_empty());
	let mut models: Vec<CliModel> = rows
		.iter()
		.filter(|m| m["value"] != "default" && is_model_id(&text(m, "value")))
		.map(|m| CliModel { id: text(m, "value"), name: text(m, "displayName"), about: text(m, "description"), default: false, older: m["overflow"] == true, efforts: efforts(&m["supportedEffortLevels"]) })
		.collect();
	match rows.iter().filter(|m| m["value"] != "default").find(|m| resolved.as_deref() == m["resolvedModel"].as_str()).map(|m| text(m, "value")) {
		Some(id) => models.iter_mut().filter(|m| m.id == id).for_each(|m| m.default = true),
		None => {
			if let Some(m) = default {
				models.insert(0, CliModel { id: "default".into(), name: "Default".into(), about: text(m, "description"), default: true, older: false, efforts: efforts(&m["supportedEffortLevels"]) });
			}
		},
	}
	models
}

/// The models in Codex's `model/list`.
pub fn parse_codex_models(result: &Value) -> Vec<CliModel> {
	let text = |m: &Value, key: &str| m.get(key).and_then(Value::as_str).unwrap_or("").to_string();
	let rows = result.get("data").and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[]);
	rows.iter()
		.filter(|m| m["hidden"] != true && is_model_id(&text(m, "model")))
		.map(|m| CliModel { id: text(m, "model"), name: text(m, "displayName"), about: text(m, "description"), default: m["isDefault"] == true, older: false, efforts: efforts(&m["supportedReasoningEfforts"]) })
		.collect()
}

#[cfg(feature = "native")]
fn picks_path() -> Option<std::path::PathBuf> {
	dirs::config_dir().map(|dir| dir.join("lsp-server-gui").join("assistant-models.json"))
}

#[cfg(feature = "native")]
pub fn load_picks_from(path: &std::path::Path) -> Picks {
	let saved: Picks = std::fs::read_to_string(path).ok().and_then(|text| serde_json::from_str(&text).ok()).unwrap_or_default();
	let known = |pick: Option<String>| pick.filter(|id| is_model_id(id));
	Picks { claude: known(saved.claude), codex: known(saved.codex), ollama: known(saved.ollama), claude_effort: known(saved.claude_effort), codex_effort: known(saved.codex_effort) }
}

#[cfg(feature = "native")]
pub fn save_picks_to(path: &std::path::Path, picks: &Picks) -> std::io::Result<()> {
	if let Some(dir) = path.parent() {
		std::fs::create_dir_all(dir)?;
	}
	std::fs::write(path, serde_json::to_string_pretty(picks)?)
}

/// The choices kept from the last run.
#[cfg(feature = "native")]
#[cfg_attr(test, allow(dead_code))]
pub fn load_picks() -> Picks {
	picks_path().map(|path| load_picks_from(&path)).unwrap_or_default()
}

/// Keeps the choices for the next run; if they can't be written they last until the app closes.
#[cfg(feature = "native")]
#[cfg_attr(test, allow(dead_code))]
pub fn save_picks(picks: &Picks) {
	if let Some(path) = picks_path() {
		let _ = save_picks_to(&path, picks);
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use serde_json::json;

	#[test]
	fn a_model_id_is_never_a_flag_or_a_path() {
		for ok in ["sonnet", "claude-opus-5-5", "claude-haiku-4-5-20251001", "gpt-6.2-sol", "llama3.2:latest", "hf.co/org/model:Q4_K_M", "opus[1m]"] {
			assert!(is_model_id(ok), "{ok}");
		}
		for bad in ["", "-p", "--dangerously-skip-permissions", "a b", "a\nb", "a\"b", "/etc/passwd", "../x", &"m".repeat(201)] {
			assert!(!is_model_id(bad), "{bad:?}");
		}
	}

	fn claude_answer() -> Value {
		let m = |value: &str, resolved: &str, name: &str, about: &str| json!({"value": value, "resolvedModel": resolved, "displayName": name, "description": about});
		let mut old = m("claude-opus-5-5", "claude-opus-5-5", "Opus 5.5", "For complex work and everyday tasks");
		old["overflow"] = json!(true);
		json!({"type": "control_response", "response": {"subtype": "success", "request_id": "models", "response": {"models": [
			m("default", "claude-opus-5-6", "Default (recommended)", "Opus 5.6 · For complex work and everyday tasks"),
			m("opus", "claude-opus-5-6", "Opus 5.6", "For complex work and everyday tasks"),
			m("sonnet", "claude-sonnet-5-6", "Sonnet 5.6", "Most efficient for simpler tasks"),
			m("--evil", "x", "Evil", ""),
			old,
		]}}})
	}

	#[test]
	fn claude_codes_list_marks_its_default_and_its_older_models() {
		let models = parse_claude_models(&claude_answer());
		let rows: Vec<_> = models.iter().map(|m| (m.id.as_str(), m.name.as_str(), m.default, m.older)).collect();
		assert_eq!(rows, [("opus", "Opus 5.6", true, false), ("sonnet", "Sonnet 5.6", false, false), ("claude-opus-5-5", "Opus 5.5", false, true)]);
		assert_eq!(models[1].about, "Most efficient for simpler tasks");
		assert!(parse_claude_models(&json!({"type": "system"})).is_empty());
	}

	#[test]
	fn a_claude_default_that_is_no_other_row_gets_its_own() {
		let mut answer = claude_answer();
		answer["response"]["response"]["models"][0]["resolvedModel"] = json!("claude-custom-1");
		let models = parse_claude_models(&answer);
		assert_eq!((models[0].id.as_str(), models[0].name.as_str(), models[0].default), ("default", "Default", true));
		assert_eq!(models.iter().filter(|m| m.default).count(), 1);
	}

	#[test]
	fn codexs_list_keeps_its_order_and_drops_hidden_models() {
		let m = |id: &str, name: &str, hidden: bool, default: bool| json!({"id": id, "model": id, "displayName": name, "description": "About it.", "hidden": hidden, "isDefault": default});
		let models = parse_codex_models(&json!({"data": [m("gpt-6.3-astra", "GPT-6.3-Astra", false, true), m("gpt-secret", "Secret", true, false), m("gpt-6-luna", "GPT-6-Luna", false, false)]}));
		let rows: Vec<_> = models.iter().map(|m| (m.id.as_str(), m.name.as_str(), m.default)).collect();
		assert_eq!(rows, [("gpt-6.3-astra", "GPT-6.3-Astra", true), ("gpt-6-luna", "GPT-6-Luna", false)]);
		assert!(parse_codex_models(&json!({})).is_empty());
	}

	#[test]
	fn each_model_brings_the_effort_levels_it_takes() {
		let mut answer = claude_answer();
		answer["response"]["response"]["models"][2]["supportedEffortLevels"] = json!(["max", "low", "ultra", "high"]);
		let models = parse_claude_models(&answer);
		assert_eq!(models[1].efforts, ["low", "high", "max"], "lowest first, and only the ones this app offers");
		assert!(models[2].efforts.is_empty(), "one that takes none");
		let efforts = json!([{"reasoningEffort": "medium", "description": ""}, {"reasoningEffort": "persistent", "description": ""}]);
		let models = parse_codex_models(&json!({"data": [{"model": "gpt-6-luna", "displayName": "GPT-6-Luna", "supportedReasoningEfforts": efforts}]}));
		assert_eq!(models[0].efforts, ["medium"]);
	}

	#[test]
	fn the_suggested_pull_is_one_of_them() {
		assert!(PULLS.iter().any(|p| p.tag == SUGGESTED_PULL));
		assert!(PULLS.iter().all(|p| is_model_id(p.tag)));
		assert!(PULLS.iter().all(|p| p.label.chars().count() <= 32), "the panel's dropdown cuts off longer ones");
	}

	#[cfg(feature = "native")]
	#[test]
	fn choices_survive_a_restart_and_a_bad_file_means_none() {
		let dir = std::env::temp_dir().join(format!("sc-picks-{}", crate::agent::random_hex(6)));
		let path = dir.join("lsp-server-gui").join("assistant-models.json");
		assert_eq!(load_picks_from(&path), Picks::default(), "no file yet");
		let picks = Picks { claude: Some("sonnet".into()), codex: None, ollama: Some("qwen3.5:9b".into()), claude_effort: Some("high".into()), codex_effort: Some("low".into()) };
		save_picks_to(&path, &picks).unwrap();
		assert_eq!(load_picks_from(&path), picks);
		std::fs::write(&path, r#"{"claude": "--dangerously-skip-permissions", "codex": "gpt-6.2-sol", "later": 1}"#).unwrap();
		assert_eq!(load_picks_from(&path), Picks { codex: Some("gpt-6.2-sol".into()), ..Picks::default() }, "a flag is no model");
		std::fs::write(&path, "junk").unwrap();
		assert_eq!(load_picks_from(&path), Picks::default());
		let _ = std::fs::remove_dir_all(&dir);
	}
}
