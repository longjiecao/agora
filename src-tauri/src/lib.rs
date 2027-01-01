//! Agora Tauri v2 desktop backend.
//!
//! Hosts the single-instance `AgoraHub`, serves the Windows Named Pipe MCP
//! endpoint (`\\.\pipe\agora-hub`), forwards `HubEvent` broadcasts to the React
//! frontend via `agora://event`, and exposes typed Tauri commands.

use agora_core::assets::{self, DetectedGuiIde, SkillCompareResult, SkillDiffItem};
use agora_core::db::{Db, McpServerRecord, SkillRecord};
use agora_core::hub::{AgoraHub, HubEvent};
use agora_core::image_mime_from_bytes;
use agora_core::ipc;
use agora_core::log_bus::{LogBus, LogBusLayer, LogEntry};
use agora_core::mcp_gateway::{
    LocalMcpServerStatus, McpToolSchema, RemoteMcpCatalogEntry, StatelessMcpTemplate,
};
use agora_core::mesh::{
    apply_remote_patch, DialStateInfo, PairingCodeInfo, RemoteDiffRecord, RemoteNodeInfo,
};
use agora_core::mesh_dialer::profile_from_invite;
use agora_core::mesh_invite::{
    detect_lan_ws_endpoints, extract_port_from_bind, is_insecure_public_ws, preview_invite,
    validate_relay_url, InviteBundle, InvitePayload, ParsedInvitePreview,
};
use agora_core::models::*;
use agora_core::runners::generic_cli::{detect_installed_harnesses, DetectedHarness};
use agora_core::runners::models_probe::{
    probe_models_for_agent, probe_models_for_preset, AgentModelsInfo,
};
use agora_core::worktree::{
    self, CheckpointInfo, MergeOutcome, MergePrecheck, MergeStrategy, WorktreeDiff,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use tauri::{Emitter, Manager, State};
use tauri_plugin_opener::OpenerExt;
use tracing::info;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

struct AppState {
    hub: Arc<AgoraHub>,
    log_bus: Arc<LogBus>,
    pipe_name: String,
    verify_cancels:
        Arc<tokio::sync::Mutex<std::collections::HashMap<String, (u64, tokio::sync::watch::Sender<bool>)>>>,
    verify_gen: Arc<std::sync::atomic::AtomicU64>,
}

#[derive(Debug, Clone, Serialize)]
struct RoomSnapshot {
    room: Room,
    agents: Vec<Agent>,
    messages: Vec<Message>,
    worktrees: Vec<WorktreeRecord>,
    pending_decisions: Vec<Message>,
    online_mcp_handles: Vec<String>,
    mcp_states: std::collections::HashMap<String, String>,
    queued_messages: Vec<QueuedMessageInfo>,
    pending_turns: Vec<PendingTurnInfo>,
    resolved_policy: CollabPolicy,
}

#[derive(Debug, Clone, Serialize)]
struct SetAgentModelResult {
    resumed: bool,
    has_pending_turn: bool,
}

#[derive(Debug, Clone, Serialize)]
struct BootstrapPayload {
    rooms: Vec<Room>,
    usage_today: UsageSummary,
    daily_cost_limit: f64,
    pipe_name: String,
    pending_count: usize,
}

fn default_db_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        return PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("agora")
            .join("agora.db");
    }
    #[cfg(not(target_os = "macos"))]
    {
        let base = std::env::var("APPDATA")
            .or_else(|_| std::env::var("HOME"))
            .unwrap_or_else(|_| ".".to_string());
        PathBuf::from(base).join("agora").join("agora.db")
    }
}

#[tauri::command]
fn cmd_bootstrap(state: State<'_, AppState>) -> Result<BootstrapPayload, String> {
    let rooms = state.hub.db.list_rooms().map_err(|e| e.to_string())?;
    let usage_today = state
        .hub
        .db
        .get_usage_summary(&AgoraHub::today_str())
        .map_err(|e| e.to_string())?;
    let pending_count = state
        .hub
        .db
        .list_pending_decisions(None)
        .map(|v| v.len())
        .unwrap_or(0);
    Ok(BootstrapPayload {
        rooms,
        usage_today,
        daily_cost_limit: state.hub.daily_cost_limit,
        pipe_name: state.pipe_name.clone(),
        pending_count,
    })
}

