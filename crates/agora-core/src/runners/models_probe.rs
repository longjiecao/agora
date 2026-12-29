//! Per-CLI / ACP / HTTP model discovery with lightweight in-memory caching (R-26).
//!
//! Sources (by priority):
//! 1. Live ACP session cache (`AcpRunner::cached_models`)
//! 2. Native CLI probe (`agy models`)
//! 3. Live OpenAI-compatible `/models` endpoint (Hermes custom provider `config.yaml` + `.env`, or `http_openai`)
//! 4. Curated up-to-date model presets for CLIs without a non-interactive model listing flag
//!
//! Secrets read from `.env` are used ONLY in the Authorization header and are never logged or returned.

use crate::models::{adapter, Agent};
use crate::proc::hidden_tokio_command;
use crate::runners::acp::AcpRunner;
use crate::runners::generic_cli::find_on_path;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub group: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentModelsInfo {
    pub default_model: Option<String>,
    pub current_model: Option<String>,
    pub current_reasoning: Option<String>,
    pub supports_reasoning: bool,
    pub reasoning_options: Vec<String>,
    pub models: Vec<ModelOption>,
    /// "acp_live" | "cli_live" | "http_live" | "preset"
    pub source: String,
}

#[derive(Clone)]
struct CachedProbe {
    fetched_at: Instant,
    default_model: Option<String>,
    models: Vec<ModelOption>,
    source: String,
}

fn probe_cache() -> &'static Mutex<HashMap<String, CachedProbe>> {
    static CACHE: OnceLock<Mutex<HashMap<String, CachedProbe>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn reasoning_capabilities(adapter_type: &str, preset: &str) -> (bool, Vec<String>) {
    let p = preset.trim().to_ascii_lowercase();
    if adapter_type == adapter::CLI_HERMES || p == "hermes" {
        return (true, vec!["low".into(), "medium".into(), "high".into()]);
    }
    if matches!(p.as_str(), "agy-acp" | "agy-cli" | "agy") {
        return (
            true,
            vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
        );
    }
    if matches!(p.as_str(), "claude" | "claude-acp" | "codex" | "codex-acp") {
        return (true, vec!["low".into(), "medium".into(), "high".into()]);
    }
    (false, Vec::new())
}

/// Parse tab-separated output of `agy models` (`<id>\t<Display Name>`).
pub fn parse_agy_models_output(raw: &str) -> Vec<ModelOption> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Fetching ")
            || trimmed.starts_with("Usage:")
            || trimmed.starts_with("Error")
        {
            continue;
        }
        let (id, label) = if let Some((left, right)) = trimmed.split_once('\t') {
            (left.trim(), right.trim())
        } else {
            let mut parts = trimmed.split_whitespace();
            let Some(first) = parts.next() else {
                continue;
            };
            if first.contains(' ') || !first.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/')) {
                continue;
            }
            let rest = trimmed[first.len()..].trim();
            (first, if rest.is_empty() { first } else { rest })
        };
        if id.is_empty() || !seen.insert(id.to_string()) {
            continue;
        }
        out.push(ModelOption {
            id: id.to_string(),
            label: if label.is_empty() {
                id.to_string()
            } else {
                label.to_string()
            },
            group: "live".to_string(),
        });
    }
    out
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HermesModelConfig {
    pub default_model: Option<String>,
    pub provider: Option<String>,
    pub base_url: Option<String>,
    pub key_env: Option<String>,
}

/// Blank-line & comment-tolerant parser for the `model:` section in Hermes `config.yaml`.
pub fn parse_hermes_config_model_block(yaml: &str) -> HermesModelConfig {
    let mut out = HermesModelConfig::default();
    let mut in_model = false;
    for line in yaml.lines() {
        let trimmed = line.trim();
        if !line.starts_with(' ') && !line.starts_with('\t') && !trimmed.is_empty() && !trimmed.starts_with('#') {
            in_model = trimmed == "model:" || trimmed.starts_with("model:");
            continue;
        }
        if !in_model || trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Only read direct keys under `model:` (2-space indented, stop on deeper nested lists if needed)
        let indent = line.chars().take_while(|c| *c == ' ' || *c == '\t').count();
        if indent == 0 {
            in_model = false;
            continue;
        }
        let Some((k, v)) = trimmed.split_once(':') else {
            continue;
        };
        let key = k.trim();
        // Strip inline comments outside quotes
        let raw_val = v.trim();
        let val = if let Some(stripped) = raw_val.strip_prefix('"') {
            stripped.split('"').next().unwrap_or("").trim().to_string()
        } else if let Some(stripped) = raw_val.strip_prefix('\'') {
            stripped.split('\'').next().unwrap_or("").trim().to_string()
        } else {
            raw_val
                .split('#')
                .next()
                .unwrap_or("")
                .trim()
                .to_string()
        };
        if val.is_empty() || val == "null" || val == "~" {
            continue;
        }
        match key {
            "default" | "model" => {
                if out.default_model.is_none() {
                    out.default_model = Some(val);
                }
            }
            "provider" => out.provider = Some(val),
            "base_url" => out.base_url = Some(val),
            "key_env" => out.key_env = Some(val),
            _ => {}
        }
    }
    out
}

