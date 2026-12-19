import React, { useEffect, useState } from "react";
import { Check, ChevronDown, Copy, CornerUpLeft, Image as ImageIcon } from "lucide-react";
import { openPath } from "@tauri-apps/plugin-opener";
import { api } from "../api";
import type { DecisionOption, DispatchPlan, Message } from "../types";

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
        title={`点击查看大图: ${fileName}`}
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
          {part.slice(2, -2)}
        </strong>
      );
    }
    return <React.Fragment key={i}>{part}</React.Fragment>;
  });
}

function CodeBlock({ lang, code }: { lang: string; code: string }) {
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
          <span>{copied ? "已复制" : "复制"}</span>
        </button>
      </div>
      <pre className="p-2.5 overflow-x-auto font-mono text-[11px] leading-relaxed text-[var(--fg)]/90">
        {code}
      </pre>
    </div>
  );
}

/** Fast, zero-dependency Markdown renderer (fenced code blocks, headings, lists, inline bold/code). */
export function MarkdownBody({ text }: { text: string }) {
  const segments = text.split(/(```[\s\S]*?```)/g);
  return (
    <div className="space-y-1.5 text-[var(--fg)]/90 leading-relaxed">
      {segments.map((seg, idx) => {
        if (seg.startsWith("```") && seg.endsWith("```")) {
          const inner = seg.slice(3, -3);
          const firstNl = inner.indexOf("\n");
          const lang = firstNl >= 0 ? inner.slice(0, firstNl).trim() : "";
          const code = firstNl >= 0 ? inner.slice(firstNl + 1) : inner;
          return <CodeBlock key={idx} lang={lang} code={code.replace(/\n$/, "")} />;
        }
        const lines = seg.split("\n");
        return (
          <div key={idx} className="space-y-1">
            {lines.map((line, li) => {
              if (!line.trim()) return <div key={li} className="h-1" />;
              const hMatch = line.match(/^(#{1,3})\s+(.*)$/);
              if (hMatch) {
                return (
                  <div key={li} className="font-semibold text-[var(--fg)] pt-0.5">
                    {renderInline(hMatch[2])}
                  </div>
                );
              }
              const listMatch = line.match(/^\s*([-*•]|\d+\.)\s+(.*)$/);
              if (listMatch) {
                return (
                  <div key={li} className="flex gap-1.5 pl-1">
                    <span className="text-[var(--muted)] shrink-0">{listMatch[1]}</span>
                    <span className="min-w-0 break-words">{renderInline(listMatch[2])}</span>
                  </div>
                );
              }
              return (
                <p key={li} className="break-words whitespace-pre-wrap">
                  {renderInline(line)}
                </p>
              );
            })}
          </div>
        );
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
}: MessageItemProps) {
  // Local expanded state so clicking "执行日志" re-renders ONLY this single card (< 0.5ms)
  const [traceOpen, setTraceOpen] = useState(false);
  const [msgCopied, setMsgCopied] = useState(false);
  const [submitting, setSubmitting] = useState(false);

  useEffect(() => {
    setSubmitting(false);
  }, [m.id, m.is_resolved]);

  const imagePath =
    typeof m.detail?.image_path === "string" && m.detail.image_path.trim()
      ? m.detail.image_path
      : null;

  if (m.sender_handle === "human") {
    return (
      <div className="group flex justify-end items-start gap-1.5">
        <div className="hidden group-hover:flex items-center gap-1 mt-1.5 shrink-0">
          <span className="text-[10px] text-[var(--muted)] tabular-nums">
            {formatMsgTime(m.created_at)}
          </span>
          <button
            onClick={() => onQuote(m)}
            title="引用此消息"
            className="inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)] hover:border-[var(--primary)]"
          >
            <CornerUpLeft className="w-3 h-3" /> 引用
          </button>
        </div>
        <div className="max-w-[82%] space-y-1">
          {m.reply_to_id && (
            <button
              onClick={() => onJumpToMessage(m.reply_to_id!)}
              title="点击跳回原消息"
              className="w-full text-left px-2.5 py-1 rounded-lg border border-[var(--border)] bg-[var(--card)] text-[11px] text-[var(--muted)] hover:border-[var(--primary)] truncate flex items-center gap-1.5"
            >
              <CornerUpLeft className="w-3 h-3 text-[var(--primary)] shrink-0" />
              <span className="truncate">
                {quotedMessage
                  ? `@${quotedMessage.sender_handle}: ${quotedMessage.summary_text.replace(/\s+/g, " ").slice(0, 72)}`
                  : "引用历史消息（点击定位）"}
              </span>
            </button>
          )}
          <div className="rounded-xl rounded-tr-sm px-3.5 py-2 bg-[var(--primary)] text-white text-xs leading-relaxed whitespace-pre-wrap break-words">
            {m.summary_text}
            {imagePath && <AttachedImagePreview path={imagePath} />}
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
            <span className="font-semibold">@{m.sender_handle} · 派活计划</span>
            <span className="px-1.5 py-0.5 rounded bg-[var(--primary)]/15 text-[var(--primary)] font-medium">
              {m.is_resolved ? "已批准" : "待批准"}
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
                  {t.worktree ? "Worktree" : "只读"}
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
                {submitting ? "提交中..." : "批准并并发执行"}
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
              {m.is_resolved ? "已决策" : "需人工决策"}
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
        <div className="flex items-center justify-between gap-2">
          <div className="inline-flex items-center gap-2 min-w-0">
            <span className="font-semibold">@{m.sender_handle}</span>
            {m.detail?.interrupted === true && (
              <span
                title={
                  typeof m.detail?.interrupt_reason === "string"
                    ? m.detail.interrupt_reason
                    : "任务已中断，已保留中断前产出的内容"
                }
                className="px-1.5 py-0 rounded border border-[#eab308]/45 bg-[#eab308]/12 text-[#eab308] text-[10px] font-medium leading-[16px] shrink-0"
              >
                已中断
              </span>
            )}
            <span className="text-[10px] text-[var(--muted)]/75 tabular-nums">
              {formatMsgTime(m.created_at)}
            </span>
          </div>
          <div className="flex items-center gap-1.5 shrink-0">
            {m.msg_type !== "status_capsule" && (
              <>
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
                  title="复制整条消息"
                  className="hidden group-hover:inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)] hover:border-[var(--primary)]"
                >
                  {msgCopied ? (
                    <Check className="w-3 h-3 text-[#22c55e]" />
                  ) : (
                    <Copy className="w-3 h-3" />
                  )}
                  <span>{msgCopied ? "已复制" : "复制"}</span>
                </button>
                <button
                  onClick={() => onQuote(m)}
                  title="引用此消息并附带上下文交给其他成员"
                  className="hidden group-hover:inline-flex items-center gap-0.5 px-1.5 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[10px] text-[var(--muted)] hover:text-[var(--fg)] hover:border-[var(--primary)]"
                >
                  <CornerUpLeft className="w-3 h-3" /> 引用
                </button>
              </>
            )}
            {trace.length > 0 && (
              <button
                onClick={() => setTraceOpen((v) => !v)}
                className="px-1.5 py-0.5 rounded text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)] inline-flex items-center gap-1"
              >
                <span>执行日志 ({trace.length})</span>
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
                : "引用历史消息"}
            </span>
          </button>
        )}
        <MarkdownBody text={m.summary_text} />
        {m.sender_handle === "system" && m.summary_text.includes("未连接 MCP") && (
          <div className="pt-1">
            <button
              onClick={() => {
                const targetHandle = m.summary_text.match(/@([a-zA-Z0-9_-]+)/)?.[1];
                onCopyWakeup(targetHandle);
              }}
              className="inline-flex items-center gap-1 px-2 py-1 rounded border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[11px] font-medium"
            >
              <Copy className="w-3 h-3" /> 复制指令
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