#[tauri::command]
async fn cmd_create_room(
    state: State<'_, AppState>,
    name: String,
    repo_path: String,
) -> Result<Room, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.create_room_with_defaults(&name, &repo_path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_update_room_repo_path(
    state: State<'_, AppState>,
    room_id: String,
    repo_path: String,
) -> Result<Room, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.update_room_repo_path(&room_id, &repo_path))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_get_room_snapshot(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<RoomSnapshot, String> {
    let room = state
        .hub
        .db
        .get_room(&room_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "room not found".to_string())?;
    let agents = state
        .hub
        .db
        .list_agents(&room_id)
        .map_err(|e| e.to_string())?;
    let messages = state
        .hub
        .db
        .list_messages(&room_id, 100, None)
        .map_err(|e| e.to_string())?;
    let worktrees = state
        .hub
        .db
        .list_worktrees(&room_id)
        .map_err(|e| e.to_string())?;
    let pending_decisions = state
        .hub
        .db
        .list_pending_decisions(Some(&room_id))
        .map_err(|e| e.to_string())?;
    let mcp_states = state.hub.mcp_presence_states(&agents);
    let queued_messages = state.hub.list_queued_messages(&room_id);
    let pending_turns = state.hub.list_pending_turns(&room_id);
    let resolved_policy = state.hub.db.resolve_room_policy(&room_id);
    Ok(RoomSnapshot {
        room,
        agents,
        messages,
        worktrees,
        pending_decisions,
        online_mcp_handles: state.hub.list_online_mcp_handles(),
        mcp_states,
        queued_messages,
        pending_turns,
        resolved_policy,
    })
}

#[tauri::command]
fn cmd_list_messages_around(
    state: State<'_, AppState>,
    room_id: String,
    target_msg_id: String,
    before: Option<usize>,
    after: Option<usize>,
) -> Result<Vec<agora_core::models::Message>, String> {
    let rows = state
        .hub
        .db
        .list_messages_around_id(
            &room_id,
            &target_msg_id,
            before.unwrap_or(30),
            after.unwrap_or(30),
        )
        .map_err(|e| e.to_string())?;
    Ok(rows.into_iter().map(|(_, m)| m).collect())
}

#[derive(Debug, Deserialize)]
struct UpdateRoomSettingsArgs {
    room_id: String,
    collab_mode: CollabMode,
    lead_agent_id: Option<String>,
    max_auto_hops: i64,
    anti_sycophancy: bool,
    roundtable_all: Option<bool>,
    worktree_env_files: Vec<String>,
}

#[tauri::command]
fn cmd_update_room_settings(
    state: State<'_, AppState>,
    args: UpdateRoomSettingsArgs,
) -> Result<Room, String> {
    state
        .hub
        .db
        .update_room_settings(
            &args.room_id,
            args.collab_mode,
            args.lead_agent_id.as_deref(),
            args.max_auto_hops.clamp(-1, 50),
            args.anti_sycophancy,
            &args.worktree_env_files,
        )
        .map_err(|e| e.to_string())?;
    if let Some(rt_all) = args.roundtable_all {
        state
            .hub
            .db
            .set_room_roundtable_all(&args.room_id, rt_all)
            .map_err(|e| e.to_string())?;
    }
    state.hub.emit(agora_core::hub::HubEvent::RoomUpdated {
        room_id: args.room_id.clone(),
    });
    state
        .hub
        .db
        .get_room(&args.room_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "room not found".to_string())
}

#[tauri::command]
fn cmd_add_agent(state: State<'_, AppState>, mut agent: Agent) -> Result<Agent, String> {
    let normalized = agent
        .handle
        .trim()
        .trim_start_matches('@')
        .to_ascii_lowercase();
    let valid_chars = !normalized.is_empty()
        && normalized.len() <= 32
        && normalized
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && normalized
            .chars()
            .next()
            .map(|c| c.is_ascii_alphanumeric())
            .unwrap_or(false);
    if !valid_chars || matches!(normalized.as_str(), "human" | "system" | "all") {
        return Err(
            "成员 handle 无效：仅支持 1-32 位小写字母、数字、下划线或连字符（不能为 human/system/all）"
                .to_string(),
        );
    }
    agent.handle = normalized.clone();
    if agent.display_name.trim().is_empty() || agent.display_name.trim() == "@" {
        agent.display_name = normalized;
    }
    let is_remote = agent
        .adapter_config
        .get("node_id")
        .and_then(|v| v.as_str())
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    if is_remote {
        if let Ok(Some(room)) = state.hub.db.get_room(&agent.room_id) {
            if room.local_only {
                return Err(
                    "当前工作区已开启「仅本机合规锁」，禁止添加远端成员；如需跨机协作请先关闭合规锁"
                        .to_string(),
                );
            }
        }
    }
    state
        .hub
        .db
        .upsert_agent(&agent)
        .map_err(|e| e.to_string())?;
    let persisted = state
        .hub
        .db
        .get_agent_by_handle(&agent.room_id, &agent.handle)
        .map_err(|e| e.to_string())?
        .unwrap_or(agent);
    state.hub.emit(agora_core::hub::HubEvent::RoomUpdated {
        room_id: persisted.room_id.clone(),
    });
    Ok(persisted)
}

#[tauri::command]
fn cmd_remove_agent(
    state: State<'_, AppState>,
    room_id: String,
    agent_id: String,
) -> Result<(), String> {
    state
        .hub
        .remove_agent(&room_id, &agent_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_reorder_agents(
    state: State<'_, AppState>,
    room_id: String,
    agent_ids: Vec<String>,
) -> Result<(), String> {
    state
        .hub
        .db
        .reorder_agents(&room_id, &agent_ids)
        .map_err(|e| e.to_string())?;
    state.hub.emit(HubEvent::RoomUpdated { room_id });
    Ok(())
}

#[tauri::command]
fn cmd_switch_agent_to_acp(
    state: State<'_, AppState>,
    room_id: String,
    agent_id: String,
    acp_preset: String,
) -> Result<(), String> {
    state.hub.acp.evict_agent(&room_id, &agent_id);
    state
        .hub
        .db
        .switch_agent_to_acp(&room_id, &agent_id, &acp_preset)
        .map_err(|e| e.to_string())?;
    state.hub.emit(HubEvent::RoomUpdated { room_id });
    Ok(())
}

#[tauri::command]
async fn cmd_set_agent_model(
    state: State<'_, AppState>,
    room_id: String,
    agent_id: String,
    model: Option<String>,
    reasoning: Option<String>,
    triggered_from_error_card: Option<bool>,
) -> Result<SetAgentModelResult, String> {
    state
        .hub
        .db
        .update_agent_model(&room_id, &agent_id, model.as_deref(), reasoning.as_deref())
        .map_err(|e| e.to_string())?;

    let mut resumed = false;
    let mut has_pending_turn = false;
    if let Ok(agents) = state.hub.db.list_agents(&room_id) {
        if let Some(agent) = agents.into_iter().find(|a| a.id == agent_id) {
            has_pending_turn = state.hub.has_pending_turn(&room_id, &agent.handle);
            if has_pending_turn {
                let policy = state.hub.db.resolve_room_policy(&room_id);
                let from_card = triggered_from_error_card.unwrap_or(false);
                let should_resume = match policy.on_model_switch_resume {
                    OnModelSwitchResume::AlwaysAuto => true,
                    OnModelSwitchResume::ErrorCardOnly => from_card,
                    OnModelSwitchResume::ManualOnly => false,
                };
                if should_resume {
                    resumed = state
                        .hub
                        .retry_pending_turn(&room_id, &agent.handle)
                        .unwrap_or(false);
                    if resumed {
                        has_pending_turn = false;
                    }
                }
            }
        }
    }

    state.hub.emit(HubEvent::RoomUpdated { room_id });
    Ok(SetAgentModelResult {
        resumed,
        has_pending_turn,
    })
}

#[tauri::command]
fn cmd_get_collab_policy_defaults(state: State<'_, AppState>) -> Result<CollabPolicy, String> {
    state
        .hub
        .db
        .get_collab_policy_defaults()
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_set_collab_policy_defaults(
    state: State<'_, AppState>,
    policy: CollabPolicy,
) -> Result<CollabPolicy, String> {
    state
        .hub
        .db
        .set_collab_policy_defaults(&policy)
        .map_err(|e| e.to_string())?;
    let clean = state
        .hub
        .db
        .get_collab_policy_defaults()
        .map_err(|e| e.to_string())?;
    if let Ok(rooms) = state.hub.db.list_rooms() {
        for r in rooms {
            state.hub.emit(HubEvent::RoomUpdated { room_id: r.id });
        }
    }
    Ok(clean)
}

#[tauri::command]
fn cmd_update_room_policy_overrides(
    state: State<'_, AppState>,
    room_id: String,
    overrides: RoomPolicyOverrides,
) -> Result<CollabPolicy, String> {
    state
        .hub
        .db
        .update_room_policy_overrides(&room_id, &overrides)
        .map_err(|e| e.to_string())?;
    let resolved = state.hub.db.resolve_room_policy(&room_id);
    state.hub.emit(HubEvent::RoomUpdated { room_id });
    Ok(resolved)
}

#[tauri::command]
fn cmd_set_agent_fallback_models(
    state: State<'_, AppState>,
    room_id: String,
    agent_id: String,
    fallback_models: Option<Vec<String>>,
) -> Result<Vec<String>, String> {
    state
        .hub
        .db
        .update_agent_fallback_models(&room_id, &agent_id, fallback_models)
        .map_err(|e| e.to_string())?;
    let effective = state
        .hub
        .db
        .list_agents(&room_id)
        .ok()
        .and_then(|list| list.into_iter().find(|a| a.id == agent_id))
        .map(|a| state.hub.db.resolve_agent_fallbacks(&a))
        .unwrap_or_default();
    state.hub.emit(HubEvent::RoomUpdated { room_id });
    Ok(effective)
}

#[tauri::command]
async fn cmd_retry_pending_turn(
    state: State<'_, AppState>,
    room_id: String,
    agent_handle: String,
) -> Result<bool, String> {
    state
        .hub
        .retry_pending_turn(&room_id, &agent_handle)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_continue_pending_turn(
    state: State<'_, AppState>,
    room_id: String,
    agent_handle: String,
    progress_hint: Option<String>,
    completed_steps: Option<usize>,
) -> Result<bool, String> {
    state
        .hub
        .continue_pending_turn(
            &room_id,
            &agent_handle,
            progress_hint.as_deref(),
            completed_steps,
        )
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_transfer_pending_turn(
    state: State<'_, AppState>,
    room_id: String,
    from_handle: String,
    to_handle: String,
) -> Result<bool, String> {
    state
        .hub
        .transfer_pending_turn(&room_id, &from_handle, &to_handle)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_dismiss_pending_turn(
    state: State<'_, AppState>,
    room_id: String,
    agent_handle: String,
) -> Result<bool, String> {
    state
        .hub
        .dismiss_pending_turn(&room_id, &agent_handle)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_list_agent_models(
    state: State<'_, AppState>,
    room_id: String,
    agent_id: String,
    force_refresh: Option<bool>,
) -> Result<AgentModelsInfo, String> {
    let agent = state
        .hub
        .db
        .list_agents(&room_id)
        .map_err(|e| e.to_string())?
        .into_iter()
        .find(|a| a.id == agent_id)
        .ok_or_else(|| "成员不存在".to_string())?;
    Ok(probe_models_for_agent(&agent, &state.hub.acp, force_refresh.unwrap_or(false)).await)
}

#[tauri::command]
async fn cmd_list_preset_models(
    preset: String,
    force_refresh: Option<bool>,
) -> Result<AgentModelsInfo, String> {
    Ok(probe_models_for_preset(&preset, force_refresh.unwrap_or(false)).await)
}

#[tauri::command]
fn cmd_set_agent_strict_review(
    state: State<'_, AppState>,
    room_id: String,
    agent_id: String,
    strict: bool,
) -> Result<(), String> {
    let agents = state
        .hub
        .db
        .list_agents(&room_id)
        .map_err(|e| e.to_string())?;
    let mut target = agents
        .into_iter()
        .find(|a| a.id == agent_id)
        .ok_or_else(|| "agent not found".to_string())?;
    if let Some(obj) = target.adapter_config.as_object_mut() {
        obj.insert("strict_review".to_string(), serde_json::json!(strict));
    } else {
        target.adapter_config = serde_json::json!({ "strict_review": strict });
    }
    state
        .hub
        .db
        .upsert_agent(&target)
        .map_err(|e| e.to_string())?;
    state.hub.emit(HubEvent::RoomUpdated { room_id });
    Ok(())
}

#[tauri::command]
fn cmd_update_room_context(
    state: State<'_, AppState>,
    room_id: String,
    pinned_context: String,
    rolling_summary: String,
    cold_start_context_limit: i64,
    run_budget_secs: Option<u64>,
    compact_summary: Option<String>,
) -> Result<Room, String> {
    let clamped = cold_start_context_limit.clamp(2, 30);
    let clamped_budget = run_budget_secs.map(|v| if v == 0 { 0 } else { v.clamp(120, 14400) });
    state
        .hub
        .db
        .update_room_context(
            &room_id,
            &pinned_context,
            &rolling_summary,
            clamped,
            clamped_budget,
        )
        .map_err(|e| e.to_string())?;
    if let Some(compact) = compact_summary.as_deref() {
        state
            .hub
            .db
            .update_room_compact_summary(&room_id, compact)
            .map_err(|e| e.to_string())?;
    }
    info!(
        "已更新房间 {room_id} 背景纪要配置（钉选 {} 字，自动纪要 {} 字，新成员冷启动上下文 {} 条，总超时 {}s）",
        pinned_context.chars().count(),
        rolling_summary.chars().count(),
        clamped,
        clamped_budget.unwrap_or(agora_core::models::DEFAULT_RUN_BUDGET_SECS)
    );
    state.hub.emit(agora_core::hub::HubEvent::RoomUpdated {
        room_id: room_id.clone(),
    });
    state
        .hub
        .db
        .get_room(&room_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "room not found".to_string())
}

#[tauri::command]
async fn cmd_compact_room(
    state: State<'_, AppState>,
    room_id: String,
    instruction: Option<String>,
    summarizer_handle: Option<String>,
) -> Result<agora_core::hub::CompactOutcome, String> {
    let hub = Arc::clone(&state.hub);
    hub.compact_room(
        &room_id,
        instruction.as_deref(),
        summarizer_handle.as_deref(),
    )
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_summarize_room_context(
    state: State<'_, AppState>,
    room_id: String,
    summarizer_handle: Option<String>,
) -> Result<agora_core::hub::ContextSummaryOutcome, String> {
    let hub = Arc::clone(&state.hub);
    hub.summarize_room_context(&room_id, summarizer_handle.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_append_room_iron_rule(
    state: State<'_, AppState>,
    room_id: String,
    rule: String,
) -> Result<Room, String> {
    state
        .hub
        .append_room_iron_rule(&room_id, &rule)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_stop_agent(
    state: State<'_, AppState>,
    room_id: String,
    agent_handle: String,
) -> Result<bool, String> {
    state
        .hub
        .stop_agent(&room_id, &agent_handle)
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_cancel_queued_message(
    state: State<'_, AppState>,
    room_id: String,
    queue_id: String,
) -> Result<bool, String> {
    Ok(state.hub.cancel_queued_message(&room_id, &queue_id))
}

#[tauri::command]
async fn cmd_flush_queued_message(
    state: State<'_, AppState>,
    room_id: String,
    queue_id: String,
) -> Result<usize, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.flush_queued_message(&room_id, &queue_id))
        .await
        .map_err(|e| e.to_string())
}

/// Total distinct queued user follow-ups across all rooms; used by the close-window guard.
#[tauri::command]
fn cmd_count_queued_messages(state: State<'_, AppState>) -> usize {
    state.hub.count_all_queued_messages()
}

#[derive(Serialize)]
struct CloseGuardCounts {
    active_runs: usize,
    queued_messages: usize,
}

#[tauri::command]
fn cmd_close_guard_counts(state: State<'_, AppState>) -> CloseGuardCounts {
    CloseGuardCounts {
        active_runs: state.hub.count_active_runs(),
        queued_messages: state.hub.count_all_queued_messages(),
    }
}

#[tauri::command]
async fn cmd_delete_room(state: State<'_, AppState>, room_id: String) -> Result<(), String> {
    if let Some((_, tx)) = state.verify_cancels.lock().await.remove(&room_id) {
        let _ = tx.send(true);
    }
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.delete_room(&room_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_clear_room_messages(state: State<'_, AppState>, room_id: String) -> Result<(), String> {
    state
        .hub
        .clear_room_messages(&room_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_post_message(
    state: State<'_, AppState>,
    room_id: String,
    text: String,
    image_path: Option<String>,
    image_paths: Option<Vec<String>>,
    reply_to_id: Option<String>,
) -> Result<Message, String> {
    let hub = Arc::clone(&state.hub);
    let mut merged_images: Vec<String> = Vec::new();
    if let Some(paths) = image_paths {
        for p in paths {
            let t = p.trim().to_string();
            if !t.is_empty() && !merged_images.contains(&t) {
                merged_images.push(t);
            }
        }
    }
    if let Some(p) = image_path {
        let t = p.trim().to_string();
        if !t.is_empty() && !merged_images.contains(&t) {
            merged_images.insert(0, t);
        }
    }
    tokio::task::spawn_blocking(move || {
        hub.post_human_message_with_images(&room_id, &text, merged_images, reply_to_id)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_set_agent_write_mode(
    state: State<'_, AppState>,
    room_id: String,
    agent_id: String,
    write_mode: WriteMode,
) -> Result<(), String> {
    state
        .hub
        .db
        .update_agent_write_mode(&agent_id, write_mode)
        .map_err(|e| e.to_string())?;
    state.hub.acp.evict_agent(&room_id, &agent_id);
    state.hub.emit(HubEvent::RoomUpdated { room_id });
    Ok(())
}

#[tauri::command]
async fn cmd_approve_plan(
    state: State<'_, AppState>,
    room_id: String,
    msg_id: String,
) -> Result<(), String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.approve_dispatch_plan(&room_id, &msg_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_resolve_decision(
    state: State<'_, AppState>,
    room_id: String,
    msg_id: String,
    choice_id: String,
    custom_note: Option<String>,
) -> Result<(), String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        hub.resolve_decision_card(&room_id, &msg_id, &choice_id, custom_note)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_steer_agent(
    state: State<'_, AppState>,
    room_id: String,
    agent_handle: String,
    instruction: String,
) -> Result<(), String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.steer_agent(&room_id, &agent_handle, &instruction))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_stop_room(state: State<'_, AppState>, room_id: String) -> Result<usize, String> {
    if let Some((_, tx)) = state.verify_cancels.lock().await.remove(&room_id) {
        let _ = tx.send(true);
    }
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.stop_room(&room_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_recall_message(
    state: State<'_, AppState>,
    room_id: String,
    msg_id: String,
) -> Result<Message, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.recall_message(&room_id, &msg_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_delete_message(
    state: State<'_, AppState>,
    room_id: String,
    msg_id: String,
) -> Result<bool, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.delete_message(&room_id, &msg_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_diff_between_checkpoints(
    state: State<'_, AppState>,
    room_id: String,
    before_ref: String,
    after_ref: String,
) -> Result<WorktreeDiff, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        hub.diff_between_checkpoints(&room_id, &before_ref, &after_ref)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_inspect_worktree(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
) -> Result<WorktreeDiff, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.inspect_worktree(&room_id, &worktree_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_precheck_merge(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
) -> Result<MergePrecheck, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.precheck_worktree_merge(&room_id, &worktree_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_merge_worktree(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
    cleanup_after: bool,
    strategy: Option<String>,
) -> Result<MergeOutcome, String> {
    let hub = Arc::clone(&state.hub);
    let strat = MergeStrategy::parse(strategy.as_deref());
    tokio::task::spawn_blocking(move || {
        hub.merge_worktree_with_strategy(&room_id, &worktree_id, cleanup_after, strat)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_sync_worktree_from_main(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
) -> Result<String, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.sync_worktree_from_main(&room_id, &worktree_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_cleanup_worktree(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
) -> Result<String, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.cleanup_worktree_record(&room_id, &worktree_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_inspect_main_repo(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<WorktreeDiff, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.inspect_main_repo(&room_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_list_main_checkpoints(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<Vec<CheckpointInfo>, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.list_main_checkpoints(&room_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_rollback_main_checkpoint(
    state: State<'_, AppState>,
    room_id: String,
    ref_name: String,
) -> Result<String, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.rollback_main_checkpoint(&room_id, &ref_name))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_verify_worktree(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
    skip_start: bool,
) -> Result<Value, String> {
    state
        .hub
        .run_worktree_verify(&room_id, &worktree_id, skip_start)
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_sync_assets(
    state: State<'_, AppState>,
) -> Result<(Vec<SkillRecord>, Vec<McpServerRecord>), String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.sync_local_assets())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_promote_skill_to_shared(
    state: State<'_, AppState>,
    skill_name: String,
    room_id: Option<String>,
) -> Result<SkillRecord, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let repo_path = room_id
            .as_deref()
            .and_then(|rid| hub.db.get_room(rid).ok().flatten())
            .map(|r| r.repo_path);
        let rec = assets::promote_skill_to_shared(&skill_name, repo_path.as_deref())?;
        hub.db.upsert_skill(&rec)?;
        hub.mesh.broadcast_local_skills(repo_path.as_deref());
        hub.emit(HubEvent::NodesUpdated);
        Ok::<_, anyhow::Error>(rec)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_save_distilled_skill(
    state: State<'_, AppState>,
    name: String,
    scope: String,
    markdown: String,
) -> Result<SkillRecord, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let rec = assets::save_distilled_skill(&name, &scope, &markdown)?;
        hub.db.upsert_skill(&rec)?;
        hub.mesh.broadcast_local_skills(None);
        Ok::<_, anyhow::Error>(rec)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

fn mask_mesh_settings(mut s: MeshSettings) -> MeshSettings {
    s.has_relay_auth_key = s
        .relay_auth_key
        .as_deref()
        .map(|k| !k.trim().is_empty())
        .unwrap_or(false)
        || s.has_relay_auth_key;
    s.relay_auth_key = None;
    s.clear_relay_auth_key = false;
    s
}

async fn handle_remote_mcp(hub: Arc<AgoraHub>, msg: Value) -> Option<Value> {
    if let Some(rid) = msg
        .pointer("/params/arguments/room_id")
        .and_then(|v| v.as_str())
    {
        if let Ok(Some(room)) = hub.db.get_room(rid) {
            if room.local_only {
                return Some(serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": msg.get("id").cloned().unwrap_or(Value::Null),
                    "error": {
                        "code": -32003,
                        "message": "目标工作区已开启「仅本机合规锁」，拒绝跨机 MCP 访问"
                    }
                }));
            }
        }
    }
    hub.handle_mcp_jsonrpc_scoped(msg, true).await
}

#[derive(Debug, Clone, Serialize)]
struct MeshInfoPayload {
    bind_addr: String,
    has_master_token: bool,
    self_node: RemoteNodeInfo,
    nodes: Vec<RemoteNodeInfo>,
    exe_path: String,
    lan_addrs: Vec<String>,
    iroh_available: bool,
    iroh_endpoint_id: Option<String>,
    pairing_attempts_left: u32,
    dial_states: Vec<DialStateInfo>,
    authorized_peers: Vec<AuthorizedPeerInfo>,
    settings: MeshSettings,
}

#[tauri::command]
fn cmd_mesh_info(state: State<'_, AppState>) -> MeshInfoPayload {
    let exe_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| "agora-desktop.exe".into());
    let port = extract_port_from_bind(&state.hub.mesh.bind_addr);
    let iroh_info = state.hub.mesh.current_iroh_invite_info();
    MeshInfoPayload {
        bind_addr: state.hub.mesh.bind_addr.clone(),
        has_master_token: !state.hub.mesh.token.is_empty(),
        self_node: state.hub.mesh.self_node_info(),
        nodes: state.hub.mesh.list_nodes(),
        exe_path,
        lan_addrs: detect_lan_ws_endpoints(port),
        iroh_available: state.hub.mesh.iroh_available(),
        iroh_endpoint_id: iroh_info.map(|i| i.id),
        pairing_attempts_left: state.hub.mesh.invite_attempts_left(),
        dial_states: state.hub.mesh.list_dial_states(),
        authorized_peers: state.hub.mesh.list_authorized_peers(),
        settings: mask_mesh_settings(state.hub.mesh.get_mesh_settings()),
    }
}

#[tauri::command]
fn cmd_create_invite_bundle(state: State<'_, AppState>) -> Result<InviteBundle, String> {
    let hub_notify = Arc::clone(&state.hub);
    let hub_mcp = Arc::clone(&state.hub);
    let hub_disp = Arc::clone(&state.hub);
    let mcp_handler = Arc::new(move |msg: Value| handle_remote_mcp(Arc::clone(&hub_mcp), msg));
    let bundle = state
        .hub
        .mesh
        .create_invite_bundle(
            move || hub_notify.emit(HubEvent::NodesUpdated),
            mcp_handler,
            move |frame, reply_tx| hub_disp.handle_incoming_peer_frame(frame, reply_tx),
        )
        .map_err(|e| e.to_string())?;
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(bundle)
}

#[tauri::command]
fn cmd_revoke_invite_code(state: State<'_, AppState>) {
    state.hub.mesh.revoke_invite_codes();
    state.hub.emit(HubEvent::NodesUpdated);
}

#[tauri::command]
fn cmd_parse_invite_code(raw: String) -> ParsedInvitePreview {
    preview_invite(&raw)
}

#[tauri::command]
async fn cmd_connect_with_invite(
    state: State<'_, AppState>,
    raw: String,
    proxy_url: Option<String>,
) -> Result<RemoteNodeProfile, String> {
    let invite = InvitePayload::decode(&raw).map_err(|e| e.to_string())?;
    let pair_code = invite.code.clone();
    let profile = profile_from_invite(&invite, proxy_url).map_err(|e| e.to_string())?;
    state
        .hub
        .db
        .upsert_remote_node_profile(&profile)
        .map_err(|e| e.to_string())?;
    let hub_notify = Arc::clone(&state.hub);
    let hub_mcp = Arc::clone(&state.hub);
    let hub_dispatch = Arc::clone(&state.hub);
    let mcp_handler = Arc::new(move |msg: Value| handle_remote_mcp(Arc::clone(&hub_mcp), msg));
    state.hub.mesh.connect_outbound_peer_with_mcp(
        profile.clone(),
        Some(pair_code),
        None,
        move || hub_notify.emit(HubEvent::NodesUpdated),
        Some(mcp_handler),
        move |frame, reply_tx| hub_dispatch.handle_incoming_peer_frame(frame, reply_tx),
    );
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(mask_remote_node_profile(profile))
}

#[tauri::command]
fn cmd_cancel_peer_dial(state: State<'_, AppState>, node_id: String) -> bool {
    let ok = state.hub.mesh.cancel_peer_dial(&node_id);
    state.hub.emit(HubEvent::NodesUpdated);
    ok
}

#[tauri::command]
fn cmd_disconnect_peer(state: State<'_, AppState>, node_id: String) -> bool {
    let ok = state.hub.mesh.disconnect_peer(&node_id);
    state.hub.emit(HubEvent::NodesUpdated);
    ok
}

#[tauri::command]
async fn cmd_reconnect_peer(state: State<'_, AppState>, node_id: String) -> Result<(), String> {
    if state.hub.mesh.trigger_reconnect_peer(&node_id) {
        return Ok(());
    }
    let profiles = state
        .hub
        .db
        .list_remote_node_profiles()
        .map_err(|e| e.to_string())?;
    let profile = profiles
        .into_iter()
        .find(|p| p.node_id == node_id)
        .ok_or_else(|| format!("未找到节点配置 '{node_id}'，请重新输入邀请口令连接"))?;
    let hub_notify = Arc::clone(&state.hub);
    let hub_mcp = Arc::clone(&state.hub);
    let hub_dispatch = Arc::clone(&state.hub);
    let mcp_handler = Arc::new(move |msg: Value| handle_remote_mcp(Arc::clone(&hub_mcp), msg));
    state.hub.mesh.connect_outbound_peer_with_mcp(
        profile,
        None,
        None,
        move || hub_notify.emit(HubEvent::NodesUpdated),
        Some(mcp_handler),
        move |frame, reply_tx| hub_dispatch.handle_incoming_peer_frame(frame, reply_tx),
    );
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(())
}

#[tauri::command]
fn cmd_revoke_peer_token(state: State<'_, AppState>, node_id: String) -> Result<usize, String> {
    let cnt = state
        .hub
        .mesh
        .revoke_peer_token(&node_id)
        .map_err(|e| e.to_string())?;
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(cnt)
}

#[tauri::command]
fn cmd_get_mesh_settings(state: State<'_, AppState>) -> MeshSettings {
    mask_mesh_settings(state.hub.mesh.get_mesh_settings())
}

#[tauri::command]
fn cmd_update_mesh_settings(
    state: State<'_, AppState>,
    mut settings: MeshSettings,
) -> Result<MeshSettings, String> {
    let existing = state.hub.mesh.get_mesh_settings();
    if settings.clear_relay_auth_key {
        settings.relay_auth_key = None;
    } else if settings
        .relay_auth_key
        .as_deref()
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
    {
        settings.relay_auth_key = existing.relay_auth_key;
    }
    settings.clear_relay_auth_key = false;

    if settings.relay_mode == "custom" {
        if let Some(ref raw) = settings.custom_relay_url {
            if !raw.trim().is_empty() {
                settings.custom_relay_url =
                    Some(validate_relay_url(raw).map_err(|e| e.to_string())?);
            } else {
                settings.custom_relay_url = None;
            }
        }
    }
    if !matches!(
        settings.routing_policy.as_str(),
        "auto" | "relay_only" | "iroh_only" | "lan_only"
    ) {
        settings.routing_policy = "auto".to_string();
    }
    state
        .hub
        .db
        .save_mesh_settings(&settings)
        .map_err(|e| e.to_string())?;

    if settings.iroh_enabled
        && !matches!(settings.routing_policy.as_str(), "lan_only" | "relay_only")
    {
        let hn = Arc::clone(&state.hub);
        let hm = Arc::clone(&state.hub);
        let hd = Arc::clone(&state.hub);
        let mcp_h = Arc::new(move |msg: Value| handle_remote_mcp(Arc::clone(&hm), msg));
        state.hub.mesh.start_iroh_background(
            move || hn.emit(HubEvent::NodesUpdated),
            mcp_h,
            move |frame, reply_tx| hd.handle_incoming_peer_frame(frame, reply_tx),
        );
    } else {
        state.hub.mesh.stop_iroh_background();
    }

    if settings.relay_mode == "custom"
        && settings.custom_relay_url.is_some()
        && matches!(settings.routing_policy.as_str(), "auto" | "relay_only")
    {
        let hn = Arc::clone(&state.hub);
        let hm = Arc::clone(&state.hub);
        let hd = Arc::clone(&state.hub);
        let mcp_h = Arc::new(move |msg: Value| handle_remote_mcp(Arc::clone(&hm), msg));
        state.hub.mesh.ensure_persistent_relay_host(
            move || hn.emit(HubEvent::NodesUpdated),
            mcp_h,
            move |frame, reply_tx| hd.handle_incoming_peer_frame(frame, reply_tx),
        );
    } else {
        state.hub.mesh.stop_persistent_relay_host();
    }

    state.hub.emit(HubEvent::NodesUpdated);
    Ok(mask_mesh_settings(settings))
}

#[tauri::command]
fn cmd_check_insecure_ws(url: String) -> bool {
    is_insecure_public_ws(&url)
}

#[tauri::command]
async fn cmd_connect_peer(
    state: State<'_, AppState>,
    node_id: String,
    pair_code: Option<String>,
    peer_token: Option<String>,
) -> Result<(), String> {
    let profiles = state
        .hub
        .db
        .list_remote_node_profiles()
        .map_err(|e| e.to_string())?;
    let profile = profiles
        .into_iter()
        .find(|p| p.node_id == node_id)
        .ok_or_else(|| format!("node profile '{node_id}' not found"))?;
    let hub_notify = Arc::clone(&state.hub);
    let hub_mcp = Arc::clone(&state.hub);
    let hub_dispatch = Arc::clone(&state.hub);
    let mcp_handler = Arc::new(move |msg: Value| handle_remote_mcp(Arc::clone(&hub_mcp), msg));
    state.hub.mesh.connect_outbound_peer_with_mcp(
        profile,
        pair_code.filter(|s| !s.trim().is_empty()),
        peer_token.filter(|s| !s.trim().is_empty()),
        move || {
            hub_notify.emit(HubEvent::NodesUpdated);
        },
        Some(mcp_handler),
        move |frame, reply_tx| {
            hub_dispatch.handle_incoming_peer_frame(frame, reply_tx);
        },
    );
    Ok(())
}

#[tauri::command]
async fn cmd_detect_harnesses() -> Vec<DetectedHarness> {
    tokio::task::spawn_blocking(detect_installed_harnesses)
        .await
        .unwrap_or_default()
}

#[tauri::command]
fn cmd_generate_ide_mcp_config(client_handle: String) -> String {
    let handle = client_handle.trim().to_ascii_lowercase();
    let handle = if handle.is_empty() { "agy".to_string() } else { handle };
    let exe_path = std::env::current_exe()
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| "agora-desktop".into());
    serde_json::to_string_pretty(&serde_json::json!({
        "mcpServers": {
            "agora": {
                "command": exe_path,
                "args": ["--mcp-bridge", "--handle", handle]
            }
        }
    }))
    .unwrap_or_default()
}

#[tauri::command]
fn cmd_set_room_local_only(
    state: State<'_, AppState>,
    room_id: String,
    local_only: bool,
) -> Result<Room, String> {
    state
        .hub
        .db
        .set_room_local_only(&room_id, local_only)
        .map_err(|e| e.to_string())?;
    state.hub.emit(HubEvent::RoomUpdated {
        room_id: room_id.clone(),
    });
    state
        .hub
        .db
        .get_room(&room_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "room not found".to_string())
}

#[tauri::command]
fn cmd_create_pairing_code(state: State<'_, AppState>) -> PairingCodeInfo {
    state.hub.mesh.create_pairing_code()
}

fn mask_remote_node_profile(mut p: RemoteNodeProfile) -> RemoteNodeProfile {
    p.relay_secret = None;
    p
}

#[tauri::command]
fn cmd_list_remote_node_profiles(
    state: State<'_, AppState>,
) -> Result<Vec<RemoteNodeProfile>, String> {
    state
        .hub
        .db
        .list_remote_node_profiles()
        .map(|list| list.into_iter().map(mask_remote_node_profile).collect())
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_upsert_remote_node_profile(
    state: State<'_, AppState>,
    profile: RemoteNodeProfile,
) -> Result<RemoteNodeProfile, String> {
    state
        .hub
        .db
        .upsert_remote_node_profile(&profile)
        .map_err(|e| e.to_string())?;
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(mask_remote_node_profile(profile))
}

#[tauri::command]
fn cmd_delete_remote_node_profile(
    state: State<'_, AppState>,
    node_id: String,
) -> Result<(), String> {
    state
        .hub
        .db
        .delete_remote_node_profile(&node_id)
        .map_err(|e| e.to_string())?;
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(())
}

#[tauri::command]
fn cmd_list_remote_diffs(
    state: State<'_, AppState>,
    room_id: String,
) -> Vec<RemoteDiffRecord> {
    state.hub.mesh.list_remote_diffs(&room_id)
}

#[tauri::command]
async fn cmd_apply_remote_patch(
    state: State<'_, AppState>,
    room_id: String,
    patch_bundle: String,
) -> Result<String, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let room = hub
            .db
            .get_room(&room_id)?
            .ok_or_else(|| anyhow::anyhow!("room not found"))?;
        apply_remote_patch(&room.repo_path, &patch_bundle)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_detect_verify_command(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<Option<String>, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let room = hub
            .db
            .get_room(&room_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "room not found".to_string())?;
        if room.repo_path.trim().is_empty() {
            return Ok(None);
        }
        Ok(worktree::detect_default_verify_command(&room.repo_path))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn cmd_update_room_verify_command(
    state: State<'_, AppState>,
    room_id: String,
    command: String,
) -> Result<(), String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.db.update_room_verify_command(&room_id, &command))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_run_verify_command(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: Option<String>,
    command: String,
    timeout_secs: Option<u64>,
) -> Result<VerifyResult, String> {
    let hub = Arc::clone(&state.hub);
    let room_id_lookup = room_id.clone();
    let wt_id_lookup = worktree_id.clone();
    let work_dir = tokio::task::spawn_blocking(move || -> Result<PathBuf, String> {
        let room = hub
            .db
            .get_room(&room_id_lookup)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "room not found".to_string())?;
        if room.repo_path.trim().is_empty() {
            return Err("discussion room has no bound local directory".to_string());
        }
        if let Some(wt_id) = wt_id_lookup.filter(|s| !s.trim().is_empty() && s != "main") {
            let wt = hub
                .db
                .list_worktrees(&room_id_lookup)
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|w| w.id == wt_id)
                .ok_or_else(|| "worktree not found".to_string())?;
            Ok(PathBuf::from(wt.worktree_path))
        } else {
            Ok(PathBuf::from(room.repo_path))
        }
    })
    .await
    .map_err(|e| e.to_string())??;

    let my_gen = state
        .verify_gen
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        + 1;
    let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
    {
        let mut map = state.verify_cancels.lock().await;
        if let Some((_, prev_tx)) = map.insert(room_id.clone(), (my_gen, cancel_tx)) {
            let _ = prev_tx.send(true);
        }
    }

    tracing::info!(
        target: "agora_core::git",
        "运行本地验证命令 (room={}, dir={}, cmd={})",
        room_id,
        work_dir.display(),
        command.trim()
    );
    let res = worktree::run_verify_command(
        work_dir,
        command,
        timeout_secs.unwrap_or(180),
        cancel_rx,
    )
    .await
    .map_err(|e| e.to_string());

    {
        let mut map = state.verify_cancels.lock().await;
        if map.get(&room_id).map(|(g, _)| *g) == Some(my_gen) {
            map.remove(&room_id);
        }
    }

    if let Ok(ref r) = res {
        if r.passed {
            tracing::info!(
                target: "agora_core::git",
                "本地验证通过 ({}ms): {}",
                r.duration_ms,
                r.command
            );
        } else if r.cancelled {
            tracing::warn!(target: "agora_core::git", "本地验证已手动中止: {}", r.command);
        } else {
            tracing::warn!(
                target: "agora_core::git",
                "本地验证失败 (exit={}, timed_out={}, {}ms): {}",
                r.exit_code,
                r.timed_out,
                r.duration_ms,
                r.command
            );
        }
    }
    res
}

#[tauri::command]
async fn cmd_cancel_verify_command(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<bool, String> {
    let mut map = state.verify_cancels.lock().await;
    if let Some((_, tx)) = map.remove(&room_id) {
        let _ = tx.send(true);
        Ok(true)
    } else {
        Ok(false)
    }
}

#[tauri::command]
async fn cmd_list_artifacts(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<Vec<Artifact>, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.db.list_artifacts(&room_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_list_artifact_revisions(
    state: State<'_, AppState>,
    artifact_id: String,
) -> Result<Vec<ArtifactRevision>, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.db.list_artifact_revisions(&artifact_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_create_artifact(
    state: State<'_, AppState>,
    room_id: String,
    title: String,
    kind: String,
    content: String,
    author_handle: String,
    source_msg_id: Option<String>,
    note: Option<String>,
) -> Result<Artifact, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        hub.db.create_artifact(
            &room_id,
            &title,
            &kind,
            &content,
            &author_handle,
            source_msg_id.as_deref(),
            note.as_deref().unwrap_or(""),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_append_artifact_revision(
    state: State<'_, AppState>,
    artifact_id: String,
    content: String,
    author_handle: String,
    source_msg_id: Option<String>,
    note: Option<String>,
) -> Result<Artifact, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        hub.db.append_artifact_revision(
            &artifact_id,
            &content,
            &author_handle,
            source_msg_id.as_deref(),
            note.as_deref().unwrap_or(""),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_update_artifact_meta(
    state: State<'_, AppState>,
    artifact_id: String,
    title: Option<String>,
    pinned: Option<bool>,
    active_version: Option<i64>,
) -> Result<(), String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        hub.db
            .update_artifact_meta(&artifact_id, title.as_deref(), pinned, active_version)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_delete_artifact(
    state: State<'_, AppState>,
    artifact_id: String,
) -> Result<(), String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || hub.db.delete_artifact(&artifact_id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_list_checkpoints(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
) -> Result<Vec<CheckpointInfo>, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let wt = hub
            .db
            .list_worktrees(&room_id)
            .map_err(|e| e.to_string())?
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| "worktree not found".to_string())?;
        worktree::list_checkpoints(&wt.worktree_path, &wt.id).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn cmd_rollback_checkpoint(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
    ref_name: String,
) -> Result<String, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let room = hub.db.get_room(&room_id)?;
        let wt = hub
            .db
            .list_worktrees(&room_id)?
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| anyhow::anyhow!("worktree not found"))?;
        let env_files = room
            .map(|r| r.worktree_env_files)
            .unwrap_or_default();
        let res = worktree::rollback_checkpoint_preserving(
            &wt.worktree_path,
            &ref_name,
            &env_files,
        )?;
        hub.emit(HubEvent::WorktreeUpdated { room_id });
        Ok::<_, anyhow::Error>(res)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_rollback_file(
    state: State<'_, AppState>,
    room_id: String,
    worktree_id: String,
    ref_name: String,
    rel_path: String,
) -> Result<String, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let wt = hub
            .db
            .list_worktrees(&room_id)?
            .into_iter()
            .find(|w| w.id == worktree_id)
            .ok_or_else(|| anyhow::anyhow!("worktree not found"))?;
        let res = worktree::rollback_file_from_checkpoint(&wt.worktree_path, &ref_name, &rel_path)?;
        hub.emit(HubEvent::WorktreeUpdated { room_id });
        Ok::<_, anyhow::Error>(res)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_request_auto_rebase(
    state: State<'_, AppState>,
    room_id: String,
    agent_handle: String,
    base_branch: String,
    conflicted_files: Vec<String>,
) -> Result<Message, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let files = if conflicted_files.is_empty() {
            "相关冲突文件".to_string()
        } else {
            conflicted_files.join(", ")
        };
        let prompt = format!(
            "@{agent_handle} 合并预检发现与 {base_branch} 存在冲突（{files}）。请在当前 Worktree 中执行 `git rebase {base_branch}`，谨慎解决冲突并跑通测试后汇报。"
        );
        hub.post_human_message(&room_id, &prompt, None)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_distill_room_skill(
    state: State<'_, AppState>,
    room_id: String,
) -> Result<(String, String), String> {
    state
        .hub
        .build_room_skill_draft(&room_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_distill_room_skill_ai(
    state: State<'_, AppState>,
    room_id: String,
    topic: Option<String>,
    summarizer_handle: Option<String>,
) -> Result<agora_core::hub::DistillSkillOutcome, String> {
    let hub = Arc::clone(&state.hub);
    hub.distill_room_skill_ai(&room_id, topic.as_deref(), summarizer_handle.as_deref())
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_read_skill_content(
    state: State<'_, AppState>,
    name: String,
    room_id: Option<String>,
) -> Result<String, String> {
    let repo_path = room_id
        .as_deref()
        .and_then(|rid| state.hub.db.get_room(rid).ok().flatten())
        .map(|r| r.repo_path);
    assets::read_local_skill_content(&name, repo_path.as_deref()).map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_list_cross_machine_skill_diffs(
    state: State<'_, AppState>,
    room_id: Option<String>,
) -> Result<Vec<SkillDiffItem>, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let remote_skills = hub.mesh.list_remote_skills();
        if remote_skills.is_empty() {
            return Ok(Vec::new());
        }
        let repo_path = room_id
            .as_deref()
            .and_then(|rid| hub.db.get_room(rid).ok().flatten())
            .map(|r| r.repo_path);
        let self_info = hub.mesh.self_node_info();
        let local_manifest =
            assets::build_local_skill_manifest(repo_path.as_deref(), &self_info.node_name);
        let mut all_diffs = Vec::new();
        for (remote_id, remote_name, rskills) in remote_skills {
            all_diffs.extend(assets::compute_skill_diff(
                &local_manifest,
                &remote_id,
                &remote_name,
                &rskills,
            ));
        }
        Ok(all_diffs)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn cmd_compare_remote_skill(
    state: State<'_, AppState>,
    node_id: String,
    skill_name: String,
    room_id: Option<String>,
) -> Result<SkillCompareResult, String> {
    let room_opt = room_id
        .as_deref()
        .and_then(|rid| state.hub.db.get_room(rid).ok().flatten());
    if room_opt.as_ref().map(|r| r.local_only).unwrap_or(false) {
        return Err("当前工作区已开启「仅本机合规锁」，禁止对比并拉取远端 Skill".to_string());
    }
    let repo_path = room_opt.map(|r| r.repo_path);
    let local_content =
        assets::read_local_skill_content(&skill_name, repo_path.as_deref()).unwrap_or_default();
    let (remote_content, _) = state
        .hub
        .mesh
        .fetch_remote_skill(&node_id, &skill_name)
        .await
        .map_err(|e| e.to_string())?;
    let remote_name = state
        .hub
        .mesh
        .list_nodes()
        .into_iter()
        .find(|n| n.node_id == node_id)
        .map(|n| n.node_name)
        .unwrap_or_else(|| node_id.clone());
    let local_name = state.hub.mesh.self_node_info().node_name;
    let unified_diff = assets::generate_skill_unified_diff(
        &skill_name,
        &local_name,
        &local_content,
        &remote_name,
        &remote_content,
    );
    Ok(SkillCompareResult {
        name: skill_name,
        remote_node_id: node_id,
        remote_node_name: remote_name,
        local_content,
        remote_content,
        unified_diff,
    })
}

#[tauri::command]
async fn cmd_pull_remote_skill(
    state: State<'_, AppState>,
    node_id: String,
    skill_name: String,
    merged_content: Option<String>,
    room_id: Option<String>,
) -> Result<SkillRecord, String> {
    if let Some(rid) = room_id.as_deref() {
        if let Ok(Some(room)) = state.hub.db.get_room(rid) {
            if room.local_only {
                return Err("当前工作区已开启「仅本机合规锁」，禁止从远端拉取 Skill".to_string());
            }
        }
    }
    let content = match merged_content {
        Some(c) if !c.trim().is_empty() => c,
        _ => {
            let (remote_c, _) = state
                .hub
                .mesh
                .fetch_remote_skill(&node_id, &skill_name)
                .await
                .map_err(|e| e.to_string())?;
            remote_c
        }
    };
    let rec = assets::save_distilled_skill(&skill_name, "shared", &content)
        .map_err(|e| e.to_string())?;
    state.hub.db.upsert_skill(&rec).map_err(|e| e.to_string())?;
    state.hub.mesh.broadcast_local_skills(None);
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(rec)
}

#[tauri::command]
fn cmd_push_local_skill(
    state: State<'_, AppState>,
    node_id: String,
    skill_name: String,
    room_id: Option<String>,
) -> Result<String, String> {
    let room_opt = room_id
        .as_deref()
        .and_then(|rid| state.hub.db.get_room(rid).ok().flatten());
    if room_opt.as_ref().map(|r| r.local_only).unwrap_or(false) {
        return Err("当前工作区已开启「仅本机合规锁」，禁止跨机推送 Skill".to_string());
    }
    let repo_path = room_opt.map(|r| r.repo_path);
    let content = assets::read_local_skill_content(&skill_name, repo_path.as_deref())
        .map_err(|e| e.to_string())?;
    if assets::parse_skill_node_scope(&content).is_some() {
        return Err("该 Skill 已标记为本机专属（node_scope），禁止跨机推送".to_string());
    }
    state
        .hub
        .mesh
        .push_skill_to_peer(&node_id, &skill_name, &content, "shared")
        .map_err(|e| e.to_string())?;
    Ok(format!("已将共享 Skill '{skill_name}' 推送至远端节点"))
}

#[tauri::command]
fn cmd_set_skill_node_scope(
    state: State<'_, AppState>,
    skill_name: String,
    room_id: Option<String>,
    node_exclusive: bool,
) -> Result<String, String> {
    let repo_path = room_id
        .as_deref()
        .and_then(|rid| state.hub.db.get_room(rid).ok().flatten())
        .map(|r| r.repo_path);
    let self_name = state.hub.mesh.self_node_info().node_name;
    let scope_opt = if node_exclusive {
        Some(self_name.as_str())
    } else {
        None
    };
    assets::set_skill_node_scope(&skill_name, repo_path.as_deref(), scope_opt)
        .map_err(|e| e.to_string())?;
    state.hub.mesh.broadcast_local_skills(repo_path.as_deref());
    state.hub.emit(HubEvent::NodesUpdated);
    if node_exclusive {
        Ok(format!("已将 '{skill_name}' 标记为本机专属（{self_name}）"))
    } else {
        Ok(format!("已将 '{skill_name}' 恢复为跨机共享"))
    }
}

#[derive(Debug, Clone, Serialize)]
struct RemoteNodeMcpCatalog {
    node_id: String,
    node_name: String,
    entries: Vec<RemoteMcpCatalogEntry>,
    templates: Vec<StatelessMcpTemplate>,
}

#[derive(Debug, Clone, Serialize)]
struct McpGatewaySnapshot {
    local_servers: Vec<LocalMcpServerStatus>,
    remote_nodes: Vec<RemoteNodeMcpCatalog>,
}

#[tauri::command]
async fn cmd_mcp_gateway_snapshot(state: State<'_, AppState>) -> Result<McpGatewaySnapshot, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        hub.mesh.mcp_gateway.reload_local_servers();
        let local_servers = hub.mesh.mcp_gateway.list_local_status();
        let remote_nodes = hub
            .mesh
            .list_remote_mcp_catalogs()
            .into_iter()
            .map(|(node_id, node_name, entries, templates)| RemoteNodeMcpCatalog {
                node_id,
                node_name,
                entries,
                templates,
            })
            .collect();
        McpGatewaySnapshot {
            local_servers,
            remote_nodes,
        }
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_mcp_toggle_expose(
    state: State<'_, AppState>,
    server_id: String,
    exposed: bool,
) -> Result<String, String> {
    state.hub.mesh.mcp_gateway.set_exposed(&server_id, exposed);
    state.hub.mesh.broadcast_mcp_catalog();
    state.hub.emit(HubEvent::NodesUpdated);
    if exposed {
        Ok(format!("已将本机 MCP '{server_id}' 加入跨机代理白名单"))
    } else {
        Ok(format!("已取消本机 MCP '{server_id}' 的跨机代理权限"))
    }
}

#[tauri::command]
async fn cmd_mcp_probe_server(
    state: State<'_, AppState>,
    server_id: String,
) -> Result<Vec<McpToolSchema>, String> {
    let tools = state
        .hub
        .mesh
        .mcp_gateway
        .probe_server_tools(&server_id)
        .await
        .map_err(|e| e.to_string())?;
    state.hub.mesh.broadcast_mcp_catalog();
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(tools)
}

#[tauri::command]
async fn cmd_mcp_proxy_call(
    state: State<'_, AppState>,
    target_node_id: String,
    server_id: String,
    tool_name: String,
    arguments: Value,
    room_id: Option<String>,
) -> Result<Value, String> {
    let is_local =
        target_node_id == "local" || target_node_id == state.hub.mesh.self_node_info().node_id;
    if !is_local {
        if let Some(rid) = room_id.as_deref() {
            if let Ok(Some(room)) = state.hub.db.get_room(rid) {
                if room.local_only {
                    return Err("当前工作区已开启「仅本机合规锁」，禁止跨机调用远端 MCP".to_string());
                }
            }
        }
    }
    if is_local {
        state
            .hub
            .mesh
            .mcp_gateway
            .call_local_tool(&server_id, &tool_name, arguments, false)
            .await
            .map_err(|e| e.to_string())
    } else {
        state
            .hub
            .mesh
            .call_remote_mcp_tool(&target_node_id, &server_id, &tool_name, arguments)
            .await
            .map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn cmd_mcp_import_template(
    state: State<'_, AppState>,
    template: StatelessMcpTemplate,
    env_values: std::collections::HashMap<String, String>,
) -> Result<String, String> {
    let msg = state
        .hub
        .mesh
        .mcp_gateway
        .import_stateless_template(&template, env_values)
        .map_err(|e| e.to_string())?;
    state.hub.mesh.broadcast_mcp_catalog();
    state.hub.emit(HubEvent::NodesUpdated);
    Ok(msg)
}

#[tauri::command]
async fn cmd_detect_gui_ides() -> Vec<DetectedGuiIde> {
    tokio::task::spawn_blocking(assets::detect_gui_ides)
        .await
        .unwrap_or_default()
}

#[tauri::command]
async fn cmd_inject_gui_ide(
    state: State<'_, AppState>,
    ide_id: String,
    room_id: Option<String>,
) -> Result<String, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "agora-desktop.exe".to_string());
        let msg = assets::inject_gui_ide_mcp(&ide_id, &exe)?;
        if let Some(rid) = room_id {
            if hub.db.get_agent_by_handle(&rid, &ide_id)?.is_none() {
                hub.db.upsert_agent(&Agent {
                    id: new_id(),
                    room_id: rid.clone(),
                    handle: ide_id.clone(),
                    display_name: ide_id.to_uppercase(),
                    adapter_type: adapter::MCP_CLIENT.into(),
                    model: None,
                    reasoning: None,
                    write_mode: WriteMode::ReadOnly,
                    system_prompt: String::new(),
                    external_session_id: None,
                    adapter_config: serde_json::json!({ "client": ide_id }),
                    capabilities: serde_json::json!({ "kind": "gui", "mcp_client": true }),
                    status: AgentStatus::Idle,
                    last_seen_seq: 0,
                    fallback_models: None,
                })?;
                hub.emit(HubEvent::RoomUpdated { room_id: rid });
            }
        }
        Ok::<_, anyhow::Error>(msg)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_inject_all_gui_ides(
    state: State<'_, AppState>,
    room_id: Option<String>,
) -> Result<Vec<String>, String> {
    let hub = Arc::clone(&state.hub);
    tokio::task::spawn_blocking(move || {
        let exe = std::env::current_exe()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_else(|_| "agora-desktop.exe".to_string());
        let detected = assets::detect_gui_ides();
        let names = assets::inject_all_detected_gui_ides(&exe)?;
        if let Some(rid) = room_id {
            for ide in detected.into_iter().filter(|i| i.detected) {
                if hub.db.get_agent_by_handle(&rid, &ide.id)?.is_none() {
                    hub.db.upsert_agent(&Agent {
                        id: new_id(),
                        room_id: rid.clone(),
                        handle: ide.id.clone(),
                        display_name: ide.display_name.clone(),
                        adapter_type: adapter::MCP_CLIENT.into(),
                        model: None,
                        reasoning: None,
                        write_mode: WriteMode::ReadOnly,
                        system_prompt: String::new(),
                        external_session_id: None,
                        adapter_config: serde_json::json!({ "client": ide.id }),
                        capabilities: serde_json::json!({ "kind": "gui", "mcp_client": true }),
                        status: AgentStatus::Idle,
                        last_seen_seq: 0,
                        fallback_models: None,
                    })?;
                }
            }
            hub.emit(HubEvent::RoomUpdated { room_id: rid });
        }
        Ok::<_, anyhow::Error>(names)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
fn cmd_save_pasted_image(bytes: Vec<u8>) -> Result<String, String> {
    // Name the file by its real format, not a hard-coded `.png`: pasted JPEG
    // screenshots were previously saved as `.png` files, which then mislabeled
    // the image as `image/png` and made the model reject it with `-32602`.
    let ext = match image_mime_from_bytes(&bytes) {
        Some("image/png") => "png",
        Some("image/jpeg") => "jpg",
        Some("image/webp") => "webp",
        Some("image/gif") => "gif",
        _ => return Err("unsupported image format".to_string()),
    };
    let path = std::env::temp_dir().join(format!("agora_paste_{}.{}", new_id(), ext));
    std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
    Ok(path.to_string_lossy().to_string())
}

fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[tauri::command]
async fn cmd_read_image_data_url(path: String) -> Result<String, String> {
    tokio::task::spawn_blocking(move || {
        let p = std::path::Path::new(&path);
        let meta = std::fs::metadata(p).map_err(|e| e.to_string())?;
        if meta.len() > 8 * 1024 * 1024 {
            return Err("image exceeds 8MB preview limit".to_string());
        }
        let bytes = std::fs::read(p).map_err(|e| e.to_string())?;
        let mime = image_mime_from_bytes(&bytes)
            .ok_or_else(|| "unsupported image format".to_string())?;
        Ok(format!("data:{mime};base64,{}", encode_base64(&bytes)))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn cmd_list_logs(state: State<'_, AppState>, limit: Option<usize>) -> Vec<LogEntry> {
    state.log_bus.list(limit.unwrap_or(500))
}

#[tauri::command]
fn cmd_clear_logs(state: State<'_, AppState>) -> Result<(), String> {
    state.log_bus.clear();
    Ok(())
}

#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn cmd_record_client_log(
    state: State<'_, AppState>,
    id: Option<String>,
    level: String,
    category: String,
    source: String,
    title: String,
    detail: Option<String>,
    room_id: Option<String>,
    duration_ms: Option<u64>,
) -> Result<LogEntry, String> {
    let bus = Arc::clone(&state.log_bus);
    tokio::task::spawn_blocking(move || {
        bus.record(
            LogEntry {
                id: id.filter(|s| !s.trim().is_empty()).unwrap_or_else(new_id),
                ts: now_ms(),
                level,
                category,
                source,
                title,
                detail,
                room_id,
                duration_ms,
            },
            false,
        )
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
async fn cmd_open_log_dir(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<String, String> {
    let dir = state.log_bus.log_dir().to_path_buf();
    let dir_str = tokio::task::spawn_blocking(move || {
        let _ = std::fs::create_dir_all(&dir);
        dir.to_string_lossy().to_string()
    })
    .await
    .map_err(|e| e.to_string())?;
    app.opener()
        .open_path(&dir_str, None::<&str>)
        .map_err(|e| format!("无法打开日志目录: {e}"))?;
    Ok(dir_str)
}

#[tauri::command]
async fn cmd_export_diagnostic_bundle(state: State<'_, AppState>) -> Result<String, String> {
    let log_bus = Arc::clone(&state.log_bus);
    let hub = Arc::clone(&state.hub);
    let pipe = state.pipe_name.clone();
    tokio::task::spawn_blocking(move || {
        let rooms = hub.db.list_rooms().unwrap_or_default();
        let mesh_nodes = hub.mesh.list_nodes();
        let meta = serde_json::json!({
            "app_version": env!("CARGO_PKG_VERSION"),
            "pipe_name": pipe,
            "rooms_count": rooms.len(),
            "rooms": rooms.iter().map(|r| serde_json::json!({
                "id": r.id,
                "name": r.name,
                "collab_mode": r.collab_mode.as_str(),
                "status": r.status.as_str(),
                "local_only": r.local_only,
                "has_repo": !r.repo_path.is_empty(),
            })).collect::<Vec<_>>(),
            "mesh_bind_addr": hub.mesh.bind_addr,
            "mesh_online_nodes": mesh_nodes.iter().filter(|n| n.online).count(),
            "mesh_nodes": mesh_nodes.iter().map(|n| serde_json::json!({
                "node_id": n.node_id,
                "node_name": n.node_name,
                "os": n.os,
                "online": n.online,
            })).collect::<Vec<_>>(),
        });
        let path = log_bus.export_diagnostic_bundle(meta)?;
        Ok::<_, anyhow::Error>(path.to_string_lossy().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let db_path = default_db_path();
    let log_dir = db_path
        .parent()
        .map(|p| p.join("logs"))
        .unwrap_or_else(|| PathBuf::from("logs"));
    let _ = std::fs::create_dir_all(&log_dir);
    let log_bus = LogBus::new(log_dir);

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,agora_core=debug"));
    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(LogBusLayer::new(Arc::clone(&log_bus)))
        .with(tracing_subscriber::fmt::layer().with_ansi(false))
        .try_init();

    let db = Arc::new(Db::open(&db_path).expect("failed to open Agora SQLite DB"));
    let hub = AgoraHub::new(db);
    log_bus.attach_events(hub.events.clone());
    let pipe = ipc::pipe_name();

    let hub_for_ipc = Arc::clone(&hub);
    let pipe_for_ipc = pipe.clone();
    let hub_for_mesh = Arc::clone(&hub);
    let hub_for_events = Arc::clone(&hub);

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(AppState {
            hub,
            log_bus,
            pipe_name: pipe,
            verify_cancels: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
            verify_gen: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        })
        .setup(move |app| {
            // 1. Start local IPC MCP Server (Windows Named Pipe / Unix Socket)
            {
                let h = Arc::clone(&hub_for_ipc);
                let p = pipe_for_ipc.clone();
                tauri::async_runtime::spawn(async move {
                    info!("starting Agora local IPC MCP server on {p}");
                    let handler = Arc::new(move |msg: Value| {
                        let hub = Arc::clone(&h);
                        async move { hub.handle_mcp_jsonrpc(msg).await }
                    });
                    if let Err(e) = ipc::serve_named_pipe(p, handler).await {
                        tracing::error!("local ipc server exited: {e:#}");
                    }
                });
            }

            // 2. Start symmetric cross-machine Mesh server (LAN WS + Route B iroh background)
            {
                let h = Arc::clone(&hub_for_mesh);
                let mesh = Arc::clone(&h.mesh);
                tauri::async_runtime::spawn(async move {
                    let h_notify = Arc::clone(&h);
                    let h_mcp = Arc::clone(&h);
                    let h_disp = Arc::clone(&h);
                    let mcp_handler =
                        Arc::new(move |msg: Value| handle_remote_mcp(Arc::clone(&h_mcp), msg));
                    // Start Route B (`iroh` P2P) endpoint lazily in background (if enabled)
                    {
                        let hn = Arc::clone(&h_notify);
                        let hd = Arc::clone(&h_disp);
                        let hm = Arc::clone(&mcp_handler);
                        mesh.start_iroh_background(
                            move || hn.emit(HubEvent::NodesUpdated),
                            hm,
                            move |frame, reply_tx| hd.handle_incoming_peer_frame(frame, reply_tx),
                        );
                    }
                    // Start persistent Route A (`agora-relay`) host listener if configured
                    {
                        let hn = Arc::clone(&h_notify);
                        let hd = Arc::clone(&h_disp);
                        let hm = Arc::clone(&mcp_handler);
                        mesh.ensure_persistent_relay_host(
                            move || hn.emit(HubEvent::NodesUpdated),
                            hm,
                            move |frame, reply_tx| hd.handle_incoming_peer_frame(frame, reply_tx),
                        );
                    }
                    // Auto-reconnect saved outbound peer profiles with `auto_connect = true`
                    if let Ok(saved_profiles) = h.db.list_remote_node_profiles() {
                        for prof in saved_profiles {
                            if prof.enabled && prof.auto_connect {
                                let hn = Arc::clone(&h_notify);
                                let hd = Arc::clone(&h_disp);
                                let hm = Arc::clone(&mcp_handler);
                                mesh.connect_outbound_peer_with_mcp(
                                    prof,
                                    None,
                                    None,
                                    move || hn.emit(HubEvent::NodesUpdated),
                                    Some(hm),
                                    move |frame, reply_tx| {
                                        hd.handle_incoming_peer_frame(frame, reply_tx)
                                    },
                                );
                            }
                        }
                    }
                    if let Err(e) = mesh
                        .serve(
                            move || {
                                h_notify.emit(HubEvent::NodesUpdated);
                            },
                            mcp_handler,
                            move |frame, reply_tx| {
                                h_disp.handle_incoming_peer_frame(frame, reply_tx);
                            },
                        )
                        .await
                    {
                        tracing::error!("mesh ws server exited: {e:#}");
                    }
                });
            }

            // 3. Forward HubEvents to the frontend window (survive Lagged bursts!)
            let app_handle = app.handle().clone();
            let mut rx = hub_for_events.events.subscribe();
            tauri::async_runtime::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            let _ = app_handle.emit("agora://event", &ev);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                            tracing::warn!("UI event forwarder lagged by {skipped} events; requesting resync");
                            let _ = app_handle.emit("agora://event", &HubEvent::NodesUpdated);
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            });

            Ok(())
        })
        .on_window_event(|window, event| {
            // Only clean up child processes once the window is actually Destroyed (so cancelling
            // the frontend close confirmation never aborts running tasks), and preserve persisted
            // `queued_turns` rows across restarts.
            if matches!(event, tauri::WindowEvent::Destroyed) && window.label() == "main" {
                let state = window.state::<AppState>();
                state.hub.shutdown_all_rooms();
                let cancels = Arc::clone(&state.verify_cancels);
                tauri::async_runtime::spawn(async move {
                    let mut map = cancels.lock().await;
                    for (_, (_, tx)) in map.drain() {
                        let _ = tx.send(true);
                    }
                });
            }
        })
        .invoke_handler(tauri::generate_handler![
            cmd_bootstrap,
            cmd_create_room,
            cmd_update_room_repo_path,
            cmd_get_room_snapshot,
            cmd_list_messages_around,
            cmd_update_room_settings,
            cmd_update_room_context,
            cmd_compact_room,
            cmd_summarize_room_context,
            cmd_append_room_iron_rule,
            cmd_stop_agent,
            cmd_cancel_queued_message,
            cmd_flush_queued_message,
            cmd_count_queued_messages,
            cmd_close_guard_counts,
            cmd_add_agent,
            cmd_remove_agent,
            cmd_reorder_agents,
            cmd_switch_agent_to_acp,
            cmd_set_agent_model,
            cmd_get_collab_policy_defaults,
            cmd_set_collab_policy_defaults,
            cmd_update_room_policy_overrides,
            cmd_set_agent_fallback_models,
            cmd_retry_pending_turn,
            cmd_continue_pending_turn,
            cmd_transfer_pending_turn,
            cmd_dismiss_pending_turn,
            cmd_list_agent_models,
            cmd_list_preset_models,
            cmd_set_agent_strict_review,
            cmd_set_agent_write_mode,
            cmd_delete_room,
            cmd_clear_room_messages,
            cmd_post_message,
            cmd_recall_message,
            cmd_delete_message,
            cmd_diff_between_checkpoints,
            cmd_approve_plan,
            cmd_resolve_decision,
            cmd_steer_agent,
            cmd_stop_room,
            cmd_inspect_worktree,
            cmd_inspect_main_repo,
            cmd_list_main_checkpoints,
            cmd_rollback_main_checkpoint,
            cmd_sync_worktree_from_main,
            cmd_precheck_merge,
            cmd_merge_worktree,
            cmd_verify_worktree,
            cmd_sync_assets,
            cmd_promote_skill_to_shared,
            cmd_save_distilled_skill,
            cmd_mesh_info,
            cmd_create_invite_bundle,
            cmd_revoke_invite_code,
            cmd_parse_invite_code,
            cmd_connect_with_invite,
            cmd_cancel_peer_dial,
            cmd_disconnect_peer,
            cmd_reconnect_peer,
            cmd_revoke_peer_token,
            cmd_get_mesh_settings,
            cmd_update_mesh_settings,
            cmd_check_insecure_ws,
            cmd_connect_peer,
            cmd_detect_harnesses,
            cmd_generate_ide_mcp_config,
            cmd_set_room_local_only,
            cmd_create_pairing_code,
            cmd_list_remote_node_profiles,
            cmd_upsert_remote_node_profile,
            cmd_delete_remote_node_profile,
            cmd_list_remote_diffs,
            cmd_apply_remote_patch,
            cmd_list_checkpoints,
            cmd_rollback_checkpoint,
            cmd_rollback_file,
            cmd_request_auto_rebase,
            cmd_distill_room_skill,
            cmd_distill_room_skill_ai,
            cmd_read_skill_content,
            cmd_list_cross_machine_skill_diffs,
            cmd_compare_remote_skill,
            cmd_pull_remote_skill,
            cmd_push_local_skill,
            cmd_set_skill_node_scope,
            cmd_mcp_gateway_snapshot,
            cmd_mcp_toggle_expose,
            cmd_mcp_probe_server,
            cmd_mcp_proxy_call,
            cmd_mcp_import_template,
            cmd_detect_gui_ides,
            cmd_inject_gui_ide,
            cmd_inject_all_gui_ides,
            cmd_save_pasted_image,
            cmd_read_image_data_url,
            cmd_cleanup_worktree,
            cmd_list_logs,
            cmd_clear_logs,
            cmd_record_client_log,
            cmd_open_log_dir,
            cmd_export_diagnostic_bundle,
            cmd_detect_verify_command,
            cmd_update_room_verify_command,
            cmd_run_verify_command,
            cmd_cancel_verify_command,
            cmd_list_artifacts,
            cmd_list_artifact_revisions,
            cmd_create_artifact,
            cmd_append_artifact_revision,
            cmd_update_artifact_meta,
            cmd_delete_artifact,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Agora");
}

/// Run Agora in headless peer/server mode (`agora-desktop --headless`) without GUI.
pub fn run_headless() {
    let db_path = default_db_path();
    let log_dir = db_path
        .parent()
        .map(|p| p.join("logs"))
        .unwrap_or_else(|| PathBuf::from("logs"));
    let _ = std::fs::create_dir_all(&log_dir);
    let log_bus = LogBus::new(log_dir);

    let env_filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,agora_core=debug"));
    let _ = tracing_subscriber::registry()
        .with(env_filter)
        .with(LogBusLayer::new(Arc::clone(&log_bus)))
        .with(tracing_subscriber::fmt::layer().with_ansi(false))
        .try_init();

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");

    rt.block_on(async {
        let db = Arc::new(Db::open(db_path).expect("open Agora DB"));
        let hub = AgoraHub::new(db);
        log_bus.attach_events(hub.events.clone());
        let pipe = ipc::pipe_name();

        let h_ipc = Arc::clone(&hub);
        tokio::spawn(async move {
            let handler = Arc::new(move |msg: Value| {
                let h = Arc::clone(&h_ipc);
                async move { h.handle_mcp_jsonrpc(msg).await }
            });
            if let Err(e) = ipc::serve_named_pipe(pipe, handler).await {
                tracing::error!("headless IPC server failed: {e:#}");
            }
        });

        let mesh = Arc::clone(&hub.mesh);
        let h_mcp = Arc::clone(&hub);
        let h_disp = Arc::clone(&hub);
        let mcp_handler = Arc::new(move |msg: Value| handle_remote_mcp(Arc::clone(&h_mcp), msg));
        {
            let hd = Arc::clone(&h_disp);
            let hm = Arc::clone(&mcp_handler);
            mesh.start_iroh_background(|| {}, hm, move |frame, reply_tx| {
                hd.handle_incoming_peer_frame(frame, reply_tx);
            });
            let hd2 = Arc::clone(&h_disp);
            let hm2 = Arc::clone(&mcp_handler);
            mesh.ensure_persistent_relay_host(|| {}, hm2, move |frame, reply_tx| {
                hd2.handle_incoming_peer_frame(frame, reply_tx);
            });
        }
        info!(
            "Agora headless peer started (ws://{}; token=***)",
            mesh.bind_addr
        );
        if let Err(e) = mesh
            .serve(
                || {},
                mcp_handler,
                move |frame, reply_tx| {
                    h_disp.handle_incoming_peer_frame(frame, reply_tx);
                },
            )
            .await
        {
            tracing::error!("headless mesh server failed: {e:#}");
        }
    });
}
