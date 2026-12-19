import { memo, useEffect, useMemo, useState } from "react";
import {
  Check,
  ChevronDown,
  ExternalLink,
  FolderOpen,
  GitBranch,
  GitMerge,
  Laptop,
  PanelRightClose,
  Plug,
  RefreshCw,
  RotateCcw,
  Search,
  Share2,
  ShieldCheck,
  Sparkles,
  Trash2,
} from "lucide-react";
import { openPath } from "@tauri-apps/plugin-opener";
import { api } from "../api";
import { logUiSuccess, logUiWarn } from "../logStore";
import type {
  Agent,
  CheckpointInfo,
  McpGatewaySnapshot,
  McpServerRecord,
  McpToolSchema,
  MergePrecheck,
  MeshInfoPayload,
  PairingCodeInfo,
  RemoteDiffRecord,
  RemoteNodeProfile,
  Room,
  SkillCompareResult,
  SkillDiffItem,
  SkillRecord,
  StatelessMcpTemplate,
  WorktreeDiff,
  WorktreeRecord,
} from "../types";

interface InspectorPaneProps {
  room: Room | null;
  agents: Agent[];
  worktrees: WorktreeRecord[];
  skills: SkillRecord[];
  mcpServers: McpServerRecord[];
  meshInfo: MeshInfoPayload | null;
  width: number;
  onRefreshRoom: () => void;
  onSyncAssets: () => void;
  onSendInlineComment: (agentHandle: string, file: string, line: number, note: string) => void;
  onUseSkill: (skillName: string) => void;
  onBindRoomDirectory: () => void;
  onCollapse?: () => void;
}

interface ParsedDiffLine {
  kind: "meta" | "ctx" | "add" | "del";
  lineNo: number | null;
  text: string;
}

function parseUnifiedDiff(raw: string): { file: string; lines: ParsedDiffLine[] }[] {
  const sections: { file: string; lines: ParsedDiffLine[] }[] = [];
  let current: { file: string; lines: ParsedDiffLine[] } | null = null;
  let oldLine = 0;
  let newLine = 0;

  for (const line of raw.split("\n")) {
    if (line.startsWith("diff --git ")) {
      // Fallback extraction; `+++ b/...` or `--- a/...` below provides the exact unambiguous path.
      const m = line.match(/^diff --git "?a\/.+?"? "?b\/(.+?)"?$/);
      current = { file: m ? m[1] : line, lines: [] };
      sections.push(current);
      continue;
    }
    if (!current) continue;
    if (line.startsWith("+++ ")) {
      const target = line.slice(4).trim().replace(/^"|"$/g, "");
      if (target !== "/dev/null") {
        current.file = target.startsWith("b/") ? target.slice(2) : target;
      }
      continue;
    }
    if (line.startsWith("--- ")) {
      const src = line.slice(4).trim().replace(/^"|"$/g, "");
      if (src !== "/dev/null" && current.file.includes(" a/")) {
        current.file = src.startsWith("a/") ? src.slice(2) : src;
      }
      continue;
    }
    if (
      line.startsWith("index ") ||
      line.startsWith("new file mode") ||
      line.startsWith("deleted file mode") ||
      line.startsWith("similarity index") ||
      line.startsWith("rename from ") ||
      line.startsWith("rename to ") ||
      line.startsWith("Binary files ") ||
      line.startsWith("\\ No newline")
    ) {
      continue;
    }
    if (line.startsWith("@@")) {
      const mOld = line.match(/-(\d+)/);
      const mNew = line.match(/\+(\d+)/);
      oldLine = mOld ? parseInt(mOld[1], 10) : 1;
      newLine = mNew ? parseInt(mNew[1], 10) : 1;
      current.lines.push({ kind: "meta", lineNo: null, text: line });
    } else if (line.startsWith("+")) {
      current.lines.push({ kind: "add", lineNo: newLine++, text: line });
    } else if (line.startsWith("-")) {
      current.lines.push({ kind: "del", lineNo: oldLine++, text: line });
    } else {
      oldLine++;
      current.lines.push({ kind: "ctx", lineNo: newLine++, text: line });
    }
  }
  return sections;
}

