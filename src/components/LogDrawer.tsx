import { useEffect, useMemo, useRef, useState } from "react";
import {
  ChevronDown,
  ChevronRight,
  Copy,
  Download,
  FolderOpen,
  Search,
  Terminal,
  Trash2,
  X,
} from "lucide-react";
import { api } from "../api";
import { useI18n } from "../i18n";
import {
  clearAllLogs,
  closeLogDrawer,
  type LogFilterCategory,
  logUiError,
  logUiSuccess,
  setLogDrawerFilter,
  setLogDrawerHeight,
  toggleLogDrawer,
  useLogBadge,
  useLogDrawerState,
  useLogEntries,
} from "../logStore";
import type { LogEntry } from "../types";

const SOURCE_OPTIONS = ["all", "UI", "Hub", "MCP", "CLI", "Git", "Mesh", "Assets", "DB", "System"];

function formatLogTime(ts: number): string {
  if (!ts) return "--:--:--.---";
  const d = new Date(ts);
  const hh = String(d.getHours()).padStart(2, "0");
  const mm = String(d.getMinutes()).padStart(2, "0");
  const ss = String(d.getSeconds()).padStart(2, "0");
  const ms = String(d.getMilliseconds()).padStart(3, "0");
  return `${hh}:${mm}:${ss}.${ms}`;
}

function categoryMeta(
  entry: LogEntry,
  tr: (zh: string, en: string) => string,
): { label: string; cls: string } {
  if (entry.category === "error" || entry.level === "error") {
    return {
      label: tr("报错", "ERR"),
      cls: "bg-[#ef4444]/15 text-[#ef4444] border-[#ef4444]/35",
    };
  }
  if (entry.level === "warn") {
    return {
      label: tr("警告", "WARN"),
      cls: "bg-[#eab308]/15 text-[#eab308] border-[#eab308]/35",
    };
  }
  if (entry.category === "action") {
    return {
      label: tr("操作", "ACT"),
      cls: "bg-[var(--primary)]/15 text-[var(--primary)] border-[var(--primary)]/35",
    };
  }
  if (entry.category === "debug" || entry.level === "debug") {
    return {
      label: "DBG",
      cls: "bg-[var(--muted)]/12 text-[var(--muted)] border-[var(--border)]",
    };
  }
  return {
    label: tr("系统", "SYS"),
    cls: "bg-[#22c55e]/12 text-[#22c55e] border-[#22c55e]/30",
  };
}

function formatEntryForCopy(e: LogEntry): string {
  const parts = [
    `[${formatLogTime(e.ts)}]`,
    `[${e.category.toUpperCase()}/${e.level.toUpperCase()}]`,
    `[${e.source}]`,
    e.title,
  ];
  if (e.duration_ms !== undefined) parts.push(`(${e.duration_ms}ms)`);
  let out = parts.join(" ");
  if (e.detail) out += `\n${e.detail}`;
  return out;
}

/**
 * Top-right header bar entry point (replaces the removed Token capsule in R-07).
 * Subscribes ONLY to `useLogBadge()` so high-frequency logs never re-render App.tsx.
 */
export function LogStatusButton() {
  const { tr } = useI18n();
  const { drawerOpen, unreadErrors, unreadWarns } = useLogBadge();

  return (
    <button
      type="button"
      onClick={toggleLogDrawer}
      title={tr("打开 / 收起应用日志与诊断抽屉 (Ctrl+`)", "Toggle Log & Diagnostics Drawer (Ctrl+`)")}
      aria-expanded={drawerOpen}
      className={`inline-flex items-center gap-1.5 px-2 py-1 rounded-md border font-medium transition tabular-nums ${
        drawerOpen
          ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)]"
          : unreadErrors > 0
            ? "border-[#ef4444]/55 bg-[#ef4444]/10 text-[#ef4444] hover:bg-[#ef4444]/15"
            : unreadWarns > 0
              ? "border-[#eab308]/55 bg-[#eab308]/10 text-[#eab308] hover:bg-[#eab308]/15"
              : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:border-[var(--primary)] hover:text-[var(--fg)]"
      }`}
    >
      <Terminal className="w-3.5 h-3.5 shrink-0" />
      <span>{tr("日志", "Logs")}</span>
      {unreadErrors > 0 && (
        <span className="px-1.5 py-0 rounded-full bg-[#ef4444] text-white text-[10px] leading-[16px] font-semibold">
          {unreadErrors > 99 ? "99+" : unreadErrors}
        </span>
      )}
      {unreadErrors === 0 && unreadWarns > 0 && (
        <span className="px-1.5 py-0 rounded-full bg-[#eab308] text-black text-[10px] leading-[16px] font-semibold">
          {unreadWarns > 99 ? "99+" : unreadWarns}
        </span>
      )}
    </button>
  );
}

