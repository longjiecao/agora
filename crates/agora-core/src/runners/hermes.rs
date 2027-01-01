//! Hermes CLI runner (`cli_hermes`).
//!
//! Always uses `hermes chat --query-file <tmp_utf8> --format stream-json -Q --source <src>`
//! so it never hits Windows' 8191-char CLI limit, never trips `-` option parsing,
//! streams live tool events, tracks exact token usage, enforces a loop circuit-breaker,
//! and binds the subprocess to a Windows Job Object so Stop kills the whole tree.

use crate::models::{adapter, parse_mentions, AgentStatus, DecisionOption};
use crate::proc::hidden_tokio_command;
use crate::runner::{AgentEvent, AgentRunner, BoxFuture, RunRequest};
use anyhow::{Context, Result};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::{mpsc, watch};

/// Conservative fallback pricing ($/1K tokens) when stream-json does not include cost.
const FALLBACK_COST_PER_1K: f64 = 0.001;
/// Number of repeated similar tool errors before triggering loop circuit-breaker.
const LOOP_BREAKER_THRESHOLD: usize = 3;

pub struct HermesCliRunner {
    pub default_bin: String,
}

impl Default for HermesCliRunner {
    fn default() -> Self {
        let bin = std::env::var("HERMES_BIN")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if let Some(found) = crate::runners::generic_cli::default_hermes_home_bin() {
                    return found;
                }
                "hermes".to_string()
            });
        Self { default_bin: bin }
    }
}

impl HermesCliRunner {
    pub fn new(bin: impl Into<String>) -> Self {
        Self {
            default_bin: bin.into(),
        }
    }

    fn resolve_bin(&self, req: &RunRequest) -> String {
        req.agent
            .adapter_config
            .get("bin_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| self.default_bin.clone())
    }

    /// Best-effort deletion of a transient Hermes CLI session (e.g. from isolated
    /// `__summary__`, `__compact__`, or `__distill_skill__` side-channel runs) so
    /// temporary sessions do not accumulate in Hermes's local `state.db`.
    pub async fn delete_session(&self, bin_override: Option<&str>, session_id: &str) {
        let sid = session_id.trim();
        if sid.is_empty() || sid.starts_with('-') {
            return;
        }
        let bin = bin_override
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.default_bin.as_str());
        let mut cmd = hidden_tokio_command(bin);
        cmd.env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUTF8", "1")
            .args(["sessions", "delete", "--yes", sid])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        match tokio::time::timeout(std::time::Duration::from_secs(10), cmd.status()).await {
            Ok(Ok(status)) if status.success() => {
                tracing::debug!(session_id = %sid, "已自动清理旁路 Hermes 临时会话");
            }
            Ok(Ok(status)) => {
                tracing::debug!(session_id = %sid, code = ?status.code(), "清理旁路 Hermes 临时会话未成功（可能不存在）");
            }
            Ok(Err(e)) => {
                tracing::debug!(session_id = %sid, error = %e, "启动 Hermes 会话清理命令失败");
            }
            Err(_) => {
                tracing::debug!(session_id = %sid, "清理旁路 Hermes 临时会话超时（10s）");
            }
        }
    }
}

/// Parse a single JSONL line emitted by `hermes chat --format stream-json`.
/// Pure function so it is 100% unit-testable without spawning Hermes.
#[derive(Debug, Clone, PartialEq)]
pub enum StreamLine {
    ToolUse { tool: String, summary: String },
    ToolError { key: String, message: String },
    TextDelta(String),
    FinalText(String),
    Usage { input: i64, output: i64, cost_usd: Option<f64> },
    SessionId(String),
    Ignored,
}

