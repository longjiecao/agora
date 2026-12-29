import { useEffect, useMemo, useState } from "react";
import {
  BookMarked,
  Check,
  Copy,
  CornerUpLeft,
  Download,
  FileCode2,
  FileText,
  GitBranch,
  History,
  Maximize2,
  Pin,
  PinOff,
  Plus,
  Table2,
  Trash2,
  X,
} from "lucide-react";
import { api } from "../api";
import { useI18n } from "../i18n";
import { logUiSuccess } from "../logStore";
import type { Artifact, ArtifactRevision, Room } from "../types";
import { MarkdownBody } from "./MessageItem";

interface ArtifactsPanelProps {
  room: Room | null;
  artifacts: Artifact[];
  onRefreshArtifacts: () => void;
  onQuoteArtifactToChat: (artifact: Artifact) => void;
  onPinToRoomContext: (artifact: Artifact) => void;
  onJumpToMessage?: (msgId: string) => void;
}

function kindMeta(kind: string, tr: (zh: string, en: string) => string) {
  switch (kind) {
    case "code":
      return { label: tr("代码", "Code"), Icon: FileCode2 };
    case "diagram":
      return { label: tr("图表", "Diagram"), Icon: GitBranch };
    case "table":
      return { label: tr("表格", "Table"), Icon: Table2 };
    default:
      return { label: tr("文档", "Doc"), Icon: FileText };
  }
}

function formatTimeShort(ts: number): string {
  if (!ts) return "";
  const d = new Date(ts);
  const mm = String(d.getMonth() + 1).padStart(2, "0");
  const dd = String(d.getDate()).padStart(2, "0");
  const hh = String(d.getHours()).padStart(2, "0");
  const mi = String(d.getMinutes()).padStart(2, "0");
  return `${mm}-${dd} ${hh}:${mi}`;
}

