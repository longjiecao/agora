import { useEffect, useMemo, useState } from "react";
import {
  Check,
  Copy,
  ExternalLink,
  GitBranch,
  GitMerge,
  Laptop,
  Plug,
  RefreshCw,
  RotateCcw,
  ShieldCheck,
  Sparkles,
} from "lucide-react";
import { openPath } from "@tauri-apps/plugin-opener";
import { api } from "../api";
import type {
  Agent,
  CheckpointInfo,
  DetectedGuiIde,
  McpGatewaySnapshot,
  McpServerRecord,
  MergePrecheck,
  MeshInfoPayload,
  PairingCodeInfo,
  RemoteDiffRecord,
  RemoteNodeProfile,
  Room,
  SkillCompareResult,
  SkillDiffItem,
  SkillRecord,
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
  onRefreshRoom: () => void;
  onSyncAssets: () => void;
  onSendInlineComment: (agentHandle: string, file: string, line: number, note: string) => void;
}

interface ParsedDiffLine {
  kind: "meta" | "ctx" | "add" | "del";
  lineNo: number | null;
  text: string;
}

function parseUnifiedDiff(raw: string): { file: string; lines: ParsedDiffLine[] }[] {
  const sections: { file: string; lines: ParsedDiffLine[] }[] = [];
  let current: { file: string; lines: ParsedDiffLine[] } | null = null;
  let newLine = 0;

  for (const line of raw.split("\n")) {
    if (line.startsWith("diff --git ")) {
      const m = line.match(/b\/(.+)$/);
      current = { file: m ? m[1] : line, lines: [] };
      sections.push(current);
      continue;
    }
    if (!current) continue;
    if (line.startsWith("--- ") || line.startsWith("+++ ") || line.startsWith("index ")) {
      continue;
    }
    if (line.startsWith("@@")) {
      const m = line.match(/\+(\d+)/);
      newLine = m ? parseInt(m[1], 10) : 1;
      current.lines.push({ kind: "meta", lineNo: null, text: line });
    } else if (line.startsWith("+")) {
      current.lines.push({ kind: "add", lineNo: newLine++, text: line });
    } else if (line.startsWith("-")) {
      current.lines.push({ kind: "del", lineNo: newLine, text: line });
    } else {
      current.lines.push({ kind: "ctx", lineNo: newLine++, text: line });
    }
  }
  return sections;
}

