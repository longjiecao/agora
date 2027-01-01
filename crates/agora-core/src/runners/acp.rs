//! Universal ACP (Agent Client Protocol) persistent long-connection runner (`cli_acp`).
//!
//! Inspired by T3 Code's `packages/provider-acp` & `apps/server/src/provider/acp`
//! architecture and wire-verified against real `agy acp` (Antigravity CLI v1.6.4):
//!
//! - Maintains a persistent stdio JSON-RPC 2.0 process pool keyed by `(room_id, agent_id)`
//!   so subsequent turns hit warm KV caches with zero cold-start overhead.
//! - Every persistent child is bound to a Windows Job Object / Unix process group so
//!   agent removal, room clearing/deletion, or app exit never leaks zombie processes.
//! - Handles bidirectional server-to-client `session/request_permission` live against the
//!   agent's current `WriteMode` (`ReadOnly` allows only `read`/`search`/`think` and denies
//!   mutations/shell with `reject_once`; `Direct`/`Worktree` prefers `allow_once`).
//! - Turn cancellation sends standard `session/cancel` notification and waits up to 5s
//!   for `stopReason: "cancelled"` while keeping the persistent process alive for the next
//!   turn; only escalates to process termination if cancel times out or idle/budget trips.
//! - Idle & total-budget watchdogs apply strictly while a `session/prompt` turn is in-flight,
//!   never while the persistent ACP server sits idle between turns.

use crate::image_mime_from_bytes;
use crate::models::{adapter, parse_mentions, AgentStatus, DecisionOption, TimeoutAction, WriteMode};
use crate::proc::hidden_tokio_command;
use crate::runner::{
    append_rolling_tail, format_timeout_error, wait_for_cancel, AgentEvent, AgentRunner,
    BoxFuture, RunRequest, GROUP_CHAT_MENTION_RULES,
};
use crate::runners::generic_cli::find_on_path;
use crate::runners::hermes::extract_escalation;
use crate::runners::models_probe::ModelOption;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};

const FALLBACK_COST_PER_1K: f64 = 0.001;
const INIT_TIMEOUT: Duration = Duration::from_secs(45);
/// Generous ceiling for `session/new` / `session/load` / `session/resume` so ACP servers that
/// auto-start a local daemon and discover MCP tools on first boot (e.g. `hermes acp` booting
/// `hermes gateway`) do not trip a premature 30s kill loop; warm sessions still finish in ~2-3s.
const SESSION_OP_TIMEOUT: Duration = Duration::from_secs(90);
const CANCEL_GRACE_TIMEOUT: Duration = Duration::from_secs(5);
const TIMEOUT_CANCEL_GRACE: Duration = Duration::from_millis(1500);
const MAX_STDERR_TAIL_BYTES: usize = 8192;

/// Built-in ACP server preset definition.
#[derive(Debug, Clone, Copy)]
pub struct AcpPreset {
    pub id: &'static str,
    pub bin: &'static str,
    pub args: &'static [&'static str],
    pub display_name: &'static str,
    /// Preferred session resumption RPC (`"resume"` for `agy acp`, `"load"` for standard ACP v1).
    pub resume_method: &'static str,
}

pub const ACP_PRESETS: &[AcpPreset] = &[
    AcpPreset {
        id: "agy-acp",
        bin: "agy",
        args: &["acp"],
        display_name: "Antigravity (ACP)",
        resume_method: "resume",
    },
    AcpPreset {
        id: "hermes-acp",
        bin: "hermes",
        args: &["acp"],
        display_name: "Hermes (ACP)",
        resume_method: "load",
    },
    AcpPreset {
        id: "claude-acp",
        bin: "claude-agent-acp",
        args: &[],
        display_name: "Claude Code (ACP)",
        resume_method: "load",
    },
    AcpPreset {
        id: "codex-acp",
        bin: "codex-acp",
        args: &[],
        display_name: "Codex (ACP)",
        resume_method: "load",
    },
    AcpPreset {
        id: "gemini-acp",
        bin: "gemini",
        args: &["--experimental-acp"],
        display_name: "Gemini CLI (ACP)",
        resume_method: "load",
    },
    AcpPreset {
        id: "opencode-acp",
        bin: "opencode",
        args: &["acp"],
        display_name: "OpenCode (ACP)",
        resume_method: "load",
    },
    AcpPreset {
        id: "kiro-acp",
        bin: "kiro-cli",
        args: &["acp"],
        display_name: "Kiro CLI (ACP)",
        resume_method: "load",
    },
    AcpPreset {
        id: "cursor-acp",
        bin: "cursor-agent",
        args: &["acp"],
        display_name: "Cursor Agent (ACP)",
        resume_method: "load",
    },
];

pub fn find_acp_preset(id: &str) -> Option<&'static AcpPreset> {
    let norm = id.trim().to_ascii_lowercase();
    ACP_PRESETS.iter().find(|p| p.id == norm)
}

/// Resolve executable + argument list for a `cli_acp` agent from `adapter_config`.
pub fn resolve_acp_command(adapter_config: &Value) -> (String, Vec<String>, &'static str) {
    let preset_id = adapter_config
        .get("preset")
        .and_then(|v| v.as_str())
        .unwrap_or("agy-acp")
        .trim();
    let preset = find_acp_preset(preset_id);

    let configured_bin = adapter_config
        .get("bin_path")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let raw_bin = configured_bin
        .or_else(|| preset.map(|p| p.bin))
        .unwrap_or("agy");

    let resolved_bin = if raw_bin.contains(['\\', '/']) {
        raw_bin.to_string()
    } else {
        find_on_path(raw_bin).unwrap_or_else(|| raw_bin.to_string())
    };

    let args: Vec<String> = if let Some(arr) = adapter_config.get("args").and_then(|v| v.as_array())
    {
        arr.iter()
            .filter_map(|v| v.as_str().map(|s| s.to_string()))
            .collect()
    } else if let Some(p) = preset {
        p.args.iter().map(|s| (*s).to_string()).collect()
    } else {
        Vec::new()
    };

    let resume_method = preset.map(|p| p.resume_method).unwrap_or("load");

    // Unwrap npm `.cmd` shims directly to `node.exe <script>` on Windows so stdin/stdout
    // streaming and Job Object termination bypass `cmd.exe` cleanly.
    #[cfg(windows)]
    {
        let lower = resolved_bin.to_ascii_lowercase();
        if lower.ends_with(".cmd") || lower.ends_with(".bat") {
            let p = Path::new(&resolved_bin);
            if let (Some(dir), Ok(raw)) = (p.parent(), std::fs::read_to_string(p)) {
                if let Some((node_bin, script)) =
                    crate::runners::generic_cli::parse_npm_cmd_target(&raw, dir)
                {
                    if script.is_file() {
                        let mut unwrapped = Vec::with_capacity(args.len() + 1);
                        unwrapped.push(script.to_string_lossy().into_owned());
                        unwrapped.extend(args);
                        return (node_bin, unwrapped, resume_method);
                    }
                }
            }
        }
    }

    (resolved_bin, args, resume_method)
}

#[derive(Debug, Clone, Default)]
struct AcpCapabilities {
    supports_resume: bool,
    supports_load: bool,
    supports_image: bool,
    auth_methods: Vec<String>,
    agent_name: String,
    agent_version: String,
}

#[derive(Debug, Clone, Default)]
struct AcpSessionInfo {
    session_id: String,
    current_mode: Option<String>,
    available_modes: Vec<String>,
    current_model: Option<String>,
    available_models: Vec<ModelOption>,
    model_config_id: Option<String>,
    mode_config_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
struct TurnUsage {
    input_tokens: i64,
    output_tokens: i64,
    cached_read_tokens: i64,
}

/// Active turn state shared between `run()` and the persistent stdout reader loop.
struct ActiveTurnSink {
    tx: mpsc::UnboundedSender<AgentEvent>,
    write_mode: WriteMode,
    reply_text: String,
    tool_steps: usize,
    last_activity: Instant,
    last_activity_label: Option<String>,
    open_tool_calls: HashSet<String>,
    anon_open_tool_calls: usize,
    usage: TurnUsage,
    emitted_thinking: bool,
    current_mode_out: Option<String>,
    stuck_tracker: crate::runner::StuckLoopTracker,
    stuck_tripped: Option<(usize, String)>,
}

impl ActiveTurnSink {
    fn new(tx: mpsc::UnboundedSender<AgentEvent>, write_mode: WriteMode) -> Self {
        Self {
            tx,
            write_mode,
            reply_text: String::new(),
            tool_steps: 0,
            last_activity: Instant::now(),
            last_activity_label: None,
            open_tool_calls: HashSet::new(),
            anon_open_tool_calls: 0,
            usage: TurnUsage::default(),
            emitted_thinking: false,
            current_mode_out: None,
            stuck_tracker: crate::runner::StuckLoopTracker::default(),
            stuck_tripped: None,
        }
    }