fn resolve_hermes_home(bin_path: Option<&str>) -> Option<PathBuf> {
    if let Ok(env_home) = std::env::var("HERMES_HOME") {
        let p = PathBuf::from(env_home.trim());
        if p.join("config.yaml").is_file() {
            return Some(p);
        }
    }
    if let Some(bp) = bin_path {
        let p = Path::new(bp);
        // e.g. G:\Hermes\bin\hermes.exe -> G:\Hermes
        if let Some(parent) = p.parent().and_then(|d| d.parent()) {
            if parent.join("config.yaml").is_file() {
                return Some(parent.to_path_buf());
            }
        }
    }
    if let Some(home) = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME")) {
        let p = PathBuf::from(home).join(".hermes");
        if p.join("config.yaml").is_file() {
            return Some(p);
        }
    }
    None
}

fn read_secret_from_env_file(home: &Path, key_name: &str) -> Option<String> {
    if let Ok(v) = std::env::var(key_name) {
        if !v.trim().is_empty() {
            return Some(v.trim().to_string());
        }
    }
    let env_path = home.join(".env");
    let raw = std::fs::read_to_string(env_path).ok()?;
    let prefix = format!("{key_name}=");
    for line in raw.lines() {
        let s = line.trim();
        if let Some(rest) = s.strip_prefix(&prefix) {
            let val = rest.trim().trim_matches('"').trim_matches('\'').trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

async fn fetch_openai_models_endpoint(base_url: &str, api_key: Option<&str>) -> Vec<ModelOption> {
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
    else {
        return Vec::new();
    };
    let mut req = client.get(&url);
    if let Some(k) = api_key.filter(|s| !s.trim().is_empty()) {
        req = req.bearer_auth(k.trim());
    }
    let Ok(resp) = req.send().await else {
        return Vec::new();
    };
    if !resp.status().is_success() {
        return Vec::new();
    }
    let Ok(val) = resp.json::<serde_json::Value>().await else {
        return Vec::new();
    };
    let arr = val
        .get("data")
        .and_then(|v| v.as_array())
        .or_else(|| val.get("models").and_then(|v| v.as_array()));
    let Some(items) = arr else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for item in items {
        let id = item
            .get("id")
            .or_else(|| item.get("name"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let Some(id) = id else {
            continue;
        };
        if !seen.insert(id.to_string()) {
            continue;
        }
        let label = item
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id);
        out.push(ModelOption {
            id: id.to_string(),
            label: label.to_string(),
            group: "live".to_string(),
        });
    }
    out
}

async fn probe_agy_cli_models(bin_override: Option<&str>) -> Vec<ModelOption> {
    let bin = bin_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| find_on_path("agy"));
    let Some(bin) = bin else {
        return Vec::new();
    };
    let mut cmd = hidden_tokio_command(&bin);
    cmd.arg("models")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let Ok(Ok(output)) = tokio::time::timeout(Duration::from_secs(8), cmd.output()).await else {
        return Vec::new();
    };
    let stdout = String::from_utf8_lossy(&output.stdout);
    parse_agy_models_output(&stdout)
}

/// Curated fallback models for CLIs that lack a fast non-interactive model listing subcommand.
pub fn preset_models_for(preset: &str) -> Vec<ModelOption> {
    let mk = |items: &[(&str, &str)]| -> Vec<ModelOption> {
        items
            .iter()
            .map(|(id, label)| ModelOption {
                id: (*id).to_string(),
                label: (*label).to_string(),
                group: "preset".to_string(),
            })
            .collect()
    };
    match preset.trim().to_ascii_lowercase().as_str() {
        "claude" | "claude-acp" => mk(&[
            ("claude-opus-4-6", "Claude Opus 4.6"),
            ("claude-sonnet-4-6", "Claude Sonnet 4.6"),
            ("claude-haiku-4-5", "Claude Haiku 4.5"),
        ]),
        "codex" | "codex-acp" => mk(&[
            ("gpt-5.4", "GPT-5.4"),
            ("gpt-5.3-codex", "GPT-5.3 Codex"),
            ("o3", "OpenAI o3"),
            ("o4-mini", "OpenAI o4-mini"),
        ]),
        "gemini" | "gemini-acp" => mk(&[
            ("gemini-2.5-pro", "Gemini 2.5 Pro"),
            ("gemini-2.5-flash", "Gemini 2.5 Flash"),
        ]),
        "opencode" | "opencode-acp" => mk(&[
            ("anthropic/claude-sonnet-4-6", "Claude Sonnet 4.6"),
            ("openai/gpt-5.4", "GPT-5.4"),
            ("deepseek/deepseek-chat", "DeepSeek Chat"),
        ]),
        "http_openai" => mk(&[
            ("deepseek-chat", "DeepSeek Chat"),
            ("deepseek-reasoner", "DeepSeek Reasoner"),
            ("gpt-4o", "GPT-4o"),
            ("qwen2.5-coder:32b", "Qwen 2.5 Coder (Ollama)"),
        ]),
        _ => Vec::new(),
    }
}

/// Probe live or preset models for an existing room agent.
pub async fn probe_models_for_agent(
    agent: &Agent,
    acp: &AcpRunner,
    force_refresh: bool,
) -> AgentModelsInfo {
    let preset = agent
        .adapter_config
        .get("preset")
        .and_then(|v| v.as_str())
        .unwrap_or(if agent.adapter_type == adapter::CLI_HERMES {
            "hermes"
        } else if agent.adapter_type == adapter::HTTP_OPENAI {
            "http_openai"
        } else {
            ""
        })
        .to_string();
    let bin_path = agent
        .adapter_config
        .get("bin_path")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let (supports_reasoning, reasoning_options) =
        reasoning_capabilities(&agent.adapter_type, &preset);

    // 1. Fast path: live cached models from an active ACP session!
    if agent.adapter_type == adapter::CLI_ACP && !force_refresh {
        let (def, cached) = acp.cached_models(&agent.room_id, &agent.id);
        if !cached.is_empty() {
            return AgentModelsInfo {
                default_model: def,
                current_model: agent.model.clone(),
                current_reasoning: agent.reasoning.clone(),
                supports_reasoning,
                reasoning_options,
                models: cached,
                source: "acp_live".to_string(),
            };
        }
    }

    let cache_key = format!(
        "{}:{}:{}",
        agent.adapter_type,
        preset,
        bin_path.as_deref().unwrap_or("")
    );
    if !force_refresh {
        if let Some(hit) = probe_cache().lock().unwrap().get(&cache_key).cloned() {
            if hit.fetched_at.elapsed() < CACHE_TTL {
                return AgentModelsInfo {
                    default_model: hit.default_model,
                    current_model: agent.model.clone(),
                    current_reasoning: agent.reasoning.clone(),
                    supports_reasoning,
                    reasoning_options,
                    models: hit.models,
                    source: hit.source,
                };
            }
        }
    }

    let (default_model, models, source) = probe_by_engine(
        &agent.adapter_type,
        &preset,
        bin_path.as_deref(),
        &agent.adapter_config,
    )
    .await;

    probe_cache().lock().unwrap().insert(
        cache_key,
        CachedProbe {
            fetched_at: Instant::now(),
            default_model: default_model.clone(),
            models: models.clone(),
            source: source.clone(),
        },
    );

    AgentModelsInfo {
        default_model,
        current_model: agent.model.clone(),
        current_reasoning: agent.reasoning.clone(),
        supports_reasoning,
        reasoning_options,
        models,
        source,
    }
}

/// Probe live or preset models for a preset ID (used in the "+ Add Agent" modal).
pub async fn probe_models_for_preset(preset: &str, force_refresh: bool) -> AgentModelsInfo {
    let norm = preset.trim().to_ascii_lowercase();
    let adapter_type = if norm == "hermes" {
        adapter::CLI_HERMES
    } else if norm == "http_openai" {
        adapter::HTTP_OPENAI
    } else if norm.ends_with("-acp") {
        adapter::CLI_ACP
    } else {
        adapter::CLI_GENERIC
    };
    let (supports_reasoning, reasoning_options) = reasoning_capabilities(adapter_type, &norm);
    let cache_key = format!("preset:{adapter_type}:{norm}");

    if !force_refresh {
        if let Some(hit) = probe_cache().lock().unwrap().get(&cache_key).cloned() {
            if hit.fetched_at.elapsed() < CACHE_TTL {
                return AgentModelsInfo {
                    default_model: hit.default_model,
                    current_model: None,
                    current_reasoning: None,
                    supports_reasoning,
                    reasoning_options,
                    models: hit.models,
                    source: hit.source,
                };
            }
        }
    }

    let (default_model, models, source) =
        probe_by_engine(adapter_type, &norm, None, &serde_json::Value::Null).await;

    probe_cache().lock().unwrap().insert(
        cache_key,
        CachedProbe {
            fetched_at: Instant::now(),
            default_model: default_model.clone(),
            models: models.clone(),
            source: source.clone(),
        },
    );

    AgentModelsInfo {
        default_model,
        current_model: None,
        current_reasoning: None,
        supports_reasoning,
        reasoning_options,
        models,
        source,
    }
}

async fn probe_by_engine(
    adapter_type: &str,
    preset: &str,
    bin_path: Option<&str>,
    adapter_config: &serde_json::Value,
) -> (Option<String>, Vec<ModelOption>, String) {
    let norm_preset = preset.trim().to_ascii_lowercase();

    // 1. Antigravity (`agy-acp` / `agy-cli`)
    if matches!(norm_preset.as_str(), "agy-acp" | "agy-cli" | "agy") {
        let live = probe_agy_cli_models(bin_path).await;
        if !live.is_empty() {
            return (None, live, "cli_live".to_string());
        }
    }

    // 2. Hermes CLI: read `config.yaml` + live `/v1/models`
    if adapter_type == adapter::CLI_HERMES || norm_preset == "hermes" {
        if let Some(home) = resolve_hermes_home(bin_path) {
            if let Ok(raw_yaml) = std::fs::read_to_string(home.join("config.yaml")) {
                let hcfg = parse_hermes_config_model_block(&raw_yaml);
                let mut models = Vec::new();
                if let Some(ref url) = hcfg.base_url {
                    let key = hcfg
                        .key_env
                        .as_deref()
                        .and_then(|k| read_secret_from_env_file(&home, k));
                    models = fetch_openai_models_endpoint(url, key.as_deref()).await;
                }
                if !models.is_empty() {
                    return (hcfg.default_model, models, "http_live".to_string());
                }
                if let Some(def) = hcfg.default_model {
                    let fallback = vec![ModelOption {
                        id: def.clone(),
                        label: def.clone(),
                        group: "preset".to_string(),
                    }];
                    return (Some(def), fallback, "preset".to_string());
                }
            }
        }
        return (None, Vec::new(), "preset".to_string());
    }

    // 3. HTTP OpenAI compatible endpoint
    if adapter_type == adapter::HTTP_OPENAI || norm_preset == "http_openai" {
        let base_url = adapter_config
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| std::env::var("OPENAI_BASE_URL").ok());
        if let Some(url) = base_url.filter(|s| !s.trim().is_empty()) {
            let api_key = adapter_config
                .get("api_key")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| std::env::var("OPENAI_API_KEY").ok());
            let live = fetch_openai_models_endpoint(&url, api_key.as_deref()).await;
            if !live.is_empty() {
                return (None, live, "http_live".to_string());
            }
        }
        return (None, preset_models_for("http_openai"), "preset".to_string());
    }

    // 4. Curated presets for Claude / Codex / Gemini / OpenCode / etc.
    (None, preset_models_for(&norm_preset), "preset".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_agy_models_tab_output() {
        let sample = "\
Fetching available models...
gemini-4-neon-high\tGemini Neon (High)
claude-opus-5-5-high\tClaude Opus 5.5 (High)
gemini-4-neon-high\tDuplicate Should Be Ignored
";
        let list = parse_agy_models_output(sample);
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].id, "gemini-4-neon-high");
        assert_eq!(list[0].label, "Gemini Neon (High)");
        assert_eq!(list[1].id, "claude-opus-5-5-high");
    }

    #[test]
    fn parses_hermes_config_model_block_with_comments_and_blanks() {
        let yaml = r#"
terminal:
  backend: local

model:
  # Default model
  default: "deepseek-v4-pro"

  # Provider config
  provider: custom
  base_url: "http://127.0.0.1:7864/v1" # inline comment
  key_env: HERMES_PROVIDER_CUSTOM_KEY

logging:
  level: info
"#;
        let parsed = parse_hermes_config_model_block(yaml);
        assert_eq!(parsed.default_model.as_deref(), Some("deepseek-v4-pro"));
        assert_eq!(parsed.provider.as_deref(), Some("custom"));
        assert_eq!(parsed.base_url.as_deref(), Some("http://127.0.0.1:7864/v1"));
        assert_eq!(parsed.key_env.as_deref(), Some("HERMES_PROVIDER_CUSTOM_KEY"));
    }
}
