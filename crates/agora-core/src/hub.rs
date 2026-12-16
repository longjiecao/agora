//! Agora Core Hub — orchestrates group-chat routing, Lead/Peer state machines,
//! configurable auto-hop limits, Mode A MCP `board_listen` wake-ups, concurrent
//! Hermes CLI workers, Git Worktree lifecycle, and real-time UI broadcasts.

use crate::assets;
use crate::db::{Db, McpServerRecord, SkillRecord};
use crate::mesh::{MeshFrame, MeshRegistry};
use crate::models::*;
use crate::proc::hidden_tokio_command;
use crate::runner::{AgentEvent, AgentRunner, RunRequest};
use crate::runners::generic_cli::GenericCliRunner;
use crate::runners::hermes::HermesCliRunner;
use crate::runners::http_openai::HttpOpenAiRunner;
use crate::worktree::{self, CheckpointInfo, MergeOutcome, MergePrecheck, MergeStrategy, WorktreeDiff};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{info, warn};

const PROTOCOL_VERSION: &str = "2025-03-26";
/// Heartbeat TTL covering a 10-minute `board_listen` window + buffer.
const MCP_PRESENCE_TTL: std::time::Duration = std::time::Duration::from_secs(660);

struct ActiveRunHandle {
    run_id: String,
    cancel_tx: watch::Sender<bool>,
    /// True when cancelled by mid-task steering (suppresses fake `[异常]` cancel bubble).
    steered: Arc<AtomicBool>,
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
}

pub struct AgoraHub {
    pub db: Arc<Db>,
    pub hermes: Arc<HermesCliRunner>,
    pub generic_cli: Arc<GenericCliRunner>,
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
    /// Active `chain_id` per room so follow-ups stay linked.
    active_chains: Mutex<HashMap<String, String>>,
    /// Active `chain_id` per `"{room_id}:{agent_handle}"` so steer/board_post/escalate stay on the right chain.
    agent_chains: Mutex<HashMap<String, String>>,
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

/// Compact a new turn reply into a bounded ~320-char room rolling summary.
fn update_rolling_summary_text(prev: &str, sender: &str, reply: &str) -> String {
    let first_line: String = reply
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim()
        .chars()
        .take(90)
        .collect();
    if first_line.is_empty() {
        return prev.to_string();
    }
    let mut lines: Vec<String> = prev
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect();
    lines.push(format!("- @{sender}: {first_line}"));
    if lines.len() > 3 {
        lines = lines.split_off(lines.len() - 3);
    }
    lines.join("\n")
}

impl AgoraHub {
    pub fn new(db: Arc<Db>) -> Arc<Self> {
        let (events, _) = broadcast::channel(256);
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

        Arc::new(Self {
            db,
            hermes: Arc::new(HermesCliRunner::default()),
            generic_cli: Arc::new(GenericCliRunner),
            http_openai: Arc::new(HttpOpenAiRunner::default()),
            mesh: MeshRegistry::new(),
            events,
            cancels: Mutex::new(HashMap::new()),
            listen_waiters: Mutex::new(HashMap::new()),
            mcp_inbox: Mutex::new(HashMap::new()),
            mcp_presence: Mutex::new(HashMap::new()),
            active_chains: Mutex::new(HashMap::new()),
            agent_chains: Mutex::new(HashMap::new()),
            daily_cost_limit: limit,
        })
    }

    pub fn emit(&self, ev: HubEvent) {
        let _ = self.events.send(ev);
    }

    pub fn today_str() -> String {
        // Simple UTC+8 local date approximation without extra chrono dependency
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0)
            + 8 * 3600;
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
        let room = Room {
            id: new_id(),
            name: name.trim().to_string(),
            repo_path: trimmed_repo,
            base_branch,
            collab_mode: CollabMode::Peer,
            lead_agent_id: None,
            max_auto_hops: 3,
            anti_sycophancy: false,
            rolling_summary: String::new(),
            worktree_env_files: vec![".env".to_string(), ".env.local".to_string()],
            local_only: false,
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
            let (adapter_type, adapter_config) = if h.id == "hermes" {
                (
                    adapter::CLI_HERMES.to_string(),
                    json!({ "bin_path": h.bin_path, "session_source": "tool" }),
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
            });
        }

