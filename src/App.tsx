import { type CSSProperties, useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  ArrowDown,
  BookOpen,
  ChevronDown,
  Clock,
  Copy,
  CornerUpLeft,
  Folder,
  HelpCircle,
  LayoutGrid,
  Lock,
  Palette,
  PanelLeftClose,
  PanelLeftOpen,
  PanelRightClose,
  PanelRightOpen,
  Paperclip,
  Plug,
  Plus,
  RefreshCw,
  Send,
  Shield,
  Square,
  Star,
  Trash2,
  X,
} from "lucide-react";
import { open, confirm } from "@tauri-apps/plugin-dialog";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { api } from "./api";
import { InspectorPane } from "./components/InspectorPane";
import { LogDrawer, LogStatusButton } from "./components/LogDrawer";
import { MarkdownBody, MessageItem } from "./components/MessageItem";
import { ToastHost } from "./components/ToastHost";
import {
  hydrateLogs,
  ingestBackendLog,
  logUiError,
  logUiSuccess,
  logUiWarn,
} from "./logStore";
import type {
  Agent,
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

const THEME_OPTIONS: { id: ThemeMode; label: string; dot: string }[] = [
  { id: "dark", label: "暗黑", dot: "#1f2937" },
  { id: "light", label: "亮白", dot: "#e5e7eb" },
  { id: "warm", label: "暖色", dot: "#c96a2b" },
  { id: "dopamine", label: "多巴胺", dot: "#ff6b35" },
];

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
  const [boot, setBoot] = useState<BootstrapPayload | null>(null);
  const [activeRoomId, setActiveRoomId] = useState<string | null>(null);
  const [snapshot, setSnapshot] = useState<RoomSnapshot | null>(null);
  const [skills, setSkills] = useState<SkillRecord[]>([]);
  const [mcpServers, setMcpServers] = useState<McpServerRecord[]>([]);
  const [meshInfo, setMeshInfo] = useState<MeshInfoPayload | null>(null);
  const [harnesses, setHarnesses] = useState<DetectedHarness[]>([]);
  const [guiIdes, setGuiIdes] = useState<DetectedGuiIde[]>([]);
  const [draggingAgentId, setDraggingAgentId] = useState<string | null>(null);
  const [dragOverAgentId, setDragOverAgentId] = useState<string | null>(null);
  const [scanHelpOpen, setScanHelpOpen] = useState(false);
  const [input, setInput] = useState("");
  const [replyTarget, setReplyTarget] = useState<Message | null>(null);
  const [anchorWindow, setAnchorWindow] = useState<{ targetId: string; messages: Message[] } | null>(
    null,
  );
  const [pastedImage, setPastedImage] = useState<string | null>(null);
  const [pastedPreview, setPastedPreview] = useState<string | null>(null);
  const [confirmKey, setConfirmKey] = useState<string | null>(null);
  const [showScrollBottom, setShowScrollBottom] = useState(false);
  const [liveTraces, setLiveTraces] = useState<Record<string, { tool: string; summary: string }[]>>({});
  const [liveStreams, setLiveStreams] = useState<Record<string, string>>({});
  const [mentionPickerOpen, setMentionPickerOpen] = useState(false);
  const [theme, setTheme] = useState<ThemeMode>(() => {
    const saved = localStorage.getItem("agora-theme") as ThemeMode | null;
    return saved && ["dark", "light", "warm", "dopamine"].includes(saved) ? saved : "dark";
  });
  const [themeMenuOpen, setThemeMenuOpen] = useState(false);
  const [leadMenuOpen, setLeadMenuOpen] = useState(false);
  const [reviewMenuOpen, setReviewMenuOpen] = useState(false);
  const [contextMenuOpen, setContextMenuOpen] = useState(false);
  const [stopMenuOpen, setStopMenuOpen] = useState(false);
  const [draftPinned, setDraftPinned] = useState("");
  const [draftSummary, setDraftSummary] = useState("");
  const [draftColdLimit, setDraftColdLimit] = useState(8);
  const [draftRunBudgetSecs, setDraftRunBudgetSecs] = useState(1800);
  const [workingTick, setWorkingTick] = useState(0);
  const workingSinceRef = useRef<Record<string, number>>({});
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
          if (active_runs > 0) parts.push(`${active_runs} 个正在执行的任务`);
          if (queued_messages > 0) parts.push(`${queued_messages} 条待发送消息`);
          const note =
            active_runs > 0 && queued_messages > 0
              ? "关闭后正在执行的任务将被中止，待发送消息已持久化，下次启动可继续发送。"
              : active_runs > 0
                ? "关闭后正在执行的任务将被中止。"
                : "待发送消息已持久化，下次启动后可手动立即发送或取消。";
          const ok = await confirm(`当前还有 ${parts.join("、")}。\n\n${note}\n\n确认退出 Agora 吗？`, {
            title: "确认退出 Agora",
            kind: "warning",
            okLabel: "确认退出",
            cancelLabel: "留在此处",
          });
          if (ok) {
            await win.destroy();
          }
        } catch {
          await win.destroy();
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

  // Global click-outside & Esc dismissal for all floating popovers and modals
  useEffect(() => {
    const anyOpen =
      mentionPickerOpen ||
      leadMenuOpen ||
      reviewMenuOpen ||
      themeMenuOpen ||
      contextMenuOpen ||
      stopMenuOpen ||
      scanHelpOpen ||
      newRoomOpen ||
      addAgentOpen;
    if (!anyOpen) return;
    const onMouseDown = (e: MouseEvent) => {
      const target = e.target as HTMLElement | null;
      if (target?.closest("[data-popover]")) return;
      setMentionPickerOpen(false);
      setLeadMenuOpen(false);
      setReviewMenuOpen(false);
      setThemeMenuOpen(false);
      setContextMenuOpen(false);
      setStopMenuOpen(false);
      setScanHelpOpen(false);
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        setMentionPickerOpen(false);
        setLeadMenuOpen(false);
        setReviewMenuOpen(false);
        setThemeMenuOpen(false);
        setContextMenuOpen(false);
        setStopMenuOpen(false);
        setScanHelpOpen(false);
        setNewRoomOpen(false);
        setAddAgentOpen(false);
      }
    };
    window.addEventListener("mousedown", onMouseDown);
    window.addEventListener("keydown", onKeyDown);
    return () => {
      window.removeEventListener("mousedown", onMouseDown);
      window.removeEventListener("keydown", onKeyDown);
    };
  }, [mentionPickerOpen, leadMenuOpen, reviewMenuOpen, themeMenuOpen, contextMenuOpen, stopMenuOpen, scanHelpOpen, newRoomOpen, addAgentOpen]);

  useEffect(() => {
    if (!confirmKey) return;
    const t = window.setTimeout(() => setConfirmKey(null), 3500);
    return () => window.clearTimeout(t);
  }, [confirmKey]);

  useEffect(() => {
    if (!pastedImage) {
      setPastedPreview(null);
      return;
    }
    let cancelled = false;
    api
      .readImageDataUrl(pastedImage)
      .then((url) => !cancelled && setPastedPreview(url))
      .catch(() => !cancelled && setPastedPreview(null));
    return () => {
      cancelled = true;
    };
  }, [pastedImage]);

  function startResize(side: "left" | "right", startX: number) {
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
    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
    };
    document.body.style.cursor = "col-resize";
    document.body.style.userSelect = "none";
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
  }

  function startContextResize(
    edge: "left" | "bottom" | "bottom-left",
    startX: number,
    startY: number,
  ) {
    const maxW = Math.max(400, Math.floor(window.innerWidth * 0.85));
    const maxH = Math.max(380, Math.floor(window.innerHeight * 0.82));
    const startW = Math.min(ctxSize.w, Math.min(maxW, window.innerWidth - 32));
    const startH = Math.min(ctxSize.h, Math.min(maxH, window.innerHeight - 112));
    const onMove = (e: MouseEvent) => {
      const curMaxW = Math.max(400, Math.floor(window.innerWidth * 0.85));
      const curMaxH = Math.max(380, Math.floor(window.innerHeight * 0.82));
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
    const onUp = () => {
      window.removeEventListener("mousemove", onMove);
      window.removeEventListener("mouseup", onUp);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
    };
    document.body.style.cursor =
      edge === "left" ? "ew-resize" : edge === "bottom" ? "ns-resize" : "nesw-resize";
    document.body.style.userSelect = "none";
    window.addEventListener("mousemove", onMove);
    window.addEventListener("mouseup", onUp);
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
    try {
      const cfg = await api.generateIdeMcpConfig(h);
      await navigator.clipboard.writeText(cfg);
      logUiSuccess(`已复制 @${h} 的 MCP JSON 配置`, {
        detail: "粘贴到对应 IDE 的 MCP 配置文件并重启/刷新后即可生效",
        source: "MCP",
      });
    } catch (err) {
      logUiError(`复制 @${h} MCP 配置失败`, err, { source: "MCP" });
    }
  }, []);
  const [newRoomName, setNewRoomName] = useState("");
  const [newRoomPath, setNewRoomPath] = useState("");
  const [agentHandle, setAgentHandle] = useState("");
  const [agentPreset, setAgentPreset] = useState("claude");
  const [agentNodeId, setAgentNodeId] = useState("");
  const [agentWriteMode, setAgentWriteMode] = useState<WriteMode>("direct");
  const [agentModel, setAgentModel] = useState("");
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
    setAnchorWindow(null);
    setPastedImage(null);
    setConfirmKey(null);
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
    const scheduleRefresh = (needMesh: boolean) => {
      if (refreshTimer !== null) {
        window.clearTimeout(refreshTimer);
      }
      refreshTimer = window.setTimeout(() => {
        refreshTimer = null;
        if (needMesh) loadMesh();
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
  const leadAgent = useMemo(
    () => agents.find((a) => a.id === room?.lead_agent_id) ?? agents[0] ?? null,
    [agents, room],
  );
  const workingAgents = useMemo(
    () => agents.filter((a) => isAgentBusy(a, mcpStates)),
    [agents, mcpStates],
  );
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
  }, [room, agents, input, busyCliAgents, leadAgent, messages, mcpStates]);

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
    const adapterType =
      agentPreset === "hermes"
        ? "cli_hermes"
        : agentPreset === "http_openai"
          ? "http_openai"
          : agentPreset === "mcp_client"
            ? "mcp_client"
            : "cli_generic";
    const adapterConfig: Record<string, unknown> =
      adapterType === "cli_generic" ? { preset: agentPreset } : {};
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
      reasoning: "medium",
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
      setAgentNodeId("");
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
      Pick<NonNullable<typeof room>, "collab_mode" | "lead_agent_id" | "max_auto_hops" | "anti_sycophancy">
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
        worktree_env_files: room.worktree_env_files,
      });
      await loadSnapshot(room.id);
    } catch {
      // Already logged & toasted by api.updateRoomSettings
    }
  }

  async function handleSend() {
    if (!room || (!input.trim() && !pastedImage)) return;
    const rawInput = input;
    const text = input.trim() || "请看附带截图";
    const img = pastedImage;
    const reply = replyTarget;
    const replyId = reply?.id ?? null;
    setInput("");
    setPastedImage(null);
    setReplyTarget(null);
    setAnchorWindow(null);
    isNearBottomRef.current = true;
    setShowScrollBottom(false);
    try {
      const posted = await api.postMessage(room.id, text, img, replyId);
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
      // Restore unsent draft & attachment on failure so user never loses typed content.
      setInput(rawInput);
      setPastedImage(img);
      setReplyTarget(reply);
    }
  }

  async function handlePaste(e: React.ClipboardEvent<HTMLTextAreaElement>) {
    const items = e.clipboardData?.items;
    if (!items) return;
    for (const item of items) {
      if (item.type.startsWith("image/")) {
        const file = item.getAsFile();
        if (!file) continue;
        // Must call preventDefault synchronously before awaiting, otherwise text/HTML pastes too.
        e.preventDefault();
        try {
          const buf = new Uint8Array(await file.arrayBuffer());
          const saved = await api.savePastedImage(Array.from(buf));
          setPastedImage(saved);
        } catch {
          // Already logged & toasted by api.savePastedImage
        }
        break;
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
                  {room.repo_path ? "本地目录" : "自由讨论"}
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
              <span>{pendingDecisions.length} 待处理</span>
            </button>
          )}
        </div>

        <div className="flex items-center gap-2 text-xs">
          {room && (
            <>
              {/* Lead / Peer Mode Selector */}
              <div className="relative" data-popover>
                <button
                  onClick={() => {
                    setLeadMenuOpen((v) => !v);
                    setReviewMenuOpen(false);
                    setThemeMenuOpen(false);
                  }}
                  className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] font-medium transition"
                >
                  <Star className="w-3.5 h-3.5 text-[var(--primary)]" />
                  <span>
                    {room.collab_mode === "lead"
                      ? `主导 · @${leadAgent?.handle ?? agents[0]?.handle ?? "未指定"}`
                      : "平等协作"}
                  </span>
                </button>
                {leadMenuOpen && (
                  <div className="absolute right-0 top-9 z-40 w-44 p-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)] shadow-xl space-y-0.5">
                    <button
                      onClick={() => {
                        updateSettings({ collab_mode: "peer" });
                        setLeadMenuOpen(false);
                      }}
                      className={`w-full px-2 py-1 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                        room.collab_mode === "peer"
                          ? "text-[var(--primary)] font-semibold"
                          : "text-[var(--fg)]"
                      }`}
                    >
                      <span>平等协作</span>
                      {room.collab_mode === "peer" && <span className="text-[10px]">当前</span>}
                    </button>
                    {agents.length > 0 && (
                      <div className="pt-1 mt-1 border-t border-[var(--border)]/70 space-y-0.5">
                        <div className="px-2 py-0.5 text-[10px] text-[var(--muted)]">
                          指定主导成员（先出派活计划）
                        </div>
                        {agents.map((a) => {
                          const active =
                            room.collab_mode === "lead" && room.lead_agent_id === a.id;
                          return (
                            <button
                              key={a.id}
                              onClick={() => {
                                updateSettings({ collab_mode: "lead", lead_agent_id: a.id });
                                setLeadMenuOpen(false);
                              }}
                              className={`w-full px-2 py-1 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                                active
                                  ? "text-[var(--primary)] font-semibold"
                                  : "text-[var(--fg)]"
                              }`}
                            >
                              <span className="truncate">@{a.handle}</span>
                              {active && <span className="text-[10px]">主导</span>}
                            </button>
                          );
                        })}
                      </div>
                    )}
                  </div>
                )}
              </div>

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
                  title="当前房间包含远端成员；开启锁定可一键暂停所有跨机派活"
                  className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border font-medium transition ${
                    room.local_only
                      ? "border-[#eab308]/60 bg-[#eab308]/15 text-[#eab308]"
                      : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)]"
                  }`}
                >
                  <Lock className="w-3.5 h-3.5" />
                  <span>{room.local_only ? "已锁本机" : "跨机协作"}</span>
                </button>
              )}

              {/* Strict Review Selector: Off / All / Specific Agent(s) */}
              {(() => {
                const strictAgents = agents.filter(
                  (a) => a.adapter_config?.strict_review === true,
                );
                const strictActive = room.anti_sycophancy || strictAgents.length > 0;
                const label = room.anti_sycophancy
                  ? "严格审查 · 全员"
                  : strictAgents.length === 1
                    ? `严格审查 · @${strictAgents[0].handle}`
                    : strictAgents.length > 1
                      ? `严格审查 (${strictAgents.length})`
                      : "常规审查";
                return (
                  <div className="relative" data-popover>
                    <button
                      onClick={() => {
                        setReviewMenuOpen((v) => !v);
                        setLeadMenuOpen(false);
                        setThemeMenuOpen(false);
                      }}
                      className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border font-medium transition ${
                        strictActive
                          ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)]"
                          : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)]"
                      }`}
                    >
                      <Shield className="w-3.5 h-3.5" />
                      <span>{label}</span>
                    </button>
                    {reviewMenuOpen && (
                      <div className="absolute right-0 top-9 z-40 w-48 p-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)] shadow-xl space-y-0.5">
                        <button
                          onClick={async () => {
                            await updateSettings({ anti_sycophancy: false });
                            for (const a of strictAgents) {
                              await api.setAgentStrictReview(room.id, a.id, false);
                            }
                            await loadSnapshot(room.id);
                            setReviewMenuOpen(false);
                          }}
                          className={`w-full px-2 py-1 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                            !strictActive
                              ? "text-[var(--primary)] font-semibold"
                              : "text-[var(--fg)]"
                          }`}
                        >
                          <span>常规审查（关闭）</span>
                          {!strictActive && <span className="text-[10px]">当前</span>}
                        </button>
                        <button
                          onClick={async () => {
                            await updateSettings({ anti_sycophancy: true });
                            setReviewMenuOpen(false);
                          }}
                          className={`w-full px-2 py-1 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                            room.anti_sycophancy
                              ? "text-[var(--primary)] font-semibold"
                              : "text-[var(--fg)]"
                          }`}
                        >
                          <span>全员严格审查</span>
                          {room.anti_sycophancy && <span className="text-[10px]">开启</span>}
                        </button>
                        {agents.length > 0 && (
                          <div className="pt-1 mt-1 border-t border-[var(--border)]/70 space-y-0.5">
                            <div className="px-2 py-0.5 text-[10px] text-[var(--muted)]">
                              或指定单个成员开启严格审查
                            </div>
                            {agents.map((a) => {
                              const on = a.adapter_config?.strict_review === true;
                              return (
                                <button
                                  key={a.id}
                                  onClick={async () => {
                                    if (room.anti_sycophancy) {
                                      await updateSettings({ anti_sycophancy: false });
                                    }
                                    await api.setAgentStrictReview(room.id, a.id, !on);
                                    await loadSnapshot(room.id);
                                  }}
                                  className={`w-full px-2 py-1 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                                    on
                                      ? "text-[var(--primary)] font-semibold"
                                      : "text-[var(--fg)]"
                                  }`}
                                >
                                  <span className="truncate">@{a.handle}</span>
                                  <span className="text-[10px]">{on ? "已开" : "关闭"}</span>
                                </button>
                              );
                            })}
                          </div>
                        )}
                      </div>
                    )}
                  </div>
                );
              })()}

              <div
                className="inline-flex items-center rounded-md border border-[var(--border)] bg-[var(--bg)] overflow-hidden"
                title="自动协作轮数上限（0 表示每轮人工确认）"
              >
                <span className="px-2 text-[var(--muted)]">自动轮数</span>
                <button
                  onClick={() =>
                    updateSettings({
                      max_auto_hops: Math.max(0, room.max_auto_hops - 1),
                    })
                  }
                  className="px-1.5 py-1 hover:bg-[var(--card)] border-l border-[var(--border)] text-[var(--muted)] hover:text-[var(--fg)]"
                >
                  −
                </button>
                <span className="px-2 font-semibold tabular-nums">
                  {room.max_auto_hops}
                </span>
                <button
                  onClick={() =>
                    updateSettings({
                      max_auto_hops: Math.min(50, room.max_auto_hops + 1),
                    })
                  }
                  className="px-1.5 py-1 hover:bg-[var(--card)] border-l border-[var(--border)] text-[var(--muted)] hover:text-[var(--fg)]"
                >
                  +
                </button>
              </div>
            </>
          )}

          <div className="relative" data-popover>
            <button
              onClick={() => setThemeMenuOpen((v) => !v)}
              title="切换界面主题（暗黑 / 亮白 / 暖色 / 多巴胺）"
              className="inline-flex items-center gap-1.5 px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] font-medium transition"
            >
              <Palette className="w-3.5 h-3.5 text-[var(--primary)]" />
              <span>{THEME_OPTIONS.find((t) => t.id === theme)?.label ?? "主题"}</span>
            </button>
            {themeMenuOpen && (
              <div className="absolute right-0 top-9 z-40 w-32 p-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)] shadow-xl space-y-0.5">
                {THEME_OPTIONS.map((opt) => (
                  <button
                    key={opt.id}
                    onClick={() => {
                      setTheme(opt.id);
                      setThemeMenuOpen(false);
                    }}
                    className={`w-full px-2 py-1 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                      theme === opt.id ? "text-[var(--primary)] font-semibold" : "text-[var(--fg)]"
                    }`}
                  >
                    <span className="inline-flex items-center gap-1.5">
                      <span
                        className="w-2.5 h-2.5 rounded-full border border-[var(--border)]"
                        style={{ backgroundColor: opt.dot }}
                      />
                      <span>{opt.label}</span>
                    </span>
                    {theme === opt.id && <span className="text-[10px]">当前</span>}
                  </button>
                ))}
              </div>
            )}
          </div>

          <LogStatusButton />

          <button
            onClick={() => setRightCollapsed((v) => !v)}
            title={rightCollapsed ? "展开右侧审查栏" : "折叠右侧审查栏"}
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
                <span className="font-medium">工作区</span>
                <button
                  onClick={() => setNewRoomOpen(true)}
                  className="hover:text-[var(--fg)]"
                  title="新建项目工作区"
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
                        title={confirmKey === `del-room:${r.id}` ? "再次点击确认删除工作区" : "删除工作区"}
                        className={
                          confirmKey === `del-room:${r.id}`
                            ? "inline-flex items-center px-1.5 py-0.5 rounded bg-[#ef4444]/15 text-[#ef4444] text-[10px] font-medium"
                            : "hidden group-hover:inline-flex p-0.5 rounded hover:bg-[var(--bg)] text-[var(--muted)] hover:text-[#ef4444]"
                        }
                      >
                        {confirmKey === `del-room:${r.id}` ? "确认?" : <X className="w-3 h-3" />}
                      </button>
                    </span>
                  </div>
                ))}
              </div>
            </div>

            {room && (
              <div className="space-y-2.5">
                <div className="relative flex items-center justify-between text-xs text-[var(--muted)] px-1.5 font-medium" data-popover>
                  <span>协作成员 ({agents.length})</span>
                  <div className="flex items-center gap-1.5">
                    <button
                      onClick={async () => {
                        try {
                          const [h, ides] = await Promise.all([
                            api.detectHarnesses(),
                            api.detectGuiIdes(),
                          ]);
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
                      }}
                      className="hover:text-[var(--fg)] transition"
                      title="重新扫描本机可用的 CLI 与外部 GUI IDE"
                    >
                      <RefreshCw className="w-3.5 h-3.5" />
                    </button>
                    <button
                      onClick={() => setScanHelpOpen((v) => !v)}
                      onMouseEnter={() => setScanHelpOpen(true)}
                      onMouseLeave={() => setScanHelpOpen(false)}
                      className="hover:text-[var(--fg)] transition"
                      title="说明"
                    >
                      <HelpCircle className="w-3.5 h-3.5" />
                    </button>
                    <button
                      onClick={() => setAddAgentOpen(true)}
                      className="hover:text-[var(--fg)] transition"
                      title="手动添加远端节点或 API 成员"
                    >
                      <Plus className="w-3.5 h-3.5" />
                    </button>
                  </div>
                  {scanHelpOpen && (
                    <div className="absolute right-0 top-6 z-30 w-52 p-2 rounded-lg border border-[var(--border)] bg-[var(--card)] text-[11px] font-normal text-[var(--muted)] shadow-lg leading-relaxed">
                      点刷新自动扫描本机已安装的 CLI 与外部 GUI IDE；新装工具后刷新即可一键接入。
                    </div>
                  )}
                </div>

                <div className="space-y-1.5 text-xs">
                  {agents.length === 0 ? (
                    <div className="p-2.5 rounded-lg border border-dashed border-[var(--border)] text-[var(--muted)] leading-relaxed">
                      当前房间暂无成员。点右上角刷新扫描本机 CLI / GUI IDE，或点 + 添加 API 成员。
                    </div>
                  ) : (
                    agents.map((a: Agent) => {
                      const mcpStates = snapshot?.mcp_states ?? {};
                      const isGui = a.adapter_type === "mcp_client";
                      const guiState = isGui ? (mcpStates[a.handle] ?? "offline") : "ready";
                      const matchedGuiIde = isGui
                        ? (guiIdeById.get(a.handle.toLowerCase()) ?? null)
                        : null;
                      const needsMcpInject =
                        isGui &&
                        matchedGuiIde !== null &&
                        matchedGuiIde.detected &&
                        !matchedGuiIde.already_injected;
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
                          draggable
                          onDragStart={() => setDraggingAgentId(a.id)}
                          onDragOver={(e) => {
                            e.preventDefault();
                            if (draggingAgentId && draggingAgentId !== a.id) {
                              setDragOverAgentId(a.id);
                            }
                          }}
                          onDragLeave={() => {
                            if (dragOverAgentId === a.id) setDragOverAgentId(null);
                          }}
                          onDrop={async (e) => {
                            e.preventDefault();
                            setDragOverAgentId(null);
                            if (!draggingAgentId || draggingAgentId === a.id) return;
                            const ids = agents.map((x) => x.id);
                            const from = ids.indexOf(draggingAgentId);
                            const to = ids.indexOf(a.id);
                            if (from === -1 || to === -1) return;
                            ids.splice(from, 1);
                            ids.splice(to, 0, draggingAgentId);
                            setDraggingAgentId(null);
                            await api.reorderAgents(room.id, ids);
                            await loadSnapshot(room.id);
                          }}
                          onDragEnd={() => {
                            setDraggingAgentId(null);
                            setDragOverAgentId(null);
                          }}
                          onClick={() => toggleMention(a.handle)}
                          title={
                            hasMention(input, a.handle)
                              ? "点击取消 @ · 拖动可调整回复顺位"
                              : "点击 @ 提及 · 拖动可调整回复顺位（第 1 位为平等模式默认回复）"
                          }
                          className={`group p-2 rounded-lg border cursor-pointer flex items-center gap-2 ${
                            dragOverAgentId === a.id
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
                              {(room.anti_sycophancy || a.adapter_config?.strict_review === true) && (
                                <span title="已开启严格审查" className="shrink-0">
                                  <Shield className="w-3 h-3 text-[var(--primary)]" />
                                </span>
                              )}
                            </div>
                            <div className="text-[var(--muted)] truncate">
                              {isGui ? (
                                guiState === "listening" ? (
                                  "值班监听中"
                                ) : guiState === "working" ? (
                                  "处理任务中"
                                ) : needsMcpInject ? (
                                  <span className="text-[#eab308]">未注入 MCP</span>
                                ) : (
                                  "待唤醒"
                                )
                              ) : a.adapter_type === "http_openai" ? (
                                "HTTP 模型接口"
                              ) : isLocalCli ? (
                                <button
                                  onClick={async (e) => {
                                    e.stopPropagation();
                                    const nextMode: WriteMode =
                                      a.write_mode === "worktree" ? "direct" : "worktree";
                                    await api.setAgentWriteMode(room.id, a.id, nextMode);
                                    await loadSnapshot(room.id);
                                  }}
                                  title="点击切换：主目录直连协同（推荐）⇄ Worktree 隔离分支"
                                  className="hover:text-[var(--primary)] hover:underline text-left"
                                >
                                  {a.write_mode === "worktree"
                                    ? "Worktree 隔离"
                                    : a.write_mode === "read_only"
                                      ? "只读审查"
                                      : "主目录协同"}
                                </button>
                              ) : a.write_mode === "worktree" ? (
                                "Worktree 隔离"
                              ) : a.write_mode === "read_only" ? (
                                "只读审查"
                              ) : (
                                "主目录协同"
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
                                title={`一键注入 Agora MCP 到 ${matchedGuiIde.display_name}（${matchedGuiIde.config_path}）`}
                                className="p-0.5 rounded bg-[#eab308]/15 text-[#eab308] hover:bg-[#eab308]/25 transition"
                              >
                                <Plug className="w-3 h-3" />
                              </button>
                            )}
                            <div className="hidden group-hover:flex items-center gap-0.5">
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
                                    : "待唤醒"
                              }
                              className={`w-1.5 h-1.5 rounded-full ${
                                isBusy
                                  ? "bg-[#eab308] animate-pulse"
                                  : isReady
                                    ? "bg-[#22c55e]"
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
                  for (const a of agents) {
                    if (a.adapter_type === "cli_hermes") joinedEngines.add("hermes");
                    const preset = a.adapter_config?.preset;
                    if (typeof preset === "string") joinedEngines.add(preset.toLowerCase());
                    const harness = a.capabilities?.harness;
                    if (typeof harness === "string") joinedEngines.add(harness.toLowerCase());
                  }
                  const availClis = harnesses.filter(
                    (h) =>
                      h.available &&
                      !joinedHandles.has(h.id.toLowerCase()) &&
                      !joinedEngines.has(h.id.toLowerCase()),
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
                              <span className="px-1 rounded border text-[9px] font-medium bg-[#22c55e]/15 text-[#22c55e] border-[#22c55e]/35 shrink-0">
                                CLI
                              </span>
                            </div>
                            <button
                              onClick={async () => {
                                await api.addAgent({
                                  id: crypto.randomUUID(),
                                  room_id: room.id,
                                  handle: cli.id,
                                  display_name: cli.display_name,
                                  adapter_type: cli.id === "hermes" ? "cli_hermes" : "cli_generic",
                                  model: null,
                                  reasoning: null,
                                  write_mode: "direct",
                                  system_prompt: "",
                                  external_session_id: null,
                                  adapter_config:
                                    cli.id === "hermes"
                                      ? { bin_path: cli.bin_path, session_source: "tool" }
                                      : { preset: cli.id, bin_path: cli.bin_path },
                                  capabilities: { kind: "cli", harness: cli.id },
                                  status: "idle",
                                });
                                await loadSnapshot(room.id);
                              }}
                              className="px-2 py-0.5 rounded bg-[var(--primary)] text-white text-[11px] shrink-0 hover:opacity-90"
                            >
                              加入
                            </button>
                          </div>
                        ))}
                        {availIdes.map((ide) => (
                          <div
                            key={ide.id}
                            title={`配置文件: ${ide.config_path}`}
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
                              {ide.already_injected ? "加入" : "注入"}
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
            title={`本地桥接通道: ${boot?.pipe_name ?? ""}`}
            className="px-2.5 py-2 rounded-lg border border-[var(--border)] bg-[var(--bg)]/60 text-[11px] flex items-center justify-between gap-2 text-[var(--muted)]"
          >
            <span className="inline-flex items-center gap-1.5 truncate font-medium text-[var(--fg)]/85">
              <span className="w-1.5 h-1.5 rounded-full bg-[#22c55e] shrink-0" />
              <span className="truncate">{meshInfo?.self_node.node_name ?? "本机节点"}</span>
            </span>
            <span className="shrink-0 tabular-nums">
              {(meshInfo?.nodes.length ?? 0) > 0
                ? `${meshInfo!.nodes.length} 跨机`
                : "单机"}
            </span>
          </div>
        </aside>
            <div
              onMouseDown={(e) => startResize("left", e.clientX)}
              onDoubleClick={() => setLeftWidth(232)}
              title="拖动调整宽度 · 双击恢复默认"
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
              <span>流转</span>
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
                <div className="relative" data-popover>
                  <button
                    onClick={() => {
                      if (!contextMenuOpen) {
                        setDraftPinned(room.pinned_context ?? "");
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
                    <span>背景纪要</span>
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
                            房间背景与新成员上下文配置
                          </span>
                          <span className="text-[10px] text-[var(--muted)]/75 shrink-0">
                            可拖拽左下角缩放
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
                            <span>手动钉选群背景（类似群公告，不被覆盖）</span>
                            {draftPinned.trim() && (
                              <button
                                type="button"
                                onClick={() => setDraftPinned("")}
                                className="hover:text-[#ef4444]"
                              >
                                清空
                              </button>
                            )}
                          </div>
                          <textarea
                            value={draftPinned}
                            onChange={(e) => setDraftPinned(e.target.value)}
                            placeholder="例如：本项目是 Rust + Tauri 桌面应用，严禁修改旧表结构..."
                            className="flex-1 min-h-[58px] w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[11px] leading-relaxed resize-none overflow-y-auto scroll-thin focus:outline-none focus:border-[var(--primary)]"
                          />
                        </div>

                        <div className="flex-[1.35] min-h-[104px] flex flex-col gap-1">
                          <div className="flex items-center justify-between text-[11px] text-[var(--muted)] shrink-0">
                            <span>自动主线纪要（0 额外 Token，透明可改）</span>
                            {draftSummary.trim() && (
                              <button
                                type="button"
                                onClick={() => setDraftSummary("")}
                                className="hover:text-[#ef4444]"
                              >
                                清空
                              </button>
                            )}
                          </div>
                          <textarea
                            value={draftSummary}
                            onChange={(e) => setDraftSummary(e.target.value)}
                            placeholder="对话开始后将自动沉淀需求与关键进展，也可手动微调..."
                            className="flex-1 min-h-[76px] w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[11px] font-mono leading-relaxed resize-none overflow-y-auto scroll-thin focus:outline-none focus:border-[var(--primary)]"
                          />
                        </div>
                      </div>

                      <div className="space-y-1.5 pt-1 border-t border-[var(--border)]/70 shrink-0">
                        <div className="flex items-center justify-between text-[11px]">
                          <span className="text-[var(--fg)] font-medium">
                            半路插入新成员的初始上下文条数
                          </span>
                          <span className="text-[var(--muted)] tabular-nums">
                            最近 {draftColdLimit} 条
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
                              {n} 条
                            </button>
                          ))}
                        </div>
                        <p className="text-[10px] text-[var(--muted)] leading-relaxed">
                          仅对半路插入的冷启动成员生效（老成员继续走精确增量游标）；本机新成员若背景不足，将按需自动检索房间历史文件。
                        </p>
                      </div>

                      <div className="space-y-1.5 pt-1 border-t border-[var(--border)]/70 shrink-0">
                        <div className="flex items-center justify-between text-[11px]">
                          <span className="text-[var(--fg)] font-medium">
                            单次任务总时长上限（双超时保护）
                          </span>
                          <span className="text-[var(--muted)] tabular-nums">
                            {Math.round(draftRunBudgetSecs / 60)} 分钟
                          </span>
                        </div>
                        <div className="flex items-center gap-1">
                          {[
                            { secs: 600, label: "10 分钟" },
                            { secs: 1800, label: "30 分钟" },
                            { secs: 3600, label: "60 分钟" },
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
                          连续 5 分钟无任何输出将提前判定假死熔断；有工具或文本输出时自动续命，直至达到总时长上限。
                        </p>
                      </div>

                      <div className="flex justify-end gap-1.5 pt-1 shrink-0">
                        <button
                          type="button"
                          onClick={() => setContextMenuOpen(false)}
                          className="px-2.5 py-1 rounded-md border border-[var(--border)] text-[var(--muted)] hover:text-[var(--fg)]"
                        >
                          取消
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
                              );
                              await loadSnapshot(room.id);
                              setContextMenuOpen(false);
                              logUiSuccess("已保存房间背景纪要与双超时配置", {
                                source: "Hub",
                              });
                            } catch {
                              // Logged by api.updateRoomContext
                            }
                          }}
                          className="px-3 py-1 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90"
                        >
                          保存
                        </button>
                      </div>
                    </div>
                  )}
                </div>
              )}
              {room && messages.length > 0 && (
                <button
                  onClick={async () => {
                    const ck = `clear-room:${room.id}`;
                    if (confirmKey !== ck) {
                      setConfirmKey(ck);
                      return;
                    }
                    setConfirmKey(null);
                    try {
                      await api.clearRoomMessages(room.id);
                      setLiveTraces({});
                      setLiveStreams({});
                      setReplyTarget(null);
                      setAnchorWindow(null);
                      await loadSnapshot(room.id);
                      logUiSuccess("已清空房间会话与上下文记忆", { source: "Hub" });
                    } catch {
                      // Logged by api.clearRoomMessages
                    }
                  }}
                  title={
                    confirmKey === `clear-room:${room.id}`
                      ? "再次点击确认清空全部消息与上下文记忆"
                      : "清空当前房间会话记录与上下文记忆"
                  }
                  className={
                    confirmKey === `clear-room:${room.id}`
                      ? "inline-flex items-center gap-1 px-2 py-0.5 rounded bg-[#ef4444]/15 text-[#ef4444] font-medium shrink-0 transition"
                      : "inline-flex items-center gap-1 px-2 py-0.5 rounded text-[var(--muted)] hover:text-[#ef4444] hover:bg-[#ef4444]/10 shrink-0 transition"
                  }
                >
                  <Trash2 className="w-3 h-3" />{" "}
                  {confirmKey === `clear-room:${room.id}` ? "确认清空?" : "清空会话"}
                </button>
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
              {!room ? (
                <div className="h-full flex flex-col items-center justify-center text-center gap-3 text-xs text-[var(--muted)]">
                  <p>新建一个工作区开始多 Agent 协作（支持纯聊天或绑定本地目录）</p>
                  <button
                    onClick={() => setNewRoomOpen(true)}
                    className="px-3.5 py-2 rounded-lg bg-[var(--primary)] text-white font-medium"
                  >
                    新建工作区
                  </button>
                </div>
              ) : (
                <>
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
                  {displayedMessages.map((m) => (
                    <div key={m.id} id={`msg-${m.id}`}>
                      <MessageItem
                        message={m}
                        roomId={room.id}
                        quotedMessage={
                          m.reply_to_id ? (displayedMessageById.get(m.reply_to_id) ?? null) : null
                        }
                        onApprovePlan={handleApprovePlan}
                        onResolveDecision={handleResolveDecision}
                        onCopyWakeup={copyIdeWakeupPrompt}
                        onQuote={handleQuote}
                        onJumpToMessage={handleJumpToMessage}
                      />
                    </div>
                  ))}

                  {/* Concurrent Multi-Agent Streaming Preview + Frameless Minimalist Working Rows */}
                  {workingAgents.length > 0 && (
                    <div className="space-y-2 pt-0.5" data-working-tick={workingTick}>
                      {workingAgents.map((agent) => {
                        const traces = liveTraces[agent.handle] ?? [];
                        const latest = traces[traces.length - 1];
                        const streamText = liveStreams[agent.handle] ?? "";
                        const hasStream = streamText.trim().length > 0;
                        const startedAt = workingSinceRef.current[agent.handle] ?? Date.now();
                        const elapsedSec = Math.max(0, Math.floor((Date.now() - startedAt) / 1000));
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
            {mentionPickerOpen && room && (
              <div
                data-popover
                className="absolute bottom-full left-3 mb-1.5 z-40 min-w-[216px] p-1.5 rounded-xl border border-[var(--border)] bg-[var(--card)] shadow-xl space-y-0.5 text-xs"
              >
                <button
                  onClick={() => {
                    toggleMention("all");
                    setMentionPickerOpen(false);
                  }}
                  className={`w-full px-2.5 py-1.5 rounded-md text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                    hasMention(input, "all") ? "text-[var(--primary)] font-medium" : "text-[var(--fg)]"
                  }`}
                >
                  <span>@all（全体成员）</span>
                  {hasMention(input, "all") && <span className="text-[10px]">已选</span>}
                </button>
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
                        {selected && <span className="text-[10px]">已选</span>}
                      </span>
                    </button>
                  );
                })}
              </div>
            )}
            {queuedMessages.length > 0 && room && (
              <div className="mb-2 rounded-lg border border-[var(--border)] bg-[var(--bg)]/85 overflow-hidden text-xs">
                <div className="px-2.5 py-1 border-b border-[var(--border)]/60 flex items-center justify-between text-[11px] text-[var(--muted)]">
                  <span className="inline-flex items-center gap-1.5 font-medium">
                    <Clock className="w-3 h-3 text-[var(--primary)] shrink-0" />
                    <span>待发送 ({queuedMessages.length}/3)</span>
                  </span>
                  <span className="text-[10px] opacity-75">当前轮完成后按序自动发出</span>
                </div>
                <div className="divide-y divide-[var(--border)]/45">
                  {queuedMessages.map((q) => {
                    const hasIdleTarget = q.target_handles.some((h) => {
                      const targetAgent = agents.find(
                        (a) => a.handle.toLowerCase() === h.toLowerCase(),
                      );
                      return targetAgent ? !isAgentBusy(targetAgent, mcpStates) : false;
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
                              title="目标成员当前已空闲，点击立即发出此消息"
                              className="px-1.5 py-0.5 rounded bg-[var(--primary)]/12 text-[var(--primary)] hover:bg-[var(--primary)]/20 text-[10px] font-medium transition"
                            >
                              立即发送
                            </button>
                          )}
                          <button
                            type="button"
                            onClick={async () => {
                              try {
                                await api.cancelQueuedMessage(room.id, q.id);
                                await loadSnapshot(room.id);
                                logUiSuccess("已取消该条待发送消息", { source: "Hub" });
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
            {pastedImage && (
              <div className="mb-2 px-2.5 py-1.5 rounded-lg bg-[var(--bg)] border border-[var(--border)] text-xs flex items-center justify-between gap-2 text-[var(--muted)]">
                <div className="flex items-center gap-2 min-w-0">
                  {pastedPreview && (
                    <img
                      src={pastedPreview}
                      alt="附带截图预览"
                      className="w-10 h-10 rounded object-cover border border-[var(--border)] shrink-0"
                    />
                  )}
                  <span className="truncate font-mono text-[11px]">
                    {pastedImage.split(/[\\/]/).pop()}
                  </span>
                </div>
                <button
                  onClick={() => setPastedImage(null)}
                  title="移除图片"
                  className="p-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] shrink-0"
                >
                  <X className="w-3.5 h-3.5" />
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
                    ? `发消息将进入 @${busyCliAgents[0].handle} 待发送列表（本轮完成后自动发出），或 @ 其他成员...`
                    : busyCliAgents.length > 1
                      ? `${busyCliAgents.map((a) => `@${a.handle}`).join(" ")} 执行中；直接发消息将加入待发送，或 @ 指定成员...`
                      : workingAgents.length > 0 && primaryWorkingAgent
                        ? `@${primaryWorkingAgent.handle} 执行中，输入消息或 @ 指定成员...`
                        : "发消息，Shift+Enter 换行，支持粘贴代码或截图..."
                }
                className="w-full bg-transparent text-xs leading-relaxed px-1 pb-1.5 resize-none max-h-[132px] overflow-y-auto scroll-thin focus:outline-none disabled:opacity-50"
              />
              <div className="flex items-center justify-between pt-1.5 border-t border-[var(--border)]/60 text-xs">
                <div className="flex items-center gap-1 text-[var(--muted)]" data-popover>
                  <button
                    disabled={!room}
                    onClick={() => setMentionPickerOpen((v) => !v)}
                    title="当前发送对象，点击切换或选择成员"
                    className={`inline-flex items-center gap-1 px-2 py-0.5 rounded-md border text-[11px] font-medium disabled:opacity-40 ${
                      effectiveTarget?.mode === "queue"
                        ? "border-[#eab308]/45 bg-[#eab308]/12 text-[#eab308]"
                        : effectiveTarget?.mode === "explicit"
                          ? "border-[var(--primary)]/45 bg-[var(--primary)]/12 text-[var(--primary)]"
                          : "border-[var(--border)] bg-[var(--card)] text-[var(--fg)]/85 hover:border-[var(--primary)]"
                    }`}
                  >
                    <span>{effectiveTarget ? `→ ${effectiveTarget.label}` : "@ 成员"}</span>
                    {effectiveTarget?.mode === "queue" && (
                      <span className="text-[10px] opacity-85">排队</span>
                    )}
                    <ChevronDown className="w-3 h-3 opacity-70" />
                  </button>
                  <button
                    disabled={!room || agents.length === 0}
                    onClick={() => {
                      setInput((p) => {
                        if (p.includes("独立盲审")) return p;
                        const reviewers = agents
                          .slice(0, 2)
                          .map((a) => `@${a.handle}`)
                          .join(" ");
                        const prefix = `${reviewers} 请进行独立盲审：`;
                        return p.trim() ? `${prefix}${p.trim()}` : prefix;
                      });
                    }}
                    className="px-2 py-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] disabled:opacity-40"
                  >
                    /blind
                  </button>
                  <button
                    disabled={!room}
                    onClick={async () => {
                      const picked = await open({
                        multiple: false,
                        filters: [{ name: "Images", extensions: ["png", "jpg", "jpeg", "webp"] }],
                      });
                      if (typeof picked === "string") {
                        setPastedImage(picked);
                      }
                    }}
                    title="选择本地图片或直接 Ctrl+V 粘贴截图"
                    className="px-2 py-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] inline-flex items-center gap-1 disabled:opacity-40"
                  >
                    <Paperclip className="w-3 h-3" /> 附带图片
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
                          try {
                            await api.stopAgent(room.id, only.handle);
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
                            await loadSnapshot(room.id);
                            logUiSuccess(
                              `已中止 @${only.handle}（已产出内容将自动保留并标记「已中断」）`,
                              { source: "Hub" },
                            );
                          } catch {
                            // Logged by api.stopAgent
                          }
                        }}
                        title={
                          workingAgents.length > 1
                            ? "选择要单独中止的成员，或一键全部中止"
                            : `立即中止 @${workingAgents[0].handle} 并保留已产出内容`
                        }
                        className="inline-flex items-center gap-1 px-2.5 py-1 rounded-md border border-[#ef4444]/40 text-[#ef4444] hover:bg-[#ef4444]/10 font-medium"
                      >
                        <Square className="w-3 h-3" />
                        <span>中止</span>
                        {workingAgents.length > 1 && (
                          <ChevronDown className="w-3 h-3 opacity-80" />
                        )}
                      </button>
                      {stopMenuOpen && workingAgents.length > 1 && room && (
                        <div className="absolute right-0 bottom-full mb-1.5 z-40 w-44 p-1 rounded-lg border border-[var(--border)] bg-[var(--card)] shadow-xl space-y-0.5 text-xs">
                          <div className="px-2 py-0.5 text-[10px] text-[var(--muted)]">
                            选择中止对象
                          </div>
                          {workingAgents.map((a) => (
                            <button
                              key={a.id}
                              type="button"
                              onClick={async () => {
                                setStopMenuOpen(false);
                                try {
                                  await api.stopAgent(room.id, a.handle);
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
                                  await loadSnapshot(room.id);
                                  logUiSuccess(
                                    `已中止 @${a.handle}（已产出内容已保留并标记「已中断」）`,
                                    { source: "Hub" },
                                  );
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
                                try {
                                  const stopped = await api.stopRoom(room.id);
                                  setLiveStreams({});
                                  setLiveTraces({});
                                  await loadSnapshot(room.id);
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
                              全部中止 ({workingAgents.length})
                            </button>
                          </div>
                        </div>
                      )}
                    </div>
                  )}
                  <button
                    disabled={!room || (!input.trim() && !pastedImage)}
                    onClick={handleSend}
                    className="inline-flex items-center gap-1 px-3 py-1 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90 disabled:opacity-40"
                  >
                    <Send className="w-3 h-3" /> 发送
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
              title="拖动调整审查栏宽度 · 双击恢复默认"
              className="relative w-[1px] shrink-0 bg-[var(--border)] cursor-col-resize group z-20"
            >
              <div className="absolute inset-y-0 -left-[4px] -right-[4px] group-hover:bg-[var(--primary)]/25 transition-colors" />
            </div>

            <InspectorPane
              room={room}
              agents={agents}
              worktrees={snapshot?.worktrees ?? []}
              skills={skills}
              mcpServers={mcpServers}
              meshInfo={meshInfo}
              width={rightWidth}
              onRefreshRoom={handleRefreshRoom}
              onSyncAssets={syncAssets}
              onSendInlineComment={handleSendInlineComment}
              onUseSkill={handleUseSkill}
              onBindRoomDirectory={handleBindRoomDirectory}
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
            <div className="font-semibold text-sm">添加协作成员（全 Harness / 跨机节点）</div>
            <div className="space-y-1">
              <label className="text-[var(--muted)]">成员 Handle（无需 @）</label>
              <input
                value={agentHandle}
                onChange={(e) => setAgentHandle(e.target.value)}
                placeholder="例如 mac-claude / workbuddy / deepseek-review"
                className="w-full px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] focus:outline-none focus:border-[var(--primary)]"
              />
            </div>
            <div className="grid grid-cols-2 gap-2">
              <div className="space-y-1">
                <label className="text-[var(--muted)]">引擎 / Harness</label>
                <select
                  value={agentPreset}
                  onChange={(e) => setAgentPreset(e.target.value)}
                  className="w-full px-2 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)]"
                >
                  <option value="hermes">Hermes CLI</option>
                  <option value="claude">Claude Code</option>
                  <option value="codex">Codex CLI</option>
                  <option value="gemini">Gemini CLI</option>
                  <option value="opencode">OpenCode</option>
                  <option value="aider">Aider</option>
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
                <label className="text-[var(--muted)]">模型覆盖（可选）</label>
                <input
                  value={agentModel}
                  onChange={(e) => setAgentModel(e.target.value)}
                  placeholder="如 deepseek-chat"
                  className="w-full px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] focus:outline-none"
                />
              </div>
            </div>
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
    </div>
  );
}
