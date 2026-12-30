//! Shared domain models used across storage, orchestration, IPC and UI.
//!
//! All structs are `serde` (de)serializable so they can be sent verbatim over
//! Tauri commands, the Named Pipe IPC channel and MCP tool results.

use serde::{Deserialize, Serialize};

/// Milliseconds since UNIX epoch.
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn new_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Local timezone offset in seconds from UTC, defaulting to UTC+8 (中国标准时间).
/// Override via `AGORA_TZ_OFFSET_SECONDS` (e.g. `-18000` for EST, `0` for UTC).
pub fn local_tz_offset_secs() -> i64 {
    std::env::var("AGORA_TZ_OFFSET_SECONDS")
        .ok()
        .and_then(|v| v.trim().parse::<i64>().ok())
        .unwrap_or(8 * 3600)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollabMode {
    Lead,
    Peer,
}

impl CollabMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            CollabMode::Lead => "lead",
            CollabMode::Peer => "peer",
        }
    }
    pub fn parse(s: &str) -> Self {
        if s == "peer" {
            CollabMode::Peer
        } else {
            CollabMode::Lead
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoomStatus {
    Idle,
    Running,
    WaitingApproval,
    WaitingHuman,
    Interrupted,
}

impl RoomStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            RoomStatus::Idle => "idle",
            RoomStatus::Running => "running",
            RoomStatus::WaitingApproval => "waiting_approval",
            RoomStatus::WaitingHuman => "waiting_human",
            RoomStatus::Interrupted => "interrupted",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "running" => RoomStatus::Running,
            "waiting_approval" => RoomStatus::WaitingApproval,
            "waiting_human" => RoomStatus::WaitingHuman,
            "interrupted" => RoomStatus::Interrupted,
            _ => RoomStatus::Idle,
        }
    }
}

pub const DEFAULT_RUN_BUDGET_SECS: u64 = 1800;
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 300;

fn default_cold_start_context_limit() -> i64 {
    8
}

fn default_run_budget_secs() -> u64 {
    DEFAULT_RUN_BUDGET_SECS
}

fn default_roundtable_all() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Room {
    pub id: String,
    pub name: String,
    pub repo_path: String,
    pub base_branch: String,
    pub collab_mode: CollabMode,
    pub lead_agent_id: Option<String>,
    /// 0 = every AI-to-AI hop needs human approval; N = auto hops allowed.
    pub max_auto_hops: i64,
    pub anti_sycophancy: bool,
    /// R-21 Roundtable mode: when true (default), human messages without explicit `@mention`
    /// broadcast to all runnable online agents simultaneously (never triggers agent-to-agent N^2 loops).
    #[serde(default = "default_roundtable_all")]
    pub roundtable_all: bool,
    pub rolling_summary: String,
    /// User-pinned room background briefing (never overwritten by auto rolling_summary).
    #[serde(default)]
    pub pinned_context: String,
    /// Structured `/compact` archive summary (independent of 5-line `rolling_summary`; never overwritten by it).
    #[serde(default)]
    pub compact_summary: String,
    /// SQLite `messages.rowid` waterfall recorded at the moment of the last `/compact`;
    /// messages with `rowid <= compacted_before_seq` are represented by `compact_summary`
    /// and are excluded from cold-start / MCP recent context injection.
    #[serde(default)]
    pub compacted_before_seq: i64,
    /// Number of recent substantive messages injected ONLY for newly-joined / cold-start agents.
    #[serde(default = "default_cold_start_context_limit")]
    pub cold_start_context_limit: i64,
    /// Hard total runtime budget per agent turn in seconds (default 1800s = 30m; configurable 120..=7200).
    #[serde(default = "default_run_budget_secs")]
    pub run_budget_secs: u64,
    /// Optional room-level verification command (e.g. `cargo test`, `npm run build`) for R-17 Auto-Fix.
    #[serde(default)]
    pub verify_command: String,
    /// Ignored files copied from the main checkout into each new worktree.
    pub worktree_env_files: Vec<String>,
    /// Compliance lock: when true, no prompts/code/events may leave this machine.
    #[serde(default)]
    pub local_only: bool,
    pub status: RoomStatus,
    pub created_at: i64,
}

