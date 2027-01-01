import React, { useEffect, useId, useMemo, useState } from "react";
import {
  AlertTriangle,
  ArrowRight,
  BookMarked,
  Check,
  ChevronDown,
  Copy,
  CornerUpLeft,
  GitCompare,
  Image as ImageIcon,
  Pin,
  RefreshCw,
  RotateCcw,
  Settings,
  SlidersHorizontal,
  Trash2,
  Undo2,
} from "lucide-react";
import { openPath } from "@tauri-apps/plugin-opener";
import { api } from "../api";
import { useI18n } from "../i18n";
import type { DecisionOption, DispatchPlan, Message, WorktreeDiff } from "../types";

function initials(handle: string): string {
  const clean = handle.replace(/^hermes-/, "");
  return clean.slice(0, 2).toUpperCase();
}

function formatMsgTime(ts: number): string {
  if (!ts) return "";
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  return `${hh}:${mm}`;
}

function AttachedImagePreview({ path }: { path: string }) {
  const { tr } = useI18n();
  const [src, setSrc] = useState<string | null>(null);
  useEffect(() => {
    let cancelled = false;
    api
      .readImageDataUrl(path)
      .then((url) => !cancelled && setSrc(url))
      .catch(() => !cancelled && setSrc(null));
    return () => {
      cancelled = true;
    };
  }, [path]);

  const fileName = path.split(/[\\/]/).pop() ?? path;
  if (src) {
    return (
      <button
        type="button"
        onClick={() => openPath(path).catch(() => {})}
        title={tr(`点击查看大图: ${fileName}`, `Open full image: ${fileName}`)}
        className="mt-1.5 block rounded-lg overflow-hidden border border-white/25 hover:opacity-95 transition text-left"
      >
        <img
          src={src}
          alt={fileName}
          className="max-h-44 max-w-full object-contain bg-black/15"
        />
      </button>
    );
  }
  return (
    <button
      type="button"
      onClick={() => openPath(path).catch(() => {})}
      title={path}
      className="mt-1.5 inline-flex items-center gap-1 px-2 py-0.5 rounded bg-black/15 text-[11px] opacity-90 hover:opacity-100"
    >
      <ImageIcon className="w-3 h-3 shrink-0" />
      <span className="truncate max-w-[240px]">{fileName}</span>
    </button>
  );
}

