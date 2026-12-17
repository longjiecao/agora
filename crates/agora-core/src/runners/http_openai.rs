//! HTTP OpenAI-compatible runner (`http_openai`).
//!
//! Zero-subprocess backend: POSTs `{base_url}/chat/completions` (DeepSeek by
//! default, but any OpenAI-compatible endpoint works), honours the cancel watch
//! channel via `tokio::select!`, and reports token usage + `@human` escalation.

use crate::models::{adapter, parse_mentions, AgentStatus};
use crate::runner::{AgentEvent, AgentRunner, BoxFuture, RunRequest};
use crate::runners::hermes::extract_escalation;
use anyhow::Result;
use serde_json::Value;
use tokio::sync::{mpsc, watch};

const FALLBACK_COST_PER_1K: f64 = 0.001;
const DEFAULT_BASE_URL: &str = "https://api.deepseek.com/v1";
const DEFAULT_MODEL: &str = "deepseek-chat";

pub struct HttpOpenAiRunner {
    client: reqwest::Client,
}

impl Default for HttpOpenAiRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpOpenAiRunner {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(15))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

/// Build the `chat/completions` request payload. Pure function for unit tests.
pub fn build_payload(model: &str, system: &str, user: &str, temperature: Option<f64>) -> Value {
    let mut body = serde_json::json!({
        "model": model,
        "messages": [
            { "role": "system", "content": system },
            { "role": "user", "content": user }
        ],
        "stream": false
    });
    if let Some(t) = temperature {
        body["temperature"] = serde_json::json!(t);
    }
    body
}