    fn is_in_tool_call(&self) -> bool {
        !self.open_tool_calls.is_empty() || self.anon_open_tool_calls > 0
    }
}

/// Synchronous RAII process-tree guard so `evict_agent` / `evict_room` / `shutdown_all`
/// can terminate persistent ACP child trees immediately even from non-async Hub methods.
struct ProcessKiller {
    #[cfg(windows)]
    job: Mutex<Option<crate::runner::WindowsJobGuard>>,
    #[cfg(unix)]
    pgroup: Mutex<Option<crate::runner::UnixProcessGroupGuard>>,
    stdin_close: Mutex<Option<mpsc::UnboundedSender<String>>>,
    alive: Arc<AtomicBool>,
}

impl ProcessKiller {
    fn terminate(&self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = self.stdin_close.lock().unwrap().take();
        #[cfg(windows)]
        {
            let _ = self.job.lock().unwrap().take();
        }
        #[cfg(unix)]
        {
            if let Some(pg) = self.pgroup.lock().unwrap().take() {
                pg.terminate();
            }
        }
    }
}

impl Drop for ProcessKiller {
    fn drop(&mut self) {
        self.terminate();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SpawnKey {
    bin: String,
    args: Vec<String>,
    cwd: String,
}

struct AcpConnection {
    spawn_key: SpawnKey,
    caps: AcpCapabilities,
    session: AcpSessionInfo,
    stdin_tx: mpsc::UnboundedSender<String>,
    next_id: AtomicU64,
    pending_rpc: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>,
    active_turn: Arc<Mutex<Option<ActiveTurnSink>>>,
    stderr_tail: Arc<Mutex<String>>,
    alive: Arc<AtomicBool>,
    killer: Arc<ProcessKiller>,
}

impl Drop for AcpConnection {
    fn drop(&mut self) {
        self.killer.terminate();
    }
}

impl AcpConnection {
    fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.stdin_tx.is_closed()
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_tail.lock().unwrap().trim().to_string()
    }

    fn send_notification(&self, method: &str, params: Value) -> Result<()> {
        let frame = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&frame)?;
        self.stdin_tx
            .send(line)
            .map_err(|_| anyhow!("ACP stdin closed while sending {method}"))
    }

    fn start_request(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(u64, oneshot::Receiver<Result<Value, String>>)> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending_rpc.lock().unwrap().insert(id, tx);
        let frame = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let line = serde_json::to_string(&frame)?;
        if self.stdin_tx.send(line).is_err() {
            self.pending_rpc.lock().unwrap().remove(&id);
            anyhow::bail!("ACP stdin closed while sending {method}");
        }
        Ok((id, rx))
    }

    async fn call_rpc(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let (id, rx) = self.start_request(method, params)?;
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(val))) => Ok(val),
            Ok(Ok(Err(err_msg))) => Err(anyhow!("{method} 失败: {err_msg}")),
            Ok(Err(_)) => {
                let tail = self.stderr_snapshot();
                if tail.is_empty() {
                    Err(anyhow!("{method} 中断：ACP 进程已退出"))
                } else {
                    Err(anyhow!("{method} 中断：ACP 进程已退出 ({tail})"))
                }
            }
            Err(_) => {
                self.pending_rpc.lock().unwrap().remove(&id);
                let tail = self.stderr_snapshot();
                let tail_hint: String = tail
                    .lines()
                    .rev()
                    .take(2)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join(" | ")
                    .chars()
                    .take(220)
                    .collect();
                if tail_hint.is_empty() {
                    Err(anyhow!("{method} 超时 ({}s)", timeout.as_secs()))
                } else {
                    Err(anyhow!(
                        "{method} 超时 ({}s；最近日志: {tail_hint})",
                        timeout.as_secs()
                    ))
                }
            }
        }
    }
}

/// Evaluate `session/request_permission` against the live `WriteMode` policy.
/// Modeled directly on T3 Code's `packages/provider-acp/src/server/clientPolicy.ts`
/// & `adapter.ts::selectPermissionOptionId`.
pub fn decide_permission_response(
    params: &Value,
    write_mode: WriteMode,
) -> (Value, Option<String>) {
    let subject_type = params
        .pointer("/subject/type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let tool_kind = if subject_type == "command" {
        "execute"
    } else {
        params
            .pointer("/toolCall/kind")
            .and_then(|v| v.as_str())
            .unwrap_or("other")
    };
    let tool_label = params
        .pointer("/toolCall/title")
        .and_then(|v| v.as_str())
        .or_else(|| params.pointer("/toolCall/name").and_then(|v| v.as_str()))
        .unwrap_or(tool_kind);

    let options = params
        .get("options")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    let find_opt = |kinds: &[&str]| -> Option<String> {
        for wanted in kinds {
            for opt in &options {
                if opt.get("kind").and_then(|v| v.as_str()) == Some(*wanted) {
                    if let Some(id) = opt.get("optionId").and_then(|v| v.as_str()) {
                        return Some(id.to_string());
                    }
                }
            }
        }
        None
    };

    let is_read_kind = matches!(tool_kind, "read" | "search" | "think");
    let allow = match write_mode {
        WriteMode::ReadOnly => is_read_kind,
        WriteMode::Direct | WriteMode::Worktree => true,
    };

    if allow {
        // Prefer `allow_once` over `allow_always` so permissions never silently persist across sessions.
        let chosen = find_opt(&["allow_once", "allow_always"]).or_else(|| {
            options
                .iter()
                .find(|o| {
                    o.get("kind")
                        .and_then(|v| v.as_str())
                        .map(|k| k.starts_with("allow"))
                        .unwrap_or(false)
                })
                .and_then(|o| o.get("optionId").and_then(|v| v.as_str()))
                .map(str::to_string)
        });
        let outcome = match chosen {
            Some(opt_id) => json!({ "outcome": { "outcome": "selected", "optionId": opt_id } }),
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        };
        (outcome, None)
    } else {
        let chosen = find_opt(&["reject_once", "reject_always"]).or_else(|| {
            options
                .iter()
                .find(|o| {
                    o.get("kind")
                        .and_then(|v| v.as_str())
                        .map(|k| k.starts_with("reject") || k.starts_with("deny"))
                        .unwrap_or(false)
                })
                .and_then(|o| o.get("optionId").and_then(|v| v.as_str()))
                .map(str::to_string)
        });
        let outcome = match chosen {
            Some(opt_id) => json!({ "outcome": { "outcome": "selected", "optionId": opt_id } }),
            None => json!({ "outcome": { "outcome": "cancelled" } }),
        };
        let notice = format!("只读模式已拦截 ({tool_kind}): {tool_label}");
        (outcome, Some(notice))
    }
}

/// Extract text from an ACP `content` field (either `{ type: "text", text: "..." }` or an array).
fn extract_acp_text(content: Option<&Value>) -> String {
    let Some(c) = content else {
        return String::new();
    };
    if let Some(t) = c.get("text").and_then(|v| v.as_str()) {
        return t.to_string();
    }
    if let Some(s) = c.as_str() {
        return s.to_string();
    }
    if let Some(arr) = c.as_array() {
        let mut out = String::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(|v| v.as_str()) {
                out.push_str(t);
            }
        }
        return out;
    }
    String::new()
}

