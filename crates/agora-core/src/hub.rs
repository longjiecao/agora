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
use crate::worktree::{self, MergeOutcome, MergePrecheck, WorktreeDiff};
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tracing::{info, warn};

const PROTOCOL_VERSION: &str = "2025-03-26";

/// Real-time events pushed to the Tauri desktop UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubEvent {
    RoomUpdated { room_id: String },
    AgentStatusChanged { room_id: String, agent_handle: String, status: AgentStatus, label: String },
    MessageAdded { room_id: String, message: Message },
    MessageUpdated { room_id: String, message_id: String },
    ToolTrace { room_id: String, agent_handle: String, tool: String, summary: String },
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
    /// Active cancel signals keyed by `"{room_id}:{agent_handle}"`.
    cancels: Mutex<HashMap<String, watch::Sender<bool>>>,
    /// Pending `board_listen` waiters keyed by `agent_handle` (e.g. `"agy"`).
    listen_waiters: Mutex<HashMap<String, Vec<oneshot::Sender<Value>>>>,
    /// Queued mentions for MCP clients that weren't actively listening yet.
    mcp_inbox: Mutex<HashMap<String, Vec<Value>>>,
    /// Active `chain_id` per room so `steer_agent` & follow-ups stay linked.
    active_chains: Mutex<HashMap<String, String>>,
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
            active_chains: Mutex::new(HashMap::new()),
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
        let base_branch = worktree::current_branch(repo_path).unwrap_or_else(|_| "main".into());
        let room = Room {
            id: new_id(),
            name: name.trim().to_string(),
            repo_path: repo_path.trim().to_string(),
            base_branch,
            collab_mode: CollabMode::Peer,
            lead_agent_id: None,
            max_auto_hops: 3,
            anti_sycophancy: true,
            rolling_summary: String::new(),
            worktree_env_files: vec![".env".to_string(), ".env.local".to_string()],
            local_only: false,
            status: RoomStatus::Idle,
            created_at: now_ms(),
        };
        self.db.create_room(&room)?;

        let detected = crate::runners::generic_cli::detect_installed_harnesses();
        let mut seeded_any = false;
        let mut first_lead_id: Option<String> = None;

        // 1. Hermes CLI (if installed) -> arch (read-only) + coder (worktree)
        if let Some(h) = detected.iter().find(|h| h.id == "hermes" && h.available) {
            let arch_id = new_id();
            first_lead_id = Some(arch_id.clone());
            let _ = self.db.upsert_agent(&Agent {
                id: arch_id,
                room_id: room.id.clone(),
                handle: "hermes-arch".into(),
                display_name: "Hermes Architect".into(),
                adapter_type: adapter::CLI_HERMES.into(),
                model: None,
                reasoning: Some("high".into()),
                write_mode: WriteMode::ReadOnly,
                system_prompt: "你是严格的架构与代码审查官，聚焦边界条件、并发安全与性能风险。".into(),
                external_session_id: None,
                adapter_config: json!({ "bin_path": h.bin_path, "session_source": "tool" }),
                capabilities: json!({ "kind": "cli", "harness": "hermes" }),
                status: AgentStatus::Idle,
            });
            let _ = self.db.upsert_agent(&Agent {
                id: new_id(),
                room_id: room.id.clone(),
                handle: "hermes-coder".into(),
                display_name: "Hermes Coder".into(),
                adapter_type: adapter::CLI_HERMES.into(),
                model: None,
                reasoning: None,
                write_mode: WriteMode::Worktree,
                system_prompt: "你是主力全栈实现工程师，负责在隔离 Worktree 中编码并跑通测试。".into(),
                external_session_id: None,
                adapter_config: json!({ "bin_path": h.bin_path, "session_source": "tool" }),
                capabilities: json!({ "kind": "cli", "harness": "hermes" }),
                status: AgentStatus::Idle,
            });
            seeded_any = true;
        }

        // 2. Any other detected local CLI harnesses (Claude Code, Codex, Gemini CLI, OpenCode, Aider)
        for h in detected.iter().filter(|h| h.id != "hermes" && h.available) {
            let aid = new_id();
            if first_lead_id.is_none() {
                first_lead_id = Some(aid.clone());
            }
            let _ = self.db.upsert_agent(&Agent {
                id: aid,
                room_id: room.id.clone(),
                handle: h.id.clone(),
                display_name: h.display_name.clone(),
                adapter_type: adapter::CLI_GENERIC.into(),
                model: None,
                reasoning: None,
                write_mode: WriteMode::Worktree,
                system_prompt: String::new(),
                external_session_id: None,
                adapter_config: json!({ "preset": h.id, "bin_path": h.bin_path }),
                capabilities: json!({ "kind": "cli", "harness": h.id }),
                status: AgentStatus::Idle,
            });
            seeded_any = true;
        }

        // Fallback if no local CLI was found
        if !seeded_any {
            let _ = self.db.seed_default_agents(&room.id)?;
        } else if let Some(lid) = first_lead_id {
            let _ = self.db.update_room_settings(
                &room.id,
                CollabMode::Peer,
                Some(&lid),
                3,
                true,
                &room.worktree_env_files,
            );
        }

        let saved = self.db.get_room(&room.id)?.unwrap_or(room);
        self.emit(HubEvent::RoomUpdated {
            room_id: saved.id.clone(),
        });
        Ok(saved)
    }

    fn has_live_mcp_listener(&self, handle: &str) -> bool {
        let map = self.listen_waiters.lock().unwrap();
        map.get(handle)
            .map(|q| q.iter().any(|tx| !tx.is_closed()))
            .unwrap_or(false)
    }

    /// Deliver a notification payload to an MCP client (`@agy`): wakes the first
    /// live `board_listen` waiter immediately, skipping any timed-out/closed waiters,
    /// or queues it in `mcp_inbox` if no live waiter exists.
    fn notify_mcp_agent(&self, handle: &str, mut payload: Value) {
        loop {
            let waiter = {
                let mut map = self.listen_waiters.lock().unwrap();
                map.get_mut(handle).and_then(|q| {
                    if q.is_empty() {
                        None
                    } else {
                        Some(q.remove(0))
                    }
                })
            };
            match waiter {
                Some(tx) => match tx.send(payload) {
                    Ok(()) => return,
                    Err(returned) => {
                        // Waiter already timed out/dropped; recover payload and try next.
                        payload = returned;
                    }
                },
                None => {
                    let mut inbox = self.mcp_inbox.lock().unwrap();
                    inbox.entry(handle.to_string()).or_default().push(payload);
                    return;
                }
            }
        }
    }

    /// User posts a message in the desktop group chat.
    pub fn post_human_message(
        self: &Arc<Self>,
        room_id: &str,
        text: &str,
        image_path: Option<String>,
    ) -> Result<Message> {
        let room = self
            .db
            .get_room(room_id)?
            .ok_or_else(|| anyhow!("room not found: {room_id}"))?;
        let agents = self.db.list_agents(room_id)?;
        let mentions = parse_mentions(text);

        let msg_id = new_id();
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

        let msg = Message {
            id: msg_id,
            room_id: room_id.to_string(),
            chain_id: Some(chain_id.clone()),
            reply_to_id: None,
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

        // Determine target agents: explicit @mentions first, otherwise Lead agent (if runnable/online)
        // or the first runnable local CLI/HTTP agent so messages never silently hang on an offline MCP IDE.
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
                .filter(|a| a.adapter_type != adapter::MCP_CLIENT || self.has_live_mcp_listener(&a.handle));
            if let Some(a) = lead {
                vec![a.clone()]
            } else {
                agents
                    .iter()
                    .find(|a| a.adapter_type != adapter::MCP_CLIENT || self.has_live_mcp_listener(&a.handle))
                    .cloned()
                    .into_iter()
                    .collect()
            }
        } else {
            agents
                .iter()
                .find(|a| a.adapter_type != adapter::MCP_CLIENT || self.has_live_mcp_listener(&a.handle))
                .cloned()
                .into_iter()
                .collect()
        };

        if targets.is_empty() {
            self.db.update_room_status(room_id, RoomStatus::Idle)?;
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
            return Ok(msg);
        }

        for target in targets.drain(..) {
            self.dispatch_to_agent(&room, target, &chain_id, text, image_path.clone());
        }

        Ok(msg)
    }

    /// Dispatch a prompt to a concrete agent (either waking MCP client or spawning Hermes CLI).
    pub fn dispatch_to_agent(
        self: &Arc<Self>,
        room: &Room,
        agent: Agent,
        chain_id: &str,
        prompt: &str,
        image_path: Option<String>,
    ) {
        if agent.adapter_type == adapter::MCP_CLIENT {
            let recent = self
                .db
                .list_messages(&room.id, 6, None)
                .unwrap_or_default()
                .into_iter()
                .map(|m| json!({ "sender": m.sender_handle, "text": m.summary_text }))
                .collect::<Vec<_>>();
            let chain = self.db.get_chain(chain_id).ok().flatten();
            let payload = json!({
                "event": "mention",
                "room_id": room.id,
                "repo_path": room.repo_path,
                "chain_id": chain_id,
                "auto_hops": chain.as_ref().map(|c| c.auto_hops).unwrap_or(0),
                "max_auto_hops": room.max_auto_hops,
                "collab_mode": room.collab_mode.as_str(),
                "anti_sycophancy": room.anti_sycophancy,
                "rolling_summary": room.rolling_summary,
                "prompt": prompt,
                "recent_context": recent
            });
            if !self.has_live_mcp_listener(&agent.handle) {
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
                        "提示：@{} 当前未连接 MCP（请在 Antigravity / Cursor 等 IDE 配置 Agora MCP 并触发 board_listen），消息已暂存收件箱，连接后将自动投递。",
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
                    label: "未连接 MCP".into(),
                });
                return;
            }
            let _ = self.db.update_agent_status(&agent.id, AgentStatus::Working);
            self.emit(HubEvent::AgentStatusChanged {
                room_id: room.id.clone(),
                agent_handle: agent.handle.clone(),
                status: AgentStatus::Working,
                label: "已推送至 MCP".into(),
            });
            self.notify_mcp_agent(&agent.handle, payload);
            return;
        }

        // CLI Hermes runner
        let hub = Arc::clone(self);
        let room_clone = room.clone();
        let chain_id = chain_id.to_string();
        let prompt = prompt.to_string();

        tokio::spawn(async move {
            // Prepare working directory: isolated worktree if WriteMode::Worktree
            let mut active_wt_id: Option<String> = None;
            let cwd = if agent.write_mode == WriteMode::Worktree {
                match hub.ensure_worktree(&room_clone, &agent, &prompt) {
                    Ok(wt) => {
                        // Universal Git-Ref Checkpoint BEFORE any agent modifies the worktree
                        let _ = worktree::create_checkpoint(
                            &wt.worktree_path,
                            &wt.id,
                            &format!("before @{}", agent.handle),
                        );
                        active_wt_id = Some(wt.id.clone());
                        wt.worktree_path
                    }
                    Err(e) => {
                        let _ = hub.record_system_error(&room_clone.id, &chain_id, &format!("创建 Worktree 失败: {e}"));
                        return;
                    }
                }
            } else {
                room_clone.repo_path.clone()
            };

            let mut context_prompt = String::new();
            if !room_clone.rolling_summary.trim().is_empty() {
                context_prompt.push_str("【项目滚动纪要】\n");
                context_prompt.push_str(room_clone.rolling_summary.trim());
                context_prompt.push_str("\n\n");
            }
            context_prompt.push_str(&prompt);

            let (cancel_tx, cancel_rx) = watch::channel(false);
            let cancel_key = format!("{}:{}", room_clone.id, agent.handle);
            hub.cancels
                .lock()
                .unwrap()
                .insert(cancel_key.clone(), cancel_tx);

            let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
            let req = RunRequest {
                agent: agent.clone(),
                room_id: room_clone.id.clone(),
                chain_id: chain_id.clone(),
                cwd: cwd.clone(),
                prompt: context_prompt,
                image_path,
                max_turns: 18,
                run_budget_secs: 240,
                anti_sycophancy: room_clone.anti_sycophancy,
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
                    hub.cancels.lock().unwrap().remove(&cancel_key);
                    let _ = hub.db.update_agent_status(&agent.id, AgentStatus::Idle);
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
                                hub.cancels.lock().unwrap().remove(&cancel_key);
                                let _ = hub.db.update_agent_status(&agent.id, AgentStatus::Idle);
                                return;
                            }
                        }
                    }
                }

                let expected_base = crate::proc::hidden_command("git")
                    .current_dir(&room_clone.repo_path)
                    .args(["rev-parse", "HEAD"])
                    .output()
                    .ok()
                    .filter(|o| o.status.success())
                    .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

                // Dispatch to a connected remote `agora-node` over WebSocket Mesh
                let mesh = Arc::clone(&hub.mesh);
                let tid = new_id();
                mesh.register_task_sink(&tid, ev_tx.clone());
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
                    let mut cancel = cancel_rx;
                    let _ = cancel.changed().await;
                    if *cancel.borrow() {
                        let _ = mesh.send_to_node(
                            &remote_node_id,
                            MeshFrame::CancelTask {
                                task_id: tid.clone(),
                            },
                        );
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
                        let _ = hub.post_decision_card(
                            &room_clone.id,
                            &chain_id,
                            &agent.handle,
                            &reason,
                            options,
                        );
                    }
                    AgentEvent::FinalReply { summary, mentions } => {
                        // Universal Git-Ref Checkpoint AFTER agent finishes modifying worktree
                        if let Some(ref wt_id) = active_wt_id {
                            let _ = worktree::create_checkpoint(
                                &cwd,
                                wt_id,
                                &format!("after @{}", agent.handle),
                            );
                        }
                        // Auto-update rolling summary for compact future context
                        if let Ok(Some(cur_room)) = hub.db.get_room(&room_clone.id) {
                            let next_sum = update_rolling_summary_text(
                                &cur_room.rolling_summary,
                                &agent.handle,
                                &summary,
                            );
                            let _ = hub.db.update_room_summary(&room_clone.id, &next_sum);
                        }

                        let msg = Message {
                            id: new_id(),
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
                        hub.emit(HubEvent::MessageAdded {
                            room_id: room_clone.id.clone(),
                            message: msg,
                        });
                        hub.emit(HubEvent::WorktreeUpdated {
                            room_id: room_clone.id.clone(),
                        });

                        // Auto-handoff to mentioned peer agents within configurable max_auto_hops
                        hub.maybe_auto_handoff(&room_clone.id, &chain_id, &agent.handle, &summary, &mentions);
                    }
                    AgentEvent::Error { message } => {
                        let _ = hub.record_system_error(&room_clone.id, &chain_id, &message);
                    }
                    AgentEvent::TextDelta { .. } => {}
                }
            }

            let _ = runner_handle.await;
            hub.cancels.lock().unwrap().remove(&cancel_key);
            let _ = hub.db.update_agent_status(&agent.id, AgentStatus::Idle);
            hub.emit(HubEvent::AgentStatusChanged {
                room_id: room_clone.id.clone(),
                agent_handle: agent.handle.clone(),
                status: AgentStatus::Idle,
                label: "空闲".into(),
            });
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
            let _ = self.db.update_room_status(room_id, RoomStatus::Idle);
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
            return;
        }

        let hops = self.db.increment_chain_hops(chain_id).unwrap_or(1);
        if room.max_auto_hops == 0 || hops > room.max_auto_hops {
            let names = next_targets
                .iter()
                .map(|a| format!("@{}", a.handle))
                .collect::<Vec<_>>()
                .join(" ");
            let _ = self.post_decision_card(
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
        let msgs = self.db.list_messages(room_id, 100, None)?;
        let plan_msg = msgs
            .into_iter()
            .find(|m| m.id == msg_id)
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
            if let Some(mut agent) = self.db.get_agent_by_handle(room_id, &task.target)? {
                if task.worktree {
                    agent.write_mode = WriteMode::Worktree;
                }
                self.dispatch_to_agent(&room, agent, &chain_id, &task.task, None);
            }
        }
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
        let _ = self
            .db
            .update_chain_status(chain_id, ChainStatus::WaitingHuman);
        let _ = self
            .db
            .update_room_status(room_id, RoomStatus::WaitingHuman);
        let msg = Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: Some(chain_id.to_string()),
            reply_to_id: None,
            sender_handle: sender.to_string(),
            msg_type: MsgType::DecisionCard,
            mentions: vec!["human".to_string()],
            summary_text: reason.to_string(),
            detail: Some(json!({ "options": options })),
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
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
        } else if choice_id == "stop_chain" {
            self.db.update_room_status(room_id, RoomStatus::Idle)?;
            self.emit(HubEvent::RoomUpdated {
                room_id: room_id.to_string(),
            });
            return Ok(());
        }

        let note = custom_note
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("人工决策已选择方案：{choice_id}，请按此继续推进。"));
        let _ = self.post_human_message(room_id, &note, None)?;
        Ok(())
    }

    /// Mid-Task Steering: cancel current run of `agent_handle` and re-dispatch with injected constraint.
    pub fn steer_agent(
        self: &Arc<Self>,
        room_id: &str,
        agent_handle: &str,
        instruction: &str,
    ) -> Result<()> {
        let key = format!("{room_id}:{agent_handle}");
        if let Some(tx) = self.cancels.lock().unwrap().get(&key) {
            let _ = tx.send(true);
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
            .active_chains
            .lock()
            .unwrap()
            .get(room_id)
            .cloned()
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
        let _ = self.db.insert_message(&notice);
        self.emit(HubEvent::MessageAdded {
            room_id: room.id.clone(),
            message: notice,
        });

        let steering_prompt = format!("【人工实时纠偏指令】\n{instruction}");
        self.dispatch_to_agent(&room, agent, &chain_id, &steering_prompt, None);
        Ok(())
    }

    /// Abort all running tasks in a room (triggers Job Object termination).
    pub fn stop_room(&self, room_id: &str) -> Result<usize> {
        let prefix = format!("{room_id}:");
        let mut count = 0;
        {
            let map = self.cancels.lock().unwrap();
            for (k, tx) in map.iter() {
                if k.starts_with(&prefix) {
                    let _ = tx.send(true);
                    count += 1;
                }
            }
        }
        let _ = self.db.update_room_status(room_id, RoomStatus::Idle);
        self.emit(HubEvent::RoomUpdated {
            room_id: room_id.to_string(),
        });
        Ok(count)
    }

    fn record_system_error(&self, room_id: &str, chain_id: &str, err: &str) -> Result<()> {
        let msg = Message {
            id: new_id(),
            room_id: room_id.to_string(),
            chain_id: Some(chain_id.to_string()),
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

    pub fn merge_worktree(
        &self,
        room_id: &str,
        worktree_id: &str,
        cleanup_after: bool,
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

        let outcome =
            worktree::safe_merge(&room.repo_path, &room.base_branch, &wt.branch_name, None)?;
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
                self.cancels
                    .lock()
                    .unwrap()
                    .insert(cancel_key.clone(), cancel_tx);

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
                if let Some(tx) = self.cancels.lock().unwrap().get(&key) {
                    let _ = tx.send(true);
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
                "description": "模式 A 值班监听：阻塞等待 Agora 群聊中发给 @agy 的新消息或 Hermes 反馈（等待期间零 Token 消耗）。",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "handle": { "type": "string", "default": "agy" },
                        "timeout_sec": { "type": "integer", "default": 120 }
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
                    .to_string();
                let timeout_sec = args
                    .get("timeout_sec")
                    .and_then(|v| v.as_u64())
                    .unwrap_or(120)
                    .min(300);

                // Drain queued inbox first
                if let Some(queued) = {
                    let mut inbox = self.mcp_inbox.lock().unwrap();
                    inbox.get_mut(&handle).and_then(|q| {
                        if q.is_empty() {
                            None
                        } else {
                            Some(q.remove(0))
                        }
                    })
                } {
                    return Ok(queued);
                }

                let (tx, rx) = oneshot::channel();
                self.listen_waiters
                    .lock()
                    .unwrap()
                    .entry(handle.clone())
                    .or_default()
                    .push(tx);

                match tokio::time::timeout(std::time::Duration::from_secs(timeout_sec), rx).await {
                    Ok(Ok(payload)) => Ok(payload),
                    _ => Ok(json!({ "event": "timeout", "handle": handle })),
                }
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
                let sender = args
                    .get("sender")
                    .and_then(|v| v.as_str())
                    .unwrap_or("agy");
                let chain_id = args
                    .get("chain_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned())
                    .unwrap_or_else(new_id);
                let mentions = parse_mentions(content);
                let msg = Message {
                    id: new_id(),
                    room_id: room_id.to_string(),
                    chain_id: Some(chain_id.clone()),
                    reply_to_id: None,
                    sender_handle: sender.to_string(),
                    msg_type: MsgType::Chat,
                    mentions: mentions.clone(),
                    summary_text: content.to_string(),
                    detail: None,
                    is_resolved: false,
                    created_at: now_ms(),
                };
                self.db.insert_message(&msg)?;
                self.emit(HubEvent::MessageAdded {
                    room_id: room_id.to_string(),
                    message: msg.clone(),
                });
                self.maybe_auto_handoff(room_id, &chain_id, sender, content, &mentions);
                Ok(json!({ "ok": true, "message_id": msg.id, "mentions": mentions }))
            }
            "board_propose_plan" => {
                let room_id = args
                    .get("room_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("room_id required"))?;
                let chain_id = args
                    .get("chain_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned())
                    .unwrap_or_else(new_id);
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
                    "agy",
                    DispatchPlan { summary, tasks },
                )?;
                Ok(json!({ "ok": true, "plan_message_id": msg.id, "status": "waiting_approval" }))
            }
            "escalate_to_human" => {
                let room_id = args
                    .get("room_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| anyhow!("room_id required"))?;
                let chain_id = args
                    .get("chain_id")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string())
                    .or_else(|| self.active_chains.lock().unwrap().get(room_id).cloned())
                    .unwrap_or_else(new_id);
                let reason = args
                    .get("reason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("需要人工决策");
                let options: Vec<DecisionOption> = serde_json::from_value(
                    args.get("options").cloned().unwrap_or(json!([])),
                )?;
                let msg = self.post_decision_card(room_id, &chain_id, "agy", reason, options)?;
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