/// Parse a single JSONL line emitted by Hermes CLI, Claude Code (`--output-format stream-json`),
/// Codex CLI (`exec --json`), or Gemini CLI (`--output-format stream-json`).
/// Returns 0..N events because a single vendor JSON envelope (e.g., Claude `assistant` / `result`)
/// may contain session_id, usage, tool calls, and text together.
pub fn parse_stream_json_events(line: &str) -> Vec<StreamLine> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if let Some(rest) = trimmed
        .strip_prefix("session_id:")
        .or_else(|| trimmed.strip_prefix("Session:"))
    {
        return vec![StreamLine::SessionId(rest.trim().to_string())];
    }
    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        // Non-JSON plain text fallback line
        return vec![StreamLine::TextDelta(trimmed.to_string())];
    };

    let mut events = Vec::new();
    let kind = val
        .get("type")
        .or_else(|| val.get("event"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    // Standalone session/thread ID line with no `type`/`event`
    if kind.is_empty() {
        if let Some(sid) = val
            .get("session_id")
            .or_else(|| val.get("thread_id"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            return vec![StreamLine::SessionId(sid.to_string())];
        }
        return Vec::new();
    }

    match kind {
        // Hermes / Claude `{"type":"system","subtype":"init","session_id":...}` / Gemini `init` / Codex `thread.started` / Antigravity CLI `{"event":"init","conversation_id":...}`
        "session" | "session_start" | "init" | "system" | "thread.started" => {
            if let Some(sid) = val
                .get("session_id")
                .or_else(|| val.get("conversation_id"))
                .or_else(|| val.get("thread_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                events.push(StreamLine::SessionId(sid.to_string()));
            }
        }
        // Antigravity CLI (`agy -p ... --output-format stream-json`): `{"event":"step_update","step_update":{...}}`
        "step_update" => {
            if let Some(su) = val.get("step_update") {
                if let Some(cid) = su
                    .get("conversation_id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    events.push(StreamLine::SessionId(cid.to_string()));
                }
                let step_type = su.get("step_type").and_then(|v| v.as_str()).unwrap_or("");
                let state = su.get("state").and_then(|v| v.as_str()).unwrap_or("");
                if let Some(delta) = su
                    .get("text_delta")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                {
                    events.push(StreamLine::TextDelta(delta.to_string()));
                } else if !step_type.is_empty()
                    && !matches!(step_type, "user_input" | "agent_response" | "thinking")
                    && matches!(state, "ACTIVE" | "RUNNING" | "PENDING")
                {
                    let tool = su
                        .get("tool_name")
                        .or_else(|| su.get("name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(step_type)
                        .to_string();
                    let summary = su
                        .get("summary")
                        .or_else(|| su.get("command"))
                        .or_else(|| su.get("path"))
                        .and_then(|v| v.as_str())
                        .unwrap_or(step_type)
                        .chars()
                        .take(120)
                        .collect();
                    events.push(StreamLine::ToolUse { tool, summary });
                }
            }
        }
        // Claude Code assistant message envelope: `message.content[]` may have tool_use and/or text blocks
        "assistant" => {
            if let Some(sid) = val.get("session_id").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                events.push(StreamLine::SessionId(sid.to_string()));
            }
            if let Some(blocks) = val.pointer("/message/content").and_then(|v| v.as_array()) {
                for b in blocks {
                    let btype = b.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    if btype == "tool_use" {
                        let tool = b.get("name").and_then(|v| v.as_str()).unwrap_or("tool").to_string();
                        let summary = b
                            .get("input")
                            .map(|a| a.to_string().chars().take(120).collect::<String>())
                            .unwrap_or_default();
                        events.push(StreamLine::ToolUse { tool, summary });
                    } else if btype == "text" {
                        if let Some(t) = b.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                            events.push(StreamLine::TextDelta(t.to_string()));
                        }
                    }
                }
            }
        }
        // Gemini CLI `{"type":"message","role":"assistant","content":"...","delta":true}`
        "message" => {
            let role = val.get("role").and_then(|v| v.as_str()).unwrap_or("");
            if role == "assistant" || role == "model" {
                if let Some(t) = val.get("content").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                    events.push(StreamLine::TextDelta(t.to_string()));
                }
            }
        }
        // OpenAI Codex CLI `item.started` / `item.completed`
        "item.started" | "item.completed" => {
            if let Some(item) = val.get("item") {
                let itype = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match itype {
                    "command_execution" => {
                        if kind == "item.started" {
                            let cmd_str = item
                                .get("command")
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .chars()
                                .take(120)
                                .collect::<String>();
                            events.push(StreamLine::ToolUse {
                                tool: "shell".to_string(),
                                summary: cmd_str,
                            });
                        } else if let Some(code) = item.get("exit_code").and_then(|v| v.as_i64()) {
                            if code != 0 {
                                let cmd_str = item.get("command").and_then(|v| v.as_str()).unwrap_or("shell");
                                let msg = format!("exit {code}: {cmd_str}");
                                events.push(StreamLine::ToolError {
                                    key: format!("shell:{code}"),
                                    message: msg,
                                });
                            }
                        }
                    }
                    "file_change" if kind == "item.completed" => {
                        let summary = item
                            .get("changes")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|c| c.get("path").and_then(|p| p.as_str()))
                                    .take(4)
                                    .collect::<Vec<_>>()
                                    .join(", ")
                            })
                            .unwrap_or_else(|| "files updated".to_string());
                        events.push(StreamLine::ToolUse {
                            tool: "file_change".to_string(),
                            summary,
                        });
                    }
                    "mcp_tool_call" if kind == "item.started" => {
                        let tool = item.get("tool").and_then(|v| v.as_str()).unwrap_or("mcp").to_string();
                        let server = item.get("server").and_then(|v| v.as_str()).unwrap_or("");
                        events.push(StreamLine::ToolUse {
                            tool,
                            summary: server.to_string(),
                        });
                    }
                    "agent_message" if kind == "item.completed" => {
                        if let Some(t) = item.get("text").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
                            events.push(StreamLine::FinalText(t.to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
        // OpenAI Codex CLI `turn.completed` usage envelope
        "turn.completed" => {
            if let Some(u) = val.get("usage") {
                let input = u.get("input_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                let output = u.get("output_tokens").and_then(|v| v.as_i64()).unwrap_or(0);
                if input > 0 || output > 0 {
                    events.push(StreamLine::Usage {
                        input,
                        output,
                        cost_usd: None,
                    });
                }
            }
        }
        "tool_call" | "tool_use" | "tool_start" => {
            // OpenCode nests tool call details under `part` (`sessionID`, `part.tool`, `part.state.input`).
            if let Some(sid) = val
                .get("sessionID")
                .or_else(|| val.pointer("/part/sessionID"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(StreamLine::SessionId(sid.to_string()));
            }
            let part = val.get("part").filter(|v| v.is_object());
            let tool = val
                .get("tool")
                .or_else(|| val.get("tool_name"))
                .or_else(|| val.get("name"))
                .or_else(|| part.and_then(|p| p.get("tool").or_else(|| p.get("name"))))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let summary = val
                .get("summary")
                .or_else(|| val.get("preview"))
                .or_else(|| part.and_then(|p| p.pointer("/state/title")))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| {
                    val.get("arguments")
                        .or_else(|| val.get("parameters"))
                        .or_else(|| val.get("input"))
                        .or_else(|| part.and_then(|p| p.pointer("/state/input")))
                        .map(|a| {
                            let s = a.to_string();
                            s.chars().take(120).collect()
                        })
                        .unwrap_or_default()
                });
            events.push(StreamLine::ToolUse { tool, summary });
        }
        "tool_result" | "tool_error" => {
            let is_err = kind == "tool_error"
                || val.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false)
                || val.get("status").and_then(|v| v.as_str()) == Some("error")
                || val.get("error").is_some();
            if is_err {
                let tool = val
                    .get("tool")
                    .or_else(|| val.get("tool_name"))
                    .or_else(|| val.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool");
                let msg = val
                    .get("error")
                    .or_else(|| val.get("content"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool failed")
                    .to_string();
                let key = format!(
                    "{}:{}",
                    tool,
                    msg.lines().next().unwrap_or("").chars().take(60).collect::<String>()
                );
                events.push(StreamLine::ToolError { key, message: msg });
            }
        }
        "delta" | "text_delta" | "content_block_delta" | "text" => {
            // OpenCode `opencode run --format json` emits `{"type":"text","sessionID":"ses_...","part":{"type":"text","text":"..."}}`.
            if let Some(sid) = val
                .get("sessionID")
                .or_else(|| val.pointer("/part/sessionID"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(StreamLine::SessionId(sid.to_string()));
            }
            let text = val
                .get("text")
                .or_else(|| val.get("delta").and_then(|d| d.get("text")))
                .or_else(|| val.pointer("/part/text"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if !text.is_empty() {
                events.push(StreamLine::TextDelta(text));
            }
        }
        // OpenCode `step_finish` carries token usage & cost under `part.tokens` / `part.cost`.
        "step_finish" => {
            if let Some(sid) = val
                .get("sessionID")
                .or_else(|| val.pointer("/part/sessionID"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(StreamLine::SessionId(sid.to_string()));
            }
            if let Some(toks) = val.pointer("/part/tokens") {
                let input = toks.get("input").and_then(|v| v.as_i64()).unwrap_or(0);
                let output = toks.get("output").and_then(|v| v.as_i64()).unwrap_or(0);
                let cost = val.pointer("/part/cost").and_then(|v| v.as_f64());
                if input > 0 || output > 0 || cost.is_some() {
                    events.push(StreamLine::Usage {
                        input,
                        output,
                        cost_usd: cost,
                    });
                }
            }
        }
        "usage" => {
            let input = val
                .get("input_tokens")
                .or_else(|| val.get("prompt_tokens"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let output = val
                .get("output_tokens")
                .or_else(|| val.get("completion_tokens"))
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let cost = val
                .get("cost_usd")
                .or_else(|| val.get("total_cost_usd"))
                .and_then(|v| v.as_f64());
            events.push(StreamLine::Usage {
                input,
                output,
                cost_usd: cost,
            });
        }
        "final" | "result" | "assistant_message" | "done" => {
            // Antigravity CLI nests payload inside `val["result"]` object (`conversation_id`, `response`, `usage`)
            let nested_res = val.get("result").filter(|v| v.is_object());
            if let Some(sid) = val
                .get("session_id")
                .or_else(|| val.get("conversation_id"))
                .or_else(|| nested_res.and_then(|r| r.get("conversation_id")))
                .or_else(|| nested_res.and_then(|r| r.get("session_id")))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(StreamLine::SessionId(sid.to_string()));
            }
            if let Some(u) = val
                .get("usage")
                .or_else(|| val.get("stats"))
                .or_else(|| nested_res.and_then(|r| r.get("usage")))
            {
                let input = u
                    .get("input_tokens")
                    .or_else(|| u.get("prompt_tokens"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let output = u
                    .get("output_tokens")
                    .or_else(|| u.get("completion_tokens"))
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                let cost = val
                    .get("total_cost_usd")
                    .or_else(|| val.get("cost_usd"))
                    .or_else(|| nested_res.and_then(|r| r.get("cost_usd")))
                    .or_else(|| u.get("cost_usd"))
                    .and_then(|v| v.as_f64());
                if input > 0 || output > 0 || cost.is_some() {
                    events.push(StreamLine::Usage {
                        input,
                        output,
                        cost_usd: cost,
                    });
                }
            }
            let text = val
                .get("result")
                .and_then(|v| v.as_str())
                .or_else(|| {
                    nested_res
                        .and_then(|r| r.get("response").or_else(|| r.get("content")).or_else(|| r.get("text")))
                        .and_then(|v| v.as_str())
                })
                .or_else(|| val.get("content").and_then(|v| v.as_str()))
                .or_else(|| val.get("response").and_then(|v| v.as_str()))
                .or_else(|| val.get("text").and_then(|v| v.as_str()))
                .unwrap_or("")
                .to_string();
            if !text.is_empty() {
                events.push(StreamLine::FinalText(text));
            }
        }
        _ => {}
    }
    events
}

pub fn parse_stream_json_line(line: &str) -> StreamLine {
    let mut events = parse_stream_json_events(line);
    if events.is_empty() {
        return StreamLine::Ignored;
    }
    // Prefer FinalText > Usage > ToolUse/Error > TextDelta > SessionId when single-event caller asks
    if let Some(pos) = events.iter().position(|e| matches!(e, StreamLine::FinalText(_))) {
        return events.swap_remove(pos);
    }
    events.remove(0)
}

/// Detect whether an agent's final reply contains an explicit `@human` escalation
/// with optional structured options.
pub fn extract_escalation(text: &str) -> Option<(String, Vec<DecisionOption>)> {
    let mentions = parse_mentions(text);
    if !mentions.iter().any(|m| m == "human") {
        return None;
    }
    let reason = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("需要人工决策")
        .trim()
        .chars()
        .take(200)
        .collect::<String>();

    let options = vec![
        DecisionOption {
            id: "continue".to_string(),
            label: "批准继续执行".to_string(),
            detail: "按当前建议方向继续推进".to_string(),
            recommended: true,
        },
        DecisionOption {
            id: "extend_2".to_string(),
            label: "延长 2 轮讨论".to_string(),
            detail: "允许成员间再协作 2 轮".to_string(),
            recommended: false,
        },
    ];
    Some((reason, options))
}

fn compose_hermes_full_prompt(req: &RunRequest, body: &str) -> String {
    let mut full_prompt = String::new();
    full_prompt.push_str(&format!(
        "【群聊身份】你现在正参与 Agora 多人协作群聊，你在本群中的成员标识是 @{}。请直接以 @{} 身份与用户及其他群成员自然沟通，不要自称其他客户端名称，也不要把群里的其他成员误当成需要你派生的子代理。\n\n",
        req.agent.handle, req.agent.handle
    ));
    if !req.agent.system_prompt.trim().is_empty() {
        full_prompt.push_str("【角色定位】\n");
        full_prompt.push_str(req.agent.system_prompt.trim());
        full_prompt.push_str("\n\n");
    }
    if req.agent.write_mode == crate::models::WriteMode::ReadOnly {
        full_prompt.push_str(
            "【权限约束：只读审查模式】当前为只读审查模式：仅允许读取与分析代码，严禁修改任何文件、写入磁盘或执行改变工作区状态的写命令。\n\n",
        );
    }
    if req.anti_sycophancy {
        full_prompt.push_str(
            "【严格审查模式】仅当你正在评审代码、架构方案或排查技术问题时：禁止空泛赞美，若发现边界条件、并发、性能或安全风险，请直接指出具体问题与改进建议；若仅为普通问候或简单确认，请自然简洁回复，无需强行挑刺。\n\n",
        );
    }
    full_prompt.push_str(body);
    full_prompt.push_str(crate::runner::GROUP_CHAT_MENTION_RULES);
    full_prompt
}

impl AgentRunner for HermesCliRunner {
    fn adapter_type(&self) -> &'static str {
        adapter::CLI_HERMES
    }

    fn run<'a>(
        &'a self,
        req: RunRequest,
        tx: mpsc::UnboundedSender<AgentEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let bin = self.resolve_bin(&req);
            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Thinking,
                label: "正在构建任务上下文".to_string(),
            });

            // Build prompt with clear Agora group-chat identity & natural strict-review guardrails.
            let mut full_prompt = compose_hermes_full_prompt(&req, &req.prompt);

            // Write prompt to temp UTF-8 file (avoids Windows 8191-char limit & leading `-` bugs).
            let prompt_path: PathBuf = std::env::temp_dir()
                .join(format!("agora_prompt_{}.txt", uuid::Uuid::new_v4()));
            tokio::fs::write(&prompt_path, full_prompt.as_bytes())
                .await
                .with_context(|| format!("write temp prompt file {}", prompt_path.display()))?;

            let session_source = req
                .agent
                .adapter_config
                .get("session_source")
                .and_then(|v| v.as_str())
                .unwrap_or("tool");

            let mut resume_sid: Option<String> = req
                .agent
                .external_session_id
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string());

            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Working,
                label: "正在执行任务".to_string(),
            });

            let mut accumulated = String::new();
            let mut final_text: Option<String> = None;
            let mut exact_usage = false;
            let mut loop_tripped = false;
            let mut exit_status: std::io::Result<std::process::ExitStatus> = Err(
                std::io::Error::new(std::io::ErrorKind::Other, "not started"),
            );
            let mut stderr_tail = String::new();

            for attempt in 0..2 {
                let mut cmd = hidden_tokio_command(&bin);
                cmd.env("PYTHONIOENCODING", "utf-8")
                    .env("PYTHONUTF8", "1")
                    .arg("chat")
                    .arg("--query-file")
                    .arg(&prompt_path)
                    .arg("-Q")
                    .arg("--oneshot")
                    .arg("--format")
                    .arg("stream-json")
                    .arg("--source")
                    .arg(session_source)
                    .arg("--in")
                    .arg(&req.cwd)
                    .arg("--yolo")
                    .arg("--max-turns")
                    .arg(req.max_turns.to_string());

                if req.agent.write_mode == crate::models::WriteMode::Worktree {
                    cmd.arg("--checkpoints");
                }
                if let Some(m) = req.agent.model.as_deref().filter(|s| !s.is_empty()) {
                    cmd.arg("-m").arg(m);
                }
                if let Some(r) = req.agent.reasoning.as_deref().filter(|s| !s.is_empty()) {
                    cmd.arg("--reasoning").arg(r);
                }
                // Note: newer Hermes CLI rejects `--image` with exit code 2 ("Unsupported gateway CLI options").
                // Image paths are already embedded into the prompt file so Hermes inspects them via its file/vision tools.
                if let Some(ref sid) = resume_sid {
                    cmd.arg("--resume").arg(sid);
                }

                cmd.stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped());

                #[cfg(unix)]
                {
                    use std::os::unix::process::CommandExt;
                    cmd.process_group(0);
                }

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tokio::fs::remove_file(&prompt_path).await;
                        let _ = tx.send(AgentEvent::Error {
                            message: format!("无法启动 Hermes ({bin}): {e}"),
                        });
                        return Err(e.into());
                    }
                };

                // Bind child process to Windows Job Object / Unix Process Group so Stop kills entire tree.
                #[cfg(windows)]
                let _job_guard = match crate::runner::WindowsJobGuard::new() {
                    Ok(g) => {
                        if let Some(pid) = child.id() {
                            if let Err(e) = g.assign_pid(pid) {
                                tracing::warn!("Hermes 子进程绑定 Job Object 失败 (pid={pid}): {e}");
                            }
                        }
                        Some(g)
                    }
                    Err(e) => {
                        tracing::warn!("创建 Windows Job Object 失败: {e}");
                        None
                    }
                };
                #[cfg(unix)]
                let _pgid_guard = child.id().map(crate::runner::UnixProcessGroupGuard::new);

                let stdout = child.stdout.take().expect("piped stdout");
                // Drain stderr concurrently, keeping a rolling tail of the last 4096 bytes so real errors survive.
                let stderr_task = child.stderr.take().map(|stderr| {
                    tokio::spawn(async move {
                        let mut err_lines = BufReader::new(stderr).lines();
                        let mut buf = String::new();
                        while let Ok(Some(l)) = err_lines.next_line().await {
                            crate::runner::append_rolling_tail(&mut buf, &l, 4096);
                        }
                        buf
                    })
                });
                let mut lines = BufReader::new(stdout).lines();

                accumulated.clear();
                let mut raw_stdout = String::new();
                final_text = None;
                exact_usage = false;
                let mut error_counts: HashMap<String, usize> = HashMap::new();
                let mut stuck_tracker = crate::runner::StuckLoopTracker::default();
                loop_tripped = false;

                let hard_budget_secs = req.run_budget_secs;
                let idle_limit_secs = req.idle_timeout_secs;
                let tool_idle_limit_secs = req.tool_idle_timeout_secs;
                let started_at = tokio::time::Instant::now();
                let mut last_activity_at = started_at;
                let mut tool_steps: usize = 0;
                let mut last_activity_label: Option<String> = None;
                let mut in_tool_call = false;
                let mut warned_idle = false;
                let mut warned_budget = false;
                let far_future = std::time::Duration::from_secs(86400 * 365);

                let hard_deadline = tokio::time::sleep(if hard_budget_secs > 0 {
                    std::time::Duration::from_secs(hard_budget_secs)
                } else {
                    far_future
                });
                tokio::pin!(hard_deadline);
                let idle_deadline = tokio::time::sleep(if idle_limit_secs > 0 {
                    std::time::Duration::from_secs(idle_limit_secs)
                } else {
                    far_future
                });
                tokio::pin!(idle_deadline);

                loop {
                    tokio::select! {
                        biased;
                        _ = &mut hard_deadline => {
                            if hard_budget_secs == 0 {
                                hard_deadline.as_mut().reset(tokio::time::Instant::now() + far_future);
                                continue;
                            }
                            if req.timeout_action == crate::models::TimeoutAction::HardAbort {
                                if let Some(h) = stderr_task.as_ref() { h.abort(); }
                                let _ = child.kill().await;
                                let msg = crate::runner::format_timeout_error(
                                    false,
                                    hard_budget_secs,
                                    started_at.elapsed().as_secs(),
                                    tool_steps,
                                    last_activity_label.as_deref(),
                                    last_activity_at.elapsed().as_secs(),
                                );
                                tracing::error!(
                                    agent = %req.agent.handle,
                                    hard_budget_secs,
                                    tool_steps,
                                    last_activity = %last_activity_label.as_deref().unwrap_or("等待模型首个响应"),
                                    "{msg}"
                                );
                                let _ = tx.send(AgentEvent::Error { message: msg });
                                let _ = tokio::fs::remove_file(&prompt_path).await;
                                return Ok(());
                            }
                            if !warned_budget {
                                warned_budget = true;
                                tracing::warn!(
                                    agent = %req.agent.handle,
                                    hard_budget_secs,
                                    "Hermes 长任务超过参考预算（软提醒模式，不强杀子进程）"
                                );
                                let _ = tx.send(AgentEvent::StatusChanged {
                                    status: AgentStatus::Working,
                                    label: format!(
                                        "已运行超过 {} 分钟（软提醒 · 未中止，可随时手动停止）",
                                        hard_budget_secs / 60
                                    ),
                                });
                            }
                            hard_deadline.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_secs(600));
                        }
                        _ = &mut idle_deadline => {
                            let in_work = in_tool_call || tool_steps > 0;
                            let active_idle_limit = if in_work {
                                tool_idle_limit_secs
                            } else {
                                idle_limit_secs
                            };
                            if active_idle_limit == 0 {
                                idle_deadline.as_mut().reset(tokio::time::Instant::now() + far_future);
                                continue;
                            }
                            let should_hard_abort = match req.timeout_action {
                                crate::models::TimeoutAction::HardAbort => true,
                                crate::models::TimeoutAction::FirstTokenOnly => !in_work,
                                crate::models::TimeoutAction::SoftWarn => false,
                            };
                            if should_hard_abort {
                                if let Some(h) = stderr_task.as_ref() { h.abort(); }
                                let _ = child.kill().await;
                                let is_idle = hard_budget_secs == 0
                                    || started_at.elapsed() < std::time::Duration::from_secs(hard_budget_secs);
                                let msg = crate::runner::format_timeout_error(
                                    is_idle,
                                    if is_idle { active_idle_limit } else { hard_budget_secs },
                                    started_at.elapsed().as_secs(),
                                    tool_steps,
                                    last_activity_label.as_deref(),
                                    last_activity_at.elapsed().as_secs(),
                                );
                                tracing::error!(
                                    agent = %req.agent.handle,
                                    idle_limit_secs = active_idle_limit,
                                    in_tool_call,
                                    hard_budget_secs,
                                    tool_steps,
                                    last_activity = %last_activity_label.as_deref().unwrap_or("等待模型首个响应"),
                                    "{msg}"
                                );
                                let _ = tx.send(AgentEvent::Error { message: msg });
                                let _ = tokio::fs::remove_file(&prompt_path).await;
                                return Ok(());
                            }
                            if !warned_idle {
                                warned_idle = true;
                                let silent = last_activity_at.elapsed().as_secs();
                                tracing::warn!(
                                    agent = %req.agent.handle,
                                    silent,
                                    active_idle_limit,
                                    "Hermes 任务静默等待中（软提醒模式，不强杀子进程）"
                                );
                                let _ = tx.send(AgentEvent::StatusChanged {
                                    status: AgentStatus::Working,
                                    label: format!(
                                        "已静默 {}s · 可能正在等待后台任务（未中止）",
                                        silent
                                    ),
                                });
                            }
                            idle_deadline.as_mut().reset(tokio::time::Instant::now() + std::time::Duration::from_secs(300));
                        }
                        _ = crate::runner::wait_for_cancel(&mut cancel) => {
                            if let Some(h) = stderr_task.as_ref() { h.abort(); }
                            let _ = child.kill().await;
                            let _ = tx.send(AgentEvent::Error {
                                message: "任务已被用户中止".to_string(),
                            });
                            let _ = tokio::fs::remove_file(&prompt_path).await;
                            return Ok(());
                        }
                        next = lines.next_line() => {
                            match next {
                                Ok(Some(line)) => {
                                    if !line.trim().is_empty() {
                                        last_activity_at = tokio::time::Instant::now();
                                        warned_idle = false;
                                        let active_limit = if in_tool_call || tool_steps > 0 {
                                            tool_idle_limit_secs
                                        } else {
                                            idle_limit_secs
                                        };
                                        idle_deadline.as_mut().reset(
                                            last_activity_at
                                                + if active_limit > 0 {
                                                    std::time::Duration::from_secs(active_limit)
                                                } else {
                                                    far_future
                                                },
                                        );
                                    }
                                    match parse_stream_json_line(&line) {
                                        StreamLine::SessionId(sid) => {
                                            let _ = tx.send(AgentEvent::SessionId { session_id: sid });
                                        }
                                        StreamLine::ToolUse { tool, summary } => {
                                            tool_steps += 1;
                                            in_tool_call = true;
                                            idle_deadline.as_mut().reset(
                                                last_activity_at
                                                    + if tool_idle_limit_secs > 0 {
                                                        std::time::Duration::from_secs(tool_idle_limit_secs)
                                                    } else {
                                                        far_future
                                                    },
                                            );
                                            let short: String = summary.chars().take(60).collect();
                                            last_activity_label = Some(format!("[{tool}] {short}"));
                                            let stuck_hit = stuck_tracker.record(&tool, &summary);
                                            let _ = tx.send(AgentEvent::ToolUse { tool, summary });
                                            if let Some((streak, desc)) = stuck_hit {
                                                loop_tripped = true;
                                                let _ = child.kill().await;
                                                let _ = tx.send(AgentEvent::DecisionRequested {
                                                    reason: format!(
                                                        "检测到 @{} 连续 {streak} 次重复执行相同工具操作，已暂停防空转：{desc}",
                                                        req.agent.handle
                                                    ),
                                                    options: vec![
                                                        DecisionOption {
                                                            id: "retry".to_string(),
                                                            label: "人工补充提示后继续".to_string(),
                                                            detail: "在下方输入框给出新方向或约束".to_string(),
                                                            recommended: true,
                                                        },
                                                        DecisionOption {
                                                            id: "stop".to_string(),
                                                            label: "中止当前任务".to_string(),
                                                            detail: "保持现状交由人工接管".to_string(),
                                                            recommended: false,
                                                        },
                                                    ],
                                                });
                                                break;
                                            }
                                        }
                                        StreamLine::ToolError { key, message } => {
                                            tool_steps += 1;
                                            in_tool_call = false;
                                            let short: String = message.chars().take(60).collect();
                                            last_activity_label = Some(format!("[error] {short}"));
                                            let count = error_counts.entry(key).or_insert(0);
                                            *count += 1;
                                            let _ = tx.send(AgentEvent::ToolUse {
                                                tool: "error".to_string(),
                                                summary: message.chars().take(120).collect(),
                                            });
                                            if *count >= LOOP_BREAKER_THRESHOLD {
                                                loop_tripped = true;
                                                let _ = child.kill().await;
                                                let _ = tx.send(AgentEvent::DecisionRequested {
                                                    reason: format!(
                                                        "检测到 @{} 连续 {} 次遇到相同错误，已触发死循环熔断：{}",
                                                        req.agent.handle,
                                                        LOOP_BREAKER_THRESHOLD,
                                                        message.chars().take(120).collect::<String>()
                                                    ),
                                                    options: vec![
                                                        DecisionOption {
                                                            id: "ask_agy".to_string(),
                                                            label: "呼叫 @agy 会诊".to_string(),
                                                            detail: "将错误上下文交给 @agy 诊断".to_string(),
                                                            recommended: true,
                                                        },
                                                        DecisionOption {
                                                            id: "retry".to_string(),
                                                            label: "人工补充提示后重试".to_string(),
                                                            detail: "在下方输入框给出新约束".to_string(),
                                                            recommended: false,
                                                        },
                                                    ],
                                                });
                                                break;
                                            }
                                        }
                                        StreamLine::TextDelta(t) => {
                                            if last_activity_label.is_none() {
                                                last_activity_label = Some("流式输出文本中".to_string());
                                            }
                                            if line.trim_start().starts_with('{') {
                                                accumulated.push_str(&t);
                                                let _ = tx.send(AgentEvent::TextDelta { text: t });
                                            } else {
                                                if !raw_stdout.is_empty() {
                                                    raw_stdout.push('\n');
                                                }
                                                raw_stdout.push_str(&t);
                                            }
                                        }
                                        StreamLine::FinalText(t) => {
                                            final_text = Some(t);
                                            // Hermes `type: "result"` carries exact `tokens: { input, output }`
                                            if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                                                if let Some(toks) = v.get("tokens") {
                                                    let inp = toks.get("input").and_then(|n| n.as_i64()).unwrap_or(0);
                                                    let out = toks.get("output").and_then(|n| n.as_i64()).unwrap_or(0);
                                                    if inp > 0 || out > 0 {
                                                        exact_usage = true;
                                                        let cost = v
                                                            .get("cost_usd")
                                                            .and_then(|c| c.as_f64())
                                                            .unwrap_or_else(|| {
                                                                ((inp + out) as f64 / 1000.0) * FALLBACK_COST_PER_1K
                                                            });
                                                        let _ = tx.send(AgentEvent::Usage {
                                                            input_tokens: inp,
                                                            output_tokens: out,
                                                            cost_usd: cost,
                                                            source: "stream_json".to_string(),
                                                        });
                                                    }
                                                }
                                                if let Some(sid) = v.get("session_id").and_then(|s| s.as_str()).filter(|s| !s.is_empty()) {
                                                    let _ = tx.send(AgentEvent::SessionId {
                                                        session_id: sid.to_string(),
                                                    });
                                                }
                                            }
                                        }
                                        StreamLine::Usage { input, output, cost_usd } => {
                                            exact_usage = true;
                                            let cost = cost_usd.unwrap_or_else(|| {
                                                ((input + output) as f64 / 1000.0) * FALLBACK_COST_PER_1K
                                            });
                                            let _ = tx.send(AgentEvent::Usage {
                                                input_tokens: input,
                                                output_tokens: output,
                                                cost_usd: cost,
                                                source: "stream_json".to_string(),
                                            });
                                        }
                                        StreamLine::Ignored => {}
                                    }
                                }
                                Ok(None) => break,
                                Err(e) => {
                                    let _ = tx.send(AgentEvent::Error {
                                        message: format!("读取输出流失败: {e}"),
                                    });
                                    break;
                                }
                            }
                        }
                    }
                }

                exit_status = child.wait().await;
                stderr_tail = match stderr_task {
                    Some(h) => tokio::time::timeout(std::time::Duration::from_secs(3), h)
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                        .unwrap_or_default(),
                    None => String::new(),
                };
                if accumulated.trim().is_empty()
                    && final_text.is_none()
                    && exit_status.as_ref().map(|s| s.success()).unwrap_or(false)
                    && !raw_stdout.trim().is_empty()
                {
                    accumulated = raw_stdout.clone();
                }

                // Self-healing fallback: if resuming an old session failed because `--in` cwd changed,
                // session policy/ID is invalid, or a previously killed run left the session in `paused`
                // state (exit code 3), automatically retry ONCE cleanly without `--resume`.
                let combined_err = if stderr_tail.trim().is_empty() {
                    raw_stdout.as_str()
                } else {
                    stderr_tail.as_str()
                };
                let failed_resume = attempt == 0
                    && !loop_tripped
                    && resume_sid.is_some()
                    && final_text.is_none()
                    && accumulated.trim().is_empty()
                    && exit_status.as_ref().map(|s| !s.success()).unwrap_or(false)
                    && (is_recoverable_resume_error(&stderr_tail)
                        || is_recoverable_resume_error(combined_err));
                if failed_resume {
                    tracing::warn!(
                        "@{} Hermes 会话恢复失败（目录变更或中断锁定），自动切换冷启动上下文并开启新会话重试",
                        req.agent.handle
                    );
                    resume_sid = None;
                    if let Some(ref fallback) = req.cold_start_fallback_prompt {
                        full_prompt = compose_hermes_full_prompt(&req, fallback);
                        let _ = tokio::fs::write(&prompt_path, full_prompt.as_bytes()).await;
                    }
                    let _ = tx.send(AgentEvent::SessionId {
                        session_id: String::new(),
                    });
                    let _ = tx.send(AgentEvent::ToolUse {
                        tool: "session".to_string(),
                        summary: "会话中断锁定或目录变更，已自动切换冷启动上下文开启新会话重试".to_string(),
                    });
                    continue;
                }
                break;
            }

            let _ = tokio::fs::remove_file(&prompt_path).await;

            if loop_tripped {
                return Ok(());
            }

            let has_structured_final = final_text.is_some();
            let reply = final_text.unwrap_or(accumulated).trim().to_string();
            if !exact_usage {
                let est_in = (full_prompt.chars().count() as i64 / 3).max(1);
                let est_out = (reply.chars().count() as i64 / 3).max(1);
                let cost = ((est_in + est_out) as f64 / 1000.0) * FALLBACK_COST_PER_1K;
                let _ = tx.send(AgentEvent::Usage {
                    input_tokens: est_in,
                    output_tokens: est_out,
                    cost_usd: cost,
                    source: "estimate".to_string(),
                });
            }

            if let Ok(st) = exit_status {
                if !st.success() && (!has_structured_final || reply.is_empty()) {
                    let detail = if !stderr_tail.trim().is_empty() {
                        stderr_tail.trim().to_string()
                    } else {
                        reply
                    };
                    let msg = if detail.is_empty() {
                        format!("Hermes 异常退出 (code: {:?})", st.code())
                    } else {
                        format!("Hermes 异常退出 (code: {:?}): {}", st.code(), detail)
                    };
                    tracing::error!("@{} {msg}", req.agent.handle);
                    let _ = tx.send(AgentEvent::Error { message: msg });
                    return Ok(());
                }
            }

            if reply.is_empty() {
                let detail = stderr_tail.trim();
                let msg = if !detail.is_empty() {
                    format!("Hermes 正常退出但未输出正文：{detail}")
                } else {
                    "Hermes 正常退出但未输出任何回复内容（请检查模型配额、工具执行日志或重试）"
                        .to_string()
                };
                tracing::warn!("@{} {msg}", req.agent.handle);
                let _ = tx.send(AgentEvent::Error { message: msg });
                let _ = tx.send(AgentEvent::StatusChanged {
                    status: AgentStatus::Idle,
                    label: "空闲".to_string(),
                });
                return Ok(());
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

/// Detect Hermes stderr patterns where `--resume` cannot continue (cwd change, missing session,
/// or exit code 3 `This chat is paused` after an aborted/killed previous turn).
pub fn is_recoverable_resume_error(stderr: &str) -> bool {
    let low = stderr.to_ascii_lowercase();
    low.contains("unsupported on resume")
        || low.contains("--in differs")
        || low.contains("session not found")
        || low.contains("cannot resume")
        || low.contains("this chat is paused")
        || low.contains("sessions discard")
        || low.contains("paused turn")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stream_json_events() {
        assert_eq!(
            parse_stream_json_line(r#"{"type":"tool_call","name":"read_file","summary":"src/main.rs"}"#),
            StreamLine::ToolUse {
                tool: "read_file".into(),
                summary: "src/main.rs".into()
            }
        );
        assert_eq!(
            parse_stream_json_line(r#"{"type":"usage","input_tokens":1200,"output_tokens":300}"#),
            StreamLine::Usage {
                input: 1200,
                output: 300,
                cost_usd: None
            }
        );
        assert_eq!(
            parse_stream_json_line("session_id: sess_abc123"),
            StreamLine::SessionId("sess_abc123".into())
        );
        assert_eq!(
            parse_stream_json_line(r#"{"type":"final","content":"Done @agy"}"#),
            StreamLine::FinalText("Done @agy".into())
        );
    }

    #[test]
    fn detects_human_escalation() {
        assert!(extract_escalation("一切正常 @agy").is_none());
        let esc = extract_escalation("@human 数据库迁移有破坏性风险，请确认");
        assert!(esc.is_some());
    }

    #[test]
    fn recoverable_resume_error_catches_paused_and_cwd_changes() {
        assert!(is_recoverable_resume_error(
            "Session: local-abc\nThis chat is paused. Hermes couldn't confirm how the last turn ended. Run hermes sessions discard local-abc --yes"
        ));
        assert!(is_recoverable_resume_error(
            "Error: Resume retains gateway session policy; --in differs from this session's launch"
        ));
        assert!(is_recoverable_resume_error("session not found: local-123"));
        assert!(!is_recoverable_resume_error("HTTP 429 Too Many Requests"));
    }
}