fn parse_usage_obj(obj: &Value) -> Option<TurnUsage> {
    let input = obj
        .get("inputTokens")
        .or_else(|| obj.get("input_tokens"))
        .or_else(|| obj.get("promptTokens"))
        .or_else(|| obj.get("prompt_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let output = obj
        .get("outputTokens")
        .or_else(|| obj.get("output_tokens"))
        .or_else(|| obj.get("completionTokens"))
        .or_else(|| obj.get("completion_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    let cached = obj
        .get("cachedReadTokens")
        .or_else(|| obj.get("cached_read_tokens"))
        .and_then(|v| v.as_i64())
        .unwrap_or(0);
    if input > 0 || output > 0 || cached > 0 {
        Some(TurnUsage {
            input_tokens: input,
            output_tokens: output,
            cached_read_tokens: cached,
        })
    } else {
        None
    }
}

/// Process a single `session/update` notification into the active turn sink.
fn handle_session_update(params: &Value, sink_lock: &Mutex<Option<ActiveTurnSink>>) {
    let Some(update) = params.get("update") else {
        return;
    };
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut guard = sink_lock.lock().unwrap();
    let Some(sink) = guard.as_mut() else {
        return;
    };
    sink.last_activity = Instant::now();

    match kind {
        "agent_message_chunk" => {
            // Do NOT clear active tool calls here: servers like `agy acp` may emit progress
            // text while a long-running command tool call is still executing.
            let chunk = extract_acp_text(update.get("content"));
            if !chunk.is_empty() {
                sink.reply_text.push_str(&chunk);
                sink.last_activity_label = Some("正在流式回复".into());
                let _ = sink.tx.send(AgentEvent::TextDelta { text: chunk });
            }
        }
        "agent_thought_chunk" => {
            sink.last_activity_label = Some("模型深度思考中".into());
            if !sink.emitted_thinking {
                sink.emitted_thinking = true;
                let _ = sink.tx.send(AgentEvent::StatusChanged {
                    status: AgentStatus::Thinking,
                    label: "思考中...".into(),
                });
            }
        }
        "tool_call" => {
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("tool_call_id"))
                .or_else(|| update.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let status_lower = update
                .get("status")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let tool = update
                .get("name")
                .and_then(|v| v.as_str())
                .or_else(|| update.get("kind").and_then(|v| v.as_str()))
                .unwrap_or("tool")
                .to_string();
            let raw_input_fp = update
                .get("rawInput")
                .and_then(|v| {
                    if v.is_null() {
                        None
                    } else if let Some(obj) = v.as_object() {
                        if obj.is_empty() {
                            None
                        } else {
                            serde_json::to_string(v).ok()
                        }
                    } else {
                        serde_json::to_string(v).ok()
                    }
                })
                .filter(|s| !s.trim().is_empty());
            let title = update
                .get("title")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    raw_input_fp
                        .as_deref()
                        .unwrap_or_default()
                        .chars()
                        .take(120)
                        .collect()
                });
            sink.tool_steps += 1;
            let already_terminal = matches!(
                status_lower.as_str(),
                "completed" | "failed" | "cancelled" | "canceled" | "error" | "done"
            );
            if !already_terminal {
                if let Some(cid) = call_id {
                    sink.open_tool_calls.insert(cid);
                } else {
                    sink.anon_open_tool_calls += 1;
                }
            }
            sink.last_activity_label = Some(format!("工具 {tool}: {title}"));
            let fp = raw_input_fp.as_deref().unwrap_or(&title);
            if let Some(hit) = sink.stuck_tracker.record_with_precision(
                &tool,
                fp,
                &title,
                raw_input_fp.is_some(),
            ) {
                sink.stuck_tripped = Some(hit);
            }
            let _ = sink.tx.send(AgentEvent::ToolUse {
                tool: tool.clone(),
                summary: title,
            });
            let _ = sink.tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Working,
                label: format!("执行 {tool}"),
            });
        }
        "tool_call_update" => {
            let call_id = update
                .get("toolCallId")
                .or_else(|| update.get("tool_call_id"))
                .or_else(|| update.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let status = update.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let tool = update
                .get("name")
                .and_then(|v| v.as_str())
                .or_else(|| update.get("title").and_then(|v| v.as_str()))
                .unwrap_or("tool");
            let status_lower = status.to_ascii_lowercase();
            if matches!(
                status_lower.as_str(),
                "completed" | "failed" | "cancelled" | "canceled" | "error" | "done"
            ) {
                if let Some(cid) = call_id {
                    if !sink.open_tool_calls.remove(&cid) && sink.anon_open_tool_calls > 0 {
                        sink.anon_open_tool_calls -= 1;
                    }
                } else if sink.anon_open_tool_calls > 0 {
                    sink.anon_open_tool_calls -= 1;
                } else {
                    sink.open_tool_calls.clear();
                }
            } else if matches!(
                status_lower.as_str(),
                "in_progress" | "running" | "pending" | "started"
            ) {
                if let Some(cid) = call_id {
                    sink.open_tool_calls.insert(cid);
                } else if sink.anon_open_tool_calls == 0 {
                    sink.anon_open_tool_calls = 1;
                }
            }
            if !status.is_empty() {
                sink.last_activity_label = Some(format!("工具 {tool} ({status})"));
            }
        }
        "usage_update" => {
            if let Some(u) = update
                .pointer("/_meta/antigravity/turnUsage")
                .and_then(parse_usage_obj)
                .or_else(|| update.get("usage").and_then(parse_usage_obj))
            {
                sink.usage = u;
            }
        }
        "current_mode_update" => {
            if let Some(m) = update.get("currentModeId").and_then(|v| v.as_str()) {
                sink.current_mode_out = Some(m.to_string());
            }
        }
        _ => {}
    }
}

fn parse_capabilities(init_result: &Value) -> AcpCapabilities {
    let ac = init_result.get("agentCapabilities");
    let sc = ac
        .and_then(|v| v.get("sessionCapabilities").or_else(|| v.get("session_capabilities")));
    let pc = ac
        .and_then(|v| v.get("promptCapabilities").or_else(|| v.get("prompt_capabilities")));

    let supports_resume = sc.and_then(|v| v.get("resume")).is_some();
    let supports_load = ac
        .and_then(|v| v.get("loadSession").or_else(|| v.get("load_session")))
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || sc.and_then(|v| v.get("load")).is_some();
    let supports_image = pc
        .and_then(|v| v.get("image"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let auth_methods = init_result
        .get("authMethods")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let agent_name = init_result
        .pointer("/agentInfo/name")
        .and_then(|v| v.as_str())
        .unwrap_or("ACP Agent")
        .to_string();
    let agent_version = init_result
        .pointer("/agentInfo/version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    AcpCapabilities {
        supports_resume,
        supports_load,
        supports_image,
        auth_methods,
        agent_name,
        agent_version,
    }
}

fn parse_session_info(session_id_fallback: Option<&str>, result: &Value) -> Result<AcpSessionInfo> {
    let session_id = result
        .get("sessionId")
        .and_then(|v| v.as_str())
        .or(session_id_fallback)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("ACP session 响应缺少 sessionId"))?
        .to_string();

    let current_mode = result
        .pointer("/modes/currentModeId")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let available_modes = result
        .pointer("/modes/availableModes")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| m.get("id").and_then(|v| v.as_str()).map(str::to_string))
                .collect()
        })
        .unwrap_or_default();

    let mut current_model = result
        .pointer("/models/currentModelId")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    let mut available_models: Vec<ModelOption> = result
        .pointer("/models/availableModels")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m
                        .get("modelId")
                        .or_else(|| m.get("id"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?;
                    let label = m
                        .get("name")
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(id);
                    Some(ModelOption {
                        id: id.to_string(),
                        label: label.to_string(),
                        group: "live".to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();

    let mut model_config_id = None;
    let mut mode_config_id = None;
    if let Some(opts) = result.get("configOptions").and_then(|v| v.as_array()) {
        for opt in opts {
            let cid = opt
                .get("configId")
                .or_else(|| opt.get("id"))
                .and_then(|v| v.as_str());
            let cat = opt.get("category").and_then(|v| v.as_str()).unwrap_or("");
            if cat == "model" || cid == Some("model") {
                model_config_id = cid.map(str::to_string);
                if current_model.is_none() {
                    current_model = opt
                        .get("currentValue")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                }
                if available_models.is_empty() {
                    if let Some(oarr) = opt.get("options").and_then(|v| v.as_array()) {
                        for entry in oarr {
                            if let Some(val) = entry.get("value").and_then(|v| v.as_str()) {
                                let name = entry
                                    .get("name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or(val);
                                available_models.push(ModelOption {
                                    id: val.to_string(),
                                    label: name.to_string(),
                                    group: "live".to_string(),
                                });
                            }
                        }
                    }
                }
            } else if cat == "mode" || cid == Some("mode") {
                mode_config_id = cid.map(str::to_string);
            }
        }
    }

    Ok(AcpSessionInfo {
        session_id,
        current_mode,
        available_modes,
        current_model,
        available_models,
        model_config_id,
        mode_config_id,
    })
}

fn is_auth_required_error(msg: &str) -> bool {
    let l = msg.to_ascii_lowercase();
    l.contains("auth") || l.contains("unauthenticated") || l.contains("sign in") || l.contains("-32000")
}

/// Persistent multi-agent ACP runner pool stored inside `AgoraHub`.
#[derive(Default)]
pub struct AcpRunner {
    /// Per `(room_id, agent_id)` async mutex serializing turns on the same persistent process.
    slots: Mutex<HashMap<(String, String), Arc<tokio::sync::Mutex<Option<AcpConnection>>>>>,
    /// Mirror of synchronous process killers so `evict_*` / `shutdown_all` terminate child trees immediately.
    killers: Mutex<HashMap<(String, String), Arc<ProcessKiller>>>,
    /// Non-blocking cache of `(default_model, available_models)` reported by each ACP session.
    models_cache: Mutex<HashMap<(String, String), (Option<String>, Vec<ModelOption>)>>,
}

impl AcpRunner {
    pub fn new() -> Self {
        Self::default()
    }

    /// Return cached `(default_model, available_models)` from the agent's live ACP session.
    pub fn cached_models(&self, room_id: &str, agent_id: &str) -> (Option<String>, Vec<ModelOption>) {
        self.models_cache
            .lock()
            .unwrap()
            .get(&(room_id.to_string(), agent_id.to_string()))
            .cloned()
            .unwrap_or((None, Vec::new()))
    }

    fn slot_for(&self, key: &(String, String)) -> Arc<tokio::sync::Mutex<Option<AcpConnection>>> {
        let mut map = self.slots.lock().unwrap();
        map.entry(key.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(None)))
            .clone()
    }

    fn register_killer(&self, key: (String, String), killer: Arc<ProcessKiller>) {
        self.killers.lock().unwrap().insert(key, killer);
    }

    /// Immediately terminate & evict the persistent ACP process for a single agent.
    pub fn evict_agent(&self, room_id: &str, agent_id: &str) {
        let key = (room_id.to_string(), agent_id.to_string());
        if let Some(killer) = self.killers.lock().unwrap().remove(&key) {
            killer.terminate();
        }
        if let Some(slot) = self.slots.lock().unwrap().remove(&key) {
            if let Ok(mut guard) = slot.try_lock() {
                let _ = guard.take();
            }
        }
    }

    /// Immediately terminate & evict all persistent ACP processes belonging to a room.
    pub fn evict_room(&self, room_id: &str) {
        let keys: Vec<(String, String)> = self
            .killers
            .lock()
            .unwrap()
            .keys()
            .filter(|(r, _)| r == room_id)
            .cloned()
            .collect();
        for k in keys {
            if let Some(killer) = self.killers.lock().unwrap().remove(&k) {
                killer.terminate();
            }
        }
        let slot_keys: Vec<(String, String)> = self
            .slots
            .lock()
            .unwrap()
            .keys()
            .filter(|(r, _)| r == room_id)
            .cloned()
            .collect();
        for k in slot_keys {
            if let Some(slot) = self.slots.lock().unwrap().remove(&k) {
                if let Ok(mut guard) = slot.try_lock() {
                    let _ = guard.take();
                }
            }
        }
    }

    /// Immediately terminate all persistent ACP processes across all rooms (e.g. app exit).
    pub fn shutdown_all(&self) {
        let all_killers: Vec<Arc<ProcessKiller>> = self
            .killers
            .lock()
            .unwrap()
            .drain()
            .map(|(_, k)| k)
            .collect();
        for k in all_killers {
            k.terminate();
        }
        let all_slots: Vec<Arc<tokio::sync::Mutex<Option<AcpConnection>>>> = self
            .slots
            .lock()
            .unwrap()
            .drain()
            .map(|(_, s)| s)
            .collect();
        for slot in all_slots {
            if let Ok(mut guard) = slot.try_lock() {
                let _ = guard.take();
            }
        }
    }

    async fn spawn_and_initialize(
        &self,
        pool_key: &(String, String),
        spawn_key: SpawnKey,
        resume_method: &str,
        resume_session_id: Option<&str>,
    ) -> Result<(AcpConnection, bool, Option<String>)> {
        let mut cmd = hidden_tokio_command(&spawn_key.bin);
        cmd.args(&spawn_key.args)
            .current_dir(&spawn_key.cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            cmd.process_group(0);
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("无法启动 ACP 服务进程 `{}`", spawn_key.bin))?;

        let child_pid = child.id();
        #[cfg(windows)]
        let job_guard = {
            let j = crate::runner::WindowsJobGuard::new().ok();
            if let (Some(ref jg), Some(pid)) = (&j, child_pid) {
                let _ = jg.assign_pid(pid);
            }
            j
        };
        #[cfg(unix)]
        let pgroup_guard = child_pid.map(crate::runner::UnixProcessGroupGuard::new);

        let mut child_stdin = child.stdin.take().ok_or_else(|| anyhow!("ACP stdin 不可用"))?;
        let child_stdout = child.stdout.take().ok_or_else(|| anyhow!("ACP stdout 不可用"))?;
        let child_stderr = child.stderr.take().ok_or_else(|| anyhow!("ACP stderr 不可用"))?;

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();
        let alive = Arc::new(AtomicBool::new(true));
        let pending_rpc: Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let active_turn: Arc<Mutex<Option<ActiveTurnSink>>> = Arc::new(Mutex::new(None));
        let stderr_tail = Arc::new(Mutex::new(String::new()));

        let killer = Arc::new(ProcessKiller {
            #[cfg(windows)]
            job: Mutex::new(job_guard),
            #[cfg(unix)]
            pgroup: Mutex::new(pgroup_guard),
            stdin_close: Mutex::new(Some(stdin_tx.clone())),
            alive: Arc::clone(&alive),
        });
        self.register_killer(pool_key.clone(), Arc::clone(&killer));

        // 1. Dedicated serialized JSON-RPC writer task.
        tokio::spawn(async move {
            while let Some(line) = stdin_rx.recv().await {
                if child_stdin.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if child_stdin.write_all(b"\n").await.is_err() {
                    break;
                }
                if child_stdin.flush().await.is_err() {
                    break;
                }
            }
            let _ = child_stdin.shutdown().await;
        });

        // 2. Concurrent stderr drainer (prevents pipe buffer deadlock + captures tail for diagnostics).
        let stderr_tail_bg = Arc::clone(&stderr_tail);
        tokio::spawn(async move {
            let mut lines = BufReader::new(child_stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                append_rolling_tail(&mut stderr_tail_bg.lock().unwrap(), &line, MAX_STDERR_TAIL_BYTES);
            }
        });

        // 3. Dedicated bidirectional JSON-RPC stdout reader task.
        let pending_bg = Arc::clone(&pending_rpc);
        let active_turn_bg = Arc::clone(&active_turn);
        let stdin_reply_tx = stdin_tx.clone();
        let alive_bg = Arc::clone(&alive);
        let stderr_on_exit = Arc::clone(&stderr_tail);
        tokio::spawn(async move {
            let mut lines = BufReader::new(child_stdout).lines();
            while let Ok(Some(raw_line)) = lines.next_line().await {
                let trimmed = raw_line.trim();
                if trimmed.is_empty() || !trimmed.starts_with('{') {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };

                let method = msg.get("method").and_then(|v| v.as_str());
                let id_val = msg.get("id");

                match (method, id_val) {
                    // Response to one of our outgoing requests.
                    (None, Some(id)) => {
                        let numeric_id = id
                            .as_u64()
                            .or_else(|| id.as_str().and_then(|s| s.parse::<u64>().ok()));
                        if let Some(req_id) = numeric_id {
                            if let Some(waiter) = pending_bg.lock().unwrap().remove(&req_id) {
                                if let Some(err) = msg.get("error") {
                                    let emsg = err
                                        .get("message")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("ACP error");
                                    let code = err
                                        .get("code")
                                        .and_then(|v| v.as_i64())
                                        .map(|c| format!(" (code {c})"))
                                        .unwrap_or_default();
                                    let data = err
                                        .get("data")
                                        .map(|d| format!(": {}", d))
                                        .unwrap_or_default();
                                    let _ = waiter.send(Err(format!("{emsg}{code}{data}")));
                                } else {
                                    let result =
                                        msg.get("result").cloned().unwrap_or(Value::Null);
                                    let _ = waiter.send(Ok(result));
                                }
                            }
                        }
                    }
                    // Server-to-client request (must reply with matching `id`!).
                    (Some(m), Some(req_id)) => {
                        let params = msg.get("params").cloned().unwrap_or(Value::Null);
                        let resp_frame = if m == "session/request_permission" {
                            let write_mode = active_turn_bg
                                .lock()
                                .unwrap()
                                .as_ref()
                                .map(|s| s.write_mode)
                                .unwrap_or(WriteMode::ReadOnly);
                            let (result_payload, deny_notice) =
                                decide_permission_response(&params, write_mode);
                            if let Some(notice) = deny_notice {
                                if let Some(sink) = active_turn_bg.lock().unwrap().as_mut() {
                                    sink.last_activity = Instant::now();
                                    sink.last_activity_label = Some(notice.clone());
                                    let _ = sink.tx.send(AgentEvent::ToolUse {
                                        tool: "readonly_guard".into(),
                                        summary: notice,
                                    });
                                }
                            }
                            json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "result": result_payload,
                            })
                        } else {
                            json!({
                                "jsonrpc": "2.0",
                                "id": req_id,
                                "error": {
                                    "code": -32601,
                                    "message": format!("Method not supported by Agora ACP client: {m}")
                                }
                            })
                        };
                        if let Ok(line) = serde_json::to_string(&resp_frame) {
                            let _ = stdin_reply_tx.send(line);
                        }
                    }
                    // Server-to-client notification.
                    (Some("session/update"), None) => {
                        let params = msg.get("params").cloned().unwrap_or(Value::Null);
                        handle_session_update(&params, &active_turn_bg);
                    }
                    _ => {}
                }
            }

            // Reader EOF: mark dead, reap child, wake any waiting RPC callers immediately.
            alive_bg.store(false, Ordering::SeqCst);
            let _ = child.wait().await;
            let tail = stderr_on_exit.lock().unwrap().trim().to_string();
            let err_text = if tail.is_empty() {
                "ACP 进程连接已断开".to_string()
            } else {
                format!("ACP 进程连接已断开: {tail}")
            };
            let drained: Vec<_> = pending_bg.lock().unwrap().drain().collect();
            for (_, waiter) in drained {
                let _ = waiter.send(Err(err_text.clone()));
            }
        });

        let mut conn = AcpConnection {
            spawn_key: spawn_key.clone(),
            caps: AcpCapabilities::default(),
            session: AcpSessionInfo::default(),
            stdin_tx,
            next_id: AtomicU64::new(1),
            pending_rpc,
            active_turn,
            stderr_tail,
            alive,
            killer,
        };

        // 4. Protocol handshake: `initialize`.
        let init_resp = conn
            .call_rpc(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": {
                        // Match T3 Code: keep fs/terminal false so ACP agents use native diff tools.
                        "fs": { "readTextFile": false, "writeTextFile": false },
                        "terminal": false,
                    },
                    "clientInfo": {
                        "name": "agora",
                        "title": "Agora",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
                INIT_TIMEOUT,
            )
            .await?;
        conn.caps = parse_capabilities(&init_resp);

        // 5. Session activation: try `session/resume` or `session/load` if an external session
        //    already exists, otherwise create a fresh session with `session/new`.
        let mut resumed_existing = false;
        let mut fallback_reason: Option<String> = None;
        let session_result = if let Some(prev_sid) = resume_session_id.filter(|s| !s.trim().is_empty())
        {
            let try_method = if resume_method == "resume" && conn.caps.supports_resume {
                Some("session/resume")
            } else if conn.caps.supports_load {
                Some("session/load")
            } else if conn.caps.supports_resume {
                Some("session/resume")
            } else {
                None
            };

            if let Some(m) = try_method {
                let payload = json!({
                    "sessionId": prev_sid,
                    "cwd": spawn_key.cwd,
                    "mcpServers": [],
                });
                match conn.call_rpc(m, payload, SESSION_OP_TIMEOUT).await {
                    Ok(v) => {
                        resumed_existing = true;
                        Ok(v)
                    }
                    Err(e) => {
                        let reason = format!("{m} 恢复旧会话 {prev_sid} 失败: {e}");
                        tracing::warn!("ACP {reason}，自动新建会话");
                        fallback_reason = Some(reason);
                        conn.call_rpc(
                            "session/new",
                            json!({ "cwd": spawn_key.cwd, "mcpServers": [] }),
                            SESSION_OP_TIMEOUT,
                        )
                        .await
                    }
                }
            } else {
                let reason = format!(
                    "服务端未宣告 session/load 或 session/resume 能力，无法恢复旧会话 {prev_sid}"
                );
                tracing::warn!("ACP {reason}，自动新建会话");
                fallback_reason = Some(reason);
                conn.call_rpc(
                    "session/new",
                    json!({ "cwd": spawn_key.cwd, "mcpServers": [] }),
                    SESSION_OP_TIMEOUT,
                )
                .await
            }
        } else {
            conn.call_rpc(
                "session/new",
                json!({ "cwd": spawn_key.cwd, "mcpServers": [] }),
                SESSION_OP_TIMEOUT,
            )
            .await
        };

        // If the server asks for authentication first, call `authenticate` once then retry `session/new`.
        let session_val = match session_result {
            Ok(v) => v,
            Err(first_err)
                if is_auth_required_error(&first_err.to_string())
                    && !conn.caps.auth_methods.is_empty() =>
            {
                let method_id = conn.caps.auth_methods[0].clone();
                let _ = conn
                    .call_rpc(
                        "authenticate",
                        json!({ "methodId": method_id }),
                        SESSION_OP_TIMEOUT,
                    )
                    .await;
                conn.call_rpc(
                    "session/new",
                    json!({ "cwd": spawn_key.cwd, "mcpServers": [] }),
                    SESSION_OP_TIMEOUT,
                )
                .await?
            }
            Err(e) => return Err(e),
        };

        conn.session = parse_session_info(
            if resumed_existing {
                resume_session_id
            } else {
                None
            },
            &session_val,
        )?;
        if !conn.session.available_models.is_empty() {
            self.models_cache.lock().unwrap().insert(
                pool_key.clone(),
                (
                    conn.session.current_model.clone(),
                    conn.session.available_models.clone(),
                ),
            );
        }

        tracing::info!(
            "ACP 长连接已就绪：{} {} (session={}, resumed={}, cwd={})",
            conn.caps.agent_name,
            conn.caps.agent_version,
            conn.session.session_id,
            resumed_existing,
            spawn_key.cwd
        );

        Ok((conn, resumed_existing, fallback_reason))
    }

    async fn sync_mode_and_model(&self, conn: &mut AcpConnection, req: &RunRequest) {
        // 1. Sync mode with WriteMode (`ReadOnly` -> `plan` if advertised; otherwise restore default).
        let target_mode: Option<String> = match req.agent.write_mode {
            WriteMode::ReadOnly => {
                if conn.session.available_modes.iter().any(|m| m == "plan") {
                    Some("plan".to_string())
                } else {
                    None
                }
            }
            WriteMode::Direct | WriteMode::Worktree => {
                if conn.session.current_mode.as_deref() == Some("plan") {
                    conn.session
                        .available_modes
                        .iter()
                        .find(|m| m.as_str() == "default")
                        .or_else(|| {
                            conn.session
                                .available_modes
                                .iter()
                                .find(|m| m.as_str() != "plan")
                        })
                        .cloned()
                } else {
                    None
                }
            }
        };

        if let Some(desired) = target_mode {
            if conn.session.current_mode.as_deref() != Some(desired.as_str()) {
                let ok = conn
                    .call_rpc(
                        "session/set_mode",
                        json!({
                            "sessionId": conn.session.session_id,
                            "modeId": desired,
                        }),
                        Duration::from_secs(10),
                    )
                    .await
                    .is_ok();
                if ok {
                    conn.session.current_mode = Some(desired);
                } else if let Some(ref cfg_id) = conn.session.mode_config_id {
                    if conn
                        .call_rpc(
                            "session/set_config_option",
                            json!({
                                "sessionId": conn.session.session_id,
                                "configId": cfg_id,
                                "value": desired,
                            }),
                            Duration::from_secs(10),
                        )
                        .await
                        .is_ok()
                    {
                        conn.session.current_mode = Some(desired);
                    }
                }
            }
        }

        // 2. Sync optional model override.
        if let Some(model) = req
            .agent
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if conn.session.current_model.as_deref() != Some(model) {
                let set_ok = conn
                    .call_rpc(
                        "session/set_model",
                        json!({
                            "sessionId": conn.session.session_id,
                            "modelId": model,
                        }),
                        Duration::from_secs(10),
                    )
                    .await
                    .is_ok();
                if set_ok {
                    conn.session.current_model = Some(model.to_string());
                } else if let Some(ref cfg_id) = conn.session.model_config_id {
                    if conn
                        .call_rpc(
                            "session/set_config_option",
                            json!({
                                "sessionId": conn.session.session_id,
                                "configId": cfg_id,
                                "value": model,
                            }),
                            Duration::from_secs(10),
                        )
                        .await
                        .is_ok()
                    {
                        conn.session.current_model = Some(model.to_string());
                    }
                }
            }
        }
    }
}