/**
 * VS Code / IDEA-style resizable bottom log drawer (Option A).
 * Subscribes independently to `logStore` so App.tsx chat canvas stays 100% isolated.
 */
export function LogDrawer() {
  const { tr } = useI18n();
  const { open, height, categoryFilter } = useLogDrawerState();
  const entries = useLogEntries();
  const [sourceFilter, setSourceFilter] = useState<string>("all");
  const [query, setQuery] = useState("");
  const [showDebug, setShowDebug] = useState(false);
  const [expandedIds, setExpandedIds] = useState<Record<string, boolean>>({});
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const listRef = useRef<HTMLDivElement>(null);
  const stickBottomRef = useRef(true);

  // Global Ctrl+` / Cmd+` shortcut to toggle the bottom log drawer
  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey && e.code === "Backquote") {
        e.preventDefault();
        toggleLogDrawer();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);

  const errorCount = useMemo(
    () => entries.filter((e) => e.category === "error" || e.level === "error").length,
    [entries],
  );

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    return entries.filter((e) => {
      const isDebug = e.category === "debug" || e.level === "debug";
      if (isDebug && !showDebug) return false;
      if (categoryFilter === "action" && e.category !== "action") return false;
      if (categoryFilter === "system" && e.category !== "system") return false;
      if (categoryFilter === "error" && e.category !== "error" && e.level !== "error") return false;
      if (sourceFilter !== "all" && e.source !== sourceFilter) return false;
      if (q) {
        const hay = `${e.source} ${e.title} ${e.detail ?? ""}`.toLowerCase();
        if (!hay.includes(q)) return false;
      }
      return true;
    });
  }, [entries, categoryFilter, sourceFilter, query, showDebug]);

  const lastFilteredId = filtered[filtered.length - 1]?.id ?? null;
  useEffect(() => {
    if (!open || !stickBottomRef.current) return;
    const el = listRef.current;
    if (!el) return;
    el.scrollTop = el.scrollHeight;
  }, [open, filtered.length, lastFilteredId]);

  const dragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => {
    if (!open) {
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
    }
    return () => {
      dragCleanupRef.current?.();
      dragCleanupRef.current = null;
    };
  }, [open]);

  if (!open) return null;

  function startVerticalResize(startY: number) {
    dragCleanupRef.current?.();
    const startH = height;
    const onMove = (e: MouseEvent) => {
      const dy = startY - e.clientY;
      setLogDrawerHeight(startH + dy);
    };
    const cleanup = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", cleanup);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      if (dragCleanupRef.current === cleanup) dragCleanupRef.current = null;
    };
    dragCleanupRef.current = cleanup;
    document.body.style.cursor = "row-resize";
    document.body.style.userSelect = "none";
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", cleanup);
  }

  function handleCopyRecentErrors() {
    const errs = entries
      .filter((e) => e.category === "error" || e.level === "error" || e.level === "warn")
      .slice(-20);
    const list = errs.length > 0 ? errs : filtered.slice(-20);
    if (list.length === 0) {
      logUiSuccess(tr("当前无可复制的日志记录", "No log entries to copy"), { source: "UI" });
      return;
    }
    const text = list.map(formatEntryForCopy).join("\n\n");
    navigator.clipboard
      .writeText(text)
      .then(() => {
        logUiSuccess(
          tr(`已复制 ${list.length} 条日志到剪贴板`, `Copied ${list.length} log entries`),
          { source: "UI" },
        );
      })
      .catch((err) => {
        logUiError(tr("复制日志失败", "Failed to copy logs"), err, { source: "UI" });
      });
  }

  async function handleExportBundle() {
    if (busyAction) return;
    setBusyAction("export");
    try {
      const path = await api.exportDiagnosticBundle();
      logUiSuccess(tr("已导出脱敏诊断包", "Diagnostic bundle exported"), {
        detail: path,
        source: "UI",
      });
    } catch (err) {
      logUiError(tr("导出诊断包失败", "Failed to export diagnostics"), err, { source: "UI" });
    } finally {
      setBusyAction(null);
    }
  }

  async function handleOpenLogDir() {
    if (busyAction) return;
    setBusyAction("dir");
    try {
      const dir = await api.openLogDir();
      logUiSuccess(tr("已打开日志目录", "Opened log directory"), { detail: dir, source: "UI" });
    } catch (err) {
      logUiError(tr("打开日志目录失败", "Failed to open log directory"), err, { source: "UI" });
    } finally {
      setBusyAction(null);
    }
  }

  const tabs: { id: LogFilterCategory; label: string; count?: number }[] = [
    { id: "all", label: tr("全部", "All") },
    { id: "action", label: tr("操作", "Actions") },
    { id: "system", label: tr("系统", "System") },
    { id: "error", label: tr("报错", "Errors"), count: errorCount },
  ];

  return (
    <section
      role="region"
      aria-label={tr("应用日志与诊断抽屉", "Application Logs & Diagnostics")}
      style={{ height }}
      className="shrink-0 flex flex-col bg-[var(--sidebar)] border-t border-[var(--border)] select-none"
    >
      {/* Top 1px razor-thin drag handle */}
      <div
        onMouseDown={(e) => startVerticalResize(e.clientY)}
        onDoubleClick={() => setLogDrawerHeight(240)}
        title={tr("拖动调整日志面板高度 · 双击恢复默认", "Drag to resize · Double-click to reset")}
        className="relative h-[1px] shrink-0 bg-transparent cursor-row-resize group z-20"
      >
        <div className="absolute inset-x-0 -top-[4px] -bottom-[4px] group-hover:bg-[var(--primary)]/25 transition-colors" />
      </div>

      {/* Toolbar */}
      <div className="h-[34px] shrink-0 px-3 border-b border-[var(--border)] flex items-center justify-between gap-2 text-[11px]">
        <div className="flex items-center gap-1.5 min-w-0">
          <div className="inline-flex items-center rounded-md border border-[var(--border)] bg-[var(--bg)] p-0.5">
            {tabs.map((t) => {
              const active = categoryFilter === t.id;
              return (
                <button
                  key={t.id}
                  type="button"
                  onClick={() => setLogDrawerFilter(t.id)}
                  className={`px-2 py-0.5 rounded text-[11px] font-medium inline-flex items-center gap-1 transition ${
                    active
                      ? "bg-[var(--card)] text-[var(--fg)] shadow-xs"
                      : "text-[var(--muted)] hover:text-[var(--fg)]"
                  }`}
                >
                  <span>{t.label}</span>
                  {t.count !== undefined && t.count > 0 && (
                    <span className="px-1 rounded-full bg-[#ef4444]/18 text-[#ef4444] text-[10px] font-semibold">
                      {t.count}
                    </span>
                  )}
                </button>
              );
            })}
          </div>

          <select
            value={sourceFilter}
            onChange={(e) => setSourceFilter(e.target.value)}
            title={tr("按模块筛选", "Filter by module")}
            className="px-2 py-0.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[var(--fg)] text-[11px] focus:outline-none focus:border-[var(--primary)]"
          >
            {SOURCE_OPTIONS.map((s) => (
              <option key={s} value={s}>
                {s === "all" ? tr("全部模块", "All Modules") : s}
              </option>
            ))}
          </select>

          <div className="relative flex items-center">
            <Search className="w-3 h-3 text-[var(--muted)] absolute left-2 pointer-events-none" />
            <input
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              placeholder={tr("搜索日志...", "Search logs...")}
              className="w-40 pl-6 pr-2 py-0.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[11px] text-[var(--fg)] placeholder:text-[var(--muted)] focus:outline-none focus:border-[var(--primary)]"
            />
          </div>

          <button
            type="button"
            onClick={() => setShowDebug((v) => !v)}
            title={tr("显示后台轮询等高频 Debug 日志", "Show high-frequency Debug logs")}
            className={`px-2 py-0.5 rounded-md border text-[11px] transition ${
              showDebug
                ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
            }`}
          >
            Debug
          </button>

          <span className="text-[10px] text-[var(--muted)] tabular-nums hidden xl:inline">
            {filtered.length} / {entries.length} {tr("条", "items")}
          </span>
        </div>

        <div className="flex items-center gap-1 shrink-0 text-[var(--muted)]">
          <button
            type="button"
            onClick={handleCopyRecentErrors}
            title={tr("复制最近报错或当前筛选日志", "Copy recent errors or filtered logs")}
            className="inline-flex items-center gap-1 px-2 py-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] transition"
          >
            <Copy className="w-3 h-3" />
            <span>{tr("复制报错", "Copy Errors")}</span>
          </button>
          <button
            type="button"
            disabled={busyAction !== null}
            onClick={handleExportBundle}
            title={tr(
              "一键导出脱敏后的系统与日志诊断包 (JSON)",
              "Export redacted diagnostic bundle (JSON)",
            )}
            className="inline-flex items-center gap-1 px-2 py-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] disabled:opacity-50 transition"
          >
            <Download className="w-3 h-3" />
            <span>{tr("导出诊断包", "Diagnostics")}</span>
          </button>
          <button
            type="button"
            disabled={busyAction !== null}
            onClick={handleOpenLogDir}
            title={tr("在系统文件管理器中打开按天轮转日志目录", "Open daily log folder")}
            className="inline-flex items-center gap-1 px-2 py-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] disabled:opacity-50 transition"
          >
            <FolderOpen className="w-3 h-3" />
            <span>{tr("日志目录", "Log Folder")}</span>
          </button>
          <button
            type="button"
            onClick={() => void clearAllLogs()}
            title={tr(
              "清空当前日志列表（不影响磁盘按天日志文件）",
              "Clear in-memory view (disk logs remain intact)",
            )}
            className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded hover:bg-[var(--card)] hover:text-[#ef4444] transition"
          >
            <Trash2 className="w-3 h-3" />
          </button>
          <button
            type="button"
            onClick={closeLogDrawer}
            title={tr("收起日志抽屉 (Ctrl+`)", "Close Log Drawer (Ctrl+`)")}
            className="p-1 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] transition"
          >
            <X className="w-3.5 h-3.5" />
          </button>
        </div>
      </div>

      {/* Log Stream */}
      <div
        ref={listRef}
        onScroll={() => {
          const el = listRef.current;
          if (!el) return;
          stickBottomRef.current = el.scrollHeight - el.scrollTop - el.clientHeight < 48;
        }}
        className="flex-1 min-h-0 overflow-y-auto scroll-thin bg-[var(--bg)] font-mono text-[11px] divide-y divide-[var(--border)]/45 select-text"
      >
        {filtered.length === 0 ? (
          <div className="h-full flex items-center justify-center text-[var(--muted)] font-sans text-xs">
            {tr(
              "暂无符合条件的日志记录（快捷键 Ctrl+` 随时开关，高频轮询可勾开 Debug 查看）",
              "No matching logs (press Ctrl+` to toggle; enable Debug for polling events)",
            )}
          </div>
        ) : (
          filtered.map((entry) => {
            const meta = categoryMeta(entry, tr);
            const hasDetail = Boolean(entry.detail && entry.detail.trim().length > 0);
            const expanded = Boolean(expandedIds[entry.id]);
            return (
              <div
                key={entry.id}
                className={`group px-3 py-1 transition-colors ${
                  entry.category === "error" || entry.level === "error"
                    ? "bg-[#ef4444]/[0.04] hover:bg-[#ef4444]/[0.08]"
                    : "hover:bg-[var(--card)]/70"
                }`}
              >
                <div
                  onClick={() => {
                    if (!hasDetail) return;
                    setExpandedIds((prev) => ({ ...prev, [entry.id]: !prev[entry.id] }));
                  }}
                  className={`flex items-center gap-2 leading-5 ${hasDetail ? "cursor-pointer" : ""}`}
                >
                  <span className="w-3 shrink-0 text-[var(--muted)] flex items-center justify-center">
                    {hasDetail ? (
                      expanded ? (
                        <ChevronDown className="w-3 h-3" />
                      ) : (
                        <ChevronRight className="w-3 h-3" />
                      )
                    ) : null}
                  </span>
                  <span className="text-[var(--muted)] shrink-0 tabular-nums">
                    {formatLogTime(entry.ts)}
                  </span>
                  <span
                    className={`px-1.5 py-0 rounded border font-sans text-[10px] font-medium leading-[16px] shrink-0 ${meta.cls}`}
                  >
                    {meta.label}
                  </span>
                  <span className="text-[var(--muted)] shrink-0 font-semibold">
                    [{entry.source}]
                  </span>
                  <span
                    className={`flex-1 min-w-0 truncate font-sans ${
                      entry.category === "error" || entry.level === "error"
                        ? "text-[#ef4444]"
                        : "text-[var(--fg)]"
                    }`}
                  >
                    {entry.title}
                  </span>
                  {entry.duration_ms !== undefined && (
                    <span className="text-[10px] text-[var(--muted)] shrink-0 tabular-nums">
                      {entry.duration_ms}ms
                    </span>
                  )}
                  <button
                    type="button"
                    onClick={(e) => {
                      e.stopPropagation();
                      navigator.clipboard.writeText(formatEntryForCopy(entry)).catch(() => {});
                    }}
                    title={tr("复制此条日志", "Copy log entry")}
                    className="opacity-0 group-hover:opacity-100 p-0.5 rounded hover:bg-[var(--sidebar)] text-[var(--muted)] hover:text-[var(--fg)] shrink-0 transition"
                  >
                    <Copy className="w-3 h-3" />
                  </button>
                </div>
                {hasDetail && expanded && (
                  <pre className="mt-1 ml-5 mb-1 p-2 rounded-md border border-[var(--border)] bg-[var(--card)] text-[11px] text-[var(--muted)] whitespace-pre-wrap break-all overflow-x-auto max-h-44 scroll-thin">
                    {entry.detail}
                  </pre>
                )}
              </div>
            );
          })
        )}
      </div>
    </section>
  );
}
