import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  Agent,
  BootstrapPayload,
  CheckpointInfo,
  CollabMode,
  DetectedGuiIde,
  DetectedHarness,
  HubEvent,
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
  RoomSnapshot,
  SkillCompareResult,
  SkillDiffItem,
  SkillRecord,
  StatelessMcpTemplate,
  WorktreeDiff,
} from "./types";

export const api = {
  bootstrap: () => invoke<BootstrapPayload>("cmd_bootstrap"),
  createRoom: (name: string, repoPath: string) =>
    invoke<Room>("cmd_create_room", { name, repoPath }),
  updateRoomRepoPath: (roomId: string, repoPath: string) =>
    invoke<Room>("cmd_update_room_repo_path", { roomId, repoPath }),
  getRoomSnapshot: (roomId: string) =>
    invoke<RoomSnapshot>("cmd_get_room_snapshot", { roomId }),
  listMessagesAround: (
    roomId: string,
    targetMsgId: string,
    before = 30,
    after = 30,
  ) =>
    invoke<Message[]>("cmd_list_messages_around", {
      roomId,
      targetMsgId,
      before,
      after,
    }),
  updateRoomSettings: (args: {
    room_id: string;
    collab_mode: CollabMode;
    lead_agent_id: string | null;
    max_auto_hops: number;
    anti_sycophancy: boolean;
    worktree_env_files: string[];
  }) => invoke<Room>("cmd_update_room_settings", { args }),
  addAgent: (agent: Agent) => invoke<Agent>("cmd_add_agent", { agent }),
  removeAgent: (roomId: string, agentId: string) =>
    invoke<void>("cmd_remove_agent", { roomId, agentId }),
  reorderAgents: (roomId: string, agentIds: string[]) =>
    invoke<void>("cmd_reorder_agents", { roomId, agentIds }),
  setAgentStrictReview: (roomId: string, agentId: string, strict: boolean) =>
    invoke<void>("cmd_set_agent_strict_review", { roomId, agentId, strict }),
  setAgentWriteMode: (roomId: string, agentId: string, writeMode: "read_only" | "direct" | "worktree") =>
    invoke<void>("cmd_set_agent_write_mode", { roomId, agentId, writeMode }),
  deleteRoom: (roomId: string) => invoke<void>("cmd_delete_room", { roomId }),
  clearRoomMessages: (roomId: string) =>
    invoke<void>("cmd_clear_room_messages", { roomId }),
  postMessage: (
    roomId: string,
    text: string,
    imagePath: string | null = null,
    replyToId: string | null = null,
  ) => invoke<Message>("cmd_post_message", { roomId, text, imagePath, replyToId }),
  approvePlan: (roomId: string, msgId: string) =>
    invoke<void>("cmd_approve_plan", { roomId, msgId }),
  resolveDecision: (
    roomId: string,
    msgId: string,
    choiceId: string,
    customNote: string | null = null,
  ) => invoke<void>("cmd_resolve_decision", { roomId, msgId, choiceId, customNote }),
  steerAgent: (roomId: string, agentHandle: string, instruction: string) =>
    invoke<void>("cmd_steer_agent", { roomId, agentHandle, instruction }),
  stopRoom: (roomId: string) => invoke<number>("cmd_stop_room", { roomId }),
  inspectWorktree: (roomId: string, worktreeId: string) =>
    invoke<WorktreeDiff>("cmd_inspect_worktree", { roomId, worktreeId }),
  inspectMainRepo: (roomId: string) =>
    invoke<WorktreeDiff>("cmd_inspect_main_repo", { roomId }),
  listMainCheckpoints: (roomId: string) =>
    invoke<CheckpointInfo[]>("cmd_list_main_checkpoints", { roomId }),
  rollbackMainCheckpoint: (roomId: string, refName: string) =>
    invoke<string>("cmd_rollback_main_checkpoint", { roomId, refName }),
  syncWorktreeFromMain: (roomId: string, worktreeId: string) =>
    invoke<string>("cmd_sync_worktree_from_main", { roomId, worktreeId }),
  cleanupWorktree: (roomId: string, worktreeId: string) =>
    invoke<string>("cmd_cleanup_worktree", { roomId, worktreeId }),
  precheckMerge: (roomId: string, worktreeId: string) =>
    invoke<MergePrecheck>("cmd_precheck_merge", { roomId, worktreeId }),
  mergeWorktree: (
    roomId: string,
    worktreeId: string,
    cleanupAfter: boolean,
    strategy: "clean_only" | "auto_stash" | "apply_patch" = "clean_only",
  ) =>
    invoke<MergeOutcome>("cmd_merge_worktree", {
      roomId,
      worktreeId,
      cleanupAfter,
      strategy,
    }),
  verifyWorktree: (roomId: string, worktreeId: string, skipStart = true) =>
    invoke<Record<string, unknown>>("cmd_verify_worktree", {
      roomId,
      worktreeId,
      skipStart,
    }),
  syncAssets: () => invoke<[SkillRecord[], McpServerRecord[]]>("cmd_sync_assets"),
  promoteSkillToShared: (skillName: string, roomId: string | null = null) =>
    invoke<SkillRecord>("cmd_promote_skill_to_shared", { skillName, roomId }),
  saveDistilledSkill: (name: string, scope: string, markdown: string) =>
    invoke<SkillRecord>("cmd_save_distilled_skill", { name, scope, markdown }),
  getMeshInfo: () => invoke<MeshInfoPayload>("cmd_mesh_info"),
  detectHarnesses: () => invoke<DetectedHarness[]>("cmd_detect_harnesses"),
  generateIdeMcpConfig: (clientHandle: string) =>
    invoke<string>("cmd_generate_ide_mcp_config", { clientHandle }),
  setRoomLocalOnly: (roomId: string, localOnly: boolean) =>
    invoke<Room>("cmd_set_room_local_only", { roomId, localOnly }),
  createPairingCode: () => invoke<PairingCodeInfo>("cmd_create_pairing_code"),
  listRemoteNodeProfiles: () =>
    invoke<RemoteNodeProfile[]>("cmd_list_remote_node_profiles"),
  upsertRemoteNodeProfile: (profile: RemoteNodeProfile) =>
    invoke<RemoteNodeProfile>("cmd_upsert_remote_node_profile", { profile }),
  deleteRemoteNodeProfile: (nodeId: string) =>
    invoke<void>("cmd_delete_remote_node_profile", { nodeId }),
  connectPeer: (
    nodeId: string,
    pairCode: string | null = null,
    peerToken: string | null = null,
  ) => invoke<void>("cmd_connect_peer", { nodeId, pairCode, peerToken }),
  listRemoteDiffs: (roomId: string) =>
    invoke<RemoteDiffRecord[]>("cmd_list_remote_diffs", { roomId }),
  applyRemotePatch: (roomId: string, patchBundle: string) =>
    invoke<string>("cmd_apply_remote_patch", { roomId, patchBundle }),
  listCheckpoints: (roomId: string, worktreeId: string) =>
    invoke<CheckpointInfo[]>("cmd_list_checkpoints", { roomId, worktreeId }),
  rollbackCheckpoint: (roomId: string, worktreeId: string, refName: string) =>
    invoke<string>("cmd_rollback_checkpoint", { roomId, worktreeId, refName }),
  rollbackFile: (
    roomId: string,
    worktreeId: string,
    refName: string,
    relPath: string,
  ) => invoke<string>("cmd_rollback_file", { roomId, worktreeId, refName, relPath }),
  requestAutoRebase: (
    roomId: string,
    agentHandle: string,
    baseBranch: string,
    conflictedFiles: string[],
  ) =>
    invoke<Message>("cmd_request_auto_rebase", {
      roomId,
      agentHandle,
      baseBranch,
      conflictedFiles,
    }),
  distillRoomSkill: (roomId: string) =>
    invoke<[string, string]>("cmd_distill_room_skill", { roomId }),
  listCrossMachineSkillDiffs: (roomId: string | null = null) =>
    invoke<SkillDiffItem[]>("cmd_list_cross_machine_skill_diffs", { roomId }),
  compareRemoteSkill: (
    nodeId: string,
    skillName: string,
    roomId: string | null = null,
  ) =>
    invoke<SkillCompareResult>("cmd_compare_remote_skill", {
      nodeId,
      skillName,
      roomId,
    }),
  pullRemoteSkill: (
    nodeId: string,
    skillName: string,
    mergedContent: string | null = null,
    roomId: string | null = null,
  ) =>
    invoke<SkillRecord>("cmd_pull_remote_skill", {
      nodeId,
      skillName,
      mergedContent,
      roomId,
    }),
  pushLocalSkill: (
    nodeId: string,
    skillName: string,
    roomId: string | null = null,
  ) =>
    invoke<string>("cmd_push_local_skill", {
      nodeId,
      skillName,
      roomId,
    }),
  setSkillNodeScope: (
    skillName: string,
    roomId: string | null,
    nodeExclusive: boolean,
  ) =>
    invoke<string>("cmd_set_skill_node_scope", {
      skillName,
      roomId,
      nodeExclusive,
    }),
  mcpGatewaySnapshot: () => invoke<McpGatewaySnapshot>("cmd_mcp_gateway_snapshot"),
  mcpToggleExpose: (serverId: string, exposed: boolean) =>
    invoke<string>("cmd_mcp_toggle_expose", { serverId, exposed }),
  mcpProbeServer: (serverId: string) =>
    invoke<McpToolSchema[]>("cmd_mcp_probe_server", { serverId }),
  mcpProxyCall: (
    targetNodeId: string,
    serverId: string,
    toolName: string,
    argumentsObj: Record<string, unknown>,
    roomId: string | null = null,
  ) =>
    invoke<unknown>("cmd_mcp_proxy_call", {
      targetNodeId,
      serverId,
      toolName,
      arguments: argumentsObj,
      roomId,
    }),
  mcpImportTemplate: (
    template: StatelessMcpTemplate,
    envValues: Record<string, string>,
  ) => invoke<string>("cmd_mcp_import_template", { template, envValues }),
  detectGuiIdes: () => invoke<DetectedGuiIde[]>("cmd_detect_gui_ides"),
  injectGuiIde: (ideId: string, roomId: string | null = null) =>
    invoke<string>("cmd_inject_gui_ide", { ideId, roomId }),
  injectAllGuiIdes: (roomId: string | null = null) =>
    invoke<string[]>("cmd_inject_all_gui_ides", { roomId }),
  savePastedImage: (bytes: number[]) =>
    invoke<string>("cmd_save_pasted_image", { bytes }),
  readImageDataUrl: (path: string) =>
    invoke<string>("cmd_read_image_data_url", { path }),
  subscribeEvents: (cb: (ev: HubEvent) => void): Promise<UnlistenFn> =>
    listen<HubEvent>("agora://event", (e) => cb(e.payload)),
};
