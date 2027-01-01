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
pub const DEFAULT_AUTO_SUMMARY_INTERVAL: u32 = 6;
pub const DEFAULT_TOOL_IDLE_TIMEOUT_SECS: u64 = 900;

/// Behavior when the user manually switches an agent's model while it has a parked failed turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnModelSwitchResume {
    /// Auto-resume immediately only when the model popover was opened from an error/rescue card.
    ErrorCardOnly,
    /// Auto-resume whenever the agent has a parked failed turn and its model is switched.
    AlwaysAuto,
    /// Never auto-resume on model switch; user always clicks "Retry turn" manually.
    ManualOnly,
}

impl Default for OnModelSwitchResume {
    fn default() -> Self {
        Self::ErrorCardOnly
    }
}

/// Whether an automatic fallback model switch is temporary for the failed turn or updates the primary model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackPersistence {
    /// Use the fallback model only for this turn; subsequent turns return to the primary model.
    TurnOnly,
    /// Permanently update the agent's primary model when a fallback model takes over.
    UpdatePrimary,
}

impl Default for FallbackPersistence {
    fn default() -> Self {
        Self::TurnOnly
    }
}

fn default_transient_retry_count() -> u8 {
    2
}

fn default_auto_review_rounds() -> u8 {
    3
}

fn default_idle_timeout_secs_val() -> u64 {
    DEFAULT_IDLE_TIMEOUT_SECS
}
fn default_auto_summary_interval_val() -> u32 {
    DEFAULT_AUTO_SUMMARY_INTERVAL
}

pub const DEFAULT_MAX_AUTO_HOPS: i64 = -1;

fn default_max_auto_hops_val() -> i64 {
    DEFAULT_MAX_AUTO_HOPS
}

fn default_tool_idle_timeout_secs_val() -> u64 {
    DEFAULT_TOOL_IDLE_TIMEOUT_SECS
}

/// How runners behave when an idle or wall-clock threshold is reached during a live turn.
/// Default is `SoftWarn` (never blindly kill a healthy long-running subprocess; alert the user
/// with an inline Stop button instead, matching Zed ACP / Claude Code background semantics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutAction {
    /// Emit a non-destructive silence alert in the Working row; keep running until done, crashed, or stopped by user.
    #[default]
    SoftWarn,
    /// Hard-abort only if the agent never emitted a single tool step (`tool_steps == 0`); once tools run, soft-warn only.
    FirstTokenOnly,
    /// Enforce hard automatic abort on idle/budget timeout (legacy / unattended behavior).
    HardAbort,
}

fn default_timeout_action() -> TimeoutAction {
    TimeoutAction::SoftWarn
}

/// Effective collaboration & resilience policy (used for both global defaults and resolved per-room policy).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CollabPolicy {
    #[serde(default)]
    pub on_model_switch_resume: OnModelSwitchResume,
    #[serde(default)]
    pub fallback_persistence: FallbackPersistence,
    #[serde(default = "default_transient_retry_count")]
    pub transient_retry_count: u8,
    /// Global default auto-debate hop limit (`-1` = unlimited, `0` = manual approval, `1..=50` = cap).
    #[serde(default = "default_max_auto_hops_val")]
    pub max_auto_hops: i64,
    #[serde(default = "default_true")]
    pub auto_review_enabled: bool,
    #[serde(default = "default_auto_review_rounds")]
    pub auto_review_rounds: u8,
    #[serde(default = "default_true")]
    pub auto_review_allow_refresh: bool,
    #[serde(default = "default_timeout_action")]
    pub timeout_action: TimeoutAction,
    #[serde(default = "default_idle_timeout_secs_val")]
    pub idle_timeout_secs: u64,
    #[serde(default = "default_tool_idle_timeout_secs_val")]
    pub tool_idle_timeout_secs: u64,
    #[serde(default)]
    pub auto_summary_enabled: bool,
    /// Number of valid substantive replies between automatic background AI summary refreshes.
    #[serde(default = "default_auto_summary_interval_val")]
    pub auto_summary_interval: u32,
    /// Optional lightweight agent handle override for background auto-summary
    /// (`None` = strictly follow left sidebar member order, #1 runnable first).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_summary_agent_handle: Option<String>,
    /// Global default fallback model chain per canonical engine key (e.g. "hermes", "agy", "claude").
    #[serde(default)]
    pub engine_fallback_models: std::collections::BTreeMap<String, Vec<String>>,
}