export function inferArtifactKind(content: string): "doc" | "code" | "diagram" | "table" {
  if (/```mermaid\b/i.test(content)) return "diagram";
  if (/^\s*\|.+\|\s*\n\s*\|[\s:|-]+\|/m.test(content)) return "table";
  const codeBlocks = content.match(/```[\s\S]*?```/g) ?? [];
  const codeLen = codeBlocks.reduce((acc, s) => acc + s.length, 0);
  if (codeBlocks.length > 0 && codeLen > content.length * 0.55) return "code";
  return "doc";
}

export function inferArtifactTitle(content: string, fallback: string): string {
  const heading = content.match(/^#{1,3}\s+(.+)$/m);
  if (heading && heading[1].trim()) {
    return heading[1].trim().replace(/[*`]/g, "").slice(0, 60);
  }
  const firstLine = content
    .split("\n")
    .map((l) => l.trim())
    .find((l) => l.length > 0 && !l.startsWith("```"));
  if (firstLine) {
    return firstLine.replace(/[*`#]/g, "").slice(0, 56);
  }
  return fallback;
}

export function ArtifactsPanel({
  room,
  artifacts,
  onRefreshArtifacts,
  onQuoteArtifactToChat,
  onPinToRoomContext,
  onJumpToMessage,
}: ArtifactsPanelProps) {
  const { tr } = useI18n();
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [readerOpen, setReaderOpen] = useState(false);
  const [revisions, setRevisions] = useState<ArtifactRevision[]>([]);
  const [viewVersion, setViewVersion] = useState<number | null>(null);
  const [copiedId, setCopiedId] = useState<string | null>(null);
  const [createOpen, setCreateOpen] = useState(false);
  const [newTitle, setNewTitle] = useState("");
  const [newContent, setNewContent] = useState("");
  const [busy, setBusy] = useState(false);

  const selected = useMemo(
    () => artifacts.find((a) => a.id === selectedId) ?? artifacts[0] ?? null,
    [artifacts, selectedId],
  );

  useEffect(() => {
    setSelectedId(null);
    setReaderOpen(false);
    setRevisions([]);
    setViewVersion(null);
    setCreateOpen(false);
    setNewTitle("");
    setNewContent("");
  }, [room?.id]);

  useEffect(() => {
    setRevisions([]);
    setViewVersion(null);
    if (!selected) {
      return;
    }
    let cancelled = false;
    api
      .listArtifactRevisions(selected.id)
      .then((list) => {
        if (!cancelled) {
          setRevisions(list);
          setViewVersion(selected.active_version);
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [selected?.id, selected?.active_version]);

  useEffect(() => {
    if (!readerOpen) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        setReaderOpen(false);
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [readerOpen]);

  const activeContent = useMemo(() => {
    if (!selected) return "";
    if (viewVersion !== null) {
      const hit = revisions.find(
        (r) => r.artifact_id === selected.id && r.version === viewVersion,
      );
      if (hit) return hit.content;
    }
    return selected.latest_content;
  }, [selected, revisions, viewVersion]);

  function handleCopyContent(art: Artifact, content: string) {
    navigator.clipboard
      .writeText(content)
      .then(() => {
        setCopiedId(art.id);
        setTimeout(() => setCopiedId((prev) => (prev === art.id ? null : prev)), 1600);
      })
      .catch(() => {});
  }

  function handleExportMarkdown(art: Artifact, content: string) {
    const safeName =
      art.title
        .replace(/[\\/:*?"<>|]/g, "-")
        .replace(/\s+/g, "-")
        .slice(0, 48) || "artifact";
    const blob = new Blob([content], { type: "text/markdown;charset=utf-8" });
    const url = URL.createObjectURL(blob);
    const a = document.createElement("a");
    a.href = url;
    a.download = `${safeName}-v${viewVersion ?? art.active_version}.md`;
    document.body.appendChild(a);
    a.click();
    a.remove();
    URL.revokeObjectURL(url);
    logUiSuccess(tr(`已导出 ${a.download}`, `Exported ${a.download}`), { source: "UI" });
  }

  async function handleCreateManual() {
    if (!room || !newTitle.trim() || !newContent.trim() || busy) return;
    setBusy(true);
    try {
      const kind = inferArtifactKind(newContent);
      const created = await api.createArtifact(
        room.id,
        newTitle.trim(),
        kind,
        newContent,
        "human",
        null,
        "manual",
      );
      setNewTitle("");
      setNewContent("");
      setCreateOpen(false);
      setSelectedId(created.id);
      onRefreshArtifacts();
    } catch {
      // Already logged & toasted by api.createArtifact
    } finally {
      setBusy(false);
    }
  }

  if (!room) {
    return (
      <div className="p-4 text-xs text-[var(--muted)] text-center">
        {tr("请先选择或创建一个工作区", "Select or create a workspace first")}
      </div>
    );
  }

  return (
    <div className="flex-1 min-h-0 p-2.5 flex flex-col gap-2.5 overflow-y-auto scroll-thin text-xs">
      {/* Header bar */}
      <div className="flex items-center justify-between gap-2">
        <span className="font-semibold text-[var(--fg)] inline-flex items-center gap-1.5">
          <BookMarked className="w-3.5 h-3.5 text-[var(--primary)]" />
          <span>{tr(`房间产物库 (${artifacts.length})`, `Artifacts (${artifacts.length})`)}</span>
        </span>
        <button
          type="button"
          onClick={() => setCreateOpen((v) => !v)}
          className="inline-flex items-center gap-1 px-2 py-0.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[11px] font-medium"
        >
          <Plus className="w-3 h-3" />
          <span>{tr("新建", "New")}</span>
        </button>
      </div>

      {/* Inline manual create form */}
      {createOpen && (
        <div className="p-2.5 rounded-xl border border-[var(--primary)]/45 bg-[var(--card)] space-y-2">
          <input
            value={newTitle}
            onChange={(e) => setNewTitle(e.target.value)}
            placeholder={tr("产物标题（如：数据库架构设计）", "Artifact title (e.g. Architecture Spec)")}
            className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--bg)] text-xs focus:outline-none focus:border-[var(--primary)]"
          />
          <textarea
            rows={4}
            value={newContent}
            onChange={(e) => setNewContent(e.target.value)}
            placeholder={tr("粘贴 Markdown / 表格 / Mermaid 图表 / 代码...", "Paste Markdown, table, Mermaid diagram, or code...")}
            className="w-full px-2 py-1.5 rounded border border-[var(--border)] bg-[var(--bg)] text-xs font-mono resize-y focus:outline-none focus:border-[var(--primary)]"
          />
          <div className="flex justify-end gap-1.5">
            <button
              type="button"
              onClick={() => setCreateOpen(false)}
              className="px-2 py-1 rounded border border-[var(--border)] text-[var(--muted)]"
            >
              {tr("取消", "Cancel")}
            </button>
            <button
              type="button"
              disabled={busy || !newTitle.trim() || !newContent.trim()}
              onClick={() => void handleCreateManual()}
              className="px-2.5 py-1 rounded bg-[var(--primary)] text-white font-medium disabled:opacity-45"
            >
              {tr("保存产物", "Save")}
            </button>
          </div>
        </div>
      )}

      {/* Empty state */}
      {artifacts.length === 0 ? (
        <div className="p-4 rounded-xl border border-dashed border-[var(--border)] bg-[var(--card)]/60 text-center space-y-1.5 text-[var(--muted)]">
          <div className="text-[var(--fg)] font-medium">
            {tr("暂无沉淀产物", "No artifacts yet")}
          </div>
          <p className="leading-relaxed text-[11px]">
            {tr(
              "悬停任意 Agent 回复点击「收为产物」，即可把长方案、表格、Mermaid 架构图或代码脚本独立归档，清空聊天记录也不会丢失。",
              "Hover any agent reply and click Save Artifact to archive specs, tables, Mermaid diagrams, or scripts. Artifacts survive chat clears.",
            )}
          </p>
        </div>
      ) : (
        <>
          {/* Compact artifact cards */}
          <div className="space-y-1.5 max-h-[210px] overflow-y-auto scroll-thin pr-0.5">
            {artifacts.map((art) => {
              const active = selected?.id === art.id;
              const { label, Icon } = kindMeta(art.kind, tr);
              return (
                <div
                  key={art.id}
                  onClick={() => setSelectedId(art.id)}
                  className={`p-2 rounded-xl border cursor-pointer transition space-y-1 ${
                    active
                      ? "border-[var(--primary)] bg-[var(--primary)]/[0.07]"
                      : "border-[var(--border)] bg-[var(--card)] hover:border-[var(--fg)]/25"
                  }`}
                >
                  <div className="flex items-center justify-between gap-1.5">
                    <div className="inline-flex items-center gap-1.5 min-w-0">
                      <Icon className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                      <span className="font-semibold text-[var(--fg)] truncate">{art.title}</span>
                    </div>
                    <div className="inline-flex items-center gap-1 shrink-0">
                      {art.pinned && <Pin className="w-3 h-3 text-[var(--primary)]" />}
                      <span className="px-1.5 py-0 rounded bg-[var(--bg)] border border-[var(--border)] text-[10px] font-mono text-[var(--muted)]">
                        v{art.active_version}
                      </span>
                    </div>
                  </div>
                  <div className="flex items-center justify-between text-[10px] text-[var(--muted)]">
                    <span>
                      {label} · @{art.author_handle}
                    </span>
                    <span className="tabular-nums">{formatTimeShort(art.updated_at)}</span>
                  </div>
                </div>
              );
            })}
          </div>

          {/* Inline Preview Card for Selected Artifact */}
          {selected && (
            <div className="flex-1 min-h-[220px] rounded-xl border border-[var(--border)] bg-[var(--card)] flex flex-col overflow-hidden">
              <div className="px-2.5 py-2 border-b border-[var(--border)] bg-[var(--bg)] flex items-center justify-between gap-1.5">
                <div className="min-w-0 flex items-center gap-1.5">
                  <span className="font-semibold truncate">{selected.title}</span>
                  {revisions.length > 1 && (
                    <select
                      value={viewVersion ?? selected.active_version}
                      onChange={(e) => {
                        const v = Number(e.target.value);
                        setViewVersion(v);
                        void api
                          .updateArtifactMeta(selected.id, { activeVersion: v })
                          .then(onRefreshArtifacts)
                          .catch(() => {});
                      }}
                      className="px-1 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] text-[10px] font-mono"
                    >
                      {revisions.map((r) => (
                        <option key={r.id} value={r.version}>
                          v{r.version} (@{r.author_handle})
                        </option>
                      ))}
                    </select>
                  )}
                </div>
                <div className="flex items-center gap-1 shrink-0">
                  <button
                    type="button"
                    onClick={() => setReaderOpen(true)}
                    title={tr("展开宽屏独立阅读器", "Open wide reader")}
                    className="p-1 rounded hover:bg-[var(--card)] text-[var(--primary)]"
                  >
                    <Maximize2 className="w-3.5 h-3.5" />
                  </button>
                  <button
                    type="button"
                    onClick={() => handleCopyContent(selected, activeContent)}
                    title={tr("复制 Markdown", "Copy Markdown")}
                    className="p-1 rounded hover:bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    {copiedId === selected.id ? (
                      <Check className="w-3.5 h-3.5 text-[#22c55e]" />
                    ) : (
                      <Copy className="w-3.5 h-3.5" />
                    )}
                  </button>
                  <button
                    type="button"
                    onClick={async () => {
                      await api.updateArtifactMeta(selected.id, { pinned: !selected.pinned });
                      onRefreshArtifacts();
                    }}
                    title={selected.pinned ? tr("取消置顶", "Unpin") : tr("置顶产物", "Pin")}
                    className="p-1 rounded hover:bg-[var(--card)] text-[var(--muted)] hover:text-[var(--primary)]"
                  >
                    {selected.pinned ? (
                      <PinOff className="w-3.5 h-3.5 text-[var(--primary)]" />
                    ) : (
                      <Pin className="w-3.5 h-3.5" />
                    )}
                  </button>
                  <button
                    type="button"
                    onClick={async () => {
                      await api.deleteArtifact(selected.id);
                      setSelectedId(null);
                      onRefreshArtifacts();
                    }}
                    title={tr("删除产物", "Delete artifact")}
                    className="p-1 rounded hover:bg-[var(--card)] text-[var(--muted)] hover:text-[#ef4444]"
                  >
                    <Trash2 className="w-3.5 h-3.5" />
                  </button>
                </div>
              </div>

              <div className="flex-1 min-h-0 p-2.5 overflow-y-auto scroll-thin select-text">
                <MarkdownBody text={activeContent} />
              </div>

              <div className="px-2.5 py-1.5 border-t border-[var(--border)] bg-[var(--bg)]/60 flex flex-wrap items-center gap-1.5 text-[11px]">
                <button
                  type="button"
                  onClick={() => onQuoteArtifactToChat(selected)}
                  className="inline-flex items-center gap-1 px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] font-medium"
                >
                  <CornerUpLeft className="w-3 h-3 text-[var(--primary)]" />
                  <span>{tr("引用继续改", "Iterate in Chat")}</span>
                </button>
                <button
                  type="button"
                  onClick={() => onPinToRoomContext(selected)}
                  className="inline-flex items-center gap-1 px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)]"
                >
                  <span>{tr("设为群背景", "Set as Context")}</span>
                </button>
                <button
                  type="button"
                  onClick={() => handleExportMarkdown(selected, activeContent)}
                  className="inline-flex items-center gap-1 px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] ml-auto"
                >
                  <Download className="w-3 h-3" />
                  <span>.md</span>
                </button>
              </div>
            </div>
          )}
        </>
      )}

      {/* Wide-screen Independent Artifact Reader Modal */}
      {readerOpen && selected && (
        <div
          className="fixed inset-0 z-50 bg-black/55 flex items-center justify-center p-5"
          onClick={() => setReaderOpen(false)}
        >
          <div
            className="w-full max-w-[920px] h-[84vh] rounded-2xl border border-[var(--border)] bg-[var(--card)] shadow-2xl flex flex-col overflow-hidden"
            onClick={(e) => e.stopPropagation()}
          >
            <div className="px-4 py-3 border-b border-[var(--border)] flex items-center justify-between gap-3 shrink-0">
              <div className="flex items-center gap-2 min-w-0">
                <BookMarked className="w-4 h-4 text-[var(--primary)] shrink-0" />
                <span className="font-semibold text-sm text-[var(--fg)] truncate">
                  {selected.title}
                </span>
                <span className="px-1.5 py-0.5 rounded bg-[var(--primary)]/12 text-[var(--primary)] font-mono text-[11px] shrink-0">
                  v{viewVersion ?? selected.active_version}
                </span>
              </div>
              <div className="flex items-center gap-1.5 shrink-0">
                {selected.source_msg_id && onJumpToMessage && (
                  <button
                    type="button"
                    onClick={() => {
                      setReaderOpen(false);
                      onJumpToMessage(selected.source_msg_id!);
                    }}
                    className="px-2.5 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[11px]"
                  >
                    {tr("定位原消息", "Jump to Message")}
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => {
                    setReaderOpen(false);
                    onQuoteArtifactToChat(selected);
                  }}
                  className="inline-flex items-center gap-1 px-2.5 py-1 rounded-md bg-[var(--primary)] text-white text-[11px] font-medium hover:opacity-90"
                >
                  <CornerUpLeft className="w-3 h-3" />
                  <span>{tr("引用回群聊迭代", "Iterate in Chat")}</span>
                </button>
                <button
                  type="button"
                  onClick={() => handleExportMarkdown(selected, activeContent)}
                  className="inline-flex items-center gap-1 px-2.5 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[11px]"
                >
                  <Download className="w-3 h-3" />
                  <span>{tr("导出 .md", "Export .md")}</span>
                </button>
                <button
                  type="button"
                  onClick={() => setReaderOpen(false)}
                  className="p-1 rounded-md text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)]"
                >
                  <X className="w-4 h-4" />
                </button>
              </div>
            </div>

            <div className="flex-1 min-h-0 flex">
              {revisions.length > 0 && (
                <aside className="w-[180px] shrink-0 border-r border-[var(--border)] bg-[var(--sidebar)]/60 p-2.5 space-y-1.5 overflow-y-auto scroll-thin">
                  <div className="px-1.5 text-[11px] font-semibold text-[var(--muted)] inline-flex items-center gap-1">
                    <History className="w-3 h-3" />
                    <span>{tr("版本历史", "Revisions")}</span>
                  </div>
                  {revisions.map((rev) => {
                    const isCur = (viewVersion ?? selected.active_version) === rev.version;
                    return (
                      <button
                        key={rev.id}
                        type="button"
                        onClick={() => setViewVersion(rev.version)}
                        className={`w-full p-2 rounded-lg border text-left transition space-y-0.5 ${
                          isCur
                            ? "border-[var(--primary)] bg-[var(--card)] text-[var(--fg)]"
                            : "border-transparent hover:bg-[var(--card)]/60 text-[var(--muted)]"
                        }`}
                      >
                        <div className="flex items-center justify-between">
                          <span className="font-mono font-semibold text-[11px]">v{rev.version}</span>
                          <span className="text-[10px]">@{rev.author_handle}</span>
                        </div>
                        <div className="text-[10px] opacity-75 tabular-nums">
                          {formatTimeShort(rev.created_at)}
                        </div>
                      </button>
                    );
                  })}
                </aside>
              )}
              <div className="flex-1 min-w-0 p-5 overflow-y-auto scroll-thin bg-[var(--bg)] select-text text-[13px]">
                <MarkdownBody text={activeContent} />
              </div>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