/// Snapshot of a user follow-up waiting in the per-agent queue until the current turn finishes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedMessageInfo {
    pub id: String,
    pub room_id: String,
    pub target_handles: Vec<String>,
    pub text: String,
    pub image_path: Option<String>,
    pub reply_to_id: Option<String>,
    pub created_at: i64,
}

/// Outcome of running a room-level local verification command (R-17).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyResult {
    pub passed: bool,
    pub exit_code: i32,
    pub duration_ms: u64,
    pub command: String,
    pub output_tail: String,
    pub timed_out: bool,
    pub cancelled: bool,
}

/// Persistent room artifact card (R-18), independent of chat history clearing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub id: String,
    pub room_id: String,
    pub title: String,
    /// "doc" | "code" | "diagram" | "table"
    pub kind: String,
    pub pinned: bool,
    pub active_version: i64,
    pub latest_content: String,
    pub author_handle: String,
    pub source_msg_id: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Versioned snapshot belonging to a room artifact (R-18).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtifactRevision {
    pub id: String,
    pub artifact_id: String,
    pub version: i64,
    pub content: String,
    pub author_handle: String,
    pub source_msg_id: Option<String>,
    pub note: String,
    pub created_at: i64,
}

fn default_true() -> bool {
    true
}

fn default_routing_policy() -> String {
    "auto".to_string()
}

fn default_relay_mode() -> String {
    "default".to_string()
}

/// Persistent per-node configuration (multi-endpoint failover + relay + optional iroh + per-node proxy).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteNodeProfile {
    pub node_id: String,
    pub node_name: String,
    /// Ordered failover endpoints, e.g. ["ws://192.168.1.10:19420", "ws://100.64.0.5:19420", "wss://relay.example.com/ws"].
    pub endpoints: Vec<String>,
    /// Per-node proxy override: None / "direct" / "system" / "http://127.0.0.1:7890" / "socks5://127.0.0.1:1080".
    pub proxy_url: Option<String>,
    /// "auto" | "relay_only" | "iroh_only" | "lan_only" | "ws" | "https_sse"
    pub transport_mode: String,
    pub enabled: bool,
    pub updated_at: i64,
    #[serde(default)]
    pub relay_url: Option<String>,
    #[serde(default)]
    pub relay_channel: Option<String>,
    #[serde(default)]
    pub relay_secret: Option<String>,
    #[serde(default)]
    pub iroh_endpoint_id: Option<String>,
    #[serde(default)]
    pub iroh_relay_url: Option<String>,
    #[serde(default)]
    pub iroh_addrs: Vec<String>,
    #[serde(default = "default_true")]
    pub auto_connect: bool,
    #[serde(default)]
    pub last_connected_at: Option<i64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// Global cross-machine Mesh routing & relay settings (persisted in SQLite `mesh_settings`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshSettings {
    /// "auto" | "relay_only" | "iroh_only" | "lan_only"
    #[serde(default = "default_routing_policy")]
    pub routing_policy: String,
    /// "default" (official iroh public relay) | "custom" (self-hosted `agora-relay`)
    #[serde(default = "default_relay_mode")]
    pub relay_mode: String,
    #[serde(default)]
    pub custom_relay_url: Option<String>,
    #[serde(default)]
    pub relay_auth_key: Option<String>,
    #[serde(default)]
    pub has_relay_auth_key: bool,
    #[serde(default)]
    pub clear_relay_auth_key: bool,
    #[serde(default)]
    pub relay_proxy_url: Option<String>,
    #[serde(default = "default_true")]
    pub iroh_enabled: bool,
}

impl Default for MeshSettings {
    fn default() -> Self {
        Self {
            routing_policy: "auto".to_string(),
            relay_mode: "default".to_string(),
            custom_relay_url: None,
            relay_auth_key: None,
            has_relay_auth_key: false,
            clear_relay_auth_key: false,
            relay_proxy_url: None,
            iroh_enabled: true,
        }
    }
}

/// Host-side authorized peer token record (never exposes raw token or hash to UI).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthorizedPeerInfo {
    pub token_id: String,
    pub peer_node_id: String,
    pub peer_name: String,
    pub issued_at: i64,
    pub last_used_at: Option<i64>,
    pub revoked_at: Option<i64>,
    #[serde(default)]
    pub online: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WriteMode {
    ReadOnly,
    /// Direct collaboration in the main workspace directory with automatic pre-turn Git Checkpoint.
    Direct,
    /// Isolated Git Worktree branch for concurrent multi-writer editing.
    Worktree,
}

