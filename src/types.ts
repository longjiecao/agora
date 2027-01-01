export type CollabMode = "lead" | "peer";
export type RoomStatus =
  | "idle"
  | "running"
  | "waiting_approval"
  | "waiting_human"
  | "interrupted";
export type WriteMode = "read_only" | "direct" | "worktree";
export type AgentStatus = "offline" | "idle" | "thinking" | "working" | "waiting";
export type VerifyStatus = "none" | "running" | "passed" | "failed";
export type WorktreeStatus = "active" | "merged" | "conflicted" | "cleaned";
export type MsgType =
  | "chat"
  | "dispatch_plan"
  | "decision_card"
  | "status_capsule"
  | "verify_report"
  | "merge_result";

export type OnModelSwitchResume = "error_card_only" | "always_auto" | "manual_only";
export type FallbackPersistence = "turn_only" | "update_primary";

export type TimeoutAction = "soft_warn" | "first_token_only" | "hard_abort";

export interface CollabPolicy {
  on_model_switch_resume: OnModelSwitchResume;
  fallback_persistence: FallbackPersistence;
  transient_retry_count: number;
  max_auto_hops: number;
  auto_review_enabled: boolean;
  auto_review_rounds: number;
  auto_review_allow_refresh: boolean;
  timeout_action: TimeoutAction;
  idle_timeout_secs: number;
  tool_idle_timeout_secs: number;
  auto_summary_enabled: boolean;
  auto_summary_interval: number;
  auto_summary_agent_handle?: string | null;
  engine_fallback_models: Record<string, string[]>;
}

export interface RoomPolicyOverrides {
  on_model_switch_resume?: OnModelSwitchResume | null;
  fallback_persistence?: FallbackPersistence | null;
  transient_retry_count?: number | null;
  max_auto_hops?: number | null;
  auto_review_enabled?: boolean | null;
  auto_review_rounds?: number | null;
  auto_review_allow_refresh?: boolean | null;
  timeout_action?: TimeoutAction | null;
  idle_timeout_secs?: number | null;
  tool_idle_timeout_secs?: number | null;
  auto_summary_enabled?: boolean | null;
  auto_summary_interval?: number | null;
  auto_summary_agent_handle?: string | null;
}

export interface PendingTurnInfo {
  id: string;
  room_id: string;
  agent_handle: string;
  chain_id: string;
  outcome: "transient_error" | "model_invalid" | "account_error" | "timeout" | string;
  error_message: string;
  failed_model: string | null;
  role_label: string;
  created_at: number;
}

export interface SetAgentModelResult {
  resumed: boolean;
  has_pending_turn: boolean;
}

export interface ContextSummaryOutcome {
  room: Room;
  summary: string;
  mode: "llm" | "fallback" | string;
  summarizer_handle: string | null;
  summarizer_model: string | null;
  message_count: number;
}

export interface DistillSkillOutcome {
  name: string;
  markdown: string;
  mode: "llm" | "fallback" | string;
  summarizer_handle: string | null;
  summarizer_model: string | null;
  message_count: number;
}

export interface Room {
  id: string;
  name: string;
  repo_path: string;
  base_branch: string;
  collab_mode: CollabMode;
  lead_agent_id: string | null;
  max_auto_hops: number;
  anti_sycophancy: boolean;
  roundtable_all?: boolean;
  rolling_summary: string;
  pinned_context?: string;
  compact_summary?: string;
  compacted_before_seq?: number;
  cold_start_context_limit?: number;
  run_budget_secs?: number;
  verify_command?: string;
  worktree_env_files: string[];
  local_only: boolean;
  policy_overrides?: RoomPolicyOverrides;
  status: RoomStatus;
  created_at: number;
}

export interface Agent {
  id: string;
  room_id: string;
  handle: string;
  display_name: string;
  adapter_type: string;
  model: string | null;
  reasoning: string | null;
  write_mode: WriteMode;
  system_prompt: string;
  external_session_id: string | null;
  adapter_config: Record<string, unknown>;
  capabilities: Record<string, unknown>;
  status: AgentStatus;
  last_seen_seq?: number;
  fallback_models?: string[] | null;
}

export interface WorktreeRecord {
  id: string;
  room_id: string;
  agent_id: string;
  branch_name: string;
  worktree_path: string;
  base_commit: string;
  verify_status: VerifyStatus;
  verify_summary: Record<string, unknown> | null;
  status: WorktreeStatus;
  created_at: number;
}

export interface PlanTask {
  target: string;
  worktree: boolean;
  task: string;
}

export interface DispatchPlan {
  summary: string;
  tasks: PlanTask[];
}

export interface DecisionOption {
  id: string;
  label: string;
  detail: string;
  recommended: boolean;
}

