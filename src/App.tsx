import { type CSSProperties, useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  ArrowDown,
  BookOpen,
  Check,
  ChevronDown,
  Clock,
  Copy,
  CornerUpLeft,
  Folder,
  HelpCircle,
  LayoutGrid,
  Lock,
  PanelLeftClose,
  PanelLeftOpen,
  PanelRightClose,
  PanelRightOpen,
  Paperclip,
  Plug,
  Plus,
  RefreshCw,
  Search,
  Send,
  Settings,
  Shield,
  ShieldCheck,
  SlidersHorizontal,
  Sparkles,
  Square,
  Star,
  Trash2,
  X,
  Zap,
} from "lucide-react";
import { open, confirm } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { api } from "./api";
import { inferArtifactKind, inferArtifactTitle } from "./components/ArtifactsPanel";
import { InspectorPane } from "./components/InspectorPane";
import { LogDrawer, LogStatusButton } from "./components/LogDrawer";
import { MarkdownBody, MessageItem } from "./components/MessageItem";
import {
  canonicalEngineKey,
  SettingsModal,
  type SettingsScope,
  type SettingsSection,
} from "./components/SettingsModal";
import { ToastHost } from "./components/ToastHost";
import { useI18n } from "./i18n";
import {
  hydrateLogs,
  ingestBackendLog,
  logUiError,
  logUiSuccess,
  logUiWarn,
} from "./logStore";
import type {
  Agent,
  AgentModelsInfo,
  Artifact,
  BootstrapPayload,
  DetectedGuiIde,
  DetectedHarness,
  McpServerRecord,
  MeshInfoPayload,
  Message,
  RoomSnapshot,
  SkillRecord,
  ThemeMode,
  WriteMode,
} from "./types";

/** Canonical CLI/ACP engine family so `agy-cli` and `agy-acp` never duplicate in "Available". */
function engineFamily(id: string): string {
  const norm = id.trim().toLowerCase();
  if (norm === "agy-cli" || norm === "agy-acp") return "agy-cli-family";
  if (norm === "claude" || norm === "claude-acp") return "claude-family";
  if (norm === "codex" || norm === "codex-acp") return "codex-family";
  if (norm === "gemini" || norm === "gemini-acp") return "gemini-family";
  if (norm === "opencode" || norm === "opencode-acp") return "opencode-family";
  return norm;
}

/** Map CLI agents with native same-binary ACP support to their in-place ACP preset ID.
 *  Same-binary only (agy / gemini / opencode / hermes): claude & codex use separate
 *  bridge binaries and are intentionally excluded from this one-click path. */
function nativeAcpPresetFor(a: Agent): string | null {
  if (a.adapter_type === "cli_hermes") return "hermes-acp";
  if (a.adapter_type !== "cli_generic") return null;
  const preset =
    typeof a.adapter_config?.preset === "string"
      ? a.adapter_config.preset.trim().toLowerCase()
      : "";
  if (preset === "agy-cli" || preset === "agy") return "agy-acp";
  if (preset === "gemini") return "gemini-acp";
  if (preset === "opencode") return "opencode-acp";
  return null;
}

function agentKindBadge(a: Agent): { label: string; cls: string } {
  if (a.adapter_type === "mcp_client") {
    return {
      label: "GUI",
      cls: "bg-[#8b5cf6]/15 text-[#a78bfa] border-[#8b5cf6]/35",
    };
  }
  if (a.adapter_type === "http_openai") {
    return {
      label: "API",
      cls: "bg-[#06b6d4]/15 text-[#22d3ee] border-[#06b6d4]/35",
    };
  }
  if (a.adapter_type === "cli_acp") {
    return {
      label: "ACP",
      cls: "bg-[#0d9488]/15 text-[#0f766e] dark:text-[#2dd4bf] border-[#0d9488]/35",
    };
  }
  return {
    label: "CLI",
    cls: "bg-[#22c55e]/15 text-[#22c55e] border-[#22c55e]/35",
  };
}

function initials(handle: string): string {
  const clean = handle.replace(/^hermes-/, "");
  return clean.slice(0, 2).toUpperCase();
}

/** Single source of truth for whether an agent is actively working (aligns left sidebar, top bar, chat Working & steer). */
function isAgentBusy(a: Agent, mcpStates: Record<string, string>): boolean {
  if (a.adapter_type === "mcp_client") {
    return mcpStates[a.handle] === "working";
  }
  return a.status === "working" || a.status === "thinking";
}

