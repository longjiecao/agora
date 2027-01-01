//! Agora Core Hub — orchestrates group-chat routing, Lead/Peer state machines,
//! configurable auto-hop limits, Mode A MCP `board_listen` wake-ups, concurrent
//! Hermes CLI workers, Git Worktree lifecycle, and real-time UI broadcasts.

use crate::assets;
use crate::db::{Db, McpServerRecord, PendingTurnRecord, QueuedTurnRecord, SkillRecord};
use crate::mesh::{MeshFrame, MeshRegistry};
use crate::models::*;
use crate::proc::hidden_tokio_command;
use crate::runner::{AgentEvent, AgentRunner, RunRequest};
use crate::runners::acp::AcpRunner;
use crate::runners::generic_cli::GenericCliRunner;
use crate::runners::hermes::HermesCliRunner;
use crate::runners::http_openai::HttpOpenAiRunner;
use crate::turn_classifier::{self, TurnClassification};
use crate::worktree::{self, CheckpointInfo, MergeOutcome, MergePrecheck, MergeStrategy, WorktreeDiff};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{error, info, warn};

const PROTOCOL_VERSION: &str = "2025-03-26";
/// Heartbeat TTL covering a 10-minute `board_listen` window + buffer (legacy bridges).
const MCP_PRESENCE_TTL: std::time::Duration = std::time::Duration::from_secs(660);
/// Process-level Bridge heartbeat TTL (bridge pings every 30s -> 90s = 3x tolerance).
const MCP_BRIDGE_TTL: std::time::Duration = std::time::Duration::from_secs(90);
/// Extended `working` TTL while an independent Bridge process heartbeat is alive (30 min).
const MCP_BRIDGE_WORKING_TTL: std::time::Duration = std::time::Duration::from_secs(1800);
/// Maximum user-queued follow-up messages allowed per busy agent.
pub const MAX_QUEUED_PER_AGENT: usize = 3;

/// Hard wall-clock cap for the read-only `/compact` summarizer side-channel call.
pub const COMPACT_TIMEOUT_SECS: u64 = 45;
/// Maximum characters of transcript fed to the summarizer prompt.
pub const COMPACT_INPUT_CHAR_BUDGET: usize = 24_000;
/// Maximum characters of the deterministic fallback compact summary.
pub const COMPACT_FALLBACK_CHAR_LIMIT: usize = 1_500;

/// Outcome of an AI-driven public Skill distillation from multi-turn room chat (R-33).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DistillSkillOutcome {
    pub name: String,
    pub markdown: String,
    /// "llm" (sidebar rank #1 runnable CLI/ACP/HTTP) | "fallback" (deterministic template)
    pub mode: String,
    pub summarizer_handle: Option<String>,
    pub summarizer_model: Option<String>,
    pub message_count: usize,
}

/// Outcome of an AI-driven room rolling-context summarization (R-32).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextSummaryOutcome {
    pub room: Room,
    pub summary: String,
    /// "llm" (sidebar rank #1 runnable CLI/ACP/HTTP) | "fallback" (deterministic rule extractor)
    pub mode: String,
    pub summarizer_handle: Option<String>,
    pub summarizer_model: Option<String>,
    pub message_count: usize,
}

/// RAII re-entry guard for `AgoraHub::summarizing_rooms`.
struct SummarizeRoomGuard {
    hub: Arc<AgoraHub>,
    room_id: String,
}
impl Drop for SummarizeRoomGuard {
    fn drop(&mut self) {
        self.hub
            .summarizing_rooms
            .lock()
            .unwrap()
            .remove(&self.room_id);
    }
}

/// Outcome of a manual `/compact` call (returned to UI / IPC callers).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactOutcome {
    pub room: Room,
    pub summary: String,
    /// "llm" (read-only CLI/ACP summarizer) | "fallback" (deterministic rule extractor)
    pub mode: String,
    pub compacted_count: usize,
    pub compacted_before_seq: i64,
    pub summarizer_handle: Option<String>,
    pub has_online_mcp: bool,
    pub message: Message,
}

/// RAII re-entry guard for `AgoraHub::compacting_rooms`.
struct CompactRoomGuard {
    hub: Arc<AgoraHub>,
    room_id: String,
}
impl Drop for CompactRoomGuard {
    fn drop(&mut self) {
        self.hub
            .compacting_rooms
            .lock()
            .unwrap()
            .remove(&self.room_id);
    }
}

fn push_unique(list: &mut Vec<String>, item: &str, cap: usize) {
    let t = item.trim();
    if t.is_empty() || list.len() >= cap {
        return;
    }
    if list.iter().any(|x| x == t) {
        return;
    }
    list.push(t.to_string());
}

struct ActiveRunHandle {
    run_id: String,
    cancel_tx: watch::Sender<bool>,
    /// True when cancelled by mid-task steering (suppresses fake `[异常]` cancel bubble).
    steered: Arc<AtomicBool>,
}

/// Shared payload for a queued follow-up so multiple busy agents commit ONE human bubble
/// (by whichever finishes first) instead of duplicating user messages.
struct SharedQueuedPayload {
    id: String,
    room_id: String,
    text: String,
    image_path: Option<String>,
    reply_to_id: Option<String>,
    mentions: Vec<String>,
    posted_msg_id: Mutex<Option<String>>,
    chain_id: Mutex<Option<String>>,
    created_at: i64,
}

struct QueuedTurn {
    shared: Arc<SharedQueuedPayload>,
    target_handle: String,
    /// When set (e.g. AI-to-AI handoff), dispatch this prompt text instead of `shared.text`.
    prompt_override: Option<String>,
    is_handoff: bool,
}

#[derive(Debug, Clone)]
pub struct ContextStats {
    pub mode: &'static str,
    pub pinned_chars: usize,
    pub summary_chars: usize,
    pub history_count: usize,
    pub history_chars: usize,
    pub quoted_count: usize,
    pub delivered_seq: i64,
    pub history_file_hint: bool,
}

/// Real-time events pushed to the Tauri desktop UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubEvent {
    RoomUpdated { room_id: String },
    AgentStatusChanged { room_id: String, agent_handle: String, status: AgentStatus, label: String },
    MessageAdded { room_id: String, message: Message },
    MessageUpdated { room_id: String, message_id: String },
    ToolTrace { room_id: String, agent_handle: String, tool: String, summary: String },
    TextDelta { room_id: String, agent_handle: String, text: String },
    WorktreeUpdated { room_id: String },
    UsageUpdated { summary: UsageSummary },
    NodesUpdated,
    LogEntry { entry: crate::log_bus::LogEntry },
}

/// Tracks Wave 1 independent replies in a multi-agent Roundtable chain so Wave 2
/// automatic cross-examination fires once every online participant has stated their opening stance.
struct RoundtableWave {
    room_id: String,
    /// Ordered handles of Wave 1 participants.
    participants: Vec<String>,
    /// Completed Wave 1 replies in finish order: `(handle, msg_id, summary_text)`.
    /// The earliest finisher (`completed[0]`) opens Wave 2 so the last Wave 1 speaker
    /// never emits two consecutive bubbles back-to-back.
    completed: Vec<(String, String, String)>,
}

/// Metadata attached when a turn runs via an automatic fallback model (R-31).
#[derive(Debug, Clone)]
struct FallbackUsedMeta {
    from_model: Option<String>,
    to_model: String,
    primary_invalid: bool,
    promoted_primary: bool,
}

/// Execution continuity metadata carried across auto-retries and fallback model switches (R-31).
#[derive(Debug, Clone, Default)]
struct DispatchMeta {
    retry_attempt: u8,
    tried_models: Vec<String>,
    fallback_used: Option<FallbackUsedMeta>,
    role_label: Option<String>,
}

/// Parked failed turn awaiting manual Retry, Model Switch, or Peer Transfer (R-31).
#[derive(Debug, Clone)]
struct PendingTurn {
    id: String,
    room_id: String,
    agent_handle: String,
    chain_id: String,
    prompt: String,
    image_path: Option<String>,
    trigger_msg_id: Option<String>,
    reply_to_id: Option<String>,
    role_label: String,
    outcome: TurnOutcome,
    error_message: String,
    failed_model: Option<String>,
    created_at: i64,
}

/// Tracks continuous Worker-Reviewer auto-review cycles per chain (R-31).
#[derive(Debug, Clone)]
struct ReviewLoopState {
    room_id: String,
    worker_handle: String,
    reviewer_handle: String,
    rounds_in_cycle: u8,
    total_rounds: u8,
    last_diff_sig: Option<String>,
    no_progress_streak: u8,
}

const REVIEW_HARD_CEILING_ROUNDS: u8 = 12;

pub struct AgoraHub {
    pub db: Arc<Db>,
    pub hermes: Arc<HermesCliRunner>,
    pub generic_cli: Arc<GenericCliRunner>,
    pub acp: Arc<AcpRunner>,
    pub http_openai: Arc<HttpOpenAiRunner>,
    pub mesh: Arc<MeshRegistry>,
    pub events: broadcast::Sender<HubEvent>,
    /// Active cancel signals keyed by `"{room_id}:{agent_handle}"` -> `ActiveRunHandle`.
    /// Storing `run_id` + `steered` prevents an older exiting run from removing a newer steered run's
    /// cancel handle, flipping it back to `Idle`, or posting a fake `[异常]` cancellation bubble.
    cancels: Mutex<HashMap<String, ActiveRunHandle>>,
    /// Pending `board_listen` waiters keyed by `agent_handle` (e.g. `"agy"`).
    listen_waiters: Mutex<HashMap<String, Vec<oneshot::Sender<Value>>>>,
    /// Queued mentions for MCP clients that weren't actively listening yet.
    mcp_inbox: Mutex<HashMap<String, Vec<Value>>>,
    /// Last-seen heartbeat per MCP client handle (online presence, 0-token).
    mcp_presence: Mutex<HashMap<String, std::time::Instant>>,
    /// Last-seen MCP `initialize` / `tools/list` handshake per handle (legacy fallback).
    mcp_handshakes: Mutex<HashMap<String, std::time::Instant>>,
    /// Active independent `agora-mcp-bridge` process heartbeats: `handle -> { bridge_id -> last_seen }`.
    /// Supports multiple IDE windows sharing one handle without false offline clobbering.
    mcp_bridges: Mutex<HashMap<String, HashMap<String, std::time::Instant>>>,
    /// Active `chain_id` per room so follow-ups stay linked.
    active_chains: Mutex<HashMap<String, String>>,
    /// Active `chain_id` per `"{room_id}:{agent_handle}"` so steer/board_post/escalate stay on the right chain.
    agent_chains: Mutex<HashMap<String, String>>,
    /// Per-agent FIFO follow-up queue keyed by `"{room_id}:{agent_handle}"` (Option 2: queue instead of killing busy runs).
    pending_followups: Mutex<HashMap<String, VecDeque<QueuedTurn>>>,
    /// Active Wave 1 roundtable barriers keyed by `chain_id` (R-21B automatic cross-examination).
    roundtable_waves: Mutex<HashMap<String, RoundtableWave>>,
    /// Parked failed turns keyed by `"{room_id}:{agent_handle_lower}"` (R-31 failure continuity).
    pending_turns: Mutex<HashMap<String, PendingTurn>>,
    /// In-flight backoff retry sleep cancellers keyed by `"{room_id}:{agent_handle_lower}"` with generation token.
    retry_timers: Mutex<HashMap<String, (u64, watch::Sender<bool>)>>,
    /// Monotonic generation counter preventing stale cancelled timers from clobbering newer runs.
    retry_timer_gen: AtomicU64,
    /// Active Worker-Reviewer auto-review loops keyed by `chain_id` (R-31).
    review_loops: Mutex<HashMap<String, ReviewLoopState>>,
    /// Remembers who last reviewed/delegated to `"{room_id}:{worker_handle_lower}"` -> `reviewer_handle_lower`.
    delegator_by_turn: Mutex<HashMap<String, String>>,
    /// Room-level `/compact` re-entry guard (prevents double-click concurrent compactions).
    compacting_rooms: Mutex<HashSet<String>>,
    /// Room-level AI rolling-summary re-entry guard (R-32).
    summarizing_rooms: Mutex<HashSet<String>>,
    /// Count of valid substantive messages since the last AI rolling summary per room (R-32).
    substantive_since_summary: Mutex<HashMap<String, usize>>,
    /// Monotonic clear epoch per room so in-flight AI summaries / compactions never write back stale text after clear.
    room_clear_epoch: Mutex<HashMap<String, u64>>,
    /// Daily soft cost cap in USD (configurable via `AGORA_DAILY_COST_LIMIT`).
    pub daily_cost_limit: f64,
}

/// Detect required dev toolchains from repository marker files.
pub fn detect_project_required_toolchains(repo_path: &str) -> Vec<&'static str> {
    let p = std::path::Path::new(repo_path);
    let mut req = Vec::new();
    if p.join("Cargo.toml").is_file() {
        req.push("rust");
    }
    if p.join("package.json").is_file() {
        req.push("node");
    }
    if p.join("pyproject.toml").is_file() || p.join("requirements.txt").is_file() {
        req.push("python");
    }
    if p.join("go.mod").is_file() {
        req.push("go");
    }
    if p.join("pom.xml").is_file() || p.join("build.gradle").is_file() {
        req.push("java");
    }
    req
}

fn is_boilerplate_line(line: &str) -> bool {
    let t = line.trim();
    if t.is_empty() {
        return true;
    }
    let clean = t.trim_matches(|c: char| matches!(c, '。' | '！' | '!' | '：' | ':' | '，' | ',' | '.' | ' '));
    matches!(
        clean,
        "好的" | "收到" | "明白" | "了解" | "排查完了" | "检查完了" | "开始排查" | "我来看看" | "OK" | "ok"
    )
}

/// Returns true if `summary` looks like an AI-generated structured summary so 0-token line
/// slicing won't clobber it while `auto_summary_enabled` is on.
fn is_ai_structured_summary(summary: &str) -> bool {
    let t = summary.trim();
    t.starts_with("### ") || t.starts_with("## ") || t.starts_with("【") || t.contains("【当前目标】")
}

/// Parse `[propose_rule: ...]` directives from an agent reply, returning `(cleaned_text, rules)`.
pub fn extract_proposed_rules(text: &str) -> (String, Vec<String>) {
    let mut rules: Vec<String> = Vec::new();
    let mut kept_lines: Vec<&str> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        let rest_opt = if lower.starts_with("[propose_rule:") && trimmed.ends_with(']') {
            Some(&trimmed[14..trimmed.len() - 1])
        } else if lower.starts_with("[propose_rule：") && trimmed.ends_with(']') {
            // `：` is 3 bytes in UTF-8, `[propose_rule` is 13 bytes
            Some(&trimmed[16..trimmed.len() - 1])
        } else {
            None
        };
        if let Some(raw_rule) = rest_opt {
            let clean = raw_rule.trim();
            if !clean.is_empty() && rules.len() < 3 && !rules.iter().any(|r| r == clean) {
                rules.push(clean.to_string());
            }
            continue;
        }
        kept_lines.push(line);
    }
    if rules.is_empty() {
        return (text.to_string(), rules);
    }
    (kept_lines.join("\n").trim().to_string(), rules)
}

/// Parse `[refresh_review_budget]` standalone directive lines and strip them from displayed text.
pub fn extract_refresh_review_budget(text: &str) -> (String, bool) {
    let mut found = false;
    let mut kept: Vec<&str> = Vec::new();
    for line in text.lines() {
        if line.trim().eq_ignore_ascii_case("[refresh_review_budget]") {
            found = true;
            continue;
        }
        kept.push(line);
    }
    if !found {
        return (text.to_string(), false);
    }
    (kept.join("\n").trim().to_string(), true)
}

/// Compact a new human goal or agent reply into a bounded 5-entry room rolling summary (0 extra LLM tokens).
fn update_rolling_summary_text(prev: &str, sender: &str, body: &str) -> String {
    let non_empty: Vec<&str> = body
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with("```"))
        .collect();
    let first_meaningful = non_empty
        .iter()
        .copied()
        .find(|l| !is_boilerplate_line(l))
        .or_else(|| non_empty.first().copied())
        .unwrap_or("");
    let snippet: String = first_meaningful.chars().take(110).collect();
    if snippet.is_empty() {
        return prev.to_string();
    }
    let mut lines: Vec<String> = prev
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    let prefix = if sender == SENDER_HUMAN {
        format!("- [需求] @human: {snippet}")
    } else {
        format!("- @{sender}: {snippet}")
    };
    lines.push(prefix);
    if lines.len() > 5 {
        lines = lines.split_off(lines.len() - 5);
    }
    lines.join("\n")
}

impl AgoraHub {
    pub fn new(db: Arc<Db>) -> Arc<Self> {
        let (events, _) = broadcast::channel(1024);
        let limit = std::env::var("AGORA_DAILY_COST_LIMIT")
            .ok()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(50.0);

        // Crash recovery on startup
        if let Ok((r, a)) = db.recover_interrupted_on_startup() {
            if r > 0 || a > 0 {
                info!("crash recovery: marked {r} rooms interrupted, {a} agents idle");
            }
        }

        let mesh = MeshRegistry::new();
        mesh.attach_db(Arc::clone(&db));
        let hub = Arc::new(Self {
            db,
            hermes: Arc::new(HermesCliRunner::default()),
            generic_cli: Arc::new(GenericCliRunner),
            acp: Arc::new(AcpRunner::new()),
            http_openai: Arc::new(HttpOpenAiRunner::default()),
            mesh,
            events,
            cancels: Mutex::new(HashMap::new()),
            listen_waiters: Mutex::new(HashMap::new()),
            mcp_inbox: Mutex::new(HashMap::new()),
            mcp_presence: Mutex::new(HashMap::new()),
            mcp_handshakes: Mutex::new(HashMap::new()),
            mcp_bridges: Mutex::new(HashMap::new()),
            active_chains: Mutex::new(HashMap::new()),
            agent_chains: Mutex::new(HashMap::new()),
            pending_followups: Mutex::new(HashMap::new()),
            roundtable_waves: Mutex::new(HashMap::new()),
            pending_turns: Mutex::new(HashMap::new()),
            retry_timers: Mutex::new(HashMap::new()),
            retry_timer_gen: AtomicU64::new(1),
            review_loops: Mutex::new(HashMap::new()),
            delegator_by_turn: Mutex::new(HashMap::new()),
            compacting_rooms: Mutex::new(HashSet::new()),
            summarizing_rooms: Mutex::new(HashSet::new()),
            substantive_since_summary: Mutex::new(HashMap::new()),
            room_clear_epoch: Mutex::new(HashMap::new()),
            daily_cost_limit: limit,
        });
        hub.restore_persisted_queues();
        hub.restore_persisted_pending_turns();
        hub
    }

    /// Restore persisted failed-turn rescue records on startup so Retry / Switch / Transfer buttons
    /// remain live across desktop restarts (P1 #6).
    fn restore_persisted_pending_turns(&self) {
        let rows = match self.db.list_all_pending_turns() {
            Ok(r) => r,
            Err(e) => {
                warn!("读取持久化挂起失败轮次失败: {e}");
                return;
            }
        };
        if rows.is_empty() {
            return;
        }
        let mut map = self.pending_turns.lock().unwrap();
        let count = rows.len();
        for r in rows {
            let key = format!("{}:{}", r.room_id, r.agent_handle.to_ascii_lowercase());
            map.insert(
                key,
                PendingTurn {
                    id: r.id,
                    room_id: r.room_id,
                    agent_handle: r.agent_handle,
                    chain_id: r.chain_id,
                    prompt: r.prompt,
                    image_path: r.image_path,
                    trigger_msg_id: r.trigger_msg_id,
                    reply_to_id: r.reply_to_id,
                    role_label: r.role_label,
                    outcome: TurnOutcome::parse(&r.outcome),
                    error_message: r.error_message,
                    failed_model: r.failed_model,
                    created_at: r.created_at,
                },
            );
        }
        info!("已恢复 {count} 条挂起失败轮次（跨重启可继续重试或转交）");
    }

    /// Single guarded helper for mechanical 0-token rolling summary updates (P0 #1).
    /// NEVER overwrites an AI-structured summary regardless of `auto_summary_enabled`!
    fn maybe_update_mechanical_summary(&self, room_id: &str, sender: &str, body: &str) {
        let Ok(Some(cur_room)) = self.db.get_room(room_id) else {
            return;
        };
        if !cur_room.rolling_summary.trim().is_empty()
            && is_ai_structured_summary(&cur_room.rolling_summary)
        {
            return;
        }
        let next_sum = update_rolling_summary_text(&cur_room.rolling_summary, sender, body);
        let _ = self.db.update_room_summary(room_id, &next_sum);
    }

    /// Rebuild the in-memory follow-up queue from persisted rows on startup so a crash or
    /// normal close never silently drops a user message that was waiting behind a busy agent.
    fn restore_persisted_queues(&self) {
        let rows = match self.db.list_all_queued_turns() {
            Ok(r) => r,
            Err(e) => {
                warn!("读取持久化待续跑队列失败: {e}");
                return;
            }
        };
        if rows.is_empty() {
            return;
        }
        let mut map = self.pending_followups.lock().unwrap();
        // Re-share ONE payload Arc per message id so the single-commit guarantee survives restart.
        let mut shared_by_id: HashMap<String, Arc<SharedQueuedPayload>> = HashMap::new();
        let mut restored = 0usize;
        for row in rows {
            // AI-to-AI handoffs are transient routing: their originating run is dead after
            // restart, so skip them and restore only user follow-ups.
            if row.is_handoff {
                continue;
            }
            let shared = shared_by_id
                .entry(row.id.clone())
                .or_insert_with(|| {
                    Arc::new(SharedQueuedPayload {
                        id: row.id.clone(),
                        room_id: row.room_id.clone(),
                        text: row.text.clone(),
                        image_path: row.image_path.clone(),
                        reply_to_id: row.reply_to_id.clone(),
                        mentions: row.mentions.clone(),
                        posted_msg_id: Mutex::new(row.posted_msg_id.clone()),
                        chain_id: Mutex::new(row.chain_id.clone()),
                        created_at: row.created_at,
                    })
                })
                .clone();
            let key = format!("{}:{}", row.room_id, row.target_handle);
            map.entry(key).or_default().push_back(QueuedTurn {
                shared,
                target_handle: row.target_handle,
                prompt_override: row.prompt_override,
                is_handoff: false,
            });
            restored += 1;
        }
        if restored > 0 {
            info!("已恢复 {restored} 条待续跑排队消息（跨重启不丢失）");
        }
    }

    pub fn emit(&self, ev: HubEvent) {
        let _ = self.events.send(ev);
    }

    pub fn today_str() -> String {
        // Local date approximation without extra chrono dependency; offset defaults to UTC+8
        // and is configurable via `AGORA_TZ_OFFSET_SECONDS`.
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
            + local_tz_offset_secs();
        let days = secs.div_euclid(86400);
        // Civil date from days since 1970-01-01 (Howard Hinnant algorithm)
        let z = days + 719468;
        let era = z.div_euclid(146097);
        let doe = z - era * 146097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
        let y = yoe + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = if m <= 2 { y + 1 } else { y };
        format!("{y:04}-{m:02}-{d:02}")
    }

    /// Create a room for a local Git repo and smartly seed ONLY detected local CLI agents
    /// (Hermes / Claude Code / Codex / Gemini CLI / OpenCode / Aider) as ready-to-run primary
    /// members. External GUI IDEs (Antigravity / Cursor / WorkBuddy / QCode) are added on demand
    /// when injected via the GUI IDE detector so new rooms work immediately with zero manual setup.
    pub fn create_room_with_defaults(&self, name: &str, repo_path: &str) -> Result<Room> {
        let trimmed_repo = repo_path.trim().to_string();
        let base_branch = if !trimmed_repo.is_empty() && worktree::is_git_repo(&trimmed_repo) {
            worktree::current_branch(&trimmed_repo).unwrap_or_default()
        } else {
            String::new()
        };
        let default_hops = self
            .db
            .get_collab_policy_defaults()
            .unwrap_or_default()
            .max_auto_hops;
        let room = Room {
            id: new_id(),
            name: name.trim().to_string(),
            repo_path: trimmed_repo,
            base_branch,
            collab_mode: CollabMode::Peer,
            lead_agent_id: None,
            // Inherits global default (-1 = unlimited roundtable debate rounds).
            max_auto_hops: default_hops,
            anti_sycophancy: false,
            roundtable_all: true,
            rolling_summary: String::new(),
            pinned_context: String::new(),
            compact_summary: String::new(),
            compacted_before_seq: 0,
            cold_start_context_limit: 8,
            run_budget_secs: DEFAULT_RUN_BUDGET_SECS,
            verify_command: String::new(),
            worktree_env_files: vec![".env".to_string(), ".env.local".to_string()],
            local_only: false,
            policy_overrides: RoomPolicyOverrides::default(),
            status: RoomStatus::Idle,
            created_at: now_ms(),
        };
        self.db.create_room(&room)?;

        let detected = crate::runners::generic_cli::detect_installed_harnesses();
        let mut first_lead_id: Option<String> = None;

        // Strictly 1:1 seed ONLY actually detected local CLI agents (no hardcoded fake members).
        for h in detected.iter().filter(|h| h.available) {
            let aid = new_id();
            if first_lead_id.is_none() {
                first_lead_id = Some(aid.clone());
            }
            let (adapter_type, adapter_config) = if h.adapter_type == adapter::CLI_HERMES
                || h.id == "hermes"
            {
                (
                    adapter::CLI_HERMES.to_string(),
                    json!({ "bin_path": h.bin_path, "session_source": "tool" }),
                )
            } else if h.adapter_type == adapter::CLI_ACP {
                (
                    adapter::CLI_ACP.to_string(),
                    json!({ "preset": h.id, "bin_path": h.bin_path }),
                )
            } else {
                (
                    adapter::CLI_GENERIC.to_string(),
                    json!({ "preset": h.id, "bin_path": h.bin_path }),
                )
            };
            let _ = self.db.upsert_agent(&Agent {
                id: aid,
                room_id: room.id.clone(),
                handle: h.id.clone(),
                display_name: h.display_name.clone(),
                adapter_type,
                model: None,
                reasoning: None,
                write_mode: WriteMode::Direct,
                system_prompt: String::new(),
                external_session_id: None,
                adapter_config,
                capabilities: json!({ "kind": "cli", "harness": h.id }),
                status: AgentStatus::Idle,
                last_seen_seq: 0,
                fallback_models: None,
            });
        }

        if let Some(lid) = first_lead_id {
            let _ = self.db.update_room_settings(
                &room.id,
                CollabMode::Peer,
                Some(&lid),
                room.max_auto_hops,
                false,
                &room.worktree_env_files,
            );
        }

        let saved = self.db.get_room(&room.id)?.unwrap_or(room);
        self.emit(HubEvent::RoomUpdated {
            room_id: saved.id.clone(),
        });
        Ok(saved)
    }

    /// Bind or change a workspace's local directory at any time (upgrades free-discussion
    /// rooms to folder/Git coding rooms while preserving full chat history).
    pub fn update_room_repo_path(&self, room_id: &str, repo_path: &str) -> Result<Room> {
        let trimmed = repo_path.trim().to_string();
        let base_branch = if !trimmed.is_empty() && worktree::is_git_repo(&trimmed) {
            worktree::current_branch(&trimmed).unwrap_or_default()
        } else {
            String::new()
        };
        self.db
            .update_room_repo_path(room_id, &trimmed, &base_branch)?;
        // Changing room cwd invalidates existing CLI `--in` sessions; reset cleanly
        // (both DB cursor and in-memory ACP slot pool).
        let _ = self.reset_room_sessions(room_id);
        let saved = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        self.emit(HubEvent::RoomUpdated {
            room_id: saved.id.clone(),
        });
        Ok(saved)
    }

    /// Safe isolated scratch directory used as CLI `cwd` for free-discussion workspaces
    /// that haven't bound a local repository yet.
    fn room_sandbox_dir(room_id: &str) -> String {
        let base = std::env::var("APPDATA")
            .or_else(|_| std::env::var("USERPROFILE"))
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| ".".to_string());
        let dir = std::path::PathBuf::from(base)
            .join("agora")
            .join("workspaces")
            .join(room_id);
        let _ = std::fs::create_dir_all(&dir);
        dir.to_string_lossy().to_string()
    }

    /// Per-room plaintext Markdown transcript allowing newly-joined local CLI agents
    /// to grep/read earlier history on demand without bloating every prompt.
    pub fn room_history_file(room_id: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(Self::room_sandbox_dir(room_id)).join("chat_history.md")
    }

    fn append_room_history(&self, room_id: &str, msg: &Message) {
        if msg.msg_type == MsgType::StatusCapsule || msg.sender_handle == SENDER_SYSTEM {
            return;
        }
        let seq = self.db.get_message_seq(&msg.id).ok().flatten().unwrap_or(0);
        let path = Self::room_history_file(room_id);
        let secs = (msg.created_at / 1000) + local_tz_offset_secs();
        let rem = secs.rem_euclid(86_400);
        let hh = rem / 3600;
        let mm = (rem % 3600) / 60;
        let ss = rem % 60;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            let _ = writeln!(
                f,
                "### [#{seq}] {hh:02}:{mm:02}:{ss:02} @{}\n{}\n",
                msg.sender_handle,
                msg.summary_text.trim()
            );
        }
    }

    fn clear_room_history(room_id: &str) {
        let path = Self::room_history_file(room_id);
        let _ = std::fs::remove_file(path);
    }

    fn has_live_mcp_listener(&self, handle: &str) -> bool {
        let key = handle.trim().to_ascii_lowercase();
        let map = self.listen_waiters.lock().unwrap();
        map.get(&key)
            .map(|q| q.iter().any(|tx| !tx.is_closed()))
            .unwrap_or(false)
    }

    fn has_live_mcp_bridge(&self, handle: &str) -> bool {
        let key = handle.trim().to_ascii_lowercase();
        let now = std::time::Instant::now();
        let bridges = self.mcp_bridges.lock().unwrap();
        bridges
            .get(&key)
            .map(|m| m.values().any(|t| now.duration_since(*t) < MCP_BRIDGE_TTL))
            .unwrap_or(false)
    }

    /// Truthful 4-state presence for external GUI IDE (`mcp_client`) members:
    /// - `"listening"`: actively blocked inside `board_listen` right now (instant wakeup)
    /// - `"working"`: processing a delivered task (up to 30m while Bridge process heartbeat is alive,
    ///   or 11m fallback for legacy bridges without independent heartbeat)
    /// - `"connected"`: IDE bridge process is alive (90s heartbeat TTL) or legacy handshake seen
    /// - `"offline"`: no live bridge, no live listener, and no recent legacy handshake
    pub fn mcp_presence_states(&self, agents: &[Agent]) -> HashMap<String, String> {
        let now = std::time::Instant::now();
        let presence = self.mcp_presence.lock().unwrap();
        let handshakes = self.mcp_handshakes.lock().unwrap();
        let bridges = self.mcp_bridges.lock().unwrap();
        let handshake_ttl = std::time::Duration::from_secs(12 * 3600);
        let mut out = HashMap::new();
        for a in agents {
            if a.adapter_type != adapter::MCP_CLIENT {
                continue;
            }
            let h = a.handle.trim().to_ascii_lowercase();
            let bridge_entry = bridges.get(&h);
            let bridge_alive = bridge_entry
                .map(|m| m.values().any(|t| now.duration_since(*t) < MCP_BRIDGE_TTL))
                .unwrap_or(false);
            // If this handle ever used a heartbeat-capable bridge, trust the 90s bridge TTL
            // instead of keeping a stale 12h handshake alive after IDE exit.
            let uses_bridge_hb = bridge_entry.is_some();
            let working_ttl = if bridge_alive {
                MCP_BRIDGE_WORKING_TTL
            } else if uses_bridge_hb {
                // Bridge process is gone -> immediately drop stale Working state
                std::time::Duration::ZERO
            } else {
                MCP_PRESENCE_TTL
            };
            let state = if self.has_live_mcp_listener(&h) {
                "listening"
            } else if matches!(a.status, AgentStatus::Working | AgentStatus::Thinking)
                && !working_ttl.is_zero()
                && presence
                    .get(&h)
                    .map(|t| now.duration_since(*t) < working_ttl)
                    .unwrap_or(false)
            {
                "working"
            } else if bridge_alive
                || (!uses_bridge_hb
                    && handshakes
                        .get(&h)
                        .map(|t| now.duration_since(*t) < handshake_ttl)
                        .unwrap_or(false))
            {
                "connected"
            } else {
                "offline"
            };
            out.insert(a.handle.clone(), state.to_string());
        }
        out
    }

    /// Backwards-compatible list of handles that are actively listening or actively working.
    pub fn list_online_mcp_handles(&self) -> Vec<String> {
        let map = self.listen_waiters.lock().unwrap();
        let mut out: Vec<String> = map
            .iter()
            .filter(|(_, q)| q.iter().any(|tx| !tx.is_closed()))
            .map(|(h, _)| h.clone())
            .collect();
        out.sort();
        out
    }

    fn is_mcp_busy_online(&self, agent: &Agent) -> bool {
        let h = agent.handle.trim().to_ascii_lowercase();
        if !matches!(agent.status, AgentStatus::Working | AgentStatus::Thinking) {
            return false;
        }
        let now = std::time::Instant::now();
        let (uses_bridge_hb, bridge_alive) = {
            let bridges = self.mcp_bridges.lock().unwrap();
            match bridges.get(&h) {
                Some(m) => (true, m.values().any(|t| now.duration_since(*t) < MCP_BRIDGE_TTL)),
                None => (false, false),
            }
        };
        let working_ttl = if bridge_alive {
            MCP_BRIDGE_WORKING_TTL
        } else if uses_bridge_hb {
            return false;
        } else {
            MCP_PRESENCE_TTL
        };
        self.mcp_presence
            .lock()
            .unwrap()
            .get(&h)
            .map(|t| now.duration_since(*t) < working_ttl)
            .unwrap_or(false)
    }

    fn touch_mcp_bridge(&self, handle: &str, bridge_id: &str) {
        let h = handle.trim().to_ascii_lowercase();
        let bid = bridge_id.trim();
        if h.is_empty() || bid.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let became_online = {
            let mut bridges = self.mcp_bridges.lock().unwrap();
            let entry = bridges.entry(h.clone()).or_default();
            let was_alive = entry.values().any(|t| now.duration_since(*t) < MCP_BRIDGE_TTL);
            entry.retain(|_, t| now.duration_since(*t) < MCP_BRIDGE_TTL);
            entry.insert(bid.to_string(), now);
            !was_alive
        };
        if became_online {
            info!(target: "agora_core::hub", "[MCP] 检测到 @{h} Bridge 进程上线 (id={bid})");
            self.emit(HubEvent::NodesUpdated);
        }
    }

    fn remove_mcp_bridge(&self, handle: &str, bridge_id: &str) {
        let h = handle.trim().to_ascii_lowercase();
        let bid = bridge_id.trim();
        if h.is_empty() || bid.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let all_gone = {
            let mut bridges = self.mcp_bridges.lock().unwrap();
            if let Some(entry) = bridges.get_mut(&h) {
                entry.remove(bid);
                entry.retain(|_, t| now.duration_since(*t) < MCP_BRIDGE_TTL);
                entry.is_empty()
            } else {
                false
            }
        };
        if all_gone {
            info!(target: "agora_core::hub", "[MCP] @{h} 所有 Bridge 进程已退出，立即切换为离线");
            if let Ok(rooms) = self.db.list_rooms() {
                for r in rooms {
                    if let Ok(Some(a)) = self.db.get_agent_by_handle(&r.id, &h) {
                        if matches!(a.status, AgentStatus::Working | AgentStatus::Thinking) {
                            let _ = self.db.update_agent_status(&a.id, AgentStatus::Idle);
                            self.emit(HubEvent::AgentStatusChanged {
                                room_id: r.id.clone(),
                                agent_handle: h.clone(),
                                status: AgentStatus::Idle,
                                label: "离线".into(),
                            });
                            self.reconcile_room_status(&r.id);
                        }
                    }
                }
            }
            self.emit(HubEvent::NodesUpdated);
        }
    }

    /// Immediately cancel active `board_listen` waiters and reset any `Working`/`Thinking`
    /// status back to `Idle` when the IDE sends MCP `notifications/cancelled` -> `agora/cancelled`.
    fn cancel_mcp_client(&self, handle: &str) {
        let h = handle.trim().to_ascii_lowercase();
        if h.is_empty() {
            return;
        }
        let had_waiter = {
            let mut waiters = self.listen_waiters.lock().unwrap();
            waiters.remove(&h).map(|q| !q.is_empty()).unwrap_or(false)
        };
        let mut reset_any = false;
        if let Ok(rooms) = self.db.list_rooms() {
            for r in rooms {
                if let Ok(Some(a)) = self.db.get_agent_by_handle(&r.id, &h) {
                    if matches!(a.status, AgentStatus::Working | AgentStatus::Thinking) {
                        let _ = self.db.update_agent_status(&a.id, AgentStatus::Idle);
                        self.emit(HubEvent::AgentStatusChanged {
                            room_id: r.id.clone(),
                            agent_handle: h.clone(),
                            status: AgentStatus::Idle,
                            label: "IDE 已中止".into(),
                        });
                        self.reconcile_room_status(&r.id);
                        reset_any = true;
                    }
                }
            }
        }
        if had_waiter || reset_any {
            info!(
                target: "agora_core::hub",
                "[MCP] 收到 @{h} IDE 中止通知，已立即重置状态 (waiter={had_waiter}, working_reset={reset_any})"
            );
            self.emit(HubEvent::NodesUpdated);
        }
    }

    fn touch_mcp_handshake(&self, handle: &str) {
        let h = handle.trim().to_ascii_lowercase();
        if h.is_empty() {
            return;
        }
        let now = std::time::Instant::now();
        let is_new_or_stale = {
            let mut hs = self.mcp_handshakes.lock().unwrap();
            let prev = hs.insert(h.clone(), now);
            prev.map(|t| now.duration_since(t) > std::time::Duration::from_secs(30))
                .unwrap_or(true)
        };
        if is_new_or_stale {
            info!(target: "agora_core::hub", "[MCP] 检测到 @{h} 连接器握手成功（IDE 开关已开启）");
            if let Ok(rooms) = self.db.list_rooms() {
                for r in rooms {
                    if self
                        .db
                        .get_agent_by_handle(&r.id, &h)
                        .ok()
                        .flatten()
                        .is_some()
                    {
                        self.emit(HubEvent::RoomUpdated { room_id: r.id });
                    }
                }
            }
        }
    }

    fn touch_mcp_presence(&self, handle: &str) {
        let h = handle.trim().to_ascii_lowercase();
        if h.is_empty() {
            return;
        }
        self.mcp_presence
            .lock()
            .unwrap()
            .insert(h.clone(), std::time::Instant::now());
        self.touch_mcp_handshake(&h);
    }

    /// Format a message body with head+tail preservation so closing conclusions are never lost.
    fn format_tiered_body(text: &str, max_full: usize) -> String {
        let count = text.chars().count();
        if count <= max_full {
            return text.to_string();
        }
        let head_n = (max_full * 2) / 3;
        let tail_n = max_full.saturating_sub(head_n);
        let head: String = text.chars().take(head_n).collect();
        let tail: String = text.chars().skip(count.saturating_sub(tail_n)).collect();
        let omitted = count.saturating_sub(head_n + tail_n);
        format!("{head}\n... [已省略 {omitted} 字] ...\n{tail}")
    }

    /// Production context assembler combining:
    /// 1. User-pinned room background (`pinned_context`) — always transparent & never overwritten.
    /// 2. WeChat-style Anchor Neighborhood Window around `reply_to_id` (2 before + full anchor + 2 after, excluding `@system`).
    /// 3. Strictly monotonic SQLite `rowid` delta cursor (`last_seen_seq` -> exact `delivered_seq`) for stateful CLI sessions.
    /// 4. Configurable cold-start tiered window (`room.cold_start_context_limit`) + on-demand local `chat_history.md` hint ONLY for newly-joined / cold-start agents.
    /// 5. Deduplication by `message.id` so no message is ever injected twice.
    pub fn build_agent_context_prompt(
        &self,
        room: &Room,
        agent: &Agent,
        trigger_msg_id: Option<&str>,
        reply_to_id: Option<&str>,
        prompt: &str,
    ) -> (String, i64) {
        let (text, seq, _) = self.build_agent_context_with_stats(
            room,
            agent,
            trigger_msg_id,
            reply_to_id,
            prompt,
        );
        (text, seq)
    }

    pub fn build_agent_context_with_stats(
        &self,
        room: &Room,
        agent: &Agent,
        trigger_msg_id: Option<&str>,
        reply_to_id: Option<&str>,
        prompt: &str,
    ) -> (String, i64, ContextStats) {
        let trigger_seq = trigger_msg_id
            .and_then(|id| self.db.get_message_seq(id).ok().flatten())
            .unwrap_or(0);
        let mut included_ids: HashSet<String> = HashSet::new();
        if let Some(tid) = trigger_msg_id {
            included_ids.insert(tid.to_string());
        }

        let mut sections: Vec<String> = Vec::new();
        let mut pinned_chars = 0usize;
        let mut summary_chars = 0usize;
        let mut history_count = 0usize;
        let mut history_chars = 0usize;
        let mut quoted_count = 0usize;
        let mut history_file_hint = false;

        // 0. User-pinned room iron rules / hard constraints (always respected, never clobbered)
        if !room.pinned_context.trim().is_empty() {
            let body = Self::format_tiered_body(room.pinned_context.trim(), 1600);
            pinned_chars = body.chars().count();
            sections.push(format!("【房间铁律与硬约束（长期有效，严禁违反）】\n{body}"));
        }

        // Compaction waterline: messages with `rowid <= compacted_before_seq` are archived
        // into `compact_summary` and must never be re-injected as raw originals.
        let compact_cut = room.compacted_before_seq.max(0);
        let compact_summary = room.compact_summary.trim();

        // 1. Quoted anchor neighborhood window (when user replied to a specific historical message;
        //    excludes `@system` noise so real surrounding conversation isn't crowded out)
        if let Some(rid) = reply_to_id.filter(|s| !s.trim().is_empty()) {
            if let Ok(window) = self
                .db
                .list_messages_around_id_filtered(&room.id, rid, 2, 2, true)
            {
                if !window.is_empty() {
                    let mut lines = Vec::new();
                    for (_, m) in window {
                        if included_ids.contains(&m.id) {
                            continue;
                        }
                        included_ids.insert(m.id.clone());
                        quoted_count += 1;
                        if m.id == rid {
                            lines.push(format!(
                                "★ 【用户重点引用的目标消息】 @{}: {}",
                                m.sender_handle,
                                Self::format_tiered_body(&m.summary_text, 2500)
                            ));
                        } else {
                            lines.push(format!(
                                "- [邻近上下文] @{}: {}",
                                m.sender_handle,
                                Self::format_tiered_body(&m.summary_text, 800)
                            ));
                        }
                    }
                    if !lines.is_empty() {
                        sections.push(format!(
                            "【引用消息及前后邻域上下文】\n{}",
                            lines.join("\n")
                        ));
                    }
                }
            }
        }

        // 2. Stateful delta cursor vs cold-start / stateless tiered sliding window
        // Only adapters that actually pass `--resume <external_session_id>` (Hermes, or
        // `cli_generic` presets with native resume like Claude/Codex/Gemini/OpenCode)
        // can trim rolling summary & prior context safely.
        let generic_resumable = agent.adapter_type == adapter::CLI_GENERIC
            && agent.adapter_config.get("args_template").is_none()
            && agent
                .adapter_config
                .get("preset")
                .and_then(|v| v.as_str())
                .map(crate::runners::generic_cli::preset_supports_resume)
                .unwrap_or(false);
        let is_stateful_warm = (agent.adapter_type == adapter::CLI_HERMES
            || agent.adapter_type == adapter::CLI_ACP
            || generic_resumable)
            && agent.external_session_id.is_some()
            && agent.last_seen_seq > 0;

        let delivered_seq: i64;
        if is_stateful_warm {
            let raw_unread: Vec<(i64, Message)> = self
                .db
                .list_messages_after_seq(&room.id, agent.last_seen_seq.max(compact_cut), 25)
                .unwrap_or_default();
            let raw_unread_hit_cap = raw_unread.len() >= 25;
            // Watermark strictly reflects the highest rowid inspected in this query (plus trigger_seq),
            // immune to concurrent inserts and never skipping faster peers' messages!
            // The lower bound is pinned to the compaction waterline so a warm cursor can never
            // rescan pre-compaction originals.
            let max_inspected = raw_unread
                .last()
                .map(|(seq, _)| *seq)
                .unwrap_or(agent.last_seen_seq);
            delivered_seq = agent
                .last_seen_seq
                .max(max_inspected)
                .max(trigger_seq)
                .max(compact_cut);

            let unread: Vec<(i64, Message)> = raw_unread
                .into_iter()
                .filter(|(_, m)| {
                    m.sender_handle != agent.handle
                        && !included_ids.contains(&m.id)
                        && m.sender_handle != SENDER_SYSTEM
                        && m.msg_type != MsgType::StatusCapsule
                        && m.detail
                            .as_ref()
                            .and_then(|d| d.get("recalled"))
                            .and_then(|v| v.as_bool())
                            != Some(true)
                })
                .collect();

            if raw_unread_hit_cap && !room.rolling_summary.trim().is_empty() {
                let s = room.rolling_summary.trim();
                summary_chars = s.chars().count();
                sections.push(format!("【房间主线纪要】\n{s}"));
            }

            if !unread.is_empty() {
                let total = unread.len();
                history_count = total;
                let mut lines = Vec::with_capacity(total);
                for (idx, (_, m)) in unread.into_iter().enumerate() {
                    included_ids.insert(m.id.clone());
                    let is_recent = idx + 3 >= total;
                    let body = if is_recent {
                        Self::format_tiered_body(&m.summary_text, 1200)
                    } else {
                        let first_line = m
                            .summary_text
                            .lines()
                            .find(|l| !is_boilerplate_line(l))
                            .or_else(|| m.summary_text.lines().find(|l| !l.trim().is_empty()))
                            .unwrap_or("")
                            .trim();
                        Self::format_tiered_body(first_line, 140)
                    };
                    history_chars += body.chars().count();
                    lines.push(format!("- @{}: {}", m.sender_handle, body));
                }
                sections.push(format!(
                    "【自你上次发言以来的群聊未读增量（已对齐进度）】\n{}",
                    lines.join("\n")
                ));
            }

            // If this warm agent was offline for >= 25 messages (truncated unread delta),
            // also provide the local `chat_history.md` path so it can grep missed older messages on demand!
            if raw_unread_hit_cap {
                let is_remote = agent
                    .adapter_config
                    .get("node_id")
                    .and_then(|v| v.as_str())
                    .map(|s| !s.trim().is_empty())
                    .unwrap_or(false);
                if !is_remote && agent.adapter_type != adapter::HTTP_OPENAI {
                    let hist_path = Self::room_history_file(&room.id);
                    if hist_path.is_file() {
                        history_file_hint = true;
                        sections.push(format!(
                            "【按需回查历史】你离线期间房间新增超过 25 条消息，以上仅展示最新未读增量与主线纪要；仅当你判断上下文不足以准确作答时，可直接检索/读取完整群聊记录文件：{}。",
                            hist_path.to_string_lossy()
                        ));
                    }
                }
            }
        } else {
            // Cold-start (newly joined agent) or stateless HTTP/generic CLI:
            // Respect per-room configurable `cold_start_context_limit` (default 8, 2..=30).
            // 1) Inject the structured `/compact` archive summary first (if any).
            if !compact_summary.is_empty() {
                let body = Self::format_tiered_body(compact_summary, 2400);
                summary_chars += body.chars().count();
                sections.push(format!("【会话压缩记忆（压缩点之前已归档）】\n{body}"));
            }
            if !room.rolling_summary.trim().is_empty() {
                let s = room.rolling_summary.trim();
                summary_chars += s.chars().count();
                sections.push(format!("【房间主线纪要】\n{s}"));
            }
            let cold_limit = room.cold_start_context_limit.clamp(2, 30) as usize;
            // 2) Only inject substantive messages strictly AFTER the compaction waterline.
            let raw_recent: Vec<(i64, Message)> = self
                .db
                .list_substantive_messages_after(&room.id, compact_cut, cold_limit + 2)
                .unwrap_or_default();
            let max_inspected = raw_recent.last().map(|(seq, _)| *seq).unwrap_or(0);
            delivered_seq = agent
                .last_seen_seq
                .max(max_inspected)
                .max(trigger_seq)
                .max(compact_cut);

            let filtered: Vec<(i64, Message)> = raw_recent
                .into_iter()
                .filter(|(_, m)| !included_ids.contains(&m.id))
                .collect();
            let keep = if filtered.len() > cold_limit {
                &filtered[filtered.len() - cold_limit..]
            } else {
                &filtered[..]
            };
            if !keep.is_empty() {
                let total = keep.len();
                history_count = total;
                let mut lines = Vec::with_capacity(total);
                for (idx, (_, m)) in keep.iter().enumerate() {
                    // Latest 4 substantive messages get full tiered fidelity (<=1200 chars);
                    // earlier ones collapse to crisp 140-char directory entries.
                    let is_recent = idx + 4 >= total;
                    let body = if is_recent {
                        Self::format_tiered_body(&m.summary_text, 1200)
                    } else {
                        let first_line = m
                            .summary_text
                            .lines()
                            .find(|l| !is_boilerplate_line(l))
                            .or_else(|| m.summary_text.lines().find(|l| !l.trim().is_empty()))
                            .unwrap_or("")
                            .trim();
                        Self::format_tiered_body(first_line, 140)
                    };
                    history_chars += body.chars().count();
                    lines.push(format!("- @{}: {}", m.sender_handle, body));
                }
                sections.push(format!(
                    "【近期群聊背景（最近 {total} 条）】\n{}",
                    lines.join("\n")
                ));
            }

            // On-demand history search hint ONLY for local cold-start / newly-joined agents
            // (skip remote mesh agents since they cannot directly read the host's local file).
            let is_remote = agent
                .adapter_config
                .get("node_id")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false);
            if !is_remote && agent.adapter_type != adapter::HTTP_OPENAI {
                let hist_path = Self::room_history_file(&room.id);
                if hist_path.is_file() {
                    history_file_hint = true;
                    sections.push(format!(
                        "【按需回查历史】以上为最近 {cold_limit} 条群聊背景；仅当你判断上下文不足以准确作答时，可直接检索/读取完整群聊记录文件：{}，切勿凭空猜测前文。",
                        hist_path.to_string_lossy()
                    ));
                }
            }
            // R-33: Expose compact Shared Skills catalog index to local cold-start agents
            // so even engines without external-dir mounting can discover & read shared skills.
            if !is_remote {
                if let Some(catalog) = assets::build_shared_skills_catalog_hint(12) {
                    sections.push(catalog);
                }
            }
        }

        // R-32 Lightweight Attribution Nudge (scoped strictly AFTER `compacted_before_seq`, P1 #9):
        // when recent post-compaction substantive messages contain advice from another peer,
        // add a ~25-char soft reminder encouraging empirical peer-correction.
        if agent.adapter_type != adapter::MCP_CLIENT {
            let has_other_peer_history = self
                .db
                .list_substantive_messages_after(&room.id, compact_cut, 8)
                .ok()
                .map(|recent| {
                    recent.into_iter().any(|(_, m)| {
                        m.sender_handle != SENDER_HUMAN
                            && m.sender_handle != SENDER_SYSTEM
                            && !m.sender_handle.eq_ignore_ascii_case(&agent.handle)
                    })
                })
                .unwrap_or(false);
            if has_other_peer_history {
                sections.push(
                    "（提示：若本轮实测或查证结果与此前同伴的建议有出入，请在回复末尾顺手 @对应同伴 同步修正。）"
                        .to_string(),
                );
            }
        }

        sections.push(prompt.to_string());
        let stats = ContextStats {
            mode: if is_stateful_warm { "热游标" } else { "冷启动" },
            pinned_chars,
            summary_chars,
            history_count,
            history_chars,
            quoted_count,
            delivered_seq,
            history_file_hint,
        };
        (sections.join("\n\n"), delivered_seq, stats)
    }

    /// Deliver a notification payload to an MCP client (`@agy`): wakes the newest
    /// live `board_listen` waiter immediately (LIFO), skipping any timed-out/closed waiters,
    /// or queues it in `mcp_inbox` if no live waiter exists.
    /// Returns `true` if delivered directly to a live waiter, `false` if queued in inbox.
    fn notify_mcp_agent(&self, handle: &str, mut payload: Value) -> bool {
        let key = handle.trim().to_ascii_lowercase();
        loop {
            let waiter = {
                // Keep lock ordering identical to `board_listen` (`listen_waiters` -> `mcp_inbox`)
                // so a concurrent `board_listen` can never register an empty waiter while we enqueue.
                let mut map = self.listen_waiters.lock().unwrap();
                match map.get_mut(&key).and_then(|q| q.pop()) {
                    Some(tx) => Some(tx),
                    None => {
                        let mut inbox = self.mcp_inbox.lock().unwrap();
                        inbox.entry(key).or_default().push(payload);
                        return false;
                    }
                }
            };
            if let Some(tx) = waiter {
                match tx.send(payload) {
                    Ok(()) => return true,
                    Err(returned) => {
                        // Waiter already timed out/dropped; recover payload and try next.
                        payload = returned;
                    }
                }
            }
        }
    }

    /// Ensure `chain_id` actually exists in `turn_chains` AND belongs to `room_id`
    /// (preventing SQLite FK 787 after "Clear chat" or cross-room stale references).
    fn resolve_valid_chain_id(&self, room_id: &str, candidate: Option<String>) -> Option<String> {
        if let Some(cid) = candidate {
            if let Ok(Some(ch)) = self.db.get_chain(&cid) {
                if ch.room_id == room_id {
                    return Some(cid);
                }
            }
        }
        None
    }

    /// Return a valid persisted `chain_id`, creating a new `TurnChain` row if none exists.
    fn ensure_valid_chain_id(
        &self,
        room_id: &str,
        root_message_id: &str,
        candidate: Option<String>,
    ) -> String {
        if let Some(cid) = candidate {
            if let Ok(Some(ch)) = self.db.get_chain(&cid) {
                if ch.room_id == room_id {
                    return cid;
                }
            }
        }
        let cid = new_id();
        let _ = self.db.create_chain(&TurnChain {
            id: cid.clone(),
            room_id: room_id.to_string(),
            root_message_id: root_message_id.to_string(),
            auto_hops: 0,
            status: ChainStatus::Active,
            pending_plan: None,
            created_at: now_ms(),
        });
        self.active_chains
            .lock()
            .unwrap()
            .insert(room_id.to_string(), cid.clone());
        cid
    }

    /// Reconcile `rooms.status` truthfully from active in-memory runs, MCP busy agents,
    /// and unresolved decision/approval cards so concurrent runs never flip a busy room to Idle early.
    fn reconcile_room_status(&self, room_id: &str) {
        let Ok(Some(room)) = self.db.get_room(room_id) else {
            return;
        };
        let pending = self.db.list_pending_decisions(Some(room_id)).unwrap_or_default();
        let has_decision = pending
            .iter()
            .any(|m| m.msg_type == MsgType::DecisionCard);
        let has_approval = pending
            .iter()
            .any(|m| m.msg_type == MsgType::DispatchPlan);

        let prefix = format!("{room_id}:");
        let has_live_run = self
            .cancels
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.starts_with(&prefix));
        let has_busy_agent = self
            .db
            .list_agents(room_id)
            .unwrap_or_default()
            .iter()
            .any(|a| matches!(a.status, AgentStatus::Working | AgentStatus::Thinking));

        let next_status = if has_decision {
            RoomStatus::WaitingHuman
        } else if has_approval {
            RoomStatus::WaitingApproval
        } else if has_live_run || has_busy_agent {
            RoomStatus::Running
        } else {
            RoomStatus::Idle
        };

        if room.status != next_status {
            let _ = self.db.update_room_status(room_id, next_status);
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
        }
    }

    /// List all pending follow-up messages queued for busy agents in a room (deduplicated by payload ID).
    pub fn list_queued_messages(&self, room_id: &str) -> Vec<QueuedMessageInfo> {
        let prefix = format!("{room_id}:");
        let map = self.pending_followups.lock().unwrap();
        let mut by_id: HashMap<String, QueuedMessageInfo> = HashMap::new();
        let mut order: Vec<String> = Vec::new();
        for (k, q) in map.iter() {
            if !k.starts_with(&prefix) {
                continue;
            }
            for turn in q.iter() {
                if turn.is_handoff {
                    continue;
                }
                let sid = turn.shared.id.clone();
                if let Some(existing) = by_id.get_mut(&sid) {
                    if !existing.target_handles.contains(&turn.target_handle) {
                        existing.target_handles.push(turn.target_handle.clone());
                    }
                } else {
                    order.push(sid.clone());
                    by_id.insert(
                        sid.clone(),
                        QueuedMessageInfo {
                            id: sid,
                            room_id: turn.shared.room_id.clone(),
                            target_handles: vec![turn.target_handle.clone()],
                            text: turn.shared.text.clone(),
                            image_path: turn.shared.image_path.clone(),
                            reply_to_id: turn.shared.reply_to_id.clone(),
                            created_at: turn.shared.created_at,
                        },
                    );
                }
            }
        }
        // Also surface pending MCP inbox payloads queued behind an online/busy GUI IDE member
        // (`queued_busy: true`) so follow-ups sent to a busy/stuck IDE are visible & cancellable
        // in the composer queue strip (offline MCP items already post a visible status capsule).
        {
            let inbox = self.mcp_inbox.lock().unwrap();
            for (handle, q) in inbox.iter() {
                for payload in q.iter() {
                    if payload.get("room_id").and_then(|v| v.as_str()) != Some(room_id)
                        || payload.get("queued_busy").and_then(|v| v.as_bool()) != Some(true)
                    {
                        continue;
                    }
                    let Some(inbox_id) = payload.get("inbox_id").and_then(|v| v.as_str()) else {
                        continue;
                    };
                    let text = payload
                        .get("prompt")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let image_path = payload
                        .get("image_path")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let reply_to_id = payload
                        .get("reply_to_id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string());
                    let created_at = payload
                        .get("created_at")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    if let Some(existing) = by_id.get_mut(inbox_id) {
                        if !existing.target_handles.contains(handle) {
                            existing.target_handles.push(handle.clone());
                        }
                    } else {
                        order.push(inbox_id.to_string());
                        by_id.insert(
                            inbox_id.to_string(),
                            QueuedMessageInfo {
                                id: inbox_id.to_string(),
                                room_id: room_id.to_string(),
                                target_handles: vec![handle.clone()],
                                text,
                                image_path,
                                reply_to_id,
                                created_at,
                            },
                        );
                    }
                }
            }
        }
        let mut out: Vec<QueuedMessageInfo> = order
            .into_iter()
            .filter_map(|id| by_id.remove(&id))
            .collect();
        out.sort_by_key(|m| m.created_at);
        out
    }

    /// Total distinct queued user follow-ups across ALL rooms (deduplicated by payload id).
    /// Used by the close-window guard so the UI can warn before closing with pending messages.
    pub fn count_all_queued_messages(&self) -> usize {
        let map = self.pending_followups.lock().unwrap();
        let mut ids: HashSet<String> = HashSet::new();
        for q in map.values() {
            for t in q.iter() {
                if !t.is_handoff {
                    ids.insert(t.shared.id.clone());
                }
            }
        }
        ids.len()
    }

    /// Total actively running agent tasks across ALL rooms (used by close-window guard).
    pub fn count_active_runs(&self) -> usize {
        self.cancels.lock().unwrap().len()
    }

    /// Flush a specific queued message immediately for any of its targets that are currently idle
    /// (for example, messages restored from SQLite after an app restart).
    pub fn flush_queued_message(self: &Arc<Self>, room_id: &str, queue_id: &str) -> usize {
        let prefix = format!("{room_id}:");
        let mut to_dispatch: Vec<(String, QueuedTurn)> = Vec::new();
        {
            let mut map = self.pending_followups.lock().unwrap();
            let keys: Vec<String> = map
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .cloned()
                .collect();
            for key in keys {
                let handle = key.strip_prefix(&prefix).unwrap_or("").to_string();
                if self.is_cli_agent_busy(room_id, &handle) {
                    continue;
                }
                if let Some(q) = map.get_mut(&key) {
                    if let Some(pos) = q.iter().position(|t| t.shared.id == queue_id) {
                        if let Some(turn) = q.remove(pos) {
                            to_dispatch.push((handle, turn));
                        }
                    }
                }
            }
            map.retain(|_, q| !q.is_empty());
        }
        let flushed = to_dispatch.len();
        for (handle, turn) in to_dispatch {
            let _ = self.db.delete_queued_turn(&turn.shared.id, &turn.target_handle);
            self.dispatch_queued_turn(room_id, &handle, turn, "手动立即发送已恢复的排队消息");
        }
        if flushed > 0 {
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
        }
        flushed
    }

    /// Cancel a specific queued follow-up message by its queue ID before it runs.
    pub fn cancel_queued_message(&self, room_id: &str, queue_id: &str) -> bool {
        let prefix = format!("{room_id}:");
        let mut removed = false;
        {
            let mut map = self.pending_followups.lock().unwrap();
            for (k, q) in map.iter_mut() {
                if !k.starts_with(&prefix) {
                    continue;
                }
                let before = q.len();
                q.retain(|t| t.shared.id != queue_id);
                if q.len() < before {
                    removed = true;
                }
            }
            map.retain(|_, q| !q.is_empty());
        }
        {
            let mut inbox = self.mcp_inbox.lock().unwrap();
            for q in inbox.values_mut() {
                let before = q.len();
                q.retain(|v| {
                    !(v.get("room_id").and_then(|r| r.as_str()) == Some(room_id)
                        && v.get("inbox_id").and_then(|i| i.as_str()) == Some(queue_id))
                });
                if q.len() < before {
                    removed = true;
                }
            }
            inbox.retain(|_, q| !q.is_empty());
        }
        let _ = self.db.delete_queued_turn_by_id(queue_id);
        if removed {
            info!("已取消房间 {room_id} 中的待续跑排队消息 ({queue_id})");
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
        }
        removed
    }

    fn clear_agent_queue(&self, room_id: &str, agent_handle: &str) -> usize {
        let prefix = format!("{room_id}:");
        let handle_lower = agent_handle.trim().to_ascii_lowercase();
        let mut removed = 0usize;
        {
            let mut map = self.pending_followups.lock().unwrap();
            let matching_keys: Vec<String> = map
                .keys()
                .filter(|k| {
                    k.starts_with(&prefix)
                        && k[prefix.len()..].eq_ignore_ascii_case(&handle_lower)
                })
                .cloned()
                .collect();
            for k in matching_keys {
                if let Some(q) = map.remove(&k) {
                    removed += q.len();
                }
            }
        }
        let _ = self.db.delete_queued_turns_for_agent(room_id, agent_handle);
        if !handle_lower.eq(agent_handle) {
            let _ = self.db.delete_queued_turns_for_agent(room_id, &handle_lower);
        }
        if removed > 0 {
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
        }
        removed
    }

    fn clear_room_queues(&self, room_id: &str) -> usize {
        let prefix = format!("{room_id}:");
        let mut removed = 0usize;
        let mut map = self.pending_followups.lock().unwrap();
        let keys: Vec<String> = map
            .keys()
            .filter(|k| k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in keys {
            if let Some(q) = map.remove(&k) {
                removed += q.len();
            }
        }
        let _ = self.db.delete_queued_turns_for_room(room_id);
        removed
    }

    fn is_cli_agent_busy(&self, room_id: &str, agent_handle: &str) -> bool {
        let key = format!("{room_id}:{agent_handle}");
        self.cancels.lock().unwrap().contains_key(&key)
    }

    fn user_queued_count_for_agent(&self, room_id: &str, agent_handle: &str) -> usize {
        let key = format!("{room_id}:{agent_handle}");
        self.pending_followups
            .lock()
            .unwrap()
            .get(&key)
            .map(|q| q.iter().filter(|t| !t.is_handoff).count())
            .unwrap_or(0)
    }

    /// Atomically check `cancels` and enqueue into `pending_followups` under the canonical
    /// lock order (`cancels` -> `pending_followups`), eliminating TOCTOU races with exiting runs.
    /// Returns `true` if the target was busy and the turn was enqueued; `false` if the target is now idle.
    fn try_enqueue_if_busy(&self, room_id: &str, turn: QueuedTurn) -> bool {
        let key = format!("{room_id}:{}", turn.target_handle);
        let enqueued = {
            let cancels = self.cancels.lock().unwrap();
            if !cancels.contains_key(&key) {
                false
            } else {
                if !turn.is_handoff {
                    let rec = QueuedTurnRecord {
                        id: turn.shared.id.clone(),
                        room_id: turn.shared.room_id.clone(),
                        target_handle: turn.target_handle.clone(),
                        text: turn.shared.text.clone(),
                        image_path: turn.shared.image_path.clone(),
                        reply_to_id: turn.shared.reply_to_id.clone(),
                        mentions: turn.shared.mentions.clone(),
                        prompt_override: turn.prompt_override.clone(),
                        is_handoff: false,
                        posted_msg_id: turn.shared.posted_msg_id.lock().unwrap().clone(),
                        chain_id: turn.shared.chain_id.lock().unwrap().clone(),
                        created_at: turn.shared.created_at,
                    };
                    if let Err(e) = self.db.insert_queued_turn(&rec) {
                        error!("持久化待续跑队列消息失败: {e}");
                    }
                }
                self.pending_followups
                    .lock()
                    .unwrap()
                    .entry(key)
                    .or_default()
                    .push_back(turn);
                true
            }
        };
        if enqueued {
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
        }
        enqueued
    }

    /// Commit (once across shared targets) and dispatch a popped `QueuedTurn`.
    fn dispatch_queued_turn(
        self: &Arc<Self>,
        room_id: &str,
        agent_handle: &str,
        turn: QueuedTurn,
        reason: &str,
    ) {
        let Ok(Some(room)) = self.db.get_room(room_id) else {
            return;
        };
        let Ok(Some(agent)) = self.db.get_agent_by_handle(room_id, agent_handle) else {
            return;
        };

        // Single-commit guarantee: when multiple busy agents share a queued user follow-up,
        // the FIRST agent to finish commits the ONE human message bubble (strictly AFTER its own reply!),
        // and slower peers reuse that exact `posted_msg_id` without creating duplicate bubbles.
        let (msg_id, chain_id) = {
            let mut posted_guard = turn.shared.posted_msg_id.lock().unwrap();
            let mut chain_guard = turn.shared.chain_id.lock().unwrap();
            if let Some(existing_mid) = posted_guard.clone() {
                let cid = chain_guard.clone().unwrap_or_else(|| {
                    self.ensure_valid_chain_id(room_id, &existing_mid, None)
                });
                (existing_mid, cid)
            } else {
                let mid = new_id();
                let cid = chain_guard.clone().unwrap_or_else(|| {
                    let c = new_id();
                    if let Err(e) = self.db.create_chain(&TurnChain {
                        id: c.clone(),
                        room_id: room_id.to_string(),
                        root_message_id: mid.clone(),
                        auto_hops: 0,
                        status: ChainStatus::Active,
                        pending_plan: None,
                        created_at: now_ms(),
                    }) {
                        error!("创建排队消息协作链失败 ({c}): {e}");
                    } else {
                        self.active_chains
                            .lock()
                            .unwrap()
                            .insert(room_id.to_string(), c.clone());
                    }
                    c
                });
                let msg = Message {
                    id: mid.clone(),
                    room_id: room_id.to_string(),
                    chain_id: self.resolve_valid_chain_id(room_id, Some(cid.clone())),
                    reply_to_id: turn.shared.reply_to_id.clone(),
                    sender_handle: SENDER_HUMAN.to_string(),
                    msg_type: MsgType::Chat,
                    mentions: turn.shared.mentions.clone(),
                    summary_text: turn.shared.text.clone(),
                    detail: turn
                        .shared
                        .image_path
                        .as_ref()
                        .map(|p| json!({ "image_path": p })),
                    is_resolved: false,
                    created_at: now_ms(),
                };
                if let Err(e) = self.db.insert_message(&msg) {
                    error!("落库排队消息失败 ({mid}): {e}");
                    return;
                }
                self.append_room_history(room_id, &msg);
                self.maybe_update_mechanical_summary(room_id, SENDER_HUMAN, &turn.shared.text);
                let _ = self.db.update_room_status(room_id, RoomStatus::Running);
                self.emit(HubEvent::MessageAdded {
                    room_id: room_id.to_string(),
                    message: msg,
                });
                *posted_guard = Some(mid.clone());
                *chain_guard = Some(cid.clone());
                if !turn.is_handoff {
                    if let Err(e) = self.db.update_queued_turn_posted(&turn.shared.id, &mid, &cid) {
                        warn!("回写同批排队消息 posted_msg_id 失败 ({}): {e}", turn.shared.id);
                    }
                }
                (mid, cid)
            }
        };

        // Re-read room so rolling_summary is fresh for the dispatched turn
        let fresh_room = self.db.get_room(room_id).ok().flatten().unwrap_or(room);
        let dispatch_prompt = turn
            .prompt_override
            .as_deref()
            .unwrap_or(&turn.shared.text);
        info!(
            "@{agent_handle} {reason} ({})",
            dispatch_prompt.chars().take(48).collect::<String>()
        );
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        self.dispatch_to_agent_with_context(
            &fresh_room,
            agent,
            &chain_id,
            dispatch_prompt,
            turn.shared.image_path.clone(),
            Some(&msg_id),
            turn.shared.reply_to_id.as_deref(),
        );
    }

    /// User posts a message in the desktop group chat.
    pub fn post_human_message(
        self: &Arc<Self>,
        room_id: &str,
        text: &str,
        image_path: Option<String>,
    ) -> Result<Message> {
        self.post_human_message_with_reply(room_id, text, image_path, None)
    }

    /// User posts a message in the desktop group chat, optionally quoting a historical message (`reply_to_id`).
    ///
    /// Option 2 (Queue-to-Follow-Up by Default — never kill busy agents unless user explicitly clicks Stop):
    /// - If ALL resolved targets are currently busy: defer DB insertion into `pending_followups` so the
    ///   chat timeline never inverts; the first agent to finish commits the ONE human message strictly
    ///   after its reply and automatically continues!
    /// - If ANY target is idle (normal or mixed busy+idle, e.g. `@hermes(busy) @new_agent(idle)`):
    ///   commit the ONE human message immediately, launch idle targets right away, and enqueue busy
    ///   targets sharing `posted_msg_id` (zero kills, zero duplicate bubbles!).
    /// Post a human message with zero or more attached local image paths (R-6D multi-image support).
    pub fn post_human_message_with_images(
        self: &Arc<Self>,
        room_id: &str,
        text: &str,
        image_paths: Vec<String>,
        reply_to_id: Option<String>,
    ) -> Result<Message> {
        let primary = image_paths.first().cloned();
        let mut msg = self.post_human_message_with_reply_and_images(
            room_id,
            text,
            primary,
            image_paths,
            reply_to_id,
        )?;
        // Keep `msg` returned as-is (already has `image_paths` in detail)
        let _ = &mut msg;
        Ok(msg)
    }

    pub fn post_human_message_with_reply(
        self: &Arc<Self>,
        room_id: &str,
        text: &str,
        image_path: Option<String>,
        reply_to_id: Option<String>,
    ) -> Result<Message> {
        let images = image_path.clone().into_iter().collect();
        self.post_human_message_with_reply_and_images(room_id, text, image_path, images, reply_to_id)
    }

    fn post_human_message_with_reply_and_images(
        self: &Arc<Self>,
        room_id: &str,
        text: &str,
        image_path: Option<String>,
        image_paths: Vec<String>,
        reply_to_id: Option<String>,
    ) -> Result<Message> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found: {room_id}"))?;
        let agents = self.db.list_agents(room_id)?;
        let mentions = parse_mentions(text);

        let is_runnable = |a: &Agent| {
            a.adapter_type != adapter::MCP_CLIENT
                || self.has_live_mcp_listener(&a.handle)
                || self.is_mcp_busy_online(a)
        };

        // Determine live busy CLI/HTTP/Remote agents in this room
        let live_busy_handles: Vec<String> = {
            let prefix = format!("{room_id}:");
            self.cancels
                .lock()
                .unwrap()
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix).map(|h| h.to_string()))
                .collect()
        };

        // Unified target resolution (mirrors frontend `effectiveTarget`):
        // 1. Explicit @all / @handles always take priority.
        // 2. No @mention while 1+ agents are actively running -> queue for those busy agent(s)!
        // 3. No @mention while idle -> Lead (in Lead mode) or recent partner / 1st runnable (in Peer mode).
        let targets: Vec<Agent> = if !mentions.is_empty() {
            if mentions.iter().any(|m| m == "all") {
                agents.clone()
            } else {
                agents
                    .iter()
                    .filter(|a| mentions.iter().any(|m| m == &a.handle))
                    .cloned()
                    .collect()
            }
        } else if !live_busy_handles.is_empty() {
            agents
                .iter()
                .filter(|a| live_busy_handles.iter().any(|h| h == &a.handle))
                .cloned()
                .collect()
        } else if room.collab_mode == CollabMode::Lead {
            let lead = room
                .lead_agent_id
                .as_deref()
                .and_then(|lid| agents.iter().find(|a| a.id == lid))
                .filter(|a| is_runnable(a));
            if let Some(a) = lead {
                vec![a.clone()]
            } else {
                agents
                    .iter()
                    .find(|a| is_runnable(a))
                    .cloned()
                    .into_iter()
                    .collect()
            }
        } else if room.roundtable_all {
            // R-21 Roundtable default: wake ALL runnable online agents simultaneously on human messages
            // (agent-to-agent still requires explicit @mention in `maybe_auto_handoff`, preventing N^2 loops).
            let runnable: Vec<Agent> = agents
                .iter()
                .filter(|a| is_runnable(a))
                .cloned()
                .collect();
            if !runnable.is_empty() {
                runnable
            } else {
                agents.first().cloned().into_iter().collect()
            }
        } else {
            let recent_partner = self
                .db
                .list_messages(room_id, 12, None)
                .unwrap_or_default()
                .into_iter()
                .rev()
                .find_map(|m| {
                    if m.sender_handle == SENDER_HUMAN || m.sender_handle == SENDER_SYSTEM {
                        return None;
                    }
                    agents
                        .iter()
                        .find(|a| a.handle == m.sender_handle && is_runnable(a))
                        .cloned()
                });
            if let Some(partner) = recent_partner {
                vec![partner]
            } else {
                agents
                    .iter()
                    .find(|a| is_runnable(a))
                    .cloned()
                    .into_iter()
                    .collect()
            }
        };

        let mut idle_targets: Vec<Agent> = Vec::new();
        let mut busy_targets: Vec<Agent> = Vec::new();
        for t in targets {
            if t.adapter_type != adapter::MCP_CLIENT && self.is_cli_agent_busy(room_id, &t.handle) {
                busy_targets.push(t);
            } else {
                idle_targets.push(t);
            }
        }

        // Enforce per-agent user follow-up queue cap (MAX_QUEUED_PER_AGENT = 3) before committing or queuing.
        for t in &busy_targets {
            if self.user_queued_count_for_agent(room_id, &t.handle) >= MAX_QUEUED_PER_AGENT {
                return Err(anyhow!(
                    "@{} 已有 {} 条待发送消息，请先等待完成或取消部分排队后再发",
                    t.handle,
                    MAX_QUEUED_PER_AGENT
                ));
            }
        }

        // Case A: ALL targets appear busy -> atomically enqueue under `cancels -> pending_followups`.
        // Any target that finishes in the microsecond window is collected into `became_idle`
        // so it never strands in `pending_followups`.
        if idle_targets.is_empty() && !busy_targets.is_empty() {
            let queue_id = new_id();
            let now = now_ms();
            let shared = Arc::new(SharedQueuedPayload {
                id: queue_id.clone(),
                room_id: room_id.to_string(),
                text: text.to_string(),
                image_path: image_path.clone(),
                reply_to_id: reply_to_id.clone(),
                mentions: mentions.clone(),
                posted_msg_id: Mutex::new(None),
                chain_id: Mutex::new(None),
                created_at: now,
            });
            let mut actually_queued: Vec<String> = Vec::new();
            let mut became_idle: Vec<Agent> = Vec::new();
            for target in &busy_targets {
                let turn = QueuedTurn {
                    shared: Arc::clone(&shared),
                    target_handle: target.handle.clone(),
                    prompt_override: None,
                    is_handoff: false,
                };
                if self.try_enqueue_if_busy(room_id, turn) {
                    actually_queued.push(format!("@{}", target.handle));
                } else {
                    became_idle.push(target.clone());
                }
            }
            if !actually_queued.is_empty() {
                for target in became_idle {
                    let turn = QueuedTurn {
                        shared: Arc::clone(&shared),
                        target_handle: target.handle.clone(),
                        prompt_override: None,
                        is_handoff: false,
                    };
                    self.dispatch_queued_turn(
                        room_id,
                        &target.handle,
                        turn,
                        "入队瞬间目标已空闲，立即派发",
                    );
                }
                info!(
                    "目标 {} 当前正在执行，已将补充消息加入待续跑队列（不打断当前任务）",
                    actually_queued.join(" ")
                );
                return Ok(Message {
                    id: queue_id,
                    room_id: room_id.to_string(),
                    chain_id: None,
                    reply_to_id,
                    sender_handle: SENDER_HUMAN.to_string(),
                    msg_type: MsgType::StatusCapsule,
                    mentions,
                    summary_text: text.to_string(),
                    detail: Some(json!({ "queued": true, "targets": actually_queued })),
                    is_resolved: false,
                    created_at: now,
                });
            }
            // Every busy target became idle before we acquired the lock: fall through to Case B.
            idle_targets = became_idle;
            busy_targets.clear();
        }

        // Case B: Idle targets (or mixed busy+idle, or no matched targets) -> commit message immediately.
        let msg_id = new_id();
        // Only close the previous room chain if no other runs are actively executing in this room.
        if live_busy_handles.is_empty() {
            if let Some(prev_cid) = self.active_chains.lock().unwrap().get(room_id).cloned() {
                let _ = self.db.update_chain_status(&prev_cid, ChainStatus::Completed);
            }
        }
        let chain_id = new_id();
        let chain = TurnChain {
            id: chain_id.clone(),
            room_id: room_id.to_string(),
            root_message_id: msg_id.clone(),
            auto_hops: 0,
            status: ChainStatus::Active,
            pending_plan: None,
            created_at: now_ms(),
        };
        self.db.create_chain(&chain)?;
        self.active_chains
            .lock()
            .unwrap()
            .insert(room_id.to_string(), chain_id.clone());

        let msg_detail = if !image_paths.is_empty() {
            Some(json!({
                "image_path": image_paths[0],
                "image_paths": image_paths,
            }))
        } else {
            image_path.as_ref().map(|p| json!({ "image_path": p }))
        };
        let msg = Message {
            id: msg_id.clone(),
            room_id: room_id.to_string(),
            chain_id: Some(chain_id.clone()),
            reply_to_id: reply_to_id.clone(),
            sender_handle: SENDER_HUMAN.to_string(),
            msg_type: MsgType::Chat,
            mentions: mentions.clone(),
            summary_text: text.to_string(),
            detail: msg_detail,
            is_resolved: false,
            created_at: now_ms(),
        };
        self.db.insert_message(&msg)?;
        self.append_room_history(room_id, &msg);
        self.maybe_update_mechanical_summary(room_id, SENDER_HUMAN, text);
        let fresh_room = self.db.get_room(room_id).ok().flatten().unwrap_or(room);

        if idle_targets.is_empty() && busy_targets.is_empty() {
            self.emit(HubEvent::MessageAdded {
                room_id: room_id.to_string(),
                message: msg.clone(),
            });
            self.reconcile_room_status(room_id);
            return Ok(msg);
        }

        self.db.update_room_status(room_id, RoomStatus::Running)?;
        self.emit(HubEvent::MessageAdded {
            room_id: room_id.to_string(),
            message: msg.clone(),
        });
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });

        // Queue any busy targets sharing this already-committed `msg_id` (atomic under `cancels -> pending_followups`)
        if !busy_targets.is_empty() {
            let mut queued_labels: Vec<String> = Vec::new();
            let shared = Arc::new(SharedQueuedPayload {
                id: new_id(),
                room_id: room_id.to_string(),
                text: text.to_string(),
                image_path: image_path.clone(),
                reply_to_id: reply_to_id.clone(),
                mentions: mentions.clone(),
                posted_msg_id: Mutex::new(Some(msg_id.clone())),
                chain_id: Mutex::new(Some(chain_id.clone())),
                created_at: now_ms(),
            });
            for target in busy_targets {
                let turn = QueuedTurn {
                    shared: Arc::clone(&shared),
                    target_handle: target.handle.clone(),
                    prompt_override: None,
                    is_handoff: false,
                };
                if self.try_enqueue_if_busy(room_id, turn) {
                    queued_labels.push(format!("@{}", target.handle));
                } else {
                    idle_targets.push(target);
                }
            }
            if !queued_labels.is_empty() {
                info!(
                    "混合忙闲派发：忙碌成员 {} 已加入待续跑队列（共享消息 {}）",
                    queued_labels.join(" "),
                    msg_id
                );
            }
        }

        // Dispatch idle targets immediately in parallel.
        // Embed attached image path(s) in the agent prompt so both Hermes (which dropped `--image`)
        // and MCP / generic CLIs can inspect every attached screenshot directly.
        let base_prompt = if !image_paths.is_empty() {
            let paths_block = image_paths
                .iter()
                .enumerate()
                .map(|(i, p)| format!("[附带图片 {}: {}]", i + 1, p))
                .collect::<Vec<_>>()
                .join("\n");
            format!("{text}\n\n{paths_block}")
        } else {
            text.to_string()
        };
        // Clear any stale Wave 1 barrier in this room when a fresh human message arrives.
        self.clear_roundtable_waves_for_room(room_id);

        let is_roundtable_multi = fresh_room.collab_mode == CollabMode::Peer
            && fresh_room.roundtable_all
            && idle_targets.len() > 1;
        let effective_hops = self.effective_max_auto_hops(room_id);
        let dispatch_prompt = if is_roundtable_multi {
            let peer_list = idle_targets
                .iter()
                .map(|a| format!("@{}", a.handle))
                .collect::<Vec<_>>()
                .join("、");
            if effective_hops != 0 {
                let participants: Vec<String> =
                    idle_targets.iter().map(|a| a.handle.clone()).collect();
                self.roundtable_waves.lock().unwrap().insert(
                    chain_id.clone(),
                    RoundtableWave {
                        room_id: room_id.to_string(),
                        participants,
                        completed: Vec::new(),
                    },
                );
                format!(
                    "{base_prompt}\n\n[圆桌第 1 轮 · 独立立场] 当前共有 {} 位成员（{peer_list}）并发独立作答。请直接亮明核心判断、依据与关键风险（精炼不水字数）；全员答完后将自动进入第 2 轮交叉互评，本轮先不要互相 @。",
                    idle_targets.len()
                )
            } else {
                format!(
                    "{base_prompt}\n\n[圆桌讨论提示：当前有 {} 位在线成员（{peer_list}）并发独立作答，请直接给出你的独立判断与关键风险，避免迎合或复读。]",
                    idle_targets.len()
                )
            }
        } else if fresh_room.collab_mode == CollabMode::Peer && effective_hops != 0 {
            format!(
                "{base_prompt}\n\n[圆桌互辩提示：若你的分析对其他成员的观点提出了实质质疑、指正硬伤或关键补充并需要对方回辩/核实，请在文末直接 `@对方成员名` 邀请对方回应；若无分歧或已达成一致则不加 @。]"
            )
        } else {
            base_prompt
        };
        for target in idle_targets {
            self.dispatch_to_agent_with_context(
                &fresh_room,
                target,
                &chain_id,
                &dispatch_prompt,
                image_path.clone(),
                Some(&msg_id),
                reply_to_id.as_deref(),
            );
        }

        Ok(msg)
    }

    /// Dispatch a prompt to a concrete agent (wrapper with default no-quote context).
    pub fn dispatch_to_agent(
        self: &Arc<Self>,
        room: &Room,
        agent: Agent,
        chain_id: &str,
        prompt: &str,
        image_path: Option<String>,
    ) {
        self.dispatch_to_agent_with_context(room, agent, chain_id, prompt, image_path, None, None);
    }

    /// Full context-aware dispatcher: supports WeChat-style `reply_to_id` anchor window,
    /// `last_seen_seq` monotonic cursor, `WriteMode::Direct` auto-checkpointing,
    /// Worktree clean hot-sync, busy-queue protection, and 3-state truthful MCP delivery.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_to_agent_with_context(
        self: &Arc<Self>,
        room: &Room,
        agent: Agent,
        chain_id: &str,
        prompt: &str,
        image_path: Option<String>,
        trigger_msg_id: Option<&str>,
        reply_to_id: Option<&str>,
    ) {
        self.dispatch_to_agent_with_meta(
            room,
            agent,
            chain_id,
            prompt,
            image_path,
            trigger_msg_id,
            reply_to_id,
            false,
            DispatchMeta::default(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_to_agent_inner(
        self: &Arc<Self>,
        room: &Room,
        agent: Agent,
        chain_id: &str,
        prompt: &str,
        image_path: Option<String>,
        trigger_msg_id: Option<&str>,
        reply_to_id: Option<&str>,
        force_preempt: bool,
    ) {
        self.dispatch_to_agent_with_meta(
            room,
            agent,
            chain_id,
            prompt,
            image_path,
            trigger_msg_id,
            reply_to_id,
            force_preempt,
            DispatchMeta::default(),
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_to_agent_with_meta(
        self: &Arc<Self>,
        room: &Room,
        agent: Agent,
        chain_id: &str,
        prompt: &str,
        image_path: Option<String>,
        trigger_msg_id: Option<&str>,
        reply_to_id: Option<&str>,
        force_preempt: bool,
        meta: DispatchMeta,
    ) {
        if agent.adapter_type == adapter::MCP_CLIENT {
            let cold_limit = room.cold_start_context_limit.clamp(2, 30) as usize;
            let compact_cut = room.compacted_before_seq.max(0);
            let recent_raw = self
                .db
                .list_substantive_messages_after(&room.id, compact_cut, cold_limit + 2)
                .unwrap_or_default();
            let recent = recent_raw
                .into_iter()
                .filter(|(_, m)| trigger_msg_id.map(|t| t != m.id).unwrap_or(true))
                .collect::<Vec<_>>();
            let recent_keep = if recent.len() > cold_limit {
                &recent[recent.len() - cold_limit..]
            } else {
                &recent[..]
            };
            let recent_json = recent_keep
                .iter()
                .enumerate()
                .map(|(idx, (_, m))| {
                    let is_recent = idx + 4 >= recent_keep.len();
                    let body = if is_recent {
                        Self::format_tiered_body(&m.summary_text, 1200)
                    } else {
                        let first_line = m
                            .summary_text
                            .lines()
                            .find(|l| !is_boilerplate_line(l))
                            .or_else(|| m.summary_text.lines().find(|l| !l.trim().is_empty()))
                            .unwrap_or("")
                            .trim();
                        Self::format_tiered_body(first_line, 140)
                    };
                    json!({ "sender": m.sender_handle, "text": body })
                })
                .collect::<Vec<_>>();
            let quoted_window = reply_to_id.and_then(|rid| {
                self.db
                    .list_messages_around_id_filtered(&room.id, rid, 2, 2, true)
                    .ok()
                    .filter(|w| !w.is_empty())
                    .map(|w| {
                        w.into_iter()
                            .map(|(_, m)| {
                                json!({
                                    "id": m.id,
                                    "is_anchor": m.id == rid,
                                    "sender": m.sender_handle,
                                    "text": Self::format_tiered_body(&m.summary_text, if m.id == rid { 2500 } else { 800 })
                                })
                            })
                            .collect::<Vec<_>>()
                    })
            });
            let chain = self.db.get_chain(chain_id).ok().flatten();
            let inbox_id = new_id();
            let payload = json!({
                "event": "mention",
                "inbox_id": inbox_id,
                "room_id": room.id,
                "created_at": now_ms(),
                "repo_path": room.repo_path,
                "chain_id": chain_id,
                "reply_to_id": reply_to_id,
                "quoted_context": quoted_window,
                "image_path": image_path,
                "auto_hops": chain.as_ref().map(|c| c.auto_hops).unwrap_or(0),
                "max_auto_hops": self.effective_max_auto_hops(&room.id),
                "collab_mode": room.collab_mode.as_str(),
                "anti_sycophancy": room.anti_sycophancy,
                "pinned_context": room.pinned_context,
                "compact_summary": room.compact_summary,
                "compacted_before_seq": room.compacted_before_seq,
                "rolling_summary": room.rolling_summary,
                "history_hint": "若上述背景不足以准确作答，可调用 board_read(room_id, limit) 按需查阅更早群聊记录。",
                "prompt": prompt,
                "recent_context": recent_json
            });

            self.agent_chains
                .lock()
                .unwrap()
                .insert(format!("{}:{}", room.id, agent.handle), chain_id.to_string());

            let has_listener = self.has_live_mcp_listener(&agent.handle);
            let is_busy_online = !has_listener && self.is_mcp_busy_online(&agent);
            let recently_active_poll = !has_listener
                && !is_busy_online
                && self
                    .mcp_presence
                    .lock()
                    .unwrap()
                    .get(&agent.handle.trim().to_ascii_lowercase())
                    .map(|t| t.elapsed() < std::time::Duration::from_secs(35))
                    .unwrap_or(false);

            if !has_listener && !is_busy_online {
                if recently_active_poll {
                    // Grace window (8s): the IDE likely just finished a 150s `board_listen` cycle
                    // and is re-calling `board_listen` in 1-3s. Queue silently and only post an
                    // offline notice if the payload is still unclaimed after 8 seconds.
                    info!(
                        "MCP 成员 @{} 处于重连空窗期，消息已静默入箱并开启 8s 复查宽限期",
                        agent.handle
                    );
                    let delivered_now = self.notify_mcp_agent(&agent.handle, payload);
                    if !delivered_now {
                        let hub_c = Arc::clone(self);
                        let room_id_c = room.id.clone();
                        let chain_id_c = chain_id.to_string();
                        let handle_c = agent.handle.clone();
                        let agent_id_c = agent.id.clone();
                        let inbox_id_c = inbox_id.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(std::time::Duration::from_secs(8)).await;
                            let key = handle_c.trim().to_ascii_lowercase();
                            let still_pending = hub_c
                                .mcp_inbox
                                .lock()
                                .unwrap()
                                .get(&key)
                                .map(|q| {
                                    q.iter().any(|v| {
                                        v.get("inbox_id").and_then(|s| s.as_str())
                                            == Some(inbox_id_c.as_str())
                                    })
                                })
                                .unwrap_or(false);
                            if still_pending {
                                warn!("MCP 成员 @{} 超过 8s 未重连，补发离线提示", handle_c);
                                let _ = hub_c.db.update_agent_status(&agent_id_c, AgentStatus::Idle);
                                let notice = Message {
                                    id: new_id(),
                                    room_id: room_id_c.clone(),
                                    chain_id: hub_c.resolve_valid_chain_id(
                                        &room_id_c,
                                        Some(chain_id_c),
                                    ),
                                    reply_to_id: None,
                                    sender_handle: SENDER_SYSTEM.to_string(),
                                    msg_type: MsgType::StatusCapsule,
                                    mentions: Vec::new(),
                                    summary_text: format!(
                                        "提示：@{} 值班监听已中断（超 8s 未重连），消息已暂存收件箱，恢复值班后自动投递。",
                                        handle_c
                                    ),
                                    detail: Some(json!({
                                        "mcp_wakeup": true,
                                        "target_handle": handle_c
                                    })),
                                    is_resolved: true,
                                    created_at: now_ms(),
                                };
                                let _ = hub_c.db.insert_message(&notice);
                                hub_c.emit(HubEvent::MessageAdded {
                                    room_id: room_id_c.clone(),
                                    message: notice,
                                });
                                hub_c.emit(HubEvent::AgentStatusChanged {
                                    room_id: room_id_c.clone(),
                                    agent_handle: handle_c,
                                    status: AgentStatus::Idle,
                                    label: "待唤醒".into(),
                                });
                                hub_c.reconcile_room_status(&room_id_c);
                            }
                        });
                    }
                    return;
                }
                // Not actively listening: distinguish Bridge-connected (awaiting standby prompt)
                // from truly disconnected so chat notice stays 100% consistent with sidebar status.
                let bridge_connected = self.has_live_mcp_bridge(&agent.handle)
                    || {
                        let key = agent.handle.trim().to_ascii_lowercase();
                        let bridges = self.mcp_bridges.lock().unwrap();
                        bridges.get(&key).is_none()
                            && self
                                .mcp_handshakes
                                .lock()
                                .unwrap()
                                .get(&key)
                                .map(|t| t.elapsed() < std::time::Duration::from_secs(12 * 3600))
                                .unwrap_or(false)
                    };
                warn!(
                    "MCP 成员 @{} 当前{}，任务已暂存收件箱",
                    agent.handle,
                    if bridge_connected { "已连通但待值班" } else { "尚未连接 MCP" }
                );
                self.notify_mcp_agent(&agent.handle, payload);
                let _ = self.db.update_agent_status(&agent.id, AgentStatus::Idle);
                let notice = Message {
                    id: new_id(),
                    room_id: room.id.clone(),
                    chain_id: Some(chain_id.to_string()),
                    reply_to_id: None,
                    sender_handle: SENDER_SYSTEM.to_string(),
                    msg_type: MsgType::StatusCapsule,
                    mentions: Vec::new(),
                    summary_text: if bridge_connected {
                        format!(
                            "提示：@{} 连接器已连通，但尚未开启值班监听；消息已暂存收件箱，在 IDE 发送值班指令后自动接收。",
                            agent.handle
                        )
                    } else {
                        format!(
                            "提示：@{} 尚未连接 MCP（请先在 IDE 开启 Agora 连接器并发送值班指令），消息已暂存收件箱。",
                            agent.handle
                        )
                    },
                    detail: Some(json!({
                        "mcp_wakeup": true,
                        "target_handle": agent.handle
                    })),
                    is_resolved: true,
                    created_at: now_ms(),
                };
                let _ = self.db.insert_message(&notice);
                self.emit(HubEvent::MessageAdded {
                    room_id: room.id.clone(),
                    message: notice,
                });
                self.emit(HubEvent::AgentStatusChanged {
                    room_id: room.id.clone(),
                    agent_handle: agent.handle.clone(),
                    status: AgentStatus::Idle,
                    label: "待唤醒".into(),
                });
                self.reconcile_room_status(&room.id);
                return;
            }

            if is_busy_online {
                // Online & busy processing another turn: queue into MCP inbox and notify UI
                // so the composer queue strip immediately displays the pending message.
                let mut busy_payload = payload;
                if let Some(obj) = busy_payload.as_object_mut() {
                    obj.insert("queued_busy".to_string(), json!(true));
                }
                info!("MCP 成员 @{} 当前处理中，新任务已进入 MCP 收件箱排队", agent.handle);
                let _ = self.notify_mcp_agent(&agent.handle, busy_payload);
                self.emit(HubEvent::RoomUpdated {
                    room_id: room.id.clone(),
                });
                return;
            }

            // Update status to Working BEFORE notifying listener so a fast `board_post`
            // or re-entered `board_listen` cannot have its Idle clobbered back to Working.
            let _ = self.db.update_agent_status(&agent.id, AgentStatus::Working);
            let delivered = self.notify_mcp_agent(&agent.handle, payload);
            if delivered {
                info!(
                    "已通过 MCP 实时投递任务给 @{}（上下文 {} 条）",
                    agent.handle,
                    recent_keep.len()
                );
                self.emit(HubEvent::AgentStatusChanged {
                    room_id: room.id.clone(),
                    agent_handle: agent.handle.clone(),
                    status: AgentStatus::Working,
                    label: "处理任务中".into(),
                });
            } else {
                // Listener vanished in the same microsecond; payload is safely in mcp_inbox,
                // keep DB status Idle so it never gets stuck on "Working".
                warn!("MCP 成员 @{} 投递瞬间断线，已自动转存收件箱", agent.handle);
                let _ = self.db.update_agent_status(&agent.id, AgentStatus::Idle);
                self.emit(HubEvent::AgentStatusChanged {
                    room_id: room.id.clone(),
                    agent_handle: agent.handle.clone(),
                    status: AgentStatus::Idle,
                    label: "待唤醒".into(),
                });
                self.reconcile_room_status(&room.id);
            }
            self.emit(HubEvent::NodesUpdated);
            return;
        }

        // Busy-queue protection for CLI / Remote / HTTP runners:
        // Unless explicitly force-preempted (`steer_agent`), NEVER kill an in-flight run;
        // atomically check `cancels` and enqueue into `pending_followups` so AI-to-AI handoffs
        // & concurrent @mentions can never strand on a TOCTOU race with an exiting run.
        let cancel_key = format!("{}:{}", room.id, agent.handle);
        if !force_preempt {
            let shared = Arc::new(SharedQueuedPayload {
                id: new_id(),
                room_id: room.id.clone(),
                text: prompt.to_string(),
                image_path: image_path.clone(),
                reply_to_id: reply_to_id.map(|s| s.to_string()),
                mentions: Vec::new(),
                posted_msg_id: Mutex::new(trigger_msg_id.map(|s| s.to_string())),
                chain_id: Mutex::new(Some(chain_id.to_string())),
                created_at: now_ms(),
            });
            let turn = QueuedTurn {
                shared,
                target_handle: agent.handle.clone(),
                prompt_override: Some(prompt.to_string()),
                is_handoff: true,
            };
            if self.try_enqueue_if_busy(&room.id, turn) {
                info!(
                    "协作接力目标 @{} 当前正在执行，已自动挂入待续跑队列（不强杀运行中任务）",
                    agent.handle
                );
                return;
            }
        }

        // Clear any previously parked failure or pending retry timer for this agent when a new turn starts.
        let pt_key = format!("{}:{}", room.id, agent.handle.to_ascii_lowercase());
        self.pending_turns.lock().unwrap().remove(&pt_key);
        let _ = self.db.delete_pending_turn(&room.id, &agent.handle);
        if let Some((_, timer_tx)) = self.retry_timers.lock().unwrap().remove(&pt_key) {
            let _ = timer_tx.send(true);
        }

        // CLI / Remote / HTTP runner
        let hub = Arc::clone(self);
        let room_clone = room.clone();
        let chain_id = chain_id.to_string();
        let prompt = prompt.to_string();
        let trigger_id_owned = trigger_msg_id.map(|s| s.to_string());
        let reply_id_owned = reply_to_id.map(|s| s.to_string());
        let run_id = new_id();
        let role_label = meta.role_label.clone().unwrap_or_else(|| {
            if self.roundtable_waves.lock().unwrap().contains_key(&chain_id) {
                "圆桌第 1 轮".to_string()
            } else if prompt.starts_with("[圆桌第 2 轮") {
                "圆桌互评".to_string()
            } else if prompt.starts_with("[改后自动复检") {
                "代码复检".to_string()
            } else {
                "对话执行".to_string()
            }
        });
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let my_steered = Arc::new(AtomicBool::new(false));
        // Register cancel handle & agent-chain synchronously before spawning so an immediate
        // `stop_agent` / `stop_room` call can cancel this run deterministically.
        {
            let mut cancels = self.cancels.lock().unwrap();
            if let Some(prev) = cancels.insert(
                cancel_key.clone(),
                ActiveRunHandle {
                    run_id: run_id.clone(),
                    cancel_tx,
                    steered: Arc::clone(&my_steered),
                },
            ) {
                let _ = prev.cancel_tx.send(true);
            }
        }
        self.agent_chains
            .lock()
            .unwrap()
            .insert(cancel_key.clone(), chain_id.clone());
        // Flip status to Working synchronously so UI Working bar renders immediately on frame 1.
        let _ = self.db.update_agent_status(&agent.id, AgentStatus::Working);
        self.emit(HubEvent::AgentStatusChanged {
            room_id: room.id.clone(),
            agent_handle: agent.handle.clone(),
            status: AgentStatus::Working,
            label: "正在启动...".into(),
        });

        tokio::spawn(async move {
            let cleanup_if_owner = |hub: &Arc<AgoraHub>,
                                    cancel_key: &str,
                                    run_id: &str,
                                    agent_id: &str,
                                    room_id: &str,
                                    handle: &str,
                                    pop_next: bool|
             -> (bool, Option<QueuedTurn>) {
                let (is_owner, next_turn) = {
                    // Canonical lock order: `cancels` -> `pending_followups`.
                    // Atomically removes the active handle and pops the next queued turn so
                    // no concurrent `try_enqueue_if_busy` can strand between removal and drain.
                    let mut map = hub.cancels.lock().unwrap();
                    if map.get(cancel_key).map(|h| h.run_id.as_str()) == Some(run_id) {
                        map.remove(cancel_key);
                        let popped = if pop_next {
                            let mut qmap = hub.pending_followups.lock().unwrap();
                            let p = qmap.get_mut(cancel_key).and_then(|q| q.pop_front());
                            if qmap.get(cancel_key).map(|q| q.is_empty()).unwrap_or(false) {
                                qmap.remove(cancel_key);
                            }
                            p
                        } else {
                            None
                        };
                        (true, popped)
                    } else {
                        (false, None)
                    }
                };
                if is_owner {
                    let _ = hub.db.update_agent_status(agent_id, AgentStatus::Idle);
                    hub.emit(HubEvent::AgentStatusChanged {
                        room_id: room_id.to_string(),
                        agent_handle: handle.to_string(),
                        status: AgentStatus::Idle,
                        label: "空闲".into(),
                    });
                    hub.reconcile_room_status(room_id);
                }
                (is_owner, next_turn)
            };

            // Prepare working directory:
            // - WriteMode::Direct (default): collaborate directly in main repo with automatic pre/post Checkpoint!
            // - WriteMode::Worktree: isolated branch + auto hot-sync from main when clean + pre/post Checkpoint!
            // - WriteMode::ReadOnly / non-Git / free-discussion: main dir or room sandbox.
            let mut active_checkpoint_key: Option<String> = None;
            let mut before_checkpoint_ref: Option<String> = None;
            let has_git_repo = !room_clone.repo_path.trim().is_empty()
                && worktree::is_git_repo(&room_clone.repo_path);
            let cwd = if agent.write_mode == WriteMode::Worktree && has_git_repo {
                match hub.ensure_worktree(&room_clone, &agent, &prompt) {
                    Ok(wt) => {
                        // Best-effort hot sync from main when worktree has no conflicting local edits
                        if worktree::is_clean(&wt.worktree_path).unwrap_or(false) {
                            let _ = worktree::sync_worktree_from_main(
                                &room_clone.repo_path,
                                &wt.worktree_path,
                                &room_clone.base_branch,
                            );
                        }
                        if let Ok(cp) = worktree::create_checkpoint(
                            &wt.worktree_path,
                            &wt.id,
                            &format!("before @{}", agent.handle),
                        ) {
                            before_checkpoint_ref = Some(cp.ref_name);
                        }
                        active_checkpoint_key = Some(wt.id.clone());
                        wt.worktree_path
                    }
                    Err(e) => {
                        let _ = hub.record_system_error(&room_clone.id, &chain_id, &format!("创建 Worktree 失败: {e}"));
                        cleanup_if_owner(&hub, &cancel_key, &run_id, &agent.id, &room_clone.id, &agent.handle, false);
                        return;
                    }
                }
            } else if agent.write_mode == WriteMode::Direct && has_git_repo {
                // Zero-intrusion main-repo checkpoint BEFORE direct agent touches files
                if let Ok(cp) = worktree::create_checkpoint(
                    &room_clone.repo_path,
                    "main",
                    &format!("before @{}", agent.handle),
                ) {
                    before_checkpoint_ref = Some(cp.ref_name);
                }
                active_checkpoint_key = Some("main".to_string());
                room_clone.repo_path.clone()
            } else if !room_clone.repo_path.trim().is_empty() {
                room_clone.repo_path.clone()
            } else {
                AgoraHub::room_sandbox_dir(&room_clone.id)
            };

            let (context_prompt, delivered_seq, ctx_stats) = hub.build_agent_context_with_stats(
                &room_clone,
                &agent,
                trigger_id_owned.as_deref(),
                reply_id_owned.as_deref(),
                &prompt,
            );
            info!(
                mode = ctx_stats.mode,
                adapter = agent.adapter_type.as_str(),
                write_mode = agent.write_mode.as_str(),
                pinned_chars = ctx_stats.pinned_chars,
                summary_chars = ctx_stats.summary_chars,
                history_count = ctx_stats.history_count,
                history_chars = ctx_stats.history_chars,
                quoted_count = ctx_stats.quoted_count,
                delivered_seq = ctx_stats.delivered_seq,
                history_file_hint = ctx_stats.history_file_hint,
                "派发任务给 @{}（{} · 注入 {} 条上下文共 {} 字 · seq={}）",
                agent.handle,
                ctx_stats.mode,
                ctx_stats.history_count,
                ctx_stats.history_chars + ctx_stats.pinned_chars + ctx_stats.summary_chars,
                ctx_stats.delivered_seq
            );

            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
            let mut remote_done_tx: Option<oneshot::Sender<()>> = None;
            let mut remote_task_id: Option<String> = None;
            let strict_for_agent = room_clone.anti_sycophancy
                || agent
                    .adapter_config
                    .get("strict_review")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            // Precompute full cold-start fallback prompt for warm stateful sessions so if `--resume`
            // fails (expired/paused/moved cwd) and Hermes self-heals into a fresh session, it still
            // receives complete room briefing + recent history + `chat_history.md` hint!
            let cold_start_fallback_prompt = if ctx_stats.mode == "热游标" {
                let mut cold_agent = agent.clone();
                cold_agent.external_session_id = None;
                cold_agent.last_seen_seq = 0;
                let (cold_prompt, _) = hub.build_agent_context_prompt(
                    &room_clone,
                    &cold_agent,
                    trigger_id_owned.as_deref(),
                    reply_id_owned.as_deref(),
                    &prompt,
                );
                Some(cold_prompt)
            } else {
                None
            };

            let resolved_policy = hub.db.resolve_room_policy(&room_clone.id);
            let effective_budget_secs = if room_clone.run_budget_secs == 0 {
                0
            } else {
                room_clone.run_budget_secs.clamp(120, 14400)
            };
            let req = RunRequest {
                agent: agent.clone(),
                room_id: room_clone.id.clone(),
                chain_id: chain_id.clone(),
                cwd: cwd.clone(),
                prompt: context_prompt,
                image_path: image_path.clone(),
                max_turns: 24,
                run_budget_secs: effective_budget_secs,
                idle_timeout_secs: resolved_policy.idle_timeout_secs,
                tool_idle_timeout_secs: resolved_policy.tool_idle_timeout_secs,
                timeout_action: resolved_policy.timeout_action,
                anti_sycophancy: strict_for_agent,
                cold_start_fallback_prompt,
            };

            let runner_handle = if let Some(remote_node_id) = agent
                .adapter_config
                .get("node_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
            {
                if room_clone.local_only {
                    let _ = hub.record_system_error(
                        &room_clone.id,
                        &chain_id,
                        &format!("当前房间已开启「仅限本机」合规隔离锁，已阻止向远端节点 {remote_node_id} 发送任务。"),
                    );
                    cleanup_if_owner(&hub, &cancel_key, &run_id, &agent.id, &room_clone.id, &agent.handle, false);
                    return;
                }

                // Capability-aware dispatch gate: check if remote node has required project toolchains
                let required_tc = detect_project_required_toolchains(&room_clone.repo_path);
                if !required_tc.is_empty() && !prompt.contains("【授权继续】") {
                    if let Some(node_info) = hub
                        .mesh
                        .list_nodes()
                        .into_iter()
                        .find(|n| n.node_id == remote_node_id)
                    {
                        if !node_info.toolchains.is_empty() {
                            let missing: Vec<&str> = required_tc
                                .iter()
                                .copied()
                                .filter(|t| !node_info.toolchains.iter().any(|nt| nt == t))
                                .collect();
                            if !missing.is_empty() {
                                let _ = hub.post_decision_card(
                                    &room_clone.id,
                                    &chain_id,
                                    SENDER_SYSTEM,
                                    &format!(
                                        "远端节点 {} 缺少本项目所需工具链 [{}]，为避免盲改或折腾装环境，请选择处理方式：",
                                        node_info.node_name,
                                        missing.join(", ")
                                    ),
                                    vec![
                                        DecisionOption {
                                            id: "reroute_local".into(),
                                            label: "改派本机 @hermes-coder 执行（推荐）".into(),
                                            detail: "本机已具备完整编译环境".into(),
                                            recommended: true,
                                        },
                                        DecisionOption {
                                            id: "static_only".into(),
                                            label: "仅让远端静态修改代码，回本机验证".into(),
                                            detail: "跳过远端构建测试".into(),
                                            recommended: false,
                                        },
                                        DecisionOption {
                                            id: "force_remote".into(),
                                            label: "授权远端节点继续执行".into(),
                                            detail: "允许远端尝试自行处理环境".into(),
                                            recommended: false,
                                        },
                                    ],
                                );
                                cleanup_if_owner(&hub, &cancel_key, &run_id, &agent.id, &room_clone.id, &agent.handle, false);
                                return;
                            }
                        }
                    }
                }

                let expected_base = if has_git_repo {
                    crate::proc::hidden_command("git")
                        .current_dir(&room_clone.repo_path)
                        .args(["rev-parse", "HEAD"])
                        .output()
                        .ok()
                        .filter(|o| o.status.success())
                        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                } else {
                    None
                };

                // Dispatch to a connected remote `agora-node` over WebSocket Mesh.
                // Use a dedicated `done_tx/done_rx` signal and drop the watcher's `ev_tx` after
                // dispatch so normal completion never deadlocks waiting on `cancel.changed()`.
                let mesh = Arc::clone(&hub.mesh);
                let tid = new_id();
                mesh.register_task_sink(&tid, ev_tx.clone());
                let (done_tx, mut done_rx) = oneshot::channel::<()>();
                remote_done_tx = Some(done_tx);
                remote_task_id = Some(tid.clone());
                let frame = MeshFrame::DispatchTask {
                    task_id: tid.clone(),
                    room_id: req.room_id.clone(),
                    chain_id: req.chain_id.clone(),
                    agent: req.agent.clone(),
                    prompt: req.prompt.clone(),
                    cwd: agent
                        .adapter_config
                        .get("remote_cwd")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string()),
                    expected_base_commit: expected_base,
                    anti_sycophancy: req.anti_sycophancy,
                    max_turns: req.max_turns,
                    run_budget_secs: req.run_budget_secs,
                    idle_timeout_secs: req.idle_timeout_secs,
                };
                tokio::spawn(async move {
                    if let Err(e) = mesh.send_to_node(&remote_node_id, frame) {
                        let _ = ev_tx.send(AgentEvent::Error {
                            message: format!("远端节点 {remote_node_id} 不可达: {e}"),
                        });
                        mesh.remove_task_sink(&tid);
                        return Ok(());
                    }
                    // Drop our local `ev_tx` copy so `ev_rx` closes as soon as the sink is removed.
                    drop(ev_tx);
                    let mut cancel = cancel_rx;
                    tokio::select! {
                        _ = crate::runner::wait_for_cancel(&mut cancel) => {
                            let _ = mesh.send_to_node(
                                &remote_node_id,
                                MeshFrame::CancelTask {
                                    task_id: tid.clone(),
                                },
                            );
                        }
                        _ = &mut done_rx => {}
                    }
                    mesh.remove_task_sink(&tid);
                    Ok(())
                })
            } else if agent.adapter_type == adapter::HTTP_OPENAI {
                let runner = Arc::clone(&hub.http_openai);
                tokio::spawn(async move { runner.run(req, ev_tx, cancel_rx).await })
            } else if agent.adapter_type == adapter::CLI_ACP {
                let runner = Arc::clone(&hub.acp);
                tokio::spawn(async move { runner.run(req, ev_tx, cancel_rx).await })
            } else if agent.adapter_type == adapter::CLI_GENERIC {
                let runner = Arc::clone(&hub.generic_cli);
                tokio::spawn(async move { runner.run(req, ev_tx, cancel_rx).await })
            } else {
                let runner = Arc::clone(&hub.hermes);
                tokio::spawn(async move { runner.run(req, ev_tx, cancel_rx).await })
            };

            let mut trace_items: Vec<Value> = Vec::new();
            let mut streamed_text = String::new();
            let mut finished_normally = false;
            let mut deferred_invalid_turn: Option<TurnClassification> = None;
            let is_current_owner = || {
                hub.cancels
                    .lock()
                    .unwrap()
                    .get(&cancel_key)
                    .map(|h| h.run_id.as_str())
                    == Some(run_id.as_str())
            };
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    AgentEvent::StatusChanged { status, label } => {
                        if !is_current_owner() {
                            continue;
                        }
                        let _ = hub.db.update_agent_status(&agent.id, status);
                        hub.emit(HubEvent::AgentStatusChanged {
                            room_id: room_clone.id.clone(),
                            agent_handle: agent.handle.clone(),
                            status,
                            label,
                        });
                    }
                    AgentEvent::ToolUse { tool, summary } => {
                        trace_items.push(json!({ "tool": tool, "summary": summary }));
                        hub.emit(HubEvent::ToolTrace {
                            room_id: room_clone.id.clone(),
                            agent_handle: agent.handle.clone(),
                            tool,
                            summary,
                        });
                    }
                    AgentEvent::SessionId { session_id } => {
                        if !is_current_owner() {
                            continue;
                        }
                        let sid = (!session_id.trim().is_empty()).then_some(session_id.as_str());
                        let _ = hub.db.update_agent_session(&agent.id, sid);
                    }
                    AgentEvent::Usage {
                        input_tokens,
                        output_tokens,
                        cost_usd,
                        source,
                    } => {
                        let date_str = AgoraHub::today_str();
                        let _ = hub.db.record_usage(&UsageEntry {
                            date_str: date_str.clone(),
                            room_id: Some(room_clone.id.clone()),
                            agent_handle: agent.handle.clone(),
                            model: agent.model.clone(),
                            input_tokens,
                            output_tokens,
                            cost_usd,
                            source,
                        });
                        if let Ok(sum) = hub.db.get_usage_summary(&date_str) {
                            hub.emit(HubEvent::UsageUpdated { summary: sum });
                        }
                    }
                    AgentEvent::DecisionRequested { reason, options } => {
                        if !is_current_owner() {
                            if let Some(tid) = remote_task_id.take() {
                                hub.mesh.remove_task_sink(&tid);
                            }
                            if let Some(tx) = remote_done_tx.take() {
                                let _ = tx.send(());
                            }
                            continue;
                        }
                        warn!("@{} 请求人工决策：{}", agent.handle, reason);
                        let valid_chain_id = hub.ensure_valid_chain_id(
                            &room_clone.id,
                            &new_id(),
                            Some(chain_id.clone()),
                        );
                        if hub
                            .post_decision_card(
                                &room_clone.id,
                                &valid_chain_id,
                                &agent.handle,
                                &reason,
                                options,
                            )
                            .is_ok()
                        {
                            // Advance cursor strictly to `delivered_seq` so faster peers' messages are never skipped!
                            let _ = hub.db.advance_agent_seen_seq(&agent.id, delivered_seq);
                        }
                        // For remote mesh runs, DecisionRequested ends the turn cleanly without hanging for FinalReply.
                        if let Some(tid) = remote_task_id.take() {
                            hub.mesh.remove_task_sink(&tid);
                            if let Some(tx) = remote_done_tx.take() {
                                let _ = tx.send(());
                            }
                            break;
                        }
                    }
                    AgentEvent::FinalReply { summary, mentions } => {
                        if !is_current_owner() {
                            if let Some(tid) = remote_task_id.take() {
                                hub.mesh.remove_task_sink(&tid);
                            }
                            if let Some(tx) = remote_done_tx.take() {
                                let _ = tx.send(());
                            }
                            continue;
                        }
                        // R-31 Turn Validity Classification: catch `exit 0` vendor error dumps
                        // (e.g. Hermes HTTP 429 / model_not_found) so invalid turns NEVER advance
                        // `last_seen_seq`, pollute context/summary, or falsely close waves/reviews!
                        if let Some(cls) = turn_classifier::classify_final_reply_text(&summary) {
                            warn!(
                                "@{} 返回内容被识别为无效轮次 ({:?})：{}",
                                agent.handle,
                                cls.outcome,
                                cls.reason.chars().take(160).collect::<String>()
                            );
                            deferred_invalid_turn = Some(cls);
                            if let Some(tid) = remote_task_id.take() {
                                hub.mesh.remove_task_sink(&tid);
                            }
                            if let Some(tx) = remote_done_tx.take() {
                                let _ = tx.send(());
                            }
                            break;
                        }

                        finished_normally = true;
                        // Universal Git-Ref Checkpoint AFTER agent finishes modifying main repo or worktree
                        let mut checkpoint_meta: Option<Value> = None;
                        let mut changed_files_count: usize = 0;
                        let mut before_ref_for_review: Option<String> = None;
                        let mut after_ref_for_review: Option<String> = None;
                        if let Some(ref cp_key) = active_checkpoint_key {
                            let after_ref = worktree::create_checkpoint(
                                &cwd,
                                cp_key,
                                &format!("after @{}", agent.handle),
                            )
                            .ok()
                            .map(|cp| cp.ref_name);
                            if let (Some(ref b_ref), Some(ref a_ref)) =
                                (&before_checkpoint_ref, &after_ref)
                            {
                                changed_files_count = worktree::diff_between_refs(&cwd, b_ref, a_ref)
                                    .map(|d| d.files.len())
                                    .unwrap_or(0);
                                before_ref_for_review = Some(b_ref.clone());
                                after_ref_for_review = Some(a_ref.clone());
                                checkpoint_meta = Some(json!({
                                    "key": cp_key,
                                    "before_ref": b_ref,
                                    "after_ref": a_ref,
                                    "changed_files": changed_files_count,
                                }));
                            }
                        }
                        // Extract optional `[propose_rule: ...]` and standalone `[refresh_review_budget]`
                        // directives cleanly before storing so internal markers never pollute chat bubbles.
                        let (no_rule_summary, proposed_rules) = extract_proposed_rules(&summary);
                        let (cleaned_summary, refresh_budget_requested) =
                            extract_refresh_review_budget(&no_rule_summary);
                        let summary = if cleaned_summary.is_empty() {
                            summary
                        } else {
                            cleaned_summary
                        };

                        hub.maybe_update_mechanical_summary(&room_clone.id, &agent.handle, &summary);

                        let reply_id = new_id();
                        let valid_chain_id = hub.ensure_valid_chain_id(
                            &room_clone.id,
                            &reply_id,
                            Some(chain_id.clone()),
                        );
                        let mut detail_obj = serde_json::Map::new();
                        detail_obj.insert("turn_outcome".to_string(), json!("valid"));
                        if !proposed_rules.is_empty() {
                            detail_obj.insert("proposed_rules".to_string(), json!(proposed_rules));
                        }
                        if refresh_budget_requested {
                            detail_obj.insert("review_budget_refreshed".to_string(), json!(true));
                        }
                        if !trace_items.is_empty() {
                            detail_obj.insert("trace".to_string(), json!(trace_items));
                        }
                        if let Some(cp_val) = checkpoint_meta {
                            detail_obj.insert("checkpoint".to_string(), cp_val);
                        }
                        if let Some(ref fb_meta) = meta.fallback_used {
                            detail_obj.insert(
                                "fallback_used".to_string(),
                                json!({
                                    "from_model": fb_meta.from_model,
                                    "to_model": fb_meta.to_model,
                                    "primary_invalid": fb_meta.primary_invalid,
                                    "promoted_primary": fb_meta.promoted_primary,
                                    "target_handle": agent.handle,
                                }),
                            );
                        }
                        let msg = Message {
                            id: reply_id.clone(),
                            room_id: room_clone.id.clone(),
                            chain_id: Some(valid_chain_id.clone()),
                            reply_to_id: None,
                            sender_handle: agent.handle.clone(),
                            msg_type: MsgType::Chat,
                            mentions: mentions.clone(),
                            summary_text: summary.clone(),
                            detail: Some(Value::Object(detail_obj)),
                            is_resolved: false,
                            created_at: now_ms(),
                        };
                        if let Err(e) = hub.db.insert_message(&msg) {
                            error!("写入 @{} 回复消息失败: {e}", agent.handle);
                        }
                        hub.append_room_history(&room_clone.id, &msg);
                        // Commit monotonic read cursor STRICTLY to `delivered_seq` (the highest rowid
                        // actually consumed before this turn started), NEVER jumping to `reply_seq`!
                        // Guarantees slow agents never skip messages posted by fast peers while thinking.
                        let _ = hub.db.advance_agent_seen_seq(&agent.id, delivered_seq);

                        info!(
                            "@{} 完成回复（{} 字，{} 次工具调用，已提交游标 seq={}）",
                            agent.handle,
                            summary.chars().count(),
                            trace_items.len(),
                            delivered_seq
                        );

                        hub.emit(HubEvent::MessageAdded {
                            room_id: room_clone.id.clone(),
                            message: msg,
                        });
                        hub.emit(HubEvent::WorktreeUpdated {
                            room_id: room_clone.id.clone(),
                        });
                        hub.maybe_trigger_milestone_summary(&room_clone.id);

                        // R-21B: If this reply belongs to a Wave 1 roundtable barrier, wait until all
                        // participants finish, then automatically open Wave 2 cross-examination.
                        // Otherwise check R-31 Autonomous-First Post-Edit Auto-Review Hook before
                        // routing explicit `@mention` debate handoffs via `maybe_auto_handoff`.
                        if !hub.on_roundtable_wave_reply(
                            &room_clone.id,
                            &valid_chain_id,
                            &agent.handle,
                            &reply_id,
                            &summary,
                        ) {
                            let handled_by_review = hub.maybe_auto_review_after_edit(
                                &room_clone.id,
                                &valid_chain_id,
                                &agent.handle,
                                &summary,
                                &mentions,
                                Some(&reply_id),
                                &cwd,
                                changed_files_count,
                                before_ref_for_review.as_deref(),
                                after_ref_for_review.as_deref(),
                                refresh_budget_requested,
                            );
                            if !handled_by_review {
                                hub.maybe_auto_handoff(
                                    &room_clone.id,
                                    &valid_chain_id,
                                    &agent.handle,
                                    &summary,
                                    &mentions,
                                    Some(&reply_id),
                                );
                            }
                        }

                        // For remote mesh runs, complete immediately so the cancel watcher and sink release cleanly.
                        if let Some(tid) = remote_task_id.take() {
                            hub.mesh.remove_task_sink(&tid);
                            if let Some(tx) = remote_done_tx.take() {
                                let _ = tx.send(());
                            }
                            break;
                        }
                    }
                    AgentEvent::Error { message } => {
                        let cls = turn_classifier::classify_error_message(&message);
                        let is_user_abort = cls.outcome == TurnOutcome::Cancelled;
                        if is_user_abort {
                            hub.roundtable_waves.lock().unwrap().remove(&chain_id);
                            warn!("@{} 任务已中止：{}", agent.handle, message);
                        } else {
                            error!("@{} 执行异常 ({:?})：{}", agent.handle, cls.outcome, message);
                        }
                        let owning = is_current_owner();
                        // Killing/timing out a Hermes CLI run leaves its local SQLite session in `paused`
                        // state (exit code 3 on next `--resume`). Proactively clear external_session_id
                        // ONLY when still owning the active handle (stop_agent already clears it on Stop).
                        if owning
                            && agent.adapter_type == adapter::CLI_HERMES
                            && (is_user_abort || message.contains("熔断") || message.contains("paused"))
                        {
                            let _ = hub.db.update_agent_session(&agent.id, None);
                        }
                        // Suppress noisy `[异常] 任务已被用户中止` when cleanly superseded by mid-task steering!
                        if !my_steered.load(Ordering::SeqCst) {
                            let partial = streamed_text.trim();
                            if !partial.is_empty() && is_user_abort {
                                // Preserve partial streamed output as a formal message with `interrupted: true`
                                // when user explicitly clicks Stop.
                                let partial_msg = Message {
                                    id: new_id(),
                                    room_id: room_clone.id.clone(),
                                    chain_id: hub.resolve_valid_chain_id(&room_clone.id, Some(chain_id.clone())),
                                    reply_to_id: None,
                                    sender_handle: agent.handle.clone(),
                                    msg_type: MsgType::Chat,
                                    mentions: vec![],
                                    summary_text: partial.to_string(),
                                    detail: Some(json!({
                                        "trace": trace_items,
                                        "partial": true,
                                        "interrupted": true,
                                        "interrupt_reason": message,
                                        "turn_outcome": "cancelled",
                                    })),
                                    is_resolved: false,
                                    created_at: now_ms(),
                                };
                                let _ = hub.db.insert_message(&partial_msg);
                                hub.append_room_history(&room_clone.id, &partial_msg);
                                hub.emit(HubEvent::MessageAdded {
                                    room_id: room_clone.id.clone(),
                                    message: partial_msg,
                                });
                            } else if is_user_abort {
                                let _ = hub.record_system_error(&room_clone.id, &chain_id, &message);
                            } else if owning {
                                // Non-abort errors (429 / model invalid / timeout / crash): route into
                                // R-31 Failure Continuity AFTER cleanup_if_owner releases the active handle!
                                deferred_invalid_turn = Some(cls);
                            }
                        }
                        if let Some(tid) = remote_task_id.take() {
                            hub.mesh.remove_task_sink(&tid);
                            if let Some(tx) = remote_done_tx.take() {
                                let _ = tx.send(());
                            }
                            break;
                        }
                    }
                    AgentEvent::TextDelta { text } => {
                        streamed_text.push_str(&text);
                        hub.emit(HubEvent::TextDelta {
                            room_id: room_clone.id.clone(),
                            agent_handle: agent.handle.clone(),
                            text,
                        });
                    }
                }
            }

            if let Some(tid) = remote_task_id.take() {
                hub.mesh.remove_task_sink(&tid);
            }
            if let Some(tx) = remote_done_tx.take() {
                let _ = tx.send(());
            }
            let _ = runner_handle.await;
            let (is_owner, next_turn) = cleanup_if_owner(
                &hub,
                &cancel_key,
                &run_id,
                &agent.id,
                &room_clone.id,
                &agent.handle,
                finished_normally,
            );
            // Only the owning run may execute failure recovery or drain the follow-up queue!
            if is_owner {
                if let Some(cls) = deferred_invalid_turn {
                    hub.handle_invalid_turn_recovery(
                        &room_clone,
                        &agent,
                        &chain_id,
                        &prompt,
                        image_path.clone(),
                        trigger_id_owned.as_deref(),
                        reply_id_owned.as_deref(),
                        &role_label,
                        &meta,
                        cls,
                        trace_items,
                        streamed_text.trim().to_string(),
                    );
                } else if let Some(turn) = next_turn {
                    let _ = hub
                        .db
                        .delete_queued_turn(&turn.shared.id, &turn.target_handle);
                    hub.dispatch_queued_turn(
                        &room_clone.id,
                        &agent.handle,
                        turn,
                        "本轮完成，自动出队续跑排队消息",
                    );
                } else if !finished_normally {
                    // PM safeguard: preserve remaining persisted user follow-ups on transient failures/timeouts
                    // so user input is NEVER silently deleted; explicit Stop clears the queue in `stop_agent`.
                    let remaining = hub.user_queued_count_for_agent(&room_clone.id, &agent.handle);
                    if remaining > 0 {
                        warn!(
                            "@{} 本轮未正常完成，已保留后续 {} 条待发送排队消息（可点「立即发送」重试或取消）",
                            agent.handle, remaining
                        );
                        hub.emit(HubEvent::RoomUpdated {
                            room_id: room_clone.id.clone(),
                        });
                    }
                }
            }
        });
    }

    fn clear_roundtable_waves_for_room(&self, room_id: &str) {
        self.roundtable_waves
            .lock()
            .unwrap()
            .retain(|_, w| w.room_id != room_id);
    }

    fn clear_review_loops_for_room(&self, room_id: &str) {
        self.review_loops
            .lock()
            .unwrap()
            .retain(|_, r| r.room_id != room_id);
        let prefix = format!("{room_id}:");
        self.delegator_by_turn
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
    }

    /// List all currently parked failed turns in `room_id` (for RoomSnapshot & UI rescue bars).
    pub fn list_pending_turns(&self, room_id: &str) -> Vec<PendingTurnInfo> {
        let mut out: Vec<PendingTurnInfo> = self
            .pending_turns
            .lock()
            .unwrap()
            .values()
            .filter(|p| p.room_id == room_id)
            .map(|p| PendingTurnInfo {
                id: p.id.clone(),
                room_id: p.room_id.clone(),
                agent_handle: p.agent_handle.clone(),
                chain_id: p.chain_id.clone(),
                outcome: p.outcome.as_str().to_string(),
                error_message: p.error_message.clone(),
                failed_model: p.failed_model.clone(),
                role_label: p.role_label.clone(),
                created_at: p.created_at,
            })
            .collect();
        out.sort_by_key(|p| p.created_at);
        out
    }

    /// Returns true if `agent_handle` currently has a parked failed turn in `room_id`.
    pub fn has_pending_turn(&self, room_id: &str, agent_handle: &str) -> bool {
        let key = format!("{room_id}:{}", agent_handle.trim().to_ascii_lowercase());
        self.pending_turns.lock().unwrap().contains_key(&key)
    }

    /// Retry a parked failed turn for `agent_handle` using its latest DB model/config.
    pub fn retry_pending_turn(
        self: &Arc<Self>,
        room_id: &str,
        agent_handle: &str,
    ) -> Result<bool> {
        let key = format!("{room_id}:{}", agent_handle.trim().to_ascii_lowercase());
        let Some(pt) = self.pending_turns.lock().unwrap().remove(&key) else {
            return Ok(false);
        };
        let _ = self.db.delete_pending_turn(room_id, &pt.agent_handle);
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let agent = self
            .db
            .get_agent_by_handle(room_id, &pt.agent_handle)?
            .ok_or_else(|| anyhow!("成员 @{} 不存在", pt.agent_handle))?;
        let _ = self.db.update_room_status(room_id, RoomStatus::Running);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        info!(
            "重试挂起轮次 -> @{}（角色：{}，模型：{:?}）",
            agent.handle, pt.role_label, agent.model
        );
        self.dispatch_to_agent_with_meta(
            &room,
            agent,
            &pt.chain_id,
            &pt.prompt,
            pt.image_path,
            pt.trigger_msg_id.as_deref(),
            pt.reply_to_id.as_deref(),
            false,
            DispatchMeta {
                retry_attempt: 0,
                tried_models: Vec::new(),
                fallback_used: None,
                role_label: Some(pt.role_label),
            },
        );
        Ok(true)
    }

    /// Resume an interrupted/timed-out parked turn from its last observed checkpoint
    /// (telling the agent to inspect existing files/background jobs and continue without redoing work).
    pub fn continue_pending_turn(
        self: &Arc<Self>,
        room_id: &str,
        agent_handle: &str,
        progress_hint: Option<&str>,
        completed_steps: Option<usize>,
    ) -> Result<bool> {
        let key = format!("{room_id}:{}", agent_handle.trim().to_ascii_lowercase());
        let Some(pt) = self.pending_turns.lock().unwrap().remove(&key) else {
            return Ok(false);
        };
        let _ = self.db.delete_pending_turn(room_id, &pt.agent_handle);
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let agent = self
            .db
            .get_agent_by_handle(room_id, &pt.agent_handle)?
            .ok_or_else(|| anyhow!("成员 @{} 不存在", pt.agent_handle))?;
        let _ = self.db.update_room_status(room_id, RoomStatus::Running);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        let steps_note = completed_steps
            .filter(|&n| n > 0)
            .map(|n| format!("中断前已执行：{n} 步。\n"))
            .unwrap_or_default();
        let excerpt = progress_hint
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                let tail: String = s.chars().rev().take(800).collect::<String>().chars().rev().collect();
                format!("中断前最后输出进展：\n{tail}\n\n")
            })
            .unwrap_or_default();
        let resume_prompt = format!(
            "【断点续跑】上一轮任务在中途中断/超时（不是让你从头再来）。\n\
            {steps_note}{excerpt}\
            请先核查本机或远端已有文件、进程与后台任务的实际进度，然后从断点接着完成后续步骤，不要重复已完成的工作。\n\n\
            原任务要求：\n{}",
            pt.prompt
        );
        info!(
            "断点续跑挂起轮次 -> @{}（角色：{}，模型：{:?}，前轮步数：{:?}）",
            agent.handle, pt.role_label, agent.model, completed_steps
        );
        self.dispatch_to_agent_with_meta(
            &room,
            agent,
            &pt.chain_id,
            &resume_prompt,
            pt.image_path,
            pt.trigger_msg_id.as_deref(),
            pt.reply_to_id.as_deref(),
            false,
            DispatchMeta {
                retry_attempt: 0,
                tried_models: Vec::new(),
                fallback_used: None,
                role_label: Some(pt.role_label),
            },
        );
        Ok(true)
    }

    /// Transfer a parked failed turn from `from_handle` to another room member `to_handle`.
    /// Swaps Wave 1 participation seamlessly if the failed turn belonged to an active Roundtable wave.
    pub fn transfer_pending_turn(
        self: &Arc<Self>,
        room_id: &str,
        from_handle: &str,
        to_handle: &str,
    ) -> Result<bool> {
        let from_lower = from_handle.trim().to_ascii_lowercase();
        let to_lower = to_handle.trim().to_ascii_lowercase();
        if from_lower == to_lower {
            return self.retry_pending_turn(room_id, &from_lower);
        }
        let key = format!("{room_id}:{from_lower}");
        let Some(pt) = self.pending_turns.lock().unwrap().remove(&key) else {
            return Ok(false);
        };
        let _ = self.db.delete_pending_turn(room_id, &pt.agent_handle);
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let target = self
            .db
            .get_agent_by_handle(room_id, &to_lower)?
            .ok_or_else(|| anyhow!("目标成员 @{to_lower} 不存在"))?;

        // If `from_handle` was part of an active Wave 1 roundtable barrier, swap it cleanly.
        {
            let mut waves = self.roundtable_waves.lock().unwrap();
            if let Some(wave) = waves.get_mut(&pt.chain_id) {
                let to_already_in = wave
                    .participants
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(&to_lower));
                if to_already_in {
                    wave.participants
                        .retain(|h| !h.eq_ignore_ascii_case(&from_lower));
                } else if let Some(slot) = wave
                    .participants
                    .iter_mut()
                    .find(|h| h.eq_ignore_ascii_case(&from_lower))
                {
                    *slot = target.handle.clone();
                }
            }
        }

        let _ = self.db.update_room_status(room_id, RoomStatus::Running);
        let handoff_prompt = format!(
            "[任务转交接手]\n原执行成员 @{} 因模型异常未能完成本轮（角色：{}），现由你接手处理同一任务：\n\n{}",
            pt.agent_handle, pt.role_label, pt.prompt
        );
        info!(
            "将 @{} 的挂起轮次转交由 @{} 接手（角色：{}）",
            pt.agent_handle, target.handle, pt.role_label
        );
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        self.dispatch_to_agent_with_meta(
            &room,
            target,
            &pt.chain_id,
            &handoff_prompt,
            pt.image_path,
            pt.trigger_msg_id.as_deref(),
            pt.reply_to_id.as_deref(),
            false,
            DispatchMeta {
                retry_attempt: 0,
                tried_models: Vec::new(),
                fallback_used: None,
                role_label: Some(pt.role_label),
            },
        );
        Ok(true)
    }

    /// Discard a parked failed turn (and unblock any waiting Wave 1 roundtable barrier).
    pub fn dismiss_pending_turn(&self, room_id: &str, agent_handle: &str) -> Result<bool> {
        let lower = agent_handle.trim().to_ascii_lowercase();
        let key = format!("{room_id}:{lower}");
        let removed = self.pending_turns.lock().unwrap().remove(&key);
        let _ = self.db.delete_pending_turn(room_id, &lower);
        if let Some(pt) = removed {
            let mut waves = self.roundtable_waves.lock().unwrap();
            if let Some(wave) = waves.get_mut(&pt.chain_id) {
                wave.participants
                    .retain(|h| !h.eq_ignore_ascii_case(&lower));
                if wave.participants.len() < 2 {
                    waves.remove(&pt.chain_id);
                }
            }
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
            return Ok(true);
        }
        Ok(false)
    }

    /// R-31 Failure Continuity Pipeline: runs AFTER `cleanup_if_owner` releases the active run
    /// handle so auto-retry and fallback model takeover never race against `cancels`.
    #[allow(clippy::too_many_arguments)]
    fn handle_invalid_turn_recovery(
        self: &Arc<Self>,
        room: &Room,
        agent: &Agent,
        chain_id: &str,
        prompt: &str,
        image_path: Option<String>,
        trigger_msg_id: Option<&str>,
        reply_to_id: Option<&str>,
        role_label: &str,
        meta: &DispatchMeta,
        cls: TurnClassification,
        trace_items: Vec<Value>,
        partial_text: String,
    ) {
        let policy = self.db.resolve_room_policy(&room.id);
        let latest_agent = self
            .db
            .get_agent_by_handle(&room.id, &agent.handle)
            .ok()
            .flatten()
            .unwrap_or_else(|| agent.clone());
        let current_model = agent
            .model
            .clone()
            .or_else(|| latest_agent.model.clone());

        // Branch 1: Automatic backoff retry for transient errors (429 / 503 / network jitter).
        // `ModelInvalid` skips pointless retries and falls directly to Branch 2 (fallback pool).
        if cls.outcome == TurnOutcome::TransientError
            && meta.retry_attempt < policy.transient_retry_count
        {
            let next_attempt = meta.retry_attempt + 1;
            let delay_secs = cls
                .retry_after_secs
                .map(|s| s.min(15))
                .unwrap_or_else(|| if meta.retry_attempt == 0 { 3 } else { 10 });
            let pt_key = format!("{}:{}", room.id, agent.handle.to_ascii_lowercase());
            let my_gen = self.retry_timer_gen.fetch_add(1, Ordering::SeqCst) + 1;
            let (timer_tx, mut timer_rx) = watch::channel(false);
            if let Some((_, old)) = self
                .retry_timers
                .lock()
                .unwrap()
                .insert(pt_key.clone(), (my_gen, timer_tx))
            {
                let _ = old.send(true);
            }
            let _ = self
                .db
                .update_agent_status(&agent.id, AgentStatus::Thinking);
            let _ = self.db.update_room_status(&room.id, RoomStatus::Running);
            self.emit(HubEvent::AgentStatusChanged {
                room_id: room.id.clone(),
                agent_handle: agent.handle.clone(),
                status: AgentStatus::Thinking,
                label: format!(
                    "模型繁忙/异常，{delay_secs}s 后自动重试 ({next_attempt}/{})...",
                    policy.transient_retry_count
                ),
            });
            warn!(
                "@{} 遇到瞬时异常，将在 {delay_secs}s 后自动退避重试 ({next_attempt}/{})",
                agent.handle, policy.transient_retry_count
            );

            let hub = Arc::clone(self);
            let room_id = room.id.clone();
            let handle = agent.handle.clone();
            let agent_id = agent.id.clone();
            let chain_owned = chain_id.to_string();
            let prompt_owned = prompt.to_string();
            let trigger_owned = trigger_msg_id.map(str::to_string);
            let reply_owned = reply_to_id.map(str::to_string);
            let mut next_meta = meta.clone();
            next_meta.retry_attempt = next_attempt;
            next_meta.role_label = Some(role_label.to_string());
            let model_override = agent.model.clone();
            let cancel_key_check = format!("{}:{}", room.id, agent.handle);

            tokio::spawn(async move {
                let cancelled = tokio::select! {
                    _ = tokio::time::sleep(std::time::Duration::from_secs(delay_secs)) => false,
                    _ = timer_rx.changed() => true,
                };
                // Generation guard (P0 #3): only remove & flip Idle if WE are still the active timer
                // and no brand-new run has already started for this agent!
                let still_owner = {
                    let mut timers = hub.retry_timers.lock().unwrap();
                    if timers.get(&pt_key).map(|(g, _)| *g) == Some(my_gen) {
                        timers.remove(&pt_key);
                        true
                    } else {
                        false
                    }
                };
                if cancelled || !still_owner {
                    if still_owner
                        && !hub.cancels.lock().unwrap().contains_key(&cancel_key_check)
                    {
                        let _ = hub.db.update_agent_status(&agent_id, AgentStatus::Idle);
                        hub.reconcile_room_status(&room_id);
                    }
                    return;
                }
                let Ok(Some(fresh_room)) = hub.db.get_room(&room_id) else {
                    return;
                };
                let Ok(Some(mut fresh_agent)) = hub.db.get_agent_by_handle(&room_id, &handle) else {
                    return;
                };
                if next_meta.fallback_used.is_some() {
                    fresh_agent.model = model_override;
                }
                hub.dispatch_to_agent_with_meta(
                    &fresh_room,
                    fresh_agent,
                    &chain_owned,
                    &prompt_owned,
                    image_path,
                    trigger_owned.as_deref(),
                    reply_owned.as_deref(),
                    false,
                    next_meta,
                );
            });
            return;
        }

        // Branch 2: Automatic fallback model pool takeover (per-room agent override > global engine default).
        // `AccountError` (401 / invalid API key) intentionally skips this branch and parks immediately!
        if matches!(
            cls.outcome,
            TurnOutcome::TransientError | TurnOutcome::ModelInvalid
        ) {
            let mut tried = meta.tried_models.clone();
            if let Some(ref cm) = current_model {
                if !tried.iter().any(|x| x == cm) {
                    tried.push(cm.clone());
                }
            }
            let candidates = self.db.resolve_agent_fallbacks(&latest_agent);
            if let Some(next_model) = candidates
                .into_iter()
                .find(|c| !tried.iter().any(|t| t == c))
            {
                let original_primary = meta
                    .fallback_used
                    .as_ref()
                    .and_then(|f| f.from_model.clone())
                    .or_else(|| latest_agent.model.clone());
                let primary_invalid = meta
                    .fallback_used
                    .as_ref()
                    .map(|f| f.primary_invalid)
                    .unwrap_or(cls.outcome == TurnOutcome::ModelInvalid);

                let promoted_primary =
                    policy.fallback_persistence == FallbackPersistence::UpdatePrimary;
                if promoted_primary {
                    let _ = self.db.update_agent_model(
                        &room.id,
                        &latest_agent.id,
                        Some(&next_model),
                        latest_agent.reasoning.as_deref(),
                    );
                }

                let mut next_agent = latest_agent.clone();
                next_agent.model = Some(next_model.clone());
                tried.push(next_model.clone());

                warn!(
                    "@{} 模型不可用（{:?}），自动切换备用模型 `{next_model}` 续跑（策略：{:?}）",
                    agent.handle, cls.outcome, policy.fallback_persistence
                );
                self.emit(HubEvent::AgentStatusChanged {
                    room_id: room.id.clone(),
                    agent_handle: agent.handle.clone(),
                    status: AgentStatus::Thinking,
                    label: format!("已自动切换备用模型 {next_model} 续跑..."),
                });
                self.emit(HubEvent::RoomUpdated {
                    room_id: room.id.clone(),
                });

                let fresh_room = self
                    .db
                    .get_room(&room.id)
                    .ok()
                    .flatten()
                    .unwrap_or_else(|| room.clone());
                self.dispatch_to_agent_with_meta(
                    &fresh_room,
                    next_agent,
                    chain_id,
                    prompt,
                    image_path,
                    trigger_msg_id,
                    reply_to_id,
                    false,
                    DispatchMeta {
                        retry_attempt: 0,
                        tried_models: tried,
                        fallback_used: Some(FallbackUsedMeta {
                            from_model: original_primary,
                            to_model: next_model,
                            primary_invalid,
                            promoted_primary,
                        }),
                        role_label: Some(role_label.to_string()),
                    },
                );
                return;
            }
        }

        // Branch 3: Park `PendingTurn` (persisted in SQLite so buttons survive restart!)
        let pt_id = new_id();
        let pt_created = now_ms();
        let pt_key = format!("{}:{}", room.id, agent.handle.to_ascii_lowercase());
        let pt = PendingTurn {
            id: pt_id.clone(),
            room_id: room.id.clone(),
            agent_handle: agent.handle.clone(),
            chain_id: chain_id.to_string(),
            prompt: prompt.to_string(),
            image_path: image_path.clone(),
            trigger_msg_id: trigger_msg_id.map(str::to_string),
            reply_to_id: reply_to_id.map(str::to_string),
            role_label: role_label.to_string(),
            outcome: cls.outcome,
            error_message: cls.reason.clone(),
            failed_model: current_model.clone(),
            created_at: pt_created,
        };
        let _ = self.db.upsert_pending_turn(&PendingTurnRecord {
            id: pt.id.clone(),
            room_id: pt.room_id.clone(),
            agent_handle: pt.agent_handle.clone(),
            chain_id: pt.chain_id.clone(),
            prompt: pt.prompt.clone(),
            image_path: pt.image_path.clone(),
            trigger_msg_id: pt.trigger_msg_id.clone(),
            reply_to_id: pt.reply_to_id.clone(),
            role_label: pt.role_label.clone(),
            outcome: pt.outcome.as_str().to_string(),
            error_message: pt.error_message.clone(),
            failed_model: pt.failed_model.clone(),
            created_at: pt.created_at,
        });
        self.pending_turns.lock().unwrap().insert(pt_key, pt);

        let headline = match cls.outcome {
            TurnOutcome::AccountError => "API 密钥或账户认证失效，本轮未完成（已停止重试）",
            TurnOutcome::ModelInvalid => "模型失效或额度不足，本轮未完成",
            TurnOutcome::Timeout => "执行超时熔断，本轮未完成",
            _ => "模型繁忙或临时异常，本轮未完成",
        };
        let summary_text = if partial_text.is_empty() {
            format!("[{headline}] {}", cls.reason)
        } else {
            format!(
                "{partial_text}\n\n---\n[{headline}] {}",
                cls.reason
            )
        };
        let valid_chain_id =
            self.resolve_valid_chain_id(&room.id, Some(chain_id.to_string()));
        let fail_msg = Message {
            id: new_id(),
            room_id: room.id.clone(),
            chain_id: valid_chain_id,
            reply_to_id: None,
            sender_handle: agent.handle.clone(),
            msg_type: MsgType::Chat,
            mentions: vec![],
            summary_text,
            detail: Some(json!({
                "turn_outcome": cls.outcome.as_str(),
                "error_message": cls.reason,
                "failed_model": current_model,
                "pending_turn_id": pt_id,
                "target_handle": agent.handle,
                "role_label": role_label,
                "retry_attempts_used": meta.retry_attempt,
                "tried_models": meta.tried_models,
                "trace": trace_items,
                "partial": !partial_text.is_empty(),
            })),
            is_resolved: false,
            created_at: now_ms(),
        };
        if let Err(e) = self.db.insert_message(&fail_msg) {
            error!("写入 @{} 失败续跑卡片失败: {e}", agent.handle);
        }
        self.emit(HubEvent::MessageAdded {
            room_id: room.id.clone(),
            message: fail_msg,
        });
        self.emit(HubEvent::RoomUpdated {
            room_id: room.id.clone(),
        });
    }

    /// R-31 Autonomous-First Post-Edit Auto-Review Hook (fused into Roundtable mode).
    ///
    /// Rules:
    /// 1. If the sender is the active Reviewer on `chain_id`, process `[refresh_review_budget]`
    ///    and close or maintain `review_loops` cleanly, then return `false` so normal `@mention` runs.
    /// 2. If the sender modified files (`changed_files > 0`) AND ALREADY `@mentioned` another
    ///    runnable room peer, **back off completely** (autonomy first!) and return `false`.
    /// 3. ONLY when `changed_files > 0` AND no peer was `@mentioned` AND `policy.auto_review_enabled`
    ///    AND Roundtable mode AND git repo: deterministically select an independent Reviewer and
    ///    dispatch the Diff + 0-Token pre-check (with reviewer-refreshable cycle budget & 12-round hard cap).
    #[allow(clippy::too_many_arguments)]
    fn maybe_auto_review_after_edit(
        self: &Arc<Self>,
        room_id: &str,
        chain_id: &str,
        sender: &str,
        _summary: &str,
        mentions: &[String],
        source_msg_id: Option<&str>,
        cwd: &str,
        changed_files: usize,
        before_ref: Option<&str>,
        after_ref: Option<&str>,
        refresh_budget_requested: bool,
    ) -> bool {
        let Ok(Some(room)) = self.db.get_room(room_id) else {
            return false;
        };
        let Ok(agents) = self.db.list_agents(room_id) else {
            return false;
        };
        let policy = self.db.resolve_room_policy(room_id);
        let sender_lower = sender.to_ascii_lowercase();

        let is_runnable_peer = |a: &Agent| -> bool {
            if a.handle.eq_ignore_ascii_case(&sender_lower) {
                return false;
            }
            if a.adapter_type == adapter::MCP_CLIENT {
                self.has_live_mcp_listener(&a.handle) || self.is_mcp_busy_online(a)
            } else {
                true
            }
        };

        // Case A: Sender is currently acting as Reviewer for this chain.
        let is_active_reviewer = {
            let mut loops = self.review_loops.lock().unwrap();
            if let Some(st) = loops.get_mut(chain_id) {
                if st.reviewer_handle.eq_ignore_ascii_case(&sender_lower) {
                    if policy.auto_review_allow_refresh && refresh_budget_requested {
                        st.rounds_in_cycle = 0;
                        info!(
                            "复检者 @{} 确认有实质推进，已动态刷新改-审轮次预算（累计 {}/{} 轮）",
                            sender, st.total_rounds, REVIEW_HARD_CEILING_ROUNDS
                        );
                    }
                    let mentions_other_peer = mentions.iter().any(|m| {
                        agents
                            .iter()
                            .any(|a| a.handle.eq_ignore_ascii_case(m) && is_runnable_peer(a))
                    });
                    if mentions_other_peer {
                        // Record reviewer as delegator for the worker it just requested fixes from.
                        let worker_key = format!("{room_id}:{}", st.worker_handle.to_ascii_lowercase());
                        self.delegator_by_turn
                            .lock()
                            .unwrap()
                            .insert(worker_key, sender_lower.clone());
                    } else {
                        // Reviewer converged / approved without further `@mention` -> close review loop!
                        loops.remove(chain_id);
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if is_active_reviewer {
            return false;
        }

        // Record delegator whenever any peer explicitly `@mentions` another peer in conversation.
        let explicit_peers: Vec<&Agent> = agents
            .iter()
            .filter(|a| {
                is_runnable_peer(a)
                    && mentions.iter().any(|m| m.eq_ignore_ascii_case(&a.handle))
            })
            .collect();
        for peer in &explicit_peers {
            let k = format!("{room_id}:{}", peer.handle.to_ascii_lowercase());
            self.delegator_by_turn
                .lock()
                .unwrap()
                .insert(k, sender_lower.clone());
        }

        // Only engage safety-net hook when actual code files changed.
        if changed_files == 0 {
            return false;
        }

        // Autonomous-First Guard: if Worker ALREADY `@mentioned` a peer to inspect/sync, back off!
        if !explicit_peers.is_empty() {
            return false;
        }

        if !policy.auto_review_enabled
            || room.collab_mode != CollabMode::Peer
            || room.repo_path.trim().is_empty()
        {
            return false;
        }

        // Deterministic Reviewer Selection:
        // 1) Active review loop reviewer -> 2) `delegator_by_turn[worker]` -> 3) Recent peer in chain -> 4) Sidebar rank #1 other runnable agent.
        let preferred_handle: Option<String> = {
            let from_loop = self
                .review_loops
                .lock()
                .unwrap()
                .get(chain_id)
                .map(|s| s.reviewer_handle.clone());
            let from_delegator = self
                .delegator_by_turn
                .lock()
                .unwrap()
                .get(&format!("{room_id}:{sender_lower}"))
                .cloned();
            from_loop.or(from_delegator)
        };

        let reviewer = preferred_handle
            .as_deref()
            .and_then(|h| {
                agents
                    .iter()
                    .find(|a| a.handle.eq_ignore_ascii_case(h) && is_runnable_peer(a))
            })
            .or_else(|| {
                // Recent substantive peer who spoke in this chain
                self.db
                    .list_recent_substantive_messages(room_id, 12)
                    .ok()
                    .and_then(|msgs| {
                        msgs.into_iter().rev().find_map(|(_, m)| {
                            if m.chain_id.as_deref() == Some(chain_id)
                                && m.sender_handle != SENDER_HUMAN
                                && !m.sender_handle.eq_ignore_ascii_case(&sender_lower)
                            {
                                agents.iter().find(|a| {
                                    a.handle.eq_ignore_ascii_case(&m.sender_handle)
                                        && is_runnable_peer(a)
                                })
                            } else {
                                None
                            }
                        })
                    })
            })
            .or_else(|| agents.iter().find(|a| is_runnable_peer(a)))
            .cloned();

        let Some(reviewer) = reviewer else {
            return false;
        };

        // Compute 0-Token mechanical diff pre-check & real content hash between `before_ref` and `after_ref` (P0 #2).
        let diff_res = match (before_ref, after_ref) {
            (Some(b), Some(a)) => worktree::diff_between_refs(cwd, b, a).ok(),
            _ => None,
        };
        let (file_list, diff_excerpt, diff_sig) = if let Some(ref d) = diff_res {
            let files: Vec<String> = d
                .files
                .iter()
                .take(20)
                .map(|f| format!("- {} (+{} / -{})", f.path, f.additions, f.deletions))
                .collect();
            let mut sorted_paths: Vec<&str> = d.files.iter().map(|f| f.path.as_str()).collect();
            sorted_paths.sort_unstable();
            let sig_input = format!("{}\n{}", sorted_paths.join("|"), d.unified_diff);
            let sig = assets::compute_skill_hash(&sig_input)[..16].to_string();
            let excerpt: String = d.unified_diff.chars().take(3600).collect();
            (files.join("\n"), excerpt, sig)
        } else {
            (format!("- 本轮共改动 {changed_files} 个文件"), String::new(), format!("count:{changed_files}"))
        };

        // Budget & non-progress guard
        enum BudgetGate {
            Proceed { cycle_round: u8, total_round: u8 },
            CycleCap { cycle_cap: u8, total_round: u8 },
            HardStop { reason: String },
        }

        let gate = {
            let mut loops = self.review_loops.lock().unwrap();
            let st = loops.entry(chain_id.to_string()).or_insert_with(|| ReviewLoopState {
                room_id: room_id.to_string(),
                worker_handle: sender.to_string(),
                reviewer_handle: reviewer.handle.clone(),
                rounds_in_cycle: 0,
                total_rounds: 0,
                last_diff_sig: None,
                no_progress_streak: 0,
            });
            st.worker_handle = sender.to_string();
            st.reviewer_handle = reviewer.handle.clone();
            if st.last_diff_sig.as_deref() == Some(diff_sig.as_str()) {
                st.no_progress_streak += 1;
            } else {
                st.no_progress_streak = 0;
                st.last_diff_sig = Some(diff_sig.clone());
            }

            if st.total_rounds >= REVIEW_HARD_CEILING_ROUNDS {
                BudgetGate::HardStop {
                    reason: format!(
                        "改后自动复检已达硬上限（累计 {REVIEW_HARD_CEILING_ROUNDS} 轮），为防止死循环已暂停交由人工裁定。"
                    ),
                }
            } else if st.no_progress_streak >= 2 {
                BudgetGate::HardStop {
                    reason: format!(
                        "检测到 @{} 连续 2 轮代码改动量无明显推进（{}），已暂停自动复检交由人工拍板。",
                        sender, diff_sig
                    ),
                }
            } else if st.rounds_in_cycle >= policy.auto_review_rounds {
                BudgetGate::CycleCap {
                    cycle_cap: policy.auto_review_rounds,
                    total_round: st.total_rounds,
                }
            } else {
                st.rounds_in_cycle += 1;
                st.total_rounds += 1;
                BudgetGate::Proceed {
                    cycle_round: st.rounds_in_cycle,
                    total_round: st.total_rounds,
                }
            }
        };

        let review_prompt = format!(
            "[改后自动复检 · 保底闭环]\n\
             @{} 刚刚修改了 {changed_files} 个文件并提交回复（未主动指定复检人，引擎按规则自动邀请你做独立复检）。\n\n\
             【本轮改动清单（0-Token 机械预检）】\n{}\n{}\n\
             【复检要求】\n\
             1. 请直接对照改动 Diff / 源码核查是否存在逻辑漏洞、回归风险、漏改项或未验证点；\n\
             2. 若发现硬伤或必须修复的问题，请在文末明确 `@{}` 要求修复{}；\n\
             3. 若确认无问题可直接收口，请给出简短通过结论且**不要 `@` 任何人**，讨论将自动结束。",
            sender,
            file_list,
            if diff_excerpt.is_empty() {
                String::new()
            } else {
                format!("\n【Diff 摘录】\n```diff\n{diff_excerpt}\n```\n")
            },
            sender,
            if policy.auto_review_allow_refresh {
                "（如你确认本轮有实质推进但还需额外改-审轮次，可在回复中附上 `[refresh_review_budget]` 刷新本周期 3 轮预算）"
            } else {
                ""
            }
        );

        match gate {
            BudgetGate::Proceed {
                cycle_round,
                total_round,
            } => {
                info!(
                    "改后自动复检保底触发：@{} 修改 {} 个文件未 @ 同伴 -> 自动派发 @{} 复检（周期 {}/{} · 累计 {}/{}）",
                    sender,
                    changed_files,
                    reviewer.handle,
                    cycle_round,
                    policy.auto_review_rounds,
                    total_round,
                    REVIEW_HARD_CEILING_ROUNDS
                );
                self.dispatch_to_agent_with_meta(
                    &room,
                    reviewer,
                    chain_id,
                    &review_prompt,
                    None,
                    source_msg_id,
                    None,
                    false,
                    DispatchMeta {
                        retry_attempt: 0,
                        tried_models: Vec::new(),
                        fallback_used: None,
                        role_label: Some(format!("代码复检 ({cycle_round}/{})", policy.auto_review_rounds)),
                    },
                );
                true
            }
            BudgetGate::CycleCap {
                cycle_cap,
                total_round,
            } => {
                let _ = self.post_decision_card_with_extra(
                    room_id,
                    chain_id,
                    SENDER_SYSTEM,
                    &format!(
                        "本周期已连续完成 {cycle_cap} 轮改-审（累计 {total_round}/{REVIEW_HARD_CEILING_ROUNDS} 轮），@{} 仍有新的代码改动（{changed_files} 个文件），是否继续交由 @{} 复检？",
                        sender, reviewer.handle
                    ),
                    vec![
                        DecisionOption {
                            id: "extend_review_3".into(),
                            label: "再续 3 轮复检".into(),
                            detail: format!("重置本周期计数，立即请 @{} 复检本次改动", reviewer.handle),
                            recommended: true,
                        },
                        DecisionOption {
                            id: "stop_chain".into(),
                            label: "到此收口（人工接管）".into(),
                            detail: "停止自动复检，由人工审阅 Diff 决定下一步".into(),
                            recommended: false,
                        },
                    ],
                    Some(json!({
                        "pending_review": {
                            "reviewer_handle": reviewer.handle,
                            "prompt": review_prompt,
                            "source_msg_id": source_msg_id,
                        }
                    })),
                );
                true
            }
            BudgetGate::HardStop { reason } => {
                let _ = self.post_decision_card_with_extra(
                    room_id,
                    chain_id,
                    SENDER_SYSTEM,
                    &reason,
                    vec![
                        DecisionOption {
                            id: "stop_chain".into(),
                            label: "已知晓，人工接管".into(),
                            detail: "结束当前自动复检循环".into(),
                            recommended: true,
                        },
                    ],
                    None,
                );
                true
            }
        }
    }

    /// Record a Wave 1 roundtable reply. Returns `true` if the chain belonged to an active
    /// Wave 1 barrier (suppressing premature Wave 1 handoffs and automatically firing Wave 2
    /// cross-examination as soon as the last participant finishes).
    fn on_roundtable_wave_reply(
        self: &Arc<Self>,
        room_id: &str,
        chain_id: &str,
        sender: &str,
        reply_msg_id: &str,
        summary_text: &str,
    ) -> bool {
        let finished_wave: Option<RoundtableWave> = {
            let mut map = self.roundtable_waves.lock().unwrap();
            let Some(wave) = map.get_mut(chain_id) else {
                return false;
            };
            if !wave
                .completed
                .iter()
                .any(|(h, _, _)| h.eq_ignore_ascii_case(sender))
            {
                wave.completed.push((
                    sender.to_string(),
                    reply_msg_id.to_string(),
                    summary_text.to_string(),
                ));
            }
            if wave.completed.len() >= wave.participants.len() {
                map.remove(chain_id)
            } else {
                return true;
            }
        };

        let Some(wave) = finished_wave else {
            return true;
        };
        let Ok(Some(room)) = self.db.get_room(room_id) else {
            return true;
        };
        let effective_hops = self.effective_max_auto_hops(room_id);
        if room.collab_mode != CollabMode::Peer || effective_hops == 0 {
            self.reconcile_room_status(room_id);
            return true;
        }
        let hops = self.db.increment_chain_hops(chain_id).unwrap_or(1);
        if effective_hops > 0 && hops > effective_hops {
            self.reconcile_room_status(room_id);
            return true;
        }

        let Ok(agents) = self.db.list_agents(room_id) else {
            return true;
        };
        // Pick the EARLIEST Wave 1 finisher (`completed[0]`, NOT the last speaker who just finished!)
        // so: (a) the same agent never posts two consecutive bubbles, (b) the opener is already idle
        // and starts immediately, and (c) the opener gets to respond directly to the later peer's
        // newly-posted points/risks.
        let opener = wave
            .completed
            .iter()
            .find_map(|(h, _, _)| {
                if h.eq_ignore_ascii_case(sender) {
                    None
                } else {
                    agents.iter().find(|a| a.handle.eq_ignore_ascii_case(h))
                }
            })
            .or_else(|| {
                wave.participants
                    .iter()
                    .find_map(|h| agents.iter().find(|a| a.handle == *h))
            })
            .cloned();
        let Some(opener) = opener else {
            self.reconcile_room_status(room_id);
            return true;
        };

        // Embed every other peer's actual Wave 1 reply verbatim (capped per peer) directly into
        // the Wave 2 prompt AND pass `trigger_msg_id: None` so `build_agent_context_with_stats`
        // can NEVER filter out the peer reply via `included_ids`.
        let mut peer_handles: Vec<String> = Vec::new();
        let mut peer_blocks: Vec<String> = Vec::new();
        for (h, _, body) in &wave.completed {
            if h.eq_ignore_ascii_case(&opener.handle) {
                continue;
            }
            peer_handles.push(format!("@{h}"));
            let excerpt: String = body.chars().take(2400).collect();
            let suffix = if body.chars().count() > 2400 {
                "\n…（已截断，完整内容见群聊记录）"
            } else {
                ""
            };
            peer_blocks.push(format!("--- @{h} 的第 1 轮观点 ---\n{excerpt}{suffix}"));
        }

        let cross_prompt = format!(
            "[圆桌第 2 轮 · 自动交叉互评]\n\
             第 1 轮全员独立作答已结束，以下是同伴（{}）刚刚发表的完整观点：\n\n{}\n\n\
             【互评与互辩要求】\n\
             1. 请逐条正面回应同伴提出的观点、风险或漏洞：明确说明你认同哪条、反驳哪条、以及对方还漏了什么硬伤（精炼不复读）；\n\
             2. 只要你提出了任何新的反对意见、硬伤指正、补充风险/约束或需要对方确认/修正的点，必须在文末明确 `@对方成员名` 触发对方自动回辩——绝不允许自己提完新风险/约束又自说自话“无需再辩、不再 @ 任何人”！\n\
             3. 只有当你完全认同同伴全部观点、无任何新风险/新约束需要对方确认时，才可以给出简短收敛结论且不加 @。",
            peer_handles.join("、"),
            peer_blocks.join("\n\n")
        );

        let cap_label = if effective_hops < 0 {
            "不限上限".to_string()
        } else {
            format!("{hops}/{effective_hops} 轮")
        };
        info!(
            "圆桌第 1 轮全员答毕，自动开启第 2 轮交叉互评 -> @{}（已内嵌 {} 位同伴观点，{cap_label}）",
            opener.handle,
            peer_blocks.len()
        );
        self.dispatch_to_agent_with_context(
            &room,
            opener,
            chain_id,
            &cross_prompt,
            None,
            None,
            None,
        );
        true
    }

    /// Auto-route AI-to-AI `@mention` handoffs while respecting configurable `max_auto_hops`
    /// (`-1` = unlimited until consensus, `0` = manual approval every hop, `N > 0` = cap at N).
    fn maybe_auto_handoff(
        self: &Arc<Self>,
        room_id: &str,
        chain_id: &str,
        sender: &str,
        content: &str,
        mentions: &[String],
        source_msg_id: Option<&str>,
    ) {
        let Ok(Some(room)) = self.db.get_room(room_id) else {
            return;
        };
        let Ok(agents) = self.db.list_agents(room_id) else {
            return;
        };
        let next_targets: Vec<Agent> = agents
            .into_iter()
            .filter(|a| a.handle != sender && mentions.iter().any(|m| m == &a.handle))
            .collect();
        if next_targets.is_empty() {
            self.reconcile_room_status(room_id);
            return;
        }

        let effective_hops = self.effective_max_auto_hops(room_id);
        let hops = self.db.increment_chain_hops(chain_id).unwrap_or(1);
        if effective_hops == 0 || (effective_hops > 0 && hops > effective_hops) {
            let names = next_targets
                .iter()
                .map(|a| format!("@{}", a.handle))
                .collect::<Vec<_>>()
                .join(" ");
            warn!(
                "协作自动轮数已达上限 ({effective_hops})，已暂停 @{sender} 向 {names} 的自动转交并等待人工确认"
            );
            let target_handles: Vec<String> =
                next_targets.iter().map(|a| a.handle.clone()).collect();
            let _ = self.post_decision_card_with_extra(
                room_id,
                chain_id,
                SENDER_SYSTEM,
                &format!(
                    "已达到当前自动协作轮数上限 ({effective_hops} 轮)，@{} 希望继续转交 {}，请确认是否放行。",
                    sender, names
                ),
                vec![
                    DecisionOption {
                        id: "extend_2".into(),
                        label: "延长 2 轮讨论".into(),
                        detail: "放行本次转交并将当前上限临时 +2".into(),
                        recommended: true,
                    },
                    DecisionOption {
                        id: "stop_chain".into(),
                        label: "结束本轮协作".into(),
                        detail: "停在当前结论，由人工接管".into(),
                        recommended: false,
                    },
                ],
                Some(json!({
                    "pending_handoff": {
                        "sender": sender,
                        "content": content,
                        "targets": target_handles,
                    }
                })),
            );
            return;
        }

        let is_roundtable = room.collab_mode == CollabMode::Peer;
        let cap_label = if effective_hops < 0 {
            format!("第 {hops} 轮 · 不限上限")
        } else {
            format!("第 {hops}/{effective_hops} 轮")
        };
        for target in next_targets {
            info!(
                "自动{}：@{sender} -> @{}（{cap_label}）",
                if is_roundtable { "圆桌互辩" } else { "协作转交" },
                target.handle
            );
            let forwarded = if is_roundtable {
                format!(
                    "来自 @{sender} 的圆桌质疑/回应（第 {hops} 轮交锋）：\n{content}\n\n\
                     [圆桌互辩原则] 请直接针对上述分歧点、硬伤或补充点逐条正面回应（有依据就举证，对方说得对就干脆认账修正，不客套不复读）：\n\
                     - 只要你提出了任何新的反对意见、硬伤指正、补充风险/约束或仍未消解的分歧，必须在文末明确写 `@{sender}` 触发对方继续回辩（绝不允许提完新风险又自说自话“不再 @ 任何人”）；\n\
                     - 只有当你完全采纳对方观点、无任何新增异议或待对方确认的约束时，才可以给出收敛结论且不加 @。"
                )
            } else {
                format!("来自 @{sender} 的协作消息：\n{content}")
            };
            self.dispatch_to_agent_with_context(
                &room,
                target,
                chain_id,
                &forwarded,
                None,
                source_msg_id,
                None,
            );
        }
    }

    pub fn ensure_worktree(&self, room: &Room, agent: &Agent, task_hint: &str) -> Result<WorktreeRecord> {
        if let Some(existing) = self.db.get_active_worktree_for_agent(&room.id, &agent.id)? {
            if std::path::Path::new(&existing.worktree_path).exists() {
                return Ok(existing);
            }
        }
        let created = worktree::create_worktree(
            &room.repo_path,
            &room.base_branch,
            &agent.handle,
            task_hint,
            &room.worktree_env_files,
        )?;
        let rec = WorktreeRecord {
            id: new_id(),
            room_id: room.id.clone(),
            agent_id: agent.id.clone(),
            branch_name: created.branch_name,
            worktree_path: created.worktree_path,
            base_commit: created.base_commit,
            verify_status: VerifyStatus::None,
            verify_summary: None,
            status: WorktreeStatus::Active,
            created_at: now_ms(),
        };
        self.db.insert_worktree(&rec)?;
        self.emit(HubEvent::WorktreeUpdated {
            room_id: room.id.clone(),
        });
        Ok(rec)
    }

    /// Lead proposes a dispatch plan card; waits for human approval before launching Worktrees.
    pub fn post_dispatch_plan(
        &self,
        room_id: &str,
        chain_id: &str,
        sender: &str,
        plan: DispatchPlan,
    ) -> Result<Message> {
        let _ = self.db.set_chain_pending_plan(chain_id, Some(&plan));
        let _ = self
            .db
            .update_chain_status(chain_id, ChainStatus::WaitingApproval);
        let _ = self
            .db
            .update_room_status(room_id, RoomStatus::WaitingApproval);

        let msg = Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: Some(chain_id.to_string()),
            reply_to_id: None,
            sender_handle: sender.to_string(),
            msg_type: MsgType::DispatchPlan,
            mentions: plan.tasks.iter().map(|t| t.target.clone()).collect(),
            summary_text: plan.summary.clone(),
            detail: Some(serde_json::to_value(&plan)?),
            is_resolved: false,
            created_at: now_ms(),
        };
        self.db.insert_message(&msg)?;
        self.emit(HubEvent::MessageAdded {
            room_id: room_id.to_string(),
            message: msg.clone(),
        });
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        Ok(msg)
    }

    /// Human approves a Lead's DispatchPlan card -> fan out tasks concurrently.
    pub fn approve_dispatch_plan(
        self: &Arc<Self>,
        room_id: &str,
        msg_id: &str,
    ) -> Result<()> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let plan_msg = self
            .db
            .get_message_by_id(msg_id)?
            .filter(|m| m.room_id == room_id)
            .ok_or_else(|| anyhow!("plan message not found"))?;
        let detail = plan_msg
            .detail
            .ok_or_else(|| anyhow!("missing plan detail"))?;
        let plan: DispatchPlan = serde_json::from_value(detail)?;
        let chain_id = self.ensure_valid_chain_id(room_id, msg_id, plan_msg.chain_id);

        self.db.mark_message_resolved(msg_id)?;
        let _ = self.db.update_chain_status(&chain_id, ChainStatus::Active);
        let _ = self.db.update_room_status(room_id, RoomStatus::Running);
        self.emit(HubEvent::MessageUpdated {
            room_id: room_id.to_string(),
            message_id: msg_id.to_string(),
        });
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });

        for task in plan.tasks {
            let target_handle = task.target.trim().to_ascii_lowercase();
            if let Some(mut agent) = self.db.get_agent_by_handle(room_id, &target_handle)? {
                if task.worktree {
                    agent.write_mode = WriteMode::Worktree;
                }
                self.dispatch_to_agent(&room, agent, &chain_id, &task.task, None);
            }
        }
        self.reconcile_room_status(room_id);
        Ok(())
    }

    pub fn post_decision_card(
        &self,
        room_id: &str,
        chain_id: &str,
        sender: &str,
        reason: &str,
        options: Vec<DecisionOption>,
    ) -> Result<Message> {
        self.post_decision_card_with_extra(room_id, chain_id, sender, reason, options, None)
    }

    pub fn post_decision_card_with_extra(
        &self,
        room_id: &str,
        chain_id: &str,
        sender: &str,
        reason: &str,
        options: Vec<DecisionOption>,
        extra_detail: Option<Value>,
    ) -> Result<Message> {
        let _ = self
            .db
            .update_chain_status(chain_id, ChainStatus::WaitingHuman);
        let _ = self
            .db
            .update_room_status(room_id, RoomStatus::WaitingHuman);
        let mut detail = json!({ "options": options });
        if let (Some(obj), Some(Value::Object(extra_map))) = (detail.as_object_mut(), extra_detail) {
            for (k, v) in extra_map {
                obj.insert(k, v);
            }
        }
        let msg = Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: Some(chain_id.to_string()),
            reply_to_id: None,
            sender_handle: sender.to_string(),
            msg_type: MsgType::DecisionCard,
            mentions: vec!["human".to_string()],
            summary_text: reason.to_string(),
            detail: Some(detail),
            is_resolved: false,
            created_at: now_ms(),
        };
        self.db.insert_message(&msg)?;
        self.emit(HubEvent::MessageAdded {
            room_id: room_id.to_string(),
            message: msg.clone(),
        });
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        Ok(msg)
    }

    /// Resolve a structured DecisionCard from the UI.
    /// Continues directly with the originating agent on the same `chain_id` when possible
    /// (preserving session context instead of starting a fresh chain on an unrelated agent).
    pub fn resolve_decision_card(
        self: &Arc<Self>,
        room_id: &str,
        msg_id: &str,
        choice_id: &str,
        custom_note: Option<String>,
    ) -> Result<()> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let orig_msg = self
            .db
            .get_message_by_id(msg_id)
            .ok()
            .flatten()
            .filter(|m| m.room_id == room_id);
        let orig_chain_candidate = orig_msg
            .as_ref()
            .and_then(|m| m.chain_id.clone())
            .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned());
        let orig_chain_id = self.ensure_valid_chain_id(room_id, msg_id, orig_chain_candidate);
        let orig_sender = orig_msg
            .as_ref()
            .map(|m| m.sender_handle.clone())
            .unwrap_or_default();

        self.db.mark_message_resolved(msg_id)?;
        self.emit(HubEvent::MessageUpdated {
            room_id: room_id.to_string(),
            message_id: msg_id.to_string(),
        });

        if choice_id == "extend_2" {
            let current_cap = self.effective_max_auto_hops(room_id).max(0);
            let new_cap = (current_cap + 2).min(50);
            self.db.update_room_settings(
                room_id,
                room.collab_mode,
                room.lead_agent_id.as_deref(),
                new_cap,
                room.anti_sycophancy,
                &room.worktree_env_files,
            )?;
            let _ = self
                .db
                .update_chain_status(&orig_chain_id, ChainStatus::Active);

            // Resume the exact blocked handoff on the original chain_id instead of
            // falling through to `post_human_message` (which creates a new chain with no @targets).
            if let Some(pending) = orig_msg
                .as_ref()
                .and_then(|m| m.detail.as_ref())
                .and_then(|d| d.get("pending_handoff"))
            {
                let h_sender = pending
                    .get("sender")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agent");
                let h_content = pending
                    .get("content")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let target_handles: Vec<String> = pending
                    .get("targets")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                let agents = self.db.list_agents(room_id)?;
                let targets: Vec<Agent> = agents
                    .into_iter()
                    .filter(|a| target_handles.iter().any(|h| h == &a.handle))
                    .collect();
                if !targets.is_empty() {
                    let updated_room = self.db.get_room(room_id)?.unwrap_or(room);
                    let _ = self.db.update_room_status(room_id, RoomStatus::Running);
                    self.emit(HubEvent::RoomUpdated {
                        room_id: room_id.to_string(),
                    });
                    let forwarded = format!("来自 @{h_sender} 的协作消息：\n{h_content}");
                    for target in targets {
                        self.dispatch_to_agent(&updated_room, target, &orig_chain_id, &forwarded, None);
                    }
                } else {
                    self.reconcile_room_status(room_id);
                }
                return Ok(());
            }
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
        } else if choice_id == "extend_review_3" {
            if let Some(st) = self.review_loops.lock().unwrap().get_mut(&orig_chain_id) {
                st.rounds_in_cycle = 0;
                st.no_progress_streak = 0;
            }
            let _ = self
                .db
                .update_chain_status(&orig_chain_id, ChainStatus::Active);
            if let Some(pr) = orig_msg
                .as_ref()
                .and_then(|m| m.detail.as_ref())
                .and_then(|d| d.get("pending_review"))
            {
                let rev_handle = pr
                    .get("reviewer_handle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let rev_prompt = pr.get("prompt").and_then(|v| v.as_str()).unwrap_or("");
                let src_id = pr.get("source_msg_id").and_then(|v| v.as_str());
                if let Ok(Some(reviewer)) = self.db.get_agent_by_handle(room_id, rev_handle) {
                    let _ = self.db.update_room_status(room_id, RoomStatus::Running);
                    self.emit(HubEvent::RoomUpdated {
                        room_id: room_id.to_string(),
                    });
                    self.dispatch_to_agent_with_meta(
                        &room,
                        reviewer,
                        &orig_chain_id,
                        rev_prompt,
                        None,
                        src_id,
                        None,
                        false,
                        DispatchMeta {
                            retry_attempt: 0,
                            tried_models: Vec::new(),
                            fallback_used: None,
                            role_label: Some("代码复检".to_string()),
                        },
                    );
                    return Ok(());
                }
            }
            self.reconcile_room_status(room_id);
            return Ok(());
        } else if choice_id == "stop_chain" {
            let _ = self
                .db
                .update_chain_status(&orig_chain_id, ChainStatus::Aborted);
            self.db.update_room_status(room_id, RoomStatus::Idle)?;
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
            return Ok(());
        }

        let note = custom_note
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| match choice_id {
                "continue" => "人工已批准继续执行，请按原计划继续推进并汇报结果。".to_string(),
                "force_remote" => "【授权继续】人工已授权远端节点继续执行当前任务。".to_string(),
                "static_only" => {
                    "【授权继续】请仅在远端做静态代码修改并回传补丁，跳过构建与测试。".to_string()
                }
                "fallback_local" => "人工选择改由本机成员执行当前任务，请本机接手推进。".to_string(),
                _ => format!("人工决策已选择方案：{choice_id}，请按此继续推进。"),
            });

        // If the card was raised by a real room agent (e.g. Hermes escalation or MCP escalate),
        // continue directly on the SAME chain & agent so session context is preserved.
        if !orig_sender.is_empty()
            && orig_sender != SENDER_SYSTEM
            && orig_sender != SENDER_HUMAN
            && choice_id != "fallback_local"
        {
            if let Ok(Some(target_agent)) = self.db.get_agent_by_handle(room_id, &orig_sender) {
                let _ = self
                    .db
                    .update_chain_status(&orig_chain_id, ChainStatus::Active);
                let _ = self.db.update_room_status(room_id, RoomStatus::Running);
                let reply_msg = Message {
                    id: new_id(),
                    room_id: room_id.to_string(),
                    chain_id: Some(orig_chain_id.clone()),
                    reply_to_id: Some(msg_id.to_string()),
                    sender_handle: SENDER_HUMAN.to_string(),
                    msg_type: MsgType::Chat,
                    mentions: vec![orig_sender.clone()],
                    summary_text: format!("@{orig_sender} {note}"),
                    detail: None,
                    is_resolved: false,
                    created_at: now_ms(),
                };
                let reply_id = reply_msg.id.clone();
                self.db.insert_message(&reply_msg)?;
                self.emit(HubEvent::MessageAdded {
                    room_id: room_id.to_string(),
                    message: reply_msg,
                });
                self.emit(HubEvent::RoomUpdated {
                    room_id: room_id.to_string(),
                });
                self.dispatch_to_agent_with_context(
                    &room,
                    target_agent,
                    &orig_chain_id,
                    &note,
                    None,
                    Some(&reply_id),
                    None,
                );
                return Ok(());
            }
        }

        let _ = self.post_human_message(room_id, &note, None)?;
        Ok(())
    }

    /// Mid-Task Steering: cancel current run of `agent_handle` silently and re-dispatch with injected constraint.
    pub fn steer_agent(
        self: &Arc<Self>,
        room_id: &str,
        agent_handle: &str,
        instruction: &str,
    ) -> Result<()> {
        let key = format!("{room_id}:{agent_handle}");
        if let Some(handle) = self.cancels.lock().unwrap().get(&key) {
            handle.steered.store(true, Ordering::SeqCst);
            let _ = handle.cancel_tx.send(true);
        }
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let agent = self
            .db
            .get_agent_by_handle(room_id, agent_handle)?
            .ok_or_else(|| anyhow!("agent @{agent_handle} not found"))?;
        let notice_id = new_id();
        let chain_candidate = self
            .agent_chains
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned());
        let chain_id = self.ensure_valid_chain_id(room_id, &notice_id, chain_candidate);

        let notice = Message {
            id: notice_id.clone(),
            room_id: room.id.clone(),
            chain_id: Some(chain_id.clone()),
            reply_to_id: None,
            sender_handle: SENDER_SYSTEM.to_string(),
            msg_type: MsgType::StatusCapsule,
            mentions: vec![agent_handle.to_string()],
            summary_text: format!("已向 @{agent_handle} 注入实时纠偏指令：{instruction}"),
            detail: None,
            is_resolved: true,
            created_at: now_ms(),
        };
        if let Err(e) = self.db.insert_message(&notice) {
            error!("写入实时纠偏提示消息失败: {e}");
        }
        self.emit(HubEvent::MessageAdded {
            room_id: room.id.clone(),
            message: notice,
        });

        let steering_prompt = format!("【人工实时纠偏指令】\n{instruction}");
        self.dispatch_to_agent_inner(
            &room,
            agent,
            &chain_id,
            &steering_prompt,
            None,
            Some(&notice_id),
            None,
            true,
        );
        Ok(())
    }

    /// Precisely stop ONE running agent in a room without disturbing other concurrent agents.
    /// Preserves any streamed output via `AgentEvent::Error` handler, clears its own queue/inbox,
    /// resets Hermes paused session, and reconciles room status accurately.
    pub fn stop_agent(&self, room_id: &str, agent_handle: &str) -> Result<bool> {
        let handle_lower = agent_handle.trim().to_ascii_lowercase();
        let key = format!("{room_id}:{handle_lower}");
        let mut stopped = false;
        // Remove cancel handle synchronously so a brand-new message sent immediately after Stop
        // starts fresh instead of queuing behind the dying process (and the dying run sees is_owner=false).
        if let Some(handle) = self.cancels.lock().unwrap().remove(&key) {
            let _ = handle.cancel_tx.send(true);
            stopped = true;
        }
        // Also match any legacy mixed-case key in `cancels`.
        {
            let mut map = self.cancels.lock().unwrap();
            let prefix = format!("{room_id}:");
            let alt_keys: Vec<String> = map
                .keys()
                .filter(|k| {
                    k.starts_with(&prefix)
                        && k[prefix.len()..].eq_ignore_ascii_case(&handle_lower)
                })
                .cloned()
                .collect();
            for ak in alt_keys {
                if let Some(handle) = map.remove(&ak) {
                    let _ = handle.cancel_tx.send(true);
                    stopped = true;
                }
            }
        }
        let dropped_q = self.clear_agent_queue(room_id, &handle_lower);
        self.clear_roundtable_waves_for_room(room_id);
        let pt_key = format!("{room_id}:{handle_lower}");
        self.pending_turns.lock().unwrap().remove(&pt_key);
        let _ = self.db.delete_pending_turn(room_id, &handle_lower);
        if let Some((_, timer_tx)) = self.retry_timers.lock().unwrap().remove(&pt_key) {
            let _ = timer_tx.send(true);
            stopped = true;
        }
        {
            let mut inbox = self.mcp_inbox.lock().unwrap();
            if let Some(q) = inbox.get_mut(&handle_lower) {
                let before = q.len();
                q.retain(|v| v.get("room_id").and_then(|r| r.as_str()) != Some(room_id));
                if q.len() < before {
                    stopped = true;
                }
            }
        }
        if let Ok(Some(agent)) = self.db.get_agent_by_handle(room_id, &handle_lower) {
            let was_active =
                stopped || matches!(agent.status, AgentStatus::Working | AgentStatus::Thinking);
            if was_active && agent.adapter_type == adapter::CLI_HERMES {
                let _ = self.db.update_agent_session(&agent.id, None);
            }
            if matches!(agent.status, AgentStatus::Working | AgentStatus::Thinking) {
                let _ = self.db.update_agent_status(&agent.id, AgentStatus::Idle);
                self.emit(HubEvent::AgentStatusChanged {
                    room_id: room_id.to_string(),
                    agent_handle: agent.handle.clone(),
                    status: AgentStatus::Idle,
                    label: "已中止".into(),
                });
                stopped = true;
            }
        }
        if stopped || dropped_q > 0 {
            warn!(
                "已单独中止 @{handle_lower}（清理待续跑队列 {dropped_q} 条）"
            );
        }
        self.reconcile_room_status(room_id);
        self.emit(HubEvent::NodesUpdated);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        Ok(stopped)
    }

    /// Abort all running tasks in a room (triggers Job Object termination + resets stuck GUI/CLI states).
    pub fn stop_room(&self, room_id: &str) -> Result<usize> {
        let prefix = format!("{room_id}:");
        let mut count = 0;
        {
            let mut map = self.cancels.lock().unwrap();
            let keys: Vec<String> = map
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .cloned()
                .collect();
            for k in keys {
                if let Some(handle) = map.remove(&k) {
                    let _ = handle.cancel_tx.send(true);
                    count += 1;
                }
            }
        }
        let dropped_q = self.clear_room_queues(room_id);
        self.clear_roundtable_waves_for_room(room_id);
        self.clear_review_loops_for_room(room_id);
        self.pending_turns
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        let _ = self.db.delete_pending_turns_for_room(room_id);
        {
            let mut timers = self.retry_timers.lock().unwrap();
            let tkeys: Vec<String> = timers
                .keys()
                .filter(|k| k.starts_with(&prefix))
                .cloned()
                .collect();
            for tk in tkeys {
                if let Some((_, tx)) = timers.remove(&tk) {
                    let _ = tx.send(true);
                    count += 1;
                }
            }
        }
        // Purge queued MCP inbox payloads targeting this room so stale prompts don't fire later.
        {
            let mut inbox = self.mcp_inbox.lock().unwrap();
            for q in inbox.values_mut() {
                q.retain(|v| v.get("room_id").and_then(|r| r.as_str()) != Some(room_id));
            }
        }
        // Reset any stuck Working/Thinking agents (including external GUI MCP clients) back to Idle,
        // and proactively clear Hermes paused sessions for cancelled runs.
        if let Ok(agents) = self.db.list_agents(room_id) {
            for a in agents {
                if matches!(a.status, AgentStatus::Working | AgentStatus::Thinking) {
                    if a.adapter_type == adapter::CLI_HERMES {
                        let _ = self.db.update_agent_session(&a.id, None);
                    }
                    let _ = self.db.update_agent_status(&a.id, AgentStatus::Idle);
                    self.emit(HubEvent::AgentStatusChanged {
                        room_id: room_id.to_string(),
                        agent_handle: a.handle.clone(),
                        status: AgentStatus::Idle,
                        label: "空闲".into(),
                    });
                }
            }
        }
        if count > 0 || dropped_q > 0 {
            warn!("已全部中止房间 {room_id} 中 {count} 个运行任务（清理排队 {dropped_q} 条）");
        }
        self.reconcile_room_status(room_id);
        self.emit(HubEvent::NodesUpdated);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        Ok(count)
    }

    /// Graceful app-exit shutdown: terminate all running child processes across every room
    /// WITHOUT deleting persisted `queued_turns` rows so pending user follow-ups survive restart.
    pub fn shutdown_all_rooms(&self) -> usize {
        let mut count = 0usize;
        {
            let mut map = self.cancels.lock().unwrap();
            for (_, handle) in map.drain() {
                let _ = handle.cancel_tx.send(true);
                count += 1;
            }
        }
        if let Ok(rooms) = self.db.list_rooms() {
            for r in rooms {
                if let Ok(agents) = self.db.list_agents(&r.id) {
                    for a in agents {
                        if matches!(a.status, AgentStatus::Working | AgentStatus::Thinking) {
                            if a.adapter_type == adapter::CLI_HERMES {
                                let _ = self.db.update_agent_session(&a.id, None);
                            }
                            let _ = self.db.update_agent_status(&a.id, AgentStatus::Idle);
                        }
                    }
                }
                self.reconcile_room_status(&r.id);
            }
        }
        if count > 0 {
            info!("应用退出：已安全终止 {count} 个运行中任务（待发送队列已持久化保留）");
        }
        self.acp.shutdown_all();
        count
    }

    /// Clear all messages & chains for a room AND purge in-memory transient state
    /// (`mcp_inbox`, `pending_followups`, `active_chains`, `agent_chains`, `chat_history.md`)
    /// to prevent stale FK 787 errors or old transcript leakage.
    fn effective_max_auto_hops(&self, room_id: &str) -> i64 {
        self.db.resolve_room_policy(room_id).max_auto_hops
    }

    /// Best-effort asynchronous deletion of an external CLI/ACP session when the backend
    /// exposes a native single-session delete command (Hermes `sessions delete`, Antigravity
    /// `agy conversations clean`). Safe to call from sync or async contexts.
    fn spawn_cleanup_external_session(
        &self,
        adapter_type: &str,
        preset: Option<&str>,
        bin_path: Option<&str>,
        session_id: &str,
    ) {
        let sid = session_id.trim();
        if sid.is_empty() || sid.starts_with('-') {
            return;
        }
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let preset_lc = preset.unwrap_or("").trim().to_ascii_lowercase();
        let bin_owned = bin_path
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        let sid_owned = sid.to_string();

        if adapter_type == adapter::CLI_HERMES || preset_lc == "hermes-acp" {
            // If the agent was configured as `hermes-acp`, its `bin_path` may point to `hermes-acp`
            // rather than `hermes`, so fall back to default `hermes`.
            let hermes_bin = if preset_lc == "hermes-acp" {
                None
            } else {
                bin_owned
            };
            let hermes = self.hermes.clone();
            rt.spawn(async move {
                hermes
                    .delete_session(hermes_bin.as_deref(), &sid_owned)
                    .await;
            });
        } else if matches!(preset_lc.as_str(), "agy-acp" | "agy-cli" | "agy") {
            rt.spawn(async move {
                crate::runners::generic_cli::delete_agy_session(
                    bin_owned.as_deref(),
                    &sid_owned,
                )
                .await;
            });
        }
    }

    fn current_room_clear_epoch(&self, room_id: &str) -> u64 {
        self.room_clear_epoch
            .lock()
            .unwrap()
            .get(room_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn clear_room_messages(&self, room_id: &str) -> Result<()> {
        let _ = self.stop_room(room_id);
        // Capture existing member external_session_ids BEFORE clearing DB so supported CLIs
        // (Hermes, Antigravity) also delete their persisted local conversation files.
        let member_sessions: Vec<(String, Option<String>, Option<String>, String)> = self
            .db
            .list_agents(room_id)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|a| {
                let sid = a.external_session_id?.trim().to_string();
                if sid.is_empty() {
                    return None;
                }
                let preset = a
                    .adapter_config
                    .get("preset")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let bin = a
                    .adapter_config
                    .get("bin_path")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                Some((a.adapter_type, preset, bin, sid))
            })
            .collect();
        self.acp.evict_room(room_id);
        {
            let mut epochs = self.room_clear_epoch.lock().unwrap();
            *epochs.entry(room_id.to_string()).or_insert(0) += 1;
        }
        self.substantive_since_summary.lock().unwrap().remove(room_id);
        let prefix = format!("{room_id}:");
        self.active_chains.lock().unwrap().remove(room_id);
        self.agent_chains
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        Self::clear_room_history(room_id);
        self.db.clear_room_messages(room_id)?;
        for (adapter_type, preset, bin, sid) in member_sessions {
            self.spawn_cleanup_external_session(
                &adapter_type,
                preset.as_deref(),
                bin.as_deref(),
                &sid,
            );
        }
        info!("已清空房间 {room_id} 的全部消息记录、AI 总结、上下文游标与本地会话");
        self.emit(HubEvent::NodesUpdated);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        Ok(())
    }

    /// Unified session reset primitive: clear DB cursors/external sessions AND evict
    /// in-memory ACP resident slots so a reset never leaves a stale CLI/ACP process behind.
    pub fn reset_room_sessions(&self, room_id: &str) -> Result<()> {
        self.acp.evict_room(room_id);
        self.db.reset_room_agent_sessions(room_id)
    }

    /// Detect whether a room has in-flight work that would race with `/compact`
    /// (active cancels / Working&Thinking members / unresolved decision or dispatch plans /
    /// queued follow-ups).
    fn room_busy_reason(&self, room_id: &str) -> Option<String> {
        let prefix = format!("{room_id}:");
        if self
            .cancels
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.starts_with(&prefix))
        {
            return Some("仍有任务正在执行".into());
        }
        if self
            .retry_timers
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.starts_with(&prefix))
        {
            return Some("仍有成员处于自动退避重试倒计时中".into());
        }
        if self.summarizing_rooms.lock().unwrap().contains(room_id) {
            return Some("正在后台整理房间背景纪要".into());
        }
        if self
            .pending_followups
            .lock()
            .unwrap()
            .keys()
            .any(|k| k.starts_with(&prefix))
        {
            return Some("仍有待续跑队列未清空".into());
        }
        if let Ok(queued) = self.db.list_all_queued_turns() {
            if queued.iter().any(|q| q.room_id == room_id) {
                return Some("仍有排队中的后续消息".into());
            }
        }
        if let Ok(agents) = self.db.list_agents(room_id) {
            if agents
                .iter()
                .any(|a| matches!(a.status, AgentStatus::Working | AgentStatus::Thinking))
            {
                return Some("仍有成员处于工作/思考状态".into());
            }
        }
        if let Ok(pending) = self.db.list_pending_decisions(Some(room_id)) {
            if !pending.is_empty() {
                return Some("存在未决决策卡/派发计划".into());
            }
        }
        None
    }

    /// Manually-triggered `/compact`: archive pre-waterline messages into a structured
    /// summary using a read-only side-channel call to a hosted CLI/ACP member (or a
    /// deterministic rule extractor when none is available / it fails / times out).
    ///
    /// Invariants:
    /// - NEVER deletes history messages, never touches `chat_history.md` or `pinned_context`.
    /// - The summarizer call uses a pre-built prompt from the REAL room data, then runs with
    ///   an isolated `RunRequest.room_id = "__compact__:{room_id}"` (never `build_agent_context`),
    ///   and the isolated ACP/CLI slot is evicted immediately afterwards on every outcome.
    /// - The summarizer's own session/cursor is never written back (agent cloned, read-only).
    pub async fn compact_room(
        self: &Arc<Self>,
        room_id: &str,
        instruction: Option<&str>,
        summarizer_handle: Option<&str>,
    ) -> Result<CompactOutcome> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("房间不存在"))?;
        {
            let mut set = self.compacting_rooms.lock().unwrap();
            if !set.insert(room_id.to_string()) {
                anyhow::bail!("该房间正在压缩中，请勿重复触发");
            }
        }
        let _compact_guard = CompactRoomGuard {
            hub: Arc::clone(self),
            room_id: room_id.to_string(),
        };
        let clear_epoch = self.current_room_clear_epoch(room_id);
        if let Some(reason) = self.room_busy_reason(room_id) {
            anyhow::bail!(
                "房间当前正在运行（{}），/compact 需在房间空闲时触发，请先等待任务结束或停止后再试",
                reason
            );
        }
        let watermark = self.db.latest_room_message_seq(room_id)?;
        let after = room.compacted_before_seq.max(0);
        let messages = self
            .db
            .list_substantive_messages_after(room_id, after, 500)?;
        if messages.is_empty() {
            anyhow::bail!("自上次压缩以来没有可压缩的新消息");
        }
        let instruction = instruction.map(str::trim).filter(|s| !s.is_empty());
        let prompt = Self::build_compact_prompt(&room, &messages, instruction);

        let (summary, mode, used_handle) = match self
            .run_compact_summary(&room, &prompt, summarizer_handle)
            .await?
        {
            Some((text, handle)) => (text, "llm".to_string(), Some(handle)),
            None => (
                Self::deterministic_compact_summary(&room.compact_summary, instruction, &messages),
                "fallback".to_string(),
                None,
            ),
        };

        // Re-check after the up-to-45s await: a clear or new run may have started in the meantime.
        // Never write back stale compact summaries or clobber an in-flight task's session/cursor.
        if self.current_room_clear_epoch(room_id) != clear_epoch {
            anyhow::bail!("压缩期间房间已清空，已中止写入以防旧摘要回写");
        }
        if let Some(reason) = self.room_busy_reason(room_id) {
            anyhow::bail!(
                "压缩期间房间启动了新任务（{}），已中止写入以保护在途任务，请等待空闲后重试",
                reason
            );
        }

        let compacted_count = messages.len();
        self.db
            .set_room_compact(room_id, &summary, watermark, true)?;
        self.reset_room_sessions(room_id)?;

        let has_online_mcp = self.db.list_agents(room_id)?.iter().any(|a| {
            a.adapter_type == adapter::MCP_CLIENT
                && (self.has_live_mcp_listener(&a.handle)
                    || self.has_live_mcp_bridge(&a.handle)
                    || self
                        .mcp_presence
                        .lock()
                        .unwrap()
                        .get(&a.handle.trim().to_ascii_lowercase())
                        .map(|t| t.elapsed() < std::time::Duration::from_secs(35))
                        .unwrap_or(false))
        });

        let capsule = Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: None,
            reply_to_id: None,
            sender_handle: SENDER_SYSTEM.to_string(),
            msg_type: MsgType::StatusCapsule,
            mentions: Vec::new(),
            summary_text: format!(
                "已压缩 {compacted_count} 条历史消息（{}），历史原文完整保留 · 展开可查看/编辑摘要",
                if mode == "llm" { "模型摘要" } else { "规则降级摘要" }
            ),
            detail: Some(json!({
                "kind": "compact_divider",
                "mode": mode,
                "summary": summary,
                "compacted_before_seq": watermark,
                "compacted_count": compacted_count,
                "summarizer_handle": used_handle,
                "has_online_mcp": has_online_mcp
            })),
            is_resolved: true,
            created_at: now_ms(),
        };
        if let Err(e) = self.db.insert_message(&capsule) {
            warn!("插入 /compact 分隔胶囊失败: {e}");
        }
        self.emit(HubEvent::MessageAdded {
            room_id: room_id.to_string(),
            message: capsule.clone(),
        });
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        info!(
            "房间 {room_id} 已完成 /compact：压缩 {compacted_count} 条消息（mode={mode}，水位线 seq={watermark}）"
        );

        let updated_room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("房间不存在"))?;
        Ok(CompactOutcome {
            room: updated_room,
            summary,
            mode,
            compacted_count,
            compacted_before_seq: watermark,
            summarizer_handle: used_handle,
            has_online_mcp,
            message: capsule,
        })
    }

    /// Pick candidate AI helper members strictly in **left sidebar order (`sort_order ASC`)**
    /// (excluding external `mcp_client` IDE hosts and remote mesh workers). An explicit handle
    /// that is missing, MCP-only, remote or not a supported adapter is a hard error.
    fn compact_candidates(
        &self,
        room: &Room,
        requested: Option<&str>,
    ) -> Result<Vec<Agent>> {
        // `db.list_agents` returns members ordered by `sort_order ASC, rowid ASC` —
        // exact 1:1 match with the user's left sidebar order!
        let agents = self.db.list_agents(&room.id)?;
        let supported = |a: &Agent| {
            matches!(
                a.adapter_type.as_str(),
                adapter::HTTP_OPENAI
                    | adapter::CLI_HERMES
                    | adapter::CLI_GENERIC
                    | adapter::CLI_ACP
            )
        };
        let is_remote = |a: &Agent| {
            a.adapter_config
                .get("node_id")
                .and_then(|v| v.as_str())
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
        };
        if let Some(req) = requested
            .map(|s| s.trim().trim_start_matches('@').to_ascii_lowercase())
            .filter(|s| !s.is_empty())
        {
            let Some(agent) = agents
                .into_iter()
                .find(|a| a.handle.eq_ignore_ascii_case(&req))
            else {
                anyhow::bail!("指定的摘要成员 @{req} 不存在");
            };
            if agent.adapter_type == adapter::MCP_CLIENT {
                anyhow::bail!(
                    "@{} 是外部 MCP 成员，无法作为只读摘要器；请改用本机托管的 CLI/ACP 成员",
                    agent.handle
                );
            }
            if is_remote(&agent) {
                anyhow::bail!("@{} 是远端节点成员，只读摘要器仅支持本机托管成员", agent.handle);
            }
            if !supported(&agent) {
                anyhow::bail!("@{} 的适配器类型 {} 不支持作为摘要器", agent.handle, agent.adapter_type);
            }
            return Ok(vec![agent]);
        }
        // Strictly preserve sidebar `sort_order ASC` — rank #1 runnable member always runs first!
        let candidates: Vec<Agent> = agents
            .into_iter()
            .filter(|a| supported(a) && !is_remote(a))
            .collect();
        Ok(candidates)
    }

    /// Execute one isolated read-only AI helper task (used by `/compact`, AI Context Summary,
    /// and Shared Skill Distillation) strictly following left sidebar order (`#1 -> #2 -> ...`).
    /// For each candidate, tries primary model first, then its resolved fallback models.
    /// Returns `(cleaned_text, used_handle, used_model)` on success.
    pub(crate) async fn run_isolated_sidebar_ai_task(
        &self,
        room: &Room,
        tag: &str,
        prompt: &str,
        requested: Option<&str>,
        timeout_secs: u64,
    ) -> Result<Option<(String, String, Option<String>)>> {
        let candidates = self.compact_candidates(room, requested)?;
        if candidates.is_empty() {
            return Ok(None);
        }
        let sandbox = Self::room_sandbox_dir(&room.id);
        let _ = std::fs::create_dir_all(&sandbox);
        let isolated_key = format!("__{tag}__:{}", room.id);
        let per_attempt = std::time::Duration::from_secs(timeout_secs.max(10));
        // P0 #4: Hard 90s total wall-clock cap across ALL candidates & fallbacks so UI buttons never hang 4-6 min!
        let total_deadline =
            tokio::time::Instant::now() + std::time::Duration::from_secs(90);

        for agent in candidates {
            let mut models_to_try: Vec<Option<String>> = vec![agent.model.clone()];
            for fb in self.db.resolve_agent_fallbacks(&agent) {
                if !models_to_try.iter().any(|m| m.as_deref() == Some(fb.as_str())) {
                    models_to_try.push(Some(fb));
                }
            }

            for candidate_model in models_to_try {
                let remaining = total_deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining < std::time::Duration::from_secs(3) {
                    warn!("旁路任务({tag}) 已达 90s 总墙钟上限，停止继续尝试并安全降级");
                    self.acp.evict_room(&isolated_key);
                    return Ok(None);
                }
                let attempt_timeout = per_attempt.min(remaining);
                let attempt_secs = attempt_timeout.as_secs().max(3);
                let mut isolated = agent.clone();
                isolated.model = candidate_model.clone();
                isolated.external_session_id = None;
                isolated.last_seen_seq = 0;
                isolated.write_mode = WriteMode::ReadOnly;
                if let Some(obj) = isolated.adapter_config.as_object_mut() {
                    obj.remove("node_id");
                    obj.remove("remote_cwd");
                }
                let isolated_preset: Option<String> = isolated
                    .adapter_config
                    .get("preset")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                let isolated_bin: Option<String> = isolated
                    .adapter_config
                    .get("bin_path")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string());
                let is_hermes_acp = agent.adapter_type == adapter::CLI_ACP
                    && isolated_preset
                        .as_deref()
                        .map(|s| s.eq_ignore_ascii_case("hermes-acp"))
                        .unwrap_or(false);
                if is_hermes_acp {
                    // Run Hermes side-channel tasks (auto-summary, /compact, skill distillation)
                    // via one-shot `cli_hermes --source tool` so they never pollute the Desktop
                    // `local` conversation list even when auto-summary is enabled.
                    isolated.adapter_type = adapter::CLI_HERMES.to_string();
                }
                if isolated.adapter_type == adapter::CLI_HERMES {
                    if let Some(obj) = isolated.adapter_config.as_object_mut() {
                        obj.insert("session_source".to_string(), json!("tool"));
                    }
                }
                if isolated.adapter_type == adapter::CLI_GENERIC {
                    let supports_ephemeral = isolated_preset
                        .as_deref()
                        .map(|s| {
                            s.eq_ignore_ascii_case("codex") || s.eq_ignore_ascii_case("claude")
                        })
                        .unwrap_or(false);
                    if supports_ephemeral {
                        if let Some(obj) = isolated.adapter_config.as_object_mut() {
                            obj.insert("ephemeral".to_string(), json!(true));
                        }
                    }
                }
                let run_adapter = isolated.adapter_type.clone();
                let req = RunRequest {
                    agent: isolated,
                    room_id: isolated_key.clone(),
                    chain_id: isolated_key.clone(),
                    cwd: sandbox.clone(),
                    prompt: prompt.to_string(),
                    image_path: None,
                    max_turns: 1,
                    run_budget_secs: attempt_secs,
                    idle_timeout_secs: attempt_secs,
                    tool_idle_timeout_secs: attempt_secs,
                    timeout_action: TimeoutAction::HardAbort,
                    anti_sycophancy: false,
                    cold_start_fallback_prompt: None,
                };
                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
                let (cancel_tx, cancel_rx) = watch::channel(false);
                let run_handle = match run_adapter.as_str() {
                    adapter::HTTP_OPENAI => {
                        let r = self.http_openai.clone();
                        tokio::spawn(async move { r.run(req, ev_tx, cancel_rx).await })
                    }
                    adapter::CLI_GENERIC => {
                        let r = self.generic_cli.clone();
                        tokio::spawn(async move { r.run(req, ev_tx, cancel_rx).await })
                    }
                    adapter::CLI_ACP => {
                        let r = self.acp.clone();
                        tokio::spawn(async move { r.run(req, ev_tx, cancel_rx).await })
                    }
                    _ => {
                        let r = self.hermes.clone();
                        tokio::spawn(async move { r.run(req, ev_tx, cancel_rx).await })
                    }
                };
                let mut captured_session_id: Option<String> = None;
                let collected = tokio::time::timeout(attempt_timeout, async {
                    let mut streamed = String::new();
                    let mut final_text: Option<String> = None;
                    while let Some(ev) = ev_rx.recv().await {
                        match ev {
                            AgentEvent::SessionId { session_id } => {
                                let trimmed = session_id.trim();
                                if !trimmed.is_empty() {
                                    captured_session_id = Some(trimmed.to_string());
                                }
                            }
                            AgentEvent::TextDelta { text } => streamed.push_str(&text),
                            AgentEvent::FinalReply { summary, .. } => {
                                if !summary.trim().is_empty() {
                                    final_text = Some(summary);
                                }
                            }
                            AgentEvent::Error { message } => return Err(message),
                            _ => {}
                        }
                    }
                    Ok(final_text.unwrap_or(streamed))
                })
                .await;
                let _ = cancel_tx.send(true);
                let mut run_handle = run_handle;
                if tokio::time::timeout(std::time::Duration::from_millis(500), &mut run_handle)
                    .await
                    .is_err()
                {
                    run_handle.abort();
                    let _ = run_handle.await;
                }
                self.acp.evict_room(&isolated_key);
                if let Some(sid) = captured_session_id {
                    self.spawn_cleanup_external_session(
                        &run_adapter,
                        isolated_preset.as_deref(),
                        isolated_bin.as_deref(),
                        &sid,
                    );
                }

                if let Ok(Ok(raw)) = collected {
                    // Reject `exit 0` vendor error dumps (429 / model invalid) and move to next fallback/member!
                    if turn_classifier::classify_final_reply_text(&raw).is_some() {
                        warn!(
                            "旁路任务({tag}) @{} 模型 {:?} 返回无效/限流响应，尝试下一备选",
                            agent.handle, candidate_model
                        );
                        continue;
                    }
                    let cleaned = Self::clean_compact_summary_output(&raw);
                    if cleaned.chars().count() >= 10 {
                        return Ok(Some((cleaned, agent.handle, candidate_model)));
                    }
                }
            }
        }
        self.acp.evict_room(&isolated_key);
        Ok(None)
    }

    /// Execute one isolated read-only summarizer call. Returns `(summary, handle)` on success.
    async fn run_compact_summary(
        &self,
        room: &Room,
        prompt: &str,
        requested: Option<&str>,
    ) -> Result<Option<(String, String)>> {
        Ok(self
            .run_isolated_sidebar_ai_task(room, "compact", prompt, requested, COMPACT_TIMEOUT_SECS)
            .await?
            .map(|(text, handle, _)| (text, handle)))
    }

    /// R-32: AI-driven rolling background summary strictly following left sidebar member order.
    /// Replaces mechanical 110-char slicing with structured synthesis while preserving `pinned_context`.
    pub async fn summarize_room_context(
        self: &Arc<Self>,
        room_id: &str,
        requested_handle: Option<&str>,
    ) -> Result<ContextSummaryOutcome> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("房间不存在"))?;
        {
            let mut set = self.summarizing_rooms.lock().unwrap();
            if !set.insert(room_id.to_string()) {
                anyhow::bail!("该房间正在整理背景纪要，请稍候");
            }
        }
        let _guard = SummarizeRoomGuard {
            hub: Arc::clone(self),
            room_id: room_id.to_string(),
        };
        let clear_epoch = self.current_room_clear_epoch(room_id);

        let after = room.compacted_before_seq.max(0);
        let messages = self
            .db
            .list_substantive_messages_after(room_id, after, 30)?;
        if messages.is_empty() {
            anyhow::bail!("当前暂无可整理的实质对话内容");
        }
        let mut transcript = String::new();
        for (_, m) in &messages {
            let excerpt = Self::format_tiered_body(&m.summary_text, 600);
            transcript.push_str(&format!("- @{}: {}\n", m.sender_handle, excerpt));
        }
        let prev_block = if room.rolling_summary.trim().is_empty() {
            "（暂无旧纪要）".to_string()
        } else {
            Self::truncate_chars(room.rolling_summary.trim(), 1200)
        };
        let prompt = format!(
            "你是 Agora 多智能体协作房间的只读纪要整理员。请基于【旧背景纪要】与【近期实质对话】，\
             提炼一份高信息密度、事实准确的「动态背景纪要」（总字数控制在 500 字以内，使用纯文本/Markdown，不要寒暄）：\n\n\
             必须包含以下 4 个紧凑小节（无内容则写「无」）：\n\
             ### 当前目标\n\
             ### 已定结论\n\
             ### 最新进展与改动\n\
             ### 待办与未决\n\n\
             【旧背景纪要】\n{prev_block}\n\n\
             【近期实质对话（共 {} 条）】\n{transcript}",
            messages.len()
        );

        let (summary, mode, used_handle, used_model) = match self
            .run_isolated_sidebar_ai_task(&room, "summary", &prompt, requested_handle, 45)
            .await?
        {
            Some((text, handle, model)) => (text, "llm".to_string(), Some(handle), model),
            None => {
                let fallback = Self::deterministic_compact_summary(
                    &room.rolling_summary,
                    None,
                    &messages,
                );
                (fallback, "fallback".to_string(), None, None)
            }
        };

        if self.current_room_clear_epoch(room_id) != clear_epoch {
            anyhow::bail!("整理背景纪要期间房间已清空，已丢弃过期摘要");
        }
        self.db.update_room_summary(room_id, &summary)?;
        self.substantive_since_summary
            .lock()
            .unwrap()
            .insert(room_id.to_string(), 0);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        info!(
            "房间 {room_id} 背景纪要已刷新（mode={mode}，执行成员={:?}，参考 {} 条消息）",
            used_handle,
            messages.len()
        );
        let updated_room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("房间不存在"))?;
        Ok(ContextSummaryOutcome {
            room: updated_room,
            summary,
            mode,
            summarizer_handle: used_handle,
            summarizer_model: used_model,
            message_count: messages.len(),
        })
    }

    /// Background non-blocking milestone trigger: refreshes `rolling_summary` via sidebar rank #1
    /// runnable member every `auto_summary_interval` valid substantive replies when `auto_summary_enabled` is on.
    fn maybe_trigger_milestone_summary(self: &Arc<Self>, room_id: &str) {
        let policy = self.db.resolve_room_policy(room_id);
        if !policy.auto_summary_enabled {
            return;
        }
        let threshold = policy.auto_summary_interval.clamp(2, 100) as usize;
        let should_fire = {
            let mut counts = self.substantive_since_summary.lock().unwrap();
            let c = counts.entry(room_id.to_string()).or_insert(0);
            *c += 1;
            if *c >= threshold {
                *c = 0;
                true
            } else {
                false
            }
        };
        if !should_fire {
            return;
        }
        if self.summarizing_rooms.lock().unwrap().contains(room_id) {
            return;
        }
        let hub = Arc::clone(self);
        let rid = room_id.to_string();
        let preferred_handle = policy.auto_summary_agent_handle.clone();
        tokio::spawn(async move {
            if let Err(e) = hub
                .summarize_room_context(&rid, preferred_handle.as_deref())
                .await
            {
                warn!("后台里程碑整理背景纪要跳过 ({rid}): {e}");
            }
        });
    }

    /// R-32: Append a single deduplicated iron rule line into `rooms.pinned_context` without
    /// overwriting existing pinned rules.
    pub fn append_room_iron_rule(&self, room_id: &str, rule: &str) -> Result<Room> {
        let clean = rule.trim().trim_start_matches('-').trim();
        if clean.is_empty() {
            anyhow::bail!("铁律内容不能为空");
        }
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("房间不存在"))?;
        let existing = room.pinned_context.trim();
        let already_exists = existing.lines().any(|l| {
            let norm = l.trim().trim_start_matches('-').trim();
            norm.eq_ignore_ascii_case(clean)
        });
        let next_pinned = if already_exists {
            existing.to_string()
        } else if existing.is_empty() {
            format!("- {clean}")
        } else {
            format!("{existing}\n- {clean}")
        };
        self.db.update_room_context(
            room_id,
            &next_pinned,
            &room.rolling_summary,
            room.cold_start_context_limit,
            Some(room.run_budget_secs),
        )?;
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        info!("已钉入房间铁律 ({room_id}): {clean}");
        self.db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("房间不存在"))
    }

    fn clean_compact_summary_output(raw: &str) -> String {
        let mut text = raw.trim().to_string();
        if text.starts_with("```") {
            if let Some(nl) = text.find('\n') {
                text = text[nl + 1..].to_string();
            }
        }
        if let Some(stripped) = text.trim_end().strip_suffix("```") {
            text = stripped.trim_end().to_string();
        }
        let text = text.trim().to_string();
        Self::truncate_chars(&text, 4000)
    }

    fn truncate_chars(s: &str, max: usize) -> String {
        if s.chars().count() <= max {
            return s.to_string();
        }
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }

    fn build_compact_prompt(
        room: &Room,
        messages: &[(i64, Message)],
        instruction: Option<&str>,
    ) -> String {
        let mut input = String::new();
        if !room.compact_summary.trim().is_empty() {
            input.push_str("【上轮压缩摘要（须继承其中仍有效的目标、结论与待办）】\n");
            input.push_str(&Self::format_tiered_body(room.compact_summary.trim(), 6000));
            input.push_str("\n\n");
        }
        input.push_str("【待压缩的本段群聊记录】\n");
        for (seq, m) in messages {
            input.push_str(&format!(
                "[#{seq}] @{}: {}\n",
                m.sender_handle,
                Self::format_tiered_body(&m.summary_text, 1500)
            ));
        }
        if input.chars().count() > COMPACT_INPUT_CHAR_BUDGET {
            input = Self::format_tiered_body(&input, COMPACT_INPUT_CHAR_BUDGET);
        }
        let focus = instruction
            .map(|s| format!("\n本次压缩用户补充焦点：{s}\n"))
            .unwrap_or_default();
        format!(
            "你是一次只读的会话压缩器。请根据下面的群聊记录输出一份供后续成员冷启动使用的结构化压缩摘要。\n\
严格要求：\n\
1. 只输出摘要正文，不要调用任何工具、不要读写文件、不要复述本指令。\n\
2. 必须严格包含以下 5 个二级标题（可保留 Markdown 标题与要点列表）：\n\
## 当前目标\n## 已拍板结论\n## 涉及文件与改动\n## 已否决方案与避坑\n## 待办与未决问题\n\
3. 逐条列出关键事实、决策、文件路径、被否方案与未决问题，信息密度优先，不要空话。\n\
4. 若存在「上轮压缩摘要」，必须继承其中仍有效的结论，不得丢失早期决策。\n\
5. 全文不超过 1500 字。\n{focus}\n{input}"
        )
    }

    /// Deterministic zero-LLM fallback extractor: inherits the previous compact summary
    /// and extracts key points from the current message batch into the same 5 sections.
    fn deterministic_compact_summary(
        prev_summary: &str,
        instruction: Option<&str>,
        messages: &[(i64, Message)],
    ) -> String {
        let mut goals: Vec<String> = Vec::new();
        let mut decisions: Vec<String> = Vec::new();
        let mut files: Vec<String> = Vec::new();
        let mut rejected: Vec<String> = Vec::new();
        let mut todos: Vec<String> = Vec::new();

        if let Some(ins) = instruction {
            goals.push(ins.to_string());
        }

        let mut first_human_seen = false;
        let mut last_human_line = String::new();
        for (_, m) in messages {
            for raw_line in m.summary_text.lines() {
                let line = raw_line.trim();
                if line.is_empty() || is_boilerplate_line(line) {
                    continue;
                }
                let lower = line.to_ascii_lowercase();
                if line.contains("决定")
                    || line.contains("锁定")
                    || line.contains("拍板")
                    || line.contains("确认")
                    || line.contains("采用")
                    || line.contains("同意")
                    || line.contains("结论")
                    || line.contains("继承")
                {
                    push_unique(&mut decisions, line, 8);
                }
                if line.contains("不要")
                    || line.contains("不能")
                    || line.contains("禁止")
                    || line.contains("否决")
                    || line.contains("驳回")
                    || line.contains("避免")
                    || line.contains("风险")
                    || line.contains("反对")
                    || line.contains("不可")
                    || line.contains("排查")
                {
                    push_unique(&mut rejected, line, 6);
                }
                if line.contains("待定")
                    || line.contains("未决")
                    || line.contains("下一步")
                    || line.contains("待办")
                    || line.contains("后续")
                    || line.contains("待确认")
                    || line.contains("todo")
                    || lower.contains("todo")
                    || line.contains("暂未")
                    || lower.contains("next")
                {
                    push_unique(&mut todos, line, 6);
                }
                for f in Self::extract_file_refs(line) {
                    push_unique(&mut files, &f, 8);
                }
                if m.sender_handle == SENDER_HUMAN {
                    if !first_human_seen {
                        first_human_seen = true;
                        goals.push(line.to_string());
                    }
                    last_human_line = line.to_string();
                }
            }
        }
        if goals.is_empty() && !last_human_line.is_empty() {
            goals.push(last_human_line);
        }

        let section = |lines: &[String], budget: usize| -> String {
            if lines.is_empty() {
                return "- （暂无）".to_string();
            }
            let mut out = String::new();
            for l in lines {
                let item = format!("- {}", Self::truncate_chars(l, 95));
                if out.chars().count() + item.chars().count() + 1 > budget {
                    break;
                }
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&item);
            }
            if out.is_empty() {
                out.push_str("- （暂无）");
            }
            out
        };

        let mut out = String::new();
        let prev = prev_summary.trim();
        if !prev.is_empty() {
            out.push_str("（继承上轮压缩摘要）\n");
            out.push_str(&Self::truncate_chars(prev, 340));
            out.push_str("\n\n");
        }
        let budget = 190usize;
        out.push_str(&format!("## 当前目标\n{}\n\n", section(&goals, budget)));
        out.push_str(&format!("## 已拍板结论\n{}\n\n", section(&decisions, budget)));
        out.push_str(&format!(
            "## 涉及文件与改动\n{}\n\n",
            section(&files, budget)
        ));
        out.push_str(&format!(
            "## 已否决方案与避坑\n{}\n\n",
            section(&rejected, budget)
        ));
        out.push_str(&format!(
            "## 待办与未决问题\n{}\n",
            section(&todos, budget)
        ));
        Self::truncate_chars(out.trim(), COMPACT_FALLBACK_CHAR_LIMIT)
    }

    /// Extract looking-like-file-path tokens (paths with `/` or `\`, or dotted filenames).
    fn extract_file_refs(line: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut token = String::new();
        let flush = |tok: &mut String, out: &mut Vec<String>| {
            let t = tok.trim_matches(|c: char| {
                matches!(
                    c,
                    '.' | ',' | ';' | ':' | '，' | '。' | '；' | '：' | '(' | ')' | '（' | '）' | '`'
                        | '"' | '\'' | '、' | '<' | '>' | '[' | ']'
                )
            });
            let lower = t.to_ascii_lowercase();
            let looks_like_path = t.len() >= 3
                && t.len() <= 120
                && !lower.starts_with("http")
                && !t.contains('@')
                && ((t.contains('/') && !t.chars().all(|c| c == '/' || c.is_ascii_digit()))
                    || (t.contains('\\') && t.contains('.'))
                    || (t.contains('.')
                        && t.rsplit_once('.').map(|(a, b)| {
                            !a.is_empty()
                                && (1..=5).contains(&b.len())
                                && b.chars().all(|c| c.is_ascii_alphanumeric())
                        }).unwrap_or(false)));
            if looks_like_path {
                out.push(t.to_string());
            }
            tok.clear();
        };
        for ch in line.chars() {
            if ch.is_whitespace()
                || matches!(
                    ch,
                    '，' | '。' | '；' | '：' | '、' | '(' | ')' | '（' | '）' | '`' | '"' | '\''
                        | '<' | '>' | '[' | ']' | '|'
                )
            {
                if !token.is_empty() {
                    flush(&mut token, &mut out);
                }
            } else {
                token.push(ch);
            }
        }
        if !token.is_empty() {
            flush(&mut token, &mut out);
        }
        out
    }

    /// Safely remove an agent from a room: stop its in-flight run, clear queued follow-ups
    /// and MCP inbox, clean up any associated git worktrees/checkpoints, then delete from DB.
    pub fn remove_agent(&self, room_id: &str, agent_id: &str) -> Result<()> {
        let agent = self
            .db
            .list_agents(room_id)?
            .into_iter()
            .find(|a| a.id == agent_id);
        if let Some(ref ag) = agent {
            let _ = self.stop_agent(room_id, &ag.handle);
        }
        self.acp.evict_agent(room_id, agent_id);
        if let Ok(Some(room)) = self.db.get_room(room_id) {
            if let Ok(wts) = self.db.list_worktrees(room_id) {
                for wt in wts.into_iter().filter(|w| w.agent_id == agent_id) {
                    if !room.repo_path.trim().is_empty() {
                        let _ = worktree::cleanup_worktree(
                            &room.repo_path,
                            &wt.worktree_path,
                            Some(&wt.branch_name),
                            false,
                        );
                        let _ = worktree::prune_checkpoints(&room.repo_path, &wt.id);
                    }
                }
            }
        }
        self.db.delete_agent(agent_id)?;
        self.reconcile_room_status(room_id);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        Ok(())
    }

    /// Safely delete a room: stop active runs, clean up disk worktrees & checkpoints,
    /// clear queues/history file, and remove from DB.
    pub fn delete_room(&self, room_id: &str) -> Result<()> {
        let _ = self.stop_room(room_id);
        self.acp.evict_room(room_id);
        if let Ok(Some(room)) = self.db.get_room(room_id) {
            if !room.repo_path.trim().is_empty() {
                if let Ok(wts) = self.db.list_worktrees(room_id) {
                    for wt in wts {
                        let _ = worktree::cleanup_worktree(
                            &room.repo_path,
                            &wt.worktree_path,
                            Some(&wt.branch_name),
                            false,
                        );
                        let _ = worktree::prune_checkpoints(&room.repo_path, &wt.id);
                    }
                }
            }
        }
        let prefix = format!("{room_id}:");
        self.active_chains.lock().unwrap().remove(room_id);
        self.agent_chains
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        Self::clear_room_history(room_id);
        self.db.delete_room(room_id)?;
        info!("已删除工作区 {room_id}");
        self.emit(HubEvent::NodesUpdated);
        Ok(())
    }

    /// Clean up / dismiss an active worktree record and its local git worktree directory.
    pub fn cleanup_worktree_record(&self, room_id: &str, worktree_id: &str) -> Result<String> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let wt = self
            .db
            .list_worktrees(room_id)?
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| anyhow!("worktree not found"))?;
        let _ = worktree::cleanup_worktree(
            &room.repo_path,
            &wt.worktree_path,
            Some(&wt.branch_name),
            false,
        );
        let _ = worktree::prune_checkpoints(&room.repo_path, worktree_id);
        self.db
            .update_worktree_status(worktree_id, WorktreeStatus::Cleaned)?;
        self.emit(HubEvent::WorktreeUpdated {
            room_id: room_id.to_string(),
        });
        Ok(format!("已清理 Worktree {}", wt.branch_name))
    }

    fn record_system_error(&self, room_id: &str, chain_id: &str, err: &str) -> Result<()> {
        let msg = Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: self.resolve_valid_chain_id(room_id, Some(chain_id.to_string())),
            reply_to_id: None,
            sender_handle: SENDER_SYSTEM.to_string(),
            msg_type: MsgType::Chat,
            mentions: vec![],
            summary_text: format!("[异常] {err}"),
            detail: None,
            is_resolved: false,
            created_at: now_ms(),
        };
        self.db.insert_message(&msg)?;
        self.emit(HubEvent::MessageAdded {
            room_id: room_id.to_string(),
            message: msg,
        });
        Ok(())
    }

    /// Run `hermes verify --json` on a worktree and store the result.
    pub async fn run_worktree_verify(
        &self,
        room_id: &str,
        worktree_id: &str,
        skip_start: bool,
    ) -> Result<Value> {
        let wts = self.db.list_worktrees(room_id)?;
        let wt = wts
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| anyhow!("worktree not found"))?;
        self.db
            .update_worktree_verify(worktree_id, VerifyStatus::Running, None)?;
        self.emit(HubEvent::WorktreeUpdated {
            room_id: room_id.to_string(),
        });

        let mut cmd = hidden_tokio_command(&self.hermes.default_bin);
        cmd.arg("verify")
            .arg(&wt.worktree_path)
            .arg("--json")
            .kill_on_drop(true);
        if skip_start {
            cmd.arg("--skip-start");
        }
        let out = match tokio::time::timeout(std::time::Duration::from_secs(180), cmd.output()).await
        {
            Ok(Ok(o)) => o,
            Ok(Err(e)) => {
                let _ = self.db.update_worktree_verify(
                    worktree_id,
                    VerifyStatus::Failed,
                    Some(&json!({ "error": format!("run hermes verify failed: {e}") })),
                );
                self.emit(HubEvent::WorktreeUpdated {
                    room_id: room_id.to_string(),
                });
                return Err(e).context("run hermes verify");
            }
            Err(_) => {
                let _ = self.db.update_worktree_verify(
                    worktree_id,
                    VerifyStatus::Failed,
                    Some(&json!({ "error": "hermes verify timed out after 180s" })),
                );
                self.emit(HubEvent::WorktreeUpdated {
                    room_id: room_id.to_string(),
                });
                anyhow::bail!("hermes verify timed out after 180s");
            }
        };
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let parsed: Value = serde_json::from_str(stdout.trim()).unwrap_or_else(|_| {
            json!({
                "ok": out.status.success(),
                "stdout": stdout,
                "stderr": String::from_utf8_lossy(&out.stderr).to_string()
            })
        });
        let status = if out.status.success() {
            VerifyStatus::Passed
        } else {
            VerifyStatus::Failed
        };
        self.db
            .update_worktree_verify(worktree_id, status, Some(&parsed))?;
        self.emit(HubEvent::WorktreeUpdated {
            room_id: room_id.to_string(),
        });
        Ok(parsed)
    }

    pub fn inspect_worktree(&self, room_id: &str, worktree_id: &str) -> Result<WorktreeDiff> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let wt = self
            .db
            .list_worktrees(room_id)?
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| anyhow!("worktree not found"))?;
        worktree::inspect_worktree_diff(&wt.worktree_path, &room.base_branch, &wt.branch_name)
    }

    pub fn precheck_worktree_merge(
        &self,
        room_id: &str,
        worktree_id: &str,
    ) -> Result<MergePrecheck> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let wt = self
            .db
            .list_worktrees(room_id)?
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| anyhow!("worktree not found"))?;
        worktree::precheck_merge(&room.repo_path, &room.base_branch, &wt.branch_name)
    }

    pub fn inspect_main_repo(&self, room_id: &str) -> Result<WorktreeDiff> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        if room.repo_path.trim().is_empty() || !worktree::is_git_repo(&room.repo_path) {
            return Ok(WorktreeDiff {
                branch_name: String::new(),
                base_branch: String::new(),
                files: Vec::new(),
                unified_diff: String::new(),
            });
        }
        worktree::inspect_main_repo_diff(&room.repo_path)
    }

    pub fn list_main_checkpoints(&self, room_id: &str) -> Result<Vec<CheckpointInfo>> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        if room.repo_path.trim().is_empty() || !worktree::is_git_repo(&room.repo_path) {
            return Ok(Vec::new());
        }
        worktree::list_checkpoints(&room.repo_path, "main")
    }

    pub fn rollback_main_checkpoint(&self, room_id: &str, ref_name: &str) -> Result<String> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let res = worktree::rollback_checkpoint_preserving(
            &room.repo_path,
            ref_name,
            &room.worktree_env_files,
        )?;
        self.emit(HubEvent::WorktreeUpdated {
            room_id: room_id.to_string(),
        });
        Ok(res)
    }

    /// R-24: Inspect read-only unified diff between two checkpoint refs in a room repo.
    pub fn diff_between_checkpoints(
        &self,
        room_id: &str,
        before_ref: &str,
        after_ref: &str,
    ) -> Result<WorktreeDiff> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        if room.repo_path.trim().is_empty() || !worktree::is_git_repo(&room.repo_path) {
            return Err(anyhow!("当前工作区未绑定 Git 仓库"));
        }
        worktree::diff_between_refs(&room.repo_path, before_ref, after_ref)
    }

    /// R-24: WeChat-style recall for a human message.
    /// Marks the message as a recalled capsule while preserving original text/images/reply target
    /// inside `detail` so the user can click "Re-edit", excludes it from future agent context,
    /// and stops any agents currently running on that message's chain.
    pub fn recall_message(&self, room_id: &str, msg_id: &str) -> Result<Message> {
        let orig = self
            .db
            .get_message_by_id(msg_id)?
            .ok_or_else(|| anyhow!("消息不存在或已被删除"))?;
        if orig.room_id != room_id {
            return Err(anyhow!("消息不属于当前工作区"));
        }
        if orig.sender_handle != SENDER_HUMAN {
            return Err(anyhow!("仅支持撤回自己发送的消息"));
        }
        if orig
            .detail
            .as_ref()
            .and_then(|d| d.get("recalled"))
            .and_then(|v| v.as_bool())
            == Some(true)
        {
            return Ok(orig);
        }

        let mut recalled_images: Vec<String> = Vec::new();
        if let Some(arr) = orig
            .detail
            .as_ref()
            .and_then(|d| d.get("image_paths"))
            .and_then(|v| v.as_array())
        {
            for p in arr.iter().filter_map(|x| x.as_str()) {
                let t = p.trim();
                if !t.is_empty() && !recalled_images.iter().any(|x| x == t) {
                    recalled_images.push(t.to_string());
                }
            }
        }
        if let Some(p) = orig
            .detail
            .as_ref()
            .and_then(|d| d.get("image_path"))
            .and_then(|v| v.as_str())
        {
            let t = p.trim();
            if !t.is_empty() && !recalled_images.iter().any(|x| x == t) {
                recalled_images.insert(0, t.to_string());
            }
        }

        let detail = json!({
            "recalled": true,
            "recalled_text": orig.summary_text,
            "recalled_images": recalled_images,
            "recalled_reply_to_id": orig.reply_to_id,
            "recalled_at": now_ms(),
        });
        let summary = "你撤回了一条消息".to_string();
        self.db.recall_message(room_id, msg_id, &summary, &detail)?;

        if let Some(ref cid) = orig.chain_id {
            let prefix = format!("{room_id}:");
            let affected_handles: Vec<String> = {
                let map = self.agent_chains.lock().unwrap();
                map.iter()
                    .filter(|(k, v)| k.starts_with(&prefix) && *v == cid)
                    .filter_map(|(k, _)| k.strip_prefix(&prefix).map(|h| h.to_string()))
                    .collect()
            };
            for h in affected_handles {
                let _ = self.stop_agent(room_id, &h);
            }
        }

        self.emit(HubEvent::MessageUpdated {
            room_id: room_id.to_string(),
            message_id: msg_id.to_string(),
        });
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        self.db
            .get_message_by_id(msg_id)?
            .ok_or_else(|| anyhow!("撤回后读取消息失败"))
    }

    /// R-24: Permanently delete a single message from a room.
    pub fn delete_message(&self, room_id: &str, msg_id: &str) -> Result<bool> {
        let deleted = self.db.delete_message(room_id, msg_id)?;
        if deleted {
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
        }
        Ok(deleted)
    }

    pub fn sync_worktree_from_main(&self, room_id: &str, worktree_id: &str) -> Result<String> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let wt = self
            .db
            .list_worktrees(room_id)?
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| anyhow!("worktree not found"))?;
        let msg = worktree::sync_worktree_from_main(
            &room.repo_path,
            &wt.worktree_path,
            &room.base_branch,
        )?;
        self.emit(HubEvent::WorktreeUpdated {
            room_id: room_id.to_string(),
        });
        Ok(msg)
    }

    pub fn merge_worktree(
        &self,
        room_id: &str,
        worktree_id: &str,
        cleanup_after: bool,
    ) -> Result<MergeOutcome> {
        self.merge_worktree_with_strategy(
            room_id,
            worktree_id,
            cleanup_after,
            MergeStrategy::CleanOnly,
        )
    }

    pub fn merge_worktree_with_strategy(
        &self,
        room_id: &str,
        worktree_id: &str,
        cleanup_after: bool,
        strategy: MergeStrategy,
    ) -> Result<MergeOutcome> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let wt = self
            .db
            .list_worktrees(room_id)?
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| anyhow!("worktree not found"))?;

        let outcome = worktree::safe_merge_with_strategy(
            &room.repo_path,
            &room.base_branch,
            &wt.branch_name,
            Some(std::path::Path::new(&wt.worktree_path)),
            None,
            strategy,
        )?;
        if outcome.merged {
            let new_status = if cleanup_after {
                let _ = worktree::cleanup_worktree(
                    &room.repo_path,
                    &wt.worktree_path,
                    Some(&wt.branch_name),
                    true,
                );
                let _ = worktree::prune_checkpoints(&room.repo_path, worktree_id);
                WorktreeStatus::Cleaned
            } else {
                WorktreeStatus::Merged
            };
            self.db.update_worktree_status(worktree_id, new_status)?;
        } else if !outcome.conflicted_files.is_empty() {
            self.db
                .update_worktree_status(worktree_id, WorktreeStatus::Conflicted)?;
        }

        let msg = Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: None,
            reply_to_id: None,
            sender_handle: SENDER_SYSTEM.to_string(),
            msg_type: MsgType::MergeResult,
            mentions: vec![],
            summary_text: outcome.message.clone(),
            detail: Some(serde_json::to_value(&outcome)?),
            is_resolved: outcome.merged,
            created_at: now_ms(),
        };
        self.db.insert_message(&msg)?;
        self.emit(HubEvent::MessageAdded {
            room_id: room_id.to_string(),
            message: msg,
        });
        self.emit(HubEvent::WorktreeUpdated {
            room_id: room_id.to_string(),
        });
        Ok(outcome)
    }

    /// Execute a `DispatchTask` / `CancelTask` received symmetrically from a remote peer Agora
    /// over WebSocket, streaming `seq`-numbered `TaskEvent` and final `TaskDiff` back!
    pub fn handle_incoming_peer_frame(
        self: &Arc<Self>,
        frame: MeshFrame,
        reply_tx: mpsc::UnboundedSender<MeshFrame>,
    ) {
        match frame {
            MeshFrame::DispatchTask {
                task_id,
                room_id,
                chain_id,
                agent,
                prompt,
                cwd,
                expected_base_commit,
                anti_sycophancy,
                max_turns,
                run_budget_secs,
                idle_timeout_secs,
            } => {
                if let Ok(Some(room)) = self.db.get_room(&room_id) {
                    if room.local_only {
                        warn!("拒绝远端 DispatchTask：目标房间 {room_id} 已开启 local_only 合规锁");
                        let _ = reply_tx.send(MeshFrame::TaskEvent {
                            task_id,
                            seq: 1,
                            room_id,
                            agent_handle: agent.handle,
                            event: AgentEvent::Error {
                                message: "目标工作区已开启「仅限本机」合规锁，拒绝跨机任务执行".into(),
                            },
                        });
                        return;
                    }
                }
                let effective_cwd = if let Some(req_cwd) = cwd {
                    let req_path = std::path::PathBuf::from(&req_cwd);
                    let canon_req = std::fs::canonicalize(&req_path).ok();
                    let mut allowed_roots: Vec<std::path::PathBuf> = Vec::new();
                    if let Ok(rooms) = self.db.list_rooms() {
                        for r in rooms {
                            if r.local_only {
                                continue;
                            }
                            if !r.repo_path.trim().is_empty() {
                                if let Ok(cp) = std::fs::canonicalize(&r.repo_path) {
                                    allowed_roots.push(cp);
                                }
                            }
                            if let Ok(sp) = std::fs::canonicalize(Self::room_sandbox_dir(&r.id)) {
                                allowed_roots.push(sp);
                            }
                        }
                    }
                    if let Ok(extra) = std::env::var("AGORA_ALLOWED_WORKDIRS") {
                        for item in extra.split(if cfg!(windows) { ';' } else { ':' }) {
                            if !item.trim().is_empty() {
                                if let Ok(cp) = std::fs::canonicalize(item.trim()) {
                                    allowed_roots.push(cp);
                                }
                            }
                        }
                    }
                    let allowed = canon_req
                        .as_ref()
                        .map(|cr| allowed_roots.iter().any(|root| cr.starts_with(root)))
                        .unwrap_or(false);
                    if !allowed {
                        warn!("拒绝远端 DispatchTask 越界目录请求: {req_cwd}");
                        let _ = reply_tx.send(MeshFrame::TaskEvent {
                            task_id,
                            seq: 1,
                            room_id,
                            agent_handle: agent.handle,
                            event: AgentEvent::Error {
                                message: format!("拒绝在未授权目录执行任务: {req_cwd}"),
                            },
                        });
                        return;
                    }
                    req_cwd
                } else {
                    Self::room_sandbox_dir(&room_id)
                };
                // Defer `git rev-parse` / `git fetch` into the spawned blocking task so we never
                // stall the Mesh session heartbeat loop.
                let expected_base_commit_async = expected_base_commit.clone();
                let (cancel_tx, cancel_rx) = watch::channel(false);
                let cancel_key = format!("peer:{task_id}");
                self.cancels.lock().unwrap().insert(
                    cancel_key.clone(),
                    ActiveRunHandle {
                        run_id: task_id.clone(),
                        cancel_tx,
                        steered: Arc::new(AtomicBool::new(false)),
                    },
                );

                let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
                let tid_fwd = task_id.clone();
                let rid_fwd = room_id.clone();
                let handle_fwd = agent.handle.clone();
                let cwd_for_diff = effective_cwd.clone();
                tokio::spawn(async move {
                    let mut seq = 0u64;
                    while let Some(ev) = ev_rx.recv().await {
                        seq += 1;
                        let is_final = matches!(ev, AgentEvent::FinalReply { .. });
                        let _ = reply_tx.send(MeshFrame::TaskEvent {
                            task_id: tid_fwd.clone(),
                            seq,
                            room_id: rid_fwd.clone(),
                            agent_handle: handle_fwd.clone(),
                            event: ev,
                        });
                        if is_final {
                            if let Ok(branch) = worktree::current_branch(&cwd_for_diff) {
                                if let Ok(diff) = worktree::inspect_worktree_diff(
                                    &cwd_for_diff,
                                    "HEAD",
                                    &branch,
                                ) {
                                    if !diff.unified_diff.trim().is_empty() {
                                        let _ = reply_tx.send(MeshFrame::TaskDiff {
                                            task_id: tid_fwd.clone(),
                                            room_id: rid_fwd.clone(),
                                            agent_handle: handle_fwd.clone(),
                                            branch_name: branch,
                                            unified_diff: diff.unified_diff.clone(),
                                            patch_bundle: diff.unified_diff,
                                        });
                                    }
                                }
                            }
                        }
                    }
                });

                let req = RunRequest {
                    agent: agent.clone(),
                    room_id,
                    chain_id,
                    cwd: effective_cwd,
                    prompt,
                    image_path: None,
                    max_turns,
                    run_budget_secs,
                    idle_timeout_secs,
                    tool_idle_timeout_secs: DEFAULT_TOOL_IDLE_TIMEOUT_SECS,
                    timeout_action: TimeoutAction::SoftWarn,
                    anti_sycophancy,
                    cold_start_fallback_prompt: None,
                };
                let hub = Arc::clone(self);
                let fetch_cwd = req.cwd.clone();
                tokio::spawn(async move {
                    if let Some(expected) = expected_base_commit_async {
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Ok(out) = crate::proc::hidden_command("git")
                                .current_dir(&fetch_cwd)
                                .args(["rev-parse", "HEAD"])
                                .output()
                            {
                                let local_head =
                                    String::from_utf8_lossy(&out.stdout).trim().to_string();
                                if !local_head.is_empty() && local_head != expected {
                                    let _ = crate::proc::hidden_command("git")
                                        .current_dir(&fetch_cwd)
                                        .args(["fetch", "--all", "--prune"])
                                        .output();
                                }
                            }
                        })
                        .await;
                    }
                    let _ = match req.agent.adapter_type.as_str() {
                        adapter::CLI_HERMES => hub.hermes.run(req, ev_tx, cancel_rx).await,
                        adapter::CLI_ACP => hub.acp.run(req, ev_tx, cancel_rx).await,
                        adapter::HTTP_OPENAI => hub.http_openai.run(req, ev_tx, cancel_rx).await,
                        _ => hub.generic_cli.run(req, ev_tx, cancel_rx).await,
                    };
                    hub.cancels.lock().unwrap().remove(&cancel_key);
                });
            }
            MeshFrame::CancelTask { task_id } => {
                let key = format!("peer:{task_id}");
                if let Some(handle) = self.cancels.lock().unwrap().get(&key) {
                    let _ = handle.cancel_tx.send(true);
                }
            }
            _ => {}
        }
    }

    /// Generate a ready-to-edit SKILL.md draft distilled from the room's recent conversation.
    pub fn build_room_skill_draft(&self, room_id: &str) -> Result<(String, String)> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found"))?;
        let msgs = self.db.list_messages(room_id, 15, None)?;
        let slug: String = room
            .name
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let name = format!("{}-workflow", slug.trim_matches('-'));
        let mut bullets = String::new();
        for m in msgs.iter().rev().take(8).rev() {
            let line: String = m
                .summary_text
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .chars()
                .take(140)
                .collect();
            if !line.is_empty() {
                bullets.push_str(&format!("- **@{}**: {}\n", m.sender_handle, line));
            }
        }
        let md = format!(
            "---\nname: {name}\ndescription: Distilled workflow and lessons learned from Agora room {}\n---\n\n# {} 协作经验沉淀\n\n## 核心滚动纪要\n{}\n\n## 关键对话要点\n{}\n",
            room.name,
            room.name,
            if room.rolling_summary.trim().is_empty() {
                "(待补充)".to_string()
            } else {
                room.rolling_summary.clone()
            },
            bullets
        );
        Ok((name, md))
    }

    /// R-33: Distill multi-turn room collaboration/troubleshooting into a reusable shared `SKILL.md`
    /// using the top runnable local member strictly in **left sidebar order (`sort_order ASC`)**
    /// (trying primary model + fallback models in isolated read-only bypass mode).
    pub async fn distill_room_skill_ai(
        self: &Arc<Self>,
        room_id: &str,
        topic: Option<&str>,
        requested_handle: Option<&str>,
    ) -> Result<DistillSkillOutcome> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("房间不存在"))?;
        let after = room.compacted_before_seq.max(0);
        let messages = self
            .db
            .list_substantive_messages_after(room_id, after, 35)?;
        let msg_count = messages.len();
        let topic_clean = topic.map(str::trim).filter(|s| !s.is_empty());

        let mut transcript = String::new();
        for (_, m) in &messages {
            let body = Self::format_tiered_body(&m.summary_text, 900);
            transcript.push_str(&format!("- @{}: {}\n", m.sender_handle, body));
        }
        let iron_rules = if room.pinned_context.trim().is_empty() {
            "（无）".to_string()
        } else {
            Self::truncate_chars(room.pinned_context.trim(), 1200)
        };
        let topic_hint = topic_clean
            .map(|t| format!("\n【用户指定提炼主题】\n{t}\n"))
            .unwrap_or_default();

        let prompt = format!(
            "你是 Agora 团队的公共 Skill 提炼专家。请从下方多轮群聊协作与排障记录中，提炼一份**全员可复用**的标准 `SKILL.md`。\n\
             严格要求：\n\
             1. 必须以标准 YAML frontmatter 开头：\n\
                ---\n\
                name: <简短英文 kebab-case 技能名，如 agora-tauri-build>\n\
                description: <一句话说明适用场景与触发词>\n\
                ---\n\
             2. 正文结构清晰紧凑，包含：## 适用与触发场景、## 标准执行步骤（附真实可运行命令）、## 验证标准与避坑清单。\n\
             3. 只保留经实证确认的准确做法与铁律，剔除已证伪的弯路和寒暄废话。\n\
             4. 直接输出完整 `SKILL.md` 原文，不要包多余解释。{topic_hint}\n\
             【当前房间铁律】\n{iron_rules}\n\n\
             【近期多轮群聊记录（共 {msg_count} 条）】\n{transcript}"
        );

        let llm_res = if msg_count > 0 {
            self.run_isolated_sidebar_ai_task(&room, "distill_skill", &prompt, requested_handle, 60)
                .await?
        } else {
            None
        };

        if let Some((markdown, handle, model)) = llm_res {
            let parsed_name = Self::extract_frontmatter_name(&markdown)
                .or_else(|| {
                    topic_clean.map(|t| Self::slugify_skill_name(t))
                })
                .unwrap_or_else(|| {
                    let s = Self::slugify_skill_name(&room.name);
                    if s.is_empty() {
                        "room-workflow".to_string()
                    } else {
                        format!("{s}-workflow")
                    }
                });
            return Ok(DistillSkillOutcome {
                name: parsed_name,
                markdown,
                mode: "llm".to_string(),
                summarizer_handle: Some(handle),
                summarizer_model: model,
                message_count: msg_count,
            });
        }

        let (fallback_name, fallback_md) = self.build_room_skill_draft(room_id)?;
        let final_name = topic_clean
            .map(Self::slugify_skill_name)
            .filter(|s| !s.is_empty())
            .unwrap_or(fallback_name);
        Ok(DistillSkillOutcome {
            name: final_name,
            markdown: fallback_md,
            mode: "fallback".to_string(),
            summarizer_handle: None,
            summarizer_model: None,
            message_count: msg_count,
        })
    }

    fn slugify_skill_name(raw: &str) -> String {
        let s: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c.to_ascii_lowercase()
                } else {
                    '-'
                }
            })
            .collect();
        let mut collapsed = String::new();
        let mut prev_dash = false;
        for c in s.trim_matches('-').chars() {
            if c == '-' {
                if !prev_dash {
                    collapsed.push(c);
                }
                prev_dash = true;
            } else {
                collapsed.push(c);
                prev_dash = false;
            }
        }
        collapsed.chars().take(48).collect()
    }

    fn extract_frontmatter_name(md: &str) -> Option<String> {
        let mut lines = md.lines();
        if lines.next()?.trim() != "---" {
            return None;
        }
        for line in lines {
            let t = line.trim();
            if t == "---" {
                break;
            }
            if let Some(rest) = t.strip_prefix("name:") {
                let cleaned = rest.trim().trim_matches(['"', '\'']).trim();
                let slug = Self::slugify_skill_name(cleaned);
                if !slug.is_empty() {
                    return Some(slug);
                }
            }
        }
        None
    }

    /// Sync local Antigravity + Hermes skills and MCP configs into SQLite registry,
    /// and idempotently ensure Hermes mounts Agora's `shared-skills` directory.
    pub fn sync_local_assets(&self) -> Result<(Vec<SkillRecord>, Vec<McpServerRecord>)> {
        let _ = assets::ensure_hermes_external_dir();
        for s in assets::discover_local_skills() {
            let _ = self.db.upsert_skill(&s);
        }
        for m in assets::import_agy_mcp_servers() {
            let _ = self.db.upsert_mcp_server(&m);
        }
        Ok((self.db.list_skills()?, self.db.list_mcp_servers()?))
    }

    // =========================================================================
    // MCP JSON-RPC 2.0 Server (served over Windows Named Pipe to agora-mcp-bridge)
    // =========================================================================

    pub fn mcp_tools_schema() -> Value {
        json!([
            {
                "name": "board_register",
                "description": "注册 @agy (或外部 MCP Agent) 为 Agora 群聊在线成员，并返回当前活跃房间与未读收件箱数量。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "handle": { "type": "string", "default": "agy" },
                        "room_id": { "type": "string" }
                    }
                }
            },
            {
                "name": "board_listen",
                "description": "模式 A 持续值班监听：阻塞等待 Agora 群聊中发给当前成员的新消息或协作反馈（等待期间零 Token 消耗，默认等待 150 秒以适配 IDE MCP 180 秒调用上限；超时返回后若用户未叫停应立即再次调用以保持值班）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "handle": { "type": "string", "default": "agy" },
                        "timeout_sec": { "type": "integer", "default": 150 }
                    }
                }
            },
            {
                "name": "board_read",
                "description": "读取指定 Agora 房间的最新群聊消息与成员状态。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "limit": { "type": "integer", "default": 20 }
                    },
                    "required": ["room_id"]
                }
            },
            {
                "name": "board_post",
                "description": "以 @agy 身份在 Agora 群聊发言并可 @ 指定 Hermes 成员接力。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "chain_id": { "type": "string" },
                        "sender": { "type": "string", "default": "agy" },
                        "content": { "type": "string" }
                    },
                    "required": ["room_id", "content"]
                }
            },
            {
                "name": "board_propose_plan",
                "description": "Lead 模式下在群聊提交派活计划卡片，等待用户点击批准后并发拉起 Worktree 执行。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "chain_id": { "type": "string" },
                        "summary": { "type": "string" },
                        "tasks": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "target": { "type": "string" },
                                    "worktree": { "type": "boolean" },
                                    "task": { "type": "string" }
                                },
                                "required": ["target", "worktree", "task"]
                            }
                        }
                    },
                    "required": ["room_id", "summary", "tasks"]
                }
            },
            {
                "name": "escalate_to_human",
                "description": "遇到分歧或阻塞时在群聊弹出结构化 A/B/C 决策卡片请求用户拍板。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "chain_id": { "type": "string" },
                        "reason": { "type": "string" },
                        "options": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "id": { "type": "string" },
                                    "label": { "type": "string" },
                                    "detail": { "type": "string" },
                                    "recommended": { "type": "boolean" }
                                },
                                "required": ["id", "label"]
                            }
                        }
                    },
                    "required": ["room_id", "reason", "options"]
                }
            },
            {
                "name": "worktree_inspect",
                "description": "查看指定房间内某个 Worktree 的改动文件与 Unified Diff。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "worktree_id": { "type": "string" }
                    },
                    "required": ["room_id", "worktree_id"]
                }
            },
            {
                "name": "hermes_usage",
                "description": "查询 Agora 今日 Token 与成本账本。",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "mcp_gateway_list",
                "description": "P2 分布式 MCP 复用网关：列出本机托管以及所有在线远端节点暴露的 MCP 工具目录（原地运行、脱敏 Schema）。",
                "inputSchema": { "type": "object", "properties": {} }
            },
            {
                "name": "mcp_gateway_call",
                "description": "P2 位置透明 MCP 代理调用：在目标机器原地执行指定 MCP Server 的工具（target_node 为 'local' 或远端 node_id）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "target_node": { "type": "string", "description": "'local' 或远端节点 node_id" },
                        "server_id": { "type": "string" },
                        "tool_name": { "type": "string" },
                        "arguments": { "type": "object" }
                    },
                    "required": ["target_node", "server_id", "tool_name"]
                }
            }
        ])
    }

    pub async fn handle_mcp_jsonrpc(self: &Arc<Self>, msg: Value) -> Option<Value> {
        self.handle_mcp_jsonrpc_scoped(msg, false).await
    }

    pub async fn handle_mcp_jsonrpc_scoped(
        self: &Arc<Self>,
        msg: Value,
        is_remote: bool,
    ) -> Option<Value> {
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        // Per JSON-RPC 2.0 spec, notifications (requests without `id`) must never receive a response.
        let Some(id) = msg.get("id").cloned() else {
            return None;
        };
        if method.starts_with("notifications/") {
            return None;
        }
        if method.is_empty() {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32600, "message": "Invalid Request: missing method" }
            }));
        }

        let reply_ok = |result: Value| {
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": result
            }))
        };

        match method {
            "initialize" => reply_ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "agora", "version": "0.1.0" }
            })),
            "ping" => reply_ok(json!({})),
            "agora/handshake" => {
                if !is_remote {
                    let handle = msg
                        .pointer("/params/handle")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    self.touch_mcp_handshake(handle);
                    if let Some(bid) = msg.pointer("/params/bridge_id").and_then(|v| v.as_str()) {
                        self.touch_mcp_bridge(handle, bid);
                    }
                }
                reply_ok(json!({ "ok": true }))
            }
            "agora/heartbeat" => {
                if !is_remote {
                    let handle = msg
                        .pointer("/params/handle")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let bid = msg
                        .pointer("/params/bridge_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    self.touch_mcp_bridge(handle, bid);
                }
                reply_ok(json!({ "ok": true }))
            }
            "agora/goodbye" => {
                if !is_remote {
                    let handle = msg
                        .pointer("/params/handle")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let bid = msg
                        .pointer("/params/bridge_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    self.remove_mcp_bridge(handle, bid);
                }
                reply_ok(json!({ "ok": true }))
            }
            "agora/cancelled" => {
                if !is_remote {
                    let handle = msg
                        .pointer("/params/handle")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    self.cancel_mcp_client(handle);
                }
                reply_ok(json!({ "ok": true }))
            }
            "tools/list" => reply_ok(json!({ "tools": Self::mcp_tools_schema() })),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(json!({}));
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match self.dispatch_mcp_tool(name, args, is_remote).await {
                    Ok(val) => reply_ok(json!({
                        "content": [{ "type": "text", "text": serde_json::to_string_pretty(&val).unwrap_or_default() }],
                        "isError": false
                    })),
                    Err(e) => reply_ok(json!({
                        "content": [{ "type": "text", "text": format!("error: {e:#}") }],
                        "isError": true
                    })),
                }
            }
            _ => Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            })),
        }
    }

    async fn dispatch_mcp_tool(
        self: &Arc<Self>,
        name: &str,
        args: Value,
        is_remote: bool,
    ) -> Result<Value> {
        if is_remote {
            if let Some(rid) = args.get("room_id").and_then(|v| v.as_str()) {
                if let Ok(Some(room)) = self.db.get_room(rid) {
                    if room.local_only {
                        anyhow::bail!("目标工作区已开启「仅限本机」合规锁，拒绝跨机 MCP 访问");
                    }
                }
            }
            if name == "hermes_usage" {
                anyhow::bail!("跨机请求不允许访问本机全局用量账本");
            }
        }
        match name {
            "board_register" => {
                let handle = args
                    .get("handle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agy")
                    .trim()
                    .to_ascii_lowercase();
                self.touch_mcp_presence(&handle);
                let rooms: Vec<Room> = self
                    .db
                    .list_rooms()?
                    .into_iter()
                    .filter(|r| !is_remote || !r.local_only)
                    .collect();
                for r in &rooms {
                    if let Some(a) = self.db.get_agent_by_handle(&r.id, &handle)? {
                        let _ = self.db.update_agent_status(&a.id, AgentStatus::Idle);
                    } else {
                        // Auto-register any new MCP IDE client (Cursor, Claude Desktop, WorkBuddy, QCode, etc.)
                        let new_agent = Agent {
                            id: new_id(),
                            room_id: r.id.clone(),
                            handle: handle.clone(),
                            display_name: handle.to_uppercase(),
                            adapter_type: adapter::MCP_CLIENT.to_string(),
                            model: None,
                            reasoning: None,
                            write_mode: WriteMode::ReadOnly,
                            system_prompt: String::new(),
                            external_session_id: None,
                            adapter_config: json!({ "client": handle }),
                            capabilities: json!({ "mcp_client": true }),
                            status: AgentStatus::Idle,
                            last_seen_seq: 0,
                            fallback_models: None,
                        };
                        let _ = self.db.upsert_agent(&new_agent);
                    }
                    self.emit(HubEvent::AgentStatusChanged {
                        room_id: r.id.clone(),
                        agent_handle: handle.clone(),
                        status: AgentStatus::Idle,
                        label: "MCP 在线监听".into(),
                    });
                    self.emit(HubEvent::RoomUpdated {
                        room_id: r.id.clone(),
                    });
                }
                let unread = self
                    .mcp_inbox
                    .lock()
                    .unwrap()
                    .get(&handle)
                    .map(|v| v.len())
                    .unwrap_or(0);
                Ok(json!({
                    "status": "online",
                    "handle": handle,
                    "rooms": rooms.iter().map(|r| json!({"id": r.id, "name": r.name, "repo_path": r.repo_path})).collect::<Vec<_>>(),
                    "unread_inbox": unread
                }))
            }
            "board_listen" => {
                let handle = args
                    .get("handle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agy")
                    .trim()
                    .to_ascii_lowercase();
                // Default 150s stays safely under typical IDE MCP 180s client call timeouts
                // so timed-out zombie waiters never linger on the server.
                if is_remote {
                    anyhow::bail!("跨机节点不支持直接监听本机 board_listen 队列（请使用 DispatchTask）");
                }
                let timeout_sec = args
                    .get("timeout_sec")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(150)
                    .clamp(10, 600);

                self.touch_mcp_presence(&handle);

                // Reset stale DB `Working` status when inbox appears empty, BEFORE atomically
                // re-checking `mcp_inbox` and registering into `listen_waiters`.
                let inbox_empty_now = {
                    let inbox = self.mcp_inbox.lock().unwrap();
                    inbox.get(&handle).map(|q| q.is_empty()).unwrap_or(true)
                };
                if inbox_empty_now {
                    if let Ok(rooms) = self.db.list_rooms() {
                        for r in rooms {
                            if let Ok(Some(a)) = self.db.get_agent_by_handle(&r.id, &handle) {
                                if matches!(a.status, AgentStatus::Working | AgentStatus::Thinking) {
                                    let _ = self.db.update_agent_status(&a.id, AgentStatus::Idle);
                                    self.emit(HubEvent::AgentStatusChanged {
                                        room_id: r.id.clone(),
                                        agent_handle: handle.clone(),
                                        status: AgentStatus::Idle,
                                        label: "值班监听中".into(),
                                    });
                                    self.reconcile_room_status(&r.id);
                                }
                            }
                        }
                    }
                }

                // Atomic check-and-register under consistent lock order (`listen_waiters` -> `mcp_inbox`)
                // so a concurrent `notify_mcp_agent` can never slip between drain and waiter insert.
                let (tx, mut rx) = oneshot::channel();
                let queued_opt = {
                    let mut waiters = self.listen_waiters.lock().unwrap();
                    let mut inbox = self.mcp_inbox.lock().unwrap();
                    if let Some(queued) = inbox.get_mut(&handle).and_then(|q| {
                        if q.is_empty() {
                            None
                        } else {
                            Some(q.remove(0))
                        }
                    }) {
                        Some(queued)
                    } else {
                        waiters.insert(handle.clone(), vec![tx]);
                        None
                    }
                };
                if let Some(queued) = queued_opt {
                    if let Some(rid) = queued.get("room_id").and_then(|v| v.as_str()) {
                        if let Ok(Some(a)) = self.db.get_agent_by_handle(rid, &handle) {
                            let _ = self.db.update_agent_status(&a.id, AgentStatus::Working);
                            self.emit(HubEvent::AgentStatusChanged {
                                room_id: rid.to_string(),
                                agent_handle: handle.clone(),
                                status: AgentStatus::Working,
                                label: "处理任务中".into(),
                            });
                            self.reconcile_room_status(rid);
                        }
                    }
                    self.emit(HubEvent::NodesUpdated);
                    return Ok(queued);
                }
                self.emit(HubEvent::NodesUpdated);

                let deadline = tokio::time::sleep(std::time::Duration::from_secs(timeout_sec));
                tokio::pin!(deadline);
                let mut hb = tokio::time::interval(std::time::Duration::from_secs(30));
                hb.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

                let res = loop {
                    tokio::select! {
                        recv = &mut rx => {
                            match recv {
                                Ok(payload) => break Ok(payload),
                                Err(_) => break Ok(json!({
                                    "event": "superseded",
                                    "handle": handle,
                                    "instruction": "已有更新的 board_listen 接管监听，当前旧监听已退出。"
                                })),
                            }
                        }
                        _ = hb.tick() => {
                            self.touch_mcp_presence(&handle);
                        }
                        _ = &mut deadline => {
                            break Ok(json!({
                                "event": "timeout",
                                "handle": handle,
                                "instruction": format!("当前处于 Agora 群聊持续值班模式（已等待 {} 秒无新消息），请立即再次调用 board_listen(handle=\"{}\") 继续待命，不要结束对话，直到用户明确叫停。", timeout_sec, handle)
                            }));
                        }
                    }
                };
                // Drop `rx` and prune closed waiters BEFORE emitting `NodesUpdated` so
                // `has_live_mcp_listener` immediately observes offline/connected accurately.
                drop(rx);
                {
                    let mut map = self.listen_waiters.lock().unwrap();
                    if let Some(q) = map.get_mut(&handle) {
                        q.retain(|tx| !tx.is_closed());
                        if q.is_empty() {
                            map.remove(&handle);
                        }
                    }
                }
                self.emit(HubEvent::NodesUpdated);
                res
            }
            "board_read" => {
                let room_id = args
                    .get("room_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("room_id required"))?;
                let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(20) as usize;
                let msgs = self.db.list_messages(room_id, limit, None)?;
                let agents = self.db.list_agents(room_id)?;
                Ok(json!({ "agents": agents, "messages": msgs }))
            }
            "board_post" => {
                let room_id = args
                    .get("room_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("room_id required"))?;
                let content = args
                    .get("content")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("content required"))?;
                let raw_sender = args
                    .get("sender")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agy")
                    .trim()
                    .to_ascii_lowercase();
                let sender = if raw_sender.is_empty() {
                    "agy".to_string()
                } else {
                    raw_sender
                };
                let candidate_chain = args
                    .get("chain_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        let ak = format!("{room_id}:{sender}");
                        self.agent_chains.lock().unwrap().get(&ak).cloned()
                    })
                    .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned());
                let valid_chain_id = self.resolve_valid_chain_id(room_id, candidate_chain);
                let mentions = parse_mentions(content);
                let msg = Message {
                    id: new_id(),
                    room_id: room_id.to_string(),
                    chain_id: valid_chain_id.clone(),
                    reply_to_id: None,
                    sender_handle: sender.clone(),
                    msg_type: MsgType::Chat,
                    mentions: mentions.clone(),
                    summary_text: content.to_string(),
                    detail: None,
                    is_resolved: false,
                    created_at: now_ms(),
                };
                self.db.insert_message(&msg)?;
                self.append_room_history(room_id, &msg);
                self.maybe_update_mechanical_summary(room_id, &sender, content);
                self.touch_mcp_presence(&sender);
                // Reset MCP sender back to Idle & advance its read watermark
                if let Ok(Some(sender_agent)) = self.db.get_agent_by_handle(room_id, &sender) {
                    if let Ok(Some(seq)) = self.db.get_message_seq(&msg.id) {
                        let _ = self.db.advance_agent_seen_seq(&sender_agent.id, seq);
                    }
                    let _ = self.db.update_agent_status(&sender_agent.id, AgentStatus::Idle);
                    self.emit(HubEvent::AgentStatusChanged {
                        room_id: room_id.to_string(),
                        agent_handle: sender.clone(),
                        status: AgentStatus::Idle,
                        label: "空闲".into(),
                    });
                }
                info!(
                    "MCP 成员 @{sender} 完成回复（{} 字）",
                    content.chars().count()
                );
                self.emit(HubEvent::MessageAdded {
                    room_id: room_id.to_string(),
                    message: msg.clone(),
                });
                let handoff_cid = match valid_chain_id {
                    Some(cid) => cid,
                    None => self.ensure_valid_chain_id(room_id, &msg.id, None),
                };
                if !self.on_roundtable_wave_reply(room_id, &handoff_cid, &sender, &msg.id, content) {
                    let handoff_mentions: Vec<String> = mentions
                        .iter()
                        .filter(|m| m.as_str() != sender.as_str())
                        .cloned()
                        .collect();
                    if handoff_mentions.is_empty() {
                        self.reconcile_room_status(room_id);
                    } else {
                        self.maybe_auto_handoff(
                            room_id,
                            &handoff_cid,
                            &sender,
                            content,
                            &handoff_mentions,
                            Some(&msg.id),
                        );
                    }
                }
                Ok(json!({ "ok": true, "message_id": msg.id, "mentions": mentions }))
            }
            "board_propose_plan" => {
                let room_id = args
                    .get("room_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("room_id required"))?;
                let raw_sender = args
                    .get("sender")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agy")
                    .trim()
                    .to_ascii_lowercase();
                let sender = if raw_sender.is_empty() {
                    "agy".to_string()
                } else {
                    raw_sender
                };
                let candidate_chain = args
                    .get("chain_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        let ak = format!("{room_id}:{sender}");
                        self.agent_chains.lock().unwrap().get(&ak).cloned()
                    })
                    .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned());
                let chain_id = self.ensure_valid_chain_id(room_id, "mcp-plan", candidate_chain);
                let summary = args
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let tasks: Vec<PlanTask> = serde_json::from_value(
                    args.get("tasks").cloned().unwrap_or(json!([])),
                )?;
                let msg = self.post_dispatch_plan(
                    room_id,
                    &chain_id,
                    &sender,
                    DispatchPlan { summary, tasks },
                )?;
                if let Ok(Some(sender_agent)) = self.db.get_agent_by_handle(room_id, &sender) {
                    let _ = self.db.update_agent_status(&sender_agent.id, AgentStatus::Idle);
                    self.emit(HubEvent::AgentStatusChanged {
                        room_id: room_id.to_string(),
                        agent_handle: sender.clone(),
                        status: AgentStatus::Idle,
                        label: "空闲".into(),
                    });
                }
                Ok(json!({ "ok": true, "plan_message_id": msg.id, "status": "waiting_approval" }))
            }
            "escalate_to_human" => {
                let room_id = args
                    .get("room_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("room_id required"))?;
                let raw_sender = args
                    .get("sender")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agy")
                    .trim()
                    .to_ascii_lowercase();
                let sender = if raw_sender.is_empty() {
                    "agy".to_string()
                } else {
                    raw_sender
                };
                let candidate_chain = args
                    .get("chain_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| {
                        let ak = format!("{room_id}:{sender}");
                        self.agent_chains.lock().unwrap().get(&ak).cloned()
                    })
                    .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned());
                let chain_id = self.ensure_valid_chain_id(room_id, "mcp-escalate", candidate_chain);
                let reason = args
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("需要人工决策");
                let options: Vec<DecisionOption> = serde_json::from_value(
                    args.get("options").cloned().unwrap_or(json!([])),
                )?;
                let msg = self.post_decision_card(room_id, &chain_id, &sender, reason, options)?;
                if let Ok(Some(sender_agent)) = self.db.get_agent_by_handle(room_id, &sender) {
                    let _ = self.db.update_agent_status(&sender_agent.id, AgentStatus::Idle);
                    self.emit(HubEvent::AgentStatusChanged {
                        room_id: room_id.to_string(),
                        agent_handle: sender.clone(),
                        status: AgentStatus::Idle,
                        label: "空闲".into(),
                    });
                }
                Ok(json!({ "ok": true, "decision_message_id": msg.id }))
            }
            "worktree_inspect" => {
                let room_id = args
                    .get("room_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("room_id required"))?;
                let wt_id = args
                    .get("worktree_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("worktree_id required"))?;
                let diff = self.inspect_worktree(room_id, wt_id)?;
                Ok(serde_json::to_value(diff)?)
            }
            "hermes_usage" => {
                let sum = self.db.get_usage_summary(&Self::today_str())?;
                Ok(json!({
                    "today": sum,
                    "daily_limit_usd": self.daily_cost_limit
                }))
            }
            "mcp_gateway_list" => {
                let local: Vec<_> = self
                    .mesh
                    .mcp_gateway
                    .list_local_status()
                    .into_iter()
                    .filter(|s| !is_remote || s.exposed)
                    .collect();
                let remote: Vec<Value> = if is_remote {
                    Vec::new()
                } else {
                    self.mesh
                        .list_remote_mcp_catalogs()
                        .into_iter()
                        .map(|(node_id, node_name, entries, templates)| {
                            json!({
                                "node_id": node_id,
                                "node_name": node_name,
                                "entries": entries,
                                "stateless_templates": templates,
                            })
                        })
                        .collect()
                };
                Ok(json!({
                    "local_servers": local,
                    "remote_nodes": remote,
                }))
            }
            "mcp_gateway_call" => {
                let target_node = args
                    .get("target_node")
                    .and_then(|v| v.as_str())
                    .unwrap_or("local");
                let server_id = args
                    .get("server_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("server_id required"))?;
                let tool_name = args
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("tool_name required"))?;
                let tool_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));

                if target_node == "local" || target_node == self.mesh.self_node_info().node_id {
                    self.mesh
                        .mcp_gateway
                        .call_local_tool(server_id, tool_name, tool_args, is_remote)
                        .await
                } else if is_remote {
                    anyhow::bail!("禁止通过远端节点二次跳板调用其他节点 MCP");
                } else {
                    self.mesh
                        .call_remote_mcp_tool(target_node, server_id, tool_name, tool_args)
                        .await
                }
            }
            other => {
                warn!("unknown mcp tool: {other}");
                Err(anyhow!("unknown tool: {other}"))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::RemoteNodeInfo;

    #[tokio::test]
    async fn remote_mesh_dispatch_exits_cleanly_without_deadlock() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("mesh-test", "").unwrap();
        let remote_agent = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "mac-worker".into(),
            display_name: "Mac Worker".into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({ "node_id": "node-mac" }),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&remote_agent).unwrap();

        let (peer_tx, mut peer_rx) = mpsc::unbounded_channel();
        hub.mesh.register_test_node(
            RemoteNodeInfo {
                node_id: "node-mac".into(),
                node_name: "MacBook".into(),
                os: "macos".into(),
                arch: "aarch64".into(),
                harnesses: vec!["hermes".into()],
                toolchains: vec!["rust".into()],
                default_workdir: None,
                online: true,
                connected_at: now_ms(),
                link_mode: crate::mesh_transport::LinkMode::Lan,
                rtt_ms: None,
                active_endpoint: "ws://test".into(),
                relay_url: None,
                proxy_mode: "direct".into(),
                iroh_endpoint_id: None,
                paired_at: None,
                last_seen_at: now_ms(),
            },
            peer_tx,
        );

        let chain_id = new_id();
        hub.db
            .create_chain(&TurnChain {
                id: chain_id.clone(),
                room_id: room.id.clone(),
                root_message_id: new_id(),
                auto_hops: 0,
                status: ChainStatus::Active,
                pending_plan: None,
                created_at: now_ms(),
            })
            .unwrap();

        hub.dispatch_to_agent(&room, remote_agent.clone(), &chain_id, "ping", None);

        // Wait for DispatchTask frame from hub and simulate remote FinalReply
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), peer_rx.recv())
            .await
            .expect("dispatch frame timeout")
            .expect("peer channel closed");
        let task_id = match frame {
            MeshFrame::DispatchTask { task_id, .. } => task_id,
            other => panic!("unexpected frame: {other:?}"),
        };

        hub.mesh.forward_test_task_event(
            &task_id,
            AgentEvent::FinalReply {
                summary: "remote pong".into(),
                mentions: vec![],
            },
        );

        // Must exit & remove cancel entry + set Idle well within 1s (no deadlock)
        let cancel_key = format!("{}:mac-worker", room.id);
        let cleared = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                if !hub.cancels.lock().unwrap().contains_key(&cancel_key) {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await;
        assert!(cleared.is_ok(), "remote dispatch deadlocked instead of cleaning up");
        let saved = hub
            .db
            .get_agent_by_handle(&room.id, "mac-worker")
            .unwrap()
            .unwrap();
        assert_eq!(saved.status, AgentStatus::Idle);
    }

    #[tokio::test]
    async fn steer_run_id_prevents_old_task_from_removing_new_cancel_handle() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("steer-test", "").unwrap();
        let cancel_key = format!("{}:hermes", room.id);

        let (tx1, _rx1) = watch::channel(false);
        let (tx2, rx2) = watch::channel(false);
        hub.cancels.lock().unwrap().insert(
            cancel_key.clone(),
            ActiveRunHandle {
                run_id: "run-1".into(),
                cancel_tx: tx1,
                steered: Arc::new(AtomicBool::new(false)),
            },
        );
        // Second steered dispatch overwrites with run-2
        hub.cancels.lock().unwrap().insert(
            cancel_key.clone(),
            ActiveRunHandle {
                run_id: "run-2".into(),
                cancel_tx: tx2,
                steered: Arc::new(AtomicBool::new(false)),
            },
        );

        // Simulate run-1 attempting cleanup after run-2 registered
        {
            let mut map = hub.cancels.lock().unwrap();
            if map.get(&cancel_key).map(|h| h.run_id.as_str()) == Some("run-1") {
                map.remove(&cancel_key);
            }
        }
        // run-2 must STILL be cancellable via stop_room!
        let stopped = hub.stop_room(&room.id).unwrap();
        assert_eq!(stopped, 1);
        assert!(*rx2.borrow());
    }

    #[tokio::test]
    async fn resolve_decision_continue_routes_back_to_originating_agent_same_chain() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("esc-test", "").unwrap();
        let agy = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "agy".into(),
            display_name: "Antigravity".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::Worktree,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&agy).unwrap();
        let (wait_tx, wait_rx) = oneshot::channel();
        hub.listen_waiters
            .lock()
            .unwrap()
            .entry("agy".into())
            .or_default()
            .push(wait_tx);

        let orig_chain = new_id();
        hub.db
            .create_chain(&TurnChain {
                id: orig_chain.clone(),
                room_id: room.id.clone(),
                root_message_id: new_id(),
                auto_hops: 0,
                status: ChainStatus::Active,
                pending_plan: None,
                created_at: now_ms(),
            })
            .unwrap();
        let card = hub
            .post_decision_card(
                &room.id,
                &orig_chain,
                "agy",
                "需要人工拍板",
                vec![DecisionOption {
                    id: "continue".into(),
                    label: "批准继续执行".into(),
                    detail: String::new(),
                    recommended: true,
                }],
            )
            .unwrap();

        hub.resolve_decision_card(&room.id, &card.id, "continue", None)
            .unwrap();

        let pushed = wait_rx.await.expect("agy should receive continuation on same chain");
        assert_eq!(pushed["chain_id"].as_str(), Some(orig_chain.as_str()));
    }

    #[tokio::test]
    async fn delta_cursor_and_anchor_window_dedup_and_stateless_fallback() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("cursor-test", "").unwrap();
        let hermes_draft = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "cursor-hermes".into(),
            display_name: "Hermes".into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::Direct,
            system_prompt: String::new(),
            external_session_id: Some("sess-1".into()),
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&hermes_draft).unwrap();
        let hermes = hub
            .db
            .get_agent_by_handle(&room.id, "cursor-hermes")
            .unwrap()
            .unwrap();
        hub.db
            .update_agent_session(&hermes.id, Some("sess-1"))
            .unwrap();

        // Insert 5 messages with the EXACT SAME millisecond timestamp to test strict rowid ordering!
        let same_ts = now_ms();
        let mut ids = Vec::new();
        for (i, (sender, text)) in [
            ("human", "msg-1-init"),
            ("cursor-hermes", "msg-2-hermes-reply"),
            ("agy", "msg-3-agy-architecture-plan"),
            ("human", "msg-4-followup"),
            ("agy", "msg-5-agy-update"),
        ]
        .iter()
        .enumerate()
        {
            let id = format!("m-{i}");
            ids.push(id.clone());
            hub.db
                .insert_message(&Message {
                    id,
                    room_id: room.id.clone(),
                    chain_id: None,
                    reply_to_id: None,
                    sender_handle: (*sender).into(),
                    msg_type: MsgType::Chat,
                    mentions: vec![],
                    summary_text: (*text).into(),
                    detail: None,
                    is_resolved: false,
                    created_at: same_ts,
                })
                .unwrap();
        }
        // Advance cursor-hermes's cursor to msg-2 (rowid of m-1)
        let seq_m1 = hub.db.get_message_seq(&ids[1]).unwrap().unwrap();
        hub.db.advance_agent_seen_seq(&hermes.id, seq_m1).unwrap();
        // Verify monotonic guard: advancing to smaller seq must NOT regress!
        hub.db.advance_agent_seen_seq(&hermes.id, 1).unwrap();
        let fresh_hermes = hub
            .db
            .get_agent_by_handle(&room.id, "cursor-hermes")
            .unwrap()
            .unwrap();
        assert_eq!(fresh_hermes.last_seen_seq, seq_m1);

        // Stateful delta must contain ONLY m-2, m-3, m-4 (NOT m-0 or m-1!)
        let (delta_prompt, _) =
            hub.build_agent_context_prompt(&room, &fresh_hermes, None, None, "now continue");
        assert!(!delta_prompt.contains("msg-1-init"));
        assert!(!delta_prompt.contains("msg-2-hermes-reply"));
        assert!(delta_prompt.contains("msg-3-agy-architecture-plan"));
        assert!(delta_prompt.contains("msg-5-agy-update"));

        // Anchor window quoting m-2 must include m-2 as anchor and NOT duplicate m-2 in delta!
        let (quoted_prompt, _) = hub.build_agent_context_prompt(
            &room,
            &fresh_hermes,
            None,
            Some(&ids[2]),
            "review this quoted message",
        );
        assert!(quoted_prompt.contains("用户重点引用的目标消息"));
        assert_eq!(
            quoted_prompt.matches("msg-3-agy-architecture-plan").count(),
            1,
            "quoted anchor must not be duplicated in unread delta"
        );
    }

    #[tokio::test]
    async fn auto_steer_requires_single_live_cancel_handle() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("autosteer-test", "").unwrap();
        let a1 = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "worker1".into(),
            display_name: "W1".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::Direct,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Working, // stale Working in DB, NO live cancel handle!
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&a1).unwrap();
        hub.db
            .update_agent_status(&a1.id, AgentStatus::Working)
            .unwrap();

        // Register 2 concurrent live cancel handles -> auto-steer must NOT kill either!
        let (tx1, rx1) = watch::channel(false);
        let (tx2, rx2) = watch::channel(false);
        hub.cancels.lock().unwrap().insert(
            format!("{}:worker1", room.id),
            ActiveRunHandle {
                run_id: "r1".into(),
                cancel_tx: tx1,
                steered: Arc::new(AtomicBool::new(false)),
            },
        );
        hub.cancels.lock().unwrap().insert(
            format!("{}:worker2", room.id),
            ActiveRunHandle {
                run_id: "r2".into(),
                cancel_tx: tx2,
                steered: Arc::new(AtomicBool::new(false)),
            },
        );
        let _ = hub.post_human_message(&room.id, "hello without mention", None);
        assert!(!*rx1.borrow(), "must not auto-steer when 2 runs are active");
        assert!(!*rx2.borrow(), "must not auto-steer when 2 runs are active");
    }

    #[tokio::test]
    async fn board_listen_replaces_zombie_waiter_and_resets_stuck_working_status() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("listen-lww-test", "").unwrap();
        let agy = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "agy".into(),
            display_name: "AGY".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Working,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&agy).unwrap();
        hub.db
            .update_agent_status(&agy.id, AgentStatus::Working)
            .unwrap();

        // Simulate a stale/zombie waiter sitting in listen_waiters
        let (zombie_tx, mut zombie_rx) = oneshot::channel();
        hub.listen_waiters
            .lock()
            .unwrap()
            .insert("agy".into(), vec![zombie_tx]);

        // Start a fresh board_listen -> must supersede zombie & reset DB Working -> Idle
        let hub_clone = Arc::clone(&hub);
        let listen_task = tokio::spawn(async move {
            hub_clone
                .dispatch_mcp_tool(
                    "board_listen",
                    json!({ "handle": "agy", "timeout_sec": 15 }),
                    false,
                )
                .await
                .unwrap()
        });

        tokio::time::sleep(std::time::Duration::from_millis(60)).await;
        // Zombie must have been dropped (superseded)
        assert!(zombie_rx.try_recv().is_err());
        // DB status must now be Idle (not stuck Working!)
        let cur = hub.db.get_agent_by_handle(&room.id, "agy").unwrap().unwrap();
        assert_eq!(cur.status, AgentStatus::Idle);

        // Sending a notification must wake the FRESH listener, not the zombie
        assert!(hub.notify_mcp_agent("agy", json!({ "event": "mention", "prompt": "hi fresh" })));
        let received = listen_task.await.unwrap();
        assert_eq!(received["prompt"], "hi fresh");
    }

    #[tokio::test]
    async fn clear_room_purges_inbox_and_board_post_survives_deleted_chain() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("clear-fk-test", "").unwrap();
        let agy = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "agy".into(),
            display_name: "AGY".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Working,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&agy).unwrap();
        hub.db
            .update_agent_status(&agy.id, AgentStatus::Working)
            .unwrap();

        let msg = hub.post_human_message(&room.id, "@agy check this", None).unwrap();
        let deleted_chain_id = msg.chain_id.unwrap();
        assert!(!hub.mcp_inbox.lock().unwrap().get("agy").unwrap().is_empty());

        hub.clear_room_messages(&room.id).unwrap();
        // Inbox for this room must be purged & stuck Working reset to Idle
        assert!(hub
            .mcp_inbox
            .lock()
            .unwrap()
            .get("agy")
            .map(|q| q.is_empty())
            .unwrap_or(true));
        let cur = hub.db.get_agent_by_handle(&room.id, "agy").unwrap().unwrap();
        assert_eq!(cur.status, AgentStatus::Idle);

        // Calling board_post with the now-deleted chain_id must NOT fail with SQLite FK 787!
        let posted = hub
            .dispatch_mcp_tool(
                "board_post",
                json!({
                    "room_id": room.id,
                    "chain_id": deleted_chain_id,
                    "sender": "agy",
                    "content": "post after clear works"
                }),
                false,
            )
            .await
            .unwrap();
        assert_eq!(posted["ok"], true);
    }

    #[test]
    fn switching_write_mode_clears_external_session_and_seen_seq() {
        let db = Db::open_in_memory().unwrap();
        let hub = AgoraHub::new(Arc::new(db));
        let room = hub.create_room_with_defaults("mode-reset-test", "").unwrap();
        let hermes = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "test-cli".into(),
            display_name: "Test CLI".into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::Worktree,
            system_prompt: String::new(),
            external_session_id: Some("old-wt-session".into()),
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&hermes).unwrap();
        hub.db.advance_agent_seen_seq(&hermes.id, 42).unwrap();

        hub.db
            .update_agent_write_mode(&hermes.id, WriteMode::Direct)
            .unwrap();
        let updated = hub
            .db
            .get_agent_by_handle(&room.id, "test-cli")
            .unwrap()
            .unwrap();
        assert_eq!(updated.write_mode, WriteMode::Direct);
        assert_eq!(updated.external_session_id, None);
        assert_eq!(updated.last_seen_seq, 0);
    }

    #[tokio::test]
    async fn extend_2_resumes_blocked_handoff_on_same_chain_and_remote_decision_clears_sink() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("extend-handoff", "").unwrap();
        // Ensure max_auto_hops == 0 so first handoff hits limit immediately
        hub.db
            .update_room_settings(&room.id, CollabMode::Peer, None, 0, true, &[])
            .unwrap();

        let agy = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "agy".into(),
            display_name: "AGY".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        let peer = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "peer-mcp".into(),
            display_name: "Peer MCP".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&agy).unwrap();
        hub.db.upsert_agent(&peer).unwrap();

        let root = hub.post_human_message(&room.id, "@agy start", None).unwrap();
        let chain_id = root.chain_id.clone().unwrap();
        hub.maybe_auto_handoff(
            &room.id,
            &chain_id,
            "agy",
            "please implement",
            &["peer-mcp".to_string()],
            None,
        );

        let msgs = hub.db.list_messages(&room.id, 20, None).unwrap();
        let card = msgs
            .iter()
            .find(|m| m.msg_type == MsgType::DecisionCard)
            .expect("hop limit decision card should exist");
        assert_eq!(
            card.detail.as_ref().unwrap()["pending_handoff"]["targets"],
            json!(["peer-mcp"])
        );

        hub.resolve_decision_card(&room.id, &card.id, "extend_2", None)
            .unwrap();
        let updated_room = hub.db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(updated_room.max_auto_hops, 2);
        // `peer-mcp` is offline-queued (Idle / 待唤醒), so room truthfully settles to Idle until picked up.
        assert_eq!(updated_room.status, RoomStatus::Idle);
        assert_eq!(
            hub.agent_chains
                .lock()
                .unwrap()
                .get(&format!("{}:peer-mcp", room.id))
                .map(String::as_str),
            Some(chain_id.as_str())
        );
        let picked = hub
            .dispatch_mcp_tool(
                "board_listen",
                json!({ "handle": "peer-mcp", "timeout_sec": 15 }),
                false,
            )
            .await
            .unwrap();
        assert!(picked["prompt"].as_str().unwrap().contains("please implement"));
        let active_room = hub.db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(active_room.status, RoomStatus::Running);
    }

    #[tokio::test]
    async fn reconcile_room_status_and_uppercase_mcp_sender_work() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("reconcile-test", "").unwrap();
        let cursor = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "cursor".into(),
            display_name: "Cursor".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Working,
            last_seen_seq: 0,
            fallback_models: None,
        };
        let coder = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "coder".into(),
            display_name: "Coder".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Working,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&cursor).unwrap();
        hub.db.upsert_agent(&coder).unwrap();
        hub.db.update_agent_status(&cursor.id, AgentStatus::Working).unwrap();
        hub.db.update_agent_status(&coder.id, AgentStatus::Working).unwrap();
        hub.db.update_room_status(&room.id, RoomStatus::Running).unwrap();

        // Cursor finishes first with uppercase sender -> coder is still Working -> room stays Running!
        let post_res = hub
            .dispatch_mcp_tool(
                "board_post",
                json!({
                    "room_id": room.id,
                    "sender": " Cursor ",
                    "content": "cursor part done"
                }),
                false,
            )
            .await
            .unwrap();
        assert_eq!(post_res["ok"], true);
        let cursor_after = hub.db.get_agent_by_handle(&room.id, "cursor").unwrap().unwrap();
        assert_eq!(cursor_after.status, AgentStatus::Idle);
        let room_mid = hub.db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(room_mid.status, RoomStatus::Running);

        // Coder proposes a plan with no prior chain -> creates valid TurnChain, sets WaitingApproval
        let plan_res = hub
            .dispatch_mcp_tool(
                "board_propose_plan",
                json!({
                    "room_id": room.id,
                    "sender": "CODER",
                    "summary": "plan",
                    "tasks": []
                }),
                false,
            )
            .await
            .unwrap();
        assert_eq!(plan_res["ok"], true);
        let room_after = hub.db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(room_after.status, RoomStatus::WaitingApproval);
    }

    #[tokio::test]
    async fn remote_mcp_blocks_local_only_rooms_usage_and_listen() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let locked = hub.create_room_with_defaults("Locked", "").unwrap();
        hub.db.set_room_local_only(&locked.id, true).unwrap();
        let open = hub.create_room_with_defaults("Open", "").unwrap();

        let reg = hub
            .dispatch_mcp_tool("board_register", json!({ "handle": "remote-ide" }), true)
            .await
            .unwrap();
        let ids: Vec<&str> = reg["rooms"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|r| r["id"].as_str())
            .collect();
        assert!(ids.contains(&open.id.as_str()));
        assert!(!ids.contains(&locked.id.as_str()));
        assert!(hub
            .dispatch_mcp_tool("board_listen", json!({ "handle": "remote-ide" }), true)
            .await
            .is_err());
        assert!(hub
            .dispatch_mcp_tool("hermes_usage", json!({}), true)
            .await
            .is_err());
    }

    #[test]
    fn cli_generic_keeps_rolling_summary_and_unread_returns_latest_25() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("b13-context", "").unwrap();
        hub.db
            .update_room_summary(&room.id, "- @agy: 确定采用 SQLite 存储")
            .unwrap();

        let generic = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "aider".into(),
            display_name: "Aider".into(),
            adapter_type: adapter::CLI_GENERIC.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: Some("sess-no-resume".into()),
            adapter_config: json!({ "preset": "aider" }),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 10,
            fallback_models: None,
        };
        hub.db.upsert_agent(&generic).unwrap();
        hub.db.advance_agent_seen_seq(&generic.id, 10).unwrap();

        let refreshed_room = hub.db.get_room(&room.id).unwrap().unwrap();
        let refreshed_agent = hub.db.get_agent_by_handle(&room.id, "aider").unwrap().unwrap();
        let (ctx, _) = hub.build_agent_context_prompt(&refreshed_room, &refreshed_agent, None, None, "继续");
        assert!(
            ctx.contains("确定采用 SQLite 存储"),
            "cli_generic without --resume must still receive rolling summary"
        );

        // Insert 30 messages and verify list_messages_after_seq returns the latest 25 in ascending order
        let cid = new_id();
        hub.db
            .create_chain(&TurnChain {
                id: cid.clone(),
                room_id: room.id.clone(),
                root_message_id: "root".into(),
                auto_hops: 0,
                status: ChainStatus::Active,
                pending_plan: None,
                created_at: now_ms(),
            })
            .unwrap();
        for idx in 1..=30 {
            hub.db
                .insert_message(&Message {
                    id: format!("m-{idx:02}"),
                    room_id: room.id.clone(),
                    chain_id: Some(cid.clone()),
                    reply_to_id: None,
                    sender_handle: "human".into(),
                    msg_type: MsgType::Chat,
                    mentions: vec![],
                    summary_text: format!("msg #{idx}"),
                    detail: None,
                    is_resolved: false,
                    created_at: now_ms() + idx as i64,
                })
                .unwrap();
        }
        let latest_25 = hub.db.list_messages_after_seq(&room.id, 0, 25).unwrap();
        assert_eq!(latest_25.len(), 25);
        assert_eq!(latest_25.first().unwrap().1.summary_text, "msg #6");
        assert_eq!(latest_25.last().unwrap().1.summary_text, "msg #30");
    }

    #[tokio::test]
    async fn option2_queueing_mixed_busy_idle_and_per_agent_stop_work() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("queue-opt2-test", "").unwrap();

        let make_cli = |handle: &str, sid: Option<&str>| Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: handle.into(),
            display_name: handle.into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: sid.map(|s| s.into()),
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        let w1 = make_cli("busy-one", Some("sess-paused-1"));
        let w2 = make_cli("busy-two", Some("sess-2"));
        let idle_mcp = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "new-ide".into(),
            display_name: "New IDE".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        hub.db.upsert_agent(&w1).unwrap();
        hub.db.upsert_agent(&w2).unwrap();
        hub.db.upsert_agent(&idle_mcp).unwrap();

        // Mark both CLI agents actively running
        let (tx1, rx1) = watch::channel(false);
        let (tx2, rx2) = watch::channel(false);
        hub.db.update_agent_status(&w1.id, AgentStatus::Working).unwrap();
        hub.db.update_agent_status(&w2.id, AgentStatus::Working).unwrap();
        hub.db.update_room_status(&room.id, RoomStatus::Running).unwrap();
        hub.cancels.lock().unwrap().insert(
            format!("{}:busy-one", room.id),
            ActiveRunHandle {
                run_id: "run-1".into(),
                cancel_tx: tx1,
                steered: Arc::new(AtomicBool::new(false)),
            },
        );
        hub.cancels.lock().unwrap().insert(
            format!("{}:busy-two", room.id),
            ActiveRunHandle {
                run_id: "run-2".into(),
                cancel_tx: tx2,
                steered: Arc::new(AtomicBool::new(false)),
            },
        );

        // 1) Pure-busy follow-up with quote: must NOT kill either agent and must NOT prematurely insert DB bubble!
        let before_msgs = hub.db.list_messages(&room.id, 50, None).unwrap().len();
        let queued_res = hub
            .post_human_message_with_reply(
                &room.id,
                "那你核对下",
                None,
                Some("quoted-anchor-id".into()),
            )
            .unwrap();
        assert_eq!(queued_res.detail.as_ref().unwrap()["queued"], true);
        assert!(!*rx1.borrow(), "Option 2 must NEVER kill busy-one on follow-up");
        assert!(!*rx2.borrow(), "Option 2 must NEVER kill busy-two on follow-up");
        assert_eq!(
            hub.db.list_messages(&room.id, 50, None).unwrap().len(),
            before_msgs,
            "Pure-busy follow-up must stay out of DB until first agent finishes (prevents timeline inversion)"
        );
        let qlist = hub.list_queued_messages(&room.id);
        assert_eq!(qlist.len(), 1);
        assert_eq!(qlist[0].reply_to_id.as_deref(), Some("quoted-anchor-id"));
        assert_eq!(qlist[0].target_handles.len(), 2);

        // Cancel queued message cleanly
        assert!(hub.cancel_queued_message(&room.id, &qlist[0].id));
        assert!(hub.list_queued_messages(&room.id).is_empty());

        // Verify MAX_QUEUED_PER_AGENT (3) cap rejects a 4th queued message cleanly
        for i in 1..=MAX_QUEUED_PER_AGENT {
            let res = hub
                .post_human_message(&room.id, &format!("排队消息 {i}"), None)
                .unwrap();
            assert_eq!(res.detail.as_ref().unwrap()["queued"], true);
        }
        let overflow = hub.post_human_message(&room.id, "第4条超限", None);
        assert!(overflow.is_err(), "4th queued follow-up must be rejected by MAX_QUEUED_PER_AGENT=3");
        for q in hub.list_queued_messages(&room.id) {
            assert!(hub.cancel_queued_message(&room.id, &q.id));
        }
        assert!(hub.list_queued_messages(&room.id).is_empty());

        // 2) Mixed busy + idle (`@busy-one @new-ide`): commits ONE human message immediately,
        //    does NOT kill busy-one, queues busy-one sharing posted_msg_id!
        let mixed = hub
            .post_human_message(&room.id, "@busy-one @new-ide 混合并发测试", None)
            .unwrap();
        assert!(!*rx1.borrow(), "Mixed busy+idle must NEVER kill busy-one");
        assert_eq!(hub.list_queued_messages(&room.id).len(), 1);
        assert!(hub.db.get_message_by_id(&mixed.id).unwrap().is_some());

        // 3) Per-agent stop_agent("busy-one"): cancels ONLY busy-one, clears its Hermes paused session
        //    & queue, while busy-two stays untouched and room remains Running!
        assert!(hub.stop_agent(&room.id, "busy-one").unwrap());
        assert!(*rx1.borrow(), "stop_agent must cancel busy-one");
        assert!(!*rx2.borrow(), "stop_agent must NOT cancel busy-two");
        assert!(
            !hub.is_cli_agent_busy(&room.id, "busy-one"),
            "stop_agent must synchronously release cancel_key so an immediate new message starts fresh"
        );
        assert!(hub.is_cli_agent_busy(&room.id, "busy-two"));
        let w1_after = hub.db.get_agent_by_handle(&room.id, "busy-one").unwrap().unwrap();
        assert!(w1_after.external_session_id.is_none(), "Hermes paused session must be cleared on stop");
        assert!(hub.list_queued_messages(&room.id).is_empty(), "busy-one queue must be cleared on stop");
        let room_after = hub.db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(room_after.status, RoomStatus::Running, "room must stay Running while busy-two is active");
    }

    #[tokio::test]
    async fn concurrent_delivered_seq_and_cold_start_config_and_history_file_work() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = hub.create_room_with_defaults("cursor-cold-test", "").unwrap();
        hub.db
            .update_room_context(
                &room.id,
                "严禁修改数据库旧字段",
                "- [需求] @human: 排查内存泄漏",
                4,
                None,
            )
            .unwrap();

        let cid = new_id();
        hub.db
            .create_chain(&TurnChain {
                id: cid.clone(),
                room_id: room.id.clone(),
                root_message_id: "r0".into(),
                auto_hops: 0,
                status: ChainStatus::Active,
                pending_plan: None,
                created_at: now_ms(),
            })
            .unwrap();

        let insert_msg = |id: &str, sender: &str, text: &str| {
            let m = Message {
                id: id.into(),
                room_id: room.id.clone(),
                chain_id: Some(cid.clone()),
                reply_to_id: None,
                sender_handle: sender.into(),
                msg_type: MsgType::Chat,
                mentions: vec![],
                summary_text: text.into(),
                detail: None,
                is_resolved: false,
                created_at: now_ms(),
            };
            hub.db.insert_message(&m).unwrap();
            hub.append_room_history(&room.id, &m);
            hub.db.get_message_seq(id).unwrap().unwrap()
        };

        // Simulate fast peer A vs slow peer B concurrency:
        // seq_q1 -> A replies (seq_a1) -> user followup (seq_u2) -> A replies (seq_a2) -> B finishes Turn 1 (seq_b1)
        let seq_q1 = insert_msg("q1", "human", "问题1：分析系统并发");
        let _sys_noise = insert_msg("sys1", "system", "[异常] 模拟报错噪音");
        let _seq_a1 = insert_msg("a1", "fast-a", "A第1轮结论：发现锁竞态");
        let _seq_u2 = insert_msg("u2", "human", "那你核对下");
        let _seq_a2 = insert_msg("a2", "fast-a", "A第2轮结论：已定位第42行");
        let seq_b1 = insert_msg("b1", "slow-b", "B第1轮慢回复");

        let slow_b = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "slow-b".into(),
            display_name: "Slow B".into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: Some("sess-b".into()),
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            // B committed `delivered_seq = seq_q1` (NOT `seq_b1`)!
            last_seen_seq: seq_q1,
            fallback_models: None,
        };
        hub.db.upsert_agent(&slow_b).unwrap();
        hub.db.update_agent_session(&slow_b.id, Some("sess-b")).unwrap();
        hub.db.advance_agent_seen_seq(&slow_b.id, seq_q1).unwrap();

        let refreshed_room = hub.db.get_room(&room.id).unwrap().unwrap();
        let refreshed_b = hub.db.get_agent_by_handle(&room.id, "slow-b").unwrap().unwrap();

        // Turn 2 for slow-b triggered by `u2`: must see A's Turn 1 & Turn 2, exclude self (`b1`) & trigger (`u2`),
        // and advance delivered_seq cleanly to `seq_b1`!
        let (ctx_b, deliv_b, stats_b) = hub.build_agent_context_with_stats(
            &refreshed_room,
            &refreshed_b,
            Some("u2"),
            None,
            "那你核对下",
        );
        assert_eq!(stats_b.mode, "热游标");
        assert!(ctx_b.contains("A第1轮结论"), "slow agent must see fast peer Turn 1");
        assert!(ctx_b.contains("A第2轮结论"), "slow agent must see fast peer Turn 2");
        assert!(!ctx_b.contains("B第1轮慢回复"), "slow agent must NOT re-read its own reply");
        assert!(!ctx_b.contains("模拟报错噪音"), "system noise must be filtered");
        assert!(ctx_b.contains("严禁修改数据库旧字段"), "pinned_context must be included");
        assert_eq!(deliv_b, seq_b1, "delivered_seq must advance cleanly to latest inspected seq");

        // Now test a brand-new local agent joining mid-conversation (cold start, limit=4):
        let local_new = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "new-local".into(),
            display_name: "New Local".into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        let (ctx_new, _, stats_new) = hub.build_agent_context_with_stats(
            &refreshed_room,
            &local_new,
            None,
            None,
            "帮我复查一下",
        );
        assert_eq!(stats_new.mode, "冷启动");
        assert_eq!(stats_new.history_count, 4, "cold-start must honor room.cold_start_context_limit=4");
        assert!(stats_new.history_file_hint, "local cold-start agent must receive chat_history.md hint");
        assert!(ctx_new.contains("chat_history.md"));
        assert!(ctx_new.contains("严禁修改数据库旧字段"));
        assert!(!ctx_new.contains("模拟报错噪音"));

        // Remote cold-start agent must NOT receive local chat_history.md path!
        let mut remote_new = local_new.clone();
        remote_new.handle = "new-remote".into();
        remote_new.adapter_config = json!({ "node_id": "remote-mac" });
        let (ctx_remote, _, stats_remote) = hub.build_agent_context_with_stats(
            &refreshed_room,
            &remote_new,
            None,
            None,
            "远端复查",
        );
        assert!(!stats_remote.history_file_hint);
        assert!(!ctx_remote.contains("chat_history.md"));

        // Warm agent offline for >= 25 messages must ALSO receive rolling_summary + chat_history.md hint!
        for i in 1..=26 {
            insert_msg(&format!("overflow-{i}"), "human", &format!("离线期间第 {i} 条讨论"));
        }
        let refreshed_room2 = hub.db.get_room(&room.id).unwrap().unwrap();
        let (ctx_overflow, _, stats_overflow) = hub.build_agent_context_with_stats(
            &refreshed_room2,
            &refreshed_b,
            None,
            None,
            "刚上线回来",
        );
        assert_eq!(stats_overflow.mode, "热游标");
        assert!(stats_overflow.history_file_hint, "warm agent missing >=25 msgs must get chat_history.md hint");
        assert!(ctx_overflow.contains("chat_history.md"));
        assert!(ctx_overflow.contains("排查内存泄漏"));

        // Clearing room messages must remove chat_history.md so no old transcript leaks
        assert!(AgoraHub::room_history_file(&room.id).is_file());
        hub.clear_room_messages(&room.id).unwrap();
        assert!(!AgoraHub::room_history_file(&room.id).is_file());
    }

    #[tokio::test]
    async fn persisted_queue_survives_shutdown_restores_and_flushes_while_explicit_stop_clears() {
        let db_path = std::env::temp_dir().join(format!("agora-queue-persist-{}.db", new_id()));
        let db1 = Arc::new(Db::open(&db_path).unwrap());
        let hub1 = AgoraHub::new(Arc::clone(&db1));

        let room = hub1.create_room_with_defaults("persist-test", "").unwrap();
        let hermes = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "hermes".into(),
            display_name: "Hermes".into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::Direct,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({ "bin_path": "nonexistent-hermes-test-bin" }),
            capabilities: json!({}),
            status: AgentStatus::Working,
            last_seen_seq: 0,
            fallback_models: None,
        };
        db1.upsert_agent(&hermes).unwrap();

        // Simulate active busy run for @hermes
        let (tx, _rx) = watch::channel(false);
        hub1.cancels.lock().unwrap().insert(
            format!("{}:hermes", room.id),
            ActiveRunHandle {
                run_id: new_id(),
                cancel_tx: tx,
                steered: Arc::new(AtomicBool::new(false)),
            },
        );
        assert_eq!(hub1.count_active_runs(), 1);

        // User sends follow-up while busy -> queued + persisted in SQLite
        let queued = hub1
            .post_human_message_with_reply(&room.id, "重启后千万别丢这条", None, None)
            .unwrap();
        assert_eq!(hub1.count_all_queued_messages(), 1);
        assert_eq!(db1.list_all_queued_turns().unwrap().len(), 1);

        // 1. App exit calls shutdown_all_rooms(): kills active runs, resets Idle, PRESERVES DB queue!
        let stopped = hub1.shutdown_all_rooms();
        assert_eq!(stopped, 1);
        assert_eq!(hub1.count_active_runs(), 0);
        assert_eq!(
            db1.list_all_queued_turns().unwrap().len(),
            1,
            "app-exit shutdown must NOT wipe persisted queued_turns"
        );
        drop(hub1);
        drop(db1);

        // 2. Restart: new AgoraHub restores persisted queue into memory
        let db2 = Arc::new(Db::open(&db_path).unwrap());
        let hub2 = AgoraHub::new(Arc::clone(&db2));
        assert_eq!(hub2.count_all_queued_messages(), 1);
        let restored = hub2.list_queued_messages(&room.id);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, queued.id);
        assert_eq!(restored[0].text, "重启后千万别丢这条");

        // 3. Flush restored idle queue item -> commits ONE human bubble and removes DB row
        let flushed = hub2.flush_queued_message(&room.id, &queued.id);
        assert_eq!(flushed, 1);
        assert_eq!(hub2.count_all_queued_messages(), 0);
        assert_eq!(db2.list_all_queued_turns().unwrap().len(), 0);
        let msgs = db2.list_messages(&room.id, 20, None).unwrap();
        assert_eq!(
            msgs.iter()
                .filter(|m| m.sender_handle == SENDER_HUMAN && m.summary_text == "重启后千万别丢这条")
                .count(),
            1,
            "flushing restored queue must commit exactly one human bubble"
        );

        // 4. Explicit stop_room() MUST clear persisted queued_turns (unlike shutdown_all_rooms)
        let (tx2, _rx2) = watch::channel(false);
        hub2.cancels.lock().unwrap().insert(
            format!("{}:hermes", room.id),
            ActiveRunHandle {
                run_id: new_id(),
                cancel_tx: tx2,
                steered: Arc::new(AtomicBool::new(false)),
            },
        );
        let _ = hub2
            .post_human_message_with_reply(&room.id, "点中止应该清理这条", None, None)
            .unwrap();
        assert_eq!(db2.list_all_queued_turns().unwrap().len(), 1);
        let _ = hub2.stop_room(&room.id).unwrap();
        assert_eq!(hub2.count_all_queued_messages(), 0);
        assert_eq!(
            db2.list_all_queued_turns().unwrap().len(),
            0,
            "explicit stop_room must clear persisted queued_turns"
        );

        let _ = hub2.delete_room(&room.id);
        drop(hub2);
        drop(db2);
        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn dual_timeout_format_and_room_budget_persistence_work() {
        let idle_msg = crate::runner::format_timeout_error(
            true,
            300,
            420,
            7,
            Some("[terminal] cargo test"),
            300,
        );
        assert!(idle_msg.contains("连续无响应超时 (300s)"));
        assert!(idle_msg.contains("已执行 7 步"));
        assert!(idle_msg.contains("[terminal] cargo test"));
        assert!(idle_msg.contains("已静默 300s"));

        let hard_msg = crate::runner::format_timeout_error(
            false,
            1800,
            1800,
            42,
            None,
            12,
        );
        assert!(hard_msg.contains("任务总耗时超过上限 (1800s)"));
        assert!(hard_msg.contains("等待模型首个响应"));
        assert!(hard_msg.contains("背景纪要"));

        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let room = hub.create_room_with_defaults("budget-test", "").unwrap();
        assert_eq!(room.run_budget_secs, DEFAULT_RUN_BUDGET_SECS);

        // Update budget to 3600s (60 min) and verify persistence + clamping
        db.update_room_context(&room.id, "pin", "sum", 12, Some(3600))
            .unwrap();
        let reloaded = db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(reloaded.run_budget_secs, 3600);
        assert_eq!(reloaded.cold_start_context_limit, 12);

        db.update_room_context(&room.id, "pin", "sum", 12, Some(99_999))
            .unwrap();
        assert_eq!(db.get_room(&room.id).unwrap().unwrap().run_budget_secs, 7200);

        db.update_room_context(&room.id, "pin", "sum", 12, Some(10))
            .unwrap();
        assert_eq!(db.get_room(&room.id).unwrap().unwrap().run_budget_secs, 120);
    }

    #[tokio::test]
    async fn mcp_handshake_transitions_offline_to_connected_and_emits_update() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let room = hub.create_room_with_defaults("hs-test", "").unwrap();
        db.upsert_agent(&Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "workbuddy".into(),
            display_name: "WorkBuddy".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({ "client": "workbuddy" }),
            capabilities: json!({ "kind": "gui", "mcp_client": true }),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        })
        .unwrap();

        let agents = db.list_agents(&room.id).unwrap();
        assert_eq!(
            hub.mcp_presence_states(&agents).get("workbuddy").map(String::as_str),
            Some("offline")
        );

        let mut rx = hub.events.subscribe();
        let resp = hub
            .handle_mcp_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": "hs-1",
                "method": "agora/handshake",
                "params": { "handle": "WorkBuddy" }
            }))
            .await
            .unwrap();
        assert_eq!(resp["result"]["ok"], true);

        let mut saw_room_update = false;
        while let Ok(ev) = rx.try_recv() {
            if matches!(ev, HubEvent::RoomUpdated { ref room_id } if room_id == &room.id) {
                saw_room_update = true;
            }
        }
        assert!(saw_room_update);
        assert_eq!(
            hub.mcp_presence_states(&agents).get("workbuddy").map(String::as_str),
            Some("connected")
        );
    }

    #[test]
    fn rolling_tail_cross_room_chain_guard_and_queue_posted_update_work() {
        let mut tail = String::new();
        for i in 0..500 {
            crate::runner::append_rolling_tail(&mut tail, &format!("line-{i}-中文测试"), 120);
        }
        assert!(tail.len() <= 128);
        assert!(tail.contains("line-499-中文测试"));
        assert!(!tail.contains("line-0-"));

        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let r1 = hub.create_room_with_defaults("r1", "").unwrap();
        let r2 = hub.create_room_with_defaults("r2", "").unwrap();
        let cid = hub.ensure_valid_chain_id(&r1.id, "m1", None);
        assert_eq!(hub.resolve_valid_chain_id(&r1.id, Some(cid.clone())), Some(cid.clone()));
        assert_eq!(hub.resolve_valid_chain_id(&r2.id, Some(cid.clone())), None);

        db.insert_queued_turn(&QueuedTurnRecord {
            id: "q-shared".into(),
            room_id: r1.id.clone(),
            target_handle: "a1".into(),
            text: "hi".into(),
            image_path: None,
            reply_to_id: None,
            mentions: vec!["a1".into(), "a2".into()],
            prompt_override: None,
            is_handoff: false,
            posted_msg_id: None,
            chain_id: None,
            created_at: 1,
        })
        .unwrap();
        db.insert_queued_turn(&QueuedTurnRecord {
            id: "q-shared".into(),
            room_id: r1.id.clone(),
            target_handle: "a2".into(),
            text: "hi".into(),
            image_path: None,
            reply_to_id: None,
            mentions: vec!["a1".into(), "a2".into()],
            prompt_override: None,
            is_handoff: false,
            posted_msg_id: None,
            chain_id: None,
            created_at: 2,
        })
        .unwrap();
        assert_eq!(db.update_queued_turn_posted("q-shared", "msg-1", &cid).unwrap(), 2);
        let rows = db.list_all_queued_turns().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].target_handle, "a1");
        assert_eq!(rows[1].target_handle, "a2");
        assert_eq!(rows[1].posted_msg_id.as_deref(), Some("msg-1"));
        assert_eq!(rows[1].chain_id.as_deref(), Some(cid.as_str()));

        // clear_room_messages cleans queued_turns too
        db.clear_room_messages(&r1.id).unwrap();
        assert!(db.list_all_queued_turns().unwrap().is_empty());
    }

    #[test]
    fn try_enqueue_if_busy_returns_false_when_agent_becomes_idle() {
        let db = Db::open_in_memory().unwrap();
        let hub = AgoraHub::new(Arc::new(db));
        let room_id = "room-toctou".to_string();
        let shared = Arc::new(SharedQueuedPayload {
            id: "q-idle".into(),
            room_id: room_id.clone(),
            text: "follow-up".into(),
            image_path: None,
            reply_to_id: None,
            mentions: vec!["hermes".into()],
            posted_msg_id: Mutex::new(None),
            chain_id: Mutex::new(None),
            created_at: now_ms(),
        });
        let turn = QueuedTurn {
            shared,
            target_handle: "hermes".into(),
            prompt_override: None,
            is_handoff: false,
        };
        // No active cancel handle -> must return false and NOT leave a stranded queue row
        assert!(!hub.try_enqueue_if_busy(&room_id, turn));
        assert!(hub.list_queued_messages(&room_id).is_empty());
        assert!(hub.db.list_all_queued_turns().unwrap().is_empty());
    }

    #[tokio::test]
    async fn bridge_heartbeat_multi_window_isolation_and_goodbye_reset() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let room = hub.create_room_with_defaults("bridge-test", "").unwrap();
        let agy = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "agy".into(),
            display_name: "AGY".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({ "client": "agy" }),
            capabilities: json!({ "mcp_client": true }),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        db.upsert_agent(&agy).unwrap();

        // Initially offline
        let s0 = hub.mcp_presence_states(&[agy.clone()]);
        assert_eq!(s0.get("agy").map(String::as_str), Some("offline"));

        // Two IDE windows sharing `@agy` send independent heartbeats
        let _ = hub
            .handle_mcp_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "agora/heartbeat",
                "params": { "handle": "agy", "bridge_id": "win-1" }
            }))
            .await;
        let _ = hub
            .handle_mcp_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "agora/heartbeat",
                "params": { "handle": "agy", "bridge_id": "win-2" }
            }))
            .await;
        assert_eq!(
            hub.mcp_presence_states(&[agy.clone()])
                .get("agy")
                .map(String::as_str),
            Some("connected")
        );

        // Mark Working with presence older than legacy 11m but within 30m Bridge working TTL
        db.update_agent_status(&agy.id, AgentStatus::Working).unwrap();
        hub.mcp_presence.lock().unwrap().insert(
            "agy".into(),
            std::time::Instant::now() - std::time::Duration::from_secs(900),
        );
        let agy_working = db.get_agent_by_handle(&room.id, "agy").unwrap().unwrap();
        assert_eq!(
            hub.mcp_presence_states(&[agy_working.clone()])
                .get("agy")
                .map(String::as_str),
            Some("working")
        );

        // Closing window 2 must NOT knock `@agy` offline because window 1 is still alive
        let _ = hub
            .handle_mcp_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "agora/goodbye",
                "params": { "handle": "agy", "bridge_id": "win-2" }
            }))
            .await;
        assert!(hub.has_live_mcp_bridge("agy"));
        assert_eq!(
            hub.mcp_presence_states(&[agy_working.clone()])
                .get("agy")
                .map(String::as_str),
            Some("working")
        );

        // Closing the last window immediately resets Working -> Idle and flips to offline
        let _ = hub
            .handle_mcp_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "agora/goodbye",
                "params": { "handle": "agy", "bridge_id": "win-1" }
            }))
            .await;
        let agy_after = db.get_agent_by_handle(&room.id, "agy").unwrap().unwrap();
        assert_eq!(agy_after.status, AgentStatus::Idle);
        assert_eq!(
            hub.mcp_presence_states(&[agy_after])
                .get("agy")
                .map(String::as_str),
            Some("offline")
        );
    }

    #[tokio::test]
    async fn mcp_cancelled_resets_listener_working_and_inbox_is_visible_and_cancellable() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let room = hub.create_room_with_defaults("cancel-test", "").unwrap();
        let agy = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "agy".into(),
            display_name: "AGY".into(),
            adapter_type: adapter::MCP_CLIENT.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        db.upsert_agent(&agy).unwrap();

        // 1) Heartbeat + active listener -> `listening`
        let _ = hub
            .handle_mcp_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "agora/heartbeat",
                "params": { "handle": "agy", "bridge_id": "b1" }
            }))
            .await;
        let hub_listen = Arc::clone(&hub);
        let listen_task = tokio::spawn(async move {
            hub_listen
                .handle_mcp_jsonrpc(json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": { "name": "board_listen", "arguments": { "handle": "agy", "timeout_sec": 60 } }
                }))
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            hub.mcp_presence_states(&[agy.clone()])
                .get("agy")
                .map(String::as_str),
            Some("listening")
        );

        // 2) `agora/cancelled` drops active waiter immediately -> flips back to `connected`
        let _ = hub
            .handle_mcp_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "agora/cancelled",
                "params": { "handle": "agy", "bridge_id": "b1" }
            }))
            .await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), listen_task)
            .await
            .expect("board_listen must wake up immediately on agora/cancelled");
        assert_eq!(
            hub.mcp_presence_states(&[agy.clone()])
                .get("agy")
                .map(String::as_str),
            Some("connected")
        );

        // 3) While `Working`, new message enters `mcp_inbox` and is visible + cancellable
        db.update_agent_status(&agy.id, AgentStatus::Working).unwrap();
        hub.touch_mcp_presence("agy");
        let _ = hub.post_human_message(&room.id, "@agy second message", None).unwrap();
        let queued = hub.list_queued_messages(&room.id);
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].target_handles, vec!["agy".to_string()]);
        assert!(hub.cancel_queued_message(&room.id, &queued[0].id));
        assert!(hub.list_queued_messages(&room.id).is_empty());

        // 4) `agora/cancelled` while `Working` resets DB status -> Idle and presence -> `connected`
        let _ = hub
            .handle_mcp_jsonrpc(json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "agora/cancelled",
                "params": { "handle": "agy", "bridge_id": "b1" }
            }))
            .await;
        let agy_after = db.get_agent_by_handle(&room.id, "agy").unwrap().unwrap();
        assert_eq!(agy_after.status, AgentStatus::Idle);
        assert_eq!(
            hub.mcp_presence_states(&[agy_after])
                .get("agy")
                .map(String::as_str),
            Some("connected")
        );
    }

    #[tokio::test]
    async fn roundtable_default_dispatches_all_runnable_online_agents_and_respects_toggle() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let room = hub.create_room_with_defaults("roundtable-test", "").unwrap();
        // Remove any locally auto-detected CLI agents so the test is deterministic
        for existing in db.list_agents(&room.id).unwrap() {
            db.delete_agent(&existing.id).unwrap();
        }
        assert!(room.roundtable_all, "new rooms must default to roundtable_all = true");

        for h in ["agy", "cursor", "workbuddy"] {
            db.upsert_agent(&Agent {
                id: new_id(),
                room_id: room.id.clone(),
                handle: h.into(),
                display_name: h.to_uppercase(),
                adapter_type: adapter::MCP_CLIENT.into(),
                model: None,
                reasoning: None,
                write_mode: WriteMode::ReadOnly,
                system_prompt: String::new(),
                external_session_id: None,
                adapter_config: json!({}),
                capabilities: json!({}),
                status: AgentStatus::Idle,
                last_seen_seq: 0,
                fallback_models: None,
            })
            .unwrap();
        }

        // Only `agy` and `cursor` are actively listening; `workbuddy` is offline
        let (tx_agy, mut rx_agy) = tokio::sync::oneshot::channel();
        let (tx_cur, mut rx_cur) = tokio::sync::oneshot::channel();
        {
            let mut waiters = hub.listen_waiters.lock().unwrap();
            waiters.insert("agy".into(), vec![tx_agy]);
            waiters.insert("cursor".into(), vec![tx_cur]);
        }

        // 1) Human sends message WITHOUT @mention -> both online agents receive it with roundtable hint
        let _ = hub.post_human_message(&room.id, "我们来讨论架构方案", None).unwrap();
        let p_agy = rx_agy.try_recv().expect("agy must receive roundtable broadcast");
        let p_cur = rx_cur.try_recv().expect("cursor must receive roundtable broadcast");
        assert!(
            p_agy["prompt"].as_str().unwrap_or("").contains("圆桌第 1 轮"),
            "multi-agent roundtable prompt should include Wave 1 independent-stance hint"
        );
        assert!(p_cur["prompt"].as_str().unwrap_or("").contains("我们来讨论架构方案"));
        // Offline `workbuddy` must NOT be queued or spammed
        assert!(
            hub.mcp_inbox
                .lock()
                .unwrap()
                .get("workbuddy")
                .map(|q| q.is_empty())
                .unwrap_or(true),
            "offline GUI agent must not receive default roundtable broadcast"
        );

        // 2) Switch to single-partner mode (`roundtable_all = false`) -> only 1 agent receives it
        db.set_room_roundtable_all(&room.id, false).unwrap();
        let _ = hub.stop_room(&room.id).unwrap();
        let (tx_agy2, mut rx_agy2) = tokio::sync::oneshot::channel();
        let (tx_cur2, mut rx_cur2) = tokio::sync::oneshot::channel();
        {
            let mut waiters = hub.listen_waiters.lock().unwrap();
            waiters.insert("agy".into(), vec![tx_agy2]);
            waiters.insert("cursor".into(), vec![tx_cur2]);
        }
        let _ = hub.post_human_message(&room.id, "单人续聊问题", None).unwrap();
        let got_agy = rx_agy2.try_recv().is_ok();
        let got_cur = rx_cur2.try_recv().is_ok();
        assert_eq!(
            (got_agy as u8) + (got_cur as u8),
            1,
            "roundtable_all=false must dispatch to exactly 1 partner"
        );
    }

    #[tokio::test]
    async fn recall_preserves_reedit_payload_skips_context_and_delete_removes_message() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let room = hub.create_room_with_defaults("recall-test", "").unwrap();
        for existing in db.list_agents(&room.id).unwrap() {
            db.delete_agent(&existing.id).unwrap();
        }
        let agy = Agent {
            id: new_id(),
            room_id: room.id.clone(),
            handle: "agy".into(),
            display_name: "AGY".into(),
            adapter_type: adapter::CLI_HERMES.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: Some("warm-1".into()),
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        };
        db.upsert_agent(&agy).unwrap();

        let m = Message {
            id: new_id(),
            room_id: room.id.clone(),
            chain_id: None,
            reply_to_id: None,
            sender_handle: SENDER_HUMAN.into(),
            msg_type: MsgType::Chat,
            mentions: Vec::new(),
            summary_text: "发错的敏感指令".into(),
            detail: Some(json!({ "image_paths": ["/tmp/a.png"] })),
            is_resolved: false,
            created_at: now_ms(),
        };
        db.insert_message(&m).unwrap();

        // Recall human message
        let recalled = hub.recall_message(&room.id, &m.id).unwrap();
        assert_eq!(recalled.msg_type, MsgType::StatusCapsule);
        let d = recalled.detail.as_ref().unwrap();
        assert_eq!(d["recalled"], true);
        assert_eq!(d["recalled_text"], "发错的敏感指令");
        assert_eq!(d["recalled_images"][0], "/tmp/a.png");

        // Recalled message must NOT leak into subsequent agent warm or cold context
        let refreshed = db.get_agent_by_handle(&room.id, "agy").unwrap().unwrap();
        let (ctx, _) = hub.build_agent_context_prompt(&room, &refreshed, None, None, "下一句");
        assert!(!ctx.contains("发错的敏感指令"), "recalled text must be excluded from context");

        // Permanent delete removes row cleanly
        assert!(hub.delete_message(&room.id, &m.id).unwrap());
        assert!(db.get_message_by_id(&m.id).unwrap().is_none());
    }

    #[tokio::test]
    async fn roundtable_wave2_cross_review_and_unlimited_debate_handoff_work() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let room = hub.create_room_with_defaults("debate-test", "").unwrap();
        for existing in db.list_agents(&room.id).unwrap() {
            db.delete_agent(&existing.id).unwrap();
        }
        assert_eq!(room.max_auto_hops, -1, "new rooms must default to unlimited (-1) roundtable hops");

        for h in ["agy", "cursor"] {
            db.upsert_agent(&Agent {
                id: new_id(),
                room_id: room.id.clone(),
                handle: h.into(),
                display_name: h.into(),
                adapter_type: adapter::MCP_CLIENT.into(),
                model: None,
                reasoning: None,
                write_mode: WriteMode::ReadOnly,
                system_prompt: String::new(),
                external_session_id: None,
                adapter_config: json!({}),
                capabilities: json!({}),
                status: AgentStatus::Idle,
                last_seen_seq: 0,
                fallback_models: None,
            })
            .unwrap();
        }

        // Put both MCP agents online & listening for Wave 1
        let (tx_a1, mut rx_a1) = tokio::sync::oneshot::channel();
        let (tx_c1, mut rx_c1) = tokio::sync::oneshot::channel();
        {
            let mut waiters = hub.listen_waiters.lock().unwrap();
            waiters.insert("agy".into(), vec![tx_a1]);
            waiters.insert("cursor".into(), vec![tx_c1]);
        }

        let root = hub
            .post_human_message(&room.id, "讨论一下 /compact 怎么设计", None)
            .unwrap();
        let chain_id = root.chain_id.clone().unwrap();
        let w1_a = rx_a1.try_recv().expect("agy must receive Wave 1");
        let w1_c = rx_c1.try_recv().expect("cursor must receive Wave 1");
        assert!(w1_a["prompt"].as_str().unwrap().contains("圆桌第 1 轮"));
        assert!(w1_c["prompt"].as_str().unwrap().contains("圆桌第 1 轮"));

        // Re-arm cursor listener BEFORE Wave 1 finishes; cursor finishes 1st, agy finishes 2nd ->
        // Wave 2 MUST open with `cursor` (earliest finisher, NOT `agy` who just finished!) and
        // MUST embed `agy`'s full Wave 1 text directly in the Wave 2 prompt!
        let (tx_c2, mut rx_c2) = tokio::sync::oneshot::channel();
        hub.listen_waiters
            .lock()
            .unwrap()
            .insert("cursor".into(), vec![tx_c2]);

        // 1st finisher (`cursor`) posts Wave 1 -> Wave 2 must NOT fire yet!
        let _ = hub
            .dispatch_mcp_tool(
                "board_post",
                json!({ "room_id": room.id, "chain_id": chain_id, "sender": "cursor", "content": "方案 B：直接机械拼接前 5 条" }),
                false,
            )
            .await
            .unwrap();
        assert!(rx_c2.try_recv().is_err(), "Wave 2 must wait until all Wave 1 peers reply");

        // 2nd finisher (`agy`, even though rank #1!) posts Wave 1 -> Wave 2 MUST open with `cursor`
        // (never two consecutive bubbles from `agy`) and embed `agy`'s full Wave 1 reply verbatim!
        let _ = hub
            .dispatch_mcp_tool(
                "board_post",
                json!({ "room_id": room.id, "chain_id": chain_id, "sender": "agy", "content": "方案 A：保留原消息并做 LLM 压缩，但注意会话隔离风险" }),
                false,
            )
            .await
            .unwrap();
        let w2_c = rx_c2
            .try_recv()
            .expect("earliest finisher (`cursor`) must automatically receive Wave 2 cross-review");
        let w2_prompt = w2_c["prompt"].as_str().unwrap();
        assert!(
            w2_prompt.contains("圆桌第 2 轮 · 自动交叉互评"),
            "unexpected Wave 2 prompt: {w2_prompt}"
        );
        assert!(
            w2_prompt.contains("方案 A：保留原消息并做 LLM 压缩，但注意会话隔离风险"),
            "Wave 2 prompt MUST embed peer's actual Wave 1 text (never empty context!): {w2_prompt}"
        );

        // Now agy challenges cursor with @cursor across 6 consecutive rounds under unlimited (-1):
        // must NEVER pause for hop limit!
        for round in 1..=6 {
            let (tx_peer, mut rx_peer) = tokio::sync::oneshot::channel();
            let (sender, target) = if round % 2 == 1 {
                ("agy", "cursor")
            } else {
                ("cursor", "agy")
            };
            hub.listen_waiters
                .lock()
                .unwrap()
                .insert(target.into(), vec![tx_peer]);
            let _ = hub
                .dispatch_mcp_tool(
                    "board_post",
                    json!({
                        "room_id": room.id,
                        "chain_id": chain_id,
                        "sender": sender,
                        "content": format!("第 {round} 轮指出硬伤，请 @{target} 回应")
                    }),
                    false,
                )
                .await
                .unwrap();
            let delivered = rx_peer
                .try_recv()
                .expect("unlimited (-1) roundtable debate must keep routing rebuttals without hitting cap");
            assert!(delivered["prompt"].as_str().unwrap().contains("圆桌互辩原则"));
        }
    }
}


#[cfg(test)]
mod compact_tests {
    use super::*;

    fn make_agent(room_id: &str, handle: &str, adapter_type: &str) -> Agent {
        Agent {
            id: new_id(),
            room_id: room_id.to_string(),
            handle: handle.to_string(),
            display_name: handle.to_string(),
            adapter_type: adapter_type.to_string(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: None,
            adapter_config: json!({}),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 0,
            fallback_models: None,
        }
    }

    fn mk_msg(room_id: &str, sender: &str, text: &str) -> Message {
        Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: None,
            reply_to_id: None,
            sender_handle: sender.to_string(),
            msg_type: MsgType::Chat,
            mentions: vec![],
            summary_text: text.to_string(),
            detail: None,
            is_resolved: false,
            created_at: now_ms(),
        }
    }

    fn fresh_room(hub: &Arc<AgoraHub>, name: &str) -> Room {
        let room = hub.create_room_with_defaults(name, "").unwrap();
        for a in hub.db.list_agents(&room.id).unwrap() {
            hub.db.delete_agent(&a.id).unwrap();
        }
        room
    }

    #[tokio::test]
    async fn compact_invariants_fallback_and_mcp_payload_filter_work() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = fresh_room(&hub, "compact-inv");
        hub.db.update_room_summary(&room.id, "旧自动纪要").unwrap();
        hub.db
            .insert_message(&mk_msg(
                &room.id,
                SENDER_HUMAN,
                "UNIQUE_OLD_ORIGINAL_XYZ 请实现 /compact，涉及 crates/agora-core/src/hub.rs",
            ))
            .unwrap();
        hub.db
            .insert_message(&mk_msg(
                &room.id,
                "hermes-coder",
                "已拍板：采用独立 compact_summary 字段。风险：不要回退旧原文，避免 5x110 截断。待办：补齐单测。",
            ))
            .unwrap();
        let before_count = hub.db.list_messages(&room.id, 100, None).unwrap().len();
        let watermark = hub.db.latest_room_message_seq(&room.id).unwrap();

        let out = hub
            .compact_room(&room.id, Some("聚焦口径"), None)
            .await
            .unwrap();
        assert_eq!(out.mode, "fallback");
        assert_eq!(out.compacted_count, 2);
        assert_eq!(out.compacted_before_seq, watermark);
        assert!(out.summary.chars().count() <= 1500);
        for h in [
            "## 当前目标",
            "## 已拍板结论",
            "## 涉及文件与改动",
            "## 已否决方案与避坑",
            "## 待办与未决问题",
        ] {
            assert!(out.summary.contains(h), "missing {h} in {}", out.summary);
        }
        let r2 = hub.db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(r2.compact_summary, out.summary);
        assert_eq!(r2.compacted_before_seq, watermark);
        assert_eq!(r2.rolling_summary, "");
        let after = hub.db.list_messages(&room.id, 100, None).unwrap();
        assert_eq!(after.len(), before_count + 1);
        let capsule = after.last().unwrap();
        assert_eq!(capsule.msg_type, MsgType::StatusCapsule);
        assert_eq!(capsule.detail.as_ref().unwrap()["kind"], "compact_divider");
        assert!(hub.compacting_rooms.lock().unwrap().is_empty());

        // Post-compaction MCP payload: recent_context filtered past waterline + compact_summary attached.
        hub.db
            .insert_message(&mk_msg(&room.id, SENDER_HUMAN, "AFTER_CUT_NEW_MSG"))
            .unwrap();
        let mcp = make_agent(&room.id, "agy", adapter::MCP_CLIENT);
        hub.db.upsert_agent(&mcp).unwrap();
        let room_now = hub.db.get_room(&room.id).unwrap().unwrap();
        hub.dispatch_to_agent_with_context(&room_now, mcp.clone(), &new_id(), "hi", None, None, None);
        let inbox = hub.mcp_inbox.lock().unwrap();
        let payload = inbox.get("agy").unwrap().last().unwrap().clone();
        assert_eq!(
            payload["compact_summary"],
            serde_json::Value::String(out.summary.clone())
        );
        let recent = payload["recent_context"].as_array().unwrap();
        assert!(recent
            .iter()
            .all(|m| !m["text"].as_str().unwrap_or("").contains("UNIQUE_OLD_ORIGINAL_XYZ")));
        assert!(recent
            .iter()
            .any(|m| m["text"].as_str().unwrap_or("").contains("AFTER_CUT_NEW_MSG")));
    }

    #[tokio::test]
    async fn cold_start_skips_pre_waterline_warm_cursor_never_rescans_and_sessions_reset() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = fresh_room(&hub, "compact-cold");
        hub.db
            .insert_message(&mk_msg(
                &room.id,
                SENDER_HUMAN,
                "旧原文标题
UNIQUE_OLD_RAW_BODY_XYZ 仅原文出现的正文",
            ))
            .unwrap();
        let mut coder = make_agent(&room.id, "hermes-coder", adapter::CLI_HERMES);
        coder.external_session_id = Some("old-sess".into());
        coder.last_seen_seq = 7;
        coder.adapter_config = json!({
            "bin_path": "definitely-missing-agora-binary-xyz",
            "session_source": "tool"
        });
        hub.db.upsert_agent(&coder).unwrap();

        let out = hub.compact_room(&room.id, None, None).await.unwrap();
        let reloaded = hub.db.list_agents(&room.id).unwrap().into_iter().find(|a| a.handle == "hermes-coder").unwrap();
        assert!(reloaded.external_session_id.is_none());
        assert_eq!(reloaded.last_seen_seq, 0);

        hub.db
            .insert_message(&mk_msg(&room.id, SENDER_HUMAN, "AFTER_WATERLINE_MSG"))
            .unwrap();
        let r = hub.db.get_room(&room.id).unwrap().unwrap();
        let cold = make_agent(&room.id, "cold-cli", adapter::CLI_GENERIC);
        let (ctx, _seq, stats) = hub.build_agent_context_with_stats(&r, &cold, None, None, "任务");
        assert!(ctx.contains("会话压缩记忆"));
        assert!(ctx.contains(&out.summary));
        assert!(!ctx.contains("UNIQUE_OLD_RAW_BODY_XYZ"));
        assert!(ctx.contains("AFTER_WATERLINE_MSG"));
        assert!(stats.delivered_seq >= r.compacted_before_seq);

        let mut warm = make_agent(&room.id, "warm-cli", adapter::CLI_HERMES);
        warm.external_session_id = Some("sess-1".into());
        warm.last_seen_seq = 1;
        let (ctx2, seq2, stats2) =
            hub.build_agent_context_with_stats(&r, &warm, None, None, "任务");
        assert_eq!(stats2.mode, "热游标");
        assert!(!ctx2.contains("UNIQUE_OLD_RAW_BODY_XYZ"));
        assert!(seq2 >= r.compacted_before_seq);
    }

    #[tokio::test]
    async fn six_messages_after_compact_do_not_clobber_compact_summary() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = fresh_room(&hub, "compact-rolling");
        hub.db
            .insert_message(&mk_msg(&room.id, SENDER_HUMAN, "需要压缩的需求"))
            .unwrap();
        let out = hub.compact_room(&room.id, None, None).await.unwrap();
        for i in 0..6 {
            let text = format!("后续普通消息 {i}");
            hub.db
                .insert_message(&mk_msg(&room.id, SENDER_HUMAN, &text))
                .unwrap();
            let prev = hub.db.get_room(&room.id).unwrap().unwrap().rolling_summary;
            let next = update_rolling_summary_text(&prev, SENDER_HUMAN, &text);
            hub.db.update_room_summary(&room.id, &next).unwrap();
        }
        let r = hub.db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(r.compact_summary, out.summary);
        assert!(!r.rolling_summary.is_empty());
    }

    #[tokio::test]
    async fn second_compaction_inherits_previous_summary() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = fresh_room(&hub, "compact-twice");
        hub.db
            .insert_message(&mk_msg(
                &room.id,
                SENDER_HUMAN,
                "UNIQUE_OLD_ORIGINAL_XYZ 第一轮目标",
            ))
            .unwrap();
        let out1 = hub.compact_room(&room.id, None, None).await.unwrap();
        hub.db
            .insert_message(&mk_msg(
                &room.id,
                SENDER_HUMAN,
                "第二轮新决策：决定继续推进 src/App.tsx",
            ))
            .unwrap();
        let out2 = hub.compact_room(&room.id, None, None).await.unwrap();
        assert!(out2.summary.contains("继承上轮压缩摘要"));
        assert!(out2.summary.contains("UNIQUE_OLD_ORIGINAL_XYZ"));
        assert!(out2.compacted_before_seq > out1.compacted_before_seq);
    }

    #[tokio::test]
    async fn running_room_and_reentry_are_rejected_without_side_effects() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = fresh_room(&hub, "compact-busy");
        hub.db
            .insert_message(&mk_msg(&room.id, SENDER_HUMAN, "忙碌时的消息"))
            .unwrap();
        let mut coder = make_agent(&room.id, "coder", adapter::CLI_HERMES);
        coder.status = AgentStatus::Working;
        hub.db.upsert_agent(&coder).unwrap();
        let err = hub
            .compact_room(&room.id, None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("正在运行"), "{err}");
        assert_eq!(
            hub.db.get_room(&room.id).unwrap().unwrap().compact_summary,
            ""
        );
        hub.db
            .update_agent_status(&coder.id, AgentStatus::Idle)
            .unwrap();

        hub.compacting_rooms.lock().unwrap().insert(room.id.clone());
        let err2 = hub
            .compact_room(&room.id, None, None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err2.contains("正在压缩中"), "{err2}");
        hub.compacting_rooms.lock().unwrap().remove(&room.id);
        assert_eq!(
            hub.db.get_room(&room.id).unwrap().unwrap().compacted_before_seq,
            0
        );
        assert!(hub.compacting_rooms.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn explicit_mcp_or_missing_summarizer_errors_and_bypass_is_isolated() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = fresh_room(&hub, "compact-explicit");
        hub.db
            .insert_message(&mk_msg(&room.id, SENDER_HUMAN, "压缩测试消息"))
            .unwrap();
        let mcp = make_agent(&room.id, "agy", adapter::MCP_CLIENT);
        hub.db.upsert_agent(&mcp).unwrap();
        let err = hub
            .compact_room(&room.id, None, Some("agy"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("MCP"), "{err}");
        let err2 = hub
            .compact_room(&room.id, None, Some("ghost"))
            .await
            .unwrap_err()
            .to_string();
        assert!(err2.contains("不存在"), "{err2}");
        assert_eq!(
            hub.db.get_room(&room.id).unwrap().unwrap().compacted_before_seq,
            0
        );

        let mut fake = make_agent(&room.id, "fake-cli", adapter::CLI_GENERIC);
        fake.external_session_id = Some("keep-sess".into());
        fake.adapter_config = json!({
            "preset": "definitely-missing-preset",
            "bin_path": "definitely-missing-agora-binary-xyz"
        });
        hub.db.upsert_agent(&fake).unwrap();
        hub.db.advance_agent_seen_seq(&fake.id, 42).unwrap();
        let r = hub.db.get_room(&room.id).unwrap().unwrap();
        let res = tokio::time::timeout(
            std::time::Duration::from_secs(8),
            hub.run_compact_summary(&r, "prompt", None),
        )
        .await
        .expect("summarizer should fail fast")
        .unwrap();
        assert!(res.is_none());
        let reloaded = hub
            .db
            .get_agent_by_handle(&room.id, "fake-cli")
            .unwrap()
            .unwrap();
        assert_eq!(reloaded.external_session_id.as_deref(), Some("keep-sess"));
        assert_eq!(reloaded.last_seen_seq, 42);
        assert!(hub.compacting_rooms.lock().unwrap().is_empty());
    }

    #[test]
    fn extract_proposed_rules_and_append_iron_rule_dedup_work() {
        let raw = "打包问题已查明。\n[propose_rule: 打包必用 npx tauri build --no-bundle 并核验 assets/index > 0]\n[propose_rule：绝不 taskkill 运行中的 agora-desktop.exe]\n完毕。";
        let (cleaned, rules) = extract_proposed_rules(raw);
        assert_eq!(cleaned, "打包问题已查明。\n完毕。");
        assert_eq!(rules.len(), 2);
        assert_eq!(
            rules[0],
            "打包必用 npx tauri build --no-bundle 并核验 assets/index > 0"
        );
        assert_eq!(rules[1], "绝不 taskkill 运行中的 agora-desktop.exe");

        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = fresh_room(&hub, "rules-room");
        let r1 = hub
            .append_room_iron_rule(&room.id, "打包必用 npx tauri build --no-bundle")
            .unwrap();
        assert_eq!(r1.pinned_context, "- 打包必用 npx tauri build --no-bundle");
        // Duplicate rule must NOT be appended twice
        let r2 = hub
            .append_room_iron_rule(&room.id, "- 打包必用 npx tauri build --no-bundle")
            .unwrap();
        assert_eq!(r2.pinned_context, "- 打包必用 npx tauri build --no-bundle");
        let r3 = hub
            .append_room_iron_rule(&room.id, "绝不 taskkill 运行中的 exe")
            .unwrap();
        assert_eq!(
            r3.pinned_context,
            "- 打包必用 npx tauri build --no-bundle\n- 绝不 taskkill 运行中的 exe"
        );
    }

    #[test]
    fn sidebar_order_candidates_strictly_follow_sort_order() {
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(db);
        let room = fresh_room(&hub, "sidebar-order-room");
        let acp_agent = make_agent(&room.id, "agy-acp", adapter::CLI_ACP);
        let hermes_agent = make_agent(&room.id, "hermes", adapter::CLI_HERMES);
        let openai_agent = make_agent(&room.id, "api-bot", adapter::HTTP_OPENAI);
        let mcp_agent = make_agent(&room.id, "agy", adapter::MCP_CLIENT);
        hub.db.upsert_agent(&acp_agent).unwrap();
        hub.db.upsert_agent(&hermes_agent).unwrap();
        hub.db.upsert_agent(&openai_agent).unwrap();
        hub.db.upsert_agent(&mcp_agent).unwrap();

        // Put `agy-acp` at #1, `hermes` at #2, `api-bot` at #3, `agy` (MCP) at #4.
        hub.db
            .reorder_agents(
                &room.id,
                &[
                    acp_agent.id.clone(),
                    hermes_agent.id.clone(),
                    openai_agent.id.clone(),
                    mcp_agent.id.clone(),
                ],
            )
            .unwrap();
        let r = hub.db.get_room(&room.id).unwrap().unwrap();
        let cands = hub.compact_candidates(&r, None).unwrap();
        let handles: Vec<&str> = cands.iter().map(|a| a.handle.as_str()).collect();
        // MUST strictly preserve sidebar order (`agy-acp` > `hermes` > `api-bot`), skipping MCP!
        assert_eq!(handles, vec!["agy-acp", "hermes", "api-bot"]);

        // Now drag `hermes` to #1 -> candidate #1 must immediately flip to `hermes`!
        hub.db
            .reorder_agents(
                &room.id,
                &[
                    hermes_agent.id.clone(),
                    acp_agent.id.clone(),
                    openai_agent.id.clone(),
                    mcp_agent.id.clone(),
                ],
            )
            .unwrap();
        let r2 = hub.db.get_room(&room.id).unwrap().unwrap();
        let cands2 = hub.compact_candidates(&r2, None).unwrap();
        let handles2: Vec<&str> = cands2.iter().map(|a| a.handle.as_str()).collect();
        assert_eq!(handles2, vec!["hermes", "agy-acp", "api-bot"]);
    }

    #[test]
    fn distill_skill_extracts_frontmatter_name_and_slugifies() {
        let md = "---\nname: Agora Tauri Build!\ndescription: Always use npx tauri build --no-bundle\n---\n\n# Steps\n";
        assert_eq!(
            AgoraHub::extract_frontmatter_name(md).as_deref(),
            Some("agora-tauri-build")
        );
        assert_eq!(
            AgoraHub::slugify_skill_name("  My__Cool   Skill!! "),
            "my__cool-skill"
        );
    }

    #[test]
    fn p0_ai_summary_immune_refresh_budget_stripped_and_pending_turns_restored_on_restart() {
        // 1. Standalone `[refresh_review_budget]` stripped, inline mention NOT falsely triggered!
        let (clean1, hit1) =
            extract_refresh_review_budget("本轮修复有明显推进。\n[refresh_review_budget]\n请 @hermes 继续补测。");
        assert!(hit1);
        assert_eq!(clean1, "本轮修复有明显推进。\n请 @hermes 继续补测。");
        let (clean2, hit2) =
            extract_refresh_review_budget("我们讨论了 [refresh_review_budget] 的解析逻辑，无需刷新。");
        assert!(!hit2);
        assert!(clean2.contains("[refresh_review_budget]"));

        // 2. AI-structured rolling_summary is NEVER overwritten even when `auto_summary_enabled == false`!
        let db = Arc::new(Db::open_in_memory().unwrap());
        let hub = AgoraHub::new(Arc::clone(&db));
        let room = fresh_room(&hub, "p0-guard-room");
        let ai_sum = "### 当前目标\n修复 P0 审校问题\n### 已定结论\n使用 SQL 层过滤";
        db.update_room_summary(&room.id, ai_sum).unwrap();
        db.update_room_policy_overrides(
            &room.id,
            &RoomPolicyOverrides {
                auto_summary_enabled: Some(false),
                ..Default::default()
            },
        )
        .unwrap();
        hub.maybe_update_mechanical_summary(&room.id, SENDER_HUMAN, "新增一句测试消息");
        assert_eq!(db.get_room(&room.id).unwrap().unwrap().rolling_summary, ai_sum);

        // 3. Persisted `pending_turns` survive restart into a brand-new `AgoraHub::new(db)`!
        db.upsert_pending_turn(&PendingTurnRecord {
            id: "pt-restart-1".into(),
            room_id: room.id.clone(),
            agent_handle: "hermes".into(),
            chain_id: "ch-r1".into(),
            prompt: "continue task".into(),
            image_path: None,
            trigger_msg_id: None,
            reply_to_id: None,
            role_label: "对话执行".into(),
            outcome: "transient_error".into(),
            error_message: "504".into(),
            failed_model: Some("glm-5.4".into()),
            created_at: 12345,
        })
        .unwrap();
        let hub_restarted = AgoraHub::new(Arc::clone(&db));
        let restored = hub_restarted.list_pending_turns(&room.id);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].id, "pt-restart-1");
        assert!(hub_restarted.has_pending_turn(&room.id, "hermes"));
    }
}