export interface Message {
  id: string;
  room_id: string;
  chain_id: string | null;
  reply_to_id: string | null;
  sender_handle: string;
  msg_type: MsgType;
  mentions: string[];
  summary_text: string;
  detail: Record<string, unknown> | null;
  is_resolved: boolean;
  created_at: number;
}

export interface UsageSummary {
  date_str: string;
  total_cost_usd: number;
  input_tokens: number;
  output_tokens: number;
  calls: number;
}

export interface BootstrapPayload {
  rooms: Room[];
  usage_today: UsageSummary;
  daily_cost_limit: number;
  pipe_name: string;
  pending_count: number;
}

export interface QueuedMessageInfo {
  id: string;
  room_id: string;
  target_handles: string[];
  text: string;
  image_path: string | null;
  reply_to_id: string | null;
  created_at: number;
}

export interface RoomSnapshot {
  room: Room;
  agents: Agent[];
  messages: Message[];
  worktrees: WorktreeRecord[];
  pending_decisions: Message[];
  online_mcp_handles?: string[];
  mcp_states?: Record<string, "listening" | "working" | "connected" | "offline" | string>;
  queued_messages?: QueuedMessageInfo[];
  pending_turns?: PendingTurnInfo[];
  resolved_policy?: CollabPolicy;
}

export interface CheckpointInfo {
  ref_name: string;
  commit_sha: string;
  label: string;
  created_at: number;
}

export interface DiffFileStat {
  path: string;
  status: string;
  additions: number;
  deletions: number;
}

export interface WorktreeDiff {
  branch_name: string;
  base_branch: string;
  files: DiffFileStat[];
  unified_diff: string;
}

export interface MergePrecheck {
  can_merge: boolean;
  conflicted_files: string[];
  message: string;
}

export interface MergeOutcome {
  merged: boolean;
  merge_commit: string | null;
  conflicted_files: string[];
  message: string;
  main_dirty?: boolean;
}

export interface SkillRecord {
  name: string;
  scope: string;
  canonical_path: string;
  description: string;
  updated_at: number;
}

export interface McpServerRecord {
  id: string;
  transport: string;
  config: Record<string, unknown>;
  lazy: boolean;
  allowed_agents: string[];
  enabled: boolean;
}

export interface PairingCodeInfo {
  code: string;
  expires_at: number;
}

export type MeshLinkMode = "lan" | "direct_wan" | "p2p" | "relay";
export type MeshRoutingPolicy = "auto" | "relay_only" | "iroh_only" | "lan_only";

export interface MeshSettings {
  routing_policy: MeshRoutingPolicy;
  relay_mode: "default" | "custom";
  custom_relay_url: string | null;
  relay_auth_key: string | null;
  has_relay_auth_key?: boolean;
  clear_relay_auth_key?: boolean;
  relay_proxy_url?: string | null;
  iroh_enabled: boolean;
}

export interface InviteBundle {
  invite_code: string;
  pair_code: string;
  expires_at: number;
  attempts_left: number;
  lan_addrs: string[];
  relay_url: string | null;
  iroh_endpoint_id: string | null;
  mode: string;
}

export interface ParsedInvitePreview {
  valid: boolean;
  expired: boolean;
  node_id?: string | null;
  node_name: string;
  lan_addrs: string[];
  relay_url: string | null;
  relay_channel: string | null;
  iroh_endpoint_id: string | null;
  iroh_relay: string | null;
  iroh_addrs: string[];
  pair_code: string;
  expires_at: number;
  error: string | null;
}

export interface DialStateInfo {
  node_id: string;
  node_name: string;
  phase:
    | "idle"
    | "probing_lan"
    | "hole_punching"
    | "relaying"
    | "waiting_backoff"
    | "rejected"
    | "cancelled"
    | "connected"
    | string;
  detail: string;
  attempt: number;
  updated_at: number;
}

export interface AuthorizedPeerInfo {
  token_id: string;
  peer_node_id: string;
  peer_name: string;
  issued_at: number;
  last_used_at: number | null;
  revoked_at: number | null;
  online: boolean;
}

export interface RemoteNodeProfile {
  node_id: string;
  node_name: string;
  endpoints: string[];
  proxy_url: string | null;
  transport_mode: string;
  enabled: boolean;
  updated_at: number;
  relay_url?: string | null;
  relay_channel?: string | null;
  iroh_endpoint_id?: string | null;
  iroh_relay_url?: string | null;
  iroh_addrs?: string[];
  auto_connect?: boolean;
  last_connected_at?: number | null;
  last_error?: string | null;
}

export interface RemoteNodeInfo {
  node_id: string;
  node_name: string;
  os: string;
  arch: string;
  harnesses: string[];
  toolchains: string[];
  default_workdir: string | null;
  connected_at: number;
  online: boolean;
  link_mode?: MeshLinkMode;
  rtt_ms?: number | null;
  active_endpoint?: string;
  relay_url?: string | null;
  proxy_mode?: string;
  iroh_endpoint_id?: string | null;
  paired_at?: number | null;
  last_seen_at?: number;
}