fn build_acp_prompt_text(req: &RunRequest, use_cold_fallback: bool) -> String {
    let base_prompt = if use_cold_fallback {
        req.cold_start_fallback_prompt
            .as_deref()
            .unwrap_or(&req.prompt)
    } else {
        &req.prompt
    };

    let mut full = String::new();
    if !req.agent.system_prompt.trim().is_empty() {
        full.push_str(req.agent.system_prompt.trim());
        full.push_str("\n\n");
    }
    if req.agent.write_mode == WriteMode::ReadOnly {
        full.push_str(
            "【权限约束：只读审查模式】仅可读取与分析代码，禁止修改文件或执行写操作命令。\n\n",
        );
    }
    if req.anti_sycophancy {
        full.push_str("【独立判断原则】发现设计漏洞、边界缺陷或更好方案时直接指出并给出证据，禁止盲目附和。\n\n");
    }
    full.push_str(base_prompt);
    full.push_str(GROUP_CHAT_MENTION_RULES);
    full
}

fn build_acp_prompt_blocks(req: &RunRequest, text: String, supports_image: bool) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(2);
    if let Some(ref img) = req.image_path {
        let p = Path::new(img);
        if supports_image && p.is_file() {
            if let Ok(bytes) = std::fs::read(p) {
                // Only embed formats the model accepts; BMP and unknown formats
                // fall through to the text-path fallback below.
                if let Some(mime) = image_mime_from_bytes(&bytes) {
                    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
                    blocks.push(json!({
                        "type": "image",
                        "data": b64,
                        "mimeType": mime,
                    }));
                    blocks.push(json!({ "type": "text", "text": text }));
                    return blocks;
                }
            }
        }
        blocks.push(json!({
            "type": "text",
            "text": format!("[用户附带本地图片：{img}]\n\n{text}"),
        }));
        return blocks;
    }
    blocks.push(json!({ "type": "text", "text": text }));
    blocks
}

