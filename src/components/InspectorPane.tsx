import { memo, useEffect, useMemo, useState } from "react";
import {
  Check,
  ChevronDown,
  ChevronRight,
  ExternalLink,
  FolderOpen,
  GitBranch,
  GitMerge,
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
import { useI18n } from "../i18n";
import { logUiSuccess, logUiWarn } from "../logStore";
import { ArtifactsPanel } from "./ArtifactsPanel";
import { MeshPanel } from "./MeshPanel";
import { type DraftReviewComment, VerifyAutoFixBar } from "./VerifyAutoFixBar";
import type {
  Agent,
  Artifact,
  CheckpointInfo,
  McpGatewaySnapshot,
  McpServerRecord,
  McpToolSchema,
  MergePrecheck,
  MeshInfoPayload,
  RemoteDiffRecord,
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
  artifacts: Artifact[];
  skills: SkillRecord[];
  mcpServers: McpServerRecord[];
  meshInfo: MeshInfoPayload | null;
  roomWorking: boolean;
  width: number;
  onRefreshRoom: () => void;
  onRefreshArtifacts: () => void;
  onRefreshMesh: () => void;
  onSyncAssets: () => void;
  onSendInlineComment: (agentHandle: string, file: string, line: number, note: string) => void;
  onDispatchPrompt: (prompt: string) => Promise<void>;
  onQuoteArtifactToChat: (artifact: Artifact) => void;
  onPinArtifactToContext: (artifact: Artifact) => void;
  onJumpToMessage?: (msgId: string) => void;
  onUseSkill: (skillName: string) => void;
  onBindRoomDirectory: () => void;
  onCollapse?: () => void;
  /** Optional externally-triggered AI-distilled skill draft (e.g. from `/skill` or top bar). */
  externalSkillDraft?: {
    seq: number;
    name: string;
    markdown: string;
    metaHint: string;
  } | null;
}

interface ParsedDiffLine {
  kind: "meta" | "ctx" | "add" | "del";
  lineNo: number | null;
  text: string;
}

function parseUnifiedDiff(raw: string): { file: string; lines: ParsedDiffLine[] }[] {
  const sections: { file: string; lines: ParsedDiffLine[] }[] = [];
  let current: { file: string; lines: ParsedDiffLine[] } | null = null;
  let inHunk = false;
  let oldLine = 0;
  let newLine = 0;

  for (const line of raw.split("\n")) {
    if (line.startsWith("diff --git ")) {
      // Fallback extraction; `+++ b/...` or `--- a/...` below provides the exact unambiguous path.
      const m = line.match(/^diff --git "?a\/.+?"? "?b\/(.+?)"?$/);
      current = { file: m ? m[1] : line, lines: [] };
      inHunk = false;
      sections.push(current);
      continue;
    }
    if (!current) continue;
    if (!inHunk) {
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
        line.startsWith("Binary files ")
      ) {
        continue;
      }
    }
    if (line.startsWith("\\ No newline")) {
      continue;
    }
    if (line.startsWith("@@")) {
      inHunk = true;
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
  artifacts,
  skills,
  mcpServers,
  meshInfo,
  roomWorking,
  width,
  onRefreshRoom,
  onRefreshArtifacts,
  onRefreshMesh,
  onSyncAssets,
  onSendInlineComment,
  onDispatchPrompt,
  onQuoteArtifactToChat,
  onPinArtifactToContext,
  onJumpToMessage,
  onUseSkill,
  onBindRoomDirectory,
  onCollapse,
  externalSkillDraft = null,
}: InspectorPaneProps) {
  const { tr } = useI18n();
  const [tab, setTab] = useState<"diff" | "artifacts" | "assets">("diff");
  const [draftComments, setDraftComments] = useState<DraftReviewComment[]>([]);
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
  const [expandedDiffFiles, setExpandedDiffFiles] = useState<Record<string, boolean>>({});
  const [skillModal, setSkillModal] = useState(false);
  const [skillName, setSkillName] = useState("");
  const [skillBody, setSkillBody] = useState("");
  const [skillDistilling, setSkillDistilling] = useState(false);
  const [skillDraftMeta, setSkillDraftMeta] = useState<string | null>(null);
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
    setDraftComments([]);
    setCommentTarget(null);
    setCommentText("");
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
    setSkillModal(false);
    setSkillName("");
    setSkillBody("");
    if (room && !room.repo_path) {
      setTab("assets");
    }
  }, [room?.id]);

  // Reset view-scoped diff state when switching between main repo and worktrees
  useEffect(() => {
    setCommentTarget(null);
    setCommentText("");
    setMainDirtyMerge(false);
    setStatusMsg(null);
    setShowCheckpoints(false);
    setShowMainCheckpoints(false);
    setExpandedDiffFiles({});
  }, [selectedWtId, room?.id]);

  function isDiffFileOpen(file: string, index: number): boolean {
    if (file in expandedDiffFiles) return expandedDiffFiles[file];
    return index < 2;
  }

  function toggleDiffFile(file: string, index: number) {
    setExpandedDiffFiles((prev) => {
      const cur = file in prev ? prev[file] : index < 2;
      return { ...prev, [file]: !cur };
    });
  }

  function setAllDiffFilesOpen(files: string[], open: boolean) {
    const next: Record<string, boolean> = {};
    for (const f of files) next[f] = open;
    setExpandedDiffFiles(next);
  }

  function jumpToDiffFile(file: string) {
    setExpandedDiffFiles((prev) => ({ ...prev, [file]: true }));
    requestAnimationFrame(() => {
      const el = document.getElementById(`diff-file-${encodeURIComponent(file)}`);
      el?.scrollIntoView({ behavior: "smooth", block: "nearest" });
    });
  }

  useEffect(() => {
    if (room && !room.repo_path) {
      setTab("assets");
    }
  }, [room?.repo_path]);

  const onlineNodeIdsKey = useMemo(
    () =>
      (meshInfo?.nodes ?? [])
        .map((n) => n.node_id)
        .sort()
        .join(","),
    [meshInfo?.nodes],
  );

  useEffect(() => {
    // Only scan disk for MCP/Skill/Node assets when the user is actually viewing Tab 2
    // and only when the connected node set actually changes (not on every 10s Ping RTT update).
    if (tab !== "assets") return;
    let cancelled = false;
    if (onlineNodeIdsKey.length > 0) {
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
  }, [tab, onlineNodeIdsKey, room?.id, skills, mcpServers]);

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
  }, [roomId, onlineNodeIdsKey]);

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

  function humanScopeLabel(scope: string): { text: string; shared: boolean } {
    if (scope === "shared") return { text: tr("全员共享", "Shared"), shared: true };
    if (scope === "node_only") return { text: tr("仅本机", "Local only"), shared: false };
    if (scope.endsWith("-only")) {
      return { text: tr(`仅 @${scope.replace(/-only$/, "")}`, `Only @${scope.replace(/-only$/, "")}`), shared: false };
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
        logUiSuccess(res.message || tr("Worktree 变更已合入主分支", "Worktree changes merged into main"), { source: "Git" });
      } else {
        logUiWarn(res.message || tr("合入未完成，请检查冲突或主目录改动", "Merge incomplete — check conflicts or main-dir changes"), { source: "Git" });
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
      logUiSuccess(msg || tr("已同步主目录最新改动到 Worktree", "Synced latest main changes to worktree"), { source: "Git" });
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
    setStatusMsg(tr("正在运行 hermes verify...", "Running hermes verify..."));
    try {
      await api.verifyWorktree(room.id, selectedWt.id, true);
      setStatusMsg(tr("Verify 执行完成", "Verify complete"));
      logUiSuccess(tr("Worktree Verify 执行完成", "Worktree verify complete"), { source: "Git" });
      onRefreshRoom();
    } catch (e) {
      setStatusMsg(String(e));
    } finally {
      setBusy(false);
    }
  }

  useEffect(() => {
    if (!externalSkillDraft) return;
    setTab("assets");
    setSkillModal(true);
    setSkillName(externalSkillDraft.name);
    setSkillBody(externalSkillDraft.markdown);
    setSkillDraftMeta(externalSkillDraft.metaHint);
  }, [externalSkillDraft?.seq]);

  async function handleDistillSkillFromChat() {
    if (!room || skillDistilling) return;
    setSkillModal(true);
    setSkillDistilling(true);
    setSkillDraftMeta(tr("正在由左侧首位可用成员提炼公共 Skill...", "Distilling shared skill with top sidebar agent..."));
    try {
      const outcome = await api.distillRoomSkillAi(room.id);
      setSkillName(outcome.name);
      setSkillBody(outcome.markdown);
      setSkillDraftMeta(
        outcome.mode === "llm" && outcome.summarizer_handle
          ? tr(
              `由左侧首位可用成员 @${outcome.summarizer_handle}${outcome.summarizer_model ? ` (${outcome.summarizer_model})` : ""} 提炼（参考 ${outcome.message_count} 条消息）· 预览后写入全员共享`,
              `Distilled by top sidebar agent @${outcome.summarizer_handle} (${outcome.message_count} msgs) · Review & save to Shared`,
            )
          : tr(
              `已通过规则模板生成草稿（参考 ${outcome.message_count} 条消息）· 可自由编辑后写入全员共享`,
              `Generated via fallback template (${outcome.message_count} msgs) · Edit & save to Shared`,
            ),
      );
    } catch {
      setSkillDraftMeta(null);
    } finally {
      setSkillDistilling(false);
    }
  }

  async function handleSaveSkill() {
    if (!skillName.trim() || !skillBody.trim()) return;
    try {
      await api.saveDistilledSkill(skillName.trim(), "shared", skillBody.trim());
      logUiSuccess(tr(`已保存共享技能「${skillName.trim()}」`, `Saved shared skill "${skillName.trim()}"`), { source: "Assets" });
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
          className={`px-2 py-1 rounded-md font-medium transition ${
            tab === "diff"
              ? "bg-[var(--card)] border border-[var(--border)] text-[var(--fg)]"
              : "text-[var(--muted)] hover:text-[var(--fg)]"
          }`}
        >
          {tr("变更审查", "Changes")}
        </button>
        <button
          onClick={() => setTab("artifacts")}
          className={`px-2 py-1 rounded-md font-medium transition inline-flex items-center gap-1 ${
            tab === "artifacts"
              ? "bg-[var(--card)] border border-[var(--border)] text-[var(--fg)]"
              : "text-[var(--muted)] hover:text-[var(--fg)]"
          }`}
        >
          <span>{tr("产物", "Artifacts")}</span>
          {artifacts.length > 0 && (
            <span className="px-1 rounded bg-[var(--primary)]/15 text-[var(--primary)] text-[10px] font-semibold tabular-nums">
              {artifacts.length}
            </span>
          )}
        </button>
        <button
          onClick={() => setTab("assets")}
          className={`px-2 py-1 rounded-md font-medium transition ${
            tab === "assets"
              ? "bg-[var(--card)] border border-[var(--border)] text-[var(--fg)]"
              : "text-[var(--muted)] hover:text-[var(--fg)]"
          }`}
        >
          {tr("MCP 与技能", "MCP & Skills")}
        </button>
        {onCollapse && (
          <button
            type="button"
            onClick={onCollapse}
            title={tr("折叠右侧审查栏", "Collapse right inspector")}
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
                {tr(`远端电脑回传补丁 (${remoteDiffs.length})`, `Remote patches returned (${remoteDiffs.length})`)}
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
                    {tr("应用远端补丁至本机工作区 (git apply)", "Apply remote patch to workspace (git apply)")}
                  </button>
                </div>
              ))}
            </div>
          )}

          {/* Workspace Directory Bar (Bind / Change directory anytime) */}
          {room && !room.repo_path ? (
            <div className="p-4 rounded-xl border border-dashed border-[var(--border)] bg-[var(--card)]/60 text-center space-y-2.5">
              <div className="text-[var(--fg)] font-medium">
                {tr("当前为自由讨论工作区", "Discussion Workspace")}
              </div>
              <p className="text-[var(--muted)] leading-relaxed">
                {tr(
                  "暂未绑定本地目录，可直接群聊、查资料、讨论方案；需要开始写代码时随时绑定目录即可升级，历史会话完整保留。",
                  "No local repository bound yet. Chat freely or bind a local folder anytime without losing chat history.",
                )}
              </p>
              <button
                onClick={onBindRoomDirectory}
                className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90"
              >
                <FolderOpen className="w-3.5 h-3.5" /> {tr("绑定本地目录", "Bind Local Folder")}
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
                    {tr("更换目录", "Change")}
                  </button>
                </div>
              )}

              {room && room.repo_path && (
                <VerifyAutoFixBar
                  room={room}
                  agents={agents}
                  activeWorktreeId={selectedWt ? selectedWt.id : null}
                  defaultTargetHandle={selectedAgent?.handle ?? agents[0]?.handle ?? null}
                  currentDiff={selectedWt ? diff : mainDiff}
                  roomWorking={roomWorking}
                  draftComments={draftComments}
                  onRemoveDraftComment={(id) =>
                    setDraftComments((prev) => prev.filter((c) => c.id !== id))
                  }
                  onClearDraftComments={() => setDraftComments([])}
                  onDispatchPrompt={onDispatchPrompt}
                  onRefreshRoom={onRefreshRoom}
                />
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
                    {tr(`主目录 (${room.base_branch})`, `Main (${room.base_branch})`)}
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
                    {tr("当前目录不是 Git 仓库，Agent 将直接读写该目录中的文件（不启用 Worktree 分支隔离）。", "Not a Git repo; agents read/write files directly (no worktree branch isolation).")}
                  </div>
                ) : (
                  <div className="space-y-2.5">
                    <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
                      <div className="flex items-center justify-between gap-2">
                        <span className="font-semibold text-[var(--fg)] inline-flex items-center gap-1.5">
                          <GitBranch className="w-3.5 h-3.5 text-[var(--primary)]" />
                          {tr(`主目录实时变更 · ${room?.base_branch}`, `Main live changes · ${room?.base_branch}`)}
                        </span>
                        <div className="flex items-center gap-1.5 shrink-0">
                          <button
                            onClick={() => setShowMainCheckpoints((v) => !v)}
                            title={tr(`主目录安全快照 (${mainCheckpoints.length})`, `Main snapshots (${mainCheckpoints.length})`)}
                            className="inline-flex items-center gap-1 px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[11px] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            <RotateCcw className="w-3 h-3" /> {tr(`快照 (${mainCheckpoints.length})`, `Snapshots (${mainCheckpoints.length})`)}
                          </button>
                          <button
                            onClick={() => {
                              if (!room) return;
                              api.inspectMainRepo(room.id).then(setMainDiff).catch(() => {});
                              api.listMainCheckpoints(room.id).then(setMainCheckpoints).catch(() => {});
                            }}
                            title={tr("刷新主目录变更", "Refresh main changes")}
                            className="p-1 rounded border border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            <RefreshCw className="w-3 h-3" />
                          </button>
                        </div>
                      </div>
                      <div className="text-[11px] text-[var(--muted)] leading-relaxed">
                        {tr("当前为「主目录直连协同」模式，所有成员实时共享最新代码；每次 CLI 动手前均会自动保存隐藏快照。", "Direct main-dir collaboration: everyone shares the latest code in real time; a hidden snapshot is auto-saved before each CLI action.")}
                      </div>
                      {statusMsg && <div className="text-[11px] text-[var(--primary)]">{statusMsg}</div>}
                      {showMainCheckpoints && (
                        <div className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                          <div className="text-[11px] font-medium text-[var(--fg)]">
                            {tr("主目录时间旅行快照（一键回滚）", "Main time-travel snapshots (one-click rollback)")}
                          </div>
                          {mainCheckpoints.length === 0 ? (
                            <div className="text-[11px] text-[var(--muted)]">{tr("暂无主目录快照", "No main snapshots yet")}</div>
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
                                    {tr("回滚到此", "Roll back here")}
                                  </button>
                                </div>
                              ))}
                            </div>
                          )}
                        </div>
                      )}
                    </div>

                    <div className="rounded-xl border border-[var(--border)] bg-[var(--card)] overflow-hidden">
                      <div className="px-3 py-2 border-b border-[var(--border)] flex items-center justify-between gap-2 text-[var(--muted)]">
                        <span className="font-medium text-[var(--fg)]">
                          {tr(`主目录变更 (${mainDiff?.files.length ?? 0})`, `Main changes (${mainDiff?.files.length ?? 0})`)}
                        </span>
                        <div className="flex items-center gap-1.5 text-[11px]">
                          {parsedMainSections.length > 0 && (
                            <>
                              <button
                                type="button"
                                onClick={() =>
                                  setAllDiffFilesOpen(
                                    parsedMainSections.map((s) => s.file),
                                    true,
                                  )
                                }
                                className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] hover:text-[var(--fg)] text-[10px]"
                              >
                                {tr("全部展开", "Expand all")}
                              </button>
                              <button
                                type="button"
                                onClick={() =>
                                  setAllDiffFilesOpen(
                                    parsedMainSections.map((s) => s.file),
                                    false,
                                  )
                                }
                                className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] hover:text-[var(--fg)] text-[10px]"
                              >
                                {tr("全部折叠", "Collapse all")}
                              </button>
                            </>
                          )}
                        </div>
                      </div>
                      {!mainDiff || mainDiff.files.length === 0 ? (
                        <div className="p-4 text-center text-[var(--muted)]">
                          {tr("主目录工作区干净，暂无未提交改动", "Main workspace is clean — no uncommitted changes")}
                        </div>
                      ) : (
                        <div className="p-2 space-y-2">
                          <div className="space-y-1 max-h-40 overflow-y-auto scroll-thin">
                            {mainDiff.files.map((f) => (
                              <button
                                key={f.path}
                                type="button"
                                onClick={() => jumpToDiffFile(f.path)}
                                title={tr("点击展开并定位到此文件改动", "Click to expand and jump to file diff")}
                                className="w-full text-left flex items-center justify-between gap-2 px-2 py-1 rounded bg-[var(--bg)] hover:bg-[var(--primary)]/10 font-mono text-[11px] transition-colors"
                              >
                                <span className="truncate">{f.path}</span>
                                <span className="shrink-0 tabular-nums">
                                  <span className="text-[#22c55e]">+{f.additions}</span>{" "}
                                  <span className="text-[#ef4444]">-{f.deletions}</span>
                                </span>
                              </button>
                            ))}
                          </div>
                          {parsedMainSections.map((sec, secIdx) => {
                            const isOpen = isDiffFileOpen(sec.file, secIdx);
                            const fileStat = mainDiff.files.find((f) => f.path === sec.file);
                            return (
                              <div
                                key={sec.file}
                                id={`diff-file-${encodeURIComponent(sec.file)}`}
                                className="rounded-lg border border-[var(--border)] bg-[var(--bg)] overflow-hidden"
                              >
                                <button
                                  type="button"
                                  onClick={() => toggleDiffFile(sec.file, secIdx)}
                                  className="w-full px-2 py-1.5 flex items-center justify-between gap-2 font-mono text-[11px] text-[var(--fg)] hover:bg-[var(--card)]/70 transition-colors"
                                >
                                  <span className="inline-flex items-center gap-1 min-w-0">
                                    {isOpen ? (
                                      <ChevronDown className="w-3 h-3 text-[var(--muted)] shrink-0" />
                                    ) : (
                                      <ChevronRight className="w-3 h-3 text-[var(--muted)] shrink-0" />
                                    )}
                                    <span className="truncate">{sec.file}</span>
                                  </span>
                                  {fileStat && (
                                    <span className="shrink-0 tabular-nums text-[10px]">
                                      <span className="text-[#22c55e]">+{fileStat.additions}</span>{" "}
                                      <span className="text-[#ef4444]">-{fileStat.deletions}</span>
                                    </span>
                                  )}
                                </button>
                                {isOpen && (
                                  <div className="border-t border-[var(--border)] font-mono text-[11px] max-h-60 overflow-auto scroll-thin">
                                    {sec.lines.slice(0, 200).map((ln, idx) => (
                                      <div
                                        key={idx}
                                        onClick={() => {
                                          if (ln.lineNo !== null && (ln.kind === "add" || ln.kind === "del")) {
                                            setCommentTarget({ file: sec.file, line: ln.lineNo });
                                          }
                                        }}
                                        className={`px-2 py-0.5 whitespace-pre ${
                                          ln.kind === "add"
                                            ? "bg-[#22c55e]/12 text-[#22c55e] cursor-pointer hover:bg-[#22c55e]/20"
                                            : ln.kind === "del"
                                              ? "bg-[#ef4444]/12 text-[#f87171] cursor-pointer hover:bg-[#ef4444]/20"
                                              : ln.kind === "meta"
                                                ? "text-[var(--primary)]/80 bg-[var(--card)]/50"
                                                : "text-[var(--muted)]"
                                        }`}
                                      >
                                        {ln.text}
                                      </div>
                                    ))}
                                  </div>
                                )}
                              </div>
                            );
                          })}
                          {commentTarget && (
                            <div className="p-2.5 rounded-lg border border-[var(--primary)] bg-[var(--bg)] font-sans space-y-1.5">
                              <div className="font-medium text-[11px]">
                                {commentTarget.file}:{commentTarget.line} {tr("审查意见", "Review Note")}
                              </div>
                              <input
                                value={commentText}
                                onChange={(e) => setCommentText(e.target.value)}
                                placeholder={tr("输入修改意见，加入待回抛草稿或立即发送...", "Enter review comment...")}
                                className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none"
                              />
                              <div className="flex justify-end gap-1.5">
                                <button
                                  type="button"
                                  onClick={() => setCommentTarget(null)}
                                  className="px-2 py-0.5 rounded border border-[var(--border)] text-[var(--muted)]"
                                >
                                  {tr("取消", "Cancel")}
                                </button>
                                <button
                                  type="button"
                                  disabled={!commentText.trim()}
                                  onClick={() => {
                                    const note = commentText.trim();
                                    if (note) {
                                      setDraftComments((prev) => [
                                        ...prev,
                                        {
                                          id: `${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
                                          file: commentTarget.file,
                                          line: commentTarget.line,
                                          note,
                                        },
                                      ]);
                                    }
                                    setCommentText("");
                                    setCommentTarget(null);
                                  }}
                                  className="px-2 py-0.5 rounded bg-[var(--primary)] text-white disabled:opacity-40"
                                >
                                  {tr("加入草稿箱", "Add to Draft")}
                                </button>
                              </div>
                            </div>
                          )}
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
                      {precheck.can_merge ? tr("可合并", "Mergeable") : tr("存在冲突", "Conflicts")}
                    </span>
                  )}
                </div>

                <div className="flex items-center justify-between text-[var(--muted)]">
                  <span>
                    {tr("目标分支", "Target branch")} <code className="text-[var(--fg)]">{room?.base_branch}</code>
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
                    <span>{selectedWt.status === "merged" ? tr("已合并", "Merged") : tr(`合并至 ${room?.base_branch}`, `Merge to ${room?.base_branch}`)}</span>
                  </button>
                  <button
                    disabled={busy}
                    onClick={handleSyncFromMain}
                    title={tr("将主目录最新提交与未提交改动热同步到此 Worktree", "Hot-sync latest main commits and uncommitted changes into this worktree")}
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <RefreshCw className="w-3.5 h-3.5" />
                  </button>
                  <button
                    disabled={busy}
                    onClick={() => setShowCheckpoints((v) => !v)}
                    title={tr(`本机时间旅行快照 (${checkpoints.length})`, `Local snapshots (${checkpoints.length})`)}
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <RotateCcw className="w-3.5 h-3.5" />
                  </button>
                  <button
                    disabled={busy}
                    onClick={handleVerify}
                    title={tr("运行 hermes verify", "Run hermes verify")}
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <ShieldCheck className="w-3.5 h-3.5" />
                  </button>
                  <button
                    onClick={() => openPath(selectedWt.worktree_path).catch((e) => setStatusMsg(String(e)))}
                    title={tr("在外部资源管理器打开 Worktree", "Open worktree in file explorer")}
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
                    title={tr("清理并移除此 Worktree 分支视图", "Clean up and remove this worktree branch view")}
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[#ef4444]/50 text-[var(--muted)] hover:text-[#ef4444]"
                  >
                    <Trash2 className="w-3.5 h-3.5" />
                  </button>
                </div>

                {mainDirtyMerge && (
                  <div className="p-2 rounded-lg border border-[#eab308]/50 bg-[#eab308]/10 space-y-1.5">
                    <div className="text-[11px] text-[#eab308] font-medium">
                      {tr("主目录存在未提交改动，请选择闭环合并方式：", "Main dir has uncommitted changes — choose a merge strategy:")}
                    </div>
                    <div className="flex gap-1.5">
                      <button
                        disabled={busy}
                        onClick={() => handleMerge("auto_stash")}
                        className="flex-1 py-1 rounded bg-[var(--primary)] text-white text-[11px] font-medium hover:opacity-90"
                      >
                        {tr("暂存主目录并合并", "Stash main & merge")}
                      </button>
                      <button
                        disabled={busy}
                        onClick={() => handleMerge("apply_patch")}
                        className="flex-1 py-1 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[11px] font-medium"
                      >
                        {tr("补丁合入主目录", "Apply patch to main")}
                      </button>
                    </div>
                  </div>
                )}

                {precheck && !precheck.can_merge && room && (
                  <div className="p-2 rounded-lg border border-[#ef4444]/40 bg-[#ef4444]/10 space-y-1.5">
                    <div className="text-[#f87171]">
                      {tr("冲突文件：", "Conflicting files:")} {precheck.conflicted_files.join(", ") || tr("存在合并冲突", "Merge conflict")}
                    </div>
                    <button
                      onClick={async () => {
                        await api.requestAutoRebase(
                          room.id,
                          selectedAgent?.handle ?? agents[0]?.handle ?? "agent",
                          room.base_branch,
                          precheck.conflicted_files,
                        );
                        setStatusMsg(tr("已派发 Agent 执行自动 Rebase 解冲突", "Dispatched agent to auto-rebase and resolve conflicts"));
                      }}
                      className="w-full py-1 rounded bg-[#ef4444] text-white font-medium hover:opacity-90"
                    >
                      {tr("派", "Dispatch")} @{selectedAgent?.handle ?? agents[0]?.handle ?? "agent"} {tr("自动 Rebase 解冲突", "to auto-rebase and resolve conflicts")}
                    </button>
                  </div>
                )}

                {showCheckpoints && room && (
                  <div className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                    <div className="font-medium text-[var(--fg)]">
                      {tr(`本机通用快照 (${checkpoints.length})`, `Local snapshots (${checkpoints.length})`)}
                    </div>
                    {checkpoints.length === 0 ? (
                      <div className="text-[var(--muted)]">{tr("暂无快照（每次派活前后自动生成）", "No snapshots (auto-created before/after each dispatch)")}</div>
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
                            {tr("回滚", "Roll back")}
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
                <div className="px-2.5 py-2 border-b border-[var(--border)] bg-[var(--bg)] flex items-center justify-between gap-2">
                  <span className="font-medium">
                    {tr(`文件变更 (${diff?.files.length ?? 0})`, `File changes (${diff?.files.length ?? 0})`)}
                  </span>
                  <div className="flex items-center gap-1.5">
                    {parsedSections.length > 0 && (
                      <>
                        <button
                          type="button"
                          onClick={() =>
                            setAllDiffFilesOpen(
                              parsedSections.map((s) => s.file),
                              true,
                            )
                          }
                          className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)]"
                        >
                          {tr("全部展开", "Expand all")}
                        </button>
                        <button
                          type="button"
                          onClick={() =>
                            setAllDiffFilesOpen(
                              parsedSections.map((s) => s.file),
                              false,
                            )
                          }
                          className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)]"
                        >
                          {tr("全部折叠", "Collapse all")}
                        </button>
                      </>
                    )}
                  </div>
                </div>
                <div className="flex-1 p-2 font-mono text-xs space-y-2 overflow-y-auto scroll-thin">
                  {parsedSections.length === 0 ? (
                    <div className="text-center font-sans text-[var(--muted)] py-6">
                      {tr("暂无未合并的代码改动", "No unmerged code changes")}
                    </div>
                  ) : (
                    parsedSections.map((sec, secIdx) => {
                      const isOpen = isDiffFileOpen(sec.file, secIdx);
                      return (
                      <div key={sec.file} className="space-y-0.5">
                        <div className="text-[var(--fg)] font-semibold py-1 border-b border-[var(--border)]/60 flex items-center justify-between gap-2">
                          <button
                            type="button"
                            onClick={() => toggleDiffFile(sec.file, secIdx)}
                            className="inline-flex items-center gap-1 min-w-0 text-left hover:text-[var(--primary)] transition-colors"
                          >
                            {isOpen ? (
                              <ChevronDown className="w-3.5 h-3.5 text-[var(--muted)] shrink-0" />
                            ) : (
                              <ChevronRight className="w-3.5 h-3.5 text-[var(--muted)] shrink-0" />
                            )}
                            <span className="truncate">{sec.file}</span>
                          </button>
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
                              {tr("撤销此文件", "Revert this file")}
                            </button>
                          )}
                        </div>
                        {isOpen && sec.lines.slice(0, 200).map((l, idx) => (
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
                      );
                    })
                  )}

                  {commentTarget && (
                    <div className="p-2.5 rounded-lg border border-[var(--primary)] bg-[var(--bg)] font-sans space-y-1.5">
                      <div className="font-medium">
                        {commentTarget.file}:{commentTarget.line} {tr("批注 → @", "Comment → @")}
                        {selectedAgent?.handle ?? agents[0]?.handle ?? "agent"}
                      </div>
                      <input
                        value={commentText}
                        onChange={(e) => setCommentText(e.target.value)}
                        placeholder={tr("输入修改意见，直接发回返工...", "Type revision feedback to send back...")}
                        className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none"
                      />
                      <div className="flex justify-end gap-1.5">
                        <button
                          onClick={() => setCommentTarget(null)}
                          className="px-2 py-0.5 rounded border border-[var(--border)] text-[var(--muted)]"
                        >
                          {tr("取消", "Cancel")}
                        </button>
                        <button
                          disabled={!commentText.trim()}
                          onClick={() => {
                            const note = commentText.trim();
                            if (note) {
                              setDraftComments((prev) => [
                                ...prev,
                                {
                                  id: `${Date.now()}-${Math.random().toString(36).slice(2, 6)}`,
                                  file: commentTarget.file,
                                  line: commentTarget.line,
                                  note,
                                },
                              ]);
                            }
                            setCommentText("");
                            setCommentTarget(null);
                          }}
                          className="px-2 py-0.5 rounded border border-[var(--primary)]/50 text-[var(--primary)] hover:bg-[var(--primary)]/10 disabled:opacity-40"
                        >
                          {tr("加入草稿", "Add Draft")}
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
                          {tr("立即发送", "Send Now")}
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
      ) : tab === "artifacts" ? (
        <ArtifactsPanel
          room={room}
          artifacts={artifacts}
          onRefreshArtifacts={onRefreshArtifacts}
          onQuoteArtifactToChat={onQuoteArtifactToChat}
          onPinToRoomContext={onPinArtifactToContext}
          onJumpToMessage={onJumpToMessage}
        />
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
                {tr("全部", "All")}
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
                {tr("全员共享", "Shared")}
              </button>
            </div>
            <div className="relative">
              <Search className="w-3.5 h-3.5 text-[var(--muted)] absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none" />
              <input
                value={assetQuery}
                onChange={(e) => setAssetQuery(e.target.value)}
                placeholder={tr("搜索 Skill 技能或 MCP 工具...", "Search skills or MCP tools...")}
                className="w-full pl-8 pr-2.5 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none focus:border-[var(--primary)]"
              />
            </div>
          </div>

          {/* Section 1: Local MCP Tools (with real client owner tags) */}
          <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
            <div className="flex items-center justify-between">
              <span className="font-semibold inline-flex items-center gap-1.5">
                <Plug className="w-3.5 h-3.5 text-[var(--primary)]" />
                {tr(`MCP 工具 (${filteredMcps.length})`, `MCP tools (${filteredMcps.length})`)}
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
                <RefreshCw className="w-3 h-3" /> {tr("同步", "Sync")}
              </button>
            </div>

            {mcpHint && <div className="text-[#22c55e] text-[11px]">{mcpHint}</div>}

            <div className="space-y-1.5 text-[var(--muted)]">
              {filteredMcps.length === 0 ? (
                <div className="text-[11px] leading-relaxed">
                  {agentFilter === "all"
                    ? tr("未在各客户端配置文件中检测到第三方 MCP 服务，可点击「同步」重新扫描。", "No third-party MCP services found in client config files — click Sync to rescan.")
                    : tr(`当前筛选（@${agentFilter}）下暂无外部 MCP 配置。`, `No external MCP config under the current filter (@${agentFilter}).`)}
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
                            {owner === "*" ? tr("通用", "Universal") : `@${owner}`}
                          </span>
                        ))}
                      </div>
                    </div>
                    {m.last_error && (
                      <div className="text-[10px] text-[#f87171] truncate">{m.last_error}</div>
                    )}
                    <div className="flex items-center justify-between gap-1.5">
                      <span className="text-[10px] text-[var(--muted)] tabular-nums">
                        {tr(`${m.transport} · ${m.tools.length} 个工具`, `${m.transport} · ${m.tools.length} tools`)}
                      </span>
                      <div className="flex items-center gap-1">
                        <button
                          onClick={async () => {
                            try {
                              setMcpHint(tr(`正在探测 ${m.id} 工具列表...`, `Probing ${m.id} tool list...`));
                              const tools = await api.mcpProbeServer(m.id);
                              setMcpHint(tr(`${m.id} 探测成功：发现 ${tools.length} 个工具`, `${m.id} probed: found ${tools.length} tools`));
                              setMcpGw(await api.mcpGatewaySnapshot());
                            } catch (e) {
                              setMcpHint(tr(`探测失败: ${String(e)}`, `Probe failed: ${String(e)}`));
                            }
                          }}
                          className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--fg)]/30 text-[10px]"
                        >
                          {tr("探测", "Probe")}
                        </button>
                        {(onlinePeerCount > 0 || m.exposed) && (
                          <button
                            onClick={async () => {
                              try {
                                const msg = await api.mcpToggleExpose(m.id, !m.exposed);
                                setMcpHint(msg);
                                setMcpGw(await api.mcpGatewaySnapshot());
                              } catch (e) {
                                setMcpHint(tr(`操作失败: ${String(e)}`, `Operation failed: ${String(e)}`));
                              }
                            }}
                            className={`px-2 py-0.5 rounded text-[10px] border ${
                              m.exposed
                                ? "border-[#22c55e]/50 bg-[#22c55e]/15 text-[#22c55e]"
                                : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)]"
                            }`}
                          >
                            {m.exposed ? tr("允许跨机", "Cross-machine") : tr("仅本机", "Local only")}
                          </button>
                        )}
                      </div>
                    </div>
                  </div>
                ))
              )}
            </div>

            <div className="text-[10px] text-[var(--muted)]/80">
              {tr("仅展示配置文件中已注册的外部 MCP（IDE 内置工具不在此列）", "Shows only external MCP registered in config files (built-in IDE tools excluded)")}
            </div>

            {/* Remote MCP Catalog (shown only when remote nodes expose MCP servers) */}
            {(mcpGw?.remote_nodes.length ?? 0) > 0 && (
              <div className="pt-2 border-t border-[var(--border)] space-y-1.5">
                <div className="font-medium text-[var(--fg)]">
                  {tr("远端节点 MCP 目录（原地运行 + 代理调用）", "Remote node MCP catalog (run in place + proxy call)")}
                </div>
                {mcpGw!.remote_nodes.map((rn) => (
                  <div
                    key={rn.node_id}
                    className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1.5"
                  >
                    <div className="font-mono text-[11px] text-[var(--primary)]">
                      {tr(`${rn.node_name} (${rn.entries.length} 个已暴露服务)`, `${rn.node_name} (${rn.entries.length} exposed services)`)}
                    </div>
                    {rn.entries.map((ent) => (
                      <div key={ent.server_id} className="space-y-1 pl-1 border-l border-[var(--border)]">
                        <div className="font-mono text-[var(--fg)]">
                          {tr(`${rn.node_name}:${ent.server_id} (${ent.tools.length} 工具)`, `${rn.node_name}:${ent.server_id} (${ent.tools.length} tools)`)}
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
                                  setMcpCallOutput(tr(`正在代理调用 ${rn.node_name}:${ent.server_id}/${t.name}...`, `Proxying call to ${rn.node_name}:${ent.server_id}/${t.name}...`));
                                  const res = await api.mcpProxyCall(
                                    rn.node_id,
                                    ent.server_id,
                                    t.name,
                                    {},
                                    room?.id ?? null,
                                  );
                                  setMcpCallOutput(JSON.stringify(res, null, 2));
                                } catch (e) {
                                  setMcpCallOutput(tr(`代理调用失败: ${String(e)}`, `Proxy call failed: ${String(e)}`));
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
                          {tr("可复用无状态模板（密钥留本地）：", "Reusable stateless templates (keys stay local):")}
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
                                  setMcpHint(tr(`导入失败: ${String(e)}`, `Import failed: ${String(e)}`));
                                }
                              }}
                              className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[10px]"
                            >
                              {tr(`+ 导入 ${tpl.server_id}`, `+ Import ${tpl.server_id}`)}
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
                  <span>{tr(`导入无状态模板「${pendingTemplate.server_id}」（密钥仅存本地）`, `Import stateless template "${pendingTemplate.server_id}" (key stays local)`)}</span>
                  <button
                    onClick={() => setPendingTemplate(null)}
                    className="text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    {tr("取消", "Cancel")}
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
                        placeholder={tr(`输入本地 ${k}`, `Enter local ${k}`)}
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
                        setMcpHint(tr(`导入失败: ${String(e)}`, `Import failed: ${String(e)}`));
                      }
                    }}
                    className="px-2.5 py-1 rounded bg-[var(--primary)] text-white text-[11px] font-medium"
                  >
                    {tr("确认写入本地配置", "Confirm & write local config")}
                  </button>
                </div>
              </div>
            )}

            {pendingProxyTool && (
              <div className="p-2.5 rounded-lg border border-[var(--primary)] bg-[var(--bg)] space-y-2">
                <div className="flex items-center justify-between text-[11px] font-medium">
                  <span className="truncate">
                    {tr(`调用 ${pendingProxyTool.nodeName}:${pendingProxyTool.serverId}/${pendingProxyTool.tool.name}`, `Call ${pendingProxyTool.nodeName}:${pendingProxyTool.serverId}/${pendingProxyTool.tool.name}`)}
                  </span>
                  <button
                    onClick={() => setPendingProxyTool(null)}
                    className="text-[var(--muted)] hover:text-[var(--fg)] shrink-0"
                  >
                    {tr("取消", "Cancel")}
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
                        setMcpCallOutput(tr(`正在代理调用 ${tgt.nodeName}:${tgt.serverId}/${tgt.tool.name}...`, `Proxying call to ${tgt.nodeName}:${tgt.serverId}/${tgt.tool.name}...`));
                        const res = await api.mcpProxyCall(
                          tgt.nodeId,
                          tgt.serverId,
                          tgt.tool.name,
                          parsed,
                          room?.id ?? null,
                        );
                        setMcpCallOutput(JSON.stringify(res, null, 2));
                      } catch (e) {
                        setMcpCallOutput(tr(`代理调用失败: ${String(e)}`, `Proxy call failed: ${String(e)}`));
                      }
                    }}
                    className="px-2.5 py-1 rounded bg-[var(--primary)] text-white text-[11px] font-medium"
                  >
                    {tr("执行远程工具", "Run remote tool")}
                  </button>
                </div>
              </div>
            )}

            {mcpCallOutput && (
              <div className="p-2 rounded border border-[var(--border)] bg-[var(--bg)] space-y-1">
                <div className="flex items-center justify-between text-[10px] text-[var(--muted)]">
                  <span>{tr("远程 MCP 代理调用返回", "Remote MCP proxy call result")}</span>
                  <button onClick={() => setMcpCallOutput(null)}>{tr("关闭", "Close")}</button>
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
                {tr(`Skill 技能库 (${filteredSkills.length})`, `Skill library (${filteredSkills.length})`)}
              </span>
              <button
                type="button"
                disabled={skillDistilling}
                onClick={() => {
                  if (skillModal && !skillDistilling && skillBody.trim()) {
                    setSkillModal(false);
                  } else if (room) {
                    void handleDistillSkillFromChat();
                  } else {
                    setSkillModal((v) => !v);
                  }
                }}
                className="text-[var(--primary)] hover:underline font-medium disabled:opacity-50"
              >
                {skillDistilling
                  ? tr("AI 提炼中...", "Distilling...")
                  : skillModal
                    ? tr("收起编辑器", "Close editor")
                    : tr("+ AI 从群聊提炼", "+ AI Distill from chat")}
              </button>
            </div>

            {skillSyncHint && <div className="text-[#22c55e] text-[11px]">{skillSyncHint}</div>}

            {skillModal && (
              <div className="p-2.5 rounded-lg border border-[var(--primary)]/35 bg-[var(--bg)] space-y-2">
                {skillDraftMeta && (
                  <div className="text-[10.5px] text-[var(--primary)] leading-snug">
                    {skillDraftMeta}
                  </div>
                )}
                <div className="flex items-center gap-1.5">
                  <input
                    value={skillName}
                    onChange={(e) => setSkillName(e.target.value)}
                    placeholder={tr("技能名 (如 agora-tauri-build)", "Skill name (e.g. agora-tauri-build)")}
                    className="flex-1 px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs font-mono focus:outline-none focus:border-[var(--primary)]"
                  />
                  {room && (
                    <button
                      type="button"
                      disabled={skillDistilling}
                      onClick={() => void handleDistillSkillFromChat()}
                      title={tr("重新由左侧首位可用成员提炼", "Re-distill using top sidebar agent")}
                      className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[10.5px] text-[var(--muted)] hover:text-[var(--primary)] disabled:opacity-50 shrink-0"
                    >
                      {tr("重新提炼", "Re-distill")}
                    </button>
                  )}
                </div>
                <textarea
                  rows={7}
                  value={skillBody}
                  onChange={(e) => setSkillBody(e.target.value)}
                  placeholder={tr("输入或微调 SKILL.md 内容（将写入本机全员共享技能库并同步至已接入 Agent）...", "Review/edit SKILL.md content (saved to Shared Skills for all connected agents)...")}
                  className="w-full px-2 py-1.5 rounded border border-[var(--border)] bg-[var(--card)] text-[11px] font-mono leading-relaxed focus:outline-none focus:border-[var(--primary)] scroll-thin"
                />
                <button
                  type="button"
                  disabled={skillDistilling || !skillName.trim() || !skillBody.trim()}
                  onClick={handleSaveSkill}
                  className="w-full py-1.5 rounded bg-[var(--primary)] text-white inline-flex items-center justify-center gap-1 font-medium disabled:opacity-40"
                >
                  <Check className="w-3.5 h-3.5" /> {tr("保存至全员共享技能库", "Save to Shared Skill Library")}
                </button>
              </div>
            )}

            <div className="space-y-1.5 max-h-[320px] overflow-y-auto scroll-thin">
              {filteredSkills.length === 0 ? (
                <div className="text-[11px] text-[var(--muted)] py-2 text-center">
                  {tr("没有匹配的 Skill 技能", "No matching skills")}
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
                            title={tr("填入底部输入框，立即在群聊中调用此技能", "Fill into the input box to call this skill in chat")}
                            className="hidden group-hover:inline-flex px-1.5 py-0.5 rounded bg-[var(--primary)] text-white text-[10px] font-medium"
                          >
                            {tr("使用", "Use")}
                          </button>
                          <button
                            type="button"
                            onClick={async () => {
                              try {
                                const content = await api.readSkillContent(s.name, room?.id ?? null);
                                setSkillName(s.name);
                                setSkillBody(content);
                                setSkillDraftMeta(
                                  badge.shared
                                    ? tr(`正在编辑全员共享技能「${s.name}」`, `Editing shared skill "${s.name}"`)
                                    : tr(`预览成员私有技能「${s.name}」· 保存将同步为全员共享`, `Previewing "${s.name}" · Saving promotes it to Shared`),
                                );
                                setSkillModal(true);
                              } catch (e) {
                                setSkillSyncHint(tr(`读取技能失败: ${String(e)}`, `Read failed: ${String(e)}`));
                              }
                            }}
                            title={tr("查看或编辑此 SKILL.md 内容", "View or edit SKILL.md")}
                            className="hidden group-hover:inline-flex px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            {tr("查看", "View")}
                          </button>
                          {!badge.shared && s.scope !== "node_only" && (
                            <button
                              onClick={async () => {
                                try {
                                  await api.promoteSkillToShared(s.name, room?.id ?? null);
                                  setSkillSyncHint(tr(`已将「${s.name}」设为全员共享技能`, `Set "${s.name}" as a shared skill`));
                                  setTimeout(() => setSkillSyncHint(null), 3000);
                                  onSyncAssets();
                                } catch (e) {
                                  setSkillSyncHint(tr(`共享失败: ${String(e)}`, `Share failed: ${String(e)}`));
                                }
                              }}
                              title={tr("复制到本机共享技能库，供所有 Agent 共同使用", "Copy to the local shared skill library for all agents")}
                              className="hidden group-hover:inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)]"
                            >
                              <Share2 className="w-2.5 h-2.5" /> {tr("共享", "Share")}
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

          {/* Section 3: Cross-Machine Collaboration (R-14 A+B v2 minimalist MeshPanel) */}
          <MeshPanel
            room={room}
            meshInfo={meshInfo}
            expanded={meshExpanded}
            onExpandedChange={setMeshExpanded}
            onRefreshMesh={onRefreshMesh}
            skillDiffSection={
              <>
              {/* Cross-machine Skill Diff & Sync */}
              <div className="pt-2 border-t border-[var(--border)] space-y-1.5">
                <div className="flex items-center justify-between">
                  <span className="font-medium text-[var(--fg)]">
                    {tr(`跨机 Skill 对比与同步 (${skillDiffs.length})`, `Cross-machine skill diff & sync (${skillDiffs.length})`)}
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
                    <RefreshCw className="w-3 h-3" /> {tr("刷新", "Refresh")}
                  </button>
                </div>
                {skillDiffs.length === 0 ? (
                  <div className="text-[var(--muted)]">
                    {tr("连接其他机器的 Agora 后自动上报 Skill 清单并按 hash 对比差量", "Connecting other Agora nodes auto-reports skill manifests and diffs them by hash")}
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
                            className={`px-1.5 py-0.5 rounded text-[10px] border shrink-0 text-[var(--fg)] ${
                              d.status === "conflict"
                                ? "border-[#f59e0b]/45 bg-[#f59e0b]/15"
                                : d.status === "remote_only"
                                  ? "border-[var(--primary)]/45 bg-[var(--primary)]/15"
                                  : d.status === "local_only"
                                    ? "border-[#3b82f6]/45 bg-[#3b82f6]/15"
                                    : d.status === "node_exclusive"
                                      ? "border-[var(--border)] bg-[var(--card)] text-[var(--muted)]"
                                      : "border-[#22c55e]/45 bg-[#22c55e]/15"
                            }`}
                          >
                            {d.status === "conflict"
                              ? tr("同名冲突", "Name conflict")
                              : d.status === "remote_only"
                                ? tr(`仅 ${d.remote_node_name}`, `Only ${d.remote_node_name}`)
                                : d.status === "local_only"
                                  ? tr("仅本机", "Local only")
                                  : d.status === "node_exclusive"
                                    ? tr("机器专属(隔离)", "Machine-exclusive (isolated)")
                                    : tr("已同步", "Synced")}
                          </span>
                        </div>
                        <div className="flex items-center gap-1.5 flex-wrap">
                          {d.status === "remote_only" && (
                            <button
                              disabled={Boolean(room?.local_only)}
                              title={room?.local_only ? tr("当前房间已开启「仅限本机」，禁止跨机拉取 Skill", "Room is local-only — cross-machine skill pull disabled") : undefined}
                              onClick={async () => {
                                try {
                                  await api.pullRemoteSkill(
                                    d.remote_node_id,
                                    d.name,
                                    null,
                                    room?.id ?? null,
                                  );
                                  setSkillSyncHint(tr(`已从 ${d.remote_node_name} 拉取并挂载 ${d.name}`, `Pulled and mounted ${d.name} from ${d.remote_node_name}`));
                                  onSyncAssets();
                                } catch (e) {
                                  setSkillSyncHint(String(e));
                                }
                              }}
                              className="px-2 py-0.5 rounded bg-[var(--primary)] text-white text-[11px] disabled:opacity-45 disabled:cursor-not-allowed"
                            >
                              {tr("拉取到本机", "Pull to this machine")}
                            </button>
                          )}
                          {d.status === "local_only" && (
                            <button
                              disabled={Boolean(room?.local_only)}
                              title={room?.local_only ? tr("当前房间已开启「仅限本机」，禁止跨机推送 Skill", "Room is local-only — cross-machine skill push disabled") : undefined}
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
                              className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[11px] disabled:opacity-45 disabled:cursor-not-allowed"
                            >
                            {tr(`推送至 ${d.remote_node_name}`, `Push to ${d.remote_node_name}`)}
                          </button>
                        )}
                        {d.status === "conflict" && (
                          <button
                            disabled={Boolean(room?.local_only)}
                            title={room?.local_only ? tr("当前房间已开启「仅限本机」，禁止跨机对比 Skill", "Room is local-only — cross-machine skill compare disabled") : undefined}
                            onClick={async () => {
                              try {
                                const cmp = await api.compareRemoteSkill(
                                  d.remote_node_id,
                                  d.name,
                                  room?.id ?? null,
                                );
                                setSkillCompare(cmp);
                                setMergedSkillDraft(cmp.remote_content);
                              } catch (e) {
                                setSkillSyncHint(String(e));
                              }
                            }}
                            className="px-2 py-0.5 rounded border border-[#f59e0b]/45 bg-[#f59e0b]/15 text-[var(--fg)] hover:bg-[#f59e0b]/25 text-[11px] disabled:opacity-45 disabled:cursor-not-allowed"
                          >
                            {tr("对比 Diff & 合并", "Compare diff & merge")}
                          </button>
                        )}
                      </div>
                    </div>
                  ))}
                </div>
              )}

              {skillCompare && (
                <div className="p-2 rounded-lg border border-[#f59e0b]/50 bg-[var(--bg)] space-y-1.5">
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-mono font-medium text-[var(--fg)] min-w-0 truncate">
                      {tr(`${skillCompare.name} · 本机 vs ${skillCompare.remote_node_name}`, `${skillCompare.name} · local vs ${skillCompare.remote_node_name}`)}
                    </span>
                    <button
                      onClick={() => setSkillCompare(null)}
                      className="text-[var(--muted)] hover:text-[var(--fg)] shrink-0"
                    >
                      {tr("关闭", "Close")}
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
                      disabled={Boolean(room?.local_only)}
                      onClick={async () => {
                        try {
                          await api.pullRemoteSkill(
                            skillCompare.remote_node_id,
                            skillCompare.name,
                            mergedSkillDraft,
                            room?.id ?? null,
                          );
                          setSkillSyncHint(tr(`已保存合并后的 ${skillCompare.name} 至本机共享库`, `Saved merged ${skillCompare.name} to the local shared library`));
                          setSkillCompare(null);
                          onSyncAssets();
                        } catch (e) {
                          setSkillSyncHint(String(e));
                        }
                      }}
                      className="px-2 py-1 rounded bg-[var(--primary)] text-white text-[11px] disabled:opacity-45"
                    >
                      {tr("保存合并版", "Save merged version")}
                    </button>
                    <button
                      disabled={Boolean(room?.local_only)}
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
                      className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[11px] disabled:opacity-45"
                    >
                      {tr("以本机覆盖远端", "Overwrite remote with local")}
                    </button>
                  </div>
                </div>
              )}
            </div>
              </>
            }
          />
        </div>
      )}
    </aside>
  );
});