/** Lightweight inline formatter: **bold** and `inline code`. */
function renderInline(text: string): React.ReactNode {
  const parts = text.split(/(`[^`]+`|\*\*[^*]+\*\*)/g);
  return parts.map((part, i) => {
    if (part.startsWith("`") && part.endsWith("`") && part.length > 2) {
      return (
        <code
          key={i}
          className="px-1 py-0.5 mx-0.5 rounded bg-[var(--bg)] border border-[var(--border)]/70 font-mono text-[11px]"
        >
          {part.slice(1, -1)}
        </code>
      );
    }
    if (part.startsWith("**") && part.endsWith("**") && part.length > 4) {
      return (
        <strong key={i} className="font-semibold text-[var(--fg)]">
          {renderInline(part.slice(2, -2))}
        </strong>
      );
    }
    return <React.Fragment key={i}>{part}</React.Fragment>;
  });
}

function CodeBlock({ lang, code }: { lang: string; code: string }) {
  const { tr } = useI18n();
  const [copied, setCopied] = useState(false);
  return (
    <div className="my-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] overflow-hidden">
      <div className="px-2.5 py-1 border-b border-[var(--border)]/60 flex items-center justify-between text-[10px] text-[var(--muted)]">
        <span className="font-mono">{lang || "code"}</span>
        <button
          onClick={() => {
            navigator.clipboard
              .writeText(code)
              .then(() => {
                setCopied(true);
                setTimeout(() => setCopied(false), 1800);
              })
              .catch(() => {});
          }}
          className="inline-flex items-center gap-1 hover:text-[var(--fg)] transition"
        >
          {copied ? <Check className="w-3 h-3 text-[#22c55e]" /> : <Copy className="w-3 h-3" />}
          <span>{copied ? tr("已复制", "Copied") : tr("复制", "Copy")}</span>
        </button>
      </div>
      <pre className="p-2.5 overflow-x-auto font-mono text-[11px] leading-relaxed text-[var(--fg)]/90">
        {code}
      </pre>
    </div>
  );
}

let mermaidInitPromise: Promise<typeof import("mermaid")> | null = null;

function loadMermaid() {
  if (!mermaidInitPromise) {
    mermaidInitPromise = import("mermaid").then((mod) => {
      mod.default.initialize({
        startOnLoad: false,
        securityLevel: "strict",
        theme: "neutral",
      });
      return mod;
    });
  }
  return mermaidInitPromise;
}

function MermaidBlock({ code }: { code: string }) {
  const { tr } = useI18n();
  const uid = useId().replace(/:/g, "");
  const [svg, setSvg] = useState<string | null>(null);
  const [err, setErr] = useState<string | null>(null);
  const [showSource, setShowSource] = useState(false);

  useEffect(() => {
    let cancelled = false;
    setErr(null);
    loadMermaid()
      .then((mod) => mod.default.render(`mmd_${uid}_${Date.now()}`, code))
      .then(({ svg: rendered }) => {
        if (!cancelled) setSvg(rendered);
      })
      .catch((e) => {
        if (!cancelled) {
          setSvg(null);
          setErr(e instanceof Error ? e.message : String(e));
        }
      });
    return () => {
      cancelled = true;
    };
  }, [code, uid]);

  return (
    <div className="my-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] overflow-hidden">
      <div className="px-2.5 py-1 border-b border-[var(--border)]/60 flex items-center justify-between text-[10px] text-[var(--muted)]">
        <span className="font-mono">mermaid</span>
        <button
          type="button"
          onClick={() => setShowSource((v) => !v)}
          className="hover:text-[var(--fg)] transition"
        >
          {showSource ? tr("查看图表", "Diagram") : tr("查看源码", "Source")}
        </button>
      </div>
      {showSource || err || !svg ? (
        <div className="p-2.5 space-y-1.5">
          {err && (
            <div className="text-[10px] text-[#eab308]">
              {tr("Mermaid 渲染回退源码：", "Mermaid fallback: ")}
              {err.slice(0, 120)}
            </div>
          )}
          <pre className="overflow-x-auto font-mono text-[11px] leading-relaxed text-[var(--fg)]/90">
            {code}
          </pre>
        </div>
      ) : (
        <div
          className="p-3 overflow-x-auto flex justify-center bg-white/85 dark:bg-white/90"
          dangerouslySetInnerHTML={{ __html: svg }}
        />
      )}
    </div>
  );
}

function splitTableRow(line: string): string[] {
  const trimmed = line.trim().replace(/^\|/, "").replace(/\|$/, "");
  return trimmed.split("|").map((cell) => cell.trim());
}

function isTableSeparator(line: string): boolean {
  const t = line.trim();
  if (!t.includes("|")) return false;
  const cells = splitTableRow(t);
  return cells.length >= 2 && cells.every((c) => /^:?-{2,}:?$/.test(c));
}

function renderTextSegment(seg: string, segIdx: number): React.ReactNode {
  const lines = seg.split("\n");
  const blocks: React.ReactNode[] = [];
  let i = 0;

  while (i < lines.length) {
    const line = lines[i];
    // Detect GFM Markdown table: header row + separator row
    if (
      line.includes("|") &&
      i + 1 < lines.length &&
      isTableSeparator(lines[i + 1])
    ) {
      const headers = splitTableRow(line);
      const rows: string[][] = [];
      i += 2;
      while (i < lines.length && lines[i].trim().includes("|")) {
        rows.push(splitTableRow(lines[i]));
        i += 1;
      }
      blocks.push(
        <div
          key={`${segIdx}-tbl-${i}`}
          className="my-1.5 overflow-x-auto rounded-lg border border-[var(--border)] bg-[var(--bg)]"
        >
          <table className="w-full text-left border-collapse text-[11px]">
            <thead>
              <tr className="border-b border-[var(--border)] bg-[var(--card)]">
                {headers.map((h, hi) => (
                  <th key={hi} className="px-2.5 py-1.5 font-semibold text-[var(--fg)] whitespace-nowrap">
                    {renderInline(h)}
                  </th>
                ))}
              </tr>
            </thead>
            <tbody className="divide-y divide-[var(--border)]/50">
              {rows.map((r, ri) => (
                <tr key={ri} className={ri % 2 === 1 ? "bg-[var(--card)]/40" : ""}>
                  {headers.map((_, ci) => (
                    <td key={ci} className="px-2.5 py-1.5 align-top break-words">
                      {renderInline(r[ci] ?? "")}
                    </td>
                  ))}
                </tr>
              ))}
            </tbody>
          </table>
        </div>,
      );
      continue;
    }

    if (!line.trim()) {
      blocks.push(<div key={`${segIdx}-sp-${i}`} className="h-1" />);
      i += 1;
      continue;
    }

    const hMatch = line.match(/^(#{1,3})\s+(.*)$/);
    if (hMatch) {
      blocks.push(
        <div key={`${segIdx}-h-${i}`} className="font-semibold text-[var(--fg)] pt-0.5">
          {renderInline(hMatch[2])}
        </div>,
      );
      i += 1;
      continue;
    }

    const listMatch = line.match(/^\s*([-*•]|\d+\.)\s+(.*)$/);
    if (listMatch) {
      blocks.push(
        <div key={`${segIdx}-li-${i}`} className="flex gap-1.5 pl-1">
          <span className="text-[var(--muted)] shrink-0">{listMatch[1]}</span>
          <span className="min-w-0 break-words">{renderInline(listMatch[2])}</span>
        </div>,
      );
      i += 1;
      continue;
    }

    blocks.push(
      <p key={`${segIdx}-p-${i}`} className="break-words whitespace-pre-wrap">
        {renderInline(line)}
      </p>,
    );
    i += 1;
  }

  return (
    <div key={segIdx} className="space-y-1">
      {blocks}
    </div>
  );
}

/** Fast Markdown renderer (fenced code blocks, Mermaid diagrams, GFM tables, headings, lists, inline bold/code). */
export function MarkdownBody({ text }: { text: string }) {
  const segments = text.split(/(```[\s\S]*?```)/g);
  return (
    <div className="space-y-1.5 text-[var(--fg)]/90 leading-relaxed">
      {segments.map((seg, idx) => {
        if (seg.startsWith("```") && seg.endsWith("```")) {
          const inner = seg.slice(3, -3);
          const firstNl = inner.indexOf("\n");
          const lang = firstNl >= 0 ? inner.slice(0, firstNl).trim() : "";
          const code = (firstNl >= 0 ? inner.slice(firstNl + 1) : inner).replace(/\n$/, "");
          if (lang.toLowerCase() === "mermaid") {
            return <MermaidBlock key={idx} code={code} />;
          }
          return <CodeBlock key={idx} lang={lang} code={code} />;
        }
        return renderTextSegment(seg, idx);
      })}
    </div>
  );
}

interface MessageItemProps {
  message: Message;
  roomId: string;
  quotedMessage?: Message | null;
  onApprovePlan: (roomId: string, msgId: string) => void | Promise<void>;
  onResolveDecision: (roomId: string, msgId: string, choiceId: string) => void | Promise<void>;
  onCopyWakeup: (handle?: string) => void;
  onQuote: (message: Message) => void;
  onJumpToMessage: (msgId: string) => void;
  onSaveArtifact?: (message: Message) => void;
  /** When set, used as the live compact summary for the latest compact divider capsule. */
  activeCompactSummary?: string;
  onUpdateCompactSummary?: (roomId: string, msgId: string, summary: string) => void | Promise<void>;
  onRecallMessage?: (roomId: string, msgId: string) => void | Promise<void>;
  onReeditRecalled?: (text: string, images: string[], replyToId: string | null) => void;
  onDeleteMessage?: (roomId: string, msgId: string) => void | Promise<void>;
  onRollbackTurn?: (
    roomId: string,
    checkpointKey: string,
    beforeRef: string,
    agentHandle: string,
  ) => void | Promise<void>;
  onOpenModelPicker?: (agentHandle: string, fromErrorCard?: boolean) => void;
  /** Other runnable agent handles in this room for 1-click failure transfer. */
  transferPeerHandles?: string[];
  /** Whether the agent for this message currently has an active parked failed turn. */
  hasActivePendingTurn?: boolean;
  onRetryPendingTurn?: (roomId: string, agentHandle: string) => void | Promise<void>;
  onContinuePendingTurn?: (
    roomId: string,
    agentHandle: string,
    progressHint: string,
    completedSteps: number,
  ) => void | Promise<void>;
  onTransferPendingTurn?: (
    roomId: string,
    fromHandle: string,
    toHandle: string,
  ) => void | Promise<void>;
  onPromoteFallbackModel?: (agentHandle: string, modelId: string) => void | Promise<void>;
  onOpenCollabSettings?: () => void;
  onPinIronRule?: (roomId: string, ruleText: string) => void | Promise<void>;
}

export const MessageItem = React.memo(function MessageItem({
  message: m,
  roomId,
  quotedMessage,
  onApprovePlan,
  onResolveDecision,
  onCopyWakeup,
  onQuote,
  onJumpToMessage,
  onSaveArtifact,
  activeCompactSummary,
  onUpdateCompactSummary,
  onRecallMessage,
  onReeditRecalled,
  onDeleteMessage,
  onRollbackTurn,
  onOpenModelPicker,
  transferPeerHandles = [],
  hasActivePendingTurn = false,
  onRetryPendingTurn,
  onContinuePendingTurn,
  onTransferPendingTurn,
  onPromoteFallbackModel,
  onOpenCollabSettings,
  onPinIronRule,
}: MessageItemProps) {
  const { tr } = useI18n();
  // Local expanded state so clicking "执行日志" re-renders ONLY this single card (< 0.5ms)
  const [traceOpen, setTraceOpen] = useState(false);
  const [compactOpen, setCompactOpen] = useState(false);
  const [compactDraft, setCompactDraft] = useState<string | null>(null);
  const [compactSaving, setCompactSaving] = useState(false);
  const [msgCopied, setMsgCopied] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [turnDiffOpen, setTurnDiffOpen] = useState(false);
  const [turnDiffLoading, setTurnDiffLoading] = useState(false);
  const [turnDiff, setTurnDiff] = useState<WorktreeDiff | null>(null);
  const [turnDiffErr, setTurnDiffErr] = useState<string | null>(null);
  const [pinRuleDraft, setPinRuleDraft] = useState<string | null>(null);
  const [dismissedProposals, setDismissedProposals] = useState<Record<string, boolean>>({});
  const [adoptedProposals, setAdoptedProposals] = useState<Record<string, boolean>>({});
  const [editingProposal, setEditingProposal] = useState<{ orig: string; draft: string } | null>(null);

  useEffect(() => {
    setSubmitting(false);
  }, [m.id, m.is_resolved]);

  useEffect(() => {
    setTurnDiffOpen(false);
    setTurnDiff(null);
    setTurnDiffErr(null);
  }, [m.id]);

  const turnOutcome =
    typeof m.detail?.turn_outcome === "string" ? m.detail.turn_outcome : null;
  const isInvalidTurn =
    turnOutcome === "transient_error" ||
    turnOutcome === "model_invalid" ||
    turnOutcome === "account_error" ||
    turnOutcome === "timeout";
  const failedTargetHandle =
    typeof m.detail?.target_handle === "string" && m.detail.target_handle
      ? m.detail.target_handle
      : m.sender_handle !== "human" && m.sender_handle !== "system"
        ? m.sender_handle
        : null;
  const failedRoleLabel =
    typeof m.detail?.role_label === "string" ? m.detail.role_label : "";
  const fallbackUsed = useMemo(() => {
    const raw = m.detail?.fallback_used as
      | {
          from_model?: string | null;
          to_model?: string;
          primary_invalid?: boolean;
          promoted_primary?: boolean;
          target_handle?: string;
        }
      | undefined;
    if (!raw || typeof raw.to_model !== "string" || !raw.to_model) return null;
    return {
      fromModel: typeof raw.from_model === "string" ? raw.from_model : null,
      toModel: raw.to_model,
      primaryInvalid: raw.primary_invalid === true,
      promotedPrimary: raw.promoted_primary === true,
      targetHandle:
        typeof raw.target_handle === "string" && raw.target_handle
          ? raw.target_handle
          : m.sender_handle,
    };
  }, [m.detail, m.sender_handle]);

  const rateLimitTargetHandle = useMemo(() => {
    // Never false-positive on valid classified replies (fixes valid review discussing 429)!
    if (turnOutcome === "valid" || isInvalidTurn) return null;
    if (m.sender_handle === "human") return null;
    const text = m.summary_text || "";
    if (text.length > 900 || text.includes("```")) return null;
    const looksRateLimited =
      /\b429\b|rate[- ]?limit|too many requests|model busy|模型繁忙|请换模型|switch models|quota exceeded|overloaded/i.test(
        text,
      );
    if (!looksRateLimited) return null;
    if (m.sender_handle !== "system") {
      return m.sender_handle;
    }
    const matched = text.match(/@([a-z0-9_-]{1,32})/i);
    return matched ? matched[1] : null;
  }, [turnOutcome, isInvalidTurn, m.sender_handle, m.summary_text]);

  const turnCheckpoint = useMemo(() => {
    const raw = m.detail?.checkpoint as
      | { key?: string; before_ref?: string; after_ref?: string; changed_files?: number }
      | undefined;
    if (!raw || typeof raw.before_ref !== "string" || typeof raw.after_ref !== "string") {
      return null;
    }
    return {
      key: typeof raw.key === "string" && raw.key ? raw.key : "main",
      beforeRef: raw.before_ref,
      afterRef: raw.after_ref,
      changedFiles: typeof raw.changed_files === "number" ? raw.changed_files : 0,
    };
  }, [m.detail]);

  const imagePaths = useMemo(() => {
    const out: string[] = [];
    if (Array.isArray(m.detail?.image_paths)) {
      for (const p of m.detail.image_paths) {
        if (typeof p === "string" && p.trim() && !out.includes(p.trim())) {
          out.push(p.trim());
        }
      }
    }
    if (typeof m.detail?.image_path === "string" && m.detail.image_path.trim()) {
      const p = m.detail.image_path.trim();
      if (!out.includes(p)) out.push(p);
    }
    return out;
  }, [m.detail]);

  // R-24: WeChat-style recalled human message capsule with 1-click "Re-edit"
  if (m.detail?.recalled === true) {
    const recalledText =
      typeof m.detail?.recalled_text === "string" ? m.detail.recalled_text : "";
    const recalledImages = Array.isArray(m.detail?.recalled_images)
      ? m.detail.recalled_images.filter((x): x is string => typeof x === "string" && x.trim().length > 0)
      : [];
    const recalledReplyId =
      typeof m.detail?.recalled_reply_to_id === "string" ? m.detail.recalled_reply_to_id : null;
    return (
      <div className="group flex items-center justify-center gap-2 py-1 text-[11px] text-[var(--muted)]">
        <span>{tr("你撤回了一条消息", "You recalled a message")}</span>
        {onReeditRecalled && (recalledText || recalledImages.length > 0) && (
          <button
            type="button"
            onClick={() => onReeditRecalled(recalledText, recalledImages, recalledReplyId)}
            className="text-[var(--primary)] hover:underline font-medium"
          >
            {tr("重新编辑", "Re-edit")}
          </button>
        )}
        {onDeleteMessage && (
          <button
            type="button"
            onClick={() => onDeleteMessage(roomId, m.id)}
            title={tr("删除此撤回记录", "Delete recalled notice")}
            className="opacity-0 pointer-events-none group-hover:opacity-100 group-hover:pointer-events-auto transition-opacity p-0.5 rounded hover:text-[#ef4444]"
          >
            <Trash2 className="w-3 h-3" />
          </button>
        )}
      </div>
    );
  }

  // `/compact` divider capsule: expandable, editable structured archive summary
  if (m.msg_type === "status_capsule" && m.detail?.kind === "compact_divider") {
    const detailSummary =
      typeof m.detail?.summary === "string" ? (m.detail.summary as string) : "";
    const displaySummary =
      activeCompactSummary !== undefined ? activeCompactSummary : detailSummary;
    const modeLabel =
      m.detail?.mode === "llm"
        ? tr("模型摘要", "Model summary")
        : tr("规则降级摘要", "Rule fallback");
    const hasOnlineMcp = m.detail?.has_online_mcp === true;
    const draft = compactDraft ?? displaySummary;
    return (
      <div className="rounded-xl border border-[var(--border)] bg-[var(--card)]/60 px-3 py-2 text-xs space-y-1.5">
        <div className="flex items-center justify-between gap-2">
          <button
            type="button"
            onClick={() => setCompactOpen((v) => !v)}
            className="inline-flex items-center gap-1.5 min-w-0 text-[var(--muted)] hover:text-[var(--fg)] text-left"
          >
            <span className="text-[var(--primary)] shrink-0">▬</span>
            <span className="font-medium truncate">{m.summary_text}</span>
            <span className="text-[10px] opacity-70 shrink-0">· {modeLabel}</span>
            <ChevronDown
              className={`w-3 h-3 shrink-0 transition-transform ${compactOpen ? "rotate-180" : ""}`}
            />
          </button>
          <button
            type="button"
            onClick={() => setCompactOpen((v) => !v)}
            className="text-[10px] text-[var(--primary)] hover:underline shrink-0"
          >
            {compactOpen
              ? tr("收起", "Collapse")
              : onUpdateCompactSummary
                ? tr("展开 / 编辑摘要", "Expand / Edit")
                : tr("查看历史摘要", "View archived summary")}
          </button>
        </div>
        {hasOnlineMcp && (
          <div className="text-[10px] text-[#eab308] leading-relaxed">
            {tr(
              "有在线 MCP / 外部 IDE 成员：Agora 无法远程清空其 IDE 内对话上下文，请在对应 IDE 中手动新开对话或压缩以同步。",
              "Online MCP / external IDE members cannot be remotely reset; please start a new chat or compact manually inside that IDE.",
            )}
          </div>
        )}
        {compactOpen && (
          <div className="space-y-1.5 pt-1.5 border-t border-[var(--border)]/60">
            {onUpdateCompactSummary ? (
              <>
                <textarea
                  value={draft}
                  onChange={(e) => setCompactDraft(e.target.value)}
                  rows={8}
                  className="w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[11px] font-mono leading-relaxed resize-y focus:outline-none focus:border-[var(--primary)]"
                />
                <div className="flex justify-end gap-1.5">
                  <button
                    type="button"
                    disabled={compactSaving || draft === displaySummary}
                    onClick={async () => {
                      setCompactSaving(true);
                      try {
                        await onUpdateCompactSummary(roomId, m.id, draft);
                        setCompactDraft(null);
                      } finally {
                        setCompactSaving(false);
                      }
                    }}
                    className="px-2.5 py-1 rounded-md bg-[var(--primary)] text-white font-medium disabled:opacity-50"
                  >
                    {compactSaving ? tr("保存中...", "Saving...") : tr("保存摘要", "Save")}
                  </button>
                </div>
              </>
            ) : (
              <pre className="whitespace-pre-wrap text-[11px] font-mono text-[var(--fg)]">
                {displaySummary}
              </pre>
            )}
          </div>
        )}
      </div>
    );
  }

  if (m.sender_handle === "human") {
    return (
      <div className="group flex justify-end items-start gap-1.5">
        <div className="flex items-center gap-1 mt-1.5 shrink-0 opacity-0 pointer-events-none group-hover:opacity-100 group-hover:pointer-events-auto transition-opacity duration-100">
          <span className="text-[10px] text-[var(--muted)] tabular-nums">
            {formatMsgTime(m.created_at)}
          </span>
          <button
            onClick={() => onQuote(m)}
            title={tr("引用此消息", "Quote message")}
            className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)] hover:border-[var(--primary)]"
          >
            <CornerUpLeft className="w-3 h-3" /> {tr("引用", "Quote")}
          </button>
          {onRecallMessage && (
            <button
              onClick={() => onRecallMessage(roomId, m.id)}
              title={tr("撤回此消息（撤回后可重新编辑）", "Recall message (can re-edit afterwards)")}
              className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)] hover:border-[var(--primary)]"
            >
              <Undo2 className="w-3 h-3" /> {tr("撤回", "Recall")}
            </button>
          )}
          {onDeleteMessage && (
            <button
              onClick={() => onDeleteMessage(roomId, m.id)}
              title={tr("永久删除此消息", "Delete message")}
              className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] text-[10px] text-[var(--muted)] hover:text-[#ef4444] hover:border-[#ef4444]/60"
            >
              <Trash2 className="w-3 h-3" /> {tr("删除", "Delete")}
            </button>
          )}
        </div>
        <div className="max-w-[82%] space-y-1">
          {m.reply_to_id && (
            <button
              onClick={() => onJumpToMessage(m.reply_to_id!)}
              title={tr("点击跳回原消息", "Jump to original message")}
              className="w-full text-left px-2.5 py-1 rounded-lg border border-[var(--border)] bg-[var(--card)] text-[11px] text-[var(--muted)] hover:border-[var(--primary)] truncate flex items-center gap-1.5"
            >
              <CornerUpLeft className="w-3 h-3 text-[var(--primary)] shrink-0" />
              <span className="truncate">
                {quotedMessage
                  ? `@${quotedMessage.sender_handle}: ${quotedMessage.summary_text.replace(/\s+/g, " ").slice(0, 72)}`
                  : tr("引用历史消息（点击定位）", "Quoted message (click to jump)")}
              </span>
            </button>
          )}
          <div className="rounded-xl rounded-tr-sm px-3.5 py-2 bg-[var(--primary)] text-white text-xs leading-relaxed whitespace-pre-wrap break-words">
            {m.summary_text}
            {imagePaths.length > 0 && (
              <div className={imagePaths.length > 1 ? "grid grid-cols-2 gap-1.5 mt-1" : ""}>
                {imagePaths.map((p) => (
                  <AttachedImagePreview key={p} path={p} />
                ))}
              </div>
            )}
          </div>
        </div>
      </div>
    );
  }

  const trace = (m.detail?.trace as { tool: string; summary: string }[] | undefined) ?? [];

  if (m.msg_type === "dispatch_plan" && m.detail) {
    const plan = m.detail as unknown as DispatchPlan;
    return (
      <div id={`decision-${m.id}`} className="flex gap-2.5 items-start">
        <div className="w-6 h-6 rounded-md bg-[var(--primary)]/15 text-[var(--primary)] border border-[var(--primary)]/30 flex items-center justify-center text-[11px] font-semibold shrink-0 mt-0.5">
          {initials(m.sender_handle)}
        </div>
        <div className="flex-1 min-w-0 rounded-xl border border-[var(--primary)]/40 bg-[var(--card)] p-3 text-xs space-y-2.5">
          <div className="flex items-center justify-between">
            <span className="font-semibold">
              @{m.sender_handle} · {tr("派活计划", "Dispatch Plan")}
            </span>
            <span className="px-1.5 py-0.5 rounded bg-[var(--primary)]/15 text-[var(--primary)] font-medium">
              {m.is_resolved ? tr("已批准", "Approved") : tr("待批准", "Pending")}
            </span>
          </div>
          <MarkdownBody text={m.summary_text} />
          <div className="space-y-1.5">
            {(plan.tasks ?? []).map((t, i) => (
              <div
                key={i}
                className="p-2 rounded-lg border border-[var(--border)] bg-[var(--bg)] flex items-center justify-between gap-2"
              >
                <div className="min-w-0">
                  <span className="font-medium text-[var(--primary)]">@{t.target}</span>
                  <span className="mx-1.5 text-[var(--muted)]">·</span>
                  <span>{t.task}</span>
                </div>
                <span className="text-[var(--muted)] shrink-0">
                  {t.worktree ? "Worktree" : tr("只读", "Read-only")}
                </span>
              </div>
            ))}
          </div>
          {!m.is_resolved && (
            <div className="flex gap-2 pt-1">
              <button
                disabled={submitting}
                onClick={async () => {
                  if (submitting) return;
                  setSubmitting(true);
                  try {
                    await onApprovePlan(roomId, m.id);
                  } finally {
                    setSubmitting(false);
                  }
                }}
                className="px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90 disabled:opacity-50 transition"
              >
                {submitting ? tr("提交中...", "Submitting...") : tr("批准并并发执行", "Approve & Run")}
              </button>
            </div>
          )}
        </div>
      </div>
    );
  }

  if (m.msg_type === "decision_card" && m.detail) {
    const options = (m.detail.options as DecisionOption[] | undefined) ?? [];
    return (
      <div id={`decision-${m.id}`} className="flex gap-2.5 items-start">
        <div className="w-6 h-6 rounded-md bg-[#eab308]/15 text-[#eab308] border border-[#eab308]/30 flex items-center justify-center text-[11px] font-semibold shrink-0 mt-0.5">
          {initials(m.sender_handle)}
        </div>
        <div className="flex-1 min-w-0 rounded-xl border border-[#eab308]/50 bg-[var(--card)] p-3 text-xs space-y-2.5">
          <div className="flex items-center justify-between">
            <span className="font-semibold">@{m.sender_handle}</span>
            <span className="px-1.5 py-0.5 rounded bg-[#eab308]/15 text-[#eab308] font-medium">
              {m.is_resolved ? tr("已决策", "Resolved") : tr("需人工决策", "Needs Decision")}
            </span>
          </div>
          <MarkdownBody text={m.summary_text} />
          {!m.is_resolved && (
            <div className="flex flex-wrap gap-1.5">
              {options.map((opt) => (
                <button
                  key={opt.id}
                  disabled={submitting}
                  onClick={async () => {
                    if (submitting) return;
                    setSubmitting(true);
                    try {
                      await onResolveDecision(roomId, m.id, opt.id);
                    } finally {
                      setSubmitting(false);
                    }
                  }}
                  className={`px-2.5 py-1.5 rounded-md font-medium disabled:opacity-50 transition ${
                    opt.recommended
                      ? "bg-[var(--primary)] text-white hover:opacity-90"
                      : "border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30"
                  }`}
                >
                  {opt.label}
                </button>
              ))}
            </div>
          )}
        </div>
      </div>
    );
  }

  return (
    <div className="group flex gap-2.5 items-start">
      <div className="w-6 h-6 rounded-md bg-[var(--bg)] border border-[var(--border)] flex items-center justify-center text-[11px] font-semibold shrink-0 mt-0.5">
        {initials(m.sender_handle)}
      </div>
      <div className="flex-1 min-w-0 rounded-xl border border-[var(--border)] bg-[var(--card)] p-3 text-xs space-y-2">
        <div className="flex items-center justify-between gap-2 min-h-[22px]">
          <div className="inline-flex items-center gap-2 min-w-0">
            <span className="font-semibold">@{m.sender_handle}</span>
            {m.detail?.interrupted === true && (
              <span
                title={
                  typeof m.detail?.interrupt_reason === "string"
                    ? m.detail.interrupt_reason
                    : tr("任务已中断，已保留中断前产出的内容", "Task interrupted; partial output preserved")
                }
                className="px-1.5 py-0 rounded border border-[#eab308]/45 bg-[#eab308]/12 text-[#eab308] text-[10px] font-medium leading-[16px] shrink-0"
              >
                {tr("已中断", "Interrupted")}
              </span>
            )}
            {m.detail?.review_budget_refreshed === true && (
              <span
                title={tr("复检者确认有实质推进，已动态刷新本周期复检预算", "Reviewer refreshed review cycle budget on real progress")}
                className="px-1.5 py-0 rounded border border-[var(--primary)]/35 bg-[var(--primary)]/10 text-[var(--primary)] text-[10px] font-medium leading-[16px] shrink-0"
              >
                {tr("已刷新复检预算", "Budget Refreshed")}
              </span>
            )}
            <span className="text-[10px] text-[var(--muted)]/75 tabular-nums">
              {formatMsgTime(m.created_at)}
            </span>
          </div>
          <div className="flex items-center gap-1.5 shrink-0">
            {m.msg_type !== "status_capsule" && (
              <div className="inline-flex items-center gap-1.5 opacity-0 pointer-events-none group-hover:opacity-100 group-hover:pointer-events-auto transition-opacity duration-100">
                <button
                  onClick={() => {
                    navigator.clipboard
                      .writeText(m.summary_text)
                      .then(() => {
                        setMsgCopied(true);
                        setTimeout(() => setMsgCopied(false), 1600);
                      })
                      .catch(() => {});
                  }}
                  title={tr("复制整条消息", "Copy message")}
                  className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)] hover:border-[var(--primary)]"
                >
                  {msgCopied ? (
                    <Check className="w-3 h-3 text-[#22c55e]" />
                  ) : (
                    <Copy className="w-3 h-3" />
                  )}
                  <span>{msgCopied ? tr("已复制", "Copied") : tr("复制", "Copy")}</span>
                </button>
                <button
                  onClick={() => onQuote(m)}
                  title={tr(
                    "引用此消息并附带上下文交给其他成员",
                    "Quote message with context for another agent",
                  )}
                  className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)] hover:border-[var(--primary)]"
                >
                  <CornerUpLeft className="w-3 h-3" /> {tr("引用", "Quote")}
                </button>
                {onSaveArtifact && m.sender_handle !== "system" && (
                  <button
                    onClick={() => onSaveArtifact(m)}
                    title={tr("将此回复独立归档到房间产物库", "Archive reply as a room Artifact")}
                    className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10px] text-[var(--muted)] hover:text-[var(--primary)] hover:border-[var(--primary)]"
                  >
                    <BookMarked className="w-3 h-3" /> {tr("收为产物", "Artifact")}
                  </button>
                )}
                {onPinIronRule && m.sender_handle !== "system" && !isInvalidTurn && (
                  <button
                    type="button"
                    onClick={() => {
                      const firstLine =
                        m.summary_text
                          .split("\n")
                          .map((l) => l.trim().replace(/^[-*#\d.]+\s*/, ""))
                          .find((l) => l.length >= 6 && !l.startsWith("```")) ??
                        m.summary_text.trim().slice(0, 140);
                      setPinRuleDraft(firstLine.slice(0, 180));
                    }}
                    title={tr("提取关键结论钉入「房间铁律」（跨压缩长期保留）", "Pin key takeaway to Room Iron Rules")}
                    className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10px] text-[var(--muted)] hover:text-[var(--primary)] hover:border-[var(--primary)]"
                  >
                    <Pin className="w-3 h-3" /> {tr("钉入铁律", "Pin Rule")}
                  </button>
                )}
                {onDeleteMessage && (
                  <button
                    onClick={() => onDeleteMessage(roomId, m.id)}
                    title={tr("删除此消息", "Delete message")}
                    className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10px] text-[var(--muted)] hover:text-[#ef4444] hover:border-[#ef4444]/60"
                  >
                    <Trash2 className="w-3 h-3" />
                  </button>
                )}
              </div>
            )}
            {trace.length > 0 && (
              <button
                onClick={() => setTraceOpen((v) => !v)}
                className="px-1.5 py-0.5 rounded text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)] inline-flex items-center gap-1"
              >
                <span>
                  {tr(`执行日志 (${trace.length})`, `Tool Trace (${trace.length})`)}
                </span>
                <ChevronDown
                  className={`w-3 h-3 transition-transform ${traceOpen ? "rotate-180" : ""}`}
                />
              </button>
            )}
          </div>
        </div>
        {m.reply_to_id && (
          <button
            onClick={() => onJumpToMessage(m.reply_to_id!)}
            className="w-full text-left px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[11px] text-[var(--muted)] hover:border-[var(--primary)] truncate flex items-center gap-1.5"
          >
            <CornerUpLeft className="w-3 h-3 text-[var(--primary)] shrink-0" />
            <span className="truncate">
              {quotedMessage
                ? `@${quotedMessage.sender_handle}: ${quotedMessage.summary_text.replace(/\s+/g, " ").slice(0, 72)}`
                : tr("引用历史消息", "Quoted message")}
            </span>
          </button>
        )}
        <MarkdownBody text={m.summary_text} />
        {onSaveArtifact &&
          m.sender_handle !== "system" &&
          m.msg_type === "chat" &&
          (/```mermaid\b/i.test(m.summary_text) ||
            /^\s*\|.+\|\s*\n\s*\|[\s:|-]+\|/m.test(m.summary_text) ||
            (m.summary_text.length >= 650 && /^(#{1,3}\s|```)/m.test(m.summary_text))) && (
            <div className="pt-0.5 flex justify-end">
              <button
                type="button"
                onClick={() => onSaveArtifact(m)}
                className="inline-flex items-center gap-1 text-[10px] text-[var(--muted)] hover:text-[var(--primary)] transition"
              >
                <BookMarked className="w-3 h-3" />
                <span>{tr("收进房间产物库", "Save to Artifacts")}</span>
              </button>
            </div>
          )}
        {m.sender_handle === "system" &&
          (m.detail?.mcp_wakeup === true || m.summary_text.includes("未连接 MCP")) && (
          <div className="pt-1">
            <button
              onClick={() => {
                const targetHandle =
                  typeof m.detail?.target_handle === "string" && m.detail.target_handle
                    ? m.detail.target_handle
                    : m.summary_text.match(/@([a-zA-Z0-9_-]+)/)?.[1];
                onCopyWakeup(targetHandle);
              }}
              className="inline-flex items-center gap-1 px-2 py-1 rounded border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[11px] font-medium"
            >
              <Copy className="w-3 h-3" /> {tr("复制值班指令", "Copy Standby Prompt")}
            </button>
          </div>
        )}
        {turnCheckpoint && turnCheckpoint.changedFiles > 0 && (
          <div className="pt-1.5 border-t border-[var(--border)]/60 space-y-1.5">
            <div className="flex flex-wrap items-center justify-between gap-2 text-[11px]">
              <button
                type="button"
                onClick={async () => {
                  const next = !turnDiffOpen;
                  setTurnDiffOpen(next);
                  if (next && !turnDiff && !turnDiffLoading) {
                    setTurnDiffLoading(true);
                    setTurnDiffErr(null);
                    try {
                      const d = await api.diffBetweenCheckpoints(
                        roomId,
                        turnCheckpoint.beforeRef,
                        turnCheckpoint.afterRef,
                      );
                      setTurnDiff(d);
                    } catch (e) {
                      setTurnDiffErr(e instanceof Error ? e.message : String(e));
                    } finally {
                      setTurnDiffLoading(false);
                    }
                  }
                }}
                className="inline-flex items-center gap-1 text-[var(--muted)] hover:text-[var(--fg)] transition"
              >
                <GitCompare className="w-3.5 h-3.5 text-[var(--primary)]" />
                <span>
                  {tr(
                    `本轮改动 (${turnCheckpoint.changedFiles} 个文件)`,
                    `Turn changes (${turnCheckpoint.changedFiles} file${turnCheckpoint.changedFiles > 1 ? "s" : ""})`,
                  )}
                </span>
                <ChevronDown
                  className={`w-3 h-3 transition-transform ${turnDiffOpen ? "rotate-180" : ""}`}
                />
              </button>
              {onRollbackTurn && (
                <button
                  type="button"
                  onClick={() =>
                    onRollbackTurn(
                      roomId,
                      turnCheckpoint.key,
                      turnCheckpoint.beforeRef,
                      m.sender_handle,
                    )
                  }
                  title={tr(
                    "安全回滚到本轮执行前的 Git 快照（保留未追踪的环境文件）",
                    "Safely revert to the Git checkpoint before this turn",
                  )}
                  className="inline-flex items-center gap-1 px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10px] text-[var(--muted)] hover:text-[#ef4444] hover:border-[#ef4444]/60 transition"
                >
                  <RotateCcw className="w-3 h-3" />
                  <span>{tr("撤回本轮改动", "Revert Turn")}</span>
                </button>
              )}
            </div>
            {turnDiffOpen && (
              <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] overflow-hidden text-[11px]">
                {turnDiffLoading && (
                  <div className="p-2 text-[var(--muted)]">{tr("正在加载本轮 Diff...", "Loading turn diff...")}</div>
                )}
                {turnDiffErr && (
                  <div className="p-2 text-[#ef4444]">{turnDiffErr}</div>
                )}
                {turnDiff && (
                  <div className="divide-y divide-[var(--border)]/60">
                    {turnDiff.files.length > 0 && (
                      <div className="px-2.5 py-1.5 flex flex-wrap gap-1.5">
                        {turnDiff.files.map((f) => (
                          <span
                            key={f.path}
                            className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded bg-[var(--card)] border border-[var(--border)] font-mono text-[10px]"
                          >
                            <span className="text-[var(--fg)]/90">{f.path}</span>
                            {f.additions > 0 && (
                              <span className="text-[#22c55e]">+{f.additions}</span>
                            )}
                            {f.deletions > 0 && (
                              <span className="text-[#ef4444]">-{f.deletions}</span>
                            )}
                          </span>
                        ))}
                      </div>
                    )}
                    {turnDiff.unified_diff.trim().length > 0 && (
                      <pre className="p-2 max-h-60 overflow-auto scroll-thin font-mono text-[10px] leading-relaxed">
                        {turnDiff.unified_diff.split("\n").slice(0, 220).map((line, idx) => (
                          <div
                            key={idx}
                            className={
                              line.startsWith("+") && !line.startsWith("+++")
                                ? "text-[#22c55e] bg-[#22c55e]/8 px-1"
                                : line.startsWith("-") && !line.startsWith("---")
                                  ? "text-[#ef4444] bg-[#ef4444]/8 px-1"
                                  : line.startsWith("@@") || line.startsWith("diff --git")
                                    ? "text-[var(--primary)] font-semibold px-1"
                                    : "text-[var(--fg)]/80 px-1"
                            }
                          >
                            {line || " "}
                          </div>
                        ))}
                      </pre>
                    )}
                  </div>
                )}
              </div>
            )}
          </div>
        )}
        {pinRuleDraft !== null && onPinIronRule && (
          <div className="pt-1.5 mt-1 border-t border-[var(--border)]/60 flex items-center gap-1.5 text-[11px]">
            <Pin className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
            <input
              autoFocus
              value={pinRuleDraft}
              onChange={(e) => setPinRuleDraft(e.target.value)}
              onKeyDown={async (e) => {
                if (e.key === "Enter" && pinRuleDraft.trim()) {
                  e.preventDefault();
                  const val = pinRuleDraft.trim();
                  setPinRuleDraft(null);
                  await onPinIronRule(roomId, val);
                } else if (e.key === "Escape") {
                  setPinRuleDraft(null);
                }
              }}
              placeholder={tr("编辑要钉入的房间铁律...", "Edit iron rule to pin...")}
              className="flex-1 px-2 py-1 rounded border border-[var(--border)] bg-[var(--bg)] text-[11px] focus:outline-none focus:border-[var(--primary)]"
            />
            <button
              type="button"
              disabled={!pinRuleDraft.trim()}
              onClick={async () => {
                const val = pinRuleDraft.trim();
                if (!val) return;
                setPinRuleDraft(null);
                await onPinIronRule(roomId, val);
              }}
              className="px-2 py-1 rounded bg-[var(--primary)] text-white text-[10.5px] font-medium disabled:opacity-40"
            >
              {tr("钉入", "Pin")}
            </button>
            <button
              type="button"
              onClick={() => setPinRuleDraft(null)}
              className="px-1.5 py-1 rounded border border-[var(--border)] text-[10.5px] text-[var(--muted)] hover:text-[var(--fg)]"
            >
              {tr("取消", "Cancel")}
            </button>
          </div>
        )}
        {Array.isArray(m.detail?.proposed_rules) &&
          onPinIronRule &&
          (m.detail.proposed_rules as unknown[])
            .filter((r): r is string => typeof r === "string" && r.trim().length > 0)
            .filter((r) => !dismissedProposals[r])
            .map((rule) => {
              const isEditingThis = editingProposal?.orig === rule;
              return (
                <div
                  key={rule}
                  className="pt-1.5 mt-1 border-t border-[var(--primary)]/25 flex flex-wrap items-center justify-between gap-2 text-[11px] bg-[var(--primary)]/6 -mx-1 px-2 py-1.5 rounded-lg"
                >
                  {isEditingThis ? (
                    <div className="flex items-center gap-1.5 flex-1 min-w-0">
                      <Pin className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                      <input
                        autoFocus
                        value={editingProposal.draft}
                        onChange={(e) =>
                          setEditingProposal({ orig: rule, draft: e.target.value })
                        }
                        onKeyDown={async (e) => {
                          if (e.key === "Enter" && editingProposal.draft.trim()) {
                            e.preventDefault();
                            const val = editingProposal.draft.trim();
                            setEditingProposal(null);
                            await onPinIronRule(roomId, val);
                            setAdoptedProposals((prev) => ({ ...prev, [rule]: true }));
                          } else if (e.key === "Escape") {
                            setEditingProposal(null);
                          }
                        }}
                        className="flex-1 px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[11px] focus:outline-none focus:border-[var(--primary)]"
                      />
                      <button
                        type="button"
                        disabled={!editingProposal.draft.trim()}
                        onClick={async () => {
                          const val = editingProposal.draft.trim();
                          if (!val) return;
                          setEditingProposal(null);
                          await onPinIronRule(roomId, val);
                          setAdoptedProposals((prev) => ({ ...prev, [rule]: true }));
                        }}
                        className="px-2 py-0.5 rounded bg-[var(--primary)] text-white text-[10.5px] font-medium disabled:opacity-40"
                      >
                        {tr("确认钉入", "Pin")}
                      </button>
                      <button
                        type="button"
                        onClick={() => setEditingProposal(null)}
                        className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10.5px] text-[var(--muted)]"
                      >
                        {tr("取消", "Cancel")}
                      </button>
                    </div>
                  ) : (
                    <>
                      <div className="flex items-center gap-1.5 min-w-0 flex-1">
                        <Pin className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                        <span className="text-[var(--fg)]/90 truncate" title={rule}>
                          {tr("建议写入房间铁律：", "Suggested Iron Rule: ")}
                          <strong className="font-medium">{rule}</strong>
                        </span>
                      </div>
                      {adoptedProposals[rule] ? (
                        <span className="inline-flex items-center gap-1 text-[10.5px] text-[#22c55e] font-medium shrink-0">
                          <Check className="w-3 h-3" />
                          {tr("已钉入", "Pinned")}
                        </span>
                      ) : (
                        <div className="flex items-center gap-1.5 shrink-0">
                          <button
                            type="button"
                            onClick={async () => {
                              await onPinIronRule(roomId, rule);
                              setAdoptedProposals((prev) => ({ ...prev, [rule]: true }));
                            }}
                            className="px-2 py-0.5 rounded bg-[var(--primary)] text-white text-[10.5px] font-medium hover:opacity-90"
                          >
                            {tr("采纳钉入", "Pin Rule")}
                          </button>
                          <button
                            type="button"
                            onClick={() => setEditingProposal({ orig: rule, draft: rule })}
                            className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10.5px] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            {tr("微调", "Edit")}
                          </button>
                          <button
                            type="button"
                            onClick={() =>
                              setDismissedProposals((prev) => ({ ...prev, [rule]: true }))
                            }
                            className="px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10.5px] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            {tr("忽略", "Ignore")}
                          </button>
                        </div>
                      )}
                    </>
                  )}
                </div>
              );
            })}
        {fallbackUsed && (
          <div className="pt-1.5 mt-1 border-t border-[var(--border)]/60 flex flex-wrap items-center justify-between gap-2 text-[11px]">
            <span className="inline-flex items-center gap-1.5 text-[var(--muted)]">
              <span className="px-1.5 py-0.5 rounded bg-[var(--primary)]/12 text-[var(--primary)] font-mono text-[10px] font-medium">
                {fallbackUsed.promotedPrimary
                  ? tr("已永久切为主模型", "Promoted to Primary")
                  : tr("备用模型", "Fallback")}{" "}
                · {fallbackUsed.toModel}
              </span>
              {fallbackUsed.promotedPrimary && fallbackUsed.fromModel ? (
                <span>
                  {tr(`原主模型：${fallbackUsed.fromModel}`, `Previous: ${fallbackUsed.fromModel}`)}
                </span>
              ) : (
                fallbackUsed.primaryInvalid && (
                  <span>
                    {tr(
                      `主模型${fallbackUsed.fromModel ? ` (${fallbackUsed.fromModel})` : ""} 疑似失效`,
                      `Primary${fallbackUsed.fromModel ? ` (${fallbackUsed.fromModel})` : ""} appears invalid`,
                    )}
                  </span>
                )
              )}
            </span>
            {fallbackUsed.promotedPrimary && fallbackUsed.fromModel && onPromoteFallbackModel ? (
              <button
                type="button"
                onClick={() =>
                  void onPromoteFallbackModel(
                    fallbackUsed.targetHandle,
                    fallbackUsed.fromModel as string,
                  )
                }
                className="px-2 py-0.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--primary)] hover:border-[var(--primary)] font-medium transition"
              >
                {tr("撤回切回原主模型", "Revert to Previous Primary")}
              </button>
            ) : (
              !fallbackUsed.promotedPrimary &&
              fallbackUsed.primaryInvalid &&
              onPromoteFallbackModel && (
                <button
                  type="button"
                  onClick={() =>
                    void onPromoteFallbackModel(fallbackUsed.targetHandle, fallbackUsed.toModel)
                  }
                  className="px-2 py-0.5 rounded-md border border-[var(--primary)]/40 bg-[var(--primary)]/10 text-[var(--primary)] hover:bg-[var(--primary)]/20 font-medium transition"
                >
                  {tr("设为当前主模型", "Set as Primary")}
                </button>
              )
            )}
          </div>
        )}
        {isInvalidTurn && failedTargetHandle && (
          <div className="pt-2 mt-1.5 border-t border-[#f59e0b]/35 space-y-2 text-[11px]">
            <div className="flex flex-wrap items-center justify-between gap-2">
              <div className="flex items-center gap-1.5 text-[#d97706] font-medium">
                <AlertTriangle className="w-3.5 h-3.5 shrink-0" />
                <span>
                  {turnOutcome === "account_error"
                    ? tr("本轮无效 · API 密钥或认证失效（已停止重试）", "Invalid turn · Auth / API Key error")
                    : turnOutcome === "model_invalid"
                      ? tr("本轮无效 · 模型失效或额度不足", "Invalid turn · Model unavailable")
                      : turnOutcome === "timeout"
                        ? tr("本轮无效 · 执行超时熔断", "Invalid turn · Timed out")
                        : tr("本轮无效 · 模型繁忙或临时异常", "Invalid turn · Model busy / transient error")}
                </span>
                {failedRoleLabel && (
                  <span className="px-1.5 py-0.5 rounded bg-[var(--bg)] border border-[var(--border)] text-[10px] text-[var(--muted)] font-normal">
                    {failedRoleLabel}
                  </span>
                )}
              </div>
              {onOpenCollabSettings && (
                <button
                  type="button"
                  onClick={onOpenCollabSettings}
                  className="inline-flex items-center gap-1 text-[10.5px] text-[var(--muted)] hover:text-[var(--primary)] transition"
                >
                  <Settings className="w-3 h-3" />
                  <span>{tr("容错设置", "Resilience")}</span>
                </button>
              )}
            </div>
            <div className="flex flex-wrap items-center gap-1.5">
              {hasActivePendingTurn &&
                onContinuePendingTurn &&
                (trace.length > 0 || m.summary_text.trim().length > 20) && (
                  <button
                    type="button"
                    onClick={() =>
                      void onContinuePendingTurn(
                        roomId,
                        failedTargetHandle,
                        m.summary_text,
                        trace.length,
                      )
                    }
                    className="inline-flex items-center gap-1 px-2.5 py-1 rounded-md bg-[var(--primary)] text-white hover:opacity-90 font-medium transition"
                  >
                    <ArrowRight className="w-3 h-3" />
                    <span>{tr("接着刚才继续", "Resume Progress")}</span>
                  </button>
                )}
              {hasActivePendingTurn && onRetryPendingTurn && (
                <button
                  type="button"
                  onClick={() => void onRetryPendingTurn(roomId, failedTargetHandle)}
                  className={`inline-flex items-center gap-1 px-2.5 py-1 rounded-md font-medium transition ${
                    onContinuePendingTurn &&
                    (trace.length > 0 || m.summary_text.trim().length > 20)
                      ? "border border-[var(--border)] bg-[var(--bg)] text-[var(--fg)] hover:border-[var(--primary)]"
                      : "bg-[var(--primary)] text-white hover:opacity-90"
                  }`}
                >
                  <RefreshCw className="w-3 h-3" />
                  <span>{tr("重试本轮", "Retry Turn")}</span>
                </button>
              )}
              {onOpenModelPicker && (
                <button
                  type="button"
                  onClick={() => onOpenModelPicker(failedTargetHandle, true)}
                  className="inline-flex items-center gap-1 px-2.5 py-1 rounded-md border border-[var(--primary)]/45 bg-[var(--primary)]/10 text-[var(--primary)] hover:bg-[var(--primary)]/20 font-medium transition"
                >
                  <SlidersHorizontal className="w-3 h-3" />
                  <span>
                    {hasActivePendingTurn
                      ? tr("换模型续跑", "Switch Model & Resume")
                      : tr(`切换 @${failedTargetHandle} 模型`, `Switch @${failedTargetHandle} Model`)}
                  </span>
                </button>
              )}
              {hasActivePendingTurn &&
                onTransferPendingTurn &&
                transferPeerHandles.slice(0, 2).map((peer) => (
                  <button
                    key={peer}
                    type="button"
                    onClick={() => void onTransferPendingTurn(roomId, failedTargetHandle, peer)}
                    className="inline-flex items-center gap-1 px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[var(--fg)] hover:border-[var(--primary)] transition"
                  >
                    <ArrowRight className="w-3 h-3 text-[var(--primary)]" />
                    <span>{tr(`转交 @${peer} 接手`, `Hand off to @${peer}`)}</span>
                  </button>
                ))}
            </div>
            <div className="text-[10px] text-[var(--muted)]">
              {tr(
                "已自动隔离本轮失败记录（未推进上下文游标、未污染纪要与后续对话）。",
                "Isolated from context cursor, rolling summary, and future turns.",
              )}
            </div>
          </div>
        )}
        {rateLimitTargetHandle && onOpenModelPicker && (
          <div className="pt-1.5 mt-1 border-t border-[var(--border)]/60 flex items-center justify-between gap-2 text-[11px]">
            <span className="text-[var(--muted)]">
              {tr("检测到模型繁忙或限流", "Model rate-limited or busy")}
            </span>
            <button
              type="button"
              onClick={() => onOpenModelPicker(rateLimitTargetHandle, true)}
              className="inline-flex items-center gap-1 px-2 py-0.5 rounded-md border border-[var(--primary)]/40 bg-[var(--primary)]/10 text-[var(--primary)] hover:bg-[var(--primary)]/20 font-medium transition"
            >
              <SlidersHorizontal className="w-3 h-3" />
              <span>
                {tr(
                  `切换 @${rateLimitTargetHandle} 模型`,
                  `Switch @${rateLimitTargetHandle} model`,
                )}
              </span>
            </button>
          </div>
        )}
        {traceOpen && trace.length > 0 && (
          <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-2 font-mono text-[11px] text-[var(--muted)] space-y-0.5 max-h-40 overflow-y-auto scroll-thin">
            {trace.map((t, idx) => (
              <div key={idx} className="truncate">
                [{t.tool}] {t.summary}
              </div>
            ))}
          </div>
        )}
      </div>
    </div>
  );
});
