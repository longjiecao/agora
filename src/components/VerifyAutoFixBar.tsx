import { useEffect, useRef, useState } from "react";
import {
  CheckCircle2,
  ChevronDown,
  ChevronRight,
  Edit3,
  Eye,
  Play,
  RotateCw,
  Send,
  Square,
  Trash2,
  Wrench,
  XCircle,
} from "lucide-react";
import { api } from "../api";
import { useI18n } from "../i18n";
import { logUiSuccess, logUiWarn } from "../logStore";
import { useAppSettings } from "../settingsStore";
import type { Agent, Room, VerifyResult, WorktreeDiff } from "../types";

export interface DraftReviewComment {
  id: string;
  file: string;
  line: number;
  note: string;
}

interface VerifyAutoFixBarProps {
  room: Room;
  agents: Agent[];
  activeWorktreeId: string | null;
  defaultTargetHandle: string | null;
  currentDiff: WorktreeDiff | null;
  roomWorking: boolean;
  draftComments: DraftReviewComment[];
  onRemoveDraftComment: (id: string) => void;
  onClearDraftComments: () => void;
  onDispatchPrompt: (prompt: string) => Promise<void>;
  onRefreshRoom: () => void;
}

export function VerifyAutoFixBar({
  room,
  agents,
  activeWorktreeId,
  defaultTargetHandle,
  currentDiff,
  roomWorking,
  draftComments,
  onRemoveDraftComment,
  onClearDraftComments,
  onDispatchPrompt,
  onRefreshRoom,
}: VerifyAutoFixBarProps) {
  const { tr } = useI18n();
  const { autoFixMaxRounds } = useAppSettings();

  const [command, setCommand] = useState(room.verify_command ?? "");
  const [editingCmd, setEditingCmd] = useState(false);
  const [runningRoomId, setRunningRoomId] = useState<string | null>(null);
  const running = runningRoomId === room.id;
  const [result, setResult] = useState<VerifyResult | null>(null);
  const [outputOpen, setOutputOpen] = useState(false);

  const [targetHandle, setTargetHandle] = useState<string>(
    defaultTargetHandle ?? agents[0]?.handle ?? "",
  );
  const [autoReverify, setAutoReverify] = useState(false);
  const autoReverifyRef = useRef(autoReverify);
  autoReverifyRef.current = autoReverify;
  const [autoRoundsUsed, setAutoRoundsUsed] = useState(0);
  const [awaitingAgentFinish, setAwaitingAgentFinish] = useState(false);
  const prevWorkingRef = useRef(roomWorking);
  const roomIdRef = useRef(room.id);
  roomIdRef.current = room.id;

  // Reset verification state ONLY when switching rooms (not when room.verify_command refreshes!)
  useEffect(() => {
    setResult(null);
    setOutputOpen(false);
    setEditingCmd(false);
    setAwaitingAgentFinish(false);
    setAutoRoundsUsed(0);
    const saved = (room.verify_command ?? "").trim();
    if (saved) {
      setCommand(saved);
      return;
    }
    setCommand("");
    let cancelled = false;
    api
      .detectVerifyCommand(room.id)
      .then((detected) => {
        if (!cancelled && detected) {
          setCommand(detected);
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [room.id]);

  // Keep command synced when room.verify_command changes externally without clearing existing result
  useEffect(() => {
    const saved = (room.verify_command ?? "").trim();
    if (saved && !editingCmd && !running) {
      setCommand((prev) => (prev.trim() === saved ? prev : saved));
    }
  }, [room.verify_command]);

  // Reset targetHandle only when room / worktree / default target changes
  useEffect(() => {
    if (defaultTargetHandle && agents.some((a) => a.handle === defaultTargetHandle)) {
      setTargetHandle(defaultTargetHandle);
    }
  }, [room.id, activeWorktreeId, defaultTargetHandle]);

  // Fallback targetHandle only if the currently selected agent was removed
  useEffect(() => {
    setTargetHandle((cur) => {
      if (cur && agents.some((a) => a.handle === cur)) return cur;
      if (defaultTargetHandle && agents.some((a) => a.handle === defaultTargetHandle)) {
        return defaultTargetHandle;
      }
      return agents[0]?.handle ?? "";
    });
  }, [agents, defaultTargetHandle]);

  async function runCheck(isAutoFollowup = false): Promise<VerifyResult | null> {
    const cmd = command.trim();
    if (!cmd || running) return null;
    const targetRoomId = room.id;
    setRunningRoomId(targetRoomId);
    try {
      if (cmd !== (room.verify_command ?? "").trim()) {
        await api.updateRoomVerifyCommand(targetRoomId, cmd).catch(() => {});
      }
      const res = await api.runVerifyCommand(
        targetRoomId,
        cmd,
        activeWorktreeId && activeWorktreeId !== "main" ? activeWorktreeId : null,
      );
      if (roomIdRef.current !== targetRoomId) return null;
      setResult(res);
      if (res.passed) {
        setOutputOpen(false);
        setAwaitingAgentFinish(false);
        setAutoRoundsUsed(0);
        logUiSuccess(
          isAutoFollowup
            ? tr(
                `自动复检通过 (${(res.duration_ms / 1000).toFixed(1)}s)`,
                `Auto-reverify passed (${(res.duration_ms / 1000).toFixed(1)}s)`,
              )
            : tr(
                `验证通过 (${(res.duration_ms / 1000).toFixed(1)}s)`,
                `Verification passed (${(res.duration_ms / 1000).toFixed(1)}s)`,
              ),
          { source: "Git" },
        );
      } else if (!res.cancelled) {
        setOutputOpen(true);
      }
      onRefreshRoom();
      return res;
    } catch {
      return null;
    } finally {
      setRunningRoomId((cur) => (cur === targetRoomId ? null : cur));
    }
  }

  async function dispatchAutoFix(verifyRes: VerifyResult, roundIdx: number) {
    const handle = targetHandle || agents[0]?.handle;
    if (!handle) return;
    const filesSummary =
      currentDiff && currentDiff.files.length > 0
        ? currentDiff.files
            .slice(0, 15)
            .map((f) => `- ${f.path} (+${f.additions}/-${f.deletions})`)
            .join("\n")
        : tr("（无未提交 Diff）", "(no uncommitted diff)");
    const tail = verifyRes.output_tail.slice(-3000);
    const prompt = tr(
      `@${handle} 本地验证命令 \`${verifyRes.command}\` 执行失败（exit=${verifyRes.exit_code}${verifyRes.timed_out ? "，超时" : ""}${roundIdx > 1 ? `，第 ${roundIdx} 轮 Auto-Fix` : ""}）。请根据以下报错定位根因并直接修复，修完后说明改动点：\n\n当前变更文件：\n${filesSummary}\n\n报错输出尾部：\n\`\`\`\n${tail}\n\`\`\``,
      `@${handle} Local verification \`${verifyRes.command}\` failed (exit=${verifyRes.exit_code}${verifyRes.timed_out ? ", timed out" : ""}${roundIdx > 1 ? `, Auto-Fix round ${roundIdx}` : ""}). Please diagnose the root cause, fix it directly, and summarize your changes:\n\nChanged files:\n${filesSummary}\n\nOutput tail:\n\`\`\`\n${tail}\n\`\`\``,
    );
    const shouldAwait = autoReverifyRef.current;
    if (shouldAwait) {
      setAutoRoundsUsed(roundIdx);
      setAwaitingAgentFinish(true);
    }
    try {
      await onDispatchPrompt(prompt);
    } catch {
      if (shouldAwait) {
        setAwaitingAgentFinish(false);
      }
    }
  }

  // Auto-Reverify loop: trigger when agent transitions from working -> idle
  useEffect(() => {
    const wasWorking = prevWorkingRef.current;
    prevWorkingRef.current = roomWorking;
    if (!awaitingAgentFinish || !autoReverify) return;
    if (wasWorking && !roomWorking && !running) {
      setAwaitingAgentFinish(false);
      void (async () => {
        const res = await runCheck(true);
        if (!res || res.passed || res.cancelled || !autoReverifyRef.current) return;
        if (autoRoundsUsed < autoFixMaxRounds) {
          await dispatchAutoFix(res, autoRoundsUsed + 1);
        } else {
          logUiWarn(
            tr(
              `自动复检已达上限 (${autoFixMaxRounds} 轮) 仍未通过，已暂停交还人工确认`,
              `Auto-reverify reached cap (${autoFixMaxRounds} rounds) and paused for human review`,
            ),
            { source: "Git" },
          );
          setAutoRoundsUsed(0);
        }
      })();
    }
  }, [roomWorking, awaitingAgentFinish, autoReverify, autoRoundsUsed, autoFixMaxRounds, running]);

  async function handleSendBatchComments() {
    if (draftComments.length === 0) return;
    const handle = targetHandle || agents[0]?.handle;
    if (!handle) return;
    const body = draftComments
      .map((c, idx) => `${idx + 1}. \`${c.file}:${c.line}\` — ${c.note}`)
      .join("\n");
    const prompt = tr(
      `@${handle} 请根据以下 ${draftComments.length} 条代码审查意见逐项修改：\n\n${body}`,
      `@${handle} Please address these ${draftComments.length} code review comments:\n\n${body}`,
    );
    await onDispatchPrompt(prompt);
    onClearDraftComments();
  }

  async function handleCrossReviewDiff() {
    if (!currentDiff || currentDiff.files.length === 0) return;
    const handle = targetHandle || agents[0]?.handle;
    if (!handle) return;
    const filesList = currentDiff.files
      .slice(0, 20)
      .map((f) => `- ${f.path} (+${f.additions}/-${f.deletions})`)
      .join("\n");
    const diffSnippet = currentDiff.unified_diff.slice(0, 4500);
    const prompt = tr(
      `@${handle} 请独立审查当前代码变更（重点关注并发边界、业务逻辑 Bug 与安全漏洞，不要客套）：\n\n变更文件 (${currentDiff.files.length})：\n${filesList}\n\nDiff 片段：\n\`\`\`diff\n${diffSnippet}\n\`\`\``,
      `@${handle} Please independently review these code changes (focus on bugs, edge cases, and security issues):\n\nChanged files (${currentDiff.files.length}):\n${filesList}\n\nDiff excerpt:\n\`\`\`diff\n${diffSnippet}\n\`\`\``,
    );
    await onDispatchPrompt(prompt);
  }

  return (
    <div className="space-y-2">
      {/* Compact Local Verification & Auto-Fix Strip */}
      <div className="p-2.5 rounded-xl border border-[var(--border)] bg-[var(--card)] space-y-2 text-xs">
        <div className="flex items-center justify-between gap-1.5">
          {editingCmd ? (
            <form
              className="flex-1 flex items-center gap-1"
              onSubmit={async (e) => {
                e.preventDefault();
                setEditingCmd(false);
                await api.updateRoomVerifyCommand(room.id, command.trim()).catch(() => {});
                onRefreshRoom();
              }}
            >
              <input
                value={command}
                onChange={(e) => setCommand(e.target.value)}
                placeholder={tr("输入验证命令，如 cargo test / npm run build", "e.g. cargo test / npm run build")}
                autoFocus
                className="flex-1 min-w-0 px-2 py-1 rounded border border-[var(--primary)] bg-[var(--bg)] font-mono text-[11px] focus:outline-none"
              />
              <button
                type="submit"
                className="px-2 py-1 rounded bg-[var(--primary)] text-white text-[11px] font-medium shrink-0"
              >
                {tr("保存", "Save")}
              </button>
            </form>
          ) : (
            <>
              <div className="flex items-center gap-1.5 min-w-0 flex-1">
                {running ? (
                  <button
                    type="button"
                    onClick={() => void api.cancelVerifyCommand(room.id)}
                    className="inline-flex items-center gap-1 px-2 py-1 rounded-md bg-[#ef4444]/15 border border-[#ef4444]/40 text-[#ef4444] font-medium shrink-0 hover:bg-[#ef4444]/20"
                  >
                    <Square className="w-3 h-3" />
                    <span>{tr("停止", "Stop")}</span>
                  </button>
                ) : (
                  <button
                    type="button"
                    disabled={!command.trim()}
                    onClick={() => void runCheck(false)}
                    title={tr("在当前工作区运行验证命令", "Run verification command")}
                    className="inline-flex items-center gap-1 px-2 py-1 rounded-md bg-[var(--bg)] border border-[var(--border)] hover:border-[var(--primary)] text-[var(--fg)] font-medium shrink-0 disabled:opacity-45"
                  >
                    <Play className="w-3 h-3 text-[var(--primary)]" />
                    <span>{tr("验证", "Verify")}</span>
                  </button>
                )}
                <span
                  title={command || tr("点击右侧编辑验证命令", "Click edit to set verify command")}
                  onClick={() => setEditingCmd(true)}
                  className="truncate font-mono text-[11px] text-[var(--muted)] cursor-pointer hover:text-[var(--fg)]"
                >
                  {command || tr("设置测试 / 构建命令...", "Set test / build command...")}
                </span>
              </div>
              <button
                type="button"
                onClick={() => setEditingCmd(true)}
                title={tr("编辑验证命令", "Edit verification command")}
                className="p-1 rounded text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)] shrink-0"
              >
                <Edit3 className="w-3 h-3" />
              </button>
            </>
          )}
        </div>

        {/* Result & Auto-Fix Action Row */}
        {result && (
          <div className="space-y-1.5 pt-1 border-t border-[var(--border)]/60">
            <div className="flex items-center justify-between gap-2">
              <button
                type="button"
                onClick={() => setOutputOpen((v) => !v)}
                className={`inline-flex items-center gap-1 font-medium text-[11px] ${
                  result.passed
                    ? "text-[#22c55e]"
                    : result.cancelled
                      ? "text-[var(--muted)]"
                      : "text-[#ef4444]"
                }`}
              >
                {result.passed ? (
                  <CheckCircle2 className="w-3.5 h-3.5 shrink-0" />
                ) : (
                  <XCircle className="w-3.5 h-3.5 shrink-0" />
                )}
                <span>
                  {result.passed
                    ? tr("验证通过", "Passed")
                    : result.cancelled
                      ? tr("已中止", "Cancelled")
                      : result.timed_out
                        ? tr("验证超时", "Timed Out")
                        : tr(`失败 (exit ${result.exit_code})`, `Failed (exit ${result.exit_code})`)}
                </span>
                <span className="text-[var(--muted)] font-normal tabular-nums">
                  {(result.duration_ms / 1000).toFixed(1)}s
                </span>
                {result.output_tail &&
                  (outputOpen ? (
                    <ChevronDown className="w-3 h-3 text-[var(--muted)]" />
                  ) : (
                    <ChevronRight className="w-3 h-3 text-[var(--muted)]" />
                  ))}
              </button>

              {!result.passed && !result.cancelled && agents.length > 0 && (
                <div className="flex items-center gap-1 shrink-0">
                  <select
                    value={targetHandle}
                    onChange={(e) => setTargetHandle(e.target.value)}
                    className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[11px] text-[var(--fg)] max-w-[96px]"
                  >
                    {agents.map((a) => (
                      <option key={a.id} value={a.handle}>
                        @{a.handle}
                      </option>
                    ))}
                  </select>
                  <button
                    type="button"
                    onClick={() => void dispatchAutoFix(result, 1)}
                    className="inline-flex items-center gap-1 px-2 py-0.5 rounded bg-[var(--primary)] text-white text-[11px] font-medium hover:opacity-90"
                  >
                    <Wrench className="w-3 h-3" />
                    <span>Auto-Fix</span>
                  </button>
                </div>
              )}
            </div>

            {!result.passed && !result.cancelled && agents.length > 0 && (
              <label className="flex items-center justify-between gap-2 text-[11px] text-[var(--muted)] cursor-pointer select-none">
                <span className="inline-flex items-center gap-1.5">
                  <input
                    type="checkbox"
                    checked={autoReverify}
                    onChange={(e) => setAutoReverify(e.target.checked)}
                    className="accent-[var(--primary)]"
                  />
                  <span>
                    {tr(
                      `修完自动复检（最多 ${autoFixMaxRounds} 轮）`,
                      `Auto-reverify after fix (up to ${autoFixMaxRounds} rounds)`,
                    )}
                  </span>
                </span>
                {awaitingAgentFinish && (
                  <span className="inline-flex items-center gap-1 text-[var(--primary)] font-medium">
                    <RotateCw className="w-3 h-3 animate-spin" />
                    {tr(`等待复检 (${autoRoundsUsed}/${autoFixMaxRounds})`, `Pending (${autoRoundsUsed}/${autoFixMaxRounds})`)}
                  </span>
                )}
              </label>
            )}

            {outputOpen && result.output_tail && (
              <pre className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] font-mono text-[10px] leading-relaxed text-[var(--muted)] max-h-40 overflow-auto scroll-thin whitespace-pre-wrap break-all select-text">
                {result.output_tail}
              </pre>
            )}
          </div>
        )}

        {/* Quick Cross-Agent Diff Review Row */}
        {currentDiff && currentDiff.files.length > 0 && agents.length > 0 && (
          <div className="pt-1.5 border-t border-[var(--border)]/60 flex items-center justify-between gap-2">
            <span className="text-[11px] text-[var(--muted)] truncate">
              {tr("交叉审查本次改动", "Cross-review changes")}
            </span>
            <div className="flex items-center gap-1 shrink-0">
              <select
                value={targetHandle}
                onChange={(e) => setTargetHandle(e.target.value)}
                className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[11px] text-[var(--fg)] max-w-[96px]"
              >
                {agents.map((a) => (
                  <option key={a.id} value={a.handle}>
                    @{a.handle}
                  </option>
                ))}
              </select>
              <button
                type="button"
                onClick={() => void handleCrossReviewDiff()}
                className="inline-flex items-center gap-1 px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[var(--fg)] text-[11px] font-medium transition"
              >
                <Eye className="w-3 h-3 text-[var(--primary)]" />
                <span>{tr("发起审查", "Review")}</span>
              </button>
            </div>
          </div>
        )}
      </div>

      {/* Batch Review Comments Draft Box */}
      {draftComments.length > 0 && (
        <div className="p-2.5 rounded-xl border border-[var(--primary)]/45 bg-[var(--primary)]/[0.06] space-y-2 text-xs">
          <div className="flex items-center justify-between gap-2">
            <span className="font-semibold text-[var(--primary)]">
              {tr(`待回抛审查意见 (${draftComments.length})`, `Review Drafts (${draftComments.length})`)}
            </span>
            <button
              type="button"
              onClick={onClearDraftComments}
              className="text-[11px] text-[var(--muted)] hover:text-[#ef4444]"
            >
              {tr("清空", "Clear")}
            </button>
          </div>
          <div className="space-y-1 max-h-28 overflow-y-auto scroll-thin">
            {draftComments.map((c) => (
              <div
                key={c.id}
                className="px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--card)] flex items-start justify-between gap-1.5"
              >
                <div className="min-w-0">
                  <div className="font-mono text-[10px] text-[var(--primary)] truncate">
                    {c.file}:{c.line}
                  </div>
                  <div className="text-[11px] text-[var(--fg)] break-words">{c.note}</div>
                </div>
                <button
                  type="button"
                  onClick={() => onRemoveDraftComment(c.id)}
                  className="p-0.5 text-[var(--muted)] hover:text-[#ef4444] shrink-0"
                >
                  <Trash2 className="w-3 h-3" />
                </button>
              </div>
            ))}
          </div>
          <div className="flex items-center justify-between gap-1.5 pt-0.5">
            <select
              value={targetHandle}
              onChange={(e) => setTargetHandle(e.target.value)}
              className="px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-[11px] text-[var(--fg)] flex-1 min-w-0"
            >
              {agents.map((a) => (
                <option key={a.id} value={a.handle}>
                  → @{a.handle}
                </option>
              ))}
            </select>
            <button
              type="button"
              disabled={agents.length === 0}
              onClick={() => void handleSendBatchComments()}
              className="inline-flex items-center gap-1 px-2.5 py-1 rounded bg-[var(--primary)] text-white text-[11px] font-medium hover:opacity-90 disabled:opacity-45 shrink-0"
            >
              <Send className="w-3 h-3" />
              <span>{tr("打包回抛修复", "Send All")}</span>
            </button>
          </div>
        </div>
      )}
    </div>
  );
}
