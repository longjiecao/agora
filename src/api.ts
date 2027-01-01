import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { logUiError, markErrorLogged, recordLog, sanitizeSecrets } from "./logStore";
import type {
  Agent,
  AgentModelsInfo,
  Artifact,
  ArtifactRevision,
  BootstrapPayload,
  CheckpointInfo,
  CollabMode,
  CollabPolicy,
  ContextSummaryOutcome,
  DetectedGuiIde,
  DetectedHarness,
  DistillSkillOutcome,
  HubEvent,
  LogEntry,
  McpGatewaySnapshot,
  McpServerRecord,
  McpToolSchema,
  MergeOutcome,
  MergePrecheck,
  MeshInfoPayload,
  Message,
  PairingCodeInfo,
  RemoteDiffRecord,
  RemoteNodeProfile,
  Room,
  RoomPolicyOverrides,
  RoomSnapshot,
  SetAgentModelResult,
  SkillCompareResult,
  SkillDiffItem,
  SkillRecord,
  StatelessMcpTemplate,
  VerifyResult,
  WorktreeDiff,
} from "./types";

interface InvokeMeta {
  /** Human-readable Chinese action title shown in LogDrawer */
  label: string;
  /** Logical module tag */
  source?: string;
  roomId?: string | null;
  /** High-frequency background read/poll: logged under Debug (hidden by default) and won't pop error Toasts */
  silent?: boolean;
  /** Optional concise detail text (avoid leaking secrets) */
  detail?: string;
}

async function invokeLogged<T>(
  cmd: string,
  args: Record<string, unknown> | undefined,
  meta: InvokeMeta,
): Promise<T> {
  const start = performance.now();
  const source = meta.source ?? "UI";
  const roomId = meta.roomId ?? undefined;
  try {
    const res = args ? await invoke<T>(cmd, args) : await invoke<T>(cmd);
    const durationMs = Math.max(0, Math.round(performance.now() - start));
    if (meta.silent) {
      recordLog({
        level: "debug",
        category: "debug",
        source,
        title: meta.label,
        detail: meta.detail ?? `cmd=${cmd}`,
        roomId,
        durationMs,
        persist: false,
      });
    } else {
      recordLog({
        level: "info",
        category: "action",
        source,
        title: meta.label,
        detail: meta.detail,
        roomId,
        durationMs,
        persist: true,
      });
    }
    return res;
  } catch (err) {
    const durationMs = Math.max(0, Math.round(performance.now() - start));
    if (meta.silent) {
      recordLog({
        level: "warn",
        category: "debug",
        source,
        title: `${meta.label} 失败`,
        detail: `cmd=${cmd}\n${err instanceof Error ? err.message : String(err)}`,
        roomId,
        durationMs,
        persist: false,
      });
    } else {
      logUiError(`${meta.label}失败`, err, {
        source,
        roomId,
        durationMs,
      });
      markErrorLogged(err);
    }
    throw err;
  }
}