export interface RemoteDiffRecord {
  task_id: string;
  room_id: string;
  node_id: string;
  agent_handle: string;
  branch_name: string;
  unified_diff: string;
  patch_bundle: string;
  received_at: number;
}

export interface MeshInfoPayload {
  bind_addr: string;
  has_master_token: boolean;
  self_node: RemoteNodeInfo;
  nodes: RemoteNodeInfo[];
  exe_path: string;
  lan_addrs: string[];
  iroh_available: boolean;
  iroh_endpoint_id: string | null;
  pairing_attempts_left?: number;
  dial_states: DialStateInfo[];
  authorized_peers: AuthorizedPeerInfo[];
  settings: MeshSettings;
}

export interface DetectedHarness {
  id: string;
  display_name: string;
  bin_path: string;
  available: boolean;
  adapter_type?: string;
  transport?: string;
}

export interface ModelOption {
  id: string;
  label: string;
  group?: string;
}

export interface AgentModelsInfo {
  default_model: string | null;
  current_model: string | null;
  current_reasoning: string | null;
  supports_reasoning: boolean;
  reasoning_options: string[];
  models: ModelOption[];
  source: string;
}

export interface DetectedGuiIde {
  id: string;
  display_name: string;
  config_path: string;
  detected: boolean;
  already_injected: boolean;
  path_stale?: boolean;
  configured_command?: string | null;
}

export type ThemeMode = "dark" | "light" | "warm" | "dopamine";

export interface SkillDiffItem {
  name: string;
  remote_node_id: string;
  remote_node_name: string;
  status: "synced" | "remote_only" | "local_only" | "conflict" | "node_exclusive" | string;
  local_hash: string | null;
  remote_hash: string | null;
  local_node_scope: string | null;
  remote_node_scope: string | null;
  description: string;
}

export interface SkillCompareResult {
  name: string;
  remote_node_id: string;
  remote_node_name: string;
  local_content: string;
  remote_content: string;
  unified_diff: string;
}

export interface McpToolSchema {
  server_id: string;
  name: string;
  description: string;
  input_schema: Record<string, unknown>;
}

export interface LocalMcpServerStatus {
  id: string;
  transport: string;
  exposed: boolean;
  tools: McpToolSchema[];
  last_error: string | null;
  owners?: string[];
}

export interface RemoteMcpCatalogEntry {
  node_id: string;
  node_name: string;
  server_id: string;
  transport: string;
  tools: McpToolSchema[];
  exposed: boolean;
}

export interface StatelessMcpTemplate {
  server_id: string;
  transport: string;
  command: string | null;
  args: string[];
  env_keys: string[];
}

export interface RemoteNodeMcpCatalog {
  node_id: string;
  node_name: string;
  entries: RemoteMcpCatalogEntry[];
  templates: StatelessMcpTemplate[];
}

export interface McpGatewaySnapshot {
  local_servers: LocalMcpServerStatus[];
  remote_nodes: RemoteNodeMcpCatalog[];
}

export type LogLevel = "debug" | "info" | "warn" | "error";
export type LogCategory = "action" | "system" | "error" | "debug";

export interface LogEntry {
  id: string;
  ts: number;
  level: LogLevel;
  category: LogCategory;
  source: string;
  title: string;
  detail?: string;
  room_id?: string;
  duration_ms?: number;
}

export type HubEvent =
  | { type: "room_updated"; room_id: string }
  | {
      type: "agent_status_changed";
      room_id: string;
      agent_handle: string;
      status: AgentStatus;
      label: string;
    }
  | { type: "message_added"; room_id: string; message: Message }
  | { type: "message_updated"; room_id: string; message_id: string }
  | {
      type: "tool_trace";
      room_id: string;
      agent_handle: string;
      tool: string;
      summary: string;
    }
  | {
      type: "text_delta";
      room_id: string;
      agent_handle: string;
      text: string;
    }
  | { type: "worktree_updated"; room_id: string }
  | { type: "usage_updated"; summary: UsageSummary }
  | { type: "nodes_updated" }
  | { type: "log_entry"; entry: LogEntry };

export interface VerifyResult {
  passed: boolean;
  exit_code: number;
  duration_ms: number;
  command: string;
  output_tail: string;
  timed_out: boolean;
  cancelled: boolean;
}

export type ArtifactKind = "doc" | "code" | "diagram" | "table";

export interface Artifact {
  id: string;
  room_id: string;
  title: string;
  kind: ArtifactKind | string;
  pinned: boolean;
  active_version: number;
  latest_content: string;
  author_handle: string;
  source_msg_id: string | null;
  created_at: number;
  updated_at: number;
}

export interface ArtifactRevision {
  id: string;
  artifact_id: string;
  version: number;
  content: string;
  author_handle: string;
  source_msg_id: string | null;
  note: string;
  created_at: number;
}