export const InspectorPane = memo(function InspectorPane({
  room,
  agents,
  worktrees,
  skills,
  mcpServers,
  meshInfo,
  width,
  onRefreshRoom,
  onSyncAssets,
  onSendInlineComment,
  onUseSkill,
  onBindRoomDirectory,
  onCollapse,
}: InspectorPaneProps) {
  const [tab, setTab] = useState<"diff" | "assets">("diff");
  const [agentFilter, setAgentFilter] = useState<string>("all");
  const [assetQuery, setAssetQuery] = useState("");
  const [meshExpanded, setMeshExpanded] = useState(false);
  // "main" = main repository direct diff/checkpoints; otherwise a specific Worktree ID
  const [selectedWtId, setSelectedWtId] = useState<string>("main");
  const [diff, setDiff] = useState<WorktreeDiff | null>(null);
  const [mainDiff, setMainDiff] = useState<WorktreeDiff | null>(null);
  const [mainCheckpoints, setMainCheckpoints] = useState<CheckpointInfo[]>([]);
  const [showMainCheckpoints, setShowMainCheckpoints] = useState(false);
  const [mainDirtyMerge, setMainDirtyMerge] = useState(false);
  const [precheck, setPrecheck] = useState<MergePrecheck | null>(null);
  const [busy, setBusy] = useState(false);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [commentTarget, setCommentTarget] = useState<{ file: string; line: number } | null>(null);
  const [commentText, setCommentText] = useState("");
  const [skillModal, setSkillModal] = useState(false);
  const [skillName, setSkillName] = useState("");
  const [skillBody, setSkillBody] = useState("");
  const [copiedHint, setCopiedHint] = useState<string | null>(null);
  const [pairing, setPairing] = useState<PairingCodeInfo | null>(null);
  const [nodeProfiles, setNodeProfiles] = useState<RemoteNodeProfile[]>([]);
  const [nodeEditorOpen, setNodeEditorOpen] = useState(false);
  const [profName, setProfName] = useState("");
  const [profEndpoints, setProfEndpoints] = useState("");
  const [profProxy, setProfProxy] = useState("direct");
  const [connectPairCode, setConnectPairCode] = useState("");
  const [remoteDiffs, setRemoteDiffs] = useState<RemoteDiffRecord[]>([]);
  const [checkpoints, setCheckpoints] = useState<CheckpointInfo[]>([]);
  const [showCheckpoints, setShowCheckpoints] = useState(false);
  const [skillDiffs, setSkillDiffs] = useState<SkillDiffItem[]>([]);
  const [skillCompare, setSkillCompare] = useState<SkillCompareResult | null>(null);
  const [mergedSkillDraft, setMergedSkillDraft] = useState("");
  const [skillSyncHint, setSkillSyncHint] = useState<string | null>(null);
  const [mcpGw, setMcpGw] = useState<McpGatewaySnapshot | null>(null);
  const [mcpHint, setMcpHint] = useState<string | null>(null);
  const [mcpCallOutput, setMcpCallOutput] = useState<string | null>(null);
  const [pendingTemplate, setPendingTemplate] = useState<StatelessMcpTemplate | null>(null);
  const [templateEnvValues, setTemplateEnvValues] = useState<Record<string, string>>({});
  const [pendingProxyTool, setPendingProxyTool] = useState<{
    nodeId: string;
    nodeName: string;
    serverId: string;
    tool: McpToolSchema;
  } | null>(null);
  const [proxyArgsJson, setProxyArgsJson] = useState("{}");

  // Reset room-scoped transient inspector state whenever switching rooms.
  useEffect(() => {
    setSelectedWtId("main");
    setStatusMsg(null);
    setMainDirtyMerge(false);
    setCommentTarget(null);
    setCommentText("");
    setShowCheckpoints(false);
    setShowMainCheckpoints(false);
    setSkillCompare(null);
    setMcpCallOutput(null);
    setPendingTemplate(null);
    setTemplateEnvValues({});
    setPendingProxyTool(null);
    setAgentFilter("all");
    setMcpHint(null);
    setSkillSyncHint(null);
    setCopiedHint(null);
    setSkillModal(false);
    setSkillName("");
    setSkillBody("");
    if (room && !room.repo_path) {
      setTab("assets");
    }
  }, [room?.id]);

  useEffect(() => {
    if (room && !room.repo_path) {
      setTab("assets");
    }
  }, [room?.repo_path]);

  useEffect(() => {
    // Only scan disk for MCP/Skill/Node assets when the user is actually viewing Tab 2
    if (tab !== "assets") return;
    let cancelled = false;
    api.listRemoteNodeProfiles().then((v) => !cancelled && setNodeProfiles(v)).catch(() => {});
    if ((meshInfo?.nodes.length ?? 0) > 0) {
      api
        .listCrossMachineSkillDiffs(room?.id ?? null)
        .then((v) => !cancelled && setSkillDiffs(v))
        .catch(() => !cancelled && setSkillDiffs([]));
    } else {
      setSkillDiffs([]);
    }
    api.mcpGatewaySnapshot().then((v) => !cancelled && setMcpGw(v)).catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [tab, meshInfo, room?.id, skills, mcpServers]);

  const roomId = room?.id ?? null;

  useEffect(() => {
    if (!roomId) {
      setRemoteDiffs([]);
      return;
    }
    let cancelled = false;
    api
      .listRemoteDiffs(roomId)
      .then((v) => !cancelled && setRemoteDiffs(v))
      .catch(() => !cancelled && setRemoteDiffs([]));
    return () => {
      cancelled = true;
    };
  }, [roomId, meshInfo]);

  const activeWorktrees = useMemo(
    () => worktrees.filter((w) => w.status !== "cleaned"),
    [worktrees],
  );

  const selectedWt = useMemo(() => {
    if (selectedWtId === "main") return null;
    return activeWorktrees.find((w) => w.id === selectedWtId) ?? null;
  }, [activeWorktrees, selectedWtId]);
  const selectedWtIdVal = selectedWt?.id ?? null;

  const selectedAgent = useMemo(
    () => agents.find((a) => a.id === selectedWt?.agent_id) ?? null,
    [agents, selectedWt],
  );

  useEffect(() => {
    if (!roomId || !selectedWtIdVal) {
      setCheckpoints([]);
      return;
    }
    let cancelled = false;
    api
      .listCheckpoints(roomId, selectedWtIdVal)
      .then((v) => !cancelled && setCheckpoints(v))
      .catch(() => !cancelled && setCheckpoints([]));
    return () => {
      cancelled = true;
    };
  }, [roomId, selectedWtIdVal, diff, worktrees]);

  useEffect(() => {
    if (!roomId || !selectedWtIdVal) {
      setDiff(null);
      setPrecheck(null);
      return;
    }
    let cancelled = false;
    api
      .inspectWorktree(roomId, selectedWtIdVal)
      .then((d) => !cancelled && setDiff(d))
      .catch(() => !cancelled && setDiff(null));
    api
      .precheckMerge(roomId, selectedWtIdVal)
      .then((p) => !cancelled && setPrecheck(p))
      .catch(() => !cancelled && setPrecheck(null));
    return () => {
      cancelled = true;
    };
  }, [roomId, selectedWtIdVal, worktrees]);

  useEffect(() => {
    if (!roomId || selectedWtIdVal || !room?.repo_path || !room?.base_branch) {
      setMainDiff(null);
      setMainCheckpoints([]);
      return;
    }
    let cancelled = false;
    api
      .inspectMainRepo(roomId)
      .then((d) => !cancelled && setMainDiff(d))
      .catch(() => !cancelled && setMainDiff(null));
    api
      .listMainCheckpoints(roomId)
      .then((cps) => !cancelled && setMainCheckpoints(cps))
      .catch(() => !cancelled && setMainCheckpoints([]));
    return () => {
      cancelled = true;
    };
  }, [roomId, room?.repo_path, room?.base_branch, selectedWtIdVal, tab, worktrees]);

  const parsedSections = useMemo(
    () => (diff ? parseUnifiedDiff(diff.unified_diff) : []),
    [diff],
  );
  const parsedMainSections = useMemo(
    () => (mainDiff ? parseUnifiedDiff(mainDiff.unified_diff) : []),
    [mainDiff],
  );

  // Deduplicate skills by name (prefer shared over agent-only when promoted)
  const dedupedSkills = useMemo(() => {
    const map = new Map<string, SkillRecord>();
    for (const s of skills) {
      const existing = map.get(s.name);
      if (!existing || (s.scope === "shared" && existing.scope !== "shared")) {
        map.set(s.name, s);
      }
    }
    return Array.from(map.values()).sort((a, b) => a.name.localeCompare(b.name));
  }, [skills]);

  const localMcps = useMemo(() => {
    if (mcpGw?.local_servers) return mcpGw.local_servers;
    return mcpServers
      .filter((s) => s.id.toLowerCase() !== "agora")
      .map((s) => ({
        id: s.id,
        transport: s.transport,
        exposed: false,
        tools: [],
        last_error: null,
        owners: s.allowed_agents,
      }));
  }, [mcpGw, mcpServers]);

  const filteredMcps = useMemo(() => {
    const q = assetQuery.trim().toLowerCase();
    return localMcps.filter((m) => {
      const owners = (m.owners ?? []).map((o) => o.toLowerCase());
      if (agentFilter === "shared") {
        if (!(owners.length > 1 || owners.includes("*"))) return false;
      } else if (agentFilter !== "all") {
        const matchesFilter =
          owners.includes(agentFilter) ||
          owners.includes("*") ||
          (agentFilter === "claude-desktop" && owners.includes("claude")) ||
          (agentFilter === "claude" && owners.includes("claude-desktop"));
        if (!matchesFilter) return false;
      }
      if (!q) return true;
      return (
        m.id.toLowerCase().includes(q) ||
        owners.some((o) => o.includes(q)) ||
        m.tools.some((t) => t.name.toLowerCase().includes(q))
      );
    });
  }, [localMcps, agentFilter, assetQuery]);

  const filteredSkills = useMemo(() => {
    const q = assetQuery.trim().toLowerCase();
    return dedupedSkills.filter((s) => {
      const sc = s.scope.toLowerCase();
      if (agentFilter === "shared") {
        if (sc !== "shared") return false;
      } else if (agentFilter !== "all") {
        if (sc !== "shared" && sc !== `${agentFilter}-only`) return false;
      }
      if (!q) return true;
      return (
        s.name.toLowerCase().includes(q) ||
        (s.description || "").toLowerCase().includes(q)
      );
    });
  }, [dedupedSkills, agentFilter, assetQuery]);

  const onlinePeerCount = meshInfo?.nodes.length ?? 0;
  const showCrossMachineFull = onlinePeerCount > 0 || meshExpanded;

  function humanScopeLabel(scope: string): { text: string; shared: boolean } {
    if (scope === "shared") return { text: "全员共享", shared: true };
    if (scope === "node_only") return { text: "仅本机", shared: false };
    if (scope.endsWith("-only")) {
      return { text: `仅 @${scope.replace(/-only$/, "")}`, shared: false };
    }
    return { text: scope, shared: false };
  }

  async function handleMerge(
    strategy: "clean_only" | "auto_stash" | "apply_patch" = "clean_only",
  ) {
    if (!room || !selectedWt) return;
    setBusy(true);
    setStatusMsg(null);
    setMainDirtyMerge(false);
    try {
      const res = await api.mergeWorktree(room.id, selectedWt.id, true, strategy);
      setStatusMsg(res.message);
      if (res.merged) {
        logUiSuccess(res.message || "Worktree 变更已合入主分支", { source: "Git" });
      } else {
        logUiWarn(res.message || "合入未完成，请检查冲突或主目录改动", { source: "Git" });
        if (res.main_dirty) {
          setMainDirtyMerge(true);
        }
      }
      onRefreshRoom();
    } catch (e) {
      setStatusMsg(String(e));
    } finally {
      setBusy(false);
    }
  }

  async function handleSyncFromMain() {
    if (!room || !selectedWt) return;
    setBusy(true);
    setStatusMsg(null);
    try {
      const msg = await api.syncWorktreeFromMain(room.id, selectedWt.id);
      setStatusMsg(msg);
      logUiSuccess(msg || "已同步主目录最新改动到 Worktree", { source: "Git" });
      const d = await api.inspectWorktree(room.id, selectedWt.id);
      setDiff(d);
      onRefreshRoom();
    } catch (e) {
      setStatusMsg(String(e));
    } finally {
      setBusy(false);
    }
  }

  async function handleVerify() {
    if (!room || !selectedWt) return;
    setBusy(true);
    setStatusMsg("正在运行 hermes verify...");
    try {
      await api.verifyWorktree(room.id, selectedWt.id, true);
      setStatusMsg("Verify 执行完成");
      logUiSuccess("Worktree Verify 执行完成", { source: "Git" });
      onRefreshRoom();
    } catch (e) {
      setStatusMsg(String(e));
    } finally {
      setBusy(false);
    }
  }

  async function handleSaveSkill() {
    if (!skillName.trim() || !skillBody.trim()) return;
    try {
      await api.saveDistilledSkill(skillName.trim(), "shared", skillBody.trim());
      logUiSuccess(`已保存共享技能「${skillName.trim()}」`, { source: "Assets" });
      setSkillModal(false);
      setSkillName("");
      setSkillBody("");
      onSyncAssets();
    } catch {
      // Already logged & toasted by api.saveDistilledSkill
    }
  }

  return (
    <aside
      style={{ width }}
      className="shrink-0 bg-[var(--sidebar)] flex flex-col min-h-0"
    >
      {/* Segmented Tabs */}
      <div className="h-[38px] shrink-0 px-2.5 border-b border-[var(--border)] flex items-center gap-1 text-xs">
        <button
          onClick={() => setTab("diff")}
          className={`px-2.5 py-1 rounded-md font-medium transition ${
            tab === "diff"
              ? "bg-[var(--card)] border border-[var(--border)] text-[var(--fg)]"
              : "text-[var(--muted)] hover:text-[var(--fg)]"
          }`}
        >
          变更审查
        </button>
        <button
          onClick={() => setTab("assets")}
          className={`px-2.5 py-1 rounded-md font-medium transition ${
            tab === "assets"
              ? "bg-[var(--card)] border border-[var(--border)] text-[var(--fg)]"
              : "text-[var(--muted)] hover:text-[var(--fg)]"
          }`}
        >
          MCP 与技能
        </button>
        {onCollapse && (
          <button
            type="button"
            onClick={onCollapse}
            title="折叠右侧审查栏"
            className="ml-auto p-1 rounded-md text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--card)] transition"
          >
            <PanelRightClose className="w-3.5 h-3.5" />
          </button>
        )}
      </div>

      {tab === "diff" ? (
        <div className="flex-1 min-h-0 p-2.5 flex flex-col gap-2.5 overflow-y-auto scroll-thin text-xs">
          {/* Remote Peer Returned Diffs & One-Click git apply */}
          {remoteDiffs.length > 0 && (
            <div className="p-2.5 rounded-xl border border-[var(--primary)]/50 bg-[var(--card)] space-y-2">
              <div className="font-semibold text-[var(--primary)]">
                远端电脑回传补丁 ({remoteDiffs.length})
              </div>
              {remoteDiffs.map((rd) => (
                <div
                  key={rd.task_id}
                  className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5"
                >
                  <div className="flex items-center justify-between">
                    <span className="font-medium truncate">
                      @{rd.agent_handle} ({rd.node_id})
                    </span>
                    <span className="font-mono text-[var(--muted)] shrink-0">
                      {rd.branch_name}
                    </span>
                  </div>
                  <pre className="font-mono text-[11px] text-[var(--muted)] max-h-24 overflow-y-auto scroll-thin whitespace-pre-wrap break-all">
                    {rd.unified_diff.slice(0, 600)}
                  </pre>
                  <button
                    disabled={busy}
                    onClick={async () => {
                      if (!room || busy) return;
                      setBusy(true);
                      try {
                        const msg = await api.applyRemotePatch(room.id, rd.patch_bundle);
                        setStatusMsg(msg);
                        const refreshed = await api.listRemoteDiffs(room.id).catch(() => []);
                        setRemoteDiffs(refreshed);
                        onRefreshRoom();
                      } catch (e) {
                        setStatusMsg(String(e));
                      } finally {
                        setBusy(false);
                      }
                    }}
                    className="w-full py-1 rounded bg-[var(--primary)] text-white font-medium hover:opacity-90 disabled:opacity-50"
                  >
                    应用远端补丁至本机工作区 (git apply)
                  </button>
                </div>
              ))}
            </div>
          )}

          {/* Workspace Directory Bar (Bind / Change directory anytime) */}
          {room && !room.repo_path ? (
            <div className="p-4 rounded-xl border border-dashed border-[var(--border)] bg-[var(--card)]/60 text-center space-y-2.5">
              <div className="text-[var(--fg)] font-medium">当前为自由讨论工作区</div>
              <p className="text-[var(--muted)] leading-relaxed">
                暂未绑定本地目录，可直接群聊、查资料、讨论方案；需要开始写代码时随时绑定目录即可升级，历史会话完整保留。
              </p>
              <button
                onClick={onBindRoomDirectory}
                className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90"
              >
                <FolderOpen className="w-3.5 h-3.5" /> 绑定本地目录
              </button>
            </div>
          ) : (
            <>
              {room && room.repo_path && (
                <div className="px-2.5 py-2 rounded-lg border border-[var(--border)] bg-[var(--card)] flex items-center justify-between gap-2">
                  <span
                    title={room.repo_path}
                    className="inline-flex items-center gap-1.5 min-w-0 text-[var(--muted)]"
                  >
                    <FolderOpen className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                    <span className="truncate font-mono text-[11px] text-[var(--fg)]/85">
                      {room.repo_path}
                    </span>
                  </span>
                  <button
                    onClick={onBindRoomDirectory}
                    className="shrink-0 text-[11px] text-[var(--primary)] hover:underline font-medium"
                  >
                    更换目录
                  </button>
                </div>
              )}

              {/* Always-accessible switcher: Main Repo vs Active Worktrees */}
              {room && room.repo_path && room.base_branch && activeWorktrees.length > 0 && (
                <div className="flex gap-1 overflow-x-auto pb-0.5 scrollbar-none">
                  <button
                    onClick={() => setSelectedWtId("main")}
                    className={`px-2 py-1 rounded border text-xs font-medium shrink-0 transition ${
                      !selectedWt
                        ? "border-[var(--primary)] bg-[var(--card)] text-[var(--primary)]"
                        : "border-[var(--border)] text-[var(--muted)] hover:text-[var(--fg)]"
                    }`}
                  >
                    主目录 ({room.base_branch})
                  </button>
                  {activeWorktrees.map((w) => (
                    <button
                      key={w.id}
                      onClick={() => setSelectedWtId(w.id)}
                      className={`px-2 py-1 rounded border text-xs font-mono shrink-0 transition ${
                        w.id === selectedWt?.id
                          ? "border-[var(--primary)] bg-[var(--card)] text-[var(--primary)]"
                          : "border-[var(--border)] text-[var(--muted)] hover:text-[var(--fg)]"
                      }`}
                    >
                      {w.branch_name.split("/").pop()}
                    </button>
                  ))}
                </div>
              )}

              {!selectedWt ? (
                room && room.repo_path && !room.base_branch ? (
                  <div className="p-4 rounded-xl border border-dashed border-[var(--border)] text-[var(--muted)] text-center leading-relaxed">
                    当前目录不是 Git 仓库，Agent 将直接读写该目录中的文件（不启用 Worktree 分支隔离）。
                  </div>
                ) : (
                  <div className="space-y-2.5">
                    <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-semibold text-[var(--fg)] inline-flex items-center gap-1.5">
                          <GitBranch className="w-3.5 h-3.5 text-[var(--primary)]" />
                          主目录实时变更 · {room?.base_branch}
                        </span>
                        <div className="flex items-center gap-1.5 shrink-0">
                          <button
                            onClick={() => setShowMainCheckpoints((v) => !v)}
                            title={`主目录安全快照 (${mainCheckpoints.length})`}
                            className="inline-flex items-center gap-1 px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[11px] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            <RotateCcw className="w-3 h-3" /> 快照 ({mainCheckpoints.length})
                          </button>
                          <button
                            onClick={() => {
                              if (!room) return;
                              api.inspectMainRepo(room.id).then(setMainDiff).catch(() => {});
                              api.listMainCheckpoints(room.id).then(setMainCheckpoints).catch(() => {});
                            }}
                            title="刷新主目录变更"
                            className="p-1 rounded border border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            <RefreshCw className="w-3 h-3" />
                          </button>
                        </div>
                      </div>
                      <div className="text-[11px] text-[var(--muted)] leading-relaxed">
                        当前为「主目录直连协同」模式，所有成员实时共享最新代码；每次 CLI 动手前均会自动保存隐藏快照。
                      </div>
                      {statusMsg && <div className="text-[11px] text-[var(--primary)]">{statusMsg}</div>}
                      {showMainCheckpoints && (
                        <div className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                          <div className="text-[11px] font-medium text-[var(--fg)]">
                            主目录时间旅行快照（一键回滚）
                          </div>
                          {mainCheckpoints.length === 0 ? (
                            <div className="text-[11px] text-[var(--muted)]">暂无主目录快照</div>
                          ) : (
                            <div className="space-y-1 max-h-36 overflow-y-auto scroll-thin">
                              {mainCheckpoints.slice(0, 12).map((cp) => (
                                <div
                                  key={cp.ref_name}
                                  className="flex items-center justify-between gap-2 text-[11px]"
                                >
                                  <span className="truncate text-[var(--muted)]">{cp.label}</span>
                                  <button
                                    disabled={busy}
                                    onClick={async () => {
                                      if (!room) return;
                                      setBusy(true);
                                      try {
                                        const msg = await api.rollbackMainCheckpoint(room.id, cp.ref_name);
                                        setStatusMsg(msg);
                                        setMainDiff(await api.inspectMainRepo(room.id));
                                      } catch (e) {
                                        setStatusMsg(String(e));
                                      } finally {
                                        setBusy(false);
                                      }
                                    }}
                                    className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[10px] shrink-0"
                                  >
                                    回滚到此
                                  </button>
                                </div>
                              ))}
                            </div>
                          )}
                        </div>
                      )}
                    </div>

                    <div className="rounded-xl border border-[var(--border)] bg-[var(--card)] overflow-hidden">
                      <div className="px-3 py-2 border-b border-[var(--border)] flex items-center justify-between text-[var(--muted)]">
                        <span className="font-medium text-[var(--fg)]">
                          主目录变更 ({mainDiff?.files.length ?? 0})
                        </span>
                        <span className="text-[11px]">含未提交修改</span>
                      </div>
                      {!mainDiff || mainDiff.files.length === 0 ? (
                        <div className="p-4 text-center text-[var(--muted)]">
                          主目录工作区干净，暂无未提交改动
                        </div>
                      ) : (
                        <div className="p-2 space-y-2">
                          <div className="space-y-1">
                            {mainDiff.files.map((f) => (
                              <div
                                key={f.path}
                                className="flex items-center justify-between gap-2 px-2 py-1 rounded bg-[var(--bg)] font-mono text-[11px]"
                              >
                                <span className="truncate">{f.path}</span>
                                <span className="shrink-0 tabular-nums">
                                  <span className="text-[#22c55e]">+{f.additions}</span>{" "}
                                  <span className="text-[#ef4444]">-{f.deletions}</span>
                                </span>
                              </div>
                            ))}
                          </div>
                          {parsedMainSections.slice(0, 6).map((sec) => (
                            <div
                              key={sec.file}
                              className="rounded-lg border border-[var(--border)] bg-[var(--bg)] overflow-hidden"
                            >
                              <div className="px-2 py-1 border-b border-[var(--border)] font-mono text-[11px] text-[var(--muted)] truncate">
                                {sec.file}
                              </div>
                              <div className="font-mono text-[11px] max-h-48 overflow-auto scroll-thin">
                                {sec.lines.slice(0, 120).map((ln, idx) => (
                                  <div
                                    key={idx}
                                    className={`px-2 py-0.5 whitespace-pre ${
                                      ln.kind === "add"
                                        ? "bg-[#22c55e]/12 text-[#22c55e]"
                                        : ln.kind === "del"
                                          ? "bg-[#ef4444]/12 text-[#f87171]"
                                          : ln.kind === "meta"
                                            ? "text-[var(--primary)]/80 bg-[var(--card)]/50"
                                            : "text-[var(--muted)]"
                                    }`}
                                  >
                                    {ln.text}
                                  </div>
                                ))}
                              </div>
                            </div>
                          ))}
                        </div>
                      )}
                    </div>
                  </div>
                )
              ) : (
                <>
              {/* Worktree Summary Card */}
              <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2.5">
                <div className="flex items-center justify-between gap-2">
                  <span className="inline-flex items-center gap-1.5 font-mono font-medium truncate">
                    <GitBranch className="w-3.5 h-3.5 text-[var(--muted)] shrink-0" />
                    <span className="truncate">{selectedWt.branch_name}</span>
                  </span>
                  {precheck && (
                    <span
                      className={`px-1.5 py-0.5 rounded shrink-0 ${
                        precheck.can_merge
                          ? "bg-[#22c55e]/15 text-[#22c55e]"
                          : "bg-[#ef4444]/15 text-[#ef4444]"
                      }`}
                    >
                      {precheck.can_merge ? "可合并" : "存在冲突"}
                    </span>
                  )}
                </div>

                <div className="flex items-center justify-between text-[var(--muted)]">
                  <span>
                    目标分支 <code className="text-[var(--fg)]">{room?.base_branch}</code>
                  </span>
                  <span
                    className={
                      selectedWt.verify_status === "passed"
                        ? "text-[#22c55e]"
                        : selectedWt.verify_status === "failed"
                          ? "text-[#ef4444]"
                          : "text-[var(--muted)]"
                    }
                  >
                    Verify: {selectedWt.verify_status}
                  </span>
                </div>

                <div className="flex gap-1.5">
                  <button
                    disabled={busy || selectedWt.status === "merged"}
                    onClick={() => handleMerge("clean_only")}
                    className="flex-1 inline-flex items-center justify-center gap-1.5 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90 disabled:opacity-45"
                  >
                    <GitMerge className="w-3.5 h-3.5" />
                    <span>{selectedWt.status === "merged" ? "已合并" : `合并至 ${room?.base_branch}`}</span>
                  </button>
                  <button
                    disabled={busy}
                    onClick={handleSyncFromMain}
                    title="将主目录最新提交与未提交改动热同步到此 Worktree"
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <RefreshCw className="w-3.5 h-3.5" />
                  </button>
                  <button
                    disabled={busy}
                    onClick={() => setShowCheckpoints((v) => !v)}
                    title={`本机时间旅行快照 (${checkpoints.length})`}
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <RotateCcw className="w-3.5 h-3.5" />
                  </button>
                  <button
                    disabled={busy}
                    onClick={handleVerify}
                    title="运行 hermes verify"
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <ShieldCheck className="w-3.5 h-3.5" />
                  </button>
                  <button
                    onClick={() => openPath(selectedWt.worktree_path).catch((e) => setStatusMsg(String(e)))}
                    title="在外部资源管理器打开 Worktree"
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <ExternalLink className="w-3.5 h-3.5" />
                  </button>
                  <button
                    disabled={busy}
                    onClick={async () => {
                      if (!room) return;
                      setBusy(true);
                      try {
                        const msg = await api.cleanupWorktree(room.id, selectedWt.id);
                        setStatusMsg(msg);
                        setSelectedWtId("main");
                        onRefreshRoom();
                      } catch (e) {
                        setStatusMsg(String(e));
                      } finally {
                        setBusy(false);
                      }
                    }}
                    title="清理并移除此 Worktree 分支视图"
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[#ef4444]/50 text-[var(--muted)] hover:text-[#ef4444]"
                  >
                    <Trash2 className="w-3.5 h-3.5" />
                  </button>
                </div>

                {mainDirtyMerge && (
                  <div className="p-2 rounded-lg border border-[#eab308]/50 bg-[#eab308]/10 space-y-1.5">
                    <div className="text-[11px] text-[#eab308] font-medium">
                      主目录存在未提交改动，请选择闭环合并方式：
                    </div>
                    <div className="flex gap-1.5">
                      <button
                        disabled={busy}
                        onClick={() => handleMerge("auto_stash")}
                        className="flex-1 py-1 rounded bg-[var(--primary)] text-white text-[11px] font-medium hover:opacity-90"
                      >
                        暂存主目录并合并
                      </button>
                      <button
                        disabled={busy}
                        onClick={() => handleMerge("apply_patch")}
                        className="flex-1 py-1 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[11px] font-medium"
                      >
                        补丁合入主目录
                      </button>
                    </div>
                  </div>
                )}

                {precheck && !precheck.can_merge && room && (
                  <div className="p-2 rounded-lg border border-[#ef4444]/40 bg-[#ef4444]/10 space-y-1.5">
                    <div className="text-[#f87171]">
                      冲突文件：{precheck.conflicted_files.join(", ") || "存在合并冲突"}
                    </div>
                    <button
                      onClick={async () => {
                        await api.requestAutoRebase(
                          room.id,
                          selectedAgent?.handle ?? agents[0]?.handle ?? "agent",
                          room.base_branch,
                          precheck.conflicted_files,
                        );
                        setStatusMsg("已派发 Agent 执行自动 Rebase 解冲突");
                      }}
                      className="w-full py-1 rounded bg-[#ef4444] text-white font-medium hover:opacity-90"
                    >
                      派 @{selectedAgent?.handle ?? agents[0]?.handle ?? "agent"} 自动 Rebase 解冲突
                    </button>
                  </div>
                )}

                {showCheckpoints && room && (
                  <div className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                    <div className="font-medium text-[var(--fg)]">
                      本机通用快照 ({checkpoints.length})
                    </div>
                    {checkpoints.length === 0 ? (
                      <div className="text-[var(--muted)]">暂无快照（每次派活前后自动生成）</div>
                    ) : (
                      checkpoints.slice(0, 6).map((cp) => (
                        <div
                          key={cp.ref_name}
                          className="flex items-center justify-between gap-2 py-0.5"
                        >
                          <span className="truncate text-[var(--muted)]">{cp.label}</span>
                          <button
                            onClick={async () => {
                              const msg = await api.rollbackCheckpoint(
                                room.id,
                                selectedWt.id,
                                cp.ref_name,
                              );
                              setStatusMsg(msg);
                              onRefreshRoom();
                            }}
                            className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] shrink-0"
                          >
                            回滚
                          </button>
                        </div>
                      ))
                    )}
                  </div>
                )}

                {statusMsg && (
                  <div className="text-[var(--muted)] pt-1 border-t border-[var(--border)]/60">
                    {statusMsg}
                  </div>
                )}
              </div>

              {/* Line-numbered Unified Diff */}
              <div className="flex-1 min-h-0 rounded-xl border border-[var(--border)] bg-[var(--card)] flex flex-col overflow-hidden">
                <div className="px-2.5 py-2 border-b border-[var(--border)] bg-[var(--bg)] flex items-center justify-between">
                  <span className="font-medium">
                    文件变更 ({diff?.files.length ?? 0})
                  </span>
                  <span className="text-[var(--muted)]">点击代码行批注</span>
                </div>
                <div className="flex-1 p-2 font-mono text-xs space-y-2 overflow-y-auto scroll-thin">
                  {parsedSections.length === 0 ? (
                    <div className="text-center font-sans text-[var(--muted)] py-6">
                      暂无未合并的代码改动
                    </div>
                  ) : (
                    parsedSections.map((sec) => (
                      <div key={sec.file} className="space-y-0.5">
                        <div className="text-[var(--fg)] font-semibold py-1 border-b border-[var(--border)]/60 flex items-center justify-between gap-2">
                          <span className="truncate">{sec.file}</span>
                          {checkpoints.length > 0 && room && selectedWt && (
                            <button
                              onClick={async () => {
                                try {
                                  const msg = await api.rollbackFile(
                                    room.id,
                                    selectedWt.id,
                                    checkpoints[0].ref_name,
                                    sec.file,
                                  );
                                  setStatusMsg(msg);
                                  onRefreshRoom();
                                } catch (e) {
                                  setStatusMsg(String(e));
                                }
                              }}
                              className="font-sans text-[11px] font-normal px-1.5 py-0.5 rounded border border-[var(--border)] text-[var(--muted)] hover:text-[var(--fg)] shrink-0"
                            >
                              撤销此文件
                            </button>
                          )}
                        </div>
                        {sec.lines.slice(0, 120).map((l, idx) => (
                          <div
                            key={idx}
                            onClick={() => {
                              if (l.lineNo !== null && (l.kind === "add" || l.kind === "del")) {
                                setCommentTarget({ file: sec.file, line: l.lineNo });
                              }
                            }}
                            className={`flex gap-2 rounded px-1 leading-relaxed ${
                              l.kind === "add"
                                ? "bg-[#22c55e]/10 text-[#4ade80] cursor-pointer hover:bg-[#22c55e]/20"
                                : l.kind === "del"
                                  ? "bg-[#ef4444]/10 text-[#f87171] cursor-pointer hover:bg-[#ef4444]/20"
                                  : "text-[var(--muted)]"
                            }`}
                          >
                            <span className="w-6 text-right opacity-45 shrink-0">
                              {l.lineNo ?? ""}
                            </span>
                            <span className="whitespace-pre-wrap break-all">{l.text}</span>
                          </div>
                        ))}
                      </div>
                    ))
                  )}

                  {commentTarget && (
                    <div className="p-2.5 rounded-lg border border-[var(--primary)] bg-[var(--bg)] font-sans space-y-1.5">
                      <div className="font-medium">
                        {commentTarget.file}:{commentTarget.line} 批注 → @
                        {selectedAgent?.handle ?? agents[0]?.handle ?? "agent"}
                      </div>
                      <input
                        value={commentText}
                        onChange={(e) => setCommentText(e.target.value)}
                        placeholder="输入修改意见，直接发回返工..."
                        className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none"
                      />
                      <div className="flex justify-end gap-1.5">
                        <button
                          onClick={() => setCommentTarget(null)}
                          className="px-2 py-0.5 rounded border border-[var(--border)] text-[var(--muted)]"
                        >
                          取消
                        </button>
                        <button
                          disabled={!commentText.trim()}
                          onClick={() => {
                            if (commentText.trim()) {
                              onSendInlineComment(
                                selectedAgent?.handle ?? agents[0]?.handle ?? "agent",
                                commentTarget.file,
                                commentTarget.line,
                                commentText.trim(),
                              );
                            }
                            setCommentText("");
                            setCommentTarget(null);
                          }}
                          className="px-2 py-0.5 rounded bg-[var(--primary)] text-white disabled:opacity-40"
                        >
                          提交批注
                        </button>
                      </div>
                    </div>
                  )}
                </div>
              </div>
                </>
              )}
            </>
          )}
        </div>
      ) : (
        /* Tab 2: Agent Capability Panel (Per-Agent Filter + Search + MCP Tools + Skills + Collapsible Cross-Machine) */
        <div className="flex-1 min-h-0 p-2.5 space-y-2.5 overflow-y-auto scroll-thin text-xs">
          {/* Per-Agent Filter Pills + Live Search */}
          <div className="space-y-1.5">
            <div className="flex flex-wrap gap-1">
              <button
                onClick={() => setAgentFilter("all")}
                className={`px-2 py-0.5 rounded-md border text-[11px] font-medium ${
                  agentFilter === "all"
                    ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)]"
                    : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)]"
                }`}
              >
                全部
              </button>
              {agents.map((a) => {
                const key = a.handle.toLowerCase();
                const active = agentFilter === key;
                return (
                  <button
                    key={a.id}
                    onClick={() => setAgentFilter(active ? "all" : key)}
                    className={`px-2 py-0.5 rounded-md border text-[11px] font-medium ${
                      active
                        ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)]"
                        : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)]"
                    }`}
                  >
                    @{a.handle}
                  </button>
                );
              })}
              <button
                onClick={() => setAgentFilter(agentFilter === "shared" ? "all" : "shared")}
                className={`px-2 py-0.5 rounded-md border text-[11px] font-medium ${
                  agentFilter === "shared"
                    ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)]"
                    : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)]"
                }`}
              >
                全员共享
              </button>
            </div>
            <div className="relative">
              <Search className="w-3.5 h-3.5 text-[var(--muted)] absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none" />
              <input
                value={assetQuery}
                onChange={(e) => setAssetQuery(e.target.value)}
                placeholder="搜索 Skill 技能或 MCP 工具..."
                className="w-full pl-8 pr-2.5 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none focus:border-[var(--primary)]"
              />
            </div>
          </div>

          {/* Section 1: Local MCP Tools (with real client owner tags) */}
          <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
            <div className="flex items-center justify-between">
              <span className="font-semibold inline-flex items-center gap-1.5">
                <Plug className="w-3.5 h-3.5 text-[var(--primary)]" />
                MCP 工具 ({filteredMcps.length})
              </span>
              <button
                onClick={async () => {
                  onSyncAssets();
                  api
                    .mcpGatewaySnapshot()
                    .then(setMcpGw)
                    .catch(() => {});
                }}
                className="text-[var(--muted)] hover:text-[var(--fg)] inline-flex items-center gap-1"
              >
                <RefreshCw className="w-3 h-3" /> 同步
              </button>
            </div>

            {mcpHint && <div className="text-[#22c55e] text-[11px]">{mcpHint}</div>}

            <div className="space-y-1.5 text-[var(--muted)]">
              {filteredMcps.length === 0 ? (
                <div className="text-[11px] leading-relaxed">
                  {agentFilter === "all"
                    ? "未在各客户端配置文件中检测到第三方 MCP 服务，可点击「同步」重新扫描。"
                    : `当前筛选（@${agentFilter}）下暂无外部 MCP 配置。`}
                </div>
              ) : (
                filteredMcps.map((m) => (
                  <div
                    key={m.id}
                    className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5"
                  >
                    <div className="flex items-center justify-between gap-1.5">
                      <span className="truncate font-mono text-[var(--fg)] font-medium">
                        {m.id}
                      </span>
                      <div className="flex items-center gap-1 shrink-0">
                        {(m.owners ?? []).map((owner) => (
                          <span
                            key={owner}
                            className="px-1.5 py-0.5 rounded bg-[var(--card)] border border-[var(--border)] text-[10px] text-[var(--fg)]/80"
                          >
                            {owner === "*" ? "通用" : `@${owner}`}
                          </span>
                        ))}
                      </div>
                    </div>
                    {m.last_error && (
                      <div className="text-[10px] text-[#f87171] truncate">{m.last_error}</div>
                    )}
                    <div className="flex items-center justify-between gap-1.5">
                      <span className="text-[10px] text-[var(--muted)] tabular-nums">
                        {m.transport} · {m.tools.length} 个工具
                      </span>
                      <div className="flex items-center gap-1">
                        <button
                          onClick={async () => {
                            try {
                              setMcpHint(`正在探测 ${m.id} 工具列表...`);
                              const tools = await api.mcpProbeServer(m.id);
                              setMcpHint(`${m.id} 探测成功：发现 ${tools.length} 个工具`);
                              setMcpGw(await api.mcpGatewaySnapshot());
                            } catch (e) {
                              setMcpHint(`探测失败: ${String(e)}`);
                            }
                          }}
                          className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--fg)]/30 text-[10px]"
                        >
                          探测
                        </button>
                        {onlinePeerCount > 0 && (
                          <button
                            onClick={async () => {
                              try {
                                const msg = await api.mcpToggleExpose(m.id, !m.exposed);
                                setMcpHint(msg);
                                setMcpGw(await api.mcpGatewaySnapshot());
                              } catch (e) {
                                setMcpHint(`操作失败: ${String(e)}`);
                              }
                            }}
                            className={`px-2 py-0.5 rounded text-[10px] border ${
                              m.exposed
                                ? "border-[#22c55e]/50 bg-[#22c55e]/15 text-[#22c55e]"
                                : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)]"
                            }`}
                          >
                            {m.exposed ? "允许跨机" : "仅本机"}
                          </button>
                        )}
                      </div>
                    </div>
                  </div>
                ))
              )}
            </div>

            <div className="text-[10px] text-[var(--muted)]/80">
              仅展示配置文件中已注册的外部 MCP（IDE 内置工具不在此列）
            </div>

            {/* Remote MCP Catalog (shown only when remote nodes expose MCP servers) */}
            {(mcpGw?.remote_nodes.length ?? 0) > 0 && (
              <div className="pt-2 border-t border-[var(--border)] space-y-1.5">
                <div className="font-medium text-[var(--fg)]">
                  远端节点 MCP 目录（原地运行 + 代理调用）
                </div>
                {mcpGw!.remote_nodes.map((rn) => (
                  <div
                    key={rn.node_id}
                    className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5"
                  >
                    <div className="font-mono text-[11px] text-[var(--primary)]">
                      {rn.node_name} ({rn.entries.length} 个已暴露服务)
                    </div>
                    {rn.entries.map((ent) => (
                      <div key={ent.server_id} className="space-y-1 pl-1 border-l border-[var(--border)]">
                        <div className="font-mono text-[var(--fg)]">
                          {rn.node_name}:{ent.server_id} ({ent.tools.length} 工具)
                        </div>
                        <div className="flex flex-wrap gap-1">
                          {ent.tools.slice(0, 6).map((t) => (
                            <button
                              key={t.name}
                              title={t.description || t.name}
                              onClick={async () => {
                                const props =
                                  (t.input_schema as { properties?: Record<string, unknown> })
                                    ?.properties ?? {};
                                const propKeys = Object.keys(props);
                                if (propKeys.length > 0) {
                                  const draft: Record<string, string> = {};
                                  for (const k of propKeys) draft[k] = "";
                                  setPendingProxyTool({
                                    nodeId: rn.node_id,
                                    nodeName: rn.node_name,
                                    serverId: ent.server_id,
                                    tool: t,
                                  });
                                  setProxyArgsJson(JSON.stringify(draft, null, 2));
                                  return;
                                }
                                try {
                                  setMcpCallOutput(`正在代理调用 ${rn.node_name}:${ent.server_id}/${t.name}...`);
                                  const res = await api.mcpProxyCall(
                                    rn.node_id,
                                    ent.server_id,
                                    t.name,
                                    {},
                                    room?.id ?? null,
                                  );
                                  setMcpCallOutput(JSON.stringify(res, null, 2));
                                } catch (e) {
                                  setMcpCallOutput(`代理调用失败: ${String(e)}`);
                                }
                              }}
                              className="px-1.5 py-0.5 rounded bg-[var(--card)] border border-[var(--border)] hover:border-[var(--primary)] font-mono text-[10px]"
                            >
                              {t.name}
                            </button>
                          ))}
                        </div>
                      </div>
                    ))}
                    {rn.templates.length > 0 && (
                      <div className="pt-1 border-t border-[var(--border)]/60 space-y-1">
                        <div className="text-[10px] text-[var(--muted)]">
                          可复用无状态模板（密钥留本地）：
                        </div>
                        <div className="flex flex-wrap gap-1">
                          {rn.templates.map((tpl) => (
                            <button
                              key={tpl.server_id}
                              onClick={async () => {
                                if (tpl.env_keys.length > 0) {
                                  const initEnv: Record<string, string> = {};
                                  for (const k of tpl.env_keys) initEnv[k] = "";
                                  setTemplateEnvValues(initEnv);
                                  setPendingTemplate(tpl);
                                  return;
                                }
                                try {
                                  const msg = await api.mcpImportTemplate(tpl, {});
                                  setMcpHint(msg);
                                  setMcpGw(await api.mcpGatewaySnapshot());
                                  onSyncAssets();
                                } catch (e) {
                                  setMcpHint(`导入失败: ${String(e)}`);
                                }
                              }}
                              className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[10px]"
                            >
                              + 导入 {tpl.server_id}
                            </button>
                          ))}
                        </div>
                      </div>
                    )}
                  </div>
                ))}
              </div>
            )}

            {pendingTemplate && (
              <div className="p-2.5 rounded-lg border border-[var(--primary)] bg-[var(--bg)] space-y-2">
                <div className="flex items-center justify-between text-[11px] font-medium">
                  <span>导入无状态模板「{pendingTemplate.server_id}」（密钥仅存本地）</span>
                  <button
                    onClick={() => setPendingTemplate(null)}
                    className="text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    取消
                  </button>
                </div>
                <div className="space-y-1.5">
                  {pendingTemplate.env_keys.map((k) => (
                    <div key={k} className="space-y-0.5">
                      <label className="block font-mono text-[10px] text-[var(--muted)]">{k}</label>
                      <input
                        type="password"
                        value={templateEnvValues[k] ?? ""}
                        onChange={(e) =>
                          setTemplateEnvValues((prev) => ({ ...prev, [k]: e.target.value }))
                        }
                        placeholder={`输入本地 ${k}`}
                        className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] font-mono text-[11px] focus:outline-none"
                      />
                    </div>
                  ))}
                </div>
                <div className="flex justify-end gap-1.5">
                  <button
                    onClick={async () => {
                      try {
                        const msg = await api.mcpImportTemplate(pendingTemplate, templateEnvValues);
                        setMcpHint(msg);
                        setPendingTemplate(null);
                        setMcpGw(await api.mcpGatewaySnapshot());
                        onSyncAssets();
                      } catch (e) {
                        setMcpHint(`导入失败: ${String(e)}`);
                      }
                    }}
                    className="px-2.5 py-1 rounded bg-[var(--primary)] text-white text-[11px] font-medium"
                  >
                    确认写入本地配置
                  </button>
                </div>
              </div>
            )}

            {pendingProxyTool && (
              <div className="p-2.5 rounded-lg border border-[var(--primary)] bg-[var(--bg)] space-y-2">
                <div className="flex items-center justify-between text-[11px] font-medium">
                  <span className="truncate">
                    调用 {pendingProxyTool.nodeName}:{pendingProxyTool.serverId}/{pendingProxyTool.tool.name}
                  </span>
                  <button
                    onClick={() => setPendingProxyTool(null)}
                    className="text-[var(--muted)] hover:text-[var(--fg)] shrink-0"
                  >
                    取消
                  </button>
                </div>
                <textarea
                  rows={4}
                  value={proxyArgsJson}
                  onChange={(e) => setProxyArgsJson(e.target.value)}
                  className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] font-mono text-[11px] focus:outline-none"
                />
                <div className="flex justify-end gap-1.5">
                  <button
                    onClick={async () => {
                      try {
                        const parsed = JSON.parse(proxyArgsJson || "{}") as Record<string, unknown>;
                        const tgt = pendingProxyTool;
                        setPendingProxyTool(null);
                        setMcpCallOutput(`正在代理调用 ${tgt.nodeName}:${tgt.serverId}/${tgt.tool.name}...`);
                        const res = await api.mcpProxyCall(
                          tgt.nodeId,
                          tgt.serverId,
                          tgt.tool.name,
                          parsed,
                          room?.id ?? null,
                        );
                        setMcpCallOutput(JSON.stringify(res, null, 2));
                      } catch (e) {
                        setMcpCallOutput(`代理调用失败: ${String(e)}`);
                      }
                    }}
                    className="px-2.5 py-1 rounded bg-[var(--primary)] text-white text-[11px] font-medium"
                  >
                    执行远程工具
                  </button>
                </div>
              </div>
            )}

            {mcpCallOutput && (
              <div className="p-2 rounded border border-[var(--border)] bg-[var(--bg)] space-y-1">
                <div className="flex items-center justify-between text-[10px] text-[var(--muted)]">
                  <span>远程 MCP 代理调用返回</span>
                  <button onClick={() => setMcpCallOutput(null)}>关闭</button>
                </div>
                <pre className="font-mono text-[10px] max-h-28 overflow-auto whitespace-pre-wrap">
                  {mcpCallOutput}
                </pre>
              </div>
            )}
          </div>

          {/* Section 2: Skill Library (Readable cards + 1-click Use + 1-click Share) */}
          <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
            <div className="flex items-center justify-between">
              <span className="font-semibold inline-flex items-center gap-1.5">
                <Sparkles className="w-3.5 h-3.5 text-[var(--primary)]" />
                Skill 技能库 ({filteredSkills.length})
              </span>
              <button
                onClick={async () => {
                  const next = !skillModal;
                  setSkillModal(next);
                  if (next && room && !skillBody.trim()) {
                    try {
                      const [draftName, draftMd] = await api.distillRoomSkill(room.id);
                      setSkillName(draftName);
                      setSkillBody(draftMd);
                    } catch {
                      // fallback to blank form
                    }
                  }
                }}
                className="text-[var(--primary)] hover:underline font-medium"
              >
                + 从群聊提炼
              </button>
            </div>

            {skillSyncHint && <div className="text-[#22c55e] text-[11px]">{skillSyncHint}</div>}

            {skillModal && (
              <div className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                <input
                  value={skillName}
                  onChange={(e) => setSkillName(e.target.value)}
                  placeholder="技能名 (如 rust-worktree-ops)"
                  className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none"
                />
                <textarea
                  rows={3}
                  value={skillBody}
                  onChange={(e) => setSkillBody(e.target.value)}
                  placeholder="输入 SKILL.md 内容（将自动写入本机共享技能库并挂载至已接入 Agent）..."
                  className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none"
                />
                <button
                  onClick={handleSaveSkill}
                  className="w-full py-1 rounded bg-[var(--primary)] text-white inline-flex items-center justify-center gap-1"
                >
                  <Check className="w-3.5 h-3.5" /> 写入共享技能库
                </button>
              </div>
            )}

            <div className="space-y-1.5 max-h-[320px] overflow-y-auto scroll-thin">
              {filteredSkills.length === 0 ? (
                <div className="text-[11px] text-[var(--muted)] py-2 text-center">
                  没有匹配的 Skill 技能
                </div>
              ) : (
                filteredSkills.map((s) => {
                  const badge = humanScopeLabel(s.scope);
                  return (
                    <div
                      key={s.name}
                      className="group p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1 hover:border-[var(--fg)]/25"
                    >
                      <div className="flex items-center justify-between gap-1.5">
                        <span className="truncate font-medium text-[var(--fg)]">{s.name}</span>
                        <div className="flex items-center gap-1 shrink-0">
                          <button
                            onClick={() => onUseSkill(s.name)}
                            title="填入底部输入框，立即在群聊中调用此技能"
                            className="hidden group-hover:inline-flex px-1.5 py-0.5 rounded bg-[var(--primary)] text-white text-[10px] font-medium"
                          >
                            使用
                          </button>
                          {!badge.shared && s.scope !== "node_only" && (
                            <button
                              onClick={async () => {
                                try {
                                  await api.promoteSkillToShared(s.name, room?.id ?? null);
                                  setSkillSyncHint(`已将「${s.name}」设为全员共享技能`);
                                  setTimeout(() => setSkillSyncHint(null), 3000);
                                  onSyncAssets();
                                } catch (e) {
                                  setSkillSyncHint(`共享失败: ${String(e)}`);
                                }
                              }}
                              title="复制到本机共享技能库，供所有 Agent 共同使用"
                              className="hidden group-hover:inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)]"
                            >
                              <Share2 className="w-2.5 h-2.5" /> 共享
                            </button>
                          )}
                          <span
                            className={`px-1.5 py-0.5 rounded text-[10px] border ${
                              badge.shared
                                ? "border-[#22c55e]/35 bg-[#22c55e]/12 text-[#22c55e]"
                                : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)]"
                            }`}
                          >
                            {badge.text}
                          </span>
                        </div>
                      </div>
                      {s.description && (
                        <div className="text-[11px] text-[var(--muted)] line-clamp-2 leading-snug">
                          {s.description}
                        </div>
                      )}
                    </div>
                  );
                })
              )}
            </div>
          </div>

          {/* Section 3: Cross-Machine Collaboration (Compact single-row entry when solo, full panel when expanded or connected) */}
          {!showCrossMachineFull ? (
            <button
              onClick={() => setMeshExpanded(true)}
              className="w-full px-3 py-2 rounded-xl border border-[var(--border)] bg-[var(--card)] hover:border-[var(--fg)]/25 flex items-center justify-between text-[11px] text-[var(--muted)]"
            >
              <span className="inline-flex items-center gap-1.5 truncate">
                <Laptop className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                <span className="text-[var(--fg)] font-medium">跨机协作</span>
                <span>· 单机 ({meshInfo?.self_node.node_name ?? "本机"})</span>
              </span>
              <span className="inline-flex items-center gap-0.5 text-[var(--primary)] shrink-0 font-medium">
                配对 / 节点 <ChevronDown className="w-3 h-3" />
              </span>
            </button>
          ) : (
            <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
              <div className="flex items-center justify-between">
                <span className="font-semibold inline-flex items-center gap-1.5">
                  <Laptop className="w-3.5 h-3.5 text-[var(--primary)]" />
                  跨机节点 ({onlinePeerCount} 在线)
                </span>
                <div className="flex items-center gap-2">
                  <button
                    onClick={() => setNodeEditorOpen((v) => !v)}
                    className="text-[var(--primary)] hover:underline"
                  >
                    + 节点代理
                  </button>
                  {onlinePeerCount === 0 && (
                    <button
                      onClick={() => setMeshExpanded(false)}
                      className="text-[var(--muted)] hover:text-[var(--fg)]"
                    >
                      收起
                    </button>
                  )}
                </div>
              </div>

              {nodeEditorOpen && (
                <div className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                  <input
                    value={profName}
                    onChange={(e) => setProfName(e.target.value)}
                    placeholder="节点名 (如 company-pc / macbook)"
                    className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none"
                  />
                  <input
                    value={profEndpoints}
                    onChange={(e) => setProfEndpoints(e.target.value)}
                    placeholder="多链路地址 (逗号分隔: ws://局域网,ws://Tailscale,wss://中转)"
                    className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] font-mono text-xs focus:outline-none"
                  />
                  <input
                    value={profProxy}
                    onChange={(e) => setProfProxy(e.target.value)}
                    placeholder="单节点代理 (direct / system / http://127.0.0.1:7890 / socks5://127.0.0.1:1080)"
                    className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] font-mono text-xs focus:outline-none"
                  />
                  <button
                    onClick={async () => {
                      if (!profName.trim()) return;
                      const id = profName.trim().toLowerCase().replace(/\s+/g, "-");
                      await api.upsertRemoteNodeProfile({
                        node_id: id,
                        node_name: profName.trim(),
                        endpoints: profEndpoints
                          .split(",")
                          .map((s) => s.trim())
                          .filter(Boolean),
                        proxy_url: profProxy.trim() || null,
                        transport_mode: "auto",
                        enabled: true,
                        updated_at: Date.now(),
                      });
                      setNodeProfiles(await api.listRemoteNodeProfiles());
                      setNodeEditorOpen(false);
                      setProfName("");
                      setProfEndpoints("");
                      setProfProxy("direct");
                    }}
                    className="w-full py-1 rounded bg-[var(--primary)] text-white font-medium"
                  >
                    保存节点配置
                  </button>
                </div>
              )}

              {nodeProfiles.map((p) => (
                <div
                  key={p.node_id}
                  className="p-2 rounded-lg bg-[var(--bg)] border border-[var(--border)] space-y-1"
                >
                  <div className="flex items-center justify-between">
                    <span className="font-medium text-[var(--fg)]">{p.node_name}</span>
                    <span className="font-mono text-[var(--muted)]">
                      代理: {p.proxy_url || "system"}
                    </span>
                  </div>
                  <div className="flex gap-1">
                    <button
                      onClick={async () => {
                        try {
                          await api.connectPeer(
                            p.node_id,
                            connectPairCode.trim() || null,
                            null,
                          );
                          setCopiedHint(`正在通过 ${p.proxy_url || "system"} 代理连接 ${p.node_name}...`);
                          setTimeout(() => setCopiedHint(null), 3000);
                        } catch (e) {
                          setCopiedHint(String(e));
                        }
                      }}
                      className="flex-1 py-1 rounded bg-[var(--primary)] text-white font-medium"
                    >
                      直接连接
                    </button>
                    <button
                      onClick={async () => {
                        try {
                          const validExisting =
                            pairing && pairing.expires_at > Date.now() + 5_000 ? pairing : null;
                          const codeInfo = validExisting ?? (await api.createPairingCode());
                          setPairing(codeInfo);
                          const quoteArg = (val: string) =>
                            `"${val.replace(/\\/g, "\\\\").replace(/"/g, '\\"').replace(/\$/g, "\\$").replace(/`/g, "\\`")}"`;
                          const eps = quoteArg(p.endpoints.join(","));
                          const px = p.proxy_url ? ` --proxy ${quoteArg(p.proxy_url)}` : "";
                          const cmd = `agora-node --endpoints ${eps}${px} --pair-code ${codeInfo.code} --name ${quoteArg(p.node_name)}`;
                          await navigator.clipboard.writeText(cmd);
                          setCopiedHint(`已复制 ${p.node_name} 无头命令`);
                          setTimeout(() => setCopiedHint(null), 2500);
                        } catch (e) {
                          setCopiedHint(`复制失败: ${String(e)}`);
                        }
                      }}
                      className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)]"
                    >
                      复制命令
                    </button>
                    <button
                      onClick={async () => {
                        await api.deleteRemoteNodeProfile(p.node_id);
                        setNodeProfiles(await api.listRemoteNodeProfiles());
                      }}
                      className="px-2 py-1 rounded border border-[var(--border)] text-[#ef4444]"
                    >
                      删
                    </button>
                  </div>
                </div>
              ))}

              {nodeProfiles.length > 0 && (
                <input
                  value={connectPairCode}
                  onChange={(e) => setConnectPairCode(e.target.value)}
                  placeholder="输入对方 6 位配对码后点「直接连接」（已配对可留空）"
                  className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--bg)] font-mono text-xs focus:outline-none"
                />
              )}

              {meshInfo?.self_node && (
                <div className="p-2 rounded-lg bg-[var(--bg)] border border-[var(--border)] space-y-0.5 text-[var(--muted)]">
                  <div className="flex justify-between">
                    <span className="text-[var(--fg)] font-medium">本机: {meshInfo.self_node.node_name}</span>
                    <span>{meshInfo.self_node.os}/{meshInfo.self_node.arch}</span>
                  </div>
                  <div className="truncate">
                    工具链: {meshInfo.self_node.toolchains.join(" · ") || "无"}
                  </div>
                </div>
              )}

              {(meshInfo?.nodes ?? []).map((n) => (
                <div
                  key={n.node_id}
                  className="p-2 rounded-lg bg-[var(--bg)] border border-[#22c55e]/35 space-y-0.5"
                >
                  <div className="flex items-center justify-between">
                    <span className="font-medium text-[var(--fg)]">{n.node_name}</span>
                    <span className="text-[#22c55e]">{n.os}/{n.arch}</span>
                  </div>
                  <div className="text-[var(--muted)] truncate">
                    工具链: {(n.toolchains ?? []).join(" · ") || "未知"}
                  </div>
                  <div className="text-[var(--muted)] truncate">
                    Harness: {n.harnesses.join(", ") || "无"}
                  </div>
                </div>
              ))}

              <div className="flex gap-1.5">
                <button
                  onClick={async () => {
                    const info = await api.createPairingCode();
                    setPairing(info);
                  }}
                  className="flex-1 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 font-medium"
                >
                  {pairing && pairing.expires_at > Date.now()
                    ? `配对码: ${pairing.code}`
                    : pairing
                      ? "配对码已过期，点击重新生成"
                      : "生成 6 位配对码"}
                </button>
              </div>
              {copiedHint && <div className="text-[#22c55e]">{copiedHint}</div>}

              {/* Cross-machine Skill Diff & Sync */}
              <div className="pt-2 border-t border-[var(--border)] space-y-1.5">
                <div className="flex items-center justify-between">
                  <span className="font-medium text-[var(--fg)]">
                    跨机 Skill 对比与同步 ({skillDiffs.length})
                  </span>
                  <button
                    onClick={() =>
                      api
                        .listCrossMachineSkillDiffs(room?.id ?? null)
                        .then(setSkillDiffs)
                        .catch(() => {})
                    }
                    className="text-[var(--muted)] hover:text-[var(--fg)] inline-flex items-center gap-1"
                  >
                    <RefreshCw className="w-3 h-3" /> 刷新
                  </button>
                </div>
                {skillDiffs.length === 0 ? (
                  <div className="text-[var(--muted)]">
                    连接其他机器的 Agora 后自动上报 Skill 清单并按 hash 对比差量
                  </div>
                ) : (
                  <div className="space-y-1.5 max-h-[200px] overflow-y-auto scroll-thin">
                    {skillDiffs.map((d) => (
                      <div
                        key={`${d.remote_node_id}:${d.name}`}
                        className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1"
                      >
                        <div className="flex items-center justify-between gap-1.5">
                          <span className="font-mono text-[var(--fg)] truncate">
                            {d.name}
                          </span>
                          <span
                            className={`px-1.5 py-0.5 rounded text-[10px] shrink-0 ${
                              d.status === "conflict"
                                ? "bg-[#f59e0b]/15 text-[#f59e0b]"
                                : d.status === "remote_only"
                                  ? "bg-[var(--primary)]/15 text-[var(--primary)]"
                                  : d.status === "local_only"
                                    ? "bg-[#3b82f6]/15 text-[#60a5fa]"
                                    : d.status === "node_exclusive"
                                      ? "bg-[var(--card)] text-[var(--muted)]"
                                      : "bg-[#22c55e]/15 text-[#22c55e]"
                            }`}
                          >
                            {d.status === "conflict"
                              ? "同名冲突"
                              : d.status === "remote_only"
                                ? `仅 ${d.remote_node_name}`
                                : d.status === "local_only"
                                  ? "仅本机"
                                  : d.status === "node_exclusive"
                                    ? "机器专属(隔离)"
                                    : "已同步"}
                          </span>
                        </div>
                        <div className="flex items-center gap-1.5 flex-wrap">
                          {d.status === "remote_only" && (
                            <button
                              onClick={async () => {
                                await api.pullRemoteSkill(
                                  d.remote_node_id,
                                  d.name,
                                  null,
                                  room?.id ?? null,
                                );
                                setSkillSyncHint(`已从 ${d.remote_node_name} 拉取并挂载 ${d.name}`);
                                onSyncAssets();
                              }}
                              className="px-2 py-0.5 rounded bg-[var(--primary)] text-white text-[11px]"
                            >
                              拉取到本机
                            </button>
                          )}
                          {d.status === "local_only" && (
                            <button
                              onClick={async () => {
                                try {
                                  const msg = await api.pushLocalSkill(
                                    d.remote_node_id,
                                    d.name,
                                    room?.id ?? null,
                                  );
                                  setSkillSyncHint(msg);
                                  const diffs = await api
                                    .listCrossMachineSkillDiffs(room?.id ?? null)
                                    .catch(() => skillDiffs);
                                  setSkillDiffs(diffs);
                                  onSyncAssets();
                                } catch (e) {
                                  setSkillSyncHint(String(e));
                                }
                              }}
                              className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[11px]"
                            >
                            推送至 {d.remote_node_name}
                          </button>
                        )}
                        {d.status === "conflict" && (
                          <button
                            onClick={async () => {
                              const cmp = await api.compareRemoteSkill(
                                d.remote_node_id,
                                d.name,
                                room?.id ?? null,
                              );
                              setSkillCompare(cmp);
                              setMergedSkillDraft(cmp.remote_content);
                            }}
                            className="px-2 py-0.5 rounded bg-[#f59e0b]/20 text-[#f59e0b] hover:bg-[#f59e0b]/30 text-[11px]"
                          >
                            对比 Diff & 合并
                          </button>
                        )}
                      </div>
                    </div>
                  ))}
                </div>
              )}

              {skillCompare && (
                <div className="p-2 rounded-lg border border-[#f59e0b]/50 bg-[var(--bg)] space-y-1.5">
                  <div className="flex items-center justify-between">
                    <span className="font-mono font-medium text-[#f59e0b]">
                      {skillCompare.name} · 本机 vs {skillCompare.remote_node_name}
                    </span>
                    <button
                      onClick={() => setSkillCompare(null)}
                      className="text-[var(--muted)] hover:text-[var(--fg)]"
                    >
                      关闭
                    </button>
                  </div>
                  <pre className="p-2 rounded bg-[var(--card)] border border-[var(--border)] font-mono text-[10px] max-h-32 overflow-auto whitespace-pre-wrap">
                    {skillCompare.unified_diff}
                  </pre>
                  <textarea
                    rows={4}
                    value={mergedSkillDraft}
                    onChange={(e) => setMergedSkillDraft(e.target.value)}
                    className="w-full p-1.5 rounded border border-[var(--border)] bg-[var(--card)] font-mono text-[10px] focus:outline-none"
                  />
                  <div className="flex items-center gap-1.5 flex-wrap">
                    <button
                      onClick={async () => {
                        await api.pullRemoteSkill(
                          skillCompare.remote_node_id,
                          skillCompare.name,
                          mergedSkillDraft,
                          room?.id ?? null,
                        );
                        setSkillSyncHint(`已保存合并后的 ${skillCompare.name} 至本机共享库`);
                        setSkillCompare(null);
                        onSyncAssets();
                      }}
                      className="px-2 py-1 rounded bg-[var(--primary)] text-white text-[11px]"
                    >
                      保存合并版
                    </button>
                    <button
                      onClick={async () => {
                        try {
                          const msg = await api.pushLocalSkill(
                            skillCompare.remote_node_id,
                            skillCompare.name,
                            room?.id ?? null,
                          );
                          setSkillSyncHint(msg);
                          setSkillCompare(null);
                          const diffs = await api
                            .listCrossMachineSkillDiffs(room?.id ?? null)
                            .catch(() => skillDiffs);
                          setSkillDiffs(diffs);
                          onSyncAssets();
                        } catch (e) {
                          setSkillSyncHint(String(e));
                        }
                      }}
                      className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[11px]"
                    >
                      以本机覆盖远端
                    </button>
                  </div>
                </div>
              )}
            </div>
          </div>
          )}
        </div>
      )}
    </aside>
  );
});