impl Default for CollabPolicy {
    fn default() -> Self {
        Self {
            on_model_switch_resume: OnModelSwitchResume::ErrorCardOnly,
            fallback_persistence: FallbackPersistence::TurnOnly,
            transient_retry_count: 2,
            max_auto_hops: DEFAULT_MAX_AUTO_HOPS,
            auto_review_enabled: true,
            auto_review_rounds: 3,
            auto_review_allow_refresh: true,
            timeout_action: TimeoutAction::SoftWarn,
            idle_timeout_secs: DEFAULT_IDLE_TIMEOUT_SECS,
            tool_idle_timeout_secs: DEFAULT_TOOL_IDLE_TIMEOUT_SECS,
            auto_summary_enabled: false,
            auto_summary_interval: DEFAULT_AUTO_SUMMARY_INTERVAL,
            auto_summary_agent_handle: None,
            engine_fallback_models: std::collections::BTreeMap::new(),
        }
    }
}

impl CollabPolicy {
    pub fn sanitized(mut self) -> Self {
        self.transient_retry_count = self.transient_retry_count.min(3);
        self.max_auto_hops = self.max_auto_hops.clamp(-1, 50);
        self.auto_review_rounds = self.auto_review_rounds.clamp(1, 10);
        self.auto_summary_interval = self.auto_summary_interval.clamp(2, 100);
        if self.idle_timeout_secs > 0 {
            self.idle_timeout_secs = self.idle_timeout_secs.clamp(60, 3600);
        }
        if self.tool_idle_timeout_secs > 0 {
            self.tool_idle_timeout_secs = self.tool_idle_timeout_secs.clamp(120, 7200);
            if self.idle_timeout_secs > 0 {
                self.tool_idle_timeout_secs = self.tool_idle_timeout_secs.max(self.idle_timeout_secs);
            }
        }
        self.auto_summary_agent_handle = self
            .auto_summary_agent_handle
            .as_deref()
            .map(|s| s.trim().trim_start_matches('@').to_ascii_lowercase())
            .filter(|s| !s.is_empty());
        for models in self.engine_fallback_models.values_mut() {
            let mut dedup: Vec<String> = Vec::new();
            for m in models.iter() {
                let t = m.trim();
                if !t.is_empty() && !dedup.iter().any(|x| x == t) {
                    dedup.push(t.to_string());
                    if dedup.len() >= 3 {
                        break;
                    }
                }
            }
            *models = dedup;
        }
        self.engine_fallback_models.retain(|k, v| !k.trim().is_empty() && !v.is_empty());
        self
    }

    pub fn apply_overrides(&self, ov: &RoomPolicyOverrides) -> Self {
        let merged = Self {
            on_model_switch_resume: ov
                .on_model_switch_resume
                .unwrap_or(self.on_model_switch_resume),
            fallback_persistence: ov.fallback_persistence.unwrap_or(self.fallback_persistence),
            transient_retry_count: ov
                .transient_retry_count
                .unwrap_or(self.transient_retry_count),
            max_auto_hops: ov.max_auto_hops.unwrap_or(self.max_auto_hops),
            auto_review_enabled: ov.auto_review_enabled.unwrap_or(self.auto_review_enabled),
            auto_review_rounds: ov.auto_review_rounds.unwrap_or(self.auto_review_rounds),
            auto_review_allow_refresh: ov
                .auto_review_allow_refresh
                .unwrap_or(self.auto_review_allow_refresh),
            timeout_action: ov.timeout_action.unwrap_or(self.timeout_action),
            idle_timeout_secs: ov.idle_timeout_secs.unwrap_or(self.idle_timeout_secs),
            tool_idle_timeout_secs: ov
                .tool_idle_timeout_secs
                .unwrap_or(self.tool_idle_timeout_secs),
            auto_summary_enabled: ov.auto_summary_enabled.unwrap_or(self.auto_summary_enabled),
            auto_summary_interval: ov.auto_summary_interval.unwrap_or(self.auto_summary_interval),
            auto_summary_agent_handle: ov
                .auto_summary_agent_handle
                .clone()
                .or_else(|| self.auto_summary_agent_handle.clone()),
            engine_fallback_models: self.engine_fallback_models.clone(),
        };
        merged.sanitized()
    }
}