export const api = {
  bootstrap: () =>
    invokeLogged<BootstrapPayload>("cmd_bootstrap", undefined, {
      label: "拉取初始化工作区列表",
      source: "Hub",
      silent: true,
    }),
  createRoom: (name: string, repoPath: string) =>
    invokeLogged<Room>(
      "cmd_create_room",
      { name, repoPath },
      {
        label: `创建工作区「${name}」`,
        source: "Hub",
        detail: repoPath ? `目录: ${repoPath}` : "模式: 自由讨论（无目录绑定）",
      },
    ),
  updateRoomRepoPath: (roomId: string, repoPath: string) =>
    invokeLogged<Room>(
      "cmd_update_room_repo_path",
      { roomId, repoPath },
      {
        label: "绑定工作区代码目录",
        source: "Hub",
        roomId,
        detail: repoPath,
      },
    ),
  getRoomSnapshot: (roomId: string) =>
    invokeLogged<RoomSnapshot>(
      "cmd_get_room_snapshot",
      { roomId },
      {
        label: "刷新房间快照",
        source: "Hub",
        roomId,
        silent: true,
      },
    ),
  listMessagesAround: (
    roomId: string,
    targetMsgId: string,
    before = 30,
    after = 30,
  ) =>
    invokeLogged<Message[]>(
      "cmd_list_messages_around",
      { roomId, targetMsgId, before, after },
      {
        label: "定位历史消息上下文",
        source: "Hub",
        roomId,
      },
    ),
  updateRoomSettings: (args: {
    room_id: string;
    collab_mode: CollabMode;
    lead_agent_id: string | null;
    max_auto_hops: number;
    anti_sycophancy: boolean;
    roundtable_all?: boolean;
    worktree_env_files: string[];
  }) =>
    invokeLogged<Room>(
      "cmd_update_room_settings",
      { args },
      {
        label: `更新协作设置（${args.collab_mode === "lead" ? "主导模式" : "平等协作"} · 自动轮数 ${args.max_auto_hops}）`,
        source: "Hub",
        roomId: args.room_id,
      },
    ),
  updateRoomContext: (
    roomId: string,
    pinnedContext: string,
    rollingSummary: string,
    coldStartContextLimit: number,
    runBudgetSecs?: number,
    compactSummary?: string | null,
  ) =>
    invokeLogged<Room>(
      "cmd_update_room_context",
      {
        roomId,
        pinnedContext,
        rollingSummary,
        coldStartContextLimit,
        runBudgetSecs: runBudgetSecs ?? null,
        compactSummary: compactSummary ?? null,
      },
      {
        label: `更新房间背景与超时配置（冷启动 ${coldStartContextLimit} 条 · 上限 ${Math.round((runBudgetSecs ?? 1800) / 60)} 分钟）`,
        source: "Hub",
        roomId,
      },
    ),
  stopAgent: (roomId: string, agentHandle: string) =>
    invokeLogged<boolean>(
      "cmd_stop_agent",
      { roomId, agentHandle },
      {
        label: `单独中止成员 @${agentHandle}`,
        source: "Hub",
        roomId,
      },
    ),
  cancelQueuedMessage: (roomId: string, queueId: string) =>
    invokeLogged<boolean>(
      "cmd_cancel_queued_message",
      { roomId, queueId },
      {
        label: "取消待续跑排队消息",
        source: "Hub",
        roomId,
      },
    ),
  flushQueuedMessage: (roomId: string, queueId: string) =>
    invokeLogged<number>(
      "cmd_flush_queued_message",
      { roomId, queueId },
      {
        label: "立即发送已恢复的排队消息",
        source: "Hub",
        roomId,
      },
    ),
  countQueuedMessages: () => invoke<number>("cmd_count_queued_messages"),
  getCloseGuardCounts: () =>
    invoke<{ active_runs: number; queued_messages: number }>("cmd_close_guard_counts"),
  addAgent: (agent: Agent) =>
    invokeLogged<Agent>(
      "cmd_add_agent",
      { agent },
      {
        label: `添加协作成员 @${agent.handle}`,
        source: "Hub",
        roomId: agent.room_id,
        detail: `adapter=${agent.adapter_type}, write_mode=${agent.write_mode}`,
      },
    ),
  removeAgent: (roomId: string, agentId: string) =>
    invokeLogged<void>(
      "cmd_remove_agent",
      { roomId, agentId },
      {
        label: "移出协作成员",
        source: "Hub",
        roomId,
        detail: `agent_id=${agentId}`,
      },
    ),
  reorderAgents: (roomId: string, agentIds: string[]) =>
    invokeLogged<void>(
      "cmd_reorder_agents",
      { roomId, agentIds },
      {
        label: "调整协作成员顺位",
        source: "Hub",
        roomId,
      },
    ),
  switchAgentToAcp: (roomId: string, agentId: string, acpPreset: string) =>
    invokeLogged<void>(
      "cmd_switch_agent_to_acp",
      { roomId, agentId, acpPreset },
      {
        label: `升级为 ACP 长连接 (${acpPreset})`,
        source: "Hub",
        roomId,
      },
    ),
  setAgentModel: (
    roomId: string,
    agentId: string,
    model: string | null,
    reasoning: string | null,
    triggeredFromErrorCard = false,
  ) =>
    invokeLogged<SetAgentModelResult>(
      "cmd_set_agent_model",
      { roomId, agentId, model, reasoning, triggeredFromErrorCard },
      {
        label: model ? `切换模型为 ${model}` : "恢复引擎默认模型",
        source: "Hub",
        roomId,
      },
    ),
  getCollabPolicyDefaults: () =>
    invoke<CollabPolicy>("cmd_get_collab_policy_defaults"),
  setCollabPolicyDefaults: (policy: CollabPolicy) =>
    invokeLogged<CollabPolicy>(
      "cmd_set_collab_policy_defaults",
      { policy },
      {
        label: "更新全局协作与容错默认策略",
        source: "Hub",
      },
    ),
  updateRoomPolicyOverrides: (roomId: string, overrides: RoomPolicyOverrides) =>
    invokeLogged<CollabPolicy>(
      "cmd_update_room_policy_overrides",
      { roomId, overrides },
      {
        label: "更新当前聊天容错与协作策略",
        source: "Hub",
        roomId,
      },
    ),
  setAgentFallbackModels: (
    roomId: string,
    agentId: string,
    fallbackModels: string[] | null,
  ) =>
    invokeLogged<string[]>(
      "cmd_set_agent_fallback_models",
      { roomId, agentId, fallbackModels },
      {
        label:
          fallbackModels === null
            ? "恢复成员备用模型跟随全局默认"
            : fallbackModels.length === 0
              ? "已在本聊天禁用该成员自动切模"
              : `更新成员备用模型（${fallbackModels.join(" → ")}）`,
        source: "Hub",
        roomId,
      },
    ),
  retryPendingTurn: (roomId: string, agentHandle: string) =>
    invokeLogged<boolean>(
      "cmd_retry_pending_turn",
      { roomId, agentHandle },
      {
        label: `重试 @${agentHandle} 挂起轮次`,
        source: "Hub",
        roomId,
      },
    ),
  continuePendingTurn: (
    roomId: string,
    agentHandle: string,
    progressHint?: string | null,
    completedSteps?: number | null,
  ) =>
    invokeLogged<boolean>(
      "cmd_continue_pending_turn",
      {
        roomId,
        agentHandle,
        progressHint: progressHint ?? null,
        completedSteps: completedSteps ?? null,
      },
      {
        label: `断点续跑 @${agentHandle} 挂起轮次`,
        source: "Hub",
        roomId,
      },
    ),
  transferPendingTurn: (roomId: string, fromHandle: string, toHandle: string) =>
    invokeLogged<boolean>(
      "cmd_transfer_pending_turn",
      { roomId, fromHandle, toHandle },
      {
        label: `将 @${fromHandle} 挂起任务转交 @${toHandle}`,
        source: "Hub",
        roomId,
      },
    ),
  dismissPendingTurn: (roomId: string, agentHandle: string) =>
    invokeLogged<boolean>(
      "cmd_dismiss_pending_turn",
      { roomId, agentHandle },
      {
        label: `忽略 @${agentHandle} 挂起任务`,
        source: "Hub",
        roomId,
      },
    ),
  summarizeRoomContext: (roomId: string, summarizerHandle?: string | null) =>
    invokeLogged<ContextSummaryOutcome>(
      "cmd_summarize_room_context",
      { roomId, summarizerHandle: summarizerHandle ?? null },
      {
        label: "AI 自主归纳房间背景纪要",
        source: "Hub",
        roomId,
      },
    ),
  appendRoomIronRule: (roomId: string, rule: string) =>
    invokeLogged<Room>(
      "cmd_append_room_iron_rule",
      { roomId, rule },
      {
        label: "钉入房间铁律",
        source: "Hub",
        roomId,
        detail: rule.slice(0, 120),
      },
    ),
  distillRoomSkillAi: (
    roomId: string,
    topic?: string | null,
    summarizerHandle?: string | null,
  ) =>
    invokeLogged<DistillSkillOutcome>(
      "cmd_distill_room_skill_ai",
      {
        roomId,
        topic: topic ?? null,
        summarizerHandle: summarizerHandle ?? null,
      },
      {
        label: topic ? `AI 提炼公共 Skill（${topic}）` : "AI 从群聊提炼公共 Skill",
        source: "Assets",
        roomId,
      },
    ),
  readSkillContent: (name: string, roomId?: string | null) =>
    invoke<string>("cmd_read_skill_content", { name, roomId: roomId ?? null }),
  listAgentModels: (roomId: string, agentId: string, forceRefresh = false) =>
    invoke<AgentModelsInfo>("cmd_list_agent_models", { roomId, agentId, forceRefresh }),
  listPresetModels: (preset: string, forceRefresh = false) =>
    invoke<AgentModelsInfo>("cmd_list_preset_models", { preset, forceRefresh }),
  setAgentStrictReview: (roomId: string, agentId: string, strict: boolean) =>
    invokeLogged<void>(
      "cmd_set_agent_strict_review",
      { roomId, agentId, strict },
      {
        label: strict ? "开启成员严格审查" : "关闭成员严格审查",
        source: "Hub",
        roomId,
      },
    ),
  setAgentWriteMode: (
    roomId: string,
    agentId: string,
    writeMode: "read_only" | "direct" | "worktree",
  ) =>
    invokeLogged<void>(
      "cmd_set_agent_write_mode",
      { roomId, agentId, writeMode },
      {
        label: `切换成员写入模式为 ${writeMode === "worktree" ? "Worktree 隔离" : writeMode === "direct" ? "主目录协同" : "只读审查"}`,
        source: "Hub",
        roomId,
      },
    ),
  deleteRoom: (roomId: string) =>
    invokeLogged<void>(
      "cmd_delete_room",
      { roomId },
      {
        label: "删除工作区",
        source: "Hub",
        roomId,
      },
    ),
  clearRoomMessages: (roomId: string) =>
    invokeLogged<void>(
      "cmd_clear_room_messages",
      { roomId },
      {
        label: "清空房间会话与上下文记忆",
        source: "Hub",
        roomId,
      },
    ),
  compactRoom: (
    roomId: string,
    instruction: string | null = null,
    summarizerHandle: string | null = null,
  ) =>
    invokeLogged<{
      summary: string;
      mode: string;
      compacted_count: number;
      compacted_before_seq: number;
      summarizer_handle: string | null;
      has_online_mcp: boolean;
    }>(
      "cmd_compact_room",
      { roomId, instruction, summarizerHandle },
      {
        label: `压缩会话上下文${summarizerHandle ? `（@${summarizerHandle}）` : ""}`,
        source: "Hub",
        roomId,
      },
    ),
  postMessage: (
    roomId: string,
    text: string,
    imagePath: string | null = null,
    replyToId: string | null = null,
    imagePaths: string[] | null = null,
  ) => {
    const previewFull = sanitizeSecrets(text.replace(/\s+/g, " "));
    const preview = `${previewFull.slice(0, 32)}${previewFull.length > 32 ? "…" : ""}`;
    return invokeLogged<Message>(
      "cmd_post_message",
      { roomId, text, imagePath, imagePaths, replyToId },
      {
        label: `发送消息（${preview}）`,
        source: "Hub",
        roomId,
      },
    );
  },
  recallMessage: (roomId: string, msgId: string) =>
    invokeLogged<Message>(
      "cmd_recall_message",
      { roomId, msgId },
      {
        label: "撤回消息",
        source: "Hub",
        roomId,
      },
    ),
  deleteMessage: (roomId: string, msgId: string) =>
    invokeLogged<boolean>(
      "cmd_delete_message",
      { roomId, msgId },
      {
        label: "删除消息",
        source: "Hub",
        roomId,
      },
    ),
  diffBetweenCheckpoints: (roomId: string, beforeRef: string, afterRef: string) =>
    invokeLogged<WorktreeDiff>(
      "cmd_diff_between_checkpoints",
      { roomId, beforeRef, afterRef },
      {
        label: "查看本轮 Checkpoint Diff",
        source: "Git",
        roomId,
        silent: true,
      },
    ),
  approvePlan: (roomId: string, msgId: string) =>
    invokeLogged<void>(
      "cmd_approve_plan",
      { roomId, msgId },
      {
        label: "批准派活执行计划",
        source: "Hub",
        roomId,
      },
    ),
  resolveDecision: (
    roomId: string,
    msgId: string,
    choiceId: string,
    customNote: string | null = null,
  ) =>
    invokeLogged<void>(
      "cmd_resolve_decision",
      { roomId, msgId, choiceId, customNote },
      {
        label: `处理决策卡（${choiceId}）`,
        source: "Hub",
        roomId,
      },
    ),
  steerAgent: (roomId: string, agentHandle: string, instruction: string) =>
    invokeLogged<void>(
      "cmd_steer_agent",
      { roomId, agentHandle, instruction },
      {
        label: `纠偏运行中成员 @${agentHandle}`,
        source: "Hub",
        roomId,
      },
    ),
  stopRoom: (roomId: string) =>
    invokeLogged<number>(
      "cmd_stop_room",
      { roomId },
      {
        label: "中止当前房间运行中任务",
        source: "Hub",
        roomId,
      },
    ),
  inspectWorktree: (roomId: string, worktreeId: string) =>
    invokeLogged<WorktreeDiff>(
      "cmd_inspect_worktree",
      { roomId, worktreeId },
      {
        label: "检查 Worktree 变更",
        source: "Git",
        roomId,
        silent: true,
      },
    ),
  inspectMainRepo: (roomId: string) =>
    invokeLogged<WorktreeDiff>(
      "cmd_inspect_main_repo",
      { roomId },
      {
        label: "检查主目录变更",
        source: "Git",
        roomId,
        silent: true,
      },
    ),
  listMainCheckpoints: (roomId: string) =>
    invokeLogged<CheckpointInfo[]>(
      "cmd_list_main_checkpoints",
      { roomId },
      {
        label: "获取主目录快照列表",
        source: "Git",
        roomId,
        silent: true,
      },
    ),
  rollbackMainCheckpoint: (roomId: string, refName: string) =>
    invokeLogged<string>(
      "cmd_rollback_main_checkpoint",
      { roomId, refName },
      {
        label: "回滚主目录至历史快照",
        source: "Git",
        roomId,
        detail: refName,
      },
    ),
  syncWorktreeFromMain: (roomId: string, worktreeId: string) =>
    invokeLogged<string>(
      "cmd_sync_worktree_from_main",
      { roomId, worktreeId },
      {
        label: "同步主目录最新改动到 Worktree",
        source: "Git",
        roomId,
      },
    ),
  cleanupWorktree: (roomId: string, worktreeId: string) =>
    invokeLogged<string>(
      "cmd_cleanup_worktree",
      { roomId, worktreeId },
      {
        label: "清理 Worktree 分支与目录",
        source: "Git",
        roomId,
      },
    ),
  precheckMerge: (roomId: string, worktreeId: string) =>
    invokeLogged<MergePrecheck>(
      "cmd_precheck_merge",
      { roomId, worktreeId },
      {
        label: "预检 Worktree 合并冲突",
        source: "Git",
        roomId,
        silent: true,
      },
    ),
  mergeWorktree: (
    roomId: string,
    worktreeId: string,
    cleanupAfter: boolean,
    strategy: "clean_only" | "auto_stash" | "apply_patch" = "clean_only",
  ) =>
    invokeLogged<MergeOutcome>(
      "cmd_merge_worktree",
      { roomId, worktreeId, cleanupAfter, strategy },
      {
        label: `合入 Worktree 变更（${strategy}）`,
        source: "Git",
        roomId,
      },
    ),
  verifyWorktree: (roomId: string, worktreeId: string, skipStart = true) =>
    invokeLogged<Record<string, unknown>>(
      "cmd_verify_worktree",
      { roomId, worktreeId, skipStart },
      {
        label: "执行 Worktree 质量校验",
        source: "Git",
        roomId,
      },
    ),
  syncAssets: () =>
    invokeLogged<[SkillRecord[], McpServerRecord[]]>("cmd_sync_assets", undefined, {
      label: "同步本地技能与 MCP 资产",
      source: "Assets",
      silent: true,
    }),
  promoteSkillToShared: (skillName: string, roomId: string | null = null) =>
    invokeLogged<SkillRecord>(
      "cmd_promote_skill_to_shared",
      { skillName, roomId },
      {
        label: `将技能「${skillName}」提升为全局共享`,
        source: "Assets",
        roomId,
      },
    ),
  saveDistilledSkill: (name: string, scope: string, markdown: string) =>
    invokeLogged<SkillRecord>(
      "cmd_save_distilled_skill",
      { name, scope, markdown },
      {
        label: `保存沉淀技能「${name}」`,
        source: "Assets",
      },
    ),
  getMeshInfo: () =>
    invokeLogged<MeshInfoPayload>("cmd_mesh_info", undefined, {
      label: "获取跨机 Mesh 节点状态",
      source: "Mesh",
      silent: true,
    }),
  detectHarnesses: () =>
    invokeLogged<DetectedHarness[]>("cmd_detect_harnesses", undefined, {
      label: "扫描本机 CLI 工具",
      source: "Assets",
      silent: true,
    }),
  generateIdeMcpConfig: (clientHandle: string) =>
    invokeLogged<string>(
      "cmd_generate_ide_mcp_config",
      { clientHandle },
      {
        label: `生成 @${clientHandle} MCP 配置片段`,
        source: "MCP",
      },
    ),
  setRoomLocalOnly: (roomId: string, localOnly: boolean) =>
    invokeLogged<Room>(
      "cmd_set_room_local_only",
      { roomId, localOnly },
      {
        label: localOnly ? "开启房间仅本机合规锁" : "解除房间仅本机锁（允许跨机）",
        source: "Mesh",
        roomId,
      },
    ),
  createPairingCode: () =>
    invokeLogged<PairingCodeInfo>("cmd_create_pairing_code", undefined, {
      label: "生成一次性跨机配对码",
      source: "Mesh",
    }),
  createInviteBundle: () =>
    invokeLogged<import("./types").InviteBundle>("cmd_create_invite_bundle", undefined, {
      label: "生成跨机一键邀请口令",
      source: "Mesh",
    }),
  revokeInviteCode: () =>
    invokeLogged<void>("cmd_revoke_invite_code", undefined, {
      label: "作废当前邀请口令",
      source: "Mesh",
    }),
  parseInviteCode: (raw: string) =>
    invokeLogged<import("./types").ParsedInvitePreview>(
      "cmd_parse_invite_code",
      { raw },
      {
        label: "解析邀请口令",
        source: "Mesh",
        silent: true,
      },
    ),
  connectWithInvite: (raw: string, proxyUrl: string | null = null) =>
    invokeLogged<RemoteNodeProfile>(
      "cmd_connect_with_invite",
      { raw, proxyUrl },
      {
        label: "使用邀请口令自动选路连接",
        source: "Mesh",
      },
    ),
  cancelPeerDial: (nodeId: string) =>
    invokeLogged<boolean>(
      "cmd_cancel_peer_dial",
      { nodeId },
      {
        label: "取消节点连接",
        source: "Mesh",
      },
    ),
  disconnectPeer: (nodeId: string) =>
    invokeLogged<boolean>(
      "cmd_disconnect_peer",
      { nodeId },
      {
        label: "断开远端节点（保留授权）",
        source: "Mesh",
      },
    ),
  reconnectPeer: (nodeId: string) =>
    invokeLogged<void>(
      "cmd_reconnect_peer",
      { nodeId },
      {
        label: "重新连接远端节点",
        source: "Mesh",
      },
    ),
  revokePeerToken: (nodeId: string) =>
    invokeLogged<number>(
      "cmd_revoke_peer_token",
      { nodeId },
      {
        label: "吊销远端节点授权 token",
        source: "Mesh",
      },
    ),
  getMeshSettings: () =>
    invokeLogged<import("./types").MeshSettings>("cmd_get_mesh_settings", undefined, {
      label: "读取跨机网络设置",
      source: "Mesh",
      silent: true,
    }),
  updateMeshSettings: (settings: import("./types").MeshSettings) =>
    invokeLogged<import("./types").MeshSettings>(
      "cmd_update_mesh_settings",
      { settings },
      {
        label: "保存跨机网络与中继设置",
        source: "Mesh",
      },
    ),
  checkInsecureWs: (url: string) =>
    invokeLogged<boolean>(
      "cmd_check_insecure_ws",
      { url },
      {
        label: "检查明文 WebSocket 风险",
        source: "Mesh",
        silent: true,
      },
    ),
  listRemoteNodeProfiles: () =>
    invokeLogged<RemoteNodeProfile[]>("cmd_list_remote_node_profiles", undefined, {
      label: "读取远端节点配置",
      source: "Mesh",
      silent: true,
    }),
  upsertRemoteNodeProfile: (profile: RemoteNodeProfile) =>
    invokeLogged<RemoteNodeProfile>(
      "cmd_upsert_remote_node_profile",
      { profile },
      {
        label: `保存远端节点配置「${profile.node_name}」`,
        source: "Mesh",
      },
    ),
  deleteRemoteNodeProfile: (nodeId: string) =>
    invokeLogged<void>(
      "cmd_delete_remote_node_profile",
      { nodeId },
      {
        label: "删除远端节点配置",
        source: "Mesh",
        detail: `node_id=${nodeId}`,
      },
    ),
  connectPeer: (
    nodeId: string,
    pairCode: string | null = null,
    peerToken: string | null = null,
  ) =>
    invokeLogged<void>(
      "cmd_connect_peer",
      { nodeId, pairCode, peerToken },
      {
        label: `发起跨机节点连接（${nodeId}）`,
        source: "Mesh",
      },
    ),
  listRemoteDiffs: (roomId: string) =>
    invokeLogged<RemoteDiffRecord[]>(
      "cmd_list_remote_diffs",
      { roomId },
      {
        label: "获取远端补丁列表",
        source: "Mesh",
        roomId,
        silent: true,
      },
    ),
  applyRemotePatch: (roomId: string, patchBundle: string) =>
    invokeLogged<string>(
      "cmd_apply_remote_patch",
      { roomId, patchBundle },
      {
        label: "应用远端节点补丁到本地仓库",
        source: "Git",
        roomId,
      },
    ),
  listCheckpoints: (roomId: string, worktreeId: string) =>
    invokeLogged<CheckpointInfo[]>(
      "cmd_list_checkpoints",
      { roomId, worktreeId },
      {
        label: "获取 Worktree 快照列表",
        source: "Git",
        roomId,
        silent: true,
      },
    ),
  rollbackCheckpoint: (roomId: string, worktreeId: string, refName: string) =>
    invokeLogged<string>(
      "cmd_rollback_checkpoint",
      { roomId, worktreeId, refName },
      {
        label: "回滚 Worktree 至快照",
        source: "Git",
        roomId,
        detail: refName,
      },
    ),
  rollbackFile: (
    roomId: string,
    worktreeId: string,
    refName: string,
    relPath: string,
  ) =>
    invokeLogged<string>(
      "cmd_rollback_file",
      { roomId, worktreeId, refName, relPath },
      {
        label: `单文件回滚（${relPath}）`,
        source: "Git",
        roomId,
      },
    ),
  requestAutoRebase: (
    roomId: string,
    agentHandle: string,
    baseBranch: string,
    conflictedFiles: string[],
  ) =>
    invokeLogged<Message>(
      "cmd_request_auto_rebase",
      { roomId, agentHandle, baseBranch, conflictedFiles },
      {
        label: `派发 @${agentHandle} 自动 Rebase 解冲突`,
        source: "Git",
        roomId,
      },
    ),
  distillRoomSkill: (roomId: string) =>
    invokeLogged<[string, string]>(
      "cmd_distill_room_skill",
      { roomId },
      {
        label: "从当前会话提炼复用技能",
        source: "Assets",
        roomId,
      },
    ),
  listCrossMachineSkillDiffs: (roomId: string | null = null) =>
    invokeLogged<SkillDiffItem[]>(
      "cmd_list_cross_machine_skill_diffs",
      { roomId },
      {
        label: "对比跨机技能差异",
        source: "Assets",
        roomId,
        silent: true,
      },
    ),
  compareRemoteSkill: (
    nodeId: string,
    skillName: string,
    roomId: string | null = null,
  ) =>
    invokeLogged<SkillCompareResult>(
      "cmd_compare_remote_skill",
      { nodeId, skillName, roomId },
      {
        label: `对比远端技能「${skillName}」`,
        source: "Assets",
        roomId,
      },
    ),
  pullRemoteSkill: (
    nodeId: string,
    skillName: string,
    mergedContent: string | null = null,
    roomId: string | null = null,
  ) =>
    invokeLogged<SkillRecord>(
      "cmd_pull_remote_skill",
      { nodeId, skillName, mergedContent, roomId },
      {
        label: `拉取远端技能「${skillName}」`,
        source: "Assets",
        roomId,
      },
    ),
  pushLocalSkill: (
    nodeId: string,
    skillName: string,
    roomId: string | null = null,
  ) =>
    invokeLogged<string>(
      "cmd_push_local_skill",
      { nodeId, skillName, roomId },
      {
        label: `推送本地技能「${skillName}」到远端`,
        source: "Assets",
        roomId,
      },
    ),
  setSkillNodeScope: (
    skillName: string,
    roomId: string | null,
    nodeExclusive: boolean,
  ) =>
    invokeLogged<string>(
      "cmd_set_skill_node_scope",
      { skillName, roomId, nodeExclusive },
      {
        label: nodeExclusive
          ? `标记技能「${skillName}」为本机专属`
          : `取消技能「${skillName}」本机专属限制`,
        source: "Assets",
        roomId,
      },
    ),
  mcpGatewaySnapshot: () =>
    invokeLogged<McpGatewaySnapshot>("cmd_mcp_gateway_snapshot", undefined, {
      label: "读取 MCP 网关拓扑快照",
      source: "MCP",
      silent: true,
    }),
  mcpToggleExpose: (serverId: string, exposed: boolean) =>
    invokeLogged<string>(
      "cmd_mcp_toggle_expose",
      { serverId, exposed },
      {
        label: exposed ? `对外开放 MCP「${serverId}」` : `停止对外开放 MCP「${serverId}」`,
        source: "MCP",
      },
    ),
  mcpProbeServer: (serverId: string) =>
    invokeLogged<McpToolSchema[]>(
      "cmd_mcp_probe_server",
      { serverId },
      {
        label: `探测 MCP 工具列表（${serverId}）`,
        source: "MCP",
      },
    ),
  mcpProxyCall: (
    targetNodeId: string,
    serverId: string,
    toolName: string,
    argumentsObj: Record<string, unknown>,
    roomId: string | null = null,
  ) =>
    invokeLogged<unknown>(
      "cmd_mcp_proxy_call",
      { targetNodeId, serverId, toolName, arguments: argumentsObj, roomId },
      {
        label: `远程调用 MCP 工具 ${serverId}.${toolName}`,
        source: "MCP",
        roomId,
      },
    ),
  mcpImportTemplate: (
    template: StatelessMcpTemplate,
    envValues: Record<string, string>,
  ) =>
    invokeLogged<string>(
      "cmd_mcp_import_template",
      { template, envValues },
      {
        label: `导入无状态 MCP 模板「${template.server_id}」`,
        source: "MCP",
      },
    ),
  detectGuiIdes: () =>
    invokeLogged<DetectedGuiIde[]>("cmd_detect_gui_ides", undefined, {
      label: "扫描本机外部 GUI IDE",
      source: "Assets",
      silent: true,
    }),
  injectGuiIde: (ideId: string, roomId: string | null = null) =>
    invokeLogged<string>(
      "cmd_inject_gui_ide",
      { ideId, roomId },
      {
        label: `注入 Agora MCP 到 ${ideId}`,
        source: "MCP",
        roomId,
      },
    ),
  injectAllGuiIdes: (roomId: string | null = null) =>
    invokeLogged<string[]>(
      "cmd_inject_all_gui_ides",
      { roomId },
      {
        label: "一键批量注入本机 GUI IDE",
        source: "MCP",
        roomId,
      },
    ),
  savePastedImage: (bytes: number[]) =>
    invokeLogged<string>(
      "cmd_save_pasted_image",
      { bytes },
      {
        label: "保存粘贴截图",
        source: "UI",
      },
    ),
  readImageDataUrl: (path: string) =>
    invokeLogged<string>(
      "cmd_read_image_data_url",
      { path },
      {
        label: "读取图片预览",
        source: "UI",
        silent: true,
      },
    ),
  listLogs: (limit = 500) => invoke<LogEntry[]>("cmd_list_logs", { limit }),
  clearLogs: () => invoke<void>("cmd_clear_logs"),
  openLogDir: () => invoke<string>("cmd_open_log_dir"),
  exportDiagnosticBundle: () => invoke<string>("cmd_export_diagnostic_bundle"),
  detectVerifyCommand: (roomId: string) =>
    invokeLogged<string | null>(
      "cmd_detect_verify_command",
      { roomId },
      { label: "探测验证命令", source: "Git", roomId, silent: true },
    ),
  updateRoomVerifyCommand: (roomId: string, command: string) =>
    invokeLogged<void>(
      "cmd_update_room_verify_command",
      { roomId, command },
      { label: "保存房间验证命令", source: "Git", roomId, detail: command },
    ),
  runVerifyCommand: (
    roomId: string,
    command: string,
    worktreeId: string | null = null,
    timeoutSecs = 180,
  ) =>
    invokeLogged<VerifyResult>(
      "cmd_run_verify_command",
      { roomId, worktreeId, command, timeoutSecs },
      { label: `运行验证 (${command})`, source: "Git", roomId },
    ),
  cancelVerifyCommand: (roomId: string) =>
    invokeLogged<boolean>(
      "cmd_cancel_verify_command",
      { roomId },
      { label: "中止本地验证", source: "Git", roomId },
    ),
  listArtifacts: (roomId: string) =>
    invokeLogged<Artifact[]>(
      "cmd_list_artifacts",
      { roomId },
      { label: "加载房间产物", source: "UI", roomId, silent: true },
    ),
  listArtifactRevisions: (artifactId: string) =>
    invokeLogged<ArtifactRevision[]>(
      "cmd_list_artifact_revisions",
      { artifactId },
      { label: "加载产物版本历史", source: "UI", silent: true },
    ),
  createArtifact: (
    roomId: string,
    title: string,
    kind: string,
    content: string,
    authorHandle: string,
    sourceMsgId: string | null = null,
    note = "",
  ) =>
    invokeLogged<Artifact>(
      "cmd_create_artifact",
      { roomId, title, kind, content, authorHandle, sourceMsgId, note },
      { label: `收编产物 (${title})`, source: "UI", roomId },
    ),
  appendArtifactRevision: (
    artifactId: string,
    content: string,
    authorHandle: string,
    sourceMsgId: string | null = null,
    note = "",
  ) =>
    invokeLogged<Artifact>(
      "cmd_append_artifact_revision",
      { artifactId, content, authorHandle, sourceMsgId, note },
      { label: "追加产物新版本", source: "UI" },
    ),
  updateArtifactMeta: (
    artifactId: string,
    opts: { title?: string; pinned?: boolean; activeVersion?: number },
  ) =>
    invokeLogged<void>(
      "cmd_update_artifact_meta",
      {
        artifactId,
        title: opts.title ?? null,
        pinned: opts.pinned ?? null,
        activeVersion: opts.activeVersion ?? null,
      },
      { label: "更新产物属性", source: "UI" },
    ),
  deleteArtifact: (artifactId: string) =>
    invokeLogged<void>(
      "cmd_delete_artifact",
      { artifactId },
      { label: "删除产物", source: "UI" },
    ),
  subscribeEvents: (cb: (ev: HubEvent) => void): Promise<UnlistenFn> =>
    listen<HubEvent>("agora://event", (e) => cb(e.payload)),
};