impl AgentRunner for AcpRunner {
    fn adapter_type(&self) -> &'static str {
        adapter::CLI_ACP
    }

    fn run<'a>(
        &'a self,
        req: RunRequest,
        tx: mpsc::UnboundedSender<AgentEvent>,
        mut cancel: watch::Receiver<bool>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let pool_key = (req.room_id.clone(), req.agent.id.clone());
            let slot = self.slot_for(&pool_key);
            let mut slot_guard = slot.lock().await;

            let (bin, args, resume_method) = resolve_acp_command(&req.agent.adapter_config);
            let spawn_key = SpawnKey {
                bin: bin.clone(),
                args: args.clone(),
                cwd: req.cwd.clone(),
            };

            let mut need_spawn = true;
            if let Some(existing) = slot_guard.as_ref() {
                if existing.is_alive() && existing.spawn_key == spawn_key {
                    // Also check if DB external_session_id was explicitly cleared (e.g. clear_room_messages).
                    let session_still_valid = match req.agent.external_session_id.as_deref() {
                        Some(sid) if !sid.trim().is_empty() => sid == existing.session.session_id,
                        _ => false,
                    };
                    if session_still_valid {
                        need_spawn = false;
                    }
                }
            }

            let mut use_cold_fallback = false;
            if need_spawn {
                // Retire stale/dead connection first.
                let _ = slot_guard.take();
                let _ = tx.send(AgentEvent::StatusChanged {
                    status: AgentStatus::Thinking,
                    label: "正在建立 ACP 长连接...".into(),
                });

                let had_prev_session = req
                    .agent
                    .external_session_id
                    .as_deref()
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);

                let init_result = tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel) => {
                        if let Some(k) = self.killers.lock().unwrap().remove(&pool_key) {
                            k.terminate();
                        }
                        let _ = tx.send(AgentEvent::Error {
                            message: "已被用户中止".into(),
                        });
                        return Ok(());
                    }
                    res = self.spawn_and_initialize(
                        &pool_key,
                        spawn_key,
                        resume_method,
                        req.agent.external_session_id.as_deref(),
                    ) => res,
                };

                match init_result {
                    Ok((conn, resumed_existing, fallback_reason)) => {
                        let new_sid = conn.session.session_id.clone();
                        let _ = tx.send(AgentEvent::SessionId {
                            session_id: new_sid.clone(),
                        });
                        // If Hub thought we had a warm session (`had_prev_session`) but resume/load
                        // couldn't restore it, upgrade this turn to the full cold-start context!
                        if had_prev_session && !resumed_existing {
                            use_cold_fallback = true;
                            let detail = fallback_reason.unwrap_or_else(|| {
                                "未提供明确失败原因".to_string()
                            });
                            tracing::warn!(
                                "@{} ACP 旧会话恢复失败，已新建会话 {new_sid}: {detail}",
                                req.agent.handle
                            );
                            let _ = tx.send(AgentEvent::StatusChanged {
                                status: AgentStatus::Thinking,
                                label: format!("旧会话恢复失败，已自动新建会话（{detail}）"),
                            });
                        }
                        *slot_guard = Some(conn);
                    }
                    Err(e) => {
                        let msg = format!("ACP 长连接初始化失败 ({bin}): {e}");
                        tracing::error!("@{} {msg}", req.agent.handle);
                        let _ = tx.send(AgentEvent::Error { message: msg });
                        return Ok(());
                    }
                }
            }

            let Some(conn) = slot_guard.as_mut() else {
                let _ = tx.send(AgentEvent::Error {
                    message: "ACP 长连接未就绪".into(),
                });
                return Ok(());
            };

            self.sync_mode_and_model(conn, &req).await;

            let _ = tx.send(AgentEvent::StatusChanged {
                status: AgentStatus::Working,
                label: "ACP 常驻会话处理中...".into(),
            });

            // Install active turn sink for live streaming & permission checks.
            *conn.active_turn.lock().unwrap() =
                Some(ActiveTurnSink::new(tx.clone(), req.agent.write_mode));

            let prompt_text = build_acp_prompt_text(&req, use_cold_fallback);
            let prompt_chars = prompt_text.chars().count() as i64;
            let prompt_blocks =
                build_acp_prompt_blocks(&req, prompt_text, conn.caps.supports_image);

            let (prompt_id, mut prompt_rx) = match conn.start_request(
                "session/prompt",
                json!({
                    "sessionId": conn.session.session_id,
                    "prompt": prompt_blocks,
                }),
            ) {
                Ok(pair) => pair,
                Err(e) => {
                    *conn.active_turn.lock().unwrap() = None;
                    let _ = slot_guard.take();
                    let msg = format!("发送 ACP prompt 失败: {e}");
                    tracing::error!("@{} {msg}", req.agent.handle);
                    let _ = tx.send(AgentEvent::Error { message: msg });
                    return Ok(());
                }
            };

            let turn_start = Instant::now();
            // `0` = unlimited (no automatic wall-clock kill).
            let budget_secs = req.run_budget_secs;
            let idle_secs = req.idle_timeout_secs;
            let tool_idle_secs = req.tool_idle_timeout_secs;
            let mut warned_idle = false;
            let mut warned_budget = false;

            let mut idle_tick = tokio::time::interval(Duration::from_secs(2));
            idle_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            enum TurnOutcome {
                PromptDone(Result<Value, String>),
                RpcDropped,
                Cancelled,
                BudgetTimeout,
                IdleTimeout(u64, u64),
                StuckLoop(usize, String),
            }

            let outcome = loop {
                tokio::select! {
                    biased;
                    _ = wait_for_cancel(&mut cancel) => {
                        break TurnOutcome::Cancelled;
                    }
                    res = &mut prompt_rx => {
                        match res {
                            Ok(inner) => break TurnOutcome::PromptDone(inner),
                            Err(_) => break TurnOutcome::RpcDropped,
                        }
                    }
                    _ = idle_tick.tick() => {
                        let snapshot = conn
                            .active_turn
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map(|s| {
                                let in_work = s.is_in_tool_call() || s.tool_steps > 0;
                                let lim = if in_work { tool_idle_secs } else { idle_secs };
                                (
                                    s.last_activity.elapsed().as_secs(),
                                    lim,
                                    in_work,
                                    s.stuck_tripped.clone(),
                                )
                            });
                        let Some((silent_secs, active_limit, in_work, stuck)) = snapshot else {
                            continue;
                        };
                        if let Some((streak, desc)) = stuck {
                            break TurnOutcome::StuckLoop(streak, desc);
                        }
                        if silent_secs < active_limit {
                            warned_idle = false;
                        }
                        // 1. Optional total wall-clock budget check (0 = unlimited).
                        if budget_secs > 0 && turn_start.elapsed().as_secs() >= budget_secs {
                            if req.timeout_action == TimeoutAction::HardAbort {
                                break TurnOutcome::BudgetTimeout;
                            } else if !warned_budget {
                                warned_budget = true;
                                tracing::warn!(
                                    agent = %req.agent.handle,
                                    budget_secs,
                                    "ACP 长任务已超过参考预算（软提醒模式，不强杀子进程）"
                                );
                                let _ = tx.send(AgentEvent::StatusChanged {
                                    status: AgentStatus::Working,
                                    label: format!(
                                        "已运行超过 {} 分钟（软提醒 · 未中止，可随时手动停止）",
                                        budget_secs / 60
                                    ),
                                });
                            }
                        }
                        // 2. Optional silence check (0 = unlimited).
                        if active_limit > 0 && silent_secs >= active_limit {
                            let should_hard_abort = match req.timeout_action {
                                TimeoutAction::HardAbort => true,
                                TimeoutAction::FirstTokenOnly => !in_work,
                                TimeoutAction::SoftWarn => false,
                            };
                            if should_hard_abort {
                                break TurnOutcome::IdleTimeout(silent_secs, active_limit);
                            } else if !warned_idle {
                                warned_idle = true;
                                tracing::warn!(
                                    agent = %req.agent.handle,
                                    silent_secs,
                                    active_limit,
                                    "ACP 任务静默等待中（软提醒模式，不强杀子进程）"
                                );
                                let _ = tx.send(AgentEvent::StatusChanged {
                                    status: AgentStatus::Working,
                                    label: format!(
                                        "已静默 {}s · 可能正在等待后台任务（未中止）",
                                        silent_secs
                                    ),
                                });
                            }
                        }
                    }
                }
            };

            match outcome {
                TurnOutcome::Cancelled => {
                    // Send standard `session/cancel` and keep persistent process alive if it settles!
                    let _ = conn.send_notification(
                        "session/cancel",
                        json!({ "sessionId": conn.session.session_id }),
                    );
                    let settled =
                        tokio::time::timeout(CANCEL_GRACE_TIMEOUT, &mut prompt_rx).await;
                    let sink_final = conn.active_turn.lock().unwrap().take();
                    if let Some(ref s) = sink_final {
                        if let Some(ref m) = s.current_mode_out {
                            conn.session.current_mode = Some(m.clone());
                        }
                    }
                    match settled {
                        Ok(Ok(_)) if conn.is_alive() => {
                            tracing::info!(
                                "@{} ACP session/cancel 已秒级收口，常驻进程继续保活复用",
                                req.agent.handle
                            );
                            let _ = tx.send(AgentEvent::Error {
                                message: "已被用户中止".into(),
                            });
                        }
                        _ => {
                            conn.pending_rpc.lock().unwrap().remove(&prompt_id);
                            let _ = slot_guard.take();
                            tracing::warn!(
                                "@{} ACP session/cancel 超时未收口，已回收并重置常驻进程",
                                req.agent.handle
                            );
                            let _ = tx.send(AgentEvent::Error {
                                message: "已被用户中止（ACP 进程已回收重置）".into(),
                            });
                        }
                    }
                }
                TurnOutcome::StuckLoop(streak, desc) => {
                    let _ = conn.send_notification(
                        "session/cancel",
                        json!({ "sessionId": conn.session.session_id }),
                    );
                    let settled =
                        tokio::time::timeout(TIMEOUT_CANCEL_GRACE, &mut prompt_rx).await;
                    let _ = conn.active_turn.lock().unwrap().take();
                    if settled.is_err() {
                        conn.pending_rpc.lock().unwrap().remove(&prompt_id);
                        let _ = slot_guard.take();
                    }
                    let _ = tx.send(AgentEvent::DecisionRequested {
                        reason: format!(
                            "检测到 @{} 连续 {streak} 次重复执行相同工具操作，已暂停防空转：{desc}",
                            req.agent.handle
                        ),
                        options: vec![
                            DecisionOption {
                                id: "retry".to_string(),
                                label: "人工补充提示后继续".to_string(),
                                detail: "在下方输入框给出新的排查方向或约束".to_string(),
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
                }
                TurnOutcome::BudgetTimeout | TurnOutcome::IdleTimeout(_, _) => {
                    let is_idle = matches!(outcome, TurnOutcome::IdleTimeout(_, _));
                    let (silent_secs, limit) = match outcome {
                        TurnOutcome::IdleTimeout(s, lim) => (s, lim),
                        _ => (
                            conn.active_turn
                                .lock()
                                .unwrap()
                                .as_ref()
                                .map(|s| s.last_activity.elapsed().as_secs())
                                .unwrap_or(0),
                            budget_secs,
                        ),
                    };
                    let (steps, last_label) = conn
                        .active_turn
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|s| (s.tool_steps, s.last_activity_label.clone()))
                        .unwrap_or((0, None));
                    let _ = conn.send_notification(
                        "session/cancel",
                        json!({ "sessionId": conn.session.session_id }),
                    );
                    let settled =
                        tokio::time::timeout(TIMEOUT_CANCEL_GRACE, &mut prompt_rx).await;
                    *conn.active_turn.lock().unwrap() = None;
                    if !matches!(settled, Ok(Ok(_)) if conn.is_alive()) {
                        conn.pending_rpc.lock().unwrap().remove(&prompt_id);
                        let _ = slot_guard.take();
                    }
                    let msg = format_timeout_error(
                        is_idle,
                        limit,
                        turn_start.elapsed().as_secs(),
                        steps,
                        last_label.as_deref(),
                        silent_secs,
                    );
                    tracing::error!("@{} {msg}", req.agent.handle);
                    let _ = tx.send(AgentEvent::Error { message: msg });
                }
                TurnOutcome::RpcDropped => {
                    let tail = conn.stderr_snapshot();
                    *conn.active_turn.lock().unwrap() = None;
                    let _ = slot_guard.take();
                    let msg = if tail.is_empty() {
                        "ACP 常驻进程意外退出，下轮将自动重建连接".to_string()
                    } else {
                        format!("ACP 常驻进程意外退出：{tail}")
                    };
                    tracing::error!("@{} {msg}", req.agent.handle);
                    let _ = tx.send(AgentEvent::Error { message: msg });
                }
                TurnOutcome::PromptDone(Err(err_msg)) => {
                    *conn.active_turn.lock().unwrap() = None;
                    if !conn.is_alive() {
                        let _ = slot_guard.take();
                    }
                    let msg = format!("ACP 执行失败：{err_msg}");
                    tracing::error!("@{} {msg}", req.agent.handle);
                    let _ = tx.send(AgentEvent::Error { message: msg });
                }
                TurnOutcome::PromptDone(Ok(result)) => {
                    let sink = conn.active_turn.lock().unwrap().take();
                    if let Some(ref s) = sink {
                        if let Some(ref m) = s.current_mode_out {
                            conn.session.current_mode = Some(m.clone());
                        }
                    }

                    let stop_reason = result
                        .get("stopReason")
                        .and_then(|v| v.as_str())
                        .unwrap_or("end_turn");

                    if stop_reason == "cancelled" {
                        let _ = tx.send(AgentEvent::Error {
                            message: "已被用户中止".into(),
                        });
                        return Ok(());
                    }

                    let mut final_text = sink
                        .as_ref()
                        .map(|s| s.reply_text.trim().to_string())
                        .unwrap_or_default();
                    if final_text.is_empty() {
                        final_text = extract_acp_text(
                            result.get("content").or_else(|| result.get("text")),
                        )
                        .trim()
                        .to_string();
                    }

                    // Emit real token usage if available, else conservative char estimate.
                    let usage = result
                        .get("usage")
                        .and_then(parse_usage_obj)
                        .or_else(|| {
                            sink.as_ref().and_then(|s| {
                                if s.usage.input_tokens > 0 || s.usage.output_tokens > 0 {
                                    Some(s.usage.clone())
                                } else {
                                    None
                                }
                            })
                        });

                    if let Some(u) = usage {
                        let billable = (u.input_tokens - u.cached_read_tokens).max(0) + u.output_tokens;
                        let _ = tx.send(AgentEvent::Usage {
                            input_tokens: u.input_tokens,
                            output_tokens: u.output_tokens,
                            cost_usd: (billable as f64 / 1000.0) * FALLBACK_COST_PER_1K,
                            source: "acp_exact".into(),
                        });
                    } else {
                        let est_in = (prompt_chars / 3).max(1);
                        let est_out = (final_text.chars().count() as i64 / 3).max(1);
                        let _ = tx.send(AgentEvent::Usage {
                            input_tokens: est_in,
                            output_tokens: est_out,
                            cost_usd: ((est_in + est_out) as f64 / 1000.0) * FALLBACK_COST_PER_1K,
                            source: "estimated".into(),
                        });
                    }

                    if final_text.is_empty() {
                        let tail = conn.stderr_snapshot();
                        let msg = if tail.is_empty() {
                            format!("ACP 返回空回复 (stopReason={stop_reason})")
                        } else {
                            format!("ACP 返回空回复 (stopReason={stop_reason}): {tail}")
                        };
                        let _ = tx.send(AgentEvent::Error { message: msg });
                        return Ok(());
                    }

                    if let Some((reason, options)) = extract_escalation(&final_text) {
                        let _ = tx.send(AgentEvent::DecisionRequested { reason, options });
                    }

                    let mentions = parse_mentions(&final_text);
                    let _ = tx.send(AgentEvent::FinalReply {
                        summary: final_text,
                        mentions,
                    });
                }
            }

            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Agent;

    #[test]
    fn permission_policy_enforces_readonly_and_prefers_allow_once() {
        let req_exec = json!({
            "toolCall": { "kind": "execute", "title": "rm -rf /tmp/x" },
            "options": [
                { "optionId": "always", "kind": "allow_always" },
                { "optionId": "once", "kind": "allow_once" },
                { "optionId": "deny", "kind": "reject_once" }
            ]
        });
        let (ro_resp, ro_notice) = decide_permission_response(&req_exec, WriteMode::ReadOnly);
        assert_eq!(ro_resp["outcome"]["optionId"], "deny");
        assert!(ro_notice.is_some());

        let (rw_resp, rw_notice) = decide_permission_response(&req_exec, WriteMode::Direct);
        assert_eq!(rw_resp["outcome"]["optionId"], "once");
        assert!(rw_notice.is_none());

        let req_read = json!({
            "toolCall": { "kind": "read", "title": "Cargo.toml" },
            "options": [
                { "optionId": "once", "kind": "allow_once" },
                { "optionId": "deny", "kind": "reject_once" }
            ]
        });
        let (ro_read_resp, ro_read_notice) =
            decide_permission_response(&req_read, WriteMode::ReadOnly);
        assert_eq!(ro_read_resp["outcome"]["optionId"], "once");
        assert!(ro_read_notice.is_none());
    }

    #[test]
    fn resolves_builtin_and_custom_acp_presets() {
        let (bin, args, resume) = resolve_acp_command(&json!({ "preset": "agy-acp" }));
        assert!(bin.to_ascii_lowercase().contains("agy"));
        assert_eq!(args, vec!["acp"]);
        assert_eq!(resume, "resume");

        let (bin2, args2, resume2) = resolve_acp_command(&json!({ "preset": "gemini-acp" }));
        assert!(bin2.to_ascii_lowercase().contains("gemini"));
        assert_eq!(args2, vec!["--experimental-acp"]);
        assert_eq!(resume2, "load");

        let (bin_h, args_h, resume_h) = resolve_acp_command(&json!({ "preset": "hermes-acp" }));
        assert!(bin_h.to_ascii_lowercase().contains("hermes"));
        assert_eq!(args_h, vec!["acp"]);
        assert_eq!(resume_h, "load");

        let (bin3, args3, _) = resolve_acp_command(&json!({
            "preset": "custom-acp",
            "bin_path": "/usr/local/bin/my-acp",
            "args": ["--stdio", "--fast"]
        }));
        assert_eq!(bin3, "/usr/local/bin/my-acp");
        assert_eq!(args3, vec!["--stdio", "--fast"]);
    }

    #[test]
    fn parses_session_updates_for_text_tools_and_usage() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = Mutex::new(Some(ActiveTurnSink::new(tx, WriteMode::Direct)));

        handle_session_update(
            &json!({
                "update": {
                    "sessionUpdate": "tool_call",
                    "name": "read_file",
                    "title": "Cargo.toml",
                    "kind": "read"
                }
            }),
            &sink,
        );
        handle_session_update(
            &json!({
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "hello " }
                }
            }),
            &sink,
        );
        handle_session_update(
            &json!({
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": { "type": "text", "text": "world" }
                }
            }),
            &sink,
        );
        handle_session_update(
            &json!({
                "update": {
                    "sessionUpdate": "usage_update",
                    "_meta": {
                        "antigravity": {
                            "turnUsage": {
                                "inputTokens": 1200,
                                "outputTokens": 80,
                                "cachedReadTokens": 900
                            }
                        }
                    }
                }
            }),
            &sink,
        );

        let guard = sink.lock().unwrap();
        let s = guard.as_ref().unwrap();
        assert_eq!(s.reply_text, "hello world");
        assert_eq!(s.tool_steps, 1);
        assert!(
            s.is_in_tool_call(),
            "streaming progress text must not clear an open tool call"
        );
        assert_eq!(s.usage.input_tokens, 1200);
        assert_eq!(s.usage.cached_read_tokens, 900);
        drop(guard);

        handle_session_update(
            &json!({
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "status": "completed",
                    "name": "read_file"
                }
            }),
            &sink,
        );
        assert!(!sink.lock().unwrap().as_ref().unwrap().is_in_tool_call());

        let mut saw_tool = false;
        let mut delta_acc = String::new();
        while let Ok(ev) = rx.try_recv() {
            match ev {
                AgentEvent::ToolUse { tool, .. } if tool == "read_file" => saw_tool = true,
                AgentEvent::TextDelta { text } => delta_acc.push_str(&text),
                _ => {}
            }
        }
        assert!(saw_tool);
        assert_eq!(delta_acc, "hello world");
    }

    /// Full end-to-end stdio mock ACP server test verifying:
    /// 1) Persistent process reuse across Turn 1 -> Turn 2 (same PID, zero cold start)
    /// 2) Live `session/request_permission` enforcement (ReadOnly denies execute)
    /// 3) `session/cancel` cancels Turn 3 cleanly while keeping the SAME process alive for Turn 4!
    #[tokio::test]
    async fn persistent_acp_roundtrip_reuse_permission_and_cancel_keepalive() {
        let Some(py) = find_on_path("python").or_else(|| find_on_path("python3")) else {
            return;
        };
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock_acp_server.py");
        std::fs::write(
            &script,
            r#"import json, os, sys, threading, time

pid = os.getpid()
turn = 0
cancel_evt = threading.Event()
lock = threading.Lock()
perm_wait = {}

def send(obj):
    with lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def handle_prompt(req_id, prompt_text):
    global turn
    turn += 1
    if "SLOW_CANCEL" in prompt_text:
        cancel_evt.clear()
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"partial..."}}}})
        if cancel_evt.wait(timeout=4.0):
            send({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"cancelled"}})
            return
        send({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn"}})
        return

    if "NEED_EXEC" in prompt_text:
        ev = threading.Event()
        perm_wait["perm-1"] = [ev, None]
        send({
            "jsonrpc":"2.0",
            "id":"perm-1",
            "method":"session/request_permission",
            "params":{
                "sessionId":"s-1",
                "toolCall":{"kind":"execute","title":"run echo"},
                "options":[
                    {"optionId":"allow","kind":"allow_once"},
                    {"optionId":"deny","kind":"reject_once"}
                ]
            }
        })
        ev.wait(timeout=5.0)
        chosen = perm_wait["perm-1"][1]
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"pid={pid} turn={turn} perm={chosen}"}}}})
        send({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":100,"outputTokens":20,"cachedReadTokens":50}}})
        return

    send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"pid={pid} turn={turn}"}}}})
    send({"jsonrpc":"2.0","id":req_id,"result":{"stopReason":"end_turn","usage":{"inputTokens":100,"outputTokens":10,"cachedReadTokens":80}}})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":True,"sessionCapabilities":{"resume":{}}},"agentInfo":{"name":"MockACP","version":"1.0"}}})
    elif m in ("session/new", "session/resume", "session/load"):
        send({"jsonrpc":"2.0","id":msg["id"],"result":{"sessionId":"s-1","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"plan","name":"Plan"}]}}})
    elif m == "session/set_mode":
        send({"jsonrpc":"2.0","id":msg["id"],"result":{}})
    elif m == "session/cancel":
        cancel_evt.set()
    elif m == "session/prompt":
        txt = "".join(b.get("text","") for b in msg["params"].get("prompt",[]) if b.get("type")=="text")
        threading.Thread(target=handle_prompt, args=(msg["id"], txt), daemon=True).start()
    elif m is None and msg.get("id") in perm_wait:
        chosen = msg.get("result",{}).get("outcome",{}).get("optionId")
        perm_wait[msg["id"]][1] = chosen
        perm_wait[msg["id"]][0].set()
"#,
        )
        .unwrap();

        let runner = AcpRunner::new();
        let make_req = |prompt: &str, write_mode: WriteMode, ext_sid: Option<&str>| RunRequest {
            agent: Agent {
                id: "ag-acp-1".into(),
                room_id: "rm-1".into(),
                handle: "mock-acp".into(),
                display_name: "Mock ACP".into(),
                adapter_type: adapter::CLI_ACP.into(),
                model: None,
                reasoning: None,
                write_mode,
                system_prompt: String::new(),
                external_session_id: ext_sid.map(str::to_string),
                adapter_config: json!({
                    "preset": "custom-acp",
                    "bin_path": py,
                    "args": [script.to_string_lossy().to_string()],
                }),
                capabilities: json!({}),
                status: AgentStatus::Idle,
                last_seen_seq: 0,
                fallback_models: None,
            },
            room_id: "rm-1".into(),
            chain_id: "ch-1".into(),
            cwd: dir.path().to_string_lossy().to_string(),
            prompt: prompt.into(),
            image_path: None,
            max_turns: 4,
            run_budget_secs: 60,
            idle_timeout_secs: 30,
            tool_idle_timeout_secs: 60,
            timeout_action: TimeoutAction::HardAbort,
            anti_sycophancy: false,
            cold_start_fallback_prompt: None,
        };

        // Turn 1: spawns persistent process & returns session_id "s-1"
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (_ctx1, crx1) = watch::channel(false);
        runner
            .run(make_req("hello", WriteMode::Direct, None), tx1, crx1)
            .await
            .unwrap();
        let mut sid = None;
        let mut reply1 = String::new();
        while let Ok(ev) = rx1.try_recv() {
            match ev {
                AgentEvent::SessionId { session_id } => sid = Some(session_id),
                AgentEvent::FinalReply { summary, .. } => reply1 = summary,
                _ => {}
            }
        }
        assert_eq!(sid.as_deref(), Some("s-1"));
        assert!(reply1.contains("turn=1"), "reply1={reply1}");
        let pid1 = reply1.split_whitespace().next().unwrap().to_string();

        // Turn 2 (ReadOnly + NEED_EXEC): reuses SAME PID and enforces ReadOnly -> perm=deny!
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let (_ctx2, crx2) = watch::channel(false);
        runner
            .run(
                make_req("NEED_EXEC", WriteMode::ReadOnly, Some("s-1")),
                tx2,
                crx2,
            )
            .await
            .unwrap();
        let mut reply2 = String::new();
        let mut saw_guard = false;
        while let Ok(ev) = rx2.try_recv() {
            match ev {
                AgentEvent::FinalReply { summary, .. } => reply2 = summary,
                AgentEvent::ToolUse { tool, .. } if tool == "readonly_guard" => saw_guard = true,
                _ => {}
            }
        }
        assert!(reply2.starts_with(&pid1), "must reuse persistent process! pid1={pid1}, reply2={reply2}");
        assert!(reply2.contains("turn=2") && reply2.contains("perm=deny"), "reply2={reply2}");
        assert!(saw_guard);

        // Turn 3 (SLOW_CANCEL): cancel mid-flight -> returns cancelled error while keeping SAME process alive!
        let (tx3, mut rx3) = mpsc::unbounded_channel();
        let (ctx3, crx3) = watch::channel(false);
        let cancel_trigger = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(250)).await;
            let _ = ctx3.send(true);
        });
        runner
            .run(
                make_req("SLOW_CANCEL", WriteMode::Direct, Some("s-1")),
                tx3,
                crx3,
            )
            .await
            .unwrap();
        let _ = cancel_trigger.await;
        let mut saw_cancel_err = false;
        while let Ok(ev) = rx3.try_recv() {
            if let AgentEvent::Error { message } = ev {
                if message.contains("中止") {
                    saw_cancel_err = true;
                }
            }
        }
        assert!(saw_cancel_err, "expected cancellation error event");

        // Turn 4: SAME persistent process is still alive (same PID, turn=4) and Direct allows exec!
        let (tx4, mut rx4) = mpsc::unbounded_channel();
        let (_ctx4, crx4) = watch::channel(false);
        runner
            .run(
                make_req("NEED_EXEC", WriteMode::Direct, Some("s-1")),
                tx4,
                crx4,
            )
            .await
            .unwrap();
        let mut reply4 = String::new();
        while let Ok(ev) = rx4.try_recv() {
            if let AgentEvent::FinalReply { summary, .. } = ev {
                reply4 = summary;
            }
        }
        assert!(
            reply4.starts_with(&pid1),
            "process must survive session/cancel! pid1={pid1}, reply4={reply4}"
        );
        assert!(
            reply4.contains("turn=4") && reply4.contains("perm=allow"),
            "reply4={reply4}"
        );

        runner.shutdown_all();
    }

    /// Live end-to-end verification against real local `agy acp` (run explicitly with `-- --ignored`).
    #[tokio::test]
    #[ignore]
    async fn live_agy_acp_two_turns_warm_reuse() {
        let Some(agy_bin) = find_on_path("agy") else {
            panic!("agy binary not found on PATH/Registry");
        };
        let runner = AcpRunner::new();
        let make_req = |prompt: &str, ext_sid: Option<&str>| RunRequest {
            agent: Agent {
                id: "live-agy-1".into(),
                room_id: "live-rm-1".into(),
                handle: "agy-acp".into(),
                display_name: "Antigravity (ACP)".into(),
                adapter_type: adapter::CLI_ACP.into(),
                model: None,
                reasoning: None,
                write_mode: WriteMode::ReadOnly,
                system_prompt: String::new(),
                external_session_id: ext_sid.map(str::to_string),
                adapter_config: json!({
                    "preset": "agy-acp",
                    "bin_path": agy_bin,
                }),
                capabilities: json!({}),
                status: AgentStatus::Idle,
                last_seen_seq: 0,
                fallback_models: None,
            },
            room_id: "live-rm-1".into(),
            chain_id: "live-ch-1".into(),
            cwd: "H:\\agora".into(),
            prompt: prompt.into(),
            image_path: None,
            max_turns: 4,
            run_budget_secs: 60,
            idle_timeout_secs: 45,
            tool_idle_timeout_secs: 60,
            timeout_action: TimeoutAction::HardAbort,
            anti_sycophancy: false,
            cold_start_fallback_prompt: None,
        };

        // Turn 1
        let (tx1, mut rx1) = mpsc::unbounded_channel();
        let (_c1, crx1) = watch::channel(false);
        runner
            .run(make_req("Reply with exactly: LIVE_ACP_TURN_1", None), tx1, crx1)
            .await
            .unwrap();
        let mut sid = None;
        let mut reply1 = String::new();
        while let Ok(ev) = rx1.try_recv() {
            match ev {
                AgentEvent::SessionId { session_id } => sid = Some(session_id),
                AgentEvent::FinalReply { summary, .. } => reply1 = summary,
                AgentEvent::Error { message } => panic!("Turn 1 error: {message}"),
                _ => {}
            }
        }
        let sid = sid.expect("Turn 1 must return session_id");
        assert!(reply1.contains("LIVE_ACP_TURN_1"), "reply1={reply1}");

        // Turn 2 on SAME warm persistent process (no new SessionId emitted!)
        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let (_c2, crx2) = watch::channel(false);
        runner
            .run(
                make_req(
                    "Reply with exactly: LIVE_ACP_TURN_2 (and remember what I asked in Turn 1)",
                    Some(&sid),
                ),
                tx2,
                crx2,
            )
            .await
            .unwrap();
        let mut emitted_new_sid = false;
        let mut reply2 = String::new();
        let mut usage_src = String::new();
        while let Ok(ev) = rx2.try_recv() {
            match ev {
                AgentEvent::SessionId { .. } => emitted_new_sid = true,
                AgentEvent::FinalReply { summary, .. } => reply2 = summary,
                AgentEvent::Usage { source, .. } => usage_src = source,
                AgentEvent::Error { message } => panic!("Turn 2 error: {message}"),
                _ => {}
            }
        }
        assert!(!emitted_new_sid, "Turn 2 should reuse warm in-memory ACP process without respawn");
        assert!(reply2.contains("LIVE_ACP_TURN_2"), "reply2={reply2}");
        assert_eq!(usage_src, "acp_exact");

        runner.shutdown_all();
    }
}