/// Sparse per-room policy overrides: `None` inherits the global `CollabPolicy` default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomPolicyOverrides {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_model_switch_resume: Option<OnModelSwitchResume>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_persistence: Option<FallbackPersistence>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transient_retry_count: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_auto_hops: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_review_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_review_rounds: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_review_allow_refresh: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_action: Option<TimeoutAction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_idle_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_summary_enabled: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_summary_interval: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_summary_agent_handle: Option<String>,
}

/// Turn validity classification persisted in `messages.detail.turn_outcome`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnOutcome {
    Valid,
    TransientError,
    ModelInvalid,
    /// Endpoint/account auth failure (401 / invalid API key): immediate stop, do NOT burn fallback pool.
    AccountError,
    Timeout,
    Cancelled,
}

impl TurnOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            TurnOutcome::Valid => "valid",
            TurnOutcome::TransientError => "transient_error",
            TurnOutcome::ModelInvalid => "model_invalid",
            TurnOutcome::AccountError => "account_error",
            TurnOutcome::Timeout => "timeout",
            TurnOutcome::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "transient_error" => TurnOutcome::TransientError,
            "model_invalid" => TurnOutcome::ModelInvalid,
            "account_error" => TurnOutcome::AccountError,
            "timeout" => TurnOutcome::Timeout,
            "cancelled" => TurnOutcome::Cancelled,
            _ => TurnOutcome::Valid,
        }
    }

    pub fn is_valid(&self) -> bool {
        matches!(self, TurnOutcome::Valid)
    }
}

/// Snapshot of a parked failed turn waiting for user retry, model switch, or transfer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingTurnInfo {
    pub id: String,
    pub room_id: String,
    pub agent_handle: String,
    pub chain_id: String,
    pub outcome: String,
    pub error_message: String,
    pub failed_model: Option<String>,
    pub role_label: String,
    pub created_at: i64,
}

/// Map an agent's adapter & preset into a canonical engine family key for global fallback inheritance.
pub fn canonical_engine_key(adapter_type: &str, adapter_config: &serde_json::Value) -> String {
    match adapter_type {
        adapter::CLI_HERMES => "hermes".to_string(),
        adapter::HTTP_OPENAI => "http_openai".to_string(),
        adapter::MCP_CLIENT => "mcp_client".to_string(),
        adapter::CLI_ACP | adapter::CLI_GENERIC => {
            let preset = adapter_config
                .get("preset")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase();
            if preset.starts_with("agy") {
                "agy".to_string()
            } else if preset.starts_with("claude") {
                "claude".to_string()
            } else if preset.starts_with("codex") {
                "codex".to_string()
            } else if preset.starts_with("gemini") {
                "gemini".to_string()
            } else if preset.starts_with("opencode") {
                "opencode".to_string()
            } else if preset.starts_with("kiro") {
                "kiro".to_string()
            } else if preset.starts_with("cursor") {
                "cursor".to_string()
            } else if preset.starts_with("aider") {
                "aider".to_string()
            } else if !preset.is_empty() {
                preset
            } else {
                "custom".to_string()
            }
        }
        other => other.to_string(),
    }
}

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
    /// Sparse per-room overrides on top of global `CollabPolicy` defaults (R-31).
    #[serde(default)]
    pub policy_overrides: RoomPolicyOverrides,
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
    /// Optional per-room fallback model chain override for this agent (R-31):
    /// `None` = inherit global engine default; `Some([])` = explicitly disabled in this room.
    #[serde(default)]
    pub fallback_models: Option<Vec<String>>,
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