        if let Some(lid) = first_lead_id {
            let _ = self.db.update_room_settings(
                &room.id,
                CollabMode::Peer,
                Some(&lid),
                3,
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
        // Changing room cwd invalidates existing CLI `--in` sessions; reset cleanly.
        let _ = self.db.reset_room_agent_sessions(room_id);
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

    fn has_live_mcp_listener(&self, handle: &str) -> bool {
        let key = handle.trim().to_ascii_lowercase();
        let map = self.listen_waiters.lock().unwrap();
        map.get(&key)
            .map(|q| q.iter().any(|tx| !tx.is_closed()))
            .unwrap_or(false)
    }

    /// Truthful 3-state presence for external GUI IDE (`mcp_client`) members:
    /// - `"listening"`: actively blocked inside `board_listen` right now (instant wakeup)
    /// - `"working"`: recently dropped `board_listen` to process a delivered task (heartbeat within TTL & status Working/Thinking)
    /// - `"offline"`: not listening and not actively working (never shows a fake green dot!)
    pub fn mcp_presence_states(&self, agents: &[Agent]) -> HashMap<String, String> {
        let now = std::time::Instant::now();
        let presence = self.mcp_presence.lock().unwrap();
        let mut out = HashMap::new();
        for a in agents {
            if a.adapter_type != adapter::MCP_CLIENT {
                continue;
            }
            let h = a.handle.trim().to_ascii_lowercase();
            let state = if self.has_live_mcp_listener(&h) {
                "listening"
            } else if matches!(a.status, AgentStatus::Working | AgentStatus::Thinking)
                && presence
                    .get(&h)
                    .map(|t| now.duration_since(*t) < MCP_PRESENCE_TTL)
                    .unwrap_or(false)
            {
                "working"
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
        self.mcp_presence
            .lock()
            .unwrap()
            .get(&h)
            .map(|t| now.duration_since(*t) < MCP_PRESENCE_TTL)
            .unwrap_or(false)
    }

    fn touch_mcp_presence(&self, handle: &str) {
        self.mcp_presence
            .lock()
            .unwrap()
            .insert(handle.trim().to_ascii_lowercase(), std::time::Instant::now());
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
    /// 1. WeChat-style Anchor Neighborhood Window around `reply_to_id` (2 before + full anchor + 2 after).
    /// 2. Strictly monotonic SQLite `rowid` delta cursor (`last_seen_seq`) for stateful CLI sessions.
    /// 3. Automatic sliding-window fallback for stateless APIs (`http_openai`) or cold-start agents.
    /// 4. Deduplication by `message.id` so no message is ever injected twice.
    pub fn build_agent_context_prompt(
        &self,
        room: &Room,
        agent: &Agent,
        trigger_msg_id: Option<&str>,
        reply_to_id: Option<&str>,
        prompt: &str,
    ) -> (String, i64) {
        let latest_seq = self.db.latest_room_message_seq(&room.id).unwrap_or(0);
        let mut included_ids: HashSet<String> = HashSet::new();
        if let Some(tid) = trigger_msg_id {
            included_ids.insert(tid.to_string());
        }

        let mut sections: Vec<String> = Vec::new();

        // 1. Quoted anchor neighborhood window (when user replied to a specific historical message)
        if let Some(rid) = reply_to_id.filter(|s| !s.trim().is_empty()) {
            if let Ok(window) = self.db.list_messages_around_id(&room.id, rid, 2, 2) {
                if !window.is_empty() {
                    let mut lines = Vec::new();
                    for (_, m) in window {
                        if included_ids.contains(&m.id) {
                            continue;
                        }
                        included_ids.insert(m.id.clone());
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

        // 2. Stateful delta cursor vs stateless / cold-start sliding window
        // Only adapters that actually pass `--resume <external_session_id>` (Hermes)
        // can trim rolling summary & prior context safely.
        let is_stateful_warm = agent.adapter_type == adapter::CLI_HERMES
            && agent.external_session_id.is_some()
            && agent.last_seen_seq > 0;

        if is_stateful_warm {
            let unread: Vec<(i64, Message)> = self
                .db
                .list_messages_after_seq(&room.id, agent.last_seen_seq, 25)
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, m)| {
                    m.sender_handle != agent.handle
                        && !included_ids.contains(&m.id)
                        && m.sender_handle != SENDER_SYSTEM
                })
                .collect();

            if unread.len() >= 25 && !room.rolling_summary.trim().is_empty() && reply_to_id.is_none() {
                sections.push(format!(
                    "【项目背景纪要】\n{}",
                    room.rolling_summary.trim()
                ));
            }

            if !unread.is_empty() {
                let total = unread.len();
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
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .trim();
                        Self::format_tiered_body(first_line, 140)
                    };
                    lines.push(format!("- @{}: {}", m.sender_handle, body));
                }
                sections.push(format!(
                    "【自你上次发言以来的群聊未读增量（已对齐进度）】\n{}",
                    lines.join("\n")
                ));
            }
        } else {
            // Cold-start or stateless HTTP API: bounded sliding window (never blows context!)
            if !room.rolling_summary.trim().is_empty() && reply_to_id.is_none() {
                sections.push(format!(
                    "【项目背景纪要】\n{}",
                    room.rolling_summary.trim()
                ));
            }
            let recent: Vec<(i64, Message)> = self
                .db
                .list_recent_substantive_messages(&room.id, 6)
                .unwrap_or_default()
                .into_iter()
                .filter(|(_, m)| {
                    !included_ids.contains(&m.id) && m.sender_handle != SENDER_SYSTEM
                })
                .collect();
            let keep = if recent.len() > 4 {
                &recent[recent.len() - 4..]
            } else {
                &recent[..]
            };
            if !keep.is_empty() {
                let lines: Vec<String> = keep
                    .iter()
                    .map(|(_, m)| {
                        format!(
                            "- @{}: {}",
                            m.sender_handle,
                            Self::format_tiered_body(&m.summary_text, 900)
                        )
                    })
                    .collect();
                sections.push(format!("【近期群聊上下文】\n{}", lines.join("\n")));
            }
        }

        sections.push(prompt.to_string());
        (sections.join("\n\n"), latest_seq)
    }

    /// Deliver a notification payload to an MCP client (`@agy`): wakes the newest
    /// live `board_listen` waiter immediately (LIFO), skipping any timed-out/closed waiters,
    /// or queues it in `mcp_inbox` if no live waiter exists.
    /// Returns `true` if delivered directly to a live waiter, `false` if queued in inbox.
    fn notify_mcp_agent(&self, handle: &str, mut payload: Value) -> bool {
        let key = handle.trim().to_ascii_lowercase();
        loop {
            let waiter = {
                let mut map = self.listen_waiters.lock().unwrap();
                map.get_mut(&key).and_then(|q| q.pop())
            };
            match waiter {
                Some(tx) => match tx.send(payload) {
                    Ok(()) => return true,
                    Err(returned) => {
                        // Waiter already timed out/dropped; recover payload and try next.
                        payload = returned;
                    }
                },
                None => {
                    let mut inbox = self.mcp_inbox.lock().unwrap();
                    inbox.entry(key).or_default().push(payload);
                    return false;
                }
            }
        }
    }

    /// Ensure `chain_id` actually exists in `turn_chains` (preventing SQLite FK 787
    /// after "Clear chat" or cross-room stale references).
    fn resolve_valid_chain_id(&self, _room_id: &str, candidate: Option<String>) -> Option<String> {
        if let Some(cid) = candidate {
            if let Ok(Some(_)) = self.db.get_chain(&cid) {
                return Some(cid);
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
    pub fn post_human_message_with_reply(
        self: &Arc<Self>,
        room_id: &str,
        text: &str,
        image_path: Option<String>,
        reply_to_id: Option<String>,
    ) -> Result<Message> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found: {room_id}"))?;
        let agents = self.db.list_agents(room_id)?;
        let mentions = parse_mentions(text);

        let msg_id = new_id();

        // Auto-Steer Safety Guard:
        // ONLY auto-steer when: (1) user wrote no @mentions, (2) user is NOT quoting an older message,
        // and (3) there is EXACTLY ONE live in-memory run handle in `self.cancels` for this room.
        // Prevents multi-agent concurrent mis-kill and prevents stale DB `Working` status hijacks!
        let active_busy_agent = if mentions.is_empty() && reply_to_id.is_none() {
            let prefix = format!("{room_id}:");
            let live_handles: Vec<String> = self
                .cancels
                .lock()
                .unwrap()
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix).map(|h| h.to_string()))
                .collect();
            if live_handles.len() == 1 {
                let h = &live_handles[0];
                agents.iter().find(|a| a.handle == *h).cloned()
            } else {
                None
            }
        } else {
            None
        };

        // If naturally steering an in-flight agent, reuse its existing chain; otherwise
        // close any stale room chain cleanly before opening a fresh TurnChain.
        let chain_id = if let Some(ref active) = active_busy_agent {
            let ak = format!("{room_id}:{}", active.handle);
            self.agent_chains
                .lock()
                .unwrap()
                .get(&ak)
                .cloned()
                .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned())
                .unwrap_or_else(|| {
                    let cid = new_id();
                    let _ = self.db.create_chain(&TurnChain {
                        id: cid.clone(),
                        room_id: room_id.to_string(),
                        root_message_id: msg_id.clone(),
                        auto_hops: 0,
                        status: ChainStatus::Active,
                        pending_plan: None,
                        created_at: now_ms(),
                    });
                    cid
                })
        } else {
            if let Some(prev_cid) = self.active_chains.lock().unwrap().get(room_id).cloned() {
                let _ = self.db.update_chain_status(&prev_cid, ChainStatus::Completed);
            }
            let cid = new_id();
            let chain = TurnChain {
                id: cid.clone(),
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
                .insert(room_id.to_string(), cid.clone());
            cid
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
            detail: image_path
                .as_ref()
                .map(|p| json!({ "image_path": p })),
            is_resolved: false,
            created_at: now_ms(),
        };
        self.db.insert_message(&msg)?;
        self.db.update_room_status(room_id, RoomStatus::Running)?;
        self.emit(HubEvent::MessageAdded {
            room_id: room_id.to_string(),
            message: msg.clone(),
        });
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });

        // Natural conversation routing:
        // 1. Explicit @mentions (or @all) always take priority.
        // 2. If NO @mention and EXACTLY 1 live in-memory task is running -> seamlessly steer it (silently!).
        // 3. If NO @mention in Lead mode -> Lead agent (or first runnable agent).
        // 4. If NO @mention in Peer mode -> continue with the most recent online/ready agent
        //    who spoke in this room, falling back to the 1st runnable agent in user's sort order.
        let is_runnable = |a: &Agent| {
            a.adapter_type != adapter::MCP_CLIENT
                || self.has_live_mcp_listener(&a.handle)
                || self.is_mcp_busy_online(a)
        };

        if let Some(active) = active_busy_agent {
            let key = format!("{room_id}:{}", active.handle);
            if let Some(handle) = self.cancels.lock().unwrap().get(&key) {
                handle.steered.store(true, Ordering::SeqCst);
                let _ = handle.cancel_tx.send(true);
            }
            let steered_prompt = format!("【用户实时补充/纠偏】\n{text}");
            self.dispatch_to_agent_with_context(
                &room,
                active,
                &chain_id,
                &steered_prompt,
                image_path,
                Some(&msg_id),
                None,
            );
            return Ok(msg);
        }

        let mut targets: Vec<Agent> = if !mentions.is_empty() {
            if mentions.iter().any(|m| m == "all") {
                agents.clone()
            } else {
                agents
                    .iter()
                    .filter(|a| mentions.iter().any(|m| m == &a.handle))
                    .cloned()
                    .collect()
            }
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

        if targets.is_empty() {
            self.db.update_room_status(room_id, RoomStatus::Idle)?;
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
            return Ok(msg);
        }

        for target in targets.drain(..) {
            self.dispatch_to_agent_with_context(
                &room,
                target,
                &chain_id,
                text,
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
    /// Worktree clean hot-sync, and 3-state truthful MCP delivery.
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
        if agent.adapter_type == adapter::MCP_CLIENT {
            let recent = self
                .db
                .list_recent_substantive_messages(&room.id, 6)
                .unwrap_or_default()
                .into_iter()
                .map(|(_, m)| json!({ "sender": m.sender_handle, "text": m.summary_text }))
                .collect::<Vec<_>>();
            let quoted_window = reply_to_id.and_then(|rid| {
                self.db
                    .list_messages_around_id(&room.id, rid, 2, 2)
                    .ok()
                    .filter(|w| !w.is_empty())
                    .map(|w| {
                        w.into_iter()
                            .map(|(_, m)| {
                                json!({
                                    "id": m.id,
                                    "is_anchor": m.id == rid,
                                    "sender": m.sender_handle,
                                    "text": m.summary_text
                                })
                            })
                            .collect::<Vec<_>>()
                    })
            });
            let chain = self.db.get_chain(chain_id).ok().flatten();
            let payload = json!({
                "event": "mention",
                "room_id": room.id,
                "repo_path": room.repo_path,
                "chain_id": chain_id,
                "reply_to_id": reply_to_id,
                "quoted_context": quoted_window,
                "auto_hops": chain.as_ref().map(|c| c.auto_hops).unwrap_or(0),
                "max_auto_hops": room.max_auto_hops,
                "collab_mode": room.collab_mode.as_str(),
                "anti_sycophancy": room.anti_sycophancy,
                "rolling_summary": room.rolling_summary,
                "prompt": prompt,
                "recent_context": recent
            });

            self.agent_chains
                .lock()
                .unwrap()
                .insert(format!("{}:{}", room.id, agent.handle), chain_id.to_string());

            let has_listener = self.has_live_mcp_listener(&agent.handle);
            let is_busy_online = !has_listener && self.is_mcp_busy_online(&agent);

            if !has_listener && !is_busy_online {
                // Truly offline: queue in inbox and post ONE concise notice.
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
                    summary_text: format!(
                        "提示：@{} 当前未连接 MCP（待唤醒），消息已暂存收件箱，连入后自动投递。",
                        agent.handle
                    ),
                    detail: None,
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
                // Online & busy processing another turn: queue SILENTLY with ZERO error card spam!
                let _ = self.notify_mcp_agent(&agent.handle, payload);
                return;
            }

            // Update status to Working BEFORE notifying listener so a fast `board_post`
            // or re-entered `board_listen` cannot have its Idle clobbered back to Working.
            let _ = self.db.update_agent_status(&agent.id, AgentStatus::Working);
            let delivered = self.notify_mcp_agent(&agent.handle, payload);
            if delivered {
                self.emit(HubEvent::AgentStatusChanged {
                    room_id: room.id.clone(),
                    agent_handle: agent.handle.clone(),
                    status: AgentStatus::Working,
                    label: "处理任务中".into(),
                });
            } else {
                // Listener vanished in the same microsecond; payload is safely in mcp_inbox,
                // keep DB status Idle so it never gets stuck on "Working".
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

        // CLI / Remote / HTTP runner
        let hub = Arc::clone(self);
        let room_clone = room.clone();
        let chain_id = chain_id.to_string();
        let prompt = prompt.to_string();
        let trigger_id_owned = trigger_msg_id.map(|s| s.to_string());
        let reply_id_owned = reply_to_id.map(|s| s.to_string());
        let run_id = new_id();
        let cancel_key = format!("{}:{}", room.id, agent.handle);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let my_steered = Arc::new(AtomicBool::new(false));
        // Register cancel handle & agent-chain synchronously before spawning so an immediate
        // `steer_agent` / `stop_room` call can cancel this run deterministically.
        // If another run is already registered for `cancel_key`, signal it to stop before replacing
        // so its `cancel_rx` never spins on `RecvError`.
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

        tokio::spawn(async move {
            let cleanup_if_owner = |hub: &Arc<AgoraHub>,
                                    cancel_key: &str,
                                    run_id: &str,
                                    agent_id: &str,
                                    room_id: &str,
                                    handle: &str| {
                let is_owner = {
                    let mut map = hub.cancels.lock().unwrap();
                    if map.get(cancel_key).map(|h| h.run_id.as_str()) == Some(run_id) {
                        map.remove(cancel_key);
                        true
                    } else {
                        false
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
            };

            // Prepare working directory:
            // - WriteMode::Direct (default): collaborate directly in main repo with automatic pre/post Checkpoint!
            // - WriteMode::Worktree: isolated branch + auto hot-sync from main when clean + pre/post Checkpoint!
            // - WriteMode::ReadOnly / non-Git / free-discussion: main dir or room sandbox.
            let mut active_checkpoint_key: Option<String> = None;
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
                        let _ = worktree::create_checkpoint(
                            &wt.worktree_path,
                            &wt.id,
                            &format!("before @{}", agent.handle),
                        );
                        active_checkpoint_key = Some(wt.id.clone());
                        wt.worktree_path
                    }
                    Err(e) => {
                        let _ = hub.record_system_error(&room_clone.id, &chain_id, &format!("创建 Worktree 失败: {e}"));
                        cleanup_if_owner(&hub, &cancel_key, &run_id, &agent.id, &room_clone.id, &agent.handle);
                        return;
                    }
                }
            } else if agent.write_mode == WriteMode::Direct && has_git_repo {
                // Zero-intrusion main-repo checkpoint BEFORE direct agent touches files
                let _ = worktree::create_checkpoint(
                    &room_clone.repo_path,
                    "main",
                    &format!("before @{}", agent.handle),
                );
                active_checkpoint_key = Some("main".to_string());
                room_clone.repo_path.clone()
            } else if !room_clone.repo_path.trim().is_empty() {
                room_clone.repo_path.clone()
            } else {
                AgoraHub::room_sandbox_dir(&room_clone.id)
            };

            let (context_prompt, delivered_seq) = hub.build_agent_context_prompt(
                &room_clone,
                &agent,
                trigger_id_owned.as_deref(),
                reply_id_owned.as_deref(),
                &prompt,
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
            let req = RunRequest {
                agent: agent.clone(),
                room_id: room_clone.id.clone(),
                chain_id: chain_id.clone(),
                cwd: cwd.clone(),
                prompt: context_prompt,
                image_path,
                max_turns: 24,
                run_budget_secs: 600,
                anti_sycophancy: strict_for_agent,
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
                    cleanup_if_owner(&hub, &cancel_key, &run_id, &agent.id, &room_clone.id, &agent.handle);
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
                                cleanup_if_owner(&hub, &cancel_key, &run_id, &agent.id, &room_clone.id, &agent.handle);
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
            } else if agent.adapter_type == adapter::CLI_GENERIC {
                let runner = Arc::clone(&hub.generic_cli);
                tokio::spawn(async move { runner.run(req, ev_tx, cancel_rx).await })
            } else {
                let runner = Arc::clone(&hub.hermes);
                tokio::spawn(async move { runner.run(req, ev_tx, cancel_rx).await })
            };

            let mut trace_items: Vec<Value> = Vec::new();
            let mut streamed_text = String::new();
            while let Some(ev) = ev_rx.recv().await {
                match ev {
                    AgentEvent::StatusChanged { status, label } => {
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
                        let _ = hub
                            .db
                            .update_agent_session(&agent.id, Some(&session_id));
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
                        if let Ok(card) = hub.post_decision_card(
                            &room_clone.id,
                            &chain_id,
                            &agent.handle,
                            &reason,
                            options,
                        ) {
                            let card_seq = hub
                                .db
                                .get_message_seq(&card.id)
                                .ok()
                                .flatten()
                                .unwrap_or(delivered_seq)
                                .max(delivered_seq);
                            let _ = hub.db.advance_agent_seen_seq(&agent.id, card_seq);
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
                        // Universal Git-Ref Checkpoint AFTER agent finishes modifying main repo or worktree
                        if let Some(ref cp_key) = active_checkpoint_key {
                            let _ = worktree::create_checkpoint(
                                &cwd,
                                cp_key,
                                &format!("after @{}", agent.handle),
                            );
                        }
                        // Auto-update rolling summary for compact cold-start context
                        if let Ok(Some(cur_room)) = hub.db.get_room(&room_clone.id) {
                            let next_sum = update_rolling_summary_text(
                                &cur_room.rolling_summary,
                                &agent.handle,
                                &summary,
                            );
                            let _ = hub.db.update_room_summary(&room_clone.id, &next_sum);
                        }

                        let reply_id = new_id();
                        let msg = Message {
                            id: reply_id.clone(),
                            room_id: room_clone.id.clone(),
                            chain_id: Some(chain_id.clone()),
                            reply_to_id: None,
                            sender_handle: agent.handle.clone(),
                            msg_type: MsgType::Chat,
                            mentions: mentions.clone(),
                            summary_text: summary.clone(),
                            detail: if trace_items.is_empty() {
                                None
                            } else {
                                Some(json!({ "trace": trace_items }))
                            },
                            is_resolved: false,
                            created_at: now_ms(),
                        };
                        let _ = hub.db.insert_message(&msg);
                        // Commit monotonic read cursor ONLY after agent successfully consumed this turn!
                        let reply_seq = hub
                            .db
                            .get_message_seq(&reply_id)
                            .ok()
                            .flatten()
                            .unwrap_or(delivered_seq)
                            .max(delivered_seq);
                        let _ = hub.db.advance_agent_seen_seq(&agent.id, reply_seq);

                        hub.emit(HubEvent::MessageAdded {
                            room_id: room_clone.id.clone(),
                            message: msg,
                        });
                        hub.emit(HubEvent::WorktreeUpdated {
                            room_id: room_clone.id.clone(),
                        });

                        // Auto-handoff to mentioned peer agents within configurable max_auto_hops
                        hub.maybe_auto_handoff(&room_clone.id, &chain_id, &agent.handle, &summary, &mentions);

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
                        // Suppress noisy `[异常] 任务已被用户中止` when cleanly superseded by mid-task steering!
                        if !my_steered.load(Ordering::SeqCst) {
                            let partial = streamed_text.trim();
                            if !partial.is_empty() {
                                // Preserve partial streamed output instead of letting it evaporate on timeout/abort!
                                let partial_msg = Message {
                                    id: new_id(),
                                    room_id: room_clone.id.clone(),
                                    chain_id: hub.resolve_valid_chain_id(&room_clone.id, Some(chain_id.clone())),
                                    reply_to_id: None,
                                    sender_handle: agent.handle.clone(),
                                    msg_type: MsgType::Chat,
                                    mentions: vec![],
                                    summary_text: format!("{partial}\n\n---\n*（未完成草稿 · {message}）*"),
                                    detail: if trace_items.is_empty() {
                                        None
                                    } else {
                                        Some(json!({ "trace": trace_items, "partial": true }))
                                    },
                                    is_resolved: false,
                                    created_at: now_ms(),
                                };
                                let _ = hub.db.insert_message(&partial_msg);
                                hub.emit(HubEvent::MessageAdded {
                                    room_id: room_clone.id.clone(),
                                    message: partial_msg,
                                });
                            } else {
                                let _ = hub.record_system_error(&room_clone.id, &chain_id, &message);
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
            cleanup_if_owner(
                &hub,
                &cancel_key,
                &run_id,
                &agent.id,
                &room_clone.id,
                &agent.handle,
            );
        });
    }

    /// Auto-route AI-to-AI `@mention` handoffs while respecting configurable `max_auto_hops`.
    fn maybe_auto_handoff(
        self: &Arc<Self>,
        room_id: &str,
        chain_id: &str,
        sender: &str,
        content: &str,
        mentions: &[String],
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

        let hops = self.db.increment_chain_hops(chain_id).unwrap_or(1);
        if room.max_auto_hops == 0 || hops > room.max_auto_hops {
            let names = next_targets
                .iter()
                .map(|a| format!("@{}", a.handle))
                .collect::<Vec<_>>()
                .join(" ");
            let target_handles: Vec<String> =
                next_targets.iter().map(|a| a.handle.clone()).collect();
            let _ = self.post_decision_card_with_extra(
                room_id,
                chain_id,
                SENDER_SYSTEM,
                &format!(
                    "已达到当前自动协作轮数上限 ({} 轮)，@{} 希望继续转交 {}，请确认是否放行。",
                    room.max_auto_hops, sender, names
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

        for target in next_targets {
            let forwarded = format!("来自 @{sender} 的协作消息：\n{content}");
            self.dispatch_to_agent(&room, target, chain_id, &forwarded, None);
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
        let chain_id = plan_msg.chain_id.unwrap_or_else(new_id);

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
        let orig_chain_id = orig_msg
            .as_ref()
            .and_then(|m| m.chain_id.clone())
            .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned())
            .unwrap_or_else(new_id);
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
            let new_cap = (room.max_auto_hops + 2).min(50);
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
        let chain_id = self
            .agent_chains
            .lock()
            .unwrap()
            .get(&key)
            .cloned()
            .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned())
            .unwrap_or_else(new_id);

        let notice = Message {
            id: new_id(),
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
        let notice_id = notice.id.clone();
        let _ = self.db.insert_message(&notice);
        self.emit(HubEvent::MessageAdded {
            room_id: room.id.clone(),
            message: notice,
        });

        let steering_prompt = format!("【人工实时纠偏指令】\n{instruction}");
        self.dispatch_to_agent_with_context(
            &room,
            agent,
            &chain_id,
            &steering_prompt,
            None,
            Some(&notice_id),
            None,
        );
        Ok(())
    }

    /// Abort all running tasks in a room (triggers Job Object termination + resets stuck GUI/CLI states).
    pub fn stop_room(&self, room_id: &str) -> Result<usize> {
        let prefix = format!("{room_id}:");
        let mut count = 0;
        {
            let map = self.cancels.lock().unwrap();
            for (k, handle) in map.iter() {
                if k.starts_with(&prefix) {
                    let _ = handle.cancel_tx.send(true);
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
        // Reset any stuck Working/Thinking agents (including external GUI MCP clients) back to Idle.
        if let Ok(agents) = self.db.list_agents(room_id) {
            for a in agents {
                if matches!(a.status, AgentStatus::Working | AgentStatus::Thinking) {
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
        let _ = self.db.update_room_status(room_id, RoomStatus::Idle);
        self.emit(HubEvent::NodesUpdated);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        Ok(count)
    }

    /// Clear all messages & chains for a room AND purge in-memory transient state
    /// (`mcp_inbox`, `active_chains`, `agent_chains`) to prevent stale FK 787 errors.
    pub fn clear_room_messages(&self, room_id: &str) -> Result<()> {
        let _ = self.stop_room(room_id);
        let prefix = format!("{room_id}:");
        self.active_chains.lock().unwrap().remove(room_id);
        self.agent_chains
            .lock()
            .unwrap()
            .retain(|k, _| !k.starts_with(&prefix));
        self.db.clear_room_messages(room_id)?;
        self.emit(HubEvent::NodesUpdated);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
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
        cmd.arg("verify").arg(&wt.worktree_path).arg("--json");
        if skip_start {
            cmd.arg("--skip-start");
        }
        let out = cmd.output().await.context("run hermes verify")?;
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
            } => {
                let effective_cwd = cwd.unwrap_or_else(|| {
                    std::env::current_dir()
                        .map(|p| p.to_string_lossy().to_string())
                        .unwrap_or_else(|_| ".".into())
                });
                // If expected_base_commit was provided and differs from local HEAD, fetch latest
                if let Some(ref expected) = expected_base_commit {
                    if let Ok(out) = crate::proc::hidden_command("git")
                        .current_dir(&effective_cwd)
                        .args(["rev-parse", "HEAD"])
                        .output()
                    {
                        let local_head = String::from_utf8_lossy(&out.stdout).trim().to_string();
                        if !local_head.is_empty() && local_head != *expected {
                            let _ = crate::proc::hidden_command("git")
                                .current_dir(&effective_cwd)
                                .args(["fetch", "--all", "--prune"])
                                .output();
                        }
                    }
                }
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
                    anti_sycophancy,
                };
                let hub = Arc::clone(self);
                tokio::spawn(async move {
                    let _ = match req.agent.adapter_type.as_str() {
                        adapter::CLI_HERMES => hub.hermes.run(req, ev_tx, cancel_rx).await,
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

    /// Sync local Antigravity + Hermes skills and MCP configs into SQLite registry.
    pub fn sync_local_assets(&self) -> Result<(Vec<SkillRecord>, Vec<McpServerRecord>)> {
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
            "tools/list" => reply_ok(json!({ "tools": Self::mcp_tools_schema() })),
            "tools/call" => {
                let params = msg.get("params").cloned().unwrap_or(json!({}));
                let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                match self.dispatch_mcp_tool(name, args).await {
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

    async fn dispatch_mcp_tool(self: &Arc<Self>, name: &str, args: Value) -> Result<Value> {
        match name {
            "board_register" => {
                let handle = args
                    .get("handle")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agy")
                    .trim()
                    .to_ascii_lowercase();
                self.touch_mcp_presence(&handle);
                let rooms = self.db.list_rooms()?;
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
                // Immediately refresh UI presence so timeout flips green -> gray without stale delay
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
                self.emit(HubEvent::MessageAdded {
                    room_id: room_id.to_string(),
                    message: msg.clone(),
                });
                let handoff_mentions: Vec<String> = mentions
                    .iter()
                    .filter(|m| m.as_str() != sender.as_str())
                    .cloned()
                    .collect();
                if handoff_mentions.is_empty() {
                    self.reconcile_room_status(room_id);
                } else {
                    let handoff_cid = match valid_chain_id {
                        Some(cid) => cid,
                        None => self.ensure_valid_chain_id(room_id, &msg.id, None),
                    };
                    self.maybe_auto_handoff(room_id, &handoff_cid, &sender, content, &handoff_mentions);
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
                let local = self.mesh.mcp_gateway.list_local_status();
                let remote: Vec<Value> = self
                    .mesh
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
                    .collect();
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
                        .call_local_tool(server_id, tool_name, tool_args, false)
                        .await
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
                .dispatch_mcp_tool("board_listen", json!({ "handle": "agy", "timeout_sec": 15 }))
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
            .dispatch_mcp_tool("board_listen", json!({ "handle": "peer-mcp", "timeout_sec": 15 }))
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
            )
            .await
            .unwrap();
        assert_eq!(plan_res["ok"], true);
        let room_after = hub.db.get_room(&room.id).unwrap().unwrap();
        assert_eq!(room_after.status, RoomStatus::WaitingApproval);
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
            handle: "claude".into(),
            display_name: "Claude".into(),
            adapter_type: adapter::CLI_GENERIC.into(),
            model: None,
            reasoning: None,
            write_mode: WriteMode::ReadOnly,
            system_prompt: String::new(),
            external_session_id: Some("sess-no-resume".into()),
            adapter_config: json!({ "preset": "claude" }),
            capabilities: json!({}),
            status: AgentStatus::Idle,
            last_seen_seq: 10,
        };
        hub.db.upsert_agent(&generic).unwrap();
        hub.db.advance_agent_seen_seq(&generic.id, 10).unwrap();

        let refreshed_room = hub.db.get_room(&room.id).unwrap().unwrap();
        let refreshed_agent = hub.db.get_agent_by_handle(&room.id, "claude").unwrap().unwrap();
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
}