export default function App() {
  const { tr } = useI18n();
  const [boot, setBoot] = useState<BootstrapPayload | null>(null);
  const [activeRoomId, setActiveRoomId] = useState<string | null>(null);
  const [snapshot, setSnapshot] = useState<RoomSnapshot | null>(null);
  const [artifacts, setArtifacts] = useState<Artifact[]>([]);
  const [quotedArtifact, setQuotedArtifact] = useState<Artifact | null>(null);
  const iteratingArtifactIdRef = useRef<string | null>(null);
  const [skills, setSkills] = useState<SkillRecord[]>([]);
  const [mcpServers, setMcpServers] = useState<McpServerRecord[]>([]);
  const [meshInfo, setMeshInfo] = useState<MeshInfoPayload | null>(null);
  const [harnesses, setHarnesses] = useState<DetectedHarness[]>([]);
  const [guiIdes, setGuiIdes] = useState<DetectedGuiIde[]>([]);
  const [draggingAgentId, setDraggingAgentId] = useState<string | null>(null);
  const [dragOverAgentId, setDragOverAgentId] = useState<string | null>(null);
  const suppressAgentClickRef = useRef(false);
  const [scanHelpOpen, setScanHelpOpen] = useState(false);
  const [modelPopover, setModelPopover] = useState<{
    agentId: string;
    top: number;
    left: number;
    fromErrorCard?: boolean;
  } | null>(null);
  const [modelSearch, setModelSearch] = useState("");
  const [agentModelsMap, setAgentModelsMap] = useState<Record<string, AgentModelsInfo>>({});
  const [modelLoadingId, setModelLoadingId] = useState<string | null>(null);
  const [recentModelsByEngine, setRecentModelsByEngine] = useState<Record<string, string[]>>(() => {
    try {
      const raw = localStorage.getItem("agora-recent-models");
      if (raw) return JSON.parse(raw) as Record<string, string[]>;
    } catch {
      // ignore invalid storage
    }
    return {};
  });
  const [addPresetModels, setAddPresetModels] = useState<AgentModelsInfo | null>(null);
  const [guideModalOpen, setGuideModalOpen] = useState(false);
  const [guideCollapsed, setGuideCollapsed] = useState<boolean>(
    () => localStorage.getItem("agora-guide-collapsed") === "1",
  );
  const [clearedRoomIds, setClearedRoomIds] = useState<Record<string, boolean>>({});
  const [selectedGuideIdeId, setSelectedGuideIdeId] = useState<string | null>(null);
  const [input, setInput] = useState("");
  const [replyTarget, setReplyTarget] = useState<Message | null>(null);
  const [anchorWindow, setAnchorWindow] = useState<{ targetId: string; messages: Message[] } | null>(
    null,
  );
  const [pastedImages, setPastedImages] = useState<string[]>([]);
  const [pastedPreviews, setPastedPreviews] = useState<Record<string, string>>({});
  const [confirmKey, setConfirmKey] = useState<string | null>(null);
  const [showScrollBottom, setShowScrollBottom] = useState(false);
  const [liveTraces, setLiveTraces] = useState<Record<string, { tool: string; summary: string }[]>>({});
  const [liveStreams, setLiveStreams] = useState<Record<string, string>>({});
  const [mentionPickerOpen, setMentionPickerOpen] = useState(false);
  const [theme, setTheme] = useState<ThemeMode>(() => {
    const saved = localStorage.getItem("agora-theme") as ThemeMode | null;
    return saved && ["dark", "light", "warm", "dopamine"].includes(saved) ? saved : "dark";
  });
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [settingsInitialSection, setSettingsInitialSection] = useState<SettingsSection>("general");
  const [settingsInitialScope, setSettingsInitialScope] = useState<SettingsScope>("global");
  const [clearRoomConfirmOpen, setClearRoomConfirmOpen] = useState(false);
  const [contextMenuOpen, setContextMenuOpen] = useState(false);
  const [compactingRoomId, setCompactingRoomId] = useState<string | null>(null);
  const [summarizingRoomId, setSummarizingRoomId] = useState<string | null>(null);
  const [distillingSkillRoomId, setDistillingSkillRoomId] = useState<string | null>(null);
  const [externalSkillDraft, setExternalSkillDraft] = useState<{
    seq: number;
    name: string;
    markdown: string;
    metaHint: string;
  } | null>(null);
  const [stopMenuOpen, setStopMenuOpen] = useState(false);
  const [draftPinned, setDraftPinned] = useState("");
  const [draftCompactSummary, setDraftCompactSummary] = useState("");
  const [draftSummary, setDraftSummary] = useState("");
  const [draftColdLimit, setDraftColdLimit] = useState(8);
  const [draftRunBudgetSecs, setDraftRunBudgetSecs] = useState(1800);
  const [workingTick, setWorkingTick] = useState(0);
  const workingSinceRef = useRef<Record<string, number>>({});
  const lastActivityAtRef = useRef<Record<string, number>>({});
  const [leftCollapsed, setLeftCollapsed] = useState(false);
  const [rightCollapsed, setRightCollapsed] = useState<boolean>(
    () => localStorage.getItem("agora-right-collapsed") === "1",
  );
  const [leftWidth, setLeftWidth] = useState<number>(() => {
    const n = Number(localStorage.getItem("agora-left-w"));
    return Number.isFinite(n) && n >= 180 && n <= 380 ? n : 232;
  });
  const [rightWidth, setRightWidth] = useState<number>(() => {
    const n = Number(localStorage.getItem("agora-right-w"));
    return Number.isFinite(n) && n >= 280 && n <= 760 ? n : 360;
  });
  const [ctxSize, setCtxSize] = useState<{ w: number; h: number }>(() => {
    try {
      const raw = localStorage.getItem("agora-ctx-size");
      if (raw) {
        const parsed = JSON.parse(raw) as { w?: number; h?: number };
        if (
          typeof parsed.w === "number" &&
          typeof parsed.h === "number" &&
          parsed.w >= 360 &&
          parsed.h >= 360
        ) {
          return { w: Math.min(parsed.w, 1200), h: Math.min(parsed.h, 900) };
        }
      }
    } catch {
      // ignore invalid storage
    }
    return { w: 460, h: 540 };
  });
  const [activeMsgId, setActiveMsgId] = useState<string | null>(null);
  const activeMsgIdRef = useRef<string | null>(null);
  const scrollRafRef = useRef<number | null>(null);
  const [newRoomOpen, setNewRoomOpen] = useState(false);
  const [addAgentOpen, setAddAgentOpen] = useState(false);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    localStorage.setItem("agora-theme", theme);
  }, [theme]);

  useEffect(() => {
    localStorage.setItem("agora-left-w", String(leftWidth));
  }, [leftWidth]);

  useEffect(() => {
    localStorage.setItem("agora-right-w", String(rightWidth));
  }, [rightWidth]);

  useEffect(() => {
    localStorage.setItem("agora-right-collapsed", rightCollapsed ? "1" : "0");
  }, [rightCollapsed]);

  useEffect(() => {
    localStorage.setItem("agora-ctx-size", JSON.stringify(ctxSize));
  }, [ctxSize]);

  // Close-window guard: warn before exiting if any agent is actively running or queued
  // messages exist (persisted queues survive restart; running tasks will be terminated).
  const closeConfirmInFlightRef = useRef(false);
  useEffect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;
    const win = getCurrentWindow();
    win
      .onCloseRequested(async (event) => {
        if (closeConfirmInFlightRef.current) {
          event.preventDefault();
          return;
        }
        event.preventDefault();
        closeConfirmInFlightRef.current = true;
        try {
          const { active_runs, queued_messages } = await api.getCloseGuardCounts();
          if (active_runs === 0 && queued_messages === 0) {
            await win.destroy();
            return;
          }
          const parts: string[] = [];
          if (active_runs > 0) {
            parts.push(
              tr(`${active_runs} 个正在执行的任务`, `${active_runs} active running task(s)`),
            );
          }
          if (queued_messages > 0) {
            parts.push(
              tr(`${queued_messages} 条待发送消息`, `${queued_messages} queued message(s)`),
            );
          }
          const note =
            active_runs > 0 && queued_messages > 0
              ? tr(
                  "关闭后正在执行的任务将被中止，待发送消息已持久化，下次启动可继续发送。",
                  "Running tasks will be terminated on exit. Queued messages are persisted and can be sent after restart.",
                )
              : active_runs > 0
                ? tr(
                    "关闭后正在执行的任务将被中止。",
                    "Running tasks will be terminated on exit.",
                  )
                : tr(
                    "待发送消息已持久化，下次启动后可手动立即发送或取消。",
                    "Queued messages are persisted and can be sent or cancelled after restart.",
                  );
          const ok = await confirm(
            tr(
              `当前还有 ${parts.join("、")}。\n\n${note}\n\n确认退出 Agora 吗？`,
              `There are still ${parts.join(" and ")}.\n\n${note}\n\nExit Agora anyway?`,
            ),
            {
              title: tr("确认退出 Agora", "Confirm Exit Agora"),
              kind: "warning",
              okLabel: tr("确认退出", "Exit"),
              cancelLabel: tr("留在此处", "Stay"),
            },
          );
          if (ok) {
            await win.destroy();
          }
        } catch {
          try {
            const ok = await confirm(
              tr(
                "无法获取当前运行中任务状态，确认退出 Agora 吗？",
                "Could not check active tasks. Exit Agora anyway?",
              ),
              {
                title: tr("确认退出 Agora", "Confirm Exit Agora"),
                kind: "warning",
                okLabel: tr("确认退出", "Exit"),
                cancelLabel: tr("留在此处", "Stay"),
              },
            );
            if (ok) await win.destroy();
          } catch {
            // Leave window open if confirm itself fails
          }
        } finally {
          closeConfirmInFlightRef.current = false;
        }
      })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      .catch(() => {
        // Non-Tauri browser preview fallback
      });
    return () => {
      disposed = true;
      if (unlisten) unlisten();
    };
  }, []);

  // Global Ctrl+, / Cmd+, shortcut to toggle Settings modal
  useEffect(() => {
    const onShortcut = (e: KeyboardEvent) => {
      if (e.isComposing) return;
      if ((e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey && e.key === ",") {
        e.preventDefault();
        setSettingsOpen((v) => !v);
      }
    };
    window.addEventListener("keydown", onShortcut);
    return () => window.removeEventListener("keydown", onShortcut);
  }, []);

  // Global click-outside & Esc dismissal for all floating popovers and modals
  useEffect(() => {
    const anyOpen =
      mentionPickerOpen ||
      clearRoomConfirmOpen ||
      contextMenuOpen ||
      stopMenuOpen ||
      scanHelpOpen ||
      guideModalOpen ||
      newRoomOpen ||
      addAgentOpen ||
      replyTarget !== null;
    if (!anyOpen) return;
    const onMouseDown = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null;
      if (target?.closest("[data-popover]")) return;
      setMentionPickerOpen(false);
      setClearRoomConfirmOpen(false);
      setContextMenuOpen(false);
      setStopMenuOpen(false);
      setScanHelpOpen(false);
      setModelPopover(null);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        const hadOverlay =
          mentionPickerOpen ||
          clearRoomConfirmOpen ||
          contextMenuOpen ||
          stopMenuOpen ||
          scanHelpOpen ||
          modelPopover !== null ||
          guideModalOpen ||
          newRoomOpen ||
          addAgentOpen;
        setMentionPickerOpen(false);
        setClearRoomConfirmOpen(false);
        setContextMenuOpen(false);
        setStopMenuOpen(false);
        setScanHelpOpen(false);
        setModelPopover(null);
        setGuideModalOpen(false);
        setNewRoomOpen(false);
        setAddAgentOpen(false);
        if (!hadOverlay && (replyTarget !== null || quotedArtifact !== null)) {
          setReplyTarget(null);
          if (quotedArtifact !== null) {
            setQuotedArtifact(null);
            iteratingArtifactIdRef.current = null;
          }
        }
      }
    };
    window.addEventListener("mousedown", onMouseDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onMouseDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [mentionPickerOpen, clearRoomConfirmOpen, contextMenuOpen, stopMenuOpen, scanHelpOpen, modelPopover, guideModalOpen, newRoomOpen, addAgentOpen, replyTarget]);

  useEffect(() => {
    if (!confirmKey) return;
    const t = window.setTimeout(() => setConfirmKey(null), 3500);
    return () => window.clearTimeout(t);
  }, [confirmKey]);

  useEffect(() => {
    if (pastedImages.length === 0) {
      setPastedPreviews({});
      return;
    }
    let cancelled = false;
    for (const p of pastedImages) {
      if (pastedPreviews[p]) continue;
      api
        .readImageDataUrl(p)
        .then((url) => {
          if (!cancelled) {
            setPastedPreviews((prev) => ({ ...prev, [p]: url }));
          }
        })
        .catch(() => {});
    }
    return () => {
      cancelled = true;
    };
  }, [pastedImages]);

  const activeDragCleanupRef = useRef<(() => void) | null>(null);
  useEffect(() => {
    return () => {
      activeDragCleanupRef.current?.();
      activeDragCleanupRef.current = null;
    };
  }, []);
  useEffect(() => {
    if (!contextMenuOpen) {
      activeDragCleanupRef.current?.();
      activeDragCleanupRef.current = null;
    }
  }, [contextMenuOpen]);

  function startResize(side: "left" | "right", startX: number) {
    activeDragCleanupRef.current?.();
    const startVal = side === "left" ? leftWidth : rightWidth;
    const onMove = (e: MouseEvent) => {
      const dx = e.clientX - startX;
      if (side === "left") {
        const next = Math.max(180, Math.min(380, startVal + dx));
        setLeftWidth(next);
      } else {
        const maxRight = Math.min(760, Math.max(360, window.innerWidth - (leftCollapsed ? 0 : leftWidth) - 340));
        const next = Math.max(280, Math.min(maxRight, startVal - dx));
        setRightWidth(next);
      }
    };
    const cleanup = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", cleanup);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      if (activeDragCleanupRef.current === cleanup) activeDragCleanupRef.current = null;
    };
    activeDragCleanupRef.current = cleanup;
    document.body.style.cursor = "col-resize";
    document.body.style.userSelect = "none";
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", cleanup);
  }

  function startContextResize(
    edge: "left" | "bottom" | "bottom-left",
    startX: number,
    startY: number,
  ) {
    activeDragCleanupRef.current?.();
    const rightPaneOffset = rightCollapsed ? 0 : rightWidth;
    const maxW = Math.max(360, Math.min(Math.floor(window.innerWidth * 0.85), window.innerWidth - rightPaneOffset - 32));
    const maxH = Math.max(360, Math.min(Math.floor(window.innerHeight * 0.82), window.innerHeight - 112));
    const startW = Math.min(ctxSize.w, maxW);
    const startH = Math.min(ctxSize.h, maxH);
    const onMove = (e: MouseEvent) => {
      const curRight = rightCollapsed ? 0 : rightWidth;
      const curMaxW = Math.max(360, Math.min(Math.floor(window.innerWidth * 0.85), window.innerWidth - curRight - 32));
      const curMaxH = Math.max(360, Math.min(Math.floor(window.innerHeight * 0.82), window.innerHeight - 112));
      setCtxSize((prev) => ({
        w:
          edge === "bottom"
            ? prev.w
            : Math.max(360, Math.min(curMaxW, Math.round(startW + (startX - e.clientX)))),
        h:
          edge === "left"
            ? prev.h
            : Math.max(360, Math.min(curMaxH, Math.round(startH + (e.clientY - startY)))),
      }));
    };
    const cleanup = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", cleanup);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      if (activeDragCleanupRef.current === cleanup) activeDragCleanupRef.current = null;
    };
    activeDragCleanupRef.current = cleanup;
    document.body.style.cursor =
      edge === "left" ? "ew-resize" : edge === "bottom" ? "ns-resize" : "nesw-resize";
    document.body.style.userSelect = "none";
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", cleanup);
  }

  const copyIdeWakeupPrompt = useCallback((handle?: string) => {
    const h = typeof handle === "string" && handle.trim() ? handle.trim() : "agy";
    const prompt = [
      `请调用 agora MCP 的 board_register(handle="${h}") 加入 Agora 群聊值班，并循环调用 board_listen(handle="${h}") 等待消息：`,
      `1. 收到任务处理完后用 board_post 回复，然后继续 board_listen 待命，直到我叫停；`,
      `2. 若 board_listen 返回 timeout 请直接静默再次调用继续等，不要中断问我；若返回 superseded 说明已有新会话接管，直接结束即可；`,
      `3. 若当前找不到 agora MCP 工具，请直接告诉我先在 Agora 左侧成员栏点击「注入 MCP」，并在本 IDE 刷新/重启 MCP 连接后再试。`,
    ].join("\n");
    navigator.clipboard
      .writeText(prompt)
      .then(() => {
        logUiSuccess(`已复制 @${h} 持续值班指令`, {
          detail: "粘贴到对应 IDE 对话框即可上线（未注入 MCP 时先点左侧插头图标注入）",
          source: "MCP",
        });
      })
      .catch((err) => {
        logUiError(`复制 @${h} 值班指令失败`, err, { source: "UI" });
      });
  }, []);

  const copyIdeMcpConfig = useCallback(async (handle?: string) => {
    const h =
      typeof handle === "string" && handle.trim()
        ? handle.trim().toLowerCase().replace(/^@+/, "")
        : "my-ide";
    let cfg: string;
    try {
      cfg = await api.generateIdeMcpConfig(h);
    } catch {
      // Already logged & toasted by api.generateIdeMcpConfig
      return;
    }
    try {
      await navigator.clipboard.writeText(cfg);
      logUiSuccess(`已复制 @${h} 的 MCP JSON 配置`, {
        detail: "粘贴到对应 IDE 的 MCP 配置文件并重启/刷新后即可生效",
        source: "MCP",
      });
    } catch (err) {
      logUiError(`复制 @${h} MCP 配置到剪贴板失败`, err, { source: "UI" });
    }
  }, []);
  const [newRoomName, setNewRoomName] = useState("");
  const [newRoomPath, setNewRoomPath] = useState("");
  const [agentHandle, setAgentHandle] = useState("");
  const [agentPreset, setAgentPreset] = useState("agy-acp");
  const [agentNodeId, setAgentNodeId] = useState("");
  const [agentWriteMode, setAgentWriteMode] = useState<WriteMode>("direct");
  const [agentModel, setAgentModel] = useState("");
  const [agentReasoning, setAgentReasoning] = useState("");
  const [agentBinPath, setAgentBinPath] = useState("");
  const [agentExtraArgs, setAgentExtraArgs] = useState("");

  useEffect(() => {
    if (!addAgentOpen || agentPreset === "mcp_client") {
      setAddPresetModels(null);
      return;
    }
    let cancelled = false;
    api
      .listPresetModels(agentPreset, false)
      .then((info) => {
        if (!cancelled) setAddPresetModels(info);
      })
      .catch(() => {
        if (!cancelled) setAddPresetModels(null);
      });
    return () => {
      cancelled = true;
    };
  }, [addAgentOpen, agentPreset]);
  function parseMentions(text: string): string[] {
    const out: string[] = [];
    for (let i = 0; i < text.length; i++) {
      if (text[i] !== "@") continue;
      const prev = i > 0 ? text[i - 1] : "";
      const prev2 = i > 1 ? text[i - 2] : "";
      const prevEmailLocal =
        i > 0 &&
        (/[a-zA-Z0-9]/.test(prev) || (/[._+-]/.test(prev) && /[a-zA-Z0-9]/.test(prev2)));
      let j = i + 1;
      while (j < text.length && /[a-zA-Z0-9_-]/.test(text[j])) j++;
      const next = j < text.length ? text[j] : "";
      const next2 = j + 1 < text.length ? text[j + 1] : "";
      const looksEmailDomain =
        next === "." &&
        /[a-zA-Z]/.test(next2) &&
        i > 0 &&
        !/\s/.test(prev) &&
        !/[，。：；（）【(\["':,]/.test(prev);
      if (!prevEmailLocal && !looksEmailDomain && j > i + 1) {
        const h = text.slice(i + 1, j).toLowerCase().replace(/[-_]+$/, "");
        if (h && !out.includes(h)) out.push(h);
      }
      i = Math.max(j - 1, i);
    }
    return out;
  }

  function hasMention(text: string, handle: string): boolean {
    return parseMentions(text).includes(handle.toLowerCase());
  }

  function toggleMention(handle: string) {
    setInput((prev) => {
      const escaped = handle.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      const re = new RegExp(`(^|[^a-zA-Z0-9._+-])@${escaped}(?![a-zA-Z0-9_-])`, "gi");
      if (hasMention(prev, handle)) {
        return prev
          .replace(re, "$1")
          .replace(/\s{2,}/g, " ")
          .trimStart();
      }
      const trimmed = prev.trimStart();
      return trimmed ? `@${handle} ${trimmed}` : `@${handle} `;
    });
  }

  const endRef = useRef<HTMLDivElement>(null);
  const scrollContainerRef = useRef<HTMLDivElement>(null);
  const isNearBottomRef = useRef(true);
  const textareaRef = useRef<HTMLTextAreaElement>(null);
  const activeRoomIdRef = useRef<string | null>(activeRoomId);
  activeRoomIdRef.current = activeRoomId;

  const syncActiveMessageFromScroll = useCallback(() => {
    const el = scrollContainerRef.current;
    if (!el) return;
    const nodes = el.querySelectorAll<HTMLElement>("[id^='msg-']");
    if (nodes.length === 0) return;
    const distToBottom = el.scrollHeight - el.scrollTop - el.clientHeight;
    if (distToBottom < 48) {
      const lastId = nodes[nodes.length - 1].id.slice(4);
      if (lastId && lastId !== activeMsgIdRef.current) {
        activeMsgIdRef.current = lastId;
        setActiveMsgId(lastId);
      }
      return;
    }
    const rect = el.getBoundingClientRect();
    const focalY = rect.top + rect.height * 0.45;
    let bestId: string | null = null;
    let bestDist = Number.POSITIVE_INFINITY;
    for (let i = 0; i < nodes.length; i++) {
      const r = nodes[i].getBoundingClientRect();
      if (r.bottom < rect.top - 40 || r.top > rect.bottom + 40) continue;
      const mid = (r.top + r.bottom) * 0.5;
      const d = Math.abs(mid - focalY);
      if (d < bestDist) {
        bestDist = d;
        bestId = nodes[i].id.slice(4);
      }
    }
    if (bestId && bestId !== activeMsgIdRef.current) {
      activeMsgIdRef.current = bestId;
      setActiveMsgId(bestId);
    }
  }, []);

  const handleChatScroll = useCallback(() => {
    const el = scrollContainerRef.current;
    if (!el) return;
    const dist = el.scrollHeight - el.scrollTop - el.clientHeight;
    const near = dist < 96;
    isNearBottomRef.current = near;
    setShowScrollBottom(!near && el.scrollHeight > el.clientHeight + 120);
    if (scrollRafRef.current === null) {
      scrollRafRef.current = requestAnimationFrame(() => {
        scrollRafRef.current = null;
        syncActiveMessageFromScroll();
      });
    }
  }, [syncActiveMessageFromScroll]);

  useEffect(() => {
    return () => {
      if (scrollRafRef.current !== null) {
        cancelAnimationFrame(scrollRafRef.current);
      }
    };
  }, []);

  const scrollToBottom = useCallback((behavior: ScrollBehavior = "smooth") => {
    isNearBottomRef.current = true;
    setShowScrollBottom(false);
    endRef.current?.scrollIntoView({ behavior, block: "end" });
  }, []);

  const loadBootstrap = useCallback(async () => {
    const b = await api.bootstrap();
    setBoot(b);
    setActiveRoomId((prev) => prev ?? b.rooms[0]?.id ?? null);
  }, []);

  const snapshotReqSeqRef = useRef(0);
  const loadSnapshot = useCallback(async (roomId: string) => {
    const seq = ++snapshotReqSeqRef.current;
    try {
      const snap = await api.getRoomSnapshot(roomId);
      if (activeRoomIdRef.current === roomId && snapshotReqSeqRef.current === seq) {
        setSnapshot(snap);
      }
    } catch {
      // Room may have been deleted while refresh was in flight.
    }
  }, []);

  const syncAssets = useCallback(async () => {
    try {
      const [s, m] = await api.syncAssets();
      setSkills(s);
      setMcpServers(m);
    } catch {
      // Non-fatal on first launch
    }
  }, []);

  const loadMesh = useCallback(async () => {
    try {
      const m = await api.getMeshInfo();
      setMeshInfo(m);
    } catch {
      // Non-fatal
    }
  }, []);

  const detectLocalTools = useCallback(async () => {
    try {
      const [h, ides] = await Promise.all([
        api.detectHarnesses(),
        api.detectGuiIdes(),
      ]);
      setHarnesses(h);
      setGuiIdes(ides);
    } catch {
      // Non-fatal
    }
  }, []);

  useEffect(() => {
    loadBootstrap();
    syncAssets();
    loadMesh();
    detectLocalTools();
    api
      .listLogs(500)
      .then(hydrateLogs)
      .catch(() => {});
  }, [loadBootstrap, syncAssets, loadMesh, detectLocalTools]);

  useEffect(() => {
    // Switching workspaces clears transient room-scoped UI state so nothing leaks across rooms.
    setSnapshot((prev) => (prev?.room.id === activeRoomId ? prev : null));
    setLiveTraces({});
    setLiveStreams({});
    setReplyTarget(null);
    setQuotedArtifact(null);
    setAnchorWindow(null);
    setPastedImages([]);
    setConfirmKey(null);
    setStopMenuOpen(false);
    isNearBottomRef.current = true;
    setShowScrollBottom(false);
    if (activeRoomId) {
      loadSnapshot(activeRoomId);
    }
  }, [activeRoomId, loadSnapshot]);

  useEffect(() => {
    let disposed = false;
    let unlisten: (() => void) | null = null;
    let refreshTimer: number | null = null;
    let pendingMesh = false;
    const scheduleRefresh = (needMesh: boolean) => {
      pendingMesh = pendingMesh || needMesh;
      if (refreshTimer !== null) {
        window.clearTimeout(refreshTimer);
      }
      refreshTimer = window.setTimeout(() => {
        refreshTimer = null;
        const shouldRefreshMesh = pendingMesh;
        pendingMesh = false;
        if (shouldRefreshMesh) loadMesh();
        const curRoom = activeRoomIdRef.current;
        if (curRoom) loadSnapshot(curRoom);
        loadBootstrap();
      }, 90);
    };

    api
      .subscribeEvents((ev) => {
        if (ev.type === "log_entry") {
          ingestBackendLog(ev.entry);
          return;
        }
        if (ev.type === "nodes_updated") {
          scheduleRefresh(true);
          return;
        }
        if (ev.type === "usage_updated") {
          return;
        }
        if (ev.type === "tool_trace") {
          if (ev.room_id === activeRoomIdRef.current) {
            lastActivityAtRef.current[ev.agent_handle] = Date.now();
            setLiveTraces((prev) => {
              const list = prev[ev.agent_handle] ?? [];
              return {
                ...prev,
                [ev.agent_handle]: [...list.slice(-30), { tool: ev.tool, summary: ev.summary }],
              };
            });
          }
          return;
        }
        if (ev.type === "text_delta") {
          if (ev.room_id === activeRoomIdRef.current) {
            lastActivityAtRef.current[ev.agent_handle] = Date.now();
            setLiveStreams((prev) => ({
              ...prev,
              [ev.agent_handle]: (prev[ev.agent_handle] ?? "") + ev.text,
            }));
          }
          return;
        }
        if (ev.type === "message_added" && ev.room_id === activeRoomIdRef.current) {
          const sender = ev.message.sender_handle;
          setLiveStreams((prev) => {
            if (!(sender in prev)) return prev;
            const next = { ...prev };
            delete next[sender];
            return next;
          });
          setLiveTraces((prev) => {
            if (!(sender in prev)) return prev;
            const next = { ...prev };
            delete next[sender];
            return next;
          });
        }
        if (
          ev.type === "agent_status_changed" &&
          ev.room_id === activeRoomIdRef.current &&
          (ev.status === "idle" ||
            (ev.status === "working" && ev.label === "正在启动..."))
        ) {
          setLiveStreams((prev) => {
            if (!(ev.agent_handle in prev)) return prev;
            const next = { ...prev };
            delete next[ev.agent_handle];
            return next;
          });
          setLiveTraces((prev) => {
            if (!(ev.agent_handle in prev)) return prev;
            const next = { ...prev };
            delete next[ev.agent_handle];
            return next;
          });
        }
        scheduleRefresh(false);
      })
      .then((fn) => {
        if (disposed) {
          fn();
        } else {
          unlisten = fn;
        }
      });
    return () => {
      disposed = true;
      if (refreshTimer !== null) window.clearTimeout(refreshTimer);
      if (unlisten) unlisten();
    };
  }, [loadBootstrap, loadMesh, loadSnapshot]);

  const room = snapshot?.room ?? null;
  const agents = snapshot?.agents ?? [];
  const messages = snapshot?.messages ?? [];
  const pendingDecisions = snapshot?.pending_decisions ?? [];

  const fetchAgentModels = useCallback(
    async (agentId: string, forceRefresh = false) => {
      if (!room) return;
      setModelLoadingId(agentId);
      try {
        const info = await api.listAgentModels(room.id, agentId, forceRefresh);
        setAgentModelsMap((prev) => ({ ...prev, [agentId]: info }));
      } catch {
        // Non-fatal: user can still pick recent or custom model ID
      } finally {
        setModelLoadingId((curr) => (curr === agentId ? null : curr));
      }
    },
    [room],
  );

  const openModelPopoverForAgent = useCallback(
    (agentId: string, anchorEl?: HTMLElement | null, fromErrorCard = false) => {
      const cardEl =
        anchorEl?.closest("[data-agent-card-id]") ??
        (document.querySelector(`[data-agent-card-id="${agentId}"]`) as HTMLElement | null);
      const rect = cardEl?.getBoundingClientRect();
      const popH = 400;
      const top = rect
        ? Math.max(56, Math.min(rect.top, window.innerHeight - popH - 16))
        : 120;
      const left = rect
        ? Math.min(rect.right + 10, window.innerWidth - 320)
        : leftCollapsed
          ? 24
          : leftWidth + 12;
      setModelSearch("");
      setModelPopover((prev) =>
        prev && prev.agentId === agentId && !fromErrorCard
          ? null
          : { agentId, top, left, fromErrorCard },
      );
      void fetchAgentModels(agentId, false);
    },
    [fetchAgentModels, leftCollapsed, leftWidth],
  );

  const openModelPopoverByHandle = useCallback(
    (handle: string, fromErrorCard = false) => {
      const target = agents.find(
        (a) =>
          a.handle.toLowerCase() === handle.toLowerCase() &&
          a.adapter_type !== "mcp_client",
      );
      if (!target) {
        logUiWarn(
          tr(`未找到可配置模型的成员 @${handle}`, `No configurable model agent @${handle}`),
          { source: "UI" },
        );
        return;
      }
      if (leftCollapsed) setLeftCollapsed(false);
      requestAnimationFrame(() => openModelPopoverForAgent(target.id, null, fromErrorCard));
    },
    [agents, leftCollapsed, openModelPopoverForAgent, tr],
  );

  const openCollabSettings = useCallback((scope: SettingsScope = "room") => {
    setSettingsInitialSection("collab");
    setSettingsInitialScope(scope);
    setSettingsOpen(true);
  }, []);

  const rememberRecentModel = useCallback((engineKey: string, modelId: string) => {
    const clean = modelId.trim();
    if (!clean) return;
    setRecentModelsByEngine((prev) => {
      const nextList = [clean, ...(prev[engineKey] ?? []).filter((x) => x !== clean)].slice(0, 6);
      const next = { ...prev, [engineKey]: nextList };
      try {
        localStorage.setItem("agora-recent-models", JSON.stringify(next));
      } catch {
        // ignore storage quota errors
      }
      return next;
    });
  }, []);

  const handleSelectAgentModel = useCallback(
    async (
      agent: Agent,
      nextModel: string | null,
      nextReasoning: string | null,
      fromErrorCard = false,
    ) => {
      if (!room) return;
      const engineKey =
        typeof agent.adapter_config?.preset === "string" && agent.adapter_config.preset
          ? agent.adapter_config.preset
          : agent.adapter_type;
      const res = await api.setAgentModel(
        room.id,
        agent.id,
        nextModel,
        nextReasoning,
        fromErrorCard,
      );
      if (nextModel) rememberRecentModel(engineKey, nextModel);
      await loadSnapshot(room.id);
      if (res?.resumed) {
        logUiSuccess(
          tr(
            `已切换 @${agent.handle} 模型为 ${nextModel ?? "引擎默认"}，并自动续跑挂起任务`,
            `Switched @${agent.handle} to ${nextModel ?? "default"} and auto-resumed parked turn`,
          ),
          { source: "Hub" },
        );
      } else if (res?.has_pending_turn) {
        logUiSuccess(
          tr(
            `已切换 @${agent.handle} 模型为 ${nextModel ?? "引擎默认"}（存在挂起任务，可点击卡片「重试本轮」续跑）`,
            `Switched @${agent.handle} to ${nextModel ?? "default"} (click Retry Turn on the card to resume)`,
          ),
          { source: "Hub" },
        );
      } else {
        logUiSuccess(
          nextModel
            ? tr(
                `已切换 @${agent.handle} 模型为 ${nextModel}（保留当前会话上下文）`,
                `Switched @${agent.handle} model to ${nextModel} (context preserved)`,
              )
            : tr(
                `@${agent.handle} 已恢复引擎默认模型（保留当前会话上下文）`,
                `@${agent.handle} restored to engine default model`,
              ),
          { source: "Hub" },
        );
      }
    },
    [room, loadSnapshot, rememberRecentModel, tr],
  );

  const handleRetryPendingTurn = useCallback(
    async (roomId: string, agentHandle: string) => {
      await api.retryPendingTurn(roomId, agentHandle);
      await loadSnapshot(roomId);
    },
    [loadSnapshot],
  );

  const handleContinuePendingTurn = useCallback(
    async (
      roomId: string,
      agentHandle: string,
      progressHint: string,
      completedSteps: number,
    ) => {
      await api.continuePendingTurn(roomId, agentHandle, progressHint, completedSteps);
      await loadSnapshot(roomId);
    },
    [loadSnapshot],
  );

  const handleTransferPendingTurn = useCallback(
    async (roomId: string, fromHandle: string, toHandle: string) => {
      await api.transferPendingTurn(roomId, fromHandle, toHandle);
      await loadSnapshot(roomId);
    },
    [loadSnapshot],
  );

  const handlePromoteFallbackModel = useCallback(
    async (agentHandle: string, modelId: string) => {
      if (!room) return;
      const target = agents.find(
        (a) => a.handle.toLowerCase() === agentHandle.toLowerCase(),
      );
      if (!target) return;
      await handleSelectAgentModel(target, modelId, target.reasoning ?? null, false);
    },
    [room, agents, handleSelectAgentModel],
  );

  // First local runnable non-MCP agent strictly following left sidebar order (for /compact, AI summary, Skill distillation)
  const primarySidebarAiAgent = useMemo(() => {
    return (
      agents.find(
        (a) =>
          a.adapter_type !== "mcp_client" &&
          !(typeof a.adapter_config?.node_id === "string" && a.adapter_config.node_id.trim()),
      ) ?? null
    );
  }, [agents]);

  const handleSummarizeContext = useCallback(async () => {
    if (!room) return;
    if (summarizingRoomId === room.id) return;
    setSummarizingRoomId(room.id);
    try {
      const outcome = await api.summarizeRoomContext(room.id, null);
      setDraftSummary(outcome.summary);
      await loadSnapshot(room.id);
      logUiSuccess(
        outcome.mode === "llm" && outcome.summarizer_handle
          ? tr(
              `已由首位可用成员 @${outcome.summarizer_handle}${outcome.summarizer_model ? ` (${outcome.summarizer_model})` : ""} 重新归纳背景纪要`,
              `Context summarized by top sidebar agent @${outcome.summarizer_handle}`,
            )
          : tr(
              "已通过规则兜底刷新背景纪要",
              "Refreshed rolling summary via deterministic fallback",
            ),
        { source: "Hub" },
      );
    } catch {
      // Already logged & toasted by api.summarizeRoomContext
    } finally {
      setSummarizingRoomId((cur) => (cur === room.id ? null : cur));
    }
  }, [room, summarizingRoomId, loadSnapshot, tr]);

  const handlePinIronRule = useCallback(
    async (roomId: string, ruleText: string) => {
      const updated = await api.appendRoomIronRule(roomId, ruleText);
      if (room && room.id === roomId) {
        setDraftPinned(updated.pinned_context ?? "");
      }
      await loadSnapshot(roomId);
      logUiSuccess(
        tr("已钉入房间铁律（跨压缩长期保留）", "Pinned to Room Iron Rules"),
        { source: "Hub" },
      );
    },
    [room, loadSnapshot, tr],
  );
  const messageById = useMemo(() => {
    const map = new Map<string, Message>();
    for (const m of messages) map.set(m.id, m);
    return map;
  }, [messages]);
  const displayedMessages = useMemo(
    () => (anchorWindow ? anchorWindow.messages.map((m) => messageById.get(m.id) ?? m) : messages),
    [anchorWindow, messageById, messages],
  );
  const displayedMessageById = useMemo(() => {
    const map = new Map(messageById);
    for (const m of displayedMessages) map.set(m.id, m);
    return map;
  }, [displayedMessages, messageById]);
  const handleQuote = useCallback((m: Message) => {
    setReplyTarget(m);
    requestAnimationFrame(() => textareaRef.current?.focus());
  }, []);
  const restoreToComposer = useCallback(
    (
      text: string,
      images: string[],
      replyToId: string | null,
      mode: "replace" | "merge" = "merge",
    ) => {
      const cleanText = text ?? "";
      if (cleanText.length > 0 || mode === "replace") {
        setInput((prev) => {
          if (mode === "replace" || !prev.trim()) return cleanText;
          if (!cleanText.trim()) return prev;
          return `${prev}\n${cleanText}`;
        });
      }
      if (images.length > 0) {
        const cleanImgs = images.filter((p) => typeof p === "string" && p.trim().length > 0);
        if (cleanImgs.length > 0) {
          setPastedImages((prev) => {
            const base = mode === "replace" ? [] : prev;
            const merged = [...base];
            for (const p of cleanImgs) {
              if (!merged.includes(p) && merged.length < 6) merged.push(p);
            }
            return merged;
          });
          for (const p of cleanImgs.slice(0, 6)) {
            api
              .readImageDataUrl(p)
              .then((url) => setPastedPreviews((prev) => ({ ...prev, [p]: url })))
              .catch(() => {});
          }
        }
      }
      if (replyToId) {
        const found = messageById.get(replyToId) ?? null;
        if (found) {
          setReplyTarget((prev) => (mode === "replace" || !prev ? found : prev));
        }
      }
      requestAnimationFrame(() => textareaRef.current?.focus());
    },
    [messageById],
  );
  const handleRecallMessage = useCallback(
    async (roomId: string, msgId: string) => {
      try {
        const recalled = await api.recallMessage(roomId, msgId);
        const det = recalled?.detail;
        const recalledText =
          typeof det?.recalled_text === "string" ? det.recalled_text : "";
        const recalledImages = Array.isArray(det?.recalled_images)
          ? det.recalled_images.filter((x): x is string => typeof x === "string")
          : [];
        const recalledReplyToId =
          typeof det?.recalled_reply_to_id === "string"
            ? det.recalled_reply_to_id
            : null;
        if (recalledText || recalledImages.length > 0 || recalledReplyToId) {
          restoreToComposer(recalledText, recalledImages, recalledReplyToId, "merge");
        }
        if (activeRoomIdRef.current === roomId) {
          await loadSnapshot(roomId);
        }
        logUiSuccess(
          tr("已撤回消息，内容已放回输入框", "Message recalled and restored to input"),
          { source: "Hub" },
        );
      } catch {
        // Logged by api.recallMessage
      }
    },
    [loadSnapshot, restoreToComposer, tr],
  );
  const handleReeditRecalled = useCallback(
    (text: string, images: string[], replyToId: string | null) => {
      restoreToComposer(text, images, replyToId, "replace");
    },
    [restoreToComposer],
  );
  const handleDeleteMessage = useCallback(
    async (roomId: string, msgId: string) => {
      try {
        const deleted = await api.deleteMessage(roomId, msgId);
        if (deleted) {
          setReplyTarget((prev) => (prev?.id === msgId ? null : prev));
          setAnchorWindow((prev) =>
            prev ? { ...prev, messages: prev.messages.filter((x) => x.id !== msgId) } : null,
          );
          if (activeRoomIdRef.current === roomId) {
            await loadSnapshot(roomId);
          }
        }
      } catch {
        // Logged by api.deleteMessage
      }
    },
    [loadSnapshot],
  );
  const handleRollbackTurn = useCallback(
    async (roomId: string, checkpointKey: string, beforeRef: string, agentHandle: string) => {
      const ok = await confirm(
        tr(
          `确定要安全撤回 @${agentHandle} 这一轮的文件改动吗？（会恢复到本轮执行前的 Git 快照，未追踪的环境文件将保留）`,
          `Revert file changes made by @${agentHandle} in this turn? (Restores pre-turn Git checkpoint while preserving env files.)`,
        ),
        {
          title: tr("撤回本轮改动", "Revert Turn Changes"),
          kind: "warning",
          okLabel: tr("确认撤回", "Revert"),
          cancelLabel: tr("取消", "Cancel"),
        },
      );
      if (!ok) return;
      try {
        if (checkpointKey === "main") {
          await api.rollbackMainCheckpoint(roomId, beforeRef);
        } else {
          await api.rollbackCheckpoint(roomId, checkpointKey, beforeRef);
        }
        if (activeRoomIdRef.current === roomId) {
          await loadSnapshot(roomId);
        }
        logUiSuccess(
          tr(`已安全撤回 @${agentHandle} 的本轮改动`, `Reverted @${agentHandle}'s turn changes`),
          { source: "Git" },
        );
      } catch {
        // Logged by api
      }
    },
    [loadSnapshot, tr],
  );
  const scrollFlashTarget = useCallback((msgId: string, domPrefix: "msg" | "decision" = "msg") => {
    const el =
      document.getElementById(`${domPrefix}-${msgId}`) ??
      document.getElementById(`msg-${msgId}`);
    if (!el) return false;
    el.scrollIntoView({ behavior: "smooth", block: "center" });
    el.classList.remove("quote-flash");
    void el.offsetWidth;
    el.classList.add("quote-flash");
    return true;
  }, []);
  const handleJumpToMessage = useCallback(
    async (msgId: string, domPrefix: "msg" | "decision" = "msg") => {
      if (scrollFlashTarget(msgId, domPrefix)) return;
      const rid = activeRoomIdRef.current;
      if (!rid) return;
      try {
        const around = await api.listMessagesAround(rid, msgId, 30, 30);
        if (activeRoomIdRef.current !== rid || around.length === 0) {
          logUiWarn("未找到目标历史消息（可能已被清理）", { source: "UI" });
          return;
        }
        isNearBottomRef.current = false;
        setAnchorWindow({ targetId: msgId, messages: around });
        requestAnimationFrame(() => {
          requestAnimationFrame(() => {
            scrollFlashTarget(msgId, domPrefix);
          });
        });
      } catch {
        // Already logged & toasted by api.listMessagesAround
      }
    },
    [scrollFlashTarget],
  );
  const mcpStates = snapshot?.mcp_states ?? {};
  const queuedMessages = snapshot?.queued_messages ?? [];
  const guiIdeById = useMemo(() => {
    const map = new Map<string, DetectedGuiIde>();
    for (const ide of guiIdes) {
      map.set(ide.id.toLowerCase(), ide);
    }
    return map;
  }, [guiIdes]);
  const rescanLocalTools = useCallback(async () => {
    try {
      const [h, ides] = await Promise.all([api.detectHarnesses(), api.detectGuiIdes()]);
      setHarnesses(h);
      setGuiIdes(ides);
      const cliCnt = h.filter((x) => x.available).length;
      const ideCnt = ides.filter((x) => x.detected).length;
      logUiSuccess(`已扫描本机工具：${cliCnt} 个 CLI · ${ideCnt} 个 GUI`, {
        source: "Assets",
      });
    } catch {
      // Logged by api
    }
  }, []);
  const handleCreateRoomFromFolder = useCallback(async () => {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected !== "string" || !selected.trim()) return;
    const parts = selected.split(/[\\/]/).filter(Boolean);
    const name = parts[parts.length - 1] ?? "workspace";
    try {
      const created = await api.createRoom(name, selected);
      await loadBootstrap();
      setActiveRoomId(created.id);
      logUiSuccess(`已创建工作区「${created.name}」`, { source: "Hub" });
    } catch {
      // Logged by api.createRoom
    }
  }, [loadBootstrap]);
  const guiToggleHint = useCallback((ideId: string) => {
    const key = ideId.toLowerCase();
    if (key === "workbuddy") {
      return "打开 WorkBuddy 右上角「MCP / 连接器设置」，启用 agora 开关并刷新列表";
    }
    if (key === "cursor") {
      return "打开 Cursor Settings → MCP Servers，开启 agora 左侧开关（绿点亮起即可）";
    }
    if (key === "agy") {
      return "在 Antigravity MCP 面板确认 agora 已启用并刷新工具列表";
    }
    if (key === "claude-desktop") {
      return "重启 Claude Desktop 后，在开发者 / MCP 连接器面板确认 agora 已连接";
    }
    if (key === "trae") {
      return "在 Trae 设置 → MCP 中启用 agora 并刷新工具";
    }
    return "请在对应 IDE 的 MCP 设置中启用 agora 并刷新连接";
  }, []);
  const getGuiStepLabel = useCallback(
    (a: Agent) => {
      const state = mcpStates[a.handle] ?? "offline";
      const matched = guiIdeById.get(a.handle.toLowerCase()) ?? null;
      if (state === "listening") return { text: "值班监听中", tone: "ok" as const };
      if (state === "working") return { text: "处理任务中", tone: "busy" as const };
      if (matched && matched.detected && !matched.already_injected) {
        return { text: "未注入 MCP", tone: "warn" as const };
      }
      if (matched && matched.detected && matched.path_stale) {
        return { text: "MCP 路径已变更", tone: "warn" as const };
      }
      if (state === "connected") {
        return { text: "已连通 · 待值班", tone: "info" as const };
      }
      if (matched && matched.detected && matched.already_injected) {
        return { text: "待在 IDE 开开关", tone: "warn" as const };
      }
      return { text: "待接入 MCP", tone: "warn" as const };
    },
    [mcpStates, guiIdeById],
  );
  const unreadyMentionedGuis = useMemo(() => {
    if (!room || !input.trim()) return [];
    const parsed = parseMentions(input);
    if (parsed.length === 0) return [];
    return agents.filter((a) => {
      if (a.adapter_type !== "mcp_client") return false;
      if (!parsed.includes(a.handle.toLowerCase()) && !parsed.includes("all")) return false;
      const st = mcpStates[a.handle] ?? "offline";
      return st !== "listening" && st !== "working";
    });
  }, [room, input, agents, mcpStates]);
  const leadAgent = useMemo(
    () => agents.find((a) => a.id === room?.lead_agent_id) ?? agents[0] ?? null,
    [agents, room],
  );
  const workingAgents = useMemo(
    () => agents.filter((a) => isAgentBusy(a, mcpStates)),
    [agents, mcpStates],
  );
  useEffect(() => {
    if (workingAgents.length <= 1 && stopMenuOpen) {
      setStopMenuOpen(false);
    }
  }, [workingAgents.length, stopMenuOpen]);
  const busyCliAgents = useMemo(
    () => workingAgents.filter((a) => a.adapter_type !== "mcp_client"),
    [workingAgents],
  );
  const primaryWorkingAgent = workingAgents[0] ?? null;

  // Track elapsed runtime ONLY while 1+ agents are working (zero timer overhead when idle)
  useEffect(() => {
    const activeHandles = new Set(workingAgents.map((a) => a.handle));
    const now = Date.now();
    for (const h of activeHandles) {
      if (!(h in workingSinceRef.current)) {
        workingSinceRef.current[h] = now;
      }
    }
    for (const k of Object.keys(workingSinceRef.current)) {
      if (!activeHandles.has(k)) {
        delete workingSinceRef.current[k];
      }
    }
    if (workingAgents.length === 0) return;
    const id = window.setInterval(() => setWorkingTick((t) => t + 1), 1000);
    return () => window.clearInterval(id);
  }, [workingAgents]);

  // Determine the effective message recipient (mirrors backend hub.rs Option-2 queue routing)
  const effectiveTarget = useMemo(() => {
    if (!room || agents.length === 0) return null;
    const parsed = parseMentions(input);
    if (parsed.includes("all")) {
      return { label: "@all", mode: "explicit" as const };
    }
    if (parsed.length > 0) {
      const explicit = agents.filter((a) => parsed.includes(a.handle.toLowerCase()));
      if (explicit.length > 0) {
        const allBusy = explicit.every(
          (a) => a.adapter_type !== "mcp_client" && isAgentBusy(a, mcpStates),
        );
        return {
          label: explicit.map((a) => `@${a.handle}`).join(" "),
          mode: allBusy ? ("queue" as const) : ("explicit" as const),
        };
      }
      return {
        label: "无匹配成员（仅记录消息）",
        mode: "explicit" as const,
      };
    }
    if (busyCliAgents.length === 1) {
      return { label: `@${busyCliAgents[0].handle}`, mode: "queue" as const };
    }
    if (busyCliAgents.length > 1) {
      return {
        label: `${busyCliAgents.length} 位执行中成员`,
        mode: "queue" as const,
      };
    }
    if (room.collab_mode === "lead" && leadAgent) {
      return { label: `@${leadAgent.handle}`, mode: "lead" as const };
    }
    const isRunnable = (a: Agent) =>
      a.adapter_type !== "mcp_client" ||
      mcpStates[a.handle] === "listening" ||
      mcpStates[a.handle] === "working";
    if (room.roundtable_all !== false) {
      const runnable = agents.filter(isRunnable);
      if (runnable.length > 1) {
        return {
          label: tr(`圆桌全员 (${runnable.length})`, `Roundtable (${runnable.length})`),
          mode: "auto" as const,
        };
      }
      const single = runnable[0] ?? agents[0];
      return single ? { label: `@${single.handle}`, mode: "auto" as const } : null;
    }
    for (let i = messages.length - 1; i >= 0; i--) {
      const sender = messages[i].sender_handle;
      if (sender === "human" || sender === "system") continue;
      const found = agents.find((a) => a.handle === sender && isRunnable(a));
      if (found) {
        return { label: `@${found.handle}`, mode: "auto" as const };
      }
    }
    const fallback = agents.find(isRunnable) ?? agents[0];
    return fallback ? { label: `@${fallback.handle}`, mode: "auto" as const } : null;
  }, [room, agents, input, busyCliAgents, leadAgent, messages, mcpStates, tr]);

  const activeStreamsFingerprint = useMemo(
    () => workingAgents.map((a) => `${a.handle}:${(liveStreams[a.handle] ?? "").length}`).join("|"),
    [workingAgents, liveStreams],
  );

  // Smart auto-scroll: follow new messages/streams ONLY while user is near the bottom.
  // Never yank the scroll position away while the user is reading earlier messages!
  const lastDisplayedMsgId = displayedMessages[displayedMessages.length - 1]?.id ?? null;

  useEffect(() => {
    if (anchorWindow || !isNearBottomRef.current) return;
    const id = requestAnimationFrame(() => {
      endRef.current?.scrollIntoView({ behavior: "auto", block: "end" });
      if (lastDisplayedMsgId && lastDisplayedMsgId !== activeMsgIdRef.current) {
        activeMsgIdRef.current = lastDisplayedMsgId;
        setActiveMsgId(lastDisplayedMsgId);
      }
    });
    return () => cancelAnimationFrame(id);
  }, [activeRoomId, anchorWindow, messages.length, activeStreamsFingerprint, lastDisplayedMsgId]);

  useEffect(() => {
    const el = textareaRef.current;
    if (!el) return;
    el.style.height = "auto";
    el.style.height = `${Math.min(el.scrollHeight, 132)}px`;
  }, [input]);

  const handleApprovePlan = useCallback(
    async (roomId: string, msgId: string) => {
      try {
        await api.approvePlan(roomId, msgId);
        if (anchorWindow) {
          const refreshed = await api.listMessagesAround(roomId, anchorWindow.targetId, 30, 30);
          if (refreshed.length > 0 && activeRoomIdRef.current === roomId) {
            setAnchorWindow((prev) => (prev ? { ...prev, messages: refreshed } : null));
          }
        }
      } catch {
        // Already logged & toasted by api
      }
    },
    [anchorWindow],
  );

  const handleResolveDecision = useCallback(
    async (roomId: string, msgId: string, choiceId: string) => {
      try {
        await api.resolveDecision(roomId, msgId, choiceId, null);
        if (anchorWindow) {
          const refreshed = await api.listMessagesAround(roomId, anchorWindow.targetId, 30, 30);
          if (refreshed.length > 0 && activeRoomIdRef.current === roomId) {
            setAnchorWindow((prev) => (prev ? { ...prev, messages: refreshed } : null));
          }
        }
      } catch {
        // Already logged & toasted by api
      }
    },
    [anchorWindow],
  );

  const handleRefreshRoom = useCallback(() => {
    if (activeRoomId) loadSnapshot(activeRoomId);
  }, [activeRoomId, loadSnapshot]);

  const loadArtifacts = useCallback(async (roomId: string) => {
    try {
      const list = await api.listArtifacts(roomId);
      if (activeRoomIdRef.current === roomId) {
        setArtifacts(list);
      }
    } catch {
      // silent
    }
  }, []);

  useEffect(() => {
    iteratingArtifactIdRef.current = null;
    setQuotedArtifact(null);
    if (!activeRoomId) {
      setArtifacts([]);
      return;
    }
    void loadArtifacts(activeRoomId);
  }, [activeRoomId, loadArtifacts]);

  const handleRefreshArtifacts = useCallback(() => {
    if (activeRoomId) void loadArtifacts(activeRoomId);
  }, [activeRoomId, loadArtifacts]);

  const handleDispatchPrompt = useCallback(
    async (prompt: string) => {
      if (!activeRoomId || !prompt.trim()) return;
      try {
        await api.postMessage(activeRoomId, prompt, null);
        await loadSnapshot(activeRoomId);
      } catch {
        // Logged & toasted by api.postMessage
      }
    },
    [activeRoomId, loadSnapshot],
  );

  const handleSaveMessageAsArtifact = useCallback(
    async (msg: Message) => {
      if (!activeRoomId) return;
      try {
        const iterId = iteratingArtifactIdRef.current;
        if (iterId) {
          iteratingArtifactIdRef.current = null;
          if (artifacts.some((a) => a.id === iterId)) {
            try {
              const updated = await api.appendArtifactRevision(
                iterId,
                msg.summary_text,
                msg.sender_handle,
                msg.id,
                "chat revision",
              );
              await loadArtifacts(activeRoomId);
              logUiSuccess(
                tr(
                  `已更新产物「${updated.title}」至 v${updated.active_version}`,
                  `Updated artifact "${updated.title}" to v${updated.active_version}`,
                ),
                { source: "UI" },
              );
              return;
            } catch {
              // Artifact was deleted while iterating; fall through to create a fresh one.
            }
          }
        }
        const title = inferArtifactTitle(
          msg.summary_text,
          tr(`@${msg.sender_handle} 产物`, `@${msg.sender_handle} Artifact`),
        );
        const kind = inferArtifactKind(msg.summary_text);
        const created = await api.createArtifact(
          activeRoomId,
          title,
          kind,
          msg.summary_text,
          msg.sender_handle,
          msg.id,
          "",
        );
        await loadArtifacts(activeRoomId);
        logUiSuccess(
          tr(`已收编至产物库：${created.title}`, `Saved to Artifacts: ${created.title}`),
          { source: "UI" },
        );
      } catch {
        // Already logged & toasted by api.createArtifact / appendArtifactRevision
      }
    },
    [activeRoomId, artifacts, loadArtifacts, tr],
  );

  const handleQuoteArtifactToChat = useCallback((artifact: Artifact) => {
    iteratingArtifactIdRef.current = artifact.id;
    setQuotedArtifact(artifact);
    requestAnimationFrame(() => textareaRef.current?.focus());
  }, []);

  const handlePinArtifactToContext = useCallback(
    async (artifact: Artifact) => {
      if (!room) return;
      try {
        const nextPinned = room.pinned_context?.trim()
          ? `${room.pinned_context.trim()}\n\n### ${artifact.title} (v${artifact.active_version})\n${artifact.latest_content.slice(0, 2000)}`
          : `### ${artifact.title} (v${artifact.active_version})\n${artifact.latest_content.slice(0, 2000)}`;
        await api.updateRoomContext(
          room.id,
          nextPinned,
          room.rolling_summary ?? "",
          room.cold_start_context_limit ?? 8,
          room.run_budget_secs ?? 1800,
        );
        await loadSnapshot(room.id);
        logUiSuccess(
          tr(`已将「${artifact.title}」加入房间钉选背景`, `Pinned "${artifact.title}" to room context`),
          { source: "Hub" },
        );
      } catch {
        // Logged by api.updateRoomContext
      }
    },
    [room, loadSnapshot, tr],
  );

  const handleCollapseRight = useCallback(() => {
    setRightCollapsed(true);
  }, []);

  const handleSendInlineComment = useCallback(
    async (handle: string, file: string, line: number, note: string) => {
      if (activeRoomId) {
        try {
          await api.postMessage(
            activeRoomId,
            `@${handle} 请修改 ${file} 第 ${line} 行：${note}`,
            null,
          );
        } catch {
          // Already logged & toasted by api
        }
      }
    },
    [activeRoomId],
  );

  const handleUseSkill = useCallback((skillName: string) => {
    setInput((prev) => {
      const prefix = `请使用 ${skillName} 技能：`;
      if (prev.includes(skillName)) return prev;
      return prev.trim() ? `${prefix}${prev.trim()}` : prefix;
    });
    requestAnimationFrame(() => textareaRef.current?.focus());
  }, []);

  const handleBindRoomDirectory = useCallback(async () => {
    if (!activeRoomId) return;
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string" && selected.trim()) {
      try {
        await api.updateRoomRepoPath(activeRoomId, selected);
        await loadSnapshot(activeRoomId);
        await loadBootstrap();
        logUiSuccess("已绑定工作区目录", { detail: selected, source: "Hub" });
      } catch {
        // Already logged & toasted by api
      }
    }
  }, [activeRoomId, loadSnapshot, loadBootstrap]);

  async function handlePickFolder() {
    const selected = await open({ directory: true, multiple: false });
    if (typeof selected === "string") {
      setNewRoomPath(selected);
      if (!newRoomName) {
        const parts = selected.split(/[\\/]/).filter(Boolean);
        setNewRoomName(parts[parts.length - 1] ?? "workspace");
      }
    }
  }

  async function handleAddAgent() {
    if (!room || !agentHandle.trim()) return;
    const handle = agentHandle.trim().toLowerCase().replace(/^@+/, "");
    if (
      !/^[a-z0-9][a-z0-9_-]{0,31}$/.test(handle) ||
      handle === "human" ||
      handle === "system" ||
      handle === "all"
    ) {
      logUiWarn(
        "成员代号（handle）格式无效：仅支持 1-32 位小写字母、数字、下划线或连字符，且不能为 human/system/all",
        { source: "UI" },
      );
      return;
    }
    const isAcpPreset = agentPreset.endsWith("-acp");
    const adapterType =
      agentPreset === "hermes"
        ? "cli_hermes"
        : isAcpPreset
          ? "cli_acp"
          : agentPreset === "http_openai"
            ? "http_openai"
            : agentPreset === "mcp_client"
              ? "mcp_client"
              : "cli_generic";
    const adapterConfig: Record<string, unknown> =
      adapterType === "cli_generic" || adapterType === "cli_acp"
        ? { preset: agentPreset }
        : {};
    if (agentPreset === "custom-acp") {
      if (agentBinPath.trim()) adapterConfig.bin_path = agentBinPath.trim();
      const parsedArgs = agentExtraArgs
        .trim()
        .split(/\s+/)
        .filter((s) => s.length > 0);
      if (parsedArgs.length > 0) adapterConfig.args = parsedArgs;
    }
    if (agentNodeId) {
      adapterConfig.node_id = agentNodeId;
    }
    const agent: Agent = {
      id: crypto.randomUUID(),
      room_id: room.id,
      handle,
      display_name: handle,
      adapter_type: adapterType,
      model: agentModel.trim() || null,
      reasoning: agentReasoning.trim() || null,
      write_mode: agentWriteMode,
      system_prompt: "",
      external_session_id: null,
      adapter_config: adapterConfig,
      capabilities: {},
      status: "idle",
    };
    try {
      await api.addAgent(agent);
      setAddAgentOpen(false);
      setAgentHandle("");
      setAgentModel("");
      setAgentReasoning("");
      setAgentNodeId("");
      setAgentBinPath("");
      setAgentExtraArgs("");
      await loadSnapshot(room.id);
      logUiSuccess(`已添加协作成员 @${handle}`, { source: "Hub" });
    } catch {
      // Already logged & toasted by api.addAgent
    }
  }

  async function handleCreateRoom() {
    if (!newRoomName.trim()) return;
    try {
      const created = await api.createRoom(newRoomName.trim(), newRoomPath.trim());
      setNewRoomOpen(false);
      setNewRoomName("");
      setNewRoomPath("");
      await loadBootstrap();
      setActiveRoomId(created.id);
      logUiSuccess(`已创建工作区「${created.name}」`, { source: "Hub" });
    } catch {
      // Already logged & toasted by api.createRoom
    }
  }

  async function updateSettings(
    patch: Partial<
      Pick<
        NonNullable<typeof room>,
        "collab_mode" | "lead_agent_id" | "max_auto_hops" | "anti_sycophancy" | "roundtable_all"
      >
    >,
  ) {
    if (!room) return;
    try {
      await api.updateRoomSettings({
        room_id: room.id,
        collab_mode: patch.collab_mode ?? room.collab_mode,
        lead_agent_id:
          patch.lead_agent_id !== undefined ? patch.lead_agent_id : room.lead_agent_id,
        max_auto_hops: patch.max_auto_hops ?? room.max_auto_hops,
        anti_sycophancy: patch.anti_sycophancy ?? room.anti_sycophancy,
        roundtable_all:
          patch.roundtable_all !== undefined
            ? patch.roundtable_all
            : (room.roundtable_all ?? true),
        worktree_env_files: room.worktree_env_files,
      });
      await loadSnapshot(room.id);
    } catch {
      // Already logged & toasted by api.updateRoomSettings
    }
  }

  async function handleCompact(rawInstruction: string) {
    if (!room || compactingRoomId === room.id) return;
    let instruction: string | null = null;
    let summarizer: string | null = null;
    const arg = rawInstruction.trim();
    if (arg) {
      const match = arg.match(/^@([a-z0-9_-]+)\s*(.*)$/i);
      if (match) {
        summarizer = match[1];
        instruction = match[2].trim() || null;
      } else {
        instruction = arg;
      }
    }
    try {
      setCompactingRoomId(room.id);
      const res = await api.compactRoom(room.id, instruction, summarizer);
      await loadSnapshot(room.id);
      logUiSuccess(
        res.has_online_mcp
          ? `已压缩 ${res.compacted_count} 条历史（${res.mode === "llm" ? "模型摘要" : "规则降级摘要"}）；有在线 MCP 成员，请提醒其在外部 IDE 手动新开对话以同步压缩`
          : `已压缩 ${res.compacted_count} 条历史（${res.mode === "llm" ? "模型摘要" : "规则降级摘要"}）`,
        { source: "Hub" },
      );
    } catch {
      // Error logged & toasted by api.compactRoom
    } finally {
      setCompactingRoomId(null);
    }
  }

  async function handleUpdateCompactSummary(roomId: string, _msgId: string, summary: string) {
    const r = room && room.id === roomId ? room : null;
    if (!r) return;
    try {
      await api.updateRoomContext(
        roomId,
        r.pinned_context ?? "",
        r.rolling_summary ?? "",
        r.cold_start_context_limit ?? 8,
        r.run_budget_secs ?? 1800,
        summary,
      );
      await loadSnapshot(roomId);
      logUiSuccess("已更新压缩摘要", { source: "Hub" });
    } catch {
      // Already logged by api.updateRoomContext
    }
  }

  async function handleDistillSkill(rawArgs: string) {
    if (!room) return;
    if (distillingSkillRoomId === room.id) return;
    let topic = rawArgs.trim();
    let explicitHandle: string | null = null;
    const mentionMatch = topic.match(/^@([a-zA-Z0-9_-]+)(?:\s+(.*))?$/);
    if (mentionMatch) {
      explicitHandle = mentionMatch[1];
      topic = (mentionMatch[2] ?? "").trim();
    }
    setDistillingSkillRoomId(room.id);
    try {
      const outcome = await api.distillRoomSkillAi(
        room.id,
        topic || null,
        explicitHandle,
      );
      if (rightCollapsed) setRightCollapsed(false);
      const metaHint =
        outcome.mode === "llm" && outcome.summarizer_handle
          ? tr(
              `由左侧首位可用成员 @${outcome.summarizer_handle}${outcome.summarizer_model ? ` (${outcome.summarizer_model})` : ""} 提炼（参考 ${outcome.message_count} 条消息）· 预览后保存至全员共享`,
              `Distilled by @${outcome.summarizer_handle} (${outcome.message_count} msgs) · Review & save to Shared`,
            )
          : tr(
              `已通过规则模板生成草稿（参考 ${outcome.message_count} 条消息）· 编辑后保存至全员共享`,
              `Generated via fallback template (${outcome.message_count} msgs) · Edit & save to Shared`,
            );
      setExternalSkillDraft({
        seq: Date.now(),
        name: outcome.name,
        markdown: outcome.markdown,
        metaHint,
      });
      logUiSuccess(
        tr(`已生成公共 Skill 草稿「${outcome.name}」，请在右侧栏预览确认`, `Drafted shared skill "${outcome.name}" in the right panel`),
        { source: "Assets" },
      );
    } catch {
      // Already logged & toasted
    } finally {
      setDistillingSkillRoomId((cur) => (cur === room.id ? null : cur));
    }
  }

  async function handleSend() {
    if (!room) return;
    const trimmedInput = input.trim();
    if (/^\/compact(?:\s|$)/i.test(trimmedInput)) {
      const rest = trimmedInput.replace(/^\/compact/i, "").trim();
      setInput("");
      setReplyTarget(null);
      await handleCompact(rest);
      return;
    }
    if (/^\/skill(?:\s|$)/i.test(trimmedInput)) {
      const rest = trimmedInput.replace(/^\/skill/i, "").trim();
      setInput("");
      setReplyTarget(null);
      await handleDistillSkill(rest);
      return;
    }
    if (!input.trim() && pastedImages.length === 0) return;
    const rawInput = input;
    const baseText = input.trim() || tr("请看附带截图", "Please see attached image(s)");
    const qArt = quotedArtifact;
    const text = qArt
      ? tr(
          `基于产物「${qArt.title}」(v${qArt.active_version}) 继续修改：\n> ${qArt.latest_content.slice(0, 600).replace(/\n/g, "\n> ")}\n\n我的修改要求：${baseText}`,
          `Iterate on artifact "${qArt.title}" (v${qArt.active_version}):\n> ${qArt.latest_content.slice(0, 600).replace(/\n/g, "\n> ")}\n\nRequested changes: ${baseText}`,
        )
      : baseText;
    const imgs = [...pastedImages];
    const reply = replyTarget;
    const replyId = reply?.id ?? null;
    setInput("");
    setPastedImages([]);
    setReplyTarget(null);
    setQuotedArtifact(null);
    setAnchorWindow(null);
    isNearBottomRef.current = true;
    setShowScrollBottom(false);
    try {
      const posted = await api.postMessage(
        room.id,
        text,
        imgs[0] ?? null,
        replyId,
        imgs.length > 0 ? imgs : null,
      );
      if (posted.detail?.queued === true) {
        const targets = Array.isArray(posted.detail?.targets)
          ? (posted.detail.targets as string[]).join(" ")
          : "";
        logUiSuccess(
          targets
            ? `已加入 ${targets} 待发送列表，当前轮结束后自动发送`
            : "已加入待发送列表，当前轮结束后自动发送",
          { source: "Hub" },
        );
      }
    } catch {
      // Restore unsent draft & attachment on failure only if still in the same room.
      if (activeRoomIdRef.current !== room.id) return;
      setInput(rawInput);
      setPastedImages(imgs);
      setReplyTarget(reply);
      if (qArt) {
        setQuotedArtifact(qArt);
        iteratingArtifactIdRef.current = qArt.id;
      }
    }
  }

  async function handlePaste(e: React.ClipboardEvent<HTMLTextAreaElement>) {
    const items = e.clipboardData?.items;
    if (!items) return;
    const imageFiles: File[] = [];
    for (const item of items) {
      if (item.type.startsWith("image/")) {
        const file = item.getAsFile();
        if (file) imageFiles.push(file);
      }
    }
    if (imageFiles.length === 0) return;
    // Must call preventDefault synchronously before awaiting, otherwise text/HTML pastes too.
    e.preventDefault();
    for (const file of imageFiles) {
      try {
        const buf = new Uint8Array(await file.arrayBuffer());
        const saved = await api.savePastedImage(Array.from(buf));
        setPastedImages((prev) => {
          if (prev.includes(saved)) return prev;
          if (prev.length >= 6) {
            logUiWarn(tr("单条消息最多附带 6 张图片", "Up to 6 images per message"), {
              source: "UI",
            });
            return prev;
          }
          return [...prev, saved];
        });
      } catch {
        // Already logged & toasted by api.savePastedImage
      }
    }
  }

  return (
    <div className="h-screen w-screen flex flex-col overflow-hidden bg-[var(--bg)] text-[var(--fg)] select-none">
      {/* Top Bar */}
      <header className="h-[44px] shrink-0 flex items-center justify-between px-3.5 border-b border-[var(--border)] bg-[var(--sidebar)]">
        <div className="flex items-center gap-2.5 text-xs">
          <button
            onClick={() => setLeftCollapsed((v) => !v)}
            title={leftCollapsed ? "展开左侧栏" : "折叠左侧栏（宽屏审查）"}
            className="p-1 rounded hover:bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)] transition"
          >
            {leftCollapsed ? (
              <PanelLeftOpen className="w-3.5 h-3.5" />
            ) : (
              <PanelLeftClose className="w-3.5 h-3.5" />
            )}
          </button>
          <div className="flex items-center gap-1.5 font-semibold tracking-tight">
            <LayoutGrid className="w-3.5 h-3.5 text-[var(--primary)]" />
            <span>Agora</span>
          </div>
          {room && (
            <>
              <span className="text-[var(--muted)]">/</span>
              <span className="font-medium">{room.name}</span>
              {room.repo_path && room.base_branch ? (
                <span className="font-mono text-[var(--muted)] px-1.5 py-0.5 rounded bg-[var(--bg)] border border-[var(--border)]">
                  {room.base_branch}
                </span>
              ) : (
                <span className="text-[11px] text-[var(--muted)] px-1.5 py-0.5 rounded bg-[var(--bg)] border border-[var(--border)]">
                  {room.repo_path ? tr("本地目录", "Local Folder") : tr("自由讨论", "Discussion")}
                </span>
              )}
            </>
          )}
          {pendingDecisions.length > 0 && (
            <button
              onClick={() => {
                const first = pendingDecisions[0];
                void handleJumpToMessage(first.id, "decision");
              }}
              className="inline-flex items-center gap-1.5 px-2 py-0.5 rounded-full bg-[#eab308]/15 text-[#eab308] border border-[#eab308]/35 font-medium"
            >
              <span className="w-1.5 h-1.5 rounded-full bg-[#eab308]" />
              <span>{tr(`${pendingDecisions.length} 待处理`, `${pendingDecisions.length} Pending`)}</span>
            </button>
          )}
        </div>

        <div className="flex items-center gap-2 text-xs">
          {room && (
            <>
              {/* 1-Click Room Mode Toggle: Roundtable (All Online) <-> Lead Mode (no duplicate dropdown) */}
              <button
                onClick={() => {
                  if (room.collab_mode === "lead") {
                    updateSettings({ collab_mode: "peer", roundtable_all: true });
                  } else {
                    updateSettings({
                      collab_mode: "lead",
                      lead_agent_id: agents[0]?.id ?? null,
                      roundtable_all: true,
                    });
                  }
                }}
                title={
                  room.collab_mode === "lead"
                    ? tr(
                        "主导规划模式（由第 1 位成员先出派活计划，拖动成员到首位或点星标可换主管）；点击切换为圆桌讨论",
                        "Lead mode (1st member plans first; drag to top or click star to switch Lead). Click to switch to Roundtable.",
                      )
                    : tr(
                        "圆桌讨论模式（默认全员在线并发独立作答，底栏可临时单点某人）；点击切换为主导规划",
                        "Roundtable mode (all online agents reply concurrently; override per message below). Click to switch to Lead mode.",
                      )
                }
                className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border font-medium transition ${
                  room.collab_mode === "lead"
                    ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)]"
                    : "border-[var(--border)] bg-[var(--bg)] text-[var(--fg)] hover:border-[var(--primary)]"
                }`}
              >
                <Star
                  className={`w-3.5 h-3.5 ${
                    room.collab_mode === "lead"
                      ? "text-[var(--primary)] fill-current"
                      : "text-[var(--primary)]"
                  }`}
                />
                <span>
                  {room.collab_mode === "lead"
                    ? tr(
                        `主导 · @${leadAgent?.handle ?? agents[0]?.handle ?? "未指定"}`,
                        `Lead · @${leadAgent?.handle ?? agents[0]?.handle ?? "Unset"}`,
                      )
                    : tr("圆桌讨论", "Roundtable")}
                </span>
              </button>

              {/* Cross-Machine Lock: ONLY shown when the room actually contains remote agents */}
              {agents.some(
                (a) =>
                  typeof a.adapter_config?.node_id === "string" &&
                  a.adapter_config.node_id.trim().length > 0,
              ) && (
                <button
                  onClick={async () => {
                    await api.setRoomLocalOnly(room.id, !room.local_only);
                    await loadSnapshot(room.id);
                  }}
                  title={tr(
                    "当前房间包含远端成员；开启锁定可一键暂停所有跨机派活",
                    "Remote agents exist in this room; lock to pause cross-machine dispatch",
                  )}
                  className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border font-medium transition ${
                    room.local_only
                      ? "border-[#eab308]/60 bg-[#eab308]/15 text-[#eab308]"
                      : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)]"
                  }`}
                >
                  <Lock className="w-3.5 h-3.5" />
                  <span>{room.local_only ? tr("已锁本机", "Local Only") : tr("跨机协作", "Mesh On")}</span>
                </button>
              )}

              {/* Mode-separated 1-click top-bar toggles:
                  - Roundtable (Peer): [Auto-Review] + [Strict Critique]
                  - Lead mode: [Strict Critique] only (Auto-Review hidden, never morphs label) */}
              {room.collab_mode !== "lead" && (() => {
                const autoReviewOn = snapshot?.resolved_policy?.auto_review_enabled ?? true;
                const autoReviewRounds = snapshot?.resolved_policy?.auto_review_rounds ?? 3;
                return (
                  <button
                    type="button"
                    onClick={async () => {
                      const nextOv = {
                        ...(room.policy_overrides ?? {}),
                        auto_review_enabled: !autoReviewOn,
                      };
                      await api.updateRoomPolicyOverrides(room.id, nextOv);
                      await loadSnapshot(room.id);
                    }}
                    title={tr(
                      `改后保底自动复检（仅圆桌模式生效 · 每周期 ${autoReviewRounds} 轮）：成员改完代码未主动 @ 同伴时由引擎保底拉复检；点击一键切换`,
                      `Post-edit auto-review safety net (Roundtable only · ${autoReviewRounds} rounds/cycle). Click to toggle.`,
                    )}
                    className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border font-medium transition ${
                      autoReviewOn
                        ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)]"
                        : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                    }`}
                  >
                    <ShieldCheck className="w-3.5 h-3.5" />
                    <span>{autoReviewOn ? tr("自动复检", "Auto-Review") : tr("复检已关", "Review Off")}</span>
                  </button>
                );
              })()}

              <button
                type="button"
                onClick={async () => {
                  await updateSettings({ anti_sycophancy: !room.anti_sycophancy });
                }}
                title={
                  room.anti_sycophancy
                    ? tr(
                        "严格挑刺风格已开启（所有模式生效）：评审方案/代码时禁止空泛赞美、直接指出硬伤与风险；点击切换为温和语气",
                        "Strict anti-sycophancy critique is ON (all modes). Click to switch to gentle tone.",
                      )
                    : tr(
                        "当前为温和语气（所有模式生效）；点击开启严格挑刺风格（强化反附和、逐条指正风险）",
                        "Gentle critique tone (all modes). Click to enable strict anti-sycophancy critique.",
                      )
                }
                className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border font-medium transition ${
                  room.anti_sycophancy
                    ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)]"
                    : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                }`}
              >
                <Shield className="w-3.5 h-3.5" />
                <span>{room.anti_sycophancy ? tr("严格挑刺", "Strict") : tr("温和语气", "Gentle")}</span>
              </button>

            </>
          )}

          <button
            onClick={() => setGuideModalOpen(true)}
            title={tr("查看成员接入与协作指引", "Agent onboarding & collaboration guide")}
            className="inline-flex items-center gap-1 px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[var(--muted)] hover:text-[var(--fg)] font-medium transition"
          >
            <HelpCircle className="w-3.5 h-3.5" />
            <span>{tr("指引", "Guide")}</span>
          </button>

          <LogStatusButton />

          <button
            type="button"
            onClick={() => {
              setSettingsInitialSection("general");
              setSettingsInitialScope("global");
              setSettingsOpen(true);
            }}
            title={tr("偏好设置与语言切换 (Ctrl+,)", "Settings & Language (Ctrl+,)")}
            className="inline-flex items-center gap-1 px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[var(--muted)] hover:text-[var(--fg)] font-medium transition"
          >
            <Settings className="w-3.5 h-3.5" />
            <span>{tr("设置", "Settings")}</span>
          </button>

          <button
            onClick={() => setRightCollapsed((v) => !v)}
            title={
              rightCollapsed
                ? tr("展开右侧审查栏", "Expand right inspector")
                : tr("折叠右侧审查栏", "Collapse right inspector")
            }
            className={`p-1.5 rounded-md border transition ${
              rightCollapsed
                ? "border-[var(--primary)]/50 bg-[var(--primary)]/10 text-[var(--primary)]"
                : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)] hover:border-[var(--primary)]/50"
            }`}
          >
            {rightCollapsed ? (
              <PanelRightOpen className="w-3.5 h-3.5" />
            ) : (
              <PanelRightClose className="w-3.5 h-3.5" />
            )}
          </button>
        </div>
      </header>

      {/* Main 3-Pane Body */}
      <div className="flex-1 min-h-0 flex">
        {/* Left Sidebar */}
        {!leftCollapsed && (
          <>
            <aside
              style={{ width: leftWidth }}
              className="shrink-0 bg-[var(--sidebar)] flex flex-col justify-between p-2.5 overflow-y-auto scroll-thin"
            >
          <div className="space-y-4">
            <div>
              <div className="flex items-center justify-between text-xs text-[var(--muted)] px-1.5 mb-1.5">
                <span className="font-medium">{tr("工作区", "Workspaces")}</span>
                <button
                  onClick={() => setNewRoomOpen(true)}
                  className="hover:text-[var(--fg)]"
                  title={tr("新建项目工作区", "New workspace")}
                >
                  <Plus className="w-3.5 h-3.5" />
                </button>
              </div>
              <div className="space-y-0.5 text-xs">
                {(boot?.rooms ?? []).map((r) => (
                  <div
                    key={r.id}
                    onClick={() => setActiveRoomId(r.id)}
                    className={`group w-full px-2 py-1.5 rounded-md flex items-center justify-between text-left cursor-pointer transition ${
                      r.id === activeRoomId
                        ? "bg-[var(--card)] border border-[var(--border)] font-medium text-[var(--fg)]"
                        : "text-[var(--muted)] hover:bg-[var(--card)]/50"
                    }`}
                  >
                    <span className="inline-flex items-center gap-1.5 truncate">
                      <Folder className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                      <span className="truncate">{r.name}</span>
                    </span>
                    <span className="inline-flex items-center gap-1 shrink-0">
                      {r.status !== "idle" && (
                        <span className="w-1.5 h-1.5 rounded-full bg-[#eab308]" />
                      )}
                      <button
                        onClick={async (e) => {
                          e.stopPropagation();
                          const ck = `del-room:${r.id}`;
                          if (confirmKey !== ck) {
                            setConfirmKey(ck);
                            return;
                          }
                          setConfirmKey(null);
                          await api.deleteRoom(r.id);
                          if (activeRoomId === r.id) {
                            setActiveRoomId(null);
                            setSnapshot(null);
                          }
                          await loadBootstrap();
                        }}
                        title={
                          confirmKey === `del-room:${r.id}`
                            ? tr("再次点击确认删除工作区", "Click again to confirm deletion")
                            : tr("删除工作区", "Delete workspace")
                        }
                        className={
                          confirmKey === `del-room:${r.id}`
                            ? "inline-flex items-center px-1.5 py-0.5 rounded bg-[#ef4444]/15 text-[#ef4444] text-[10px] font-medium"
                            : "hidden group-hover:inline-flex p-0.5 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[#ef4444]"
                        }
                      >
                        {confirmKey === `del-room:${r.id}` ? (
                          tr("确认?", "Sure?")
                        ) : (
                          <X className="w-3 h-3" />
                        )}
                      </button>
                    </span>
                  </div>
                ))}
              </div>
            </div>

            {room && (
              <div className="space-y-2.5">
                <div className="relative flex items-center justify-between text-xs text-[var(--muted)] px-1.5 font-medium" data-popover>
                  <span>{tr(`协作成员 (${agents.length})`, `Agents (${agents.length})`)}</span>
                  <div className="flex items-center gap-1.5">
                    <button
                      onClick={() => void rescanLocalTools()}
                      className="hover:text-[var(--fg)] transition"
                      title={tr("重新扫描本机可用的 CLI 与外部 GUI IDE", "Rescan local CLI tools & GUI IDEs")}
                    >
                      <RefreshCw className="w-3.5 h-3.5" />
                    </button>
                    <button
                      onClick={() => setScanHelpOpen((v) => !v)}
                      onMouseEnter={() => setScanHelpOpen(true)}
                      onMouseLeave={() => setScanHelpOpen(false)}
                      className="hover:text-[var(--fg)] transition"
                      title={tr("说明", "Info")}
                    >
                      <HelpCircle className="w-3.5 h-3.5" />
                    </button>
                    <button
                      onClick={() => setAddAgentOpen(true)}
                      className="hover:text-[var(--fg)] transition"
                      title={tr("手动添加远端节点或 API 成员", "Add remote node or API agent")}
                    >
                      <Plus className="w-3.5 h-3.5" />
                    </button>
                  </div>
                  {scanHelpOpen && (
                    <div className="absolute right-0 top-6 z-30 w-52 p-2 rounded-lg border border-[var(--border)] bg-[var(--card)] text-[11px] font-normal text-[var(--muted)] shadow-lg leading-relaxed">
                      {tr(
                        "点刷新自动扫描本机已安装的 CLI 与外部 GUI IDE；新装工具后刷新即可一键接入。",
                        "Click refresh to scan installed local CLIs and GUI IDEs for one-click onboarding.",
                      )}
                    </div>
                  )}
                </div>

                <div className="space-y-1.5 text-xs">
                  {agents.length === 0 ? (
                    <div className="p-2.5 rounded-lg border border-dashed border-[var(--border)] text-[var(--muted)] leading-relaxed">
                      {tr(
                        "当前房间暂无成员。点右上角刷新扫描本机 CLI / GUI IDE，或点 + 添加 API 成员。",
                        "No agents in this workspace yet. Click Refresh to scan local CLI/IDEs or + to add an API agent.",
                      )}
                    </div>
                  ) : (
                    agents.map((a: Agent) => {
                      const mcpStates = snapshot?.mcp_states ?? {};
                      const isGui = a.adapter_type === "mcp_client";
                      const guiState = isGui ? (mcpStates[a.handle] ?? "offline") : "ready";
                      const matchedGuiIde = isGui
                        ? (guiIdeById.get(a.handle.toLowerCase()) ?? null)
                        : null;
                      const pathStale =
                        isGui &&
                        matchedGuiIde !== null &&
                        matchedGuiIde.detected &&
                        matchedGuiIde.path_stale === true;
                      const needsMcpInject =
                        isGui &&
                        matchedGuiIde !== null &&
                        matchedGuiIde.detected &&
                        (!matchedGuiIde.already_injected || pathStale);
                      const guiOnline = !isGui || guiState === "listening" || guiState === "working";
                      const remoteNodeId =
                        typeof a.adapter_config?.node_id === "string"
                          ? a.adapter_config.node_id
                          : "";
                      const remoteOnline =
                        !remoteNodeId ||
                        (meshInfo?.nodes ?? []).some((n) => n.node_id === remoteNodeId && n.online);
                      const isBusy =
                        (isGui && guiState === "working") ||
                        (!isGui && (a.status === "working" || a.status === "thinking"));
                      const isReady = guiOnline && remoteOnline;
                      const isLocalCli =
                        !isGui && a.adapter_type !== "http_openai" && !remoteNodeId;

                      return (
                        <div
                          key={a.id}
                          data-agent-card-id={a.id}
                          onPointerDown={(e) => {
                            if (e.button !== 0 || agents.length < 2) return;
                            // Ignore pointerdown on inner action buttons (write-mode toggle, inject, remove)
                            if ((e.target as HTMLElement | null)?.closest("button")) return;
                            const startY = e.clientY;
                            const sourceId = a.id;
                            let started = false;
                            let overId: string | null = null;

                            const onMove = (ev: PointerEvent) => {
                              if (!started) {
                                if (Math.abs(ev.clientY - startY) < 6) return;
                                started = true;
                                setDraggingAgentId(sourceId);
                                document.body.style.cursor = "grabbing";
                              }
                              const els = document.elementsFromPoint(ev.clientX, ev.clientY);
                              let hit: string | null = null;
                              for (const el of els) {
                                const card = (el as HTMLElement).closest?.("[data-agent-card-id]") as HTMLElement | null;
                                if (card?.dataset.agentCardId) {
                                  hit = card.dataset.agentCardId;
                                  break;
                                }
                              }
                              const nextOver = hit && hit !== sourceId ? hit : null;
                              if (nextOver !== overId) {
                                overId = nextOver;
                                setDragOverAgentId(nextOver);
                              }
                            };

                            const onUp = () => {
                              window.removeEventListener("pointermove", onMove);
                              window.removeEventListener("pointerup", onUp);
                              window.removeEventListener("pointercancel", onUp);
                              document.body.style.cursor = "";
                              setDraggingAgentId(null);
                              setDragOverAgentId(null);
                              if (!started) return;
                              suppressAgentClickRef.current = true;
                              window.setTimeout(() => {
                                suppressAgentClickRef.current = false;
                              }, 80);
                              if (!overId || overId === sourceId) return;
                              const ids = agents.map((x) => x.id);
                              const from = ids.indexOf(sourceId);
                              const to = ids.indexOf(overId);
                              if (from === -1 || to === -1) return;
                              ids.splice(from, 1);
                              ids.splice(to, 0, sourceId);
                              void api
                                .reorderAgents(room.id, ids)
                                .then(() => loadSnapshot(room.id));
                            };

                            window.addEventListener("pointermove", onMove);
                            window.addEventListener("pointerup", onUp);
                            window.addEventListener("pointercancel", onUp);
                          }}
                          onClick={() => {
                            if (suppressAgentClickRef.current) return;
                            toggleMention(a.handle);
                          }}
                          title={
                            hasMention(input, a.handle)
                              ? tr("点击取消 @ · 按住上下拖动排序（第 1 位即主导成员）", "Click to unmention · Drag up/down to reorder (1st is Lead)")
                              : tr("点击 @ 提及 · 按住上下拖动排序（第 1 位即主导模式的主导成员）", "Click to @mention · Drag up/down to reorder (1st is Lead in Lead mode)")
                          }
                          className={`group p-2 rounded-lg border cursor-grab active:cursor-grabbing flex items-center gap-2 select-none ${
                            draggingAgentId === a.id
                              ? "opacity-60 border-[var(--primary)] bg-[var(--card)]"
                              : dragOverAgentId === a.id
                                ? "border-[var(--primary)] border-dashed bg-[var(--primary)]/15"
                                : hasMention(input, a.handle)
                                  ? "border-[var(--primary)] bg-[var(--primary)]/10"
                                  : "border-[var(--border)] bg-[var(--card)] hover:border-[var(--fg)]/25"
                          }`}
                        >
                          <div className="w-6 h-6 rounded-md bg-[var(--bg)] border border-[var(--border)] flex items-center justify-center text-[11px] font-semibold tracking-tight shrink-0">
                            {initials(a.handle)}
                          </div>
                          <div className="min-w-0 flex-1">
                            <div className="flex items-center gap-1.5">
                              <span className="font-medium truncate">@{a.handle}</span>
                              <span
                                className={`px-1 py-0.2 rounded border text-[9px] font-medium shrink-0 ${agentKindBadge(a).cls}`}
                              >
                                {agentKindBadge(a).label}
                              </span>
                              {room.collab_mode === "lead" &&
                                (room.lead_agent_id === a.id ||
                                  (!room.lead_agent_id && leadAgent?.id === a.id)) && (
                                  <span
                                    title={tr("当前主导成员（先出派活计划）", "Active Lead (plans first)")}
                                    className="shrink-0"
                                  >
                                    <Star className="w-3 h-3 text-[var(--primary)] fill-current" />
                                  </span>
                                )}
                              {(room.anti_sycophancy || a.adapter_config?.strict_review === true) && (
                                <span title="已开启严格审查" className="shrink-0">
                                  <Shield className="w-3 h-3 text-[var(--primary)]" />
                                </span>
                              )}
                            </div>
                            <div className="text-[var(--muted)] truncate">
                              {isGui ? (
                                guiState === "listening" ? (
                                  tr("值班监听中", "Listening")
                                ) : guiState === "working" ? (
                                  tr("处理任务中", "Working")
                                ) : pathStale ? (
                                  <span className="text-[#eab308]">
                                    {tr("MCP 路径已变更", "MCP Path Stale")}
                                  </span>
                                ) : needsMcpInject ? (
                                  <span className="text-[#eab308]">
                                    {tr("未注入 MCP", "MCP Not Injected")}
                                  </span>
                                ) : guiState === "connected" ? (
                                  <span className="text-[var(--primary)]">
                                    {tr("已连通 · 待值班", "Connected · Idle")}
                                  </span>
                                ) : matchedGuiIde?.already_injected ? (
                                  tr("待在 IDE 开启", "Enable in IDE")
                                ) : (
                                  tr("待唤醒", "Standby")
                                )
                              ) : a.adapter_type === "http_openai" ? (
                                <button
                                  type="button"
                                  data-popover
                                  onPointerDown={(e) => e.stopPropagation()}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    openModelPopoverForAgent(a.id, e.currentTarget);
                                  }}
                                  title={tr("点击切换模型（保留当前上下文）", "Click to switch model (preserves context)")}
                                  className="inline-flex items-center gap-0.5 max-w-full hover:text-[var(--primary)] hover:underline text-left truncate"
                                >
                                  <span className="truncate">
                                    {a.model || tr("默认模型", "Default")}
                                  </span>
                                  <ChevronDown className="w-2.5 h-2.5 shrink-0 opacity-70" />
                                </button>
                              ) : (
                                <div className="flex items-center gap-1 min-w-0">
                                  {isLocalCli ? (
                                    <button
                                      type="button"
                                      onPointerDown={(e) => e.stopPropagation()}
                                      onClick={async (e) => {
                                        e.stopPropagation();
                                        const nextMode: WriteMode =
                                          a.write_mode === "worktree" ? "direct" : "worktree";
                                        await api.setAgentWriteMode(room.id, a.id, nextMode);
                                        await loadSnapshot(room.id);
                                      }}
                                      title="点击切换：主目录直连协同（推荐）⇄ Worktree 隔离分支"
                                      className="hover:text-[var(--primary)] hover:underline text-left shrink-0"
                                    >
                                      {a.write_mode === "worktree"
                                        ? "Worktree"
                                        : a.write_mode === "read_only"
                                          ? "只读"
                                          : "主目录"}
                                    </button>
                                  ) : (
                                    <span className="shrink-0">
                                      {a.write_mode === "worktree"
                                        ? "Worktree"
                                        : a.write_mode === "read_only"
                                          ? "只读"
                                          : "主目录"}
                                    </span>
                                  )}
                                  <span className="opacity-45 shrink-0">·</span>
                                  <button
                                    type="button"
                                    data-popover
                                    onPointerDown={(e) => e.stopPropagation()}
                                    onClick={(e) => {
                                      e.stopPropagation();
                                      openModelPopoverForAgent(a.id, e.currentTarget);
                                    }}
                                    title={tr(
                                      `当前模型：${a.model ?? "跟随引擎默认"}${a.reasoning ? ` · 推理 ${a.reasoning}` : ""}（点击切换，保留当前上下文）`,
                                      `Model: ${a.model ?? "Default"}${a.reasoning ? ` · ${a.reasoning}` : ""} (click to switch)`,
                                    )}
                                    className={`inline-flex items-center gap-0.5 min-w-0 truncate hover:text-[var(--primary)] hover:underline text-left ${
                                      a.model ? "text-[var(--fg)]/80" : ""
                                    }`}
                                  >
                                    <span className="truncate">
                                      {a.model
                                        ? a.model.replace(/^(anthropic|openai|deepseek)\//, "")
                                        : tr("默认模型", "Default")}
                                    </span>
                                    <ChevronDown className="w-2.5 h-2.5 shrink-0 opacity-70" />
                                  </button>
                                </div>
                              )}
                            </div>
                          </div>
                          <div className="flex items-center gap-1 shrink-0">
                            {needsMcpInject && matchedGuiIde && (
                              <button
                                onClick={async (e) => {
                                  e.stopPropagation();
                                  try {
                                    const msg = await api.injectGuiIde(matchedGuiIde.id, room.id);
                                    logUiSuccess(`${msg}（请在对应 IDE 刷新/重启 MCP 后生效）`, {
                                      source: "MCP",
                                    });
                                    setGuiIdes(await api.detectGuiIdes());
                                    await loadSnapshot(room.id);
                                  } catch {
                                    // Logged by api.injectGuiIde
                                  }
                                }}
                                title={
                                  pathStale
                                    ? `主程序路径已变更（旧配置: ${matchedGuiIde.configured_command ?? "未知"}），点击一键更新`
                                    : `一键注入 Agora MCP 到 ${matchedGuiIde.display_name}（${matchedGuiIde.config_path}）`
                                }
                                className="p-0.5 rounded bg-[#eab308]/15 text-[#eab308] hover:bg-[#eab308]/25 transition"
                              >
                                <Plug className="w-3 h-3" />
                              </button>
                            )}
                            <div className="hidden group-hover:flex items-center gap-0.5">
                              {(() => {
                                const memberStrict = a.adapter_config?.strict_review === true;
                                return (
                                  <button
                                    type="button"
                                    onPointerDown={(e) => e.stopPropagation()}
                                    onClick={async (e) => {
                                      e.stopPropagation();
                                      try {
                                        await api.setAgentStrictReview(
                                          room.id,
                                          a.id,
                                          !memberStrict,
                                        );
                                        await loadSnapshot(room.id);
                                      } catch {
                                        // Logged by api.setAgentStrictReview
                                      }
                                    }}
                                    title={
                                      room.anti_sycophancy
                                        ? memberStrict
                                          ? tr(
                                              "已为该成员单独开启严格挑刺（当前房间总开关也已开）",
                                              "Individual strict critique enabled (room toggle is also on)",
                                            )
                                          : tr(
                                              "当前房间总开关已开启严格挑刺；点击可单独标记该成员（关闭房间总开关后生效）",
                                              "Room strict toggle is on; click to pre-enable for this member",
                                            )
                                        : memberStrict
                                          ? tr(
                                              "已单独开启严格挑刺（点击关闭）",
                                              "Individual strict critique on (click to turn off)",
                                            )
                                          : tr(
                                              "点击单独为该成员开启严格挑刺",
                                              "Click to enable strict critique for this member only",
                                            )
                                    }
                                    className={`p-0.5 rounded hover:bg-[var(--bg)] ${
                                      memberStrict
                                        ? "text-[var(--primary)] bg-[var(--primary)]/12"
                                        : "text-[var(--muted)] hover:text-[var(--primary)]"
                                    }`}
                                  >
                                    <Shield className="w-3 h-3" />
                                  </button>
                                );
                              })()}
                              {!isGui && (
                                <button
                                  type="button"
                                  data-popover
                                  onPointerDown={(e) => e.stopPropagation()}
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    openModelPopoverForAgent(a.id, e.currentTarget);
                                  }}
                                  title={tr("配置模型与推理强度（保留当前上下文）", "Configure model & reasoning (preserves context)")}
                                  className="p-0.5 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--primary)]"
                                >
                                  <SlidersHorizontal className="w-3 h-3" />
                                </button>
                              )}
                              {(() => {
                                const acpPreset = nativeAcpPresetFor(a);
                                if (!acpPreset) return null;
                                return (
                                  <button
                                    onPointerDown={(e) => e.stopPropagation()}
                                    onClick={async (e) => {
                                      e.stopPropagation();
                                      await api.switchAgentToAcp(room.id, a.id, acpPreset);
                                      await loadSnapshot(room.id);
                                      logUiSuccess(
                                        tr(
                                          `@${a.handle} 已原地升级为 ACP 长连接（零冷启动）`,
                                          `@${a.handle} upgraded in-place to ACP persistent connection`,
                                        ),
                                        { source: "Hub" },
                                      );
                                    }}
                                    title={tr(
                                      `原地升级 @${a.handle} 为 ACP 长连接（零冷启动 · 秒级打断）`,
                                      `Upgrade @${a.handle} in-place to ACP persistent connection`,
                                    )}
                                    className="p-0.5 rounded hover:bg-[var(--bg)] text-[#0f766e] dark:text-[#2dd4bf]"
                                  >
                                    <Zap className="w-3 h-3" />
                                  </button>
                                );
                              })()}
                              {room.collab_mode === "lead" &&
                                room.lead_agent_id !== a.id &&
                                !(leadAgent?.id === a.id && !room.lead_agent_id) && (
                                  <button
                                    onPointerDown={(e) => e.stopPropagation()}
                                    onClick={async (e) => {
                                      e.stopPropagation();
                                      // Promoting to Lead moves the member to rank #1 so drag order and Lead stay 100% synced.
                                      const reordered = [
                                        a.id,
                                        ...agents.filter((x) => x.id !== a.id).map((x) => x.id),
                                      ];
                                      await api.reorderAgents(room.id, reordered);
                                      await loadSnapshot(room.id);
                                    }}
                                    title={tr(
                                      `将 @${a.handle} 置顶并设为主导成员`,
                                      `Move @${a.handle} to top as Lead`,
                                    )}
                                    className="p-0.5 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--primary)]"
                                  >
                                    <Star className="w-3 h-3" />
                                  </button>
                                )}
                              {isGui && !needsMcpInject && (
                                <button
                                  onClick={async (e) => {
                                    e.stopPropagation();
                                    if (matchedGuiIde && matchedGuiIde.detected) {
                                      try {
                                        const msg = await api.injectGuiIde(
                                          matchedGuiIde.id,
                                          room.id,
                                        );
                                        logUiSuccess(
                                          `${msg}（如更换了安装目录，请在 IDE 刷新/重启 MCP）`,
                                          { source: "MCP" },
                                        );
                                        setGuiIdes(await api.detectGuiIdes());
                                        await loadSnapshot(room.id);
                                      } catch {
                                        // Logged by api.injectGuiIde
                                      }
                                    } else {
                                      await copyIdeMcpConfig(a.handle);
                                    }
                                  }}
                                  title={
                                    matchedGuiIde && matchedGuiIde.detected
                                      ? `重新注入 / 更新 Agora MCP 配置（${matchedGuiIde.config_path}）`
                                      : `复制 @${a.handle} 的 Agora MCP JSON 配置`
                                  }
                                  className="p-0.5 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--primary)]"
                                >
                                  <Plug className="w-3 h-3" />
                                </button>
                              )}
                              {isGui && (
                                <button
                                  onClick={(e) => {
                                    e.stopPropagation();
                                    copyIdeWakeupPrompt(a.handle);
                                  }}
                                  title="复制持续值班指令"
                                  className="p-0.5 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--primary)]"
                                >
                                  <Copy className="w-3 h-3" />
                                </button>
                              )}
                              <button
                                onClick={async (e) => {
                                  e.stopPropagation();
                                  const ck = `del-agent:${a.id}`;
                                  if (confirmKey !== ck) {
                                    setConfirmKey(ck);
                                    return;
                                  }
                                  setConfirmKey(null);
                                  await api.removeAgent(room.id, a.id);
                                  await loadSnapshot(room.id);
                                }}
                                title={confirmKey === `del-agent:${a.id}` ? "再次点击确认移出房间" : "移出房间"}
                                className={
                                  confirmKey === `del-agent:${a.id}`
                                    ? "px-1.5 py-0.5 rounded bg-[#ef4444]/15 text-[#ef4444] text-[10px] font-medium"
                                    : "p-0.5 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[#ef4444]"
                                }
                              >
                                {confirmKey === `del-agent:${a.id}` ? "确认?" : <X className="w-3 h-3" />}
                              </button>
                            </div>
                            <span
                              title={
                                isBusy
                                  ? "处理任务中"
                                  : isReady
                                    ? isGui
                                      ? "值班监听中（秒级响应）"
                                      : "就绪"
                                    : isGui && guiState === "connected"
                                      ? "连接器已连通，等待复制并发送值班指令"
                                      : "待唤醒"
                              }
                              className={`w-1.5 h-1.5 rounded-full ${
                                isBusy
                                  ? "bg-[#eab308] animate-pulse"
                                  : isReady
                                    ? "bg-[#22c55e]"
                                    : isGui && guiState === "connected"
                                      ? "bg-[var(--primary)]"
                                      : "bg-[var(--muted)]/40"
                              }`}
                            />
                          </div>
                        </div>
                      );
                    })
                  )}
                </div>

                {/* Compact detected local CLI & GUI IDEs available to join/inject */}
                {(() => {
                  const joinedHandles = new Set(agents.map((a) => a.handle.toLowerCase()));
                  const joinedEngines = new Set<string>();
                  const joinedFamilies = new Set<string>();
                  for (const a of agents) {
                    if (a.adapter_type === "cli_hermes") {
                      joinedEngines.add("hermes");
                      joinedFamilies.add("hermes");
                    }
                    const preset = a.adapter_config?.preset;
                    if (typeof preset === "string") {
                      joinedEngines.add(preset.toLowerCase());
                      joinedFamilies.add(engineFamily(preset));
                    }
                    const harness = a.capabilities?.harness;
                    if (typeof harness === "string") {
                      joinedEngines.add(harness.toLowerCase());
                      joinedFamilies.add(engineFamily(harness));
                    }
                  }
                  const availClis = harnesses.filter(
                    (h) =>
                      h.available &&
                      !joinedHandles.has(h.id.toLowerCase()) &&
                      !joinedEngines.has(h.id.toLowerCase()) &&
                      !joinedFamilies.has(engineFamily(h.id)),
                  );
                  const availIdes = guiIdes.filter(
                    (i) => i.detected && !joinedHandles.has(i.id.toLowerCase()),
                  );
                  const totalAvail = availClis.length + availIdes.length;
                  if (totalAvail === 0) return null;
                  return (
                    <div className="pt-2 border-t border-[var(--border)]/70 space-y-1.5">
                      <div className="flex items-center justify-between px-1.5 text-[11px] text-[var(--muted)]">
                        <span>可接入 ({totalAvail})</span>
                        {availIdes.length > 0 && (
                          <button
                            onClick={async () => {
                              try {
                                const names = await api.injectAllGuiIdes(room.id);
                                if (names.length > 0) {
                                  logUiSuccess(`已全部注入：${names.join("、")}`, {
                                    source: "MCP",
                                  });
                                } else {
                                  logUiWarn("没有可注入的 GUI IDE", { source: "MCP" });
                                }
                                setGuiIdes(await api.detectGuiIdes());
                                await loadSnapshot(room.id);
                              } catch {
                                // Already logged & toasted by api.injectAllGuiIdes
                              }
                            }}
                            className="text-[var(--primary)] hover:underline font-medium"
                          >
                            全部注入
                          </button>
                        )}
                      </div>
                      <div className="space-y-1 text-xs">
                        {availClis.map((cli) => (
                          <div
                            key={cli.id}
                            className="px-2 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)]/70 flex items-center justify-between gap-1.5"
                          >
                            <div className="flex items-center gap-1.5 min-w-0">
                              <span className="truncate font-medium">{cli.display_name}</span>
                              {cli.transport === "acp" || cli.adapter_type === "cli_acp" ? (
                                <span className="px-1 rounded border text-[9px] font-medium bg-[#0d9488]/15 text-[#0f766e] dark:text-[#2dd4bf] border-[#0d9488]/35 shrink-0">
                                  ACP
                                </span>
                              ) : (
                                <span className="px-1 rounded border text-[9px] font-medium bg-[#22c55e]/15 text-[#22c55e] border-[#22c55e]/35 shrink-0">
                                  CLI
                                </span>
                              )}
                            </div>
                            <button
                              onClick={async () => {
                                const resolvedAdapter =
                                  cli.adapter_type ||
                                  (cli.id === "hermes" ? "cli_hermes" : "cli_generic");
                                await api.addAgent({
                                  id: crypto.randomUUID(),
                                  room_id: room.id,
                                  handle: cli.id,
                                  display_name: cli.display_name,
                                  adapter_type: resolvedAdapter,
                                  model: null,
                                  reasoning: null,
                                  write_mode: "direct",
                                  system_prompt: "",
                                  external_session_id: null,
                                  adapter_config:
                                    resolvedAdapter === "cli_hermes"
                                      ? { bin_path: cli.bin_path, session_source: "tool" }
                                      : { preset: cli.id, bin_path: cli.bin_path },
                                  capabilities: {
                                    kind: resolvedAdapter === "cli_acp" ? "acp" : "cli",
                                    harness: cli.id,
                                  },
                                  status: "idle",
                                });
                                await loadSnapshot(room.id);
                              }}
                              className="px-2 py-0.5 rounded bg-[var(--primary)] text-white text-[11px] shrink-0 hover:opacity-90"
                            >
                              {tr("加入", "Add")}
                            </button>
                          </div>
                        ))}
                        {availIdes.map((ide) => (
                          <div
                            key={ide.id}
                            title={
                              ide.path_stale
                                ? tr(
                                    `MCP 路径已变更（旧配置: ${ide.configured_command ?? "未知"}），点击更新并加入`,
                                    `MCP binary path changed (was: ${ide.configured_command ?? "unknown"}). Click to update & add.`,
                                  )
                                : tr(`配置文件: ${ide.config_path}`, `Config: ${ide.config_path}`)
                            }
                            className="px-2 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)]/70 flex items-center justify-between gap-1.5"
                          >
                            <div className="flex items-center gap-1.5 min-w-0">
                              <span className="truncate font-medium">{ide.display_name}</span>
                              <span className="px-1 rounded border text-[9px] font-medium bg-[#8b5cf6]/15 text-[#a78bfa] border-[#8b5cf6]/35 shrink-0">
                                GUI
                              </span>
                            </div>
                            <button
                              onClick={async () => {
                                try {
                                  const msg = await api.injectGuiIde(ide.id, room.id);
                                  logUiSuccess(msg, { source: "MCP" });
                                  setGuiIdes(await api.detectGuiIdes());
                                  await loadSnapshot(room.id);
                                } catch {
                                  // Already logged & toasted by api.injectGuiIde
                                }
                              }}
                              className="px-2 py-0.5 rounded bg-[var(--primary)] text-white text-[11px] shrink-0 hover:opacity-90"
                            >
                              {ide.path_stale
                                ? tr("更新", "Update")
                                : ide.already_injected
                                  ? tr("加入", "Add")
                                  : tr("注入", "Inject")}
                            </button>
                          </div>
                        ))}
                      </div>
                    </div>
                  );
                })()}
              </div>
            )}
          </div>

          <div
            title={tr(`本地桥接通道: ${boot?.pipe_name ?? ""}`, `Local IPC: ${boot?.pipe_name ?? ""}`)}
            className="px-2.5 py-2 rounded-lg border border-[var(--border)] bg-[var(--bg)]/60 text-[11px] flex items-center justify-between gap-2 text-[var(--muted)]"
          >
            <span className="inline-flex items-center gap-1.5 truncate font-medium text-[var(--fg)]/85">
              <span className="w-1.5 h-1.5 rounded-full bg-[#22c55e] shrink-0" />
              <span className="truncate">{meshInfo?.self_node.node_name ?? tr("本机节点", "Local Node")}</span>
            </span>
            <span className="shrink-0 tabular-nums">
              {(meshInfo?.nodes.length ?? 0) > 0
                ? tr(`${meshInfo!.nodes.length} 跨机`, `${meshInfo!.nodes.length} Mesh`)
                : tr("单机", "Local")}
            </span>
          </div>
        </aside>
            <div
              onMouseDown={(e) => startResize("left", e.clientX)}
              onDoubleClick={() => setLeftWidth(232)}
              title={tr("拖动调整宽度 · 双击恢复默认", "Drag to resize · Double-click to reset")}
              className="relative w-[1px] shrink-0 bg-[var(--border)] cursor-col-resize group z-20"
            >
              <div className="absolute inset-y-0 -left-[4px] -right-[4px] group-hover:bg-[var(--primary)]/25 transition-colors" />
            </div>
          </>
        )}

        {/* Center Group-Chat Area */}
        <main className="flex-1 min-w-0 flex flex-col bg-[var(--bg)]">
          {/* Pipeline Status Strip */}
          <div className="h-[38px] shrink-0 px-3.5 border-b border-[var(--border)] bg-[var(--card)]/50 flex items-center justify-between text-xs">
            <div className="flex items-center gap-2 truncate text-[var(--muted)]">
              <span>{tr("流转", "Flow")}</span>
              {agents.map((a, idx) => (
                <span key={a.id} className="inline-flex items-center gap-1.5">
                  {idx > 0 && <span className="text-[var(--border)]">/</span>}
                  <span
                    className={
                      isAgentBusy(a, mcpStates)
                        ? "px-1.5 py-0.5 rounded bg-[#eab308]/15 text-[#eab308] font-medium"
                        : ""
                    }
                  >
                    @{a.handle}
                  </span>
                </span>
              ))}
            </div>
            <div className="flex items-center gap-1.5 shrink-0">
              {room && (
                <button
                  onClick={() => void handleDistillSkill("")}
                  disabled={distillingSkillRoomId === room.id}
                  title={
                    primarySidebarAiAgent
                      ? tr(
                          `由左侧首位可用成员 @${primarySidebarAiAgent.handle} 从多轮对话提炼全员共享 Skill（支持 /skill 指令）`,
                          `Distill shared Skill using top sidebar agent @${primarySidebarAiAgent.handle} (supports /skill)`,
                        )
                      : tr("从当前对话提炼全员共享 Skill（支持 /skill 指令）", "Distill shared Skill from chat (supports /skill)")
                  }
                  className="inline-flex items-center gap-1 px-2 py-0.5 rounded text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)] transition disabled:opacity-50 disabled:cursor-wait"
                >
                  <Sparkles className={`w-3 h-3 ${distillingSkillRoomId === room.id ? "animate-pulse text-[var(--primary)]" : ""}`} />
                  <span>
                    {distillingSkillRoomId === room.id
                      ? tr("提炼中...", "Distilling...")
                      : tr("提炼 Skill", "Skill")}
                  </span>
                </button>
              )}
              {room && (
                <button
                  onClick={() => void handleCompact("")}
                  disabled={compactingRoomId === room.id}
                  title="将当前对话历史压缩为结构化摘要（不删除历史原文，支持 /compact 指令）"
                  className="inline-flex items-center px-2 py-0.5 rounded text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)] transition disabled:opacity-50 disabled:cursor-wait"
                >
                  {compactingRoomId === room.id
                    ? tr("压缩中...", "Compacting...")
                    : tr("压缩", "Compact")}
                </button>
              )}
              {room && (
                <div className="relative" data-popover>
                  <button
                    onClick={() => {
                      if (!contextMenuOpen) {
                        setDraftPinned(room.pinned_context ?? "");
                        setDraftCompactSummary(room.compact_summary ?? "");
                        setDraftSummary(room.rolling_summary ?? "");
                        setDraftColdLimit(room.cold_start_context_limit ?? 8);
                        setDraftRunBudgetSecs(room.run_budget_secs ?? 1800);
                      }
                      setContextMenuOpen((v) => !v);
                    }}
                    title="透明查看/编辑房间钉选背景、自动主线纪要，以及新成员冷启动上下文条数"
                    className={`inline-flex items-center gap-1 px-2 py-0.5 rounded transition ${
                      contextMenuOpen || (room.pinned_context ?? "").trim().length > 0
                        ? "bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                        : "text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)]"
                    }`}
                  >
                    <BookOpen className="w-3 h-3" />
                    <span>{tr("背景纪要", "Context")}</span>
                    {(room.pinned_context ?? "").trim().length > 0 && (
                      <span className="w-1.5 h-1.5 rounded-full bg-[var(--primary)]" />
                    )}
                  </button>
                  {contextMenuOpen && (
                    <div
                      style={{
                        width: ctxSize.w,
                        height: ctxSize.h,
                        maxWidth: "calc(100vw - 2rem)",
                        maxHeight: "calc(100vh - 7rem)",
                      }}
                      className="absolute right-0 top-8 z-40 p-3 rounded-xl border border-[var(--border)] bg-[var(--card)] shadow-2xl flex flex-col gap-3 text-xs select-none"
                    >
                      {/* Invisible edge hit zones for smooth resizing (left / bottom / bottom-left corner) */}
                      <div
                        onMouseDown={(e) => {
                          e.preventDefault();
                          startContextResize("left", e.clientX, e.clientY);
                        }}
                        title="拖动左边缘调整宽度"
                        className="absolute left-0 top-2 bottom-3 w-1.5 cursor-ew-resize hover:bg-[var(--primary)]/20 rounded-l-xl transition-colors"
                      />
                      <div
                        onMouseDown={(e) => {
                          e.preventDefault();
                          startContextResize("bottom", e.clientX, e.clientY);
                        }}
                        title="拖动下边缘调整高度"
                        className="absolute left-3 right-2 bottom-0 h-1.5 cursor-ns-resize hover:bg-[var(--primary)]/20 rounded-b-xl transition-colors"
                      />
                      <div
                        onMouseDown={(e) => {
                          e.preventDefault();
                          startContextResize("bottom-left", e.clientX, e.clientY);
                        }}
                        onDoubleClick={() => setCtxSize({ w: 460, h: 540 })}
                        title="拖动左下角调整窗口大小 · 双击恢复默认"
                        className="absolute left-0 bottom-0 w-4 h-4 cursor-nesw-resize flex items-end justify-start p-1 text-[var(--muted)]/60 hover:text-[var(--primary)] transition-colors"
                      >
                        <svg viewBox="0 0 10 10" className="w-2.5 h-2.5" aria-hidden="true">
                          <path
                            d="M1 1 L9 9 M1 5 L5 9"
                            stroke="currentColor"
                            strokeWidth="1.2"
                            strokeLinecap="round"
                          />
                        </svg>
                      </div>

                      <div className="flex items-center justify-between shrink-0">
                        <div className="flex items-center gap-2 min-w-0">
                          <span className="font-semibold text-[var(--fg)] truncate">
                            {tr("房间背景与新成员上下文配置", "Room Context & New Agent Settings")}
                          </span>
                          <span className="text-[10px] text-[var(--muted)]/75 shrink-0">
                            {tr("可拖拽左下角缩放", "Drag bottom-left to resize")}
                          </span>
                        </div>
                        <button
                          onClick={() => setContextMenuOpen(false)}
                          className="p-0.5 rounded text-[var(--muted)] hover:text-[var(--fg)] shrink-0"
                        >
                          <X className="w-3.5 h-3.5" />
                        </button>
                      </div>

                      <div className="flex-1 min-h-0 flex flex-col gap-3 overflow-y-auto scroll-thin select-text">
                        <div className="flex-1 min-h-[84px] flex flex-col gap-1">
                          <div className="flex items-center justify-between text-[11px] text-[var(--muted)] shrink-0">
                            <span className="font-medium text-[var(--fg)]">
                              {tr(
                                "房间铁律 / 硬约束（永不被覆盖，跨压缩常驻）",
                                "Room Iron Rules (permanent constraints across /compact)",
                              )}
                            </span>
                            {draftPinned.trim() && (
                              <button
                                type="button"
                                onClick={() => setDraftPinned("")}
                                className="hover:text-[#ef4444]"
                              >
                                {tr("清空", "Clear")}
                              </button>
                            )}
                          </div>
                          <textarea
                            value={draftPinned}
                            onChange={(e) => setDraftPinned(e.target.value)}
                            placeholder={tr(
                              "例如：- 绝不 taskkill 运行中的 exe；- 打包必用 npx tauri build --no-bundle...",
                              "e.g., - Never break existing SQLite schemas; - Always verify build artifacts...",
                            )}
                            className="flex-1 min-h-[58px] w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[11px] leading-relaxed resize-none overflow-y-auto scroll-thin focus:outline-none focus:border-[var(--primary)]"
                          />
                        </div>

                        {(room.compact_summary?.trim() || draftCompactSummary.trim()) && (
                          <div className="flex-1 min-h-[82px] flex flex-col gap-1">
                            <div className="flex items-center justify-between text-[11px] text-[var(--muted)] shrink-0">
                              <span className="font-medium text-[var(--fg)]">
                                {tr(
                                  "压缩归档记忆（/compact 生成，压缩点前已封存）",
                                  "Archived Compact Summary (from /compact)",
                                )}
                              </span>
                              {draftCompactSummary.trim() && (
                                <button
                                  type="button"
                                  onClick={() => setDraftCompactSummary("")}
                                  className="hover:text-[#ef4444]"
                                >
                                  {tr("清空", "Clear")}
                                </button>
                              )}
                            </div>
                            <textarea
                              value={draftCompactSummary}
                              onChange={(e) => setDraftCompactSummary(e.target.value)}
                              className="flex-1 min-h-[60px] w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[11px] font-mono leading-relaxed resize-none overflow-y-auto scroll-thin focus:outline-none focus:border-[var(--primary)]"
                            />
                          </div>
                        )}

                        <div className="flex-[1.35] min-h-[104px] flex flex-col gap-1">
                          <div className="flex items-center justify-between gap-2 text-[11px] text-[var(--muted)] shrink-0">
                            <div className="flex items-center gap-1.5 min-w-0">
                              <span className="font-medium text-[var(--fg)] shrink-0">
                                {tr("AI 动态背景纪要", "AI Rolling Context")}
                              </span>
                              {primarySidebarAiAgent && (
                                <span
                                  className="text-[10px] text-[var(--muted)] truncate"
                                  title={tr(
                                    "严格按左侧栏成员顺位选择首位可用成员归纳",
                                    "Follows left sidebar member order (#1 runnable)",
                                  )}
                                >
                                  ({tr("首位", "#1")}: @{primarySidebarAiAgent.handle}
                                  {primarySidebarAiAgent.model ? ` · ${primarySidebarAiAgent.model}` : ""})
                                </span>
                              )}
                            </div>
                            <div className="flex items-center gap-2 shrink-0">
                              <button
                                type="button"
                                disabled={summarizingRoomId === room.id}
                                onClick={() => void handleSummarizeContext()}
                                title={
                                  primarySidebarAiAgent
                                    ? tr(
                                        `由左侧首位可用成员 @${primarySidebarAiAgent.handle} 走只读旁路重新归纳`,
                                        `Summarize with top sidebar agent @${primarySidebarAiAgent.handle}`,
                                      )
                                    : tr("立即归纳房间背景纪要", "Summarize room context now")
                                }
                                className="inline-flex items-center gap-1 px-1.5 py-0.5 rounded border border-[var(--primary)]/40 bg-[var(--primary)]/10 text-[var(--primary)] hover:bg-[var(--primary)]/20 text-[10.5px] font-medium disabled:opacity-50 transition"
                              >
                                <Sparkles className={`w-3 h-3 ${summarizingRoomId === room.id ? "animate-pulse" : ""}`} />
                                <span>
                                  {summarizingRoomId === room.id
                                    ? tr("归纳中...", "Summarizing...")
                                    : tr("AI 立即归纳", "AI Summarize")}
                                </span>
                              </button>
                              {draftSummary.trim() && (
                                <button
                                  type="button"
                                  onClick={() => setDraftSummary("")}
                                  className="hover:text-[#ef4444]"
                                >
                                  {tr("清空", "Clear")}
                                </button>
                              )}
                            </div>
                          </div>
                          <textarea
                            value={draftSummary}
                            onChange={(e) => setDraftSummary(e.target.value)}
                            placeholder={tr(
                              "每累积 6 条实质对话自动由左侧首位可用成员归纳（也可随时点右上角「AI 立即归纳」或手动微调）...",
                              "Automatically synthesized by your top sidebar agent every 6 turns, or click AI Summarize anytime...",
                            )}
                            className="flex-1 min-h-[76px] w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[11px] font-mono leading-relaxed resize-none overflow-y-auto scroll-thin focus:outline-none focus:border-[var(--primary)]"
                          />
                        </div>
                      </div>

                      <div className="space-y-1.5 pt-1 border-t border-[var(--border)]/70 shrink-0">
                        <div className="flex items-center justify-between text-[11px]">
                          <span className="text-[var(--fg)] font-medium">
                            {tr("半路插入新成员的初始上下文条数", "Cold-start context for newly joined agents")}
                          </span>
                          <span className="text-[var(--muted)] tabular-nums">
                            {tr(`最近 ${draftColdLimit} 条`, `Last ${draftColdLimit} msgs`)}
                          </span>
                        </div>
                        <div className="flex items-center gap-1">
                          {[4, 8, 12, 20, 30].map((n) => (
                            <button
                              key={n}
                              type="button"
                              onClick={() => setDraftColdLimit(n)}
                              className={`flex-1 py-1 rounded-md border text-[11px] tabular-nums transition ${
                                draftColdLimit === n
                                  ? "border-[var(--primary)] bg-[var(--primary)]/15 text-[var(--primary)] font-semibold"
                                  : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                              }`}
                            >
                              {tr(`${n} 条`, `${n}`)}
                            </button>
                          ))}
                        </div>
                        <p className="text-[10px] text-[var(--muted)] leading-relaxed">
                          {tr(
                            "仅对半路插入的冷启动成员生效（老成员继续走精确增量游标）；本机新成员若背景不足，将按需自动检索房间历史文件。",
                            "Applies only to cold-start agents (active agents use incremental cursors). Local agents can read room history on demand.",
                          )}
                        </p>
                      </div>

                      <div className="space-y-1.5 pt-1 border-t border-[var(--border)]/70 shrink-0">
                        <div className="flex items-center justify-between text-[11px]">
                          <span className="text-[var(--fg)] font-medium">
                            {tr("单次任务总时长上限（双超时保护）", "Max Task Duration (Dual-Timeout Guard)")}
                          </span>
                          <span className="text-[var(--muted)] tabular-nums">
                            {draftRunBudgetSecs === 0
                              ? tr("不限", "Unlimited")
                              : tr(`${Math.round(draftRunBudgetSecs / 60)} 分钟`, `${Math.round(draftRunBudgetSecs / 60)} min`)}
                          </span>
                        </div>
                        <div className="flex items-center gap-1">
                          {[
                            { secs: 0, label: tr("不限", "None") },
                            { secs: 600, label: tr("10 分钟", "10 min") },
                            { secs: 1800, label: tr("30 分钟", "30 min") },
                            { secs: 3600, label: tr("60 分钟", "60 min") },
                          ].map((opt) => (
                            <button
                              key={opt.secs}
                              type="button"
                              onClick={() => setDraftRunBudgetSecs(opt.secs)}
                              className={`flex-1 py-1 rounded-md border text-[11px] tabular-nums transition ${
                                draftRunBudgetSecs === opt.secs
                                  ? "border-[var(--primary)] bg-[var(--primary)]/15 text-[var(--primary)] font-semibold"
                                  : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                              }`}
                            >
                              {opt.label}
                            </button>
                          ))}
                        </div>
                        <p className="text-[10px] text-[var(--muted)] leading-relaxed">
                          {tr(
                            "连续 5 分钟无任何输出将提前判定假死熔断；有工具或文本输出时自动续命，直至达到总时长上限。",
                            "5 min of zero output trips the idle breaker; active tool/text streaming keeps extending up to the hard cap.",
                          )}
                        </p>
                      </div>

                      <div className="flex justify-end gap-1.5 pt-1 shrink-0">
                        <button
                          type="button"
                          onClick={() => setContextMenuOpen(false)}
                          className="px-2.5 py-1 rounded-md border border-[var(--border)] text-[var(--muted)] hover:text-[var(--fg)]"
                        >
                          {tr("取消", "Cancel")}
                        </button>
                        <button
                          type="button"
                          onClick={async () => {
                            try {
                              await api.updateRoomContext(
                                room.id,
                                draftPinned,
                                draftSummary,
                                draftColdLimit,
                                draftRunBudgetSecs,
                                room.compact_summary?.trim() || draftCompactSummary.trim()
                                  ? draftCompactSummary
                                  : null,
                              );
                              await loadSnapshot(room.id);
                              setContextMenuOpen(false);
                              logUiSuccess(
                                tr("已保存房间背景纪要与双超时配置", "Saved room context & timeout settings"),
                                { source: "Hub" },
                              );
                            } catch {
                              // Logged by api.updateRoomContext
                            }
                          }}
                          className="px-3 py-1 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90"
                        >
                          {tr("保存", "Save")}
                        </button>
                      </div>
                    </div>
                  )}
                </div>
              )}
              {room && !room.repo_path && (
                <button
                  onClick={() => void handleBindRoomDirectory()}
                  title="绑定本地项目目录（完整保留当前聊天记录）"
                  className="inline-flex items-center gap-1 px-2 py-0.5 rounded border border-[var(--primary)]/40 bg-[var(--primary)]/10 text-[var(--primary)] hover:bg-[var(--primary)]/15 font-medium shrink-0 transition"
                >
                  <Folder className="w-3 h-3" />
                  <span>绑定目录</span>
                </button>
              )}
              {room &&
                (messages.length > 0 ||
                  Boolean(room.rolling_summary?.trim()) ||
                  Boolean(room.compact_summary?.trim())) && (
                <div className="relative shrink-0" data-popover>
                  <button
                    type="button"
                    onClick={() => setClearRoomConfirmOpen((v) => !v)}
                    title={tr(
                      "永久清空本房间聊天记录、AI 总结及各成员本地会话（无法恢复），仅保留房间铁律",
                      "Permanently clear chat messages, AI summaries, and member local sessions (cannot be undone). Pinned room rules are preserved.",
                    )}
                    className={
                      clearRoomConfirmOpen
                        ? "inline-flex items-center gap-1 px-2 py-0.5 rounded bg-[#ef4444]/15 text-[#ef4444] font-medium shrink-0 transition"
                        : "inline-flex items-center gap-1 px-2 py-0.5 rounded text-[var(--muted)] hover:text-[#ef4444] hover:bg-[#ef4444]/10 shrink-0 transition"
                    }
                  >
                    <Trash2 className="w-3 h-3" /> {tr("清空会话", "Clear Chat")}
                  </button>
                  {clearRoomConfirmOpen && (
                    <div className="absolute right-0 top-7 z-50 w-72 p-3 rounded-xl border border-[#ef4444]/40 bg-[var(--card)] shadow-2xl space-y-2.5 text-xs">
                      <div className="font-semibold text-[#ef4444]">
                        {tr("确认永久清空当前会话？", "Permanently clear this chat?")}
                      </div>
                      <p className="text-[11px] text-[var(--muted)] leading-relaxed">
                        {tr(
                          "将永久删除本房间聊天记录、AI 自动总结与压缩摘要，并同步清理支持删除的成员本地会话（Hermes / Antigravity 等）。此操作无法恢复，仅保留手动钉选的房间铁律。",
                          "Permanently deletes chat history, AI rolling/compact summaries, and supported member local sessions (Hermes / Antigravity). This cannot be undone; only pinned room rules are kept.",
                        )}
                      </p>
                      <div className="flex items-center justify-end gap-1.5">
                        <button
                          type="button"
                          onClick={() => setClearRoomConfirmOpen(false)}
                          className="px-2.5 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)] text-[11px] transition"
                        >
                          {tr("取消", "Cancel")}
                        </button>
                        <button
                          type="button"
                          onClick={async () => {
                            setClearRoomConfirmOpen(false);
                            try {
                              await api.clearRoomMessages(room.id);
                              setClearedRoomIds((prev) => ({ ...prev, [room.id]: true }));
                              setDraftSummary("");
                              setDraftCompactSummary("");
                              setSummarizingRoomId((prev) => (prev === room.id ? null : prev));
                              setContextMenuOpen(false);
                              setLiveTraces({});
                              setLiveStreams({});
                              setReplyTarget(null);
                              setAnchorWindow(null);
                              await loadSnapshot(room.id);
                              logUiSuccess("已永久清空房间会话、AI 总结与成员本地会话", {
                                source: "Hub",
                              });
                            } catch {
                              // Logged by api.clearRoomMessages
                            }
                          }}
                          className="px-2.5 py-1 rounded-md bg-[#ef4444] text-white hover:bg-[#dc2626] font-medium text-[11px] transition"
                        >
                          {tr("确认清空（无法恢复）", "Clear Permanently")}
                        </button>
                      </div>
                    </div>
                  )}
                </div>
              )}
            </div>
          </div>

          {/* Messages + Hermes-style Dynamic Dot Minimap */}
          <div className="relative flex-1 min-h-0 flex">
            <div
              ref={scrollContainerRef}
              onScroll={handleChatScroll}
              className="flex-1 min-h-0 p-3.5 pr-6 space-y-3 overflow-y-auto scrollbar-none select-text"
            >
              {!room ? (() => {
                const availClis = harnesses.filter((h) => h.available);
                const availIdes = guiIdes.filter((i) => i.detected);
                return (
                  <div className="h-full flex items-center justify-center p-4">
                    <div className="max-w-[580px] w-full space-y-4 text-xs">
                      <div className="text-center space-y-1.5">
                        <div className="text-base font-semibold tracking-tight text-[var(--fg)]">
                          新建或打开一个协作工作区
                        </div>
                        <p className="text-[var(--muted)] leading-relaxed">
                          在同一工作区协同本机 CLI、桌面 GUI IDE 与 API 模型；绑定本地目录后改代码前会自动创建 Git 检查点快照，支持单文件撤销或 Worktree 隔离。
                        </p>
                      </div>

                      <div className="rounded-xl border border-[var(--border)] bg-[var(--card)] px-3.5 py-2.5 flex flex-wrap items-center justify-between gap-2">
                        <span className="text-[var(--muted)]">本机扫描：</span>
                        <div className="flex flex-wrap items-center gap-2">
                          <span className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[var(--fg)]">
                            CLI：
                            {availClis.length > 0
                              ? availClis.map((c) => `@${c.id}`).join(" · ")
                              : "未检测到"}
                          </span>
                          <span className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--bg)] text-[var(--fg)]">
                            GUI IDE：
                            {availIdes.length > 0
                              ? availIdes.map((i) => i.display_name).join(" · ")
                              : "无"}
                          </span>
                        </div>
                      </div>

                      <div className="grid grid-cols-1 sm:grid-cols-2 gap-3">
                        <button
                          type="button"
                          onClick={() => void handleCreateRoomFromFolder()}
                          className="text-left p-3.5 rounded-xl border border-[var(--primary)] bg-[var(--primary)]/10 hover:bg-[var(--primary)]/15 transition space-y-1"
                        >
                          <div className="font-semibold text-sm text-[var(--primary)]">
                            绑定本地目录（推荐）
                          </div>
                          <p className="text-[var(--muted)] leading-relaxed">
                            选择仓库文件夹自动创建工作区，启用 Git 快照回滚与 Worktree 隔离开发。
                          </p>
                        </button>
                        <button
                          type="button"
                          onClick={() => {
                            setNewRoomPath("");
                            setNewRoomName("");
                            setNewRoomOpen(true);
                          }}
                          className="text-left p-3.5 rounded-xl border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] transition space-y-1"
                        >
                          <div className="font-semibold text-sm text-[var(--fg)]">
                            新建自由讨论工作区
                          </div>
                          <p className="text-[var(--muted)] leading-relaxed">
                            暂不绑定目录先聊方案；后续随时可点流转栏「绑定目录」并保留聊天记录。
                          </p>
                        </button>
                      </div>
                    </div>
                  </div>
                );
              })() : (
                <>
                  {displayedMessages.length === 0 && workingAgents.length === 0 && (() => {
                    const guiAgents = agents.filter((a) => a.adapter_type === "mcp_client");
                    const nonGuiAgents = agents.filter((a) => a.adapter_type !== "mcp_client");
                    const allGuisReady =
                      guiAgents.length === 0 ||
                      guiAgents.every((a) => {
                        const st = mcpStates[a.handle] ?? "offline";
                        return st === "listening" || st === "working";
                      });
                    const hasUnreadyConfigIde = guiAgents.some((a) => {
                      const m = guiIdeById.get(a.handle.toLowerCase()) ?? null;
                      return m !== null && m.detected && (!m.already_injected || m.path_stale === true);
                    });
                    const allReady = agents.length > 0 && allGuisReady;
                    const firstHandle =
                      nonGuiAgents[0]?.handle ?? guiAgents[0]?.handle ?? null;
                    const secondHandle =
                      nonGuiAgents[1]?.handle ?? guiAgents[0]?.handle ?? null;
                    const fillStarter = (txt: string) => {
                      setInput(txt);
                      requestAnimationFrame(() => textareaRef.current?.focus());
                    };
                    const availClis = harnesses.filter((h) => h.available);
                    const availIdes = guiIdes.filter((i) => i.detected);

                    // Returning user cleared chat history & nothing urgently broken -> minimalist 1-line mode
                    if (clearedRoomIds[room.id] && agents.length > 0 && !hasUnreadyConfigIde) {
                      return (
                        <div className="h-full flex items-center justify-center p-4">
                          <div className="max-w-lg w-full text-center space-y-2.5 text-xs">
                            <div className="text-[var(--muted)]">
                              {allReady
                                ? "工作区检查就绪 · 会话记录已清空，直接输入新任务或快捷开场："
                                : "会话记录已清空，直接输入新任务或先完成外部 IDE 接入："}
                            </div>
                            <div className="flex flex-wrap items-center justify-center gap-2">
                              {firstHandle && (
                                <button
                                  type="button"
                                  onClick={() => fillStarter(`@${firstHandle} `)}
                                  className="px-3 py-1 rounded-full border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] transition"
                                >
                                  @{firstHandle} 新任务
                                </button>
                              )}
                              {firstHandle && secondHandle && secondHandle !== firstHandle && (
                                <button
                                  type="button"
                                  onClick={() =>
                                    fillStarter(
                                      `@${firstHandle} @${secondHandle} 请对当前改动做一次交叉审查`,
                                    )
                                  }
                                  className="px-3 py-1 rounded-full border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] transition"
                                >
                                  交叉 Review
                                </button>
                              )}
                              <button
                                type="button"
                                onClick={() => {
                                  setClearedRoomIds((prev) => {
                                    const next = { ...prev };
                                    delete next[room.id];
                                    return next;
                                  });
                                  setGuideCollapsed(false);
                                  localStorage.setItem("agora-guide-collapsed", "0");
                                }}
                                className="px-3 py-1 rounded-full border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] text-[var(--primary)] transition"
                              >
                                查看成员接入检查
                              </button>
                            </div>
                          </div>
                        </div>
                      );
                    }

                    // Room has zero members (blank PC or all removed)
                    if (agents.length === 0) {
                      return (
                        <div className="h-full flex items-center justify-center p-4">
                          <div className="max-w-xl w-full rounded-xl border border-[var(--border)] bg-[var(--card)] p-4 space-y-3 text-xs">
                            <div className="font-semibold text-sm text-[var(--fg)]">
                              工作区环境检查 · 当前房间暂无协作成员
                            </div>
                            <p className="text-[var(--muted)] leading-relaxed">
                              {availClis.length + availIdes.length > 0
                                ? `已在左侧「可接入」检测到 ${availClis.length} 个 CLI、${availIdes.length} 个 GUI IDE，点「加入 / 注入」即可开始；也可手动添加 API 成员。`
                                : "本机暂未检测到可用 CLI 或 GUI IDE。你可以直接添加 OpenAI / DeepSeek / Ollama API 成员开始使用，或在安装命令行工具后重新扫描。"}
                            </p>
                            <div className="flex flex-wrap gap-2">
                              <button
                                type="button"
                                onClick={() => {
                                  setAgentPreset("http_openai");
                                  setAddAgentOpen(true);
                                }}
                                className="px-3 py-1.5 rounded-lg bg-[var(--primary)] text-white font-medium hover:opacity-90"
                              >
                                + 添加 API / 远端成员
                              </button>
                              <button
                                type="button"
                                onClick={() => void rescanLocalTools()}
                                className="px-3 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)]"
                              >
                                重新扫描本机
                              </button>
                            </div>
                          </div>
                        </div>
                      );
                    }

                    const activeGui =
                      guiAgents.find((a) => a.handle === selectedGuideIdeId) ??
                      guiAgents.find((a) => {
                        const st = mcpStates[a.handle] ?? "offline";
                        return st !== "listening" && st !== "working";
                      }) ??
                      guiAgents[0] ??
                      null;
                    const activeMatched = activeGui
                      ? (guiIdeById.get(activeGui.handle.toLowerCase()) ?? null)
                      : null;
                    const activeGuiState = activeGui
                      ? (mcpStates[activeGui.handle] ?? "offline")
                      : "offline";
                    const activeNeedsInject =
                      activeMatched !== null &&
                      activeMatched.detected &&
                      !activeMatched.already_injected;
                    const activeStale =
                      activeMatched !== null &&
                      activeMatched.detected &&
                      activeMatched.path_stale === true;

                    return (
                      <div className="h-full flex items-center justify-center p-3">
                        <div className="max-w-2xl w-full space-y-3 text-xs">
                          <div className="rounded-xl border border-[var(--border)] bg-[var(--card)] p-3.5 space-y-2.5">
                            <div className="flex flex-wrap items-center justify-between gap-2">
                              <div className="flex items-center gap-2">
                                <span className="font-semibold text-[var(--fg)]">
                                  {allReady
                                    ? "工作区检查就绪 · 可随时开始协同"
                                    : "工作区环境检查 · 尚有外部 IDE 待接入"}
                                </span>
                                <span
                                  className={`px-2 py-0.5 rounded font-medium ${
                                    allReady
                                      ? "bg-[#22c55e]/15 text-[#22c55e]"
                                      : "bg-[#eab308]/15 text-[#eab308]"
                                  }`}
                                >
                                  {allReady ? "全部就绪" : "待接入"}
                                </span>
                              </div>
                              <span className="text-[11px] text-[var(--muted)]">
                                发出首条消息后自动退场
                              </span>
                            </div>

                            {nonGuiAgents.length > 0 && (
                              <div className="px-2.5 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] flex flex-wrap items-center justify-between gap-2">
                                <span className="inline-flex items-center gap-1.5 flex-wrap">
                                  <span className="w-2 h-2 rounded-full bg-[#22c55e] shrink-0" />
                                  <span>
                                    已就绪：{nonGuiAgents.map((a) => `@${a.handle}`).join(" · ")}
                                  </span>
                                </span>
                                <span className="text-[11px] text-[var(--muted)]">
                                  {room.collab_mode === "lead"
                                    ? tr(
                                        `主导模式 · 由 @${leadAgent?.handle ?? nonGuiAgents[0].handle} 先出计划`,
                                        `Lead Mode · @${leadAgent?.handle ?? nonGuiAgents[0].handle} plans first`,
                                      )
                                    : room.roundtable_all !== false
                                      ? tr(
                                          "圆桌讨论 · 默认全员在线并发独立作答（顶栏可切单人/主导）",
                                          "Roundtable · All online agents reply concurrently (switch in top bar)",
                                        )
                                      : tr(
                                          `圆桌单人 · 默认发给 @${nonGuiAgents[0].handle}（顶栏可切全员/主导）`,
                                          `Roundtable Single · Default @${nonGuiAgents[0].handle} (switch in top bar)`,
                                        )}
                                </span>
                              </div>
                            )}

                            {guiAgents.length > 0 &&
                              (guideCollapsed ? (
                                <div className="px-2.5 py-1.5 rounded-lg border border-dashed border-[var(--border)] bg-[var(--bg)] flex items-center justify-between gap-2 text-[var(--muted)]">
                                  <span>已收起 GUI IDE 接入引导（当前只使用 CLI / API）</span>
                                  <button
                                    type="button"
                                    onClick={() => {
                                      setGuideCollapsed(false);
                                      localStorage.setItem("agora-guide-collapsed", "0");
                                    }}
                                    className="text-[var(--primary)] hover:underline font-medium"
                                  >
                                    展开引导
                                  </button>
                                </div>
                              ) : (
                                <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-2.5 space-y-2">
                                  <div className="flex flex-wrap items-center justify-between gap-2">
                                    <div className="flex flex-wrap items-center gap-1.5">
                                      {guiAgents.map((ga) => {
                                        const info = getGuiStepLabel(ga);
                                        const selected = activeGui?.id === ga.id;
                                        return (
                                          <button
                                            key={ga.id}
                                            type="button"
                                            onClick={() => setSelectedGuideIdeId(ga.handle)}
                                            className={`px-2 py-0.5 rounded-md border inline-flex items-center gap-1.5 transition ${
                                              selected
                                                ? "border-[var(--primary)] bg-[var(--primary)]/12 font-medium text-[var(--fg)]"
                                                : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)]"
                                            }`}
                                          >
                                            <span>@{ga.handle}</span>
                                            <span
                                              className={
                                                info.tone === "ok"
                                                  ? "text-[#22c55e]"
                                                  : info.tone === "info"
                                                    ? "text-[var(--primary)]"
                                                    : "text-[#eab308]"
                                              }
                                            >
                                              · {info.text}
                                            </span>
                                          </button>
                                        );
                                      })}
                                    </div>
                                    {nonGuiAgents.length > 0 && (
                                      <button
                                        type="button"
                                        onClick={() => {
                                          setGuideCollapsed(true);
                                          localStorage.setItem("agora-guide-collapsed", "1");
                                        }}
                                        className="text-[11px] text-[var(--muted)] hover:text-[var(--fg)]"
                                      >
                                        只用 CLI · 收起
                                      </button>
                                    )}
                                  </div>

                                  {activeGui && (
                                    <div className="pt-2 border-t border-[var(--border)] leading-relaxed">
                                      {activeGuiState === "listening" ||
                                      activeGuiState === "working" ? (
                                        <div className="space-y-0.5">
                                          <div className="font-medium text-[#22c55e]">
                                            @{activeGui.handle}{" "}
                                            {activeGuiState === "working"
                                              ? "正在处理任务"
                                              : "已进入值班监听"}
                                          </div>
                                          <div className="text-[11px] text-[var(--muted)]">
                                            保持对应 IDE 的值班对话开启即可持续接单；若后续手动停止或遇 superseded，悬停左侧成员卡点「复制持续值班指令」重启即可。
                                          </div>
                                        </div>
                                      ) : activeStale && activeMatched ? (
                                        <div className="flex flex-wrap items-center justify-between gap-2">
                                          <div className="min-w-0 flex-1">
                                            <span className="font-medium text-[#eab308]">
                                              路径已变更：
                                            </span>
                                            当前主程序路径与 {activeMatched.display_name}{" "}
                                            配置不一致，更新后请在 IDE 刷新/重开连接器。
                                          </div>
                                          <button
                                            type="button"
                                            onClick={async () => {
                                              try {
                                                const msg = await api.injectGuiIde(
                                                  activeMatched.id,
                                                  room.id,
                                                );
                                                logUiSuccess(msg, { source: "MCP" });
                                                setGuiIdes(await api.detectGuiIdes());
                                                await loadSnapshot(room.id);
                                              } catch {
                                                // Logged by api.injectGuiIde
                                              }
                                            }}
                                            className="px-2.5 py-1 rounded-md bg-[var(--primary)] text-white font-medium shrink-0 hover:opacity-90"
                                          >
                                            一键更新路径
                                          </button>
                                        </div>
                                      ) : activeNeedsInject && activeMatched ? (
                                        <div className="flex flex-wrap items-center justify-between gap-2">
                                          <div className="min-w-0 flex-1">
                                            <span className="font-medium">第 1 步（未注入）：</span>
                                            将 Agora MCP 桥接写入 {activeMatched.display_name} 配置文件（保留现有其他 MCP）。
                                          </div>
                                          <button
                                            type="button"
                                            onClick={async () => {
                                              try {
                                                const msg = await api.injectGuiIde(
                                                  activeMatched.id,
                                                  room.id,
                                                );
                                                logUiSuccess(msg, { source: "MCP" });
                                                setGuiIdes(await api.detectGuiIdes());
                                                await loadSnapshot(room.id);
                                              } catch {
                                                // Logged by api.injectGuiIde
                                              }
                                            }}
                                            className="px-2.5 py-1 rounded-md bg-[var(--primary)] text-white font-medium shrink-0 hover:opacity-90"
                                          >
                                            一键注入 MCP
                                          </button>
                                        </div>
                                      ) : !activeMatched || !activeMatched.detected ? (
                                        <div className="flex flex-wrap items-center justify-between gap-2">
                                          <div className="min-w-0 flex-1">
                                            <span className="font-medium">手动配置：</span>
                                            未自动识别该客户端，请复制标准 MCP JSON 粘贴至其配置文件并重启后开启。
                                          </div>
                                          <button
                                            type="button"
                                            onClick={() => void copyIdeMcpConfig(activeGui.handle)}
                                            className="px-2.5 py-1 rounded-md bg-[var(--primary)] text-white font-medium shrink-0 hover:opacity-90"
                                          >
                                            复制 MCP JSON
                                          </button>
                                        </div>
                                      ) : activeGuiState === "connected" ? (
                                        <div className="flex flex-wrap items-center justify-between gap-2">
                                          <div className="min-w-0 flex-1">
                                            <span className="font-medium text-[var(--primary)]">
                                              已检测到连接器握手：
                                            </span>
                                            最后一步，复制值班指令贴进 {activeMatched.display_name}{" "}
                                            对话框发送即可开始接单。
                                          </div>
                                          <button
                                            type="button"
                                            onClick={() => copyIdeWakeupPrompt(activeGui.handle)}
                                            className="px-2.5 py-1 rounded-md bg-[var(--primary)] text-white font-medium shrink-0 hover:opacity-90"
                                          >
                                            复制值班指令
                                          </button>
                                        </div>
                                      ) : (
                                        <div className="flex flex-wrap items-center justify-between gap-2">
                                          <div className="min-w-0 flex-1">
                                            <span className="font-medium">
                                              第 2 步（待在 IDE 开开关）：
                                            </span>
                                            {guiToggleHint(activeMatched.id)}；开启后会自动变为「已连通 · 待值班」。
                                          </div>
                                          <div className="flex items-center gap-1.5 shrink-0">
                                            <button
                                              type="button"
                                              onClick={() => copyIdeWakeupPrompt(activeGui.handle)}
                                              className="px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] font-medium"
                                            >
                                              复制值班指令
                                            </button>
                                            <button
                                              type="button"
                                              onClick={() => void rescanLocalTools()}
                                              className="px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)]"
                                            >
                                              刷新状态
                                            </button>
                                          </div>
                                        </div>
                                      )}
                                    </div>
                                  )}
                                </div>
                              ))}
                          </div>

                          {/* 3 Compact Real Starter Prompts */}
                          {firstHandle && (
                            <div className="grid grid-cols-1 sm:grid-cols-3 gap-2">
                              <button
                                type="button"
                                onClick={() =>
                                  fillStarter(
                                    room.repo_path
                                      ? `@${firstHandle} 请先梳理当前仓库结构与核心模块职责`
                                      : `@${firstHandle} 我们来讨论一个技术方案，请先帮我列出关键评估维度`,
                                  )
                                }
                                className="text-left p-2.5 rounded-xl border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] transition space-y-0.5"
                              >
                                <div className="font-medium text-[var(--fg)]">
                                  {room.repo_path ? "1. 通读当前项目" : "1. 梳理讨论维度"}
                                </div>
                                <div className="text-[11px] text-[var(--muted)]">
                                  由 @{firstHandle} 建立全局上下文
                                </div>
                              </button>
                              {secondHandle && secondHandle !== firstHandle && (
                                <button
                                  type="button"
                                  onClick={() =>
                                    fillStarter(
                                      room.repo_path
                                        ? `@${firstHandle} @${secondHandle} 请分别审查当前代码改动，指出潜在 bug`
                                        : `@${firstHandle} @${secondHandle} 请分别给出你们的方案建议并互相挑刺`,
                                    )
                                  }
                                  className="text-left p-2.5 rounded-xl border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] transition space-y-0.5"
                                >
                                  <div className="font-medium text-[var(--fg)]">
                                    2. 多成员交叉评审
                                  </div>
                                  <div className="text-[11px] text-[var(--muted)]">
                                    同时 @{firstHandle} @{secondHandle}
                                  </div>
                                </button>
                              )}
                              <button
                                type="button"
                                onClick={() =>
                                  fillStarter(
                                    room.repo_path
                                      ? `@${firstHandle} 请先给出修改计划与影响文件清单，确认后再动手`
                                      : `@${firstHandle} 请把目标拆解成可执行的阶段清单`,
                                  )
                                }
                                className="text-left p-2.5 rounded-xl border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] transition space-y-0.5"
                              >
                                <div className="font-medium text-[var(--fg)]">
                                  {secondHandle && secondHandle !== firstHandle
                                    ? "3. 先定计划再动手"
                                    : "2. 先定计划再动手"}
                                </div>
                                <div className="text-[11px] text-[var(--muted)]">
                                  明确范围后再执行修改
                                </div>
                              </button>
                            </div>
                          )}
                        </div>
                      </div>
                    );
                  })()}
                  {anchorWindow && (
                    <div className="sticky top-0 z-10 flex items-center justify-between gap-2 px-3 py-1.5 rounded-lg border border-[var(--primary)]/40 bg-[var(--card)]/95 backdrop-blur text-[11px] shadow-sm">
                      <span className="text-[var(--muted)]">
                        正在查看历史定位片段（共 {displayedMessages.length} 条）
                      </span>
                      <button
                        onClick={() => {
                          setAnchorWindow(null);
                          requestAnimationFrame(() => scrollToBottom("auto"));
                        }}
                        className="px-2 py-0.5 rounded bg-[var(--primary)] text-white font-medium"
                      >
                        回到最新消息
                      </button>
                    </div>
                  )}
                  {/* Latest compact divider mirrors the live room.compact_summary after edits */}
                  {(() => {
                    let lastCompactingId: string | null = null;
                    for (const mm of displayedMessages) {
                      if (mm.detail?.kind === "compact_divider") lastCompactingId = mm.id;
                    }
                    const activePendingIds = new Set(
                      (snapshot?.pending_turns ?? []).map((p) => p.id),
                    );
                    const activePendingByHandle = new Set(
                      (snapshot?.pending_turns ?? []).map((p) => p.agent_handle.toLowerCase()),
                    );
                    const latestLegacyFailedMsgByHandle = new Map<string, string>();
                    for (const mm of displayedMessages) {
                      if (
                        typeof mm.detail?.turn_outcome === "string" &&
                        mm.detail.turn_outcome !== "valid" &&
                        typeof mm.detail?.pending_turn_id !== "string"
                      ) {
                        const h = (
                          typeof mm.detail?.target_handle === "string"
                            ? mm.detail.target_handle
                            : mm.sender_handle
                        ).toLowerCase();
                        latestLegacyFailedMsgByHandle.set(h, mm.id);
                      }
                    }
                    const chainTriggerByIdx = new Map<string, { idx: number; msg: Message }>();
                    displayedMessages.forEach((mm, idx) => {
                      if (
                        mm.sender_handle === "human" &&
                        mm.chain_id &&
                        mm.detail?.recalled !== true &&
                        !chainTriggerByIdx.has(mm.chain_id)
                      ) {
                        chainTriggerByIdx.set(mm.chain_id, { idx, msg: mm });
                      }
                    });
                    const runnableHandles = agents
                      .filter(
                        (a) =>
                          a.adapter_type !== "mcp_client" ||
                          (snapshot?.mcp_states?.[a.handle] ?? "offline") !== "offline",
                      )
                      .map((a) => a.handle);
                    return displayedMessages.map((m, msgIdx) => {
                      const failedHandle =
                        typeof m.detail?.target_handle === "string"
                          ? m.detail.target_handle
                          : m.sender_handle;
                      const msgPendingId =
                        typeof m.detail?.pending_turn_id === "string"
                          ? m.detail.pending_turn_id
                          : null;
                      const hasPending = msgPendingId
                        ? activePendingIds.has(msgPendingId)
                        : typeof m.detail?.turn_outcome === "string" &&
                          m.detail.turn_outcome !== "valid" &&
                          activePendingByHandle.has(failedHandle.toLowerCase()) &&
                          latestLegacyFailedMsgByHandle.get(failedHandle.toLowerCase()) === m.id;
                      const transferPeers = runnableHandles.filter(
                        (h) => h.toLowerCase() !== failedHandle.toLowerCase(),
                      );
                      let resolvedQuote: Message | null = m.reply_to_id
                        ? (displayedMessageById.get(m.reply_to_id) ?? null)
                        : null;
                      if (
                        !resolvedQuote &&
                        m.msg_type === "chat" &&
                        m.sender_handle !== "human" &&
                        m.sender_handle !== "system" &&
                        m.chain_id
                      ) {
                        const trigger = chainTriggerByIdx.get(m.chain_id);
                        if (trigger && trigger.idx < msgIdx) {
                          let interleaved = false;
                          for (let j = trigger.idx + 1; j < msgIdx; j++) {
                            const mid = displayedMessages[j];
                            if (mid.chain_id && mid.chain_id !== m.chain_id) {
                              interleaved = true;
                              break;
                            }
                          }
                          if (interleaved) {
                            resolvedQuote = trigger.msg;
                          }
                        }
                      }
                      return (
                        <div key={m.id} id={`msg-${m.id}`}>
                          <MessageItem
                            message={m}
                            roomId={room.id}
                            quotedMessage={resolvedQuote}
                            activeCompactSummary={
                              m.id === lastCompactingId ? (room.compact_summary ?? "") : undefined
                            }
                            onUpdateCompactSummary={
                              m.id === lastCompactingId ? handleUpdateCompactSummary : undefined
                            }
                            onApprovePlan={handleApprovePlan}
                            onResolveDecision={handleResolveDecision}
                            onCopyWakeup={copyIdeWakeupPrompt}
                            onQuote={handleQuote}
                            onJumpToMessage={handleJumpToMessage}
                            onSaveArtifact={handleSaveMessageAsArtifact}
                            onRecallMessage={handleRecallMessage}
                            onReeditRecalled={handleReeditRecalled}
                            onDeleteMessage={handleDeleteMessage}
                            onRollbackTurn={handleRollbackTurn}
                            onOpenModelPicker={openModelPopoverByHandle}
                            hasActivePendingTurn={hasPending}
                            transferPeerHandles={transferPeers}
                            onRetryPendingTurn={handleRetryPendingTurn}
                            onContinuePendingTurn={handleContinuePendingTurn}
                            onTransferPendingTurn={handleTransferPendingTurn}
                            onPromoteFallbackModel={handlePromoteFallbackModel}
                            onOpenCollabSettings={() => openCollabSettings("room")}
                            onPinIronRule={handlePinIronRule}
                          />
                        </div>
                      );
                    });
                  })()}

                  {/* Concurrent Multi-Agent Streaming Preview + Frameless Minimalist Working Rows */}
                  {workingAgents.length > 0 && (
                    <div className="space-y-2 pt-0.5" data-working-tick={workingTick}>
                      {[...workingAgents]
                        .sort((a, b) => {
                          const ta = workingSinceRef.current[a.handle] ?? Number.MAX_SAFE_INTEGER;
                          const tb = workingSinceRef.current[b.handle] ?? Number.MAX_SAFE_INTEGER;
                          return ta - tb;
                        })
                        .map((agent) => {
                        const traces = liveTraces[agent.handle] ?? [];
                        const latest = traces[traces.length - 1];
                        const streamText = liveStreams[agent.handle] ?? "";
                        const hasStream = streamText.trim().length > 0;
                        const startedAt = workingSinceRef.current[agent.handle] ?? Date.now();
                        const elapsedSec = Math.max(0, Math.floor((Date.now() - startedAt) / 1000));
                        const lastActAt = lastActivityAtRef.current[agent.handle] ?? startedAt;
                        const silentSec = Math.max(0, Math.floor((Date.now() - lastActAt) / 1000));
                        const softWarnThreshold =
                          traces.length > 0
                            ? (snapshot?.resolved_policy?.tool_idle_timeout_secs || 900)
                            : (snapshot?.resolved_policy?.idle_timeout_secs || 300);
                        const isSilentLong =
                          agent.adapter_type !== "mcp_client" && silentSec >= softWarnThreshold;
                        return (
                          <div key={agent.id} className="space-y-1.5">
                            {hasStream && (
                              <div className="flex gap-2.5 items-start">
                                <div className="w-6 h-6 rounded-md bg-[var(--bg)] border border-[var(--primary)]/40 flex items-center justify-center text-[11px] font-semibold tracking-tight shrink-0 mt-0.5">
                                  {initials(agent.handle)}
                                </div>
                                <div className="flex-1 min-w-0 rounded-xl border border-dashed border-[var(--primary)]/45 bg-[var(--card)]/80 p-3 text-xs space-y-2">
                                  <div className="flex items-center justify-between gap-2 text-[11px]">
                                    <span className="font-semibold text-[var(--fg)]">
                                      @{agent.handle}
                                    </span>
                                    <span className="px-1.5 py-0.5 rounded bg-[var(--primary)]/12 text-[var(--primary)] text-[10px] font-medium shrink-0">
                                      生成中
                                    </span>
                                  </div>
                                  <MarkdownBody text={streamText} />
                                </div>
                              </div>
                            )}
                            {/* Frameless minimalist breathing Working line (always visible at bottom) */}
                            <div className="pl-1 py-0.5 flex items-center gap-2 text-xs">
                              <span className="shimmer-text font-medium tracking-tight shrink-0">
                                @{agent.handle} · Working
                              </span>
                              {latest && (
                                <span className="text-[11px] text-[var(--muted)]/80 truncate flex-1 min-w-0">
                                  [{latest.tool}] {latest.summary}
                                </span>
                              )}
                              <span className="text-[11px] text-[var(--muted)]/60 tabular-nums shrink-0">
                                {elapsedSec}s
                              </span>
                              {isSilentLong && room && (
                                <span className="inline-flex items-center gap-1.5 px-1.5 py-0.5 rounded border border-[#eab308]/50 bg-[#eab308]/12 text-[#b45309] dark:text-[#facc15] text-[10px] font-medium shrink-0">
                                  <span>
                                    {tr(
                                      `已静默 ${Math.floor(silentSec / 60)}m${String(silentSec % 60).padStart(2, "0")}s · 等待后台任务中`,
                                      `Silent ${Math.floor(silentSec / 60)}m${String(silentSec % 60).padStart(2, "0")}s · Waiting`,
                                    )}
                                  </span>
                                  <button
                                    type="button"
                                    onClick={async () => {
                                      try {
                                        await api.stopAgent(room.id, agent.handle);
                                        await loadSnapshot(room.id);
                                      } catch {
                                        // Logged by api.stopAgent
                                      }
                                    }}
                                    className="underline hover:opacity-80"
                                  >
                                    {tr("中止", "Stop")}
                                  </button>
                                </span>
                              )}
                              {agent.adapter_type === "mcp_client" &&
                                elapsedSec >= 180 &&
                                !hasStream &&
                                room && (
                                  <button
                                    type="button"
                                    onClick={async () => {
                                      try {
                                        await api.stopAgent(room.id, agent.handle);
                                        await loadSnapshot(room.id);
                                        logUiSuccess(
                                          tr(
                                            `已重置 @${agent.handle} 为空闲并清空积压排队`,
                                            `Reset @${agent.handle} to idle and cleared queued inbox`,
                                          ),
                                          { source: "Hub" },
                                        );
                                      } catch {
                                        // Logged by api.stopAgent
                                      }
                                    }}
                                    title={tr(
                                      "若 IDE 对话已卡死或中止，点击立即重置状态",
                                      "If IDE chat stalled or stopped, click to reset status immediately",
                                    )}
                                    className="px-1.5 py-0.5 rounded border border-[#eab308]/50 bg-[#eab308]/12 text-[#b45309] dark:text-[#facc15] hover:bg-[#eab308]/20 text-[10px] font-medium transition shrink-0"
                                  >
                                    {tr("超 3 分钟无响应 · 点此重置", "No reply >3m · Reset")}
                                  </button>
                                )}
                            </div>
                          </div>
                        );
                      })}
                    </div>
                  )}
                  <div ref={endRef} />
                </>
              )}
            </div>

            {showScrollBottom && (
              <button
                onClick={() => scrollToBottom("smooth")}
                className="absolute right-6 bottom-3 z-20 inline-flex items-center gap-1 px-2.5 py-1 rounded-full border border-[var(--border)] bg-[var(--card)]/95 shadow-md text-[11px] text-[var(--fg)] hover:border-[var(--primary)] hover:text-[var(--primary)] transition"
              >
                <ArrowDown className="w-3 h-3" /> 回到最新
              </button>
            )}

            {/* Gradient conversation minimap: near dots + distant fading bars + highlighted human turns */}
            {room && displayedMessages.length > 0 && (() => {
              const MAX_DOTS = 36;
              const fullFoundIdx = activeMsgId
                ? displayedMessages.findIndex((x) => x.id === activeMsgId)
                : -1;
              const fullActiveIdx =
                fullFoundIdx >= 0 ? fullFoundIdx : displayedMessages.length - 1;
              const winStart =
                displayedMessages.length <= MAX_DOTS
                  ? 0
                  : Math.max(
                      0,
                      Math.min(displayedMessages.length - MAX_DOTS, fullActiveIdx - 24),
                    );
              const minimapMsgs = displayedMessages.slice(winStart, winStart + MAX_DOTS);
              const activeIdx = Math.max(
                0,
                Math.min(minimapMsgs.length - 1, fullActiveIdx - winStart),
              );
              const nearRadius = 5;
              const maxDist = Math.max(1, minimapMsgs.length - 1);
              return (
                <div
                  aria-label="会话进度导航"
                  className="w-5 shrink-0 flex flex-col items-center justify-center py-3 pr-1 select-none"
                >
                  {minimapMsgs.map((m, idx) => {
                    const isHuman = m.sender_handle === "human";
                    const isDecision = m.msg_type === "decision_card" && !m.is_resolved;
                    const dist = Math.abs(idx - activeIdx);
                    const isActive = idx === activeIdx;
                    const isDistant = dist > nearRadius && !isDecision;
                    const distRatio = Math.min(
                      1,
                      Math.max(0, (dist - nearRadius) / Math.max(1, maxDist - nearRadius)),
                    );
                    const barOpacity = isHuman
                      ? Number((0.72 - distRatio * 0.42).toFixed(2))
                      : Number((0.46 - distRatio * 0.28).toFixed(2));
                    const indicatorStyle = isDistant
                      ? ({ ["--bar-op" as string]: barOpacity } as CSSProperties)
                      : undefined;
                    const shapeCls = isDistant
                      ? "w-[3px] h-[9px] rounded-full opacity-[var(--bar-op)] group-hover/dot:opacity-100 group-hover/dot:scale-x-125 group-hover/dot:scale-y-110"
                      : isActive
                        ? "w-[6.5px] h-[6.5px] rounded-full shadow-sm"
                        : isDecision
                          ? "w-[6px] h-[6px] rounded-full"
                          : "w-[4.5px] h-[4.5px] rounded-full group-hover/dot:scale-150";
                    const colorCls = isDecision
                      ? "bg-[#eab308]"
                      : isHuman
                        ? isActive
                          ? "bg-[var(--primary)] ring-2 ring-[var(--primary)]/25"
                          : "bg-[var(--primary)]/85 group-hover/dot:bg-[var(--primary)]"
                        : isActive
                          ? "bg-[var(--fg)]/80 ring-2 ring-[var(--fg)]/15"
                          : isDistant
                            ? "bg-[var(--muted)] group-hover/dot:bg-[var(--fg)]/75"
                            : "bg-[var(--muted)]/45 group-hover/dot:bg-[var(--fg)]/75";
                    return (
                      <button
                        key={m.id}
                        type="button"
                        onClick={() => {
                          activeMsgIdRef.current = m.id;
                          setActiveMsgId(m.id);
                          document
                            .getElementById(`msg-${m.id}`)
                            ?.scrollIntoView({ behavior: "smooth", block: "center" });
                        }}
                        title={`@${m.sender_handle}: ${m.summary_text.slice(0, 48)}`}
                        className="group/dot w-4 py-[2.5px] flex items-center justify-center focus:outline-none"
                      >
                        <span
                          style={indicatorStyle}
                          className={`block transition-all duration-150 ${shapeCls} ${colorCls}`}
                        />
                      </button>
                    );
                  })}
                </div>
              );
            })()}
          </div>

          {/* Composer */}
          <div className="relative shrink-0 p-3 border-t border-[var(--border)] bg-[var(--card)]">
            {mentionPickerOpen && room && (() => {
              const explicitMentions = parseMentions(input);
              return (
                <div
                  data-popover
                  className="absolute bottom-full left-3 mb-1.5 z-40 min-w-[228px] p-1.5 rounded-xl border border-[var(--border)] bg-[var(--card)] shadow-xl space-y-0.5 text-xs"
                >
                  <div className="px-2.5 py-1 text-[10px] text-[var(--muted)]">
                    {tr("本条消息临时指定（不改房间模式）", "Override for this message only")}
                  </div>
                  {agents.map((a) => {
                    const selected = hasMention(input, a.handle);
                    return (
                      <button
                        key={a.id}
                        onClick={() => {
                          toggleMention(a.handle);
                          setMentionPickerOpen(false);
                        }}
                        className={`w-full px-2.5 py-1.5 rounded-md text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                          selected ? "text-[var(--primary)] font-medium" : "text-[var(--fg)]"
                        }`}
                      >
                        <span className="truncate">@{a.handle}</span>
                        <span className="inline-flex items-center gap-1.5 shrink-0">
                          <span
                            className={`px-1 rounded border text-[9px] font-medium ${agentKindBadge(a).cls}`}
                          >
                            {agentKindBadge(a).label}
                          </span>
                          {selected && <span className="text-[10px]">{tr("已选", "Selected")}</span>}
                        </span>
                      </button>
                    );
                  })}
                  {explicitMentions.length > 0 && (
                    <button
                      onClick={() => {
                        setInput((prev) =>
                          prev
                            .replace(/(^|[\s\u3000])@[a-zA-Z0-9_-]+/g, "$1")
                            .replace(/^\s+/, ""),
                        );
                        setMentionPickerOpen(false);
                      }}
                      className="w-full mt-1 pt-1.5 border-t border-[var(--border)]/60 px-2.5 py-1 rounded-md text-left text-[11px] text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)]"
                    >
                      {tr("恢复房间默认去向", "Reset to room default")}
                    </button>
                  )}
                </div>
              );
            })()}
            {queuedMessages.length > 0 && room && (
              <div className="mb-2 rounded-lg border border-[var(--border)] bg-[var(--bg)]/85 overflow-hidden text-xs">
                <div className="px-2.5 py-1 border-b border-[var(--border)]/60 flex items-center justify-between text-[11px] text-[var(--muted)]">
                  <span className="inline-flex items-center gap-1.5 font-medium">
                    <Clock className="w-3 h-3 text-[var(--primary)] shrink-0" />
                    <span>
                      {tr(`待发送 (${queuedMessages.length})`, `Queued (${queuedMessages.length})`)}
                    </span>
                  </span>
                  <span className="text-[10px] opacity-75">
                    {tr("当前轮完成后按序自动发出", "Sent automatically in order after current turn")}
                  </span>
                </div>
                <div className="divide-y divide-[var(--border)]/45">
                  {queuedMessages.map((q) => {
                    const hasIdleTarget = q.target_handles.some((h) => {
                      const targetAgent = agents.find(
                        (a) => a.handle.toLowerCase() === h.toLowerCase(),
                      );
                      return targetAgent && targetAgent.adapter_type !== "mcp_client"
                        ? !isAgentBusy(targetAgent, mcpStates)
                        : false;
                    });
                    return (
                      <div
                        key={q.id}
                        className="group flex items-center justify-between gap-2 px-2.5 py-1 text-[11px] hover:bg-[var(--card)]/70 transition-colors"
                      >
                        <span className="inline-flex items-center gap-1.5 min-w-0">
                          <span className="font-medium text-[var(--primary)] shrink-0">
                            {q.target_handles.map((h) => `@${h}`).join(" ")}
                          </span>
                          {q.reply_to_id && (
                            <CornerUpLeft className="w-3 h-3 text-[var(--muted)] shrink-0" />
                          )}
                          <span className="truncate text-[var(--fg)]/90">
                            {q.text.replace(/\s+/g, " ")}
                          </span>
                        </span>
                        <div className="inline-flex items-center gap-1 shrink-0">
                          {hasIdleTarget && (
                            <button
                              type="button"
                              onClick={async () => {
                                try {
                                  const n = await api.flushQueuedMessage(room.id, q.id);
                                  await loadSnapshot(room.id);
                                  if (n > 0) {
                                    logUiSuccess("已立即发送恢复的待发送消息", { source: "Hub" });
                                  }
                                } catch {
                                  // Logged by api.flushQueuedMessage
                                }
                              }}
                              title={tr(
                                "目标成员当前已空闲，点击立即发出此消息",
                                "Target is idle; click to send now",
                              )}
                              className="px-1.5 py-0.5 rounded bg-[var(--primary)]/12 text-[var(--primary)] hover:bg-[var(--primary)]/20 text-[10px] font-medium transition"
                            >
                              {tr("立即发送", "Send now")}
                            </button>
                          )}
                          <button
                            type="button"
                            onClick={async () => {
                              try {
                                const cancelled = await api.cancelQueuedMessage(room.id, q.id);
                                if (activeRoomIdRef.current === room.id) {
                                  await loadSnapshot(room.id);
                                }
                                if (cancelled) {
                                  restoreToComposer(
                                    q.text,
                                    q.image_path ? [q.image_path] : [],
                                    q.reply_to_id ?? null,
                                    "merge",
                                  );
                                  logUiSuccess(
                                    tr(
                                      "已取消待发送消息，内容已放回输入框",
                                      "Queued message removed and restored to input",
                                    ),
                                    { source: "Hub" },
                                  );
                                } else {
                                  logUiWarn(
                                    tr(
                                      "该消息已进入发送流程或已被移除",
                                      "This message is already sending or removed",
                                    ),
                                    { source: "Hub" },
                                  );
                                }
                              } catch {
                                // Logged by api.cancelQueuedMessage
                              }
                            }}
                            title="取消此条待发送消息"
                            className="p-0.5 rounded text-[var(--muted)] hover:text-[#ef4444] shrink-0 transition"
                          >
                            <X className="w-3 h-3" />
                          </button>
                        </div>
                      </div>
                    );
                  })}
                </div>
              </div>
            )}
            {replyTarget && (
              <div className="mb-2 px-2.5 py-1.5 rounded-lg bg-[var(--bg)] border border-[var(--primary)]/40 text-xs flex items-center justify-between gap-2 text-[var(--muted)]">
                <span className="inline-flex items-center gap-1.5 min-w-0">
                  <CornerUpLeft className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                  <span className="truncate">
                    <span className="font-medium text-[var(--fg)]">
                      引用 @{replyTarget.sender_handle}
                    </span>
                    ：{replyTarget.summary_text.replace(/\s+/g, " ").slice(0, 88)}
                  </span>
                </span>
                <button
                  onClick={() => setReplyTarget(null)}
                  title="取消引用"
                  className="p-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] shrink-0"
                >
                  <X className="w-3.5 h-3.5" />
                </button>
              </div>
            )}
            {quotedArtifact && (
              <div className="mb-2 px-2.5 py-1.5 rounded-lg bg-[var(--bg)] border border-[var(--primary)]/40 text-xs flex items-center justify-between gap-2 text-[var(--muted)]">
                <span className="inline-flex items-center gap-1.5 min-w-0">
                  <CornerUpLeft className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                  <span className="truncate">
                    <span className="font-medium text-[var(--fg)]">
                      {tr(
                        `引用产物「${quotedArtifact.title}」 v${quotedArtifact.active_version}`,
                        `Artifact "${quotedArtifact.title}" v${quotedArtifact.active_version}`,
                      )}
                    </span>
                    ：{quotedArtifact.latest_content.replace(/\s+/g, " ").slice(0, 88)}
                  </span>
                </span>
                <button
                  onClick={() => {
                    setQuotedArtifact(null);
                    iteratingArtifactIdRef.current = null;
                  }}
                  title={tr("取消引用产物", "Remove artifact quote")}
                  className="p-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] shrink-0"
                >
                  <X className="w-3.5 h-3.5" />
                </button>
              </div>
            )}
            {pastedImages.length > 0 && (
              <div className="mb-2 px-2.5 py-1.5 rounded-lg bg-[var(--bg)] border border-[var(--border)] text-xs flex flex-wrap items-center gap-2 text-[var(--muted)]">
                {pastedImages.map((imgPath) => (
                  <div
                    key={imgPath}
                    className="relative group/img flex items-center gap-1.5 pr-1 rounded-md border border-[var(--border)] bg-[var(--card)] overflow-hidden"
                  >
                    {pastedPreviews[imgPath] ? (
                      <img
                        src={pastedPreviews[imgPath]}
                        alt={imgPath.split(/[\\/]/).pop() ?? "image"}
                        className="w-10 h-10 object-cover shrink-0"
                      />
                    ) : (
                      <div className="w-10 h-10 flex items-center justify-center text-[10px] shrink-0">
                        IMG
                      </div>
                    )}
                    <span className="max-w-[96px] truncate font-mono text-[10px]">
                      {imgPath.split(/[\\/]/).pop()}
                    </span>
                    <button
                      type="button"
                      onClick={() =>
                        setPastedImages((prev) => prev.filter((p) => p !== imgPath))
                      }
                      title={tr("移除图片", "Remove image")}
                      className="p-0.5 rounded hover:bg-[var(--bg)] hover:text-[var(--fg)] shrink-0"
                    >
                      <X className="w-3 h-3" />
                    </button>
                  </div>
                ))}
                <span className="text-[10px] ml-auto opacity-75">
                  {pastedImages.length}/6
                </span>
              </div>
            )}
            {unreadyMentionedGuis.length > 0 && (
              <div className="mb-1.5 px-2.5 py-1 rounded-lg border border-[#eab308]/50 bg-[#eab308]/10 text-[11px] flex flex-wrap items-center justify-between gap-2 text-[var(--fg)]">
                <span>
                  @{unreadyMentionedGuis[0].handle} 当前「
                  {getGuiStepLabel(unreadyMentionedGuis[0]).text}
                  」，发送后会进入离线队列，需完成接入并开启值班监听后才会接单。
                </span>
                <button
                  type="button"
                  onClick={() => {
                    const target = unreadyMentionedGuis[0];
                    setSelectedGuideIdeId(target.handle);
                    setGuideCollapsed(false);
                    localStorage.setItem("agora-guide-collapsed", "0");
                    setClearedRoomIds((prev) => {
                      if (!room || !prev[room.id]) return prev;
                      const next = { ...prev };
                      delete next[room.id];
                      return next;
                    });
                    if (messages.length > 0 || workingAgents.length > 0) {
                      setGuideModalOpen(true);
                    }
                  }}
                  className="text-[var(--primary)] font-medium hover:underline shrink-0"
                >
                  查看指引
                </button>
              </div>
            )}
            <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-2 focus-within:border-[var(--primary)] transition">
              <textarea
                ref={textareaRef}
                rows={1}
                value={input}
                onChange={(e) => setInput(e.target.value)}
                onPaste={handlePaste}
                onKeyDown={(e) => {
                  // Guard Chinese/CJK IME composition so pressing Enter to confirm pinyin never misfires Send.
                  if (e.nativeEvent.isComposing || e.keyCode === 229) return;
                  if (e.key === "Enter" && !e.shiftKey) {
                    e.preventDefault();
                    handleSend();
                  }
                }}
                disabled={!room}
                placeholder={
                  busyCliAgents.length === 1
                    ? tr(
                        `发消息将进入 @${busyCliAgents[0].handle} 待发送列表（本轮完成后自动发出），或 @ 其他成员...`,
                        `Message will queue for @${busyCliAgents[0].handle} after current turn, or @mention another agent...`,
                      )
                    : busyCliAgents.length > 1
                      ? tr(
                          `${busyCliAgents.map((a) => `@${a.handle}`).join(" ")} 执行中；直接发消息将加入待发送，或 @ 指定成员...`,
                          `${busyCliAgents.map((a) => `@${a.handle}`).join(" ")} running; message will queue or @mention a specific agent...`,
                        )
                      : workingAgents.length > 0 && primaryWorkingAgent
                        ? tr(
                            `@${primaryWorkingAgent.handle} 执行中，输入消息或 @ 指定成员...`,
                            `@${primaryWorkingAgent.handle} is working; type a message or @mention...`,
                          )
                        : tr(
                            "发消息，Shift+Enter 换行，支持粘贴代码或截图...",
                            "Send a message (Shift+Enter for newline, paste code or screenshots)...",
                          )
                }
                className="w-full bg-transparent text-xs leading-relaxed px-1 pb-1.5 resize-none max-h-[132px] overflow-y-auto scroll-thin focus:outline-none disabled:opacity-50"
              />
              <div className="flex items-center justify-between pt-1.5 border-t border-[var(--border)]/60 text-xs">
                <div className="flex items-center gap-1 text-[var(--muted)]" data-popover>
                  <button
                    disabled={!room}
                    onClick={() => setMentionPickerOpen((v) => !v)}
                    title={tr("当前发送对象，点击切换或选择成员", "Active target, click to pick agent")}
                    className={`inline-flex items-center gap-1 px-2 py-0.5 rounded-md border text-[11px] font-medium disabled:opacity-40 ${
                      effectiveTarget?.mode === "queue"
                        ? "border-[#eab308]/45 bg-[#eab308]/12 text-[#eab308]"
                        : effectiveTarget?.mode === "explicit"
                          ? "border-[var(--primary)]/45 bg-[var(--primary)]/12 text-[var(--primary)]"
                          : "border-[var(--border)] bg-[var(--card)] text-[var(--fg)]/85 hover:border-[var(--primary)]"
                    }`}
                  >
                    <span>
                      {effectiveTarget
                        ? effectiveTarget.mode === "auto" || effectiveTarget.mode === "lead"
                          ? tr(`默认：${effectiveTarget.label}`, `Default: ${effectiveTarget.label}`)
                          : `→ ${effectiveTarget.label}`
                        : tr("@ 临时点名", "@ Mention")}
                    </span>
                    {effectiveTarget?.mode === "queue" && (
                      <span className="text-[10px] opacity-85">{tr("排队", "Queued")}</span>
                    )}
                    <ChevronDown className="w-3 h-3 opacity-70" />
                  </button>
                  <button
                    disabled={!room}
                    onClick={async () => {
                      const picked = await open({
                        multiple: true,
                        filters: [{ name: "Images", extensions: ["png", "jpg", "jpeg", "webp"] }],
                      });
                      const list = Array.isArray(picked)
                        ? picked.filter((x): x is string => typeof x === "string")
                        : typeof picked === "string"
                          ? [picked]
                          : [];
                      if (list.length > 0) {
                        setPastedImages((prev) => {
                          const next = [...prev];
                          for (const p of list) {
                            if (!next.includes(p) && next.length < 6) {
                              next.push(p);
                            }
                          }
                          if (prev.length + list.length > 6) {
                            logUiWarn(
                              tr("单条消息最多附带 6 张图片", "Up to 6 images per message"),
                              { source: "UI" },
                            );
                          }
                          return next;
                        });
                      }
                    }}
                    title={tr("选择本地图片或直接 Ctrl+V 粘贴截图", "Attach image or press Ctrl+V to paste")}
                    className="px-2 py-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] inline-flex items-center gap-1 disabled:opacity-40"
                  >
                    <Paperclip className="w-3 h-3" /> {tr("附带图片", "Image")}
                  </button>
                </div>
                <div className="flex items-center gap-1.5">
                  {workingAgents.length > 0 && (
                    <div className="relative" data-popover>
                      <button
                        disabled={!room}
                        onClick={async () => {
                          if (!room) return;
                          if (workingAgents.length > 1) {
                            setStopMenuOpen((v) => !v);
                            return;
                          }
                          const only = workingAgents[0];
                          const targetRoomId = room.id;
                          try {
                            const stopped = await api.stopAgent(targetRoomId, only.handle);
                            if (activeRoomIdRef.current !== targetRoomId) return;
                            if (stopped) {
                              setLiveStreams((prev) => {
                                if (!(only.handle in prev)) return prev;
                                const next = { ...prev };
                                delete next[only.handle];
                                return next;
                              });
                              setLiveTraces((prev) => {
                                if (!(only.handle in prev)) return prev;
                                const next = { ...prev };
                                delete next[only.handle];
                                return next;
                              });
                            }
                            await loadSnapshot(targetRoomId);
                            if (stopped) {
                              logUiSuccess(
                                `已中止 @${only.handle}（已产出内容将自动保留并标记「已中断」）`,
                                { source: "Hub" },
                              );
                            } else {
                              logUiWarn(`@${only.handle} 已结束执行`, { source: "Hub" });
                            }
                          } catch {
                            // Logged by api.stopAgent
                          }
                        }}
                        title={
                          workingAgents.length > 1
                            ? tr("选择要单独中止的成员，或一键全部中止", "Stop a specific agent or all running agents")
                            : tr(
                                `立即中止 @${workingAgents[0].handle} 并保留已产出内容`,
                                `Stop @${workingAgents[0].handle} and keep generated output`,
                              )
                        }
                        className="inline-flex items-center gap-1 px-2.5 py-1 rounded-md border border-[#ef4444]/40 text-[#ef4444] hover:bg-[#ef4444]/10 font-medium"
                      >
                        <Square className="w-3 h-3" />
                        <span>{tr("中止", "Stop")}</span>
                        {workingAgents.length > 1 && (
                          <ChevronDown className="w-3 h-3 opacity-80" />
                        )}
                      </button>
                      {stopMenuOpen && workingAgents.length > 1 && room && (
                        <div className="absolute right-0 bottom-full mb-1.5 z-40 w-44 p-1 rounded-lg border border-[var(--border)] bg-[var(--card)] shadow-xl space-y-0.5 text-xs">
                          <div className="px-2 py-0.5 text-[10px] text-[var(--muted)]">
                            {tr("选择中止对象", "Choose target to stop")}
                          </div>
                          {workingAgents.map((a) => (
                            <button
                              key={a.id}
                              type="button"
                              onClick={async () => {
                                setStopMenuOpen(false);
                                const targetRoomId = room.id;
                                try {
                                  const stopped = await api.stopAgent(targetRoomId, a.handle);
                                  if (activeRoomIdRef.current !== targetRoomId) return;
                                  if (stopped) {
                                    setLiveStreams((prev) => {
                                      if (!(a.handle in prev)) return prev;
                                      const next = { ...prev };
                                      delete next[a.handle];
                                      return next;
                                    });
                                    setLiveTraces((prev) => {
                                      if (!(a.handle in prev)) return prev;
                                      const next = { ...prev };
                                      delete next[a.handle];
                                      return next;
                                    });
                                  }
                                  await loadSnapshot(targetRoomId);
                                  if (stopped) {
                                    logUiSuccess(
                                      `已中止 @${a.handle}（已产出内容已保留并标记「已中断」）`,
                                      { source: "Hub" },
                                    );
                                  } else {
                                    logUiWarn(`@${a.handle} 已结束执行`, { source: "Hub" });
                                  }
                                } catch {
                                  // Logged by api.stopAgent
                                }
                              }}
                              className="w-full px-2 py-1.5 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] text-[var(--fg)]"
                            >
                              <span className="truncate">中止 @{a.handle}</span>
                              <Square className="w-2.5 h-2.5 text-[#ef4444] shrink-0" />
                            </button>
                          ))}
                          <div className="pt-1 mt-1 border-t border-[var(--border)]/70">
                            <button
                              type="button"
                              onClick={async () => {
                                setStopMenuOpen(false);
                                const targetRoomId = room.id;
                                try {
                                  const stopped = await api.stopRoom(targetRoomId);
                                  if (activeRoomIdRef.current !== targetRoomId) return;
                                  setLiveStreams({});
                                  setLiveTraces({});
                                  await loadSnapshot(targetRoomId);
                                  logUiSuccess(
                                    stopped > 0
                                      ? `已全部中止 ${stopped} 个运行中任务`
                                      : "已复位房间状态",
                                    { source: "Hub" },
                                  );
                                } catch {
                                  // Logged by api.stopRoom
                                }
                              }}
                              className="w-full px-2 py-1.5 rounded text-left font-medium text-[#ef4444] hover:bg-[#ef4444]/10"
                            >
                              {tr(`全部中止 (${workingAgents.length})`, `Stop All (${workingAgents.length})`)}
                            </button>
                          </div>
                        </div>
                      )}
                    </div>
                  )}
                  <button
                    disabled={!room || (!input.trim() && pastedImages.length === 0)}
                    onClick={handleSend}
                    className="inline-flex items-center gap-1 px-3 py-1 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90 disabled:opacity-40"
                  >
                    <Send className="w-3 h-3" /> {tr("发送", "Send")}
                  </button>
                </div>
              </div>
            </div>
          </div>
        </main>

        {/* Center <-> Right Razor-Thin 1px Resizable Splitter & Collapsible Right Inspector */}
        {!rightCollapsed && (
          <>
            <div
              onMouseDown={(e) => startResize("right", e.clientX)}
              onDoubleClick={() => setRightWidth(360)}
              title={tr("拖动调整审查栏宽度 · 双击恢复默认", "Drag to resize inspector · Double-click to reset")}
              className="relative w-[1px] shrink-0 bg-[var(--border)] cursor-col-resize group z-20"
            >
              <div className="absolute inset-y-0 -left-[4px] -right-[4px] group-hover:bg-[var(--primary)]/25 transition-colors" />
            </div>

            <InspectorPane
              room={room}
              agents={agents}
              worktrees={snapshot?.worktrees ?? []}
              artifacts={artifacts}
              skills={skills}
              mcpServers={mcpServers}
              meshInfo={meshInfo}
              roomWorking={workingAgents.length > 0}
              width={rightWidth}
              onRefreshRoom={handleRefreshRoom}
              onRefreshArtifacts={handleRefreshArtifacts}
              onRefreshMesh={loadMesh}
              onSyncAssets={syncAssets}
              onSendInlineComment={handleSendInlineComment}
              onDispatchPrompt={handleDispatchPrompt}
              onQuoteArtifactToChat={handleQuoteArtifactToChat}
              onPinArtifactToContext={handlePinArtifactToContext}
              onJumpToMessage={handleJumpToMessage}
              onUseSkill={handleUseSkill}
              onBindRoomDirectory={handleBindRoomDirectory}
              externalSkillDraft={externalSkillDraft}
              onCollapse={handleCollapseRight}
            />
          </>
        )}
      </div>

      {/* Resizable Bottom Log Drawer (Ctrl+`) & Floating Toast Notifications */}
      <LogDrawer />
      <ToastHost />

      {/* Add Universal Harness / Remote Node Agent Modal */}
      {addAgentOpen && (
        <div
          onClick={() => setAddAgentOpen(false)}
          className="fixed inset-0 bg-black/60 flex items-center justify-center z-50"
        >
          <div
            onClick={(e) => e.stopPropagation()}
            className="w-[430px] rounded-xl border border-[var(--border)] bg-[var(--card)] p-4 space-y-3 text-xs shadow-2xl"
          >
            <div className="font-semibold text-sm">
              {tr("添加协作成员（全 Harness / 跨机节点）", "Add Collaborator (Any Harness / Remote Node)")}
            </div>
            <div className="space-y-1">
              <label className="text-[var(--muted)]">
                {tr("成员 Handle（无需 @）", "Agent Handle (without @)")}
              </label>
              <input
                value={agentHandle}
                onChange={(e) => setAgentHandle(e.target.value)}
                placeholder={tr(
                  "例如 mac-claude / workbuddy / deepseek-review",
                  "e.g. mac-claude / workbuddy / deepseek-review",
                )}
                className="w-full px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] focus:outline-none focus:border-[var(--primary)]"
              />
            </div>
            <div className="grid grid-cols-2 gap-2">
              <div className="space-y-1">
                <label className="text-[var(--muted)]">
                  {tr("引擎 / Harness", "Engine / Harness")}
                </label>
                <select
                  value={agentPreset}
                  onChange={(e) => setAgentPreset(e.target.value)}
                  className="w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)]"
                >
                  <option value="hermes">Hermes CLI</option>
                  <optgroup label={tr("ACP 长连接（零冷启动 · 推荐）", "ACP Persistent (Zero Cold-Start)")}>
                    <option value="agy-acp">Antigravity (ACP · agy acp)</option>
                    <option value="claude-acp">Claude Code (ACP · claude-agent-acp)</option>
                    <option value="codex-acp">Codex (ACP · codex-acp)</option>
                    <option value="gemini-acp">Gemini CLI (ACP · --experimental-acp)</option>
                    <option value="opencode-acp">OpenCode (ACP · opencode acp)</option>
                    <option value="kiro-acp">Kiro CLI (ACP · kiro-cli acp)</option>
                    <option value="cursor-acp">Cursor Agent (ACP · cursor-agent acp)</option>
                    <option value="custom-acp">{tr("自定义 ACP 服务...", "Custom ACP Server...")}</option>
                  </optgroup>
                  <optgroup label={tr("标准 CLI 短进程", "Classic CLI Subprocess")}>
                    <option value="agy-cli">Antigravity CLI (agy -p)</option>
                    <option value="claude">Claude Code</option>
                    <option value="codex">Codex CLI</option>
                    <option value="gemini">Gemini CLI</option>
                    <option value="opencode">OpenCode</option>
                    <option value="aider">Aider</option>
                  </optgroup>
                  <option value="http_openai">OpenAI / DeepSeek / Ollama API</option>
                  <option value="mcp_client">外部 IDE (Cursor/WorkBuddy/QCode)</option>
                </select>
              </div>
              <div className="space-y-1">
                <label className="text-[var(--muted)]">运行位置（本机 / 远端）</label>
                <select
                  value={agentNodeId}
                  onChange={(e) => setAgentNodeId(e.target.value)}
                  className="w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)]"
                >
                  <option value="">本机 (LOCAL)</option>
                  {(meshInfo?.nodes ?? []).map((n) => (
                    <option key={n.node_id} value={n.node_id}>
                      远端: {n.node_name} ({n.os})
                    </option>
                  ))}
                </select>
              </div>
            </div>
            <div className="grid grid-cols-2 gap-2">
              <div className="space-y-1">
                <label className="text-[var(--muted)]">权限模式</label>
                <select
                  value={agentWriteMode}
                  onChange={(e) => setAgentWriteMode(e.target.value as WriteMode)}
                  className="w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)]"
                >
                  <option value="direct">主目录直连协同（推荐，自动快照）</option>
                  <option value="worktree">独立 Worktree（可写隔离）</option>
                  <option value="read_only">主目录只读（审查）</option>
                </select>
              </div>
              <div className="space-y-1">
                <label className="text-[var(--muted)]">
                  {tr("模型覆盖（可选）", "Model Override (optional)")}
                </label>
                <input
                  list="add-agent-models-list"
                  value={agentModel}
                  onChange={(e) => setAgentModel(e.target.value)}
                  placeholder={
                    addPresetModels?.default_model
                      ? tr(
                          `默认: ${addPresetModels.default_model}`,
                          `Default: ${addPresetModels.default_model}`,
                        )
                      : tr("留空跟随默认，或选择/输入模型 ID", "Default, or pick/type model ID")
                  }
                  className="w-full px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] focus:outline-none focus:border-[var(--primary)]"
                />
                <datalist id="add-agent-models-list">
                  {(addPresetModels?.models ?? []).map((m) => (
                    <option key={m.id} value={m.id}>
                      {m.label}
                    </option>
                  ))}
                </datalist>
              </div>
            </div>
            {addPresetModels?.supports_reasoning && (
              <div className="flex items-center justify-between gap-2 text-[11px]">
                <span className="text-[var(--muted)]">{tr("推理强度", "Reasoning Effort")}</span>
                <div className="inline-flex items-center rounded-md border border-[var(--border)] bg-[var(--bg)] overflow-hidden">
                  {["", ...addPresetModels.reasoning_options].map((lvl) => (
                    <button
                      key={lvl || "default"}
                      type="button"
                      onClick={() => setAgentReasoning(lvl)}
                      className={`px-2 py-0.5 capitalize transition ${
                        agentReasoning === lvl
                          ? "bg-[var(--primary)] text-white font-medium"
                          : "text-[var(--muted)] hover:text-[var(--fg)]"
                      }`}
                    >
                      {lvl || tr("默认", "Default")}
                    </button>
                  ))}
                </div>
              </div>
            )}
            {agentPreset === "custom-acp" && (
              <div className="grid grid-cols-2 gap-2 p-2.5 rounded-lg border border-[var(--border)] bg-[var(--bg)]/80">
                <div className="space-y-1">
                  <label className="text-[11px] text-[var(--muted)]">
                    {tr("ACP 可执行文件路径", "ACP Binary Path")}
                  </label>
                  <input
                    value={agentBinPath}
                    onChange={(e) => setAgentBinPath(e.target.value)}
                    placeholder={tr("例如 /usr/local/bin/my-acp", "e.g. /usr/local/bin/my-acp")}
                    className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none focus:border-[var(--primary)]"
                  />
                </div>
                <div className="space-y-1">
                  <label className="text-[11px] text-[var(--muted)]">
                    {tr("启动参数（空格分隔）", "Args (space-separated)")}
                  </label>
                  <input
                    value={agentExtraArgs}
                    onChange={(e) => setAgentExtraArgs(e.target.value)}
                    placeholder={tr("例如 acp --stdio", "e.g. acp --stdio")}
                    className="w-full px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] text-xs focus:outline-none focus:border-[var(--primary)]"
                  />
                </div>
              </div>
            )}
            {agentPreset === "mcp_client" && (
              <div className="p-2.5 rounded-lg border border-[var(--border)] bg-[var(--bg)]/80 flex items-center justify-between gap-2">
                <span className="text-[11px] text-[var(--muted)] leading-relaxed">
                  未自动识别的外部 IDE，可复制标准 MCP JSON 粘贴至客户端配置后重启接入。
                </span>
                <button
                  type="button"
                  onClick={() => copyIdeMcpConfig(agentHandle || "my-ide")}
                  className="shrink-0 inline-flex items-center gap-1 px-2 py-1 rounded border border-[var(--border)] bg-[var(--card)] hover:border-[var(--primary)] hover:text-[var(--primary)] text-[11px] font-medium transition"
                >
                  <Plug className="w-3 h-3" /> 复制 MCP JSON
                </button>
              </div>
            )}
            {harnesses.length > 0 && (
              <div className="text-[var(--muted)] pt-1">
                本机已检测到 CLI：
                {harnesses
                  .filter((h) => h.available)
                  .map((h) => h.id)
                  .join(", ") || "仅内置适配器"}
              </div>
            )}
            <div className="flex justify-end gap-2 pt-2">
              <button
                onClick={() => setAddAgentOpen(false)}
                className="px-3 py-1.5 rounded-md border border-[var(--border)] text-[var(--muted)]"
              >
                取消
              </button>
              <button
                onClick={handleAddAgent}
                className="px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium"
              >
                加入群聊
              </button>
            </div>
          </div>
        </div>
      )}

      {/* New Workspace Modal */}
      {newRoomOpen && (
        <div
          onClick={() => setNewRoomOpen(false)}
          className="fixed inset-0 bg-black/55 flex items-center justify-center z-50"
        >
          <div
            onClick={(e) => e.stopPropagation()}
            className="w-[420px] rounded-xl border border-[var(--border)] bg-[var(--card)] p-4 space-y-3 text-xs shadow-2xl"
          >
            <div className="font-semibold text-sm">新建工作区</div>
            <div className="space-y-1">
              <label className="text-[var(--muted)]">工作区名称</label>
              <input
                autoFocus
                value={newRoomName}
                onChange={(e) => setNewRoomName(e.target.value)}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && newRoomName.trim()) {
                    e.preventDefault();
                    handleCreateRoom();
                  }
                }}
                placeholder="例如 方案讨论 / my-backend"
                className="w-full px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] focus:outline-none focus:border-[var(--primary)]"
              />
            </div>
            <div className="space-y-1">
              <div className="flex items-center justify-between">
                <label className="text-[var(--muted)]">工作目录（可选）</label>
                <span className="text-[11px] text-[var(--muted)]">留空即建自由讨论工作区</span>
              </div>
              <div className="flex gap-1.5">
                <input
                  value={newRoomPath}
                  onChange={(e) => setNewRoomPath(e.target.value)}
                  placeholder="留空纯聊天；或选代码仓库 / 文件夹"
                  className="flex-1 px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] font-mono focus:outline-none focus:border-[var(--primary)]"
                />
                <button
                  onClick={handlePickFolder}
                  className="px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30"
                >
                  浏览
                </button>
              </div>
            </div>
            <div className="flex justify-end gap-2 pt-2">
              <button
                onClick={() => setNewRoomOpen(false)}
                className="px-3 py-1.5 rounded-md border border-[var(--border)] text-[var(--muted)]"
              >
                取消
              </button>
              <button
                disabled={!newRoomName.trim()}
                onClick={handleCreateRoom}
                className="px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium disabled:opacity-40"
              >
                创建工作区
              </button>
            </div>
          </div>
        </div>
      )}

      {/* Settings Modal (R-19 + R-31 Two-tier Collab & Resilience) */}
      <SettingsModal
        open={settingsOpen}
        onClose={() => setSettingsOpen(false)}
        theme={theme}
        onSelectTheme={(next) => setTheme(next)}
        initialSection={settingsInitialSection}
        initialScope={settingsInitialScope}
        room={room}
        agents={agents}
        onPolicySaved={() => {
          if (room) void loadSnapshot(room.id);
        }}
      />

      {/* Quick Guide Modal (? 指引) */}
      {guideModalOpen && (
        <div
          onClick={() => setGuideModalOpen(false)}
          className="fixed inset-0 bg-black/55 flex items-center justify-center z-50 p-4"
        >
          <div
            onClick={(e) => e.stopPropagation()}
            className="max-w-md w-full rounded-xl border border-[var(--border)] bg-[var(--card)] p-4 space-y-3 text-xs shadow-2xl"
          >
            <div className="flex items-center justify-between border-b border-[var(--border)] pb-2">
              <span className="font-semibold text-sm">
                {tr("Agora 成员接入与协作指引", "Agora Onboarding & Collaboration Guide")}
              </span>
              <button
                type="button"
                onClick={() => setGuideModalOpen(false)}
                className="text-[var(--muted)] hover:text-[var(--fg)]"
              >
                {tr("关闭", "Close")}
              </button>
            </div>
            <div className="space-y-2 text-[var(--muted)] leading-relaxed">
              <p>
                <strong className="text-[var(--fg)]">
                  {tr("CLI / API 成员：", "CLI / API Agents:")}
                </strong>{" "}
                {tr(
                  "开箱即用，在群里直接发消息或 @handle 即可自动拉起执行。",
                  "Ready out of the box — send a message or @handle in the room to run them automatically.",
                )}
              </p>
              <p>
                <strong className="text-[var(--fg)]">
                  {tr("外部 GUI IDE 3 步接入：", "Connect External GUI IDEs in 3 Steps:")}
                </strong>{" "}
                {tr(
                  "① 在左侧「可接入」或成员栏点插头注入 MCP 配置（移动主程序目录后若提示路径已变更，点击一键更新）；② 到外部 IDE 的 MCP 设置里开启 agora 开关并刷新（成功后状态自动变为「已连通 · 待值班」）；③ 复制持续值班指令粘贴进 IDE 对话框并发送，变为「值班监听中」即可秒级接单。",
                  "1) Click the plug icon on the left sidebar to inject Agora MCP config (update path if you moved the app binary); 2) Enable the `agora` MCP server in your IDE settings and refresh (status becomes Connected); 3) Copy the on-duty prompt into your IDE chat — once Listening, it receives @mentions in real time.",
                )}
              </p>
              <p>
                <strong className="text-[var(--fg)]">
                  {tr("持续接单与安全保护：", "Continuous Duty & Git Safety:")}
                </strong>{" "}
                {tr(
                  "保持外部 IDE 值班对话标签开启即可；若手动停止或遇 superseded，悬停左侧成员卡再复制一次值班指令即可。绑定本地目录后，直连改代码前会自动创建 Git 检查点快照，支持单成员切换 Worktree 隔离。",
                  "Keep the IDE on-duty chat tab open; if stopped or superseded, hover the agent card and copy the prompt again. When bound to a local Git repo, automatic Git-ref checkpoints are taken before direct edits, and individual agents can switch to isolated Worktrees.",
                )}
              </p>
            </div>
            <div className="flex justify-end pt-1">
              <button
                type="button"
                onClick={() => setGuideModalOpen(false)}
                className="px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium"
              >
                {tr("知道了", "Got it")}
              </button>
            </div>
          </div>
        </div>
      )}
      {/* Raycast / Linear Style Floating Per-Agent Model & Reasoning Popover (R-26) */}
      {modelPopover &&
        room &&
        (() => {
          const targetAgent = agents.find((a) => a.id === modelPopover.agentId);
          if (!targetAgent) return null;
          const info = agentModelsMap[targetAgent.id];
          const isLoading = modelLoadingId === targetAgent.id;
          const engineKey =
            typeof targetAgent.adapter_config?.preset === "string" &&
            targetAgent.adapter_config.preset
              ? targetAgent.adapter_config.preset
              : targetAgent.adapter_type;
          const recentList = recentModelsByEngine[engineKey] ?? [];
          const q = modelSearch.trim().toLowerCase();
          const allModels = info?.models ?? [];
          const filteredModels = q
            ? allModels.filter(
                (m) =>
                  m.id.toLowerCase().includes(q) || m.label.toLowerCase().includes(q),
              )
            : allModels;
          const exactMatch =
            q.length > 0 &&
            allModels.some((m) => m.id.toLowerCase() === q);
          const extraRecent = recentList.filter(
            (id) =>
              !allModels.some((m) => m.id === id) &&
              (!q || id.toLowerCase().includes(q)),
          );
          const sourceLabel =
            info?.source === "acp_live"
              ? tr("ACP 实时", "ACP Live")
              : info?.source === "cli_live" || info?.source === "http_live"
                ? tr("实时探测", "Live")
                : tr("预置列表", "Preset");
          const fromCard = modelPopover.fromErrorCard === true;
          const hasParkedTurn = (snapshot?.pending_turns ?? []).some(
            (p) => p.agent_handle.toLowerCase() === targetAgent.handle.toLowerCase(),
          );
          const resumePolicy = snapshot?.resolved_policy?.on_model_switch_resume ?? "error_card_only";
          const willAutoResume =
            hasParkedTurn &&
            (resumePolicy === "always_auto" ||
              (resumePolicy === "error_card_only" && fromCard));
          const canonicalEng = canonicalEngineKey(targetAgent);
          const effectiveFallbacks =
            targetAgent.fallback_models !== undefined && targetAgent.fallback_models !== null
              ? targetAgent.fallback_models
              : (snapshot?.resolved_policy?.engine_fallback_models?.[canonicalEng] ?? []);

          return (
            <div
              data-popover
              style={{ top: modelPopover.top, left: modelPopover.left }}
              className="fixed z-50 w-[304px] rounded-xl border border-[var(--border)] bg-[var(--card)] shadow-2xl text-xs overflow-hidden flex flex-col"
            >
              {hasParkedTurn && (
                <div className="px-3 py-1.5 bg-[var(--primary)]/12 border-b border-[var(--primary)]/25 text-[10.5px] text-[var(--primary)] font-medium">
                  {willAutoResume
                    ? tr("存在挂起任务：切换模型后将自动续跑", "Parked turn: will auto-resume after switching")
                    : tr("存在挂起任务：切完后请点卡片「重试本轮」", "Parked turn: click Retry Turn after switching")}
                </div>
              )}
              {/* Header */}
              <div className="px-3 py-2 border-b border-[var(--border)] bg-[var(--bg)]/60 flex items-center justify-between gap-2">
                <div className="flex items-center gap-1.5 min-w-0">
                  <span className="font-semibold truncate">@{targetAgent.handle}</span>
                  <span className="px-1.5 py-0.5 rounded bg-[var(--bg)] border border-[var(--border)] text-[10px] text-[var(--muted)] shrink-0">
                    {isLoading ? tr("探测中...", "Probing...") : sourceLabel}
                  </span>
                </div>
                <div className="flex items-center gap-1 shrink-0">
                  <button
                    type="button"
                    onClick={() => void fetchAgentModels(targetAgent.id, true)}
                    disabled={isLoading}
                    title={tr("强制重新拉取最新可用模型", "Force refresh available models")}
                    className="p-1 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)] disabled:opacity-40"
                  >
                    <RefreshCw className={`w-3.5 h-3.5 ${isLoading ? "animate-spin" : ""}`} />
                  </button>
                  <button
                    type="button"
                    onClick={() => setModelPopover(null)}
                    className="p-1 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <X className="w-3.5 h-3.5" />
                  </button>
                </div>
              </div>

              {/* Search / Custom Model Input */}
              <div className="p-2 border-b border-[var(--border)]/70">
                <div className="relative">
                  <Search className="w-3.5 h-3.5 text-[var(--muted)] absolute left-2.5 top-1/2 -translate-y-1/2 pointer-events-none" />
                  <input
                    autoFocus
                    value={modelSearch}
                    onChange={(e) => setModelSearch(e.target.value)}
                    onKeyDown={async (e) => {
                      if (e.key === "Enter" && modelSearch.trim()) {
                        e.preventDefault();
                        const pick =
                          filteredModels.length === 1 && !exactMatch
                            ? filteredModels[0].id
                            : modelSearch.trim();
                        await handleSelectAgentModel(
                          targetAgent,
                          pick,
                          targetAgent.reasoning ?? null,
                          fromCard,
                        );
                        setModelPopover(null);
                      }
                    }}
                    placeholder={tr(
                      "搜索模型或输入自定义 ID 回车...",
                      "Search or type custom model ID...",
                    )}
                    className="w-full pl-8 pr-2.5 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] text-xs focus:outline-none focus:border-[var(--primary)]"
                  />
                </div>
              </div>

              {/* Model List */}
              <div className="max-h-60 overflow-y-auto scroll-thin p-1.5 space-y-0.5">
                {!q && (
                  <button
                    type="button"
                    onClick={async () => {
                      await handleSelectAgentModel(
                        targetAgent,
                        null,
                        targetAgent.reasoning ?? null,
                        fromCard,
                      );
                      setModelPopover(null);
                    }}
                    className={`w-full px-2.5 py-1.5 rounded-lg text-left flex items-center justify-between gap-2 transition ${
                      !targetAgent.model
                        ? "bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                        : "hover:bg-[var(--bg)] text-[var(--fg)]"
                    }`}
                  >
                    <span className="truncate">
                      {tr("跟随引擎默认", "Engine Default")}
                      {info?.default_model && (
                        <span className="ml-1 text-[10px] text-[var(--muted)] font-normal">
                          ({info.default_model})
                        </span>
                      )}
                    </span>
                    {!targetAgent.model && <Check className="w-3.5 h-3.5 shrink-0" />}
                  </button>
                )}

                {q && !exactMatch && (
                  <button
                    type="button"
                    onClick={async () => {
                      await handleSelectAgentModel(
                        targetAgent,
                        modelSearch.trim(),
                        targetAgent.reasoning ?? null,
                        fromCard,
                      );
                      setModelPopover(null);
                    }}
                    className="w-full px-2.5 py-1.5 rounded-lg text-left flex items-center justify-between gap-2 bg-[var(--primary)]/10 text-[var(--primary)] hover:bg-[var(--primary)]/18 font-medium transition"
                  >
                    <span className="truncate">
                      {tr(`使用自定义模型: ${modelSearch.trim()}`, `Use custom: ${modelSearch.trim()}`)}
                    </span>
                    <span className="text-[10px] shrink-0">Enter</span>
                  </button>
                )}

                {filteredModels.length > 0 && (
                  <div className="px-2 pt-1.5 pb-0.5 text-[10px] text-[var(--muted)]">
                    {tr(`可用模型 (${filteredModels.length})`, `Available (${filteredModels.length})`)}
                  </div>
                )}
                {filteredModels.map((m) => {
                  const active = targetAgent.model === m.id;
                  return (
                    <button
                      key={m.id}
                      type="button"
                      onClick={async () => {
                        await handleSelectAgentModel(
                          targetAgent,
                          m.id,
                          targetAgent.reasoning ?? null,
                          fromCard,
                        );
                        setModelPopover(null);
                      }}
                      className={`w-full px-2.5 py-1.5 rounded-lg text-left flex items-center justify-between gap-2 transition ${
                        active
                          ? "bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                          : "hover:bg-[var(--bg)] text-[var(--fg)]"
                      }`}
                    >
                      <div className="min-w-0 flex-1">
                        <div className="truncate">{m.label}</div>
                        {m.label !== m.id && (
                          <div className="text-[10px] text-[var(--muted)] font-mono truncate">
                            {m.id}
                          </div>
                        )}
                      </div>
                      {active && <Check className="w-3.5 h-3.5 shrink-0" />}
                    </button>
                  );
                })}

                {extraRecent.length > 0 && (
                  <>
                    <div className="px-2 pt-1.5 pb-0.5 text-[10px] text-[var(--muted)]">
                      {tr("最近使用", "Recent")}
                    </div>
                    {extraRecent.map((id) => {
                      const active = targetAgent.model === id;
                      return (
                        <button
                          key={id}
                          type="button"
                          onClick={async () => {
                            await handleSelectAgentModel(
                              targetAgent,
                              id,
                              targetAgent.reasoning ?? null,
                              fromCard,
                            );
                            setModelPopover(null);
                          }}
                          className={`w-full px-2.5 py-1.5 rounded-lg text-left flex items-center justify-between gap-2 transition ${
                            active
                              ? "bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                              : "hover:bg-[var(--bg)] text-[var(--fg)]"
                          }`}
                        >
                          <span className="truncate font-mono">{id}</span>
                          {active && <Check className="w-3.5 h-3.5 shrink-0" />}
                        </button>
                      );
                    })}
                  </>
                )}

                {!isLoading && filteredModels.length === 0 && extraRecent.length === 0 && !q && (
                  <div className="px-2.5 py-3 text-center text-[11px] text-[var(--muted)]">
                    {tr(
                      "暂未探测到列表，可直接在上方输入任意模型 ID 回车生效",
                      "No models detected; type any model ID above and press Enter",
                    )}
                  </div>
                )}
              </div>

              {/* Footer: Reasoning Effort Pills + Context Preserved Hint */}
              <div className="px-2.5 py-2 border-t border-[var(--border)] bg-[var(--bg)]/50 space-y-1.5">
                {info?.supports_reasoning && (
                  <div className="flex items-center justify-between gap-2">
                    <span className="text-[10px] text-[var(--muted)] shrink-0">
                      {tr("推理强度", "Reasoning")}
                    </span>
                    <div className="inline-flex items-center rounded-md border border-[var(--border)] bg-[var(--card)] overflow-hidden text-[10px]">
                      {["", ...info.reasoning_options].map((lvl) => {
                        const active = (targetAgent.reasoning ?? "") === lvl;
                        return (
                          <button
                            key={lvl || "default"}
                            type="button"
                            onClick={() =>
                              void handleSelectAgentModel(
                                targetAgent,
                                targetAgent.model ?? null,
                                lvl || null,
                              )
                            }
                            className={`px-1.5 py-0.5 capitalize transition ${
                              active
                                ? "bg-[var(--primary)] text-white font-medium"
                                : "text-[var(--muted)] hover:text-[var(--fg)]"
                            }`}
                          >
                            {lvl || tr("默认", "Auto")}
                          </button>
                        );
                      })}
                    </div>
                  </div>
                )}
                {/* Lightweight Fallback Summary + 1-click jump to Room Resilience Settings */}
                <div className="flex items-center justify-between gap-2 pt-0.5 text-[10px]">
                  <span className="text-[var(--muted)] truncate">
                    {tr("备用模型", "Fallback")}:{" "}
                    <span className="font-mono text-[var(--fg)]/85">
                      {targetAgent.fallback_models !== undefined &&
                      targetAgent.fallback_models !== null &&
                      targetAgent.fallback_models.length === 0
                        ? tr("本聊天已禁用", "Disabled")
                        : effectiveFallbacks.length > 0
                          ? effectiveFallbacks.join(" → ")
                          : tr("未配置", "None")}
                    </span>
                  </span>
                  <button
                    type="button"
                    onClick={() => {
                      setModelPopover(null);
                      openCollabSettings("room");
                    }}
                    className="text-[var(--primary)] hover:underline shrink-0 font-medium"
                  >
                    {tr("配置", "Configure")}
                  </button>
                </div>
                <div className="text-[10px] text-[var(--muted)]">
                  {tr(
                    "切换模型自动保留当前会话上下文，下轮立即生效",
                    "Preserves active session context; takes effect immediately",
                  )}
                </div>
              </div>
            </div>
          );
        })()}
    </div>
  );
}