impl WriteMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            WriteMode::ReadOnly => "read_only",
            WriteMode::Direct => "direct",
            WriteMode::Worktree => "worktree",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "worktree" => WriteMode::Worktree,
            "direct" => WriteMode::Direct,
            _ => WriteMode::ReadOnly,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Offline,
    Idle,
    Thinking,
    Working,
    Waiting,
}

impl AgentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            AgentStatus::Offline => "offline",
            AgentStatus::Idle => "idle",
            AgentStatus::Thinking => "thinking",
            AgentStatus::Working => "working",
            AgentStatus::Waiting => "waiting",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "idle" => AgentStatus::Idle,
            "thinking" => AgentStatus::Thinking,
            "working" => AgentStatus::Working,
            "waiting" => AgentStatus::Waiting,
            _ => AgentStatus::Offline,
        }
    }
}

/// Adapter identifiers. Stored as free text so new engines need no migration.
pub mod adapter {
    pub const MCP_CLIENT: &str = "mcp_client";
    pub const CLI_HERMES: &str = "cli_hermes";
    pub const CLI_GENERIC: &str = "cli_generic";
    pub const CLI_ACP: &str = "cli_acp";
    pub const HTTP_OPENAI: &str = "http_openai";
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub room_id: String,
    /// Mention handle without '@', e.g. `agy`, `hermes-coder`.
    pub handle: String,
    pub display_name: String,
    pub adapter_type: String,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub write_mode: WriteMode,
    pub system_prompt: String,
    pub external_session_id: Option<String>,
    pub adapter_config: serde_json::Value,
    pub capabilities: serde_json::Value,
    pub status: AgentStatus,
    /// Monotonic SQLite `messages.rowid` watermark tracking the last message consumed by this agent.
    #[serde(default)]
    pub last_seen_seq: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerifyStatus {
    None,
    Running,
    Passed,
    Failed,
}

impl VerifyStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            VerifyStatus::None => "none",
            VerifyStatus::Running => "running",
            VerifyStatus::Passed => "passed",
            VerifyStatus::Failed => "failed",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "running" => VerifyStatus::Running,
            "passed" => VerifyStatus::Passed,
            "failed" => VerifyStatus::Failed,
            _ => VerifyStatus::None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorktreeStatus {
    Active,
    Merged,
    Conflicted,
    Cleaned,
}

impl WorktreeStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            WorktreeStatus::Active => "active",
            WorktreeStatus::Merged => "merged",
            WorktreeStatus::Conflicted => "conflicted",
            WorktreeStatus::Cleaned => "cleaned",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "merged" => WorktreeStatus::Merged,
            "conflicted" => WorktreeStatus::Conflicted,
            "cleaned" => WorktreeStatus::Cleaned,
            _ => WorktreeStatus::Active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRecord {
    pub id: String,
    pub room_id: String,
    pub agent_id: String,
    pub branch_name: String,
    pub worktree_path: String,
    pub base_commit: String,
    pub verify_status: VerifyStatus,
    pub verify_summary: Option<serde_json::Value>,
    pub status: WorktreeStatus,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainStatus {
    Active,
    WaitingApproval,
    WaitingHuman,
    Completed,
    Aborted,
}

impl ChainStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            ChainStatus::Active => "active",
            ChainStatus::WaitingApproval => "waiting_approval",
            ChainStatus::WaitingHuman => "waiting_human",
            ChainStatus::Completed => "completed",
            ChainStatus::Aborted => "aborted",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "waiting_approval" => ChainStatus::WaitingApproval,
            "waiting_human" => ChainStatus::WaitingHuman,
            "completed" => ChainStatus::Completed,
            "aborted" => ChainStatus::Aborted,
            _ => ChainStatus::Active,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnChain {
    pub id: String,
    pub room_id: String,
    pub root_message_id: String,
    pub auto_hops: i64,
    pub status: ChainStatus,
    pub pending_plan: Option<DispatchPlan>,
    pub created_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MsgType {
    Chat,
    DispatchPlan,
    DecisionCard,
    StatusCapsule,
    VerifyReport,
    MergeResult,
}

impl MsgType {
    pub fn as_str(&self) -> &'static str {
        match self {
            MsgType::Chat => "chat",
            MsgType::DispatchPlan => "dispatch_plan",
            MsgType::DecisionCard => "decision_card",
            MsgType::StatusCapsule => "status_capsule",
            MsgType::VerifyReport => "verify_report",
            MsgType::MergeResult => "merge_result",
        }
    }
    pub fn parse(s: &str) -> Self {
        match s {
            "dispatch_plan" => MsgType::DispatchPlan,
            "decision_card" => MsgType::DecisionCard,
            "status_capsule" => MsgType::StatusCapsule,
            "verify_report" => MsgType::VerifyReport,
            "merge_result" => MsgType::MergeResult,
            _ => MsgType::Chat,
        }
    }
}

/// Reserved sender handles.
pub const SENDER_HUMAN: &str = "human";
pub const SENDER_SYSTEM: &str = "system";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub room_id: String,
    pub chain_id: Option<String>,
    pub reply_to_id: Option<String>,
    pub sender_handle: String,
    pub msg_type: MsgType,
    pub mentions: Vec<String>,
    /// Main-board text (kept short).
    pub summary_text: String,
    /// Folded details: tool trace, options, plan, diff stat... (JSON).
    pub detail: Option<serde_json::Value>,
    pub is_resolved: bool,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanTask {
    pub target: String,
    pub worktree: bool,
    pub task: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DispatchPlan {
    pub summary: String,
    pub tasks: Vec<PlanTask>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionOption {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub detail: String,
    #[serde(default)]
    pub recommended: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageEntry {
    pub date_str: String,
    pub room_id: Option<String>,
    pub agent_handle: String,
    pub model: Option<String>,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub cost_usd: f64,
    /// `stream_json` | `usage_file` | `estimate`
    pub source: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UsageSummary {
    pub date_str: String,
    pub total_cost_usd: f64,
    pub input_tokens: i64,
    pub output_tokens: i64,
    pub calls: i64,
}

/// Extract `@handle` mentions from free text. Handles are `[a-z0-9_-]+`.
/// Rejects email addresses (`foo.bar@gmail.com`, `a_b@example.com`, `张@example.com`).
pub fn parse_mentions(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' {
            let prev_is_email_local = i > 0
                && (chars[i - 1].is_ascii_alphanumeric()
                    || (i >= 2
                        && matches!(chars[i - 1], '.' | '_' | '+' | '-')
                        && chars[i - 2].is_ascii_alphanumeric()));
            let mut j = i + 1;
            while j < chars.len()
                && (chars[j].is_ascii_alphanumeric() || chars[j] == '-' || chars[j] == '_')
            {
                j += 1;
            }
            let looks_like_email_domain = j + 1 < chars.len()
                && chars[j] == '.'
                && chars[j + 1].is_ascii_alphabetic()
                && i > 0
                && !chars[i - 1].is_whitespace()
                && !matches!(
                    chars[i - 1],
                    '，' | '。' | '：' | '；' | '（' | '【' | '(' | '[' | '"' | '\'' | ':' | ','
                );
            if !prev_is_email_local && !looks_like_email_domain && j > i + 1 {
                let h: String = chars[i + 1..j].iter().collect::<String>().to_ascii_lowercase();
                let h = h.trim_end_matches(['-', '_']).to_string();
                if !h.is_empty() && !out.contains(&h) {
                    out.push(h);
                }
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_basic() {
        assert_eq!(
            parse_mentions("@agy 请让 @hermes-coder 改代码，邮件 a@b.com 不算"),
            vec!["agy".to_string(), "hermes-coder".to_string()]
        );
    }

    #[test]
    fn mentions_dedup_and_trailing_punct() {
        assert_eq!(parse_mentions("@Human, @human- ok"), vec!["human".to_string()]);
    }

    #[test]
    fn mentions_ignore_dotted_and_unicode_emails() {
        assert_eq!(
            parse_mentions("联系 foo.bar@gmail.com 或 a_b+1@example.io 或 张@example.com，请@agy帮忙"),
            vec!["agy".to_string()]
        );
    }
}