export function InspectorPane({
  room,
  agents,
  worktrees,
  skills,
  mcpServers,
  meshInfo,
  onRefreshRoom,
  onSyncAssets,
  onSendInlineComment,
}: InspectorPaneProps) {
  const [tab, setTab] = useState<"diff" | "assets">("diff");
  const [selectedWtId, setSelectedWtId] = useState<string | null>(null);
  const [diff, setDiff] = useState<WorktreeDiff | null>(null);
  const [precheck, setPrecheck] = useState<MergePrecheck | null>(null);
  const [busy, setBusy] = useState(false);
  const [statusMsg, setStatusMsg] = useState<string | null>(null);
  const [commentTarget, setCommentTarget] = useState<{ file: string; line: number } | null>(null);
  const [commentText, setCommentText] = useState("");
  const [skillModal, setSkillModal] = useState(false);
  const [skillName, setSkillName] = useState("");
  const [skillBody, setSkillBody] = useState("");
  const [guiIdes, setGuiIdes] = useState<DetectedGuiIde[]>([]);
  const [copiedHint, setCopiedHint] = useState<string | null>(null);
  const [pairing, setPairing] = useState<PairingCodeInfo | null>(null);
  const [nodeProfiles, setNodeProfiles] = useState<RemoteNodeProfile[]>([]);
  const [nodeEditorOpen, setNodeEditorOpen] = useState(false);
  const [profName, setProfName] = useState("");
  const [profEndpoints, setProfEndpoints] = useState("ws://192.168.1.10:19420,ws://100.64.0.10:19420");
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

  useEffect(() => {
    api.listRemoteNodeProfiles().then(setNodeProfiles).catch(() => {});
    api
      .listCrossMachineSkillDiffs(room?.id ?? null)
      .then(setSkillDiffs)
      .catch(() => setSkillDiffs([]));
    api.mcpGatewaySnapshot().then(setMcpGw).catch(() => {});
    api.detectGuiIdes().then(setGuiIdes).catch(() => {});
  }, [meshInfo, room, skills, mcpServers]);

  useEffect(() => {
    if (!room) {
      setRemoteDiffs([]);
      return;
    }
    api.listRemoteDiffs(room.id).then(setRemoteDiffs).catch(() => setRemoteDiffs([]));
  }, [room, meshInfo]);

  const activeWorktrees = useMemo(
    () => worktrees.filter((w) => w.status !== "cleaned"),
    [worktrees],
  );

  const selectedWt = useMemo(
    () => activeWorktrees.find((w) => w.id === selectedWtId) ?? activeWorktrees[0] ?? null,
    [activeWorktrees, selectedWtId],
  );

  const selectedAgent = useMemo(
    () => agents.find((a) => a.id === selectedWt?.agent_id) ?? null,
    [agents, selectedWt],
  );

  useEffect(() => {
    if (!room || !selectedWt) {
      setCheckpoints([]);
      return;
    }
    api
      .listCheckpoints(room.id, selectedWt.id)
      .then(setCheckpoints)
      .catch(() => setCheckpoints([]));
  }, [room, selectedWt, diff]);

  useEffect(() => {
    if (!room || !selectedWt) {
      setDiff(null);
      setPrecheck(null);
      return;
    }
    let cancelled = false;
    api
      .inspectWorktree(room.id, selectedWt.id)
      .then((d) => !cancelled && setDiff(d))
      .catch(() => !cancelled && setDiff(null));
    api
      .precheckMerge(room.id, selectedWt.id)
      .then((p) => !cancelled && setPrecheck(p))
      .catch(() => !cancelled && setPrecheck(null));
    return () => {
      cancelled = true;
    };
  }, [room, selectedWt]);

  const parsedSections = useMemo(
    () => (diff ? parseUnifiedDiff(diff.unified_diff) : []),
    [diff],
  );

  async function handleMerge() {
    if (!room || !selectedWt) return;
    setBusy(true);
    setStatusMsg(null);
    try {
      const res = await api.mergeWorktree(room.id, selectedWt.id, true);
      setStatusMsg(res.message);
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
      onRefreshRoom();
    } catch (e) {
      setStatusMsg(String(e));
    } finally {
      setBusy(false);
    }
  }

  async function handleSaveSkill() {
    if (!skillName.trim() || !skillBody.trim()) return;
    await api.saveDistilledSkill(skillName.trim(), "shared", skillBody.trim());
    setSkillModal(false);
    setSkillName("");
    setSkillBody("");
    onSyncAssets();
  }

  return (
    <aside className="w-[310px] shrink-0 border-l border-[var(--border)] bg-[var(--sidebar)] flex flex-col min-h-0">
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
                    onClick={async () => {
                      if (!room) return;
                      try {
                        const msg = await api.applyRemotePatch(room.id, rd.patch_bundle);
                        setStatusMsg(msg);
                        onRefreshRoom();
                      } catch (e) {
                        setStatusMsg(String(e));
                      }
                    }}
                    className="w-full py-1 rounded bg-[var(--primary)] text-white font-medium hover:opacity-90"
                  >
                    应用远端补丁至本机工作区 (git apply)
                  </button>
                </div>
              ))}
            </div>
          )}

          {!selectedWt ? (
            <div className="p-4 rounded-xl border border-dashed border-[var(--border)] text-[var(--muted)] text-center leading-relaxed">
              当前房间暂无活跃 Worktree。当写入型 Agent 开始编码时，隔离分支与 Diff 将自动出现在此处。
            </div>
          ) : (
            <>
              {activeWorktrees.length > 1 && (
                <div className="flex gap-1 overflow-x-auto pb-1">
                  {activeWorktrees.map((w) => (
                    <button
                      key={w.id}
                      onClick={() => setSelectedWtId(w.id)}
                      className={`px-2 py-1 rounded border text-xs font-mono shrink-0 ${
                        w.id === selectedWt.id
                          ? "border-[var(--primary)] bg-[var(--card)] text-[var(--fg)]"
                          : "border-[var(--border)] text-[var(--muted)]"
                      }`}
                    >
                      {w.branch_name.split("/").pop()}
                    </button>
                  ))}
                </div>
              )}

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
                    onClick={handleMerge}
                    className="flex-1 inline-flex items-center justify-center gap-1.5 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90 disabled:opacity-45 transition"
                  >
                    <GitMerge className="w-3.5 h-3.5" />
                    <span>{selectedWt.status === "merged" ? "已合并" : `合并至 ${room?.base_branch}`}</span>
                  </button>
                  <button
                    disabled={busy}
                    onClick={() => setShowCheckpoints((v) => !v)}
                    title={`本机时间旅行快照 (${checkpoints.length})`}
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 text-[var(--muted)] hover:text-[var(--fg)] transition"
                  >
                    <RotateCcw className="w-3.5 h-3.5" />
                  </button>
                  <button
                    disabled={busy}
                    onClick={handleVerify}
                    title="运行 hermes verify"
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 text-[var(--muted)] hover:text-[var(--fg)] transition"
                  >
                    <ShieldCheck className="w-3.5 h-3.5" />
                  </button>
                  <button
                    onClick={() => openPath(selectedWt.worktree_path)}
                    title="在外部资源管理器打开 Worktree"
                    className="px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 text-[var(--muted)] hover:text-[var(--fg)] transition"
                  >
                    <ExternalLink className="w-3.5 h-3.5" />
                  </button>
                </div>

                {precheck && !precheck.can_merge && room && (
                  <div className="p-2 rounded-lg border border-[#ef4444]/40 bg-[#ef4444]/10 space-y-1.5">
                    <div className="text-[#f87171]">
                      冲突文件：{precheck.conflicted_files.join(", ") || "存在合并冲突"}
                    </div>
                    <button
                      onClick={async () => {
                        await api.requestAutoRebase(
                          room.id,
                          selectedAgent?.handle ?? "hermes-coder",
                          room.base_branch,
                          precheck.conflicted_files,
                        );
                        setStatusMsg("已派发 Agent 执行自动 Rebase 解冲突");
                      }}
                      className="w-full py-1 rounded bg-[#ef4444] text-white font-medium hover:opacity-90"
                    >
                      派 @{selectedAgent?.handle ?? "hermes-coder"} 自动 Rebase 解冲突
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
                                const msg = await api.rollbackFile(
                                  room.id,
                                  selectedWt.id,
                                  checkpoints[0].ref_name,
                                  sec.file,
                                );
                                setStatusMsg(msg);
                                onRefreshRoom();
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
                              if (l.lineNo && (l.kind === "add" || l.kind === "del")) {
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
                        {selectedAgent?.handle ?? "hermes-coder"}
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
                          onClick={() => {
                            if (commentText.trim()) {
                              onSendInlineComment(
                                selectedAgent?.handle ?? "hermes-coder",
                                commentTarget.file,
                                commentTarget.line,
                                commentText.trim(),
                              );
                            }
                            setCommentText("");
                            setCommentTarget(null);
                          }}
                          className="px-2 py-0.5 rounded bg-[var(--primary)] text-white"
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
        </div>
      ) : (
        /* Tab 2: Multi-IDE MCP, Remote Nodes & Shared Skills */
        <div className="flex-1 min-h-0 p-2.5 space-y-2.5 overflow-y-auto scroll-thin text-xs">
          {/* Multi-IDE MCP Auto-Detection & One-Click Injection */}
          <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
            <div className="flex items-center justify-between">
              <span className="font-semibold inline-flex items-center gap-1.5">
                <Plug className="w-3.5 h-3.5 text-[var(--primary)]" />
                外部 GUI IDE 一键检测与注入
              </span>
              <button
                onClick={async () => {
                  const list = await api.detectGuiIdes();
                  setGuiIdes(list);
                  const count = list.filter((i) => i.detected).length;
                  setCopiedHint(`已检测本机 GUI IDE：发现 ${count} 个`);
                }}
                className="text-[var(--primary)] hover:underline inline-flex items-center gap-1"
              >
                <RefreshCw className="w-3 h-3" /> 一键检测
              </button>
            </div>

            <div className="space-y-1.5">
              {guiIdes.map((ide) => (
                <div
                  key={ide.id}
                  className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] flex items-center justify-between gap-2"
                >
                  <div className="min-w-0">
                    <div className="flex items-center gap-1.5">
                      <span className="font-medium text-[var(--fg)] truncate">
                        {ide.display_name}
                      </span>
                      <span className="px-1 rounded border text-[9px] font-mono bg-[#8b5cf6]/15 text-[#a78bfa] border-[#8b5cf6]/35">
                        GUI
                      </span>
                    </div>
                    <div className="text-[10px] text-[var(--muted)] truncate">
                      {ide.already_injected
                        ? "已注入 Agora MCP"
                        : ide.detected
                          ? "已检测到本机配置"
                          : "未检测到目录（仍可强制注入）"}
                    </div>
                  </div>
                  <button
                    onClick={async () => {
                      try {
                        const msg = await api.injectGuiIde(ide.id, room?.id ?? null);
                        setCopiedHint(msg);
                        setGuiIdes(await api.detectGuiIdes());
                        onRefreshRoom();
                      } catch (e) {
                        setCopiedHint(`注入失败: ${String(e)}`);
                      }
                    }}
                    className={`px-2 py-1 rounded text-[11px] shrink-0 font-medium ${
                      ide.already_injected
                        ? "border border-[#22c55e]/50 bg-[#22c55e]/15 text-[#22c55e]"
                        : "bg-[var(--primary)] text-white hover:opacity-90"
                    }`}
                  >
                    {ide.already_injected ? "重新注入" : "注入"}
                  </button>
                </div>
              ))}
            </div>

            <div className="flex items-center gap-1.5">
              <button
                onClick={async () => {
                  try {
                    const injected = await api.injectAllGuiIdes(room?.id ?? null);
                    setCopiedHint(
                      injected.length > 0
                        ? `已一键注入：${injected.join("、")}`
                        : "未检测到已安装的 GUI IDE，可点击上方单独注入",
                    );
                    setGuiIdes(await api.detectGuiIdes());
                    onRefreshRoom();
                  } catch (e) {
                    setCopiedHint(`一键注入失败: ${String(e)}`);
                  }
                }}
                className="flex-1 py-1.5 rounded-md bg-[var(--primary)] text-white hover:opacity-90 font-medium"
              >
                一键全部注入
              </button>
              <button
                onClick={async () => {
                  const snippet = await api.generateIdeMcpConfig("agy");
                  await navigator.clipboard.writeText(snippet);
                  setCopiedHint("已复制 Antigravity MCP 配置 JSON");
                }}
                className="px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 inline-flex items-center gap-1"
                title="复制手动配置 JSON"
              >
                <Copy className="w-3 h-3" /> 复制 JSON
              </button>
            </div>
            {copiedHint && <div className="text-[#22c55e]">{copiedHint}</div>}
          </div>

          {/* Multi-Machine Remote Node Pairing & Per-Node Proxy */}
          <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
            <div className="flex items-center justify-between">
              <span className="font-semibold inline-flex items-center gap-1.5">
                <Laptop className="w-3.5 h-3.5 text-[var(--primary)]" />
                跨机节点 ({meshInfo?.nodes.length ?? 0} 在线)
              </span>
              <button
                onClick={() => setNodeEditorOpen((v) => !v)}
                className="text-[var(--primary)] hover:underline"
              >
                + 节点代理
              </button>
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
                      const codeInfo = pairing ?? (await api.createPairingCode());
                      setPairing(codeInfo);
                      const eps = p.endpoints.join(",");
                      const px = p.proxy_url ? ` --proxy "${p.proxy_url}"` : "";
                      const cmd = `agora-node --endpoints "${eps}"${px} --pair-code ${codeInfo.code} --name ${p.node_name}`;
                      await navigator.clipboard.writeText(cmd);
                      setCopiedHint(`已复制 ${p.node_name} 无头命令`);
                      setTimeout(() => setCopiedHint(null), 2500);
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
                {pairing ? `配对码: ${pairing.code}` : "生成 6 位配对码"}
              </button>
            </div>
          </div>

          <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
            <div className="flex items-center justify-between">
              <span className="font-semibold inline-flex items-center gap-1.5">
                <Plug className="w-3.5 h-3.5 text-[var(--primary)]" />
                分布式 MCP 复用网关 ({mcpGw?.local_servers.length ?? mcpServers.length})
              </span>
              <button
                onClick={async () => {
                  onSyncAssets();
                  const snap = await api.mcpGatewaySnapshot();
                  setMcpGw(snap);
                }}
                className="text-[var(--muted)] hover:text-[var(--fg)] inline-flex items-center gap-1"
              >
                <RefreshCw className="w-3 h-3" /> 同步
              </button>
            </div>

            {mcpHint && <div className="text-[#22c55e]">{mcpHint}</div>}

            <div className="space-y-1.5 text-[var(--muted)]">
              {(mcpGw?.local_servers.length ?? 0) === 0 ? (
                <div>点击“同步”加载本机 mcp_config.json（一次托管，全 Agent 复用）</div>
              ) : (
                mcpGw!.local_servers.map((m) => (
                  <div
                    key={m.id}
                    className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] space-y-1"
                  >
                    <div className="flex items-center justify-between gap-1.5">
                      <span className="truncate font-mono text-[var(--fg)]">{m.id}</span>
                      <span className="text-[10px] text-[var(--muted)] shrink-0">
                        {m.transport} · {m.tools.length} 工具
                      </span>
                    </div>
                    {m.last_error && (
                      <div className="text-[10px] text-[#f87171] truncate">{m.last_error}</div>
                    )}
                    <div className="flex items-center gap-1.5 flex-wrap">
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
                        探测工具
                      </button>
                      <button
                        onClick={async () => {
                          const msg = await api.mcpToggleExpose(m.id, !m.exposed);
                          setMcpHint(msg);
                          setMcpGw(await api.mcpGatewaySnapshot());
                        }}
                        className={`px-2 py-0.5 rounded text-[10px] border ${
                          m.exposed
                            ? "border-[#22c55e]/50 bg-[#22c55e]/15 text-[#22c55e]"
                            : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)]"
                        }`}
                      >
                        {m.exposed ? "已允许跨机代理" : "仅本机复用"}
                      </button>
                    </div>
                  </div>
                ))
              )}
            </div>

            {/* P2: Cross-machine Remote MCP Catalog (Run-in-place + Proxy Call) */}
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
                                try {
                                  setMcpCallOutput(`正在代理调用 ${rn.node_name}:${ent.server_id}/${t.name}...`);
                                  const res = await api.mcpProxyCall(
                                    rn.node_id,
                                    ent.server_id,
                                    t.name,
                                    {},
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
                                const msg = await api.mcpImportTemplate(tpl, {});
                                setMcpHint(msg);
                                setMcpGw(await api.mcpGatewaySnapshot());
                                onSyncAssets();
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

          <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2">
            <div className="flex items-center justify-between">
              <span className="font-semibold inline-flex items-center gap-1.5">
                <Sparkles className="w-3.5 h-3.5 text-[var(--primary)]" />
                共享 Skill 仓库 ({skills.length})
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
                className="text-[var(--primary)] hover:underline"
              >
                + 从群聊提炼
              </button>
            </div>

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
                  placeholder="输入 SKILL.md 内容（将自动写入 shared-skills 并联接至 agy）..."
                  className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none"
                />
                <button
                  onClick={handleSaveSkill}
                  className="w-full py-1 rounded bg-[var(--primary)] text-white inline-flex items-center justify-center gap-1"
                >
                  <Check className="w-3.5 h-3.5" /> 写入双端共享库
                </button>
              </div>
            )}

            <div className="space-y-1.5 max-h-[220px] overflow-y-auto scroll-thin text-[var(--muted)]">
              {skills.map((s) => (
                <div key={s.name} className="flex items-center justify-between gap-1.5">
                  <span className="truncate text-[var(--fg)]">{s.name}</span>
                  <div className="flex items-center gap-1 shrink-0">
                    <button
                      onClick={async () => {
                        const makeExclusive = s.scope !== "node_only";
                        const msg = await api.setSkillNodeScope(
                          s.name,
                          room?.id ?? null,
                          makeExclusive,
                        );
                        setSkillSyncHint(msg);
                        onSyncAssets();
                      }}
                      title="切换本机专属(node_scope) / 跨机共享"
                      className="px-1.5 py-0.5 rounded bg-[var(--bg)] border border-[var(--border)] hover:border-[var(--primary)] text-[10px]"
                    >
                      {s.scope === "node_only" ? "本机专属" : s.scope}
                    </button>
                  </div>
                </div>
              ))}
            </div>

            {/* P1-3: Cross-machine Skill Diff, Merge & Hash Delta Sync */}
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
              {skillSyncHint && <div className="text-[#22c55e]">{skillSyncHint}</div>}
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
                              await api.pullRemoteSkill(d.remote_node_id, d.name, null);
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
                              const msg = await api.pushLocalSkill(
                                d.remote_node_id,
                                d.name,
                                room?.id ?? null,
                              );
                              setSkillSyncHint(msg);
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
                        const msg = await api.pushLocalSkill(
                          skillCompare.remote_node_id,
                          skillCompare.name,
                          room?.id ?? null,
                        );
                        setSkillSyncHint(msg);
                        setSkillCompare(null);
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
        </div>
      )}
    </aside>
  );
}