/// Extract `(content, prompt_tokens, completion_tokens)` from a response body.
/// Pure function for unit tests. Returns `None` when there is no content.
pub fn parse_response(body: &Value) -> Option<(String, i64, i64)> {
    let content = body
        .get("choices")?
        .get(0)?
        .get("message")?
        .get("content")?
        .as_str()?
        .trim()
        .to_string();
    if content.is_empty() {
        return None;
    }
    let usage = body.get("usage");
    let prompt_tokens = usage
        .and_then(|u| u.get("prompt_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let completion_tokens = usage
        .and_then(|u| u.get("completion_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    Some((content, prompt_tokens, completion_tokens))
}

impl AgentRunner for HttpOpenAiRunner {
    fn adapter_type(&self) -> &'static str {
        adapter::HTTP_OPENAI
    }

    fn run<'a>(
        &'a self,
        req: RunRequest,
        tx: mpsc::UnboundedSender<AgentEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let cfg = &req.agent.adapter_config;

            let base_url = cfg
                .get("base_url")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_BASE_URL)
                .trim_end_matches('/');
            let api_key_env = cfg
                .get("api_key_env")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("DEEPSEEK_API_KEY");
            let api_key = cfg
                .get("api_key")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(String::from)
                .or_else(|| std::env::var(api_key_env).ok().filter(|s| !s.trim().is_empty()));
            let Some(api_key) = api_key else {
                let _ = tx.send(AgentEvent::Error {
                    message: format!("http_openai 缺少 API Key（`api_key` 或环境变量 {api_key_env}）"),
                });
                return Ok(());
            };
            let temperature = cfg.get("temperature").and_then(|v| v.as_f64());
            let model = req
                .agent
                .model
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or(DEFAULT_MODEL);

            // System message: role + anti-sycophancy guardrails.
            let mut system = req.agent.system_prompt.trim().to_string();
            if req.anti_sycophancy {
                if !system.is_empty() {
                    system.push_str("\n\n");
                }
                system.push_str(
                    "【严格审查约束】禁止空泛赞美；若发现边界条件、并发、性能或安全风险，必须明确指出至少 2 点具体问题。",
                );
            }

            // User message: task + collaboration guardrails.
            let mut user = req.prompt.clone();
            user.push_str(
                "\n\n【协作规范】若遇到根本性需求歧义、权限受限或无法独立解决的阻塞，请在回复中明确 @human 说明卡点与可选方案。最终回复控制在 500 字以内。",
            );

            let payload = build_payload(model, &system, &user, temperature);

            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Thinking,
                label: format!("正在调用 {model}"),
            });

            let url = format!("{base_url}/chat/completions");
            let request = self
                .client
                .post(&url)
                .bearer_auth(&api_key)
                .json(&payload)
                .send();
            tokio::pin!(request);

            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Working,
                label: "正在等待模型响应".to_string(),
            });

            let hard_budget_secs = req.run_budget_secs.max(1);
            let started_at = tokio::time::Instant::now();
            let deadline =
                tokio::time::sleep(std::time::Duration::from_secs(hard_budget_secs));
            tokio::pin!(deadline);

            let fut = async {
                let resp = request.await.map_err(|e| format!("请求 {model} 失败: {e}"))?;
                let status = resp.status();
                let body: Value = resp
                    .json()
                    .await
                    .map_err(|e| format!("解析响应失败 (HTTP {status}): {e}"))?;
                Ok::<(reqwest::StatusCode, Value), String>((status, body))
            };
            tokio::pin!(fut);

            let (status, body) = tokio::select! {
                _ = &mut deadline => {
                    let msg = crate::runner::format_timeout_error(
                        false,
                        hard_budget_secs,
                        started_at.elapsed().as_secs(),
                        0,
                        Some(&format!("等待 HTTP API ({model}) 响应")),
                        started_at.elapsed().as_secs(),
                    );
                    let _ = tx.send(AgentEvent::Error { message: msg });
                    return Ok(());
                }
                _ = crate::runner::wait_for_cancel(&mut cancel) => {
                    let _ = tx.send(AgentEvent::Error {
                        message: "任务已被用户中止".to_string(),
                    });
                    return Ok(());
                }
                res = &mut fut => match res {
                    Ok(v) => v,
                    Err(msg) => {
                        let _ = tx.send(AgentEvent::Error { message: msg });
                        return Ok(());
                    }
                }
            };

            if !status.is_success() {
                let err = body
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| body.to_string());
                let _ = tx.send(AgentEvent::Error {
                    message: format!(
                        "HTTP {status}: {}",
                        err.chars().take(300).collect::<String>()
                    ),
                });
                return Ok(());
            }

            let Some((reply, prompt_tokens, completion_tokens)) = parse_response(&body) else {
                let _ = tx.send(AgentEvent::Error {
                    message: "模型返回空内容".to_string(),
                });
                return Ok(());
            };

            if prompt_tokens > 0 || completion_tokens > 0 {
                let cost =
                    ((prompt_tokens + completion_tokens) as f64 / 1000.0) * FALLBACK_COST_PER_1K;
                let _ = tx.send(AgentEvent::Usage {
                    input_tokens: prompt_tokens,
                    output_tokens: completion_tokens,
                    cost_usd: cost,
                    source: "http_usage".to_string(),
                });
            } else {
                let est_in = ((system.chars().count() + user.chars().count()) as i64 / 3).max(1);
                let est_out = (reply.chars().count() as i64 / 3).max(1);
                let cost = ((est_in + est_out) as f64 / 1000.0) * FALLBACK_COST_PER_1K;
                let _ = tx.send(AgentEvent::Usage {
                    input_tokens: est_in,
                    output_tokens: est_out,
                    cost_usd: cost,
                    source: "estimate".to_string(),
                });
            }

            // Avoid duplicate double-posting: emit EITHER a DecisionCard OR a normal FinalReply.
            if let Some((reason, options)) = extract_escalation(&reply) {
                let _ = tx.send(AgentEvent::DecisionRequested {
                    reason: if reply.len() > reason.len() {
                        reply.clone()
                    } else {
                        reason
                    },
                    options,
                });
            } else {
                let mentions = parse_mentions(&reply);
                let _ = tx.send(AgentEvent::FinalReply {
                    summary: reply,
                    mentions,
                });
            }
            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Idle,
                label: "空闲".to_string(),
            });
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_minimal_payload() {
        let p = build_payload("deepseek-chat", "you are helpful", "hi", None);
        assert_eq!(p["model"], "deepseek-chat");
        assert_eq!(p["messages"][0]["role"], "system");
        assert_eq!(p["messages"][0]["content"], "you are helpful");
        assert_eq!(p["messages"][1]["role"], "user");
        assert_eq!(p["messages"][1]["content"], "hi");
        assert_eq!(p["stream"], false);
        assert!(p.get("temperature").is_none());
    }

    #[test]
    fn builds_payload_with_temperature() {
        let p = build_payload("m", "s", "u", Some(0.7));
        assert_eq!(p["temperature"], 0.7);
    }

    #[test]
    fn parses_typical_response() {
        let body = serde_json::json!({
            "choices": [{ "message": { "content": "你好 @human" } }],
            "usage": { "prompt_tokens": 120, "completion_tokens": 30 }
        });
        assert_eq!(
            parse_response(&body),
            Some(("你好 @human".to_string(), 120, 30))
        );
    }

    #[test]
    fn parse_returns_none_without_content() {
        assert!(parse_response(&serde_json::json!({"choices": []})).is_none());
        assert!(parse_response(&serde_json::json!({"choices": [{"message": {}}]})).is_none());
        assert!(parse_response(&serde_json::json!({"choices": [{"message": {"content": "  "}}]})).is_none());
    }
}
