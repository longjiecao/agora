import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  ChevronDown,
  Folder,
  LayoutGrid,
  Lock,
  Palette,
  Paperclip,
  Plus,
  Send,
  Shield,
  Square,
  Star,
} from "lucide-react";
import { open } from "@tauri-apps/plugin-dialog";
import { api } from "./api";
import { InspectorPane } from "./components/InspectorPane";
import type {
  Agent,
  BootstrapPayload,
  DecisionOption,
  DetectedHarness,
  DispatchPlan,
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
  { id: "warm", label: "暖色", dot: "#d97706" },
  { id: "dopamine", label: "多巴胺", dot: "#ec4899" },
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

export default function App() {
  const [boot, setBoot] = useState<BootstrapPayload | null>(null);
  const [activeRoomId, setActiveRoomId] = useState<string | null>(null);
  const [snapshot, setSnapshot] = useState<RoomSnapshot | null>(null);
  const [skills, setSkills] = useState<SkillRecord[]>([]);
  const [mcpServers, setMcpServers] = useState<McpServerRecord[]>([]);
  const [meshInfo, setMeshInfo] = useState<MeshInfoPayload | null>(null);
  const [harnesses, setHarnesses] = useState<DetectedHarness[]>([]);
  const [input, setInput] = useState("");
  const [pastedImage, setPastedImage] = useState<string | null>(null);
  const [liveTraces, setLiveTraces] = useState<Record<string, { tool: string; summary: string }[]>>({});
  const [expandedTrace, setExpandedTrace] = useState<Record<string, boolean>>({});
  const [steerText, setSteerText] = useState("");
  const [steeringBusy, setSteeringBusy] = useState(false);
  const [mentionPickerOpen, setMentionPickerOpen] = useState(false);
  const [theme, setTheme] = useState<ThemeMode>(() => {
    const saved = localStorage.getItem("agora-theme") as ThemeMode | null;
    return saved && ["dark", "light", "warm", "dopamine"].includes(saved) ? saved : "dark";
  });
  const [themeMenuOpen, setThemeMenuOpen] = useState(false);
  const [newRoomOpen, setNewRoomOpen] = useState(false);

  useEffect(() => {
    document.documentElement.dataset.theme = theme;
    localStorage.setItem("agora-theme", theme);
  }, [theme]);
  const [newRoomName, setNewRoomName] = useState("");
  const [newRoomPath, setNewRoomPath] = useState("");
  const [addAgentOpen, setAddAgentOpen] = useState(false);
  const [agentHandle, setAgentHandle] = useState("");
  const [agentPreset, setAgentPreset] = useState("claude");
  const [agentNodeId, setAgentNodeId] = useState("");
  const [agentWriteMode, setAgentWriteMode] = useState<WriteMode>("worktree");
  const [agentModel, setAgentModel] = useState("");
  const [errorBanner, setErrorBanner] = useState<string | null>(null);
  function hasMention(text: string, handle: string): boolean {
    const escaped = handle.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
    return new RegExp(`(^|\\s)@${escaped}(?=\\s|$)`, "i").test(text);
  }

  function toggleMention(handle: string) {
    setInput((prev) => {
      const escaped = handle.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
      const re = new RegExp(`(^|\\s)@${escaped}(?=\\s|$)`, "gi");
      if (re.test(prev)) {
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

  const loadBootstrap = useCallback(async () => {
    const b = await api.bootstrap();
    setBoot(b);
    setActiveRoomId((prev) => prev ?? b.rooms[0]?.id ?? null);
  }, []);

  const loadSnapshot = useCallback(async (roomId: string) => {
    const snap = await api.getRoomSnapshot(roomId);
    setSnapshot(snap);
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
      const h = await api.detectHarnesses();
      setHarnesses(h);
    } catch {
      // Non-fatal
    }
  }, []);

  useEffect(() => {
    loadBootstrap();
    syncAssets();
    loadMesh();
  }, [loadBootstrap, syncAssets, loadMesh]);

  useEffect(() => {
    if (activeRoomId) {
      loadSnapshot(activeRoomId);
    }
  }, [activeRoomId, loadSnapshot]);

  useEffect(() => {
    let unlisten: (() => void) | null = null;
    api
      .subscribeEvents((ev) => {
        if (ev.type === "nodes_updated") {
          loadMesh();
          return;
        }
        if (ev.type === "usage_updated") {
          setBoot((prev) => (prev ? { ...prev, usage_today: ev.summary } : prev));
          return;
        }
        if (ev.type === "tool_trace") {
          setLiveTraces((prev) => {
            const list = prev[ev.agent_handle] ?? [];
            return {
              ...prev,
              [ev.agent_handle]: [...list.slice(-30), { tool: ev.tool, summary: ev.summary }],
            };
          });
          return;
        }
        if (activeRoomId && "room_id" in ev && ev.room_id === activeRoomId) {
          loadSnapshot(activeRoomId);
        }
        loadBootstrap();
      })
      .then((fn) => {
        unlisten = fn;
      });
    return () => {
      if (unlisten) unlisten();
    };
  }, [activeRoomId, loadBootstrap, loadSnapshot]);

  useEffect(() => {
    endRef.current?.scrollIntoView({ behavior: "smooth" });
  }, [snapshot?.messages.length]);

  const room = snapshot?.room ?? null;
  const agents = snapshot?.agents ?? [];
  const messages = snapshot?.messages ?? [];
  const pendingDecisions = snapshot?.pending_decisions ?? [];
  const leadAgent = useMemo(
    () => agents.find((a) => a.id === room?.lead_agent_id) ?? agents[0] ?? null,
    [agents, room],
  );
  const workingAgent = useMemo(
    () => agents.find((a) => a.status === "working" || a.status === "thinking") ?? null,
    [agents],
  );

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
    const handle = agentHandle.trim().toLowerCase().replace(/^@/, "");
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
    await api.addAgent(agent);
    setAddAgentOpen(false);
    setAgentHandle("");
    setAgentModel("");
    await loadSnapshot(room.id);
  }

  async function handleCreateRoom() {
    if (!newRoomName.trim() || !newRoomPath.trim()) return;
    try {
      const created = await api.createRoom(newRoomName.trim(), newRoomPath.trim());
      setNewRoomOpen(false);
      setNewRoomName("");
      setNewRoomPath("");
      await loadBootstrap();
      setActiveRoomId(created.id);
    } catch (e) {
      setErrorBanner(String(e));
    }
  }

  async function updateSettings(patch: Partial<Pick<NonNullable<typeof room>, "collab_mode" | "max_auto_hops" | "anti_sycophancy">>) {
    if (!room) return;
    await api.updateRoomSettings({
      room_id: room.id,
      collab_mode: patch.collab_mode ?? room.collab_mode,
      lead_agent_id: room.lead_agent_id,
      max_auto_hops: patch.max_auto_hops ?? room.max_auto_hops,
      anti_sycophancy: patch.anti_sycophancy ?? room.anti_sycophancy,
      worktree_env_files: room.worktree_env_files,
    });
    await loadSnapshot(room.id);
  }

  async function handleSend() {
    if (!room || !input.trim()) return;
    const text = input.trim();
    setInput("");
    const img = pastedImage;
    setPastedImage(null);
    setErrorBanner(null);
    try {
      await api.postMessage(room.id, text, img);
    } catch (e) {
      setErrorBanner(String(e));
    }
  }

  async function handlePaste(e: React.ClipboardEvent<HTMLInputElement>) {
    const items = e.clipboardData?.items;
    if (!items) return;
    for (const item of items) {
      if (item.type.startsWith("image/")) {
        const file = item.getAsFile();
        if (!file) continue;
        const buf = new Uint8Array(await file.arrayBuffer());
        const saved = await api.savePastedImage(Array.from(buf));
        setPastedImage(saved);
        e.preventDefault();
        break;
      }
    }
  }

  function renderMessage(m: Message) {
    if (m.sender_handle === "human") {
      return (
        <div key={m.id} className="flex justify-end">
          <div className="max-w-[82%] rounded-xl rounded-tr-sm px-3.5 py-2 bg-[var(--primary)] text-white text-xs leading-relaxed whitespace-pre-wrap">
            {m.summary_text}
          </div>
        </div>
      );
    }

    const trace = (m.detail?.trace as { tool: string; summary: string }[] | undefined) ?? [];

    if (m.msg_type === "dispatch_plan" && m.detail) {
      const plan = m.detail as unknown as DispatchPlan;
      return (
        <div key={m.id} className="flex gap-2.5 items-start">
          <div className="w-6 h-6 rounded-md bg-[var(--primary)]/15 text-[var(--primary)] border border-[var(--primary)]/30 flex items-center justify-center font-mono text-xs font-semibold shrink-0 mt-0.5">
            {initials(m.sender_handle)}
          </div>
          <div className="flex-1 min-w-0 rounded-xl border border-[var(--border)] bg-[var(--card)] p-3 text-xs space-y-2.5">
            <div className="flex items-center justify-between">
              <span className="font-semibold">
                @{m.sender_handle} <span className="text-[var(--muted)] font-normal">派活计划</span>
              </span>
              <span className="px-1.5 py-0.5 rounded bg-[var(--primary)]/15 text-[var(--primary)]">
                {m.is_resolved ? "已批准执行" : "待批准"}
              </span>
            </div>
            <p className="text-[var(--muted)]">{plan.summary}</p>
            <div className="rounded-lg bg-[var(--bg)] border border-[var(--border)] p-2 space-y-1">
              {(plan.tasks ?? []).map((t, i) => (
                <div key={i} className="text-[var(--muted)]">
                  <span className="text-[var(--fg)] font-medium">
                    {i + 1}. @{t.target}
                  </span>{" "}
                  [{t.worktree ? "Worktree" : "只读"}]: {t.task}
                </div>
              ))}
            </div>
            {!m.is_resolved && room && (
              <div className="flex gap-2">
                <button
                  onClick={() => api.approvePlan(room.id, m.id)}
                  className="px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium hover:opacity-90 transition"
                >
                  批准执行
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
        <div key={m.id} id={`decision-${m.id}`} className="flex gap-2.5 items-start">
          <div className="w-6 h-6 rounded-md bg-[#eab308]/15 text-[#eab308] border border-[#eab308]/30 flex items-center justify-center font-mono text-xs font-semibold shrink-0 mt-0.5">
            {initials(m.sender_handle)}
          </div>
          <div className="flex-1 min-w-0 rounded-xl border border-[#eab308]/50 bg-[var(--card)] p-3 text-xs space-y-2.5">
            <div className="flex items-center justify-between">
              <span className="font-semibold">@{m.sender_handle}</span>
              <span className="px-1.5 py-0.5 rounded bg-[#eab308]/15 text-[#eab308] font-medium">
                {m.is_resolved ? "已决策" : "需人工决策"}
              </span>
            </div>
            <p className="text-[var(--muted)] leading-relaxed">{m.summary_text}</p>
            {!m.is_resolved && room && (
              <div className="flex flex-wrap gap-1.5">
                {options.map((opt) => (
                  <button
                    key={opt.id}
                    onClick={() => api.resolveDecision(room.id, m.id, opt.id, null)}
                    className={`px-2.5 py-1.5 rounded-md font-medium transition ${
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
      <div key={m.id} className="flex gap-2.5 items-start">
        <div className="w-6 h-6 rounded-md bg-[var(--bg)] border border-[var(--border)] flex items-center justify-center font-mono text-xs font-semibold shrink-0 mt-0.5">
          {initials(m.sender_handle)}
        </div>
        <div className="flex-1 min-w-0 rounded-xl border border-[var(--border)] bg-[var(--card)] p-3 text-xs space-y-2">
          <div className="flex items-center justify-between">
            <span className="font-semibold">@{m.sender_handle}</span>
            {trace.length > 0 && (
              <button
                onClick={() =>
                  setExpandedTrace((p) => ({ ...p, [m.id]: !p[m.id] }))
                }
                className="text-[var(--muted)] hover:text-[var(--fg)] inline-flex items-center gap-1"
              >
                <span>执行日志 ({trace.length})</span>
                <ChevronDown className="w-3 h-3" />
              </button>
            )}
          </div>
          <p className="text-[var(--fg)]/90 leading-relaxed whitespace-pre-wrap">
            {m.summary_text}
          </p>
          {expandedTrace[m.id] && trace.length > 0 && (
            <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-2 font-mono text-xs text-[var(--muted)] space-y-0.5 max-h-40 overflow-y-auto scroll-thin">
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
  }

  return (
    <div className="h-screen w-screen flex flex-col overflow-hidden bg-[var(--bg)] text-[var(--fg)] select-none">
      {/* Top Bar */}
      <header className="h-[44px] shrink-0 flex items-center justify-between px-3.5 border-b border-[var(--border)] bg-[var(--sidebar)]">
        <div className="flex items-center gap-2.5 text-xs">
          <div className="flex items-center gap-1.5 font-semibold tracking-tight">
            <LayoutGrid className="w-3.5 h-3.5 text-[var(--primary)]" />
            <span>Agora</span>
          </div>
          {room && (
            <>
              <span className="text-[var(--muted)]">/</span>
              <span className="font-medium">{room.name}</span>
              <span className="font-mono text-[var(--muted)] px-1.5 py-0.5 rounded bg-[var(--bg)] border border-[var(--border)]">
                {room.base_branch}
              </span>
            </>
          )}
          {pendingDecisions.length > 0 && (
            <button
              onClick={() => {
                const first = pendingDecisions[0];
                document
                  .getElementById(`decision-${first.id}`)
                  ?.scrollIntoView({ behavior: "smooth", block: "center" });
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
              <button
                onClick={() =>
                  updateSettings({
                    collab_mode: room.collab_mode === "lead" ? "peer" : "lead",
                  })
                }
                className="inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30 font-medium transition"
              >
                <Star className="w-3.5 h-3.5 text-[var(--primary)]" />
                <span>
                  {room.collab_mode === "lead"
                    ? `主导 · @${leadAgent?.handle ?? "agy"}`
                    : "平等协作"}
                </span>
              </button>

              <button
                onClick={async () => {
                  await api.setRoomLocalOnly(room.id, !room.local_only);
                  await loadSnapshot(room.id);
                }}
                title="开启后禁止向任何远端节点发送提示词或代码"
                className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border font-medium transition ${
                  room.local_only
                    ? "border-[#eab308]/60 bg-[#eab308]/15 text-[#eab308]"
                    : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)]"
                }`}
              >
                <Lock className="w-3.5 h-3.5" />
                <span>{room.local_only ? "仅限本机" : "允许跨机"}</span>
              </button>

              <button
                onClick={() =>
                  updateSettings({ anti_sycophancy: !room.anti_sycophancy })
                }
                className={`inline-flex items-center gap-1.5 px-2.5 py-1 rounded-md border font-medium transition ${
                  room.anti_sycophancy
                    ? "border-[var(--primary)]/50 bg-[var(--primary)]/12 text-[var(--primary)]"
                    : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)]"
                }`}
              >
                <Shield className="w-3.5 h-3.5" />
                <span>{room.anti_sycophancy ? "严格审查" : "常规审查"}</span>
              </button>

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
                <span className="px-2 font-mono font-semibold">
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

          <div className="relative">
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

          <span className="font-mono px-2 py-1 rounded-md border border-[var(--border)] bg-[var(--bg)] text-[var(--muted)]">
            ${(boot?.usage_today.total_cost_usd ?? 0).toFixed(3)} / $
            {(boot?.daily_cost_limit ?? 50).toFixed(0)}
          </span>
        </div>
      </header>

      {/* Main 3-Pane Body */}
      <div className="flex-1 min-h-0 flex">
        {/* Left Sidebar */}
        <aside className="w-[215px] shrink-0 border-r border-[var(--border)] bg-[var(--sidebar)] flex flex-col justify-between p-2.5 overflow-y-auto scroll-thin">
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
                  <button
                    key={r.id}
                    onClick={() => setActiveRoomId(r.id)}
                    className={`w-full px-2 py-1.5 rounded-md flex items-center justify-between text-left transition ${
                      r.id === activeRoomId
                        ? "bg-[var(--card)] border border-[var(--border)] font-medium text-[var(--fg)]"
                        : "text-[var(--muted)] hover:bg-[var(--card)]/50"
                    }`}
                  >
                    <span className="inline-flex items-center gap-1.5 truncate">
                      <Folder className="w-3.5 h-3.5 text-[var(--primary)] shrink-0" />
                      <span className="truncate">{r.name}</span>
                    </span>
                    {r.status !== "idle" && (
                      <span className="w-1.5 h-1.5 rounded-full bg-[#eab308] shrink-0" />
                    )}
                  </button>
                ))}
              </div>
            </div>

            {room && (
              <div>
                <div className="flex items-center justify-between text-xs text-[var(--muted)] px-1.5 mb-1.5 font-medium">
                  <span>协作成员 ({agents.length})</span>
                  <button
                    onClick={() => setAddAgentOpen(true)}
                    className="hover:text-[var(--fg)]"
                    title="添加任意 Harness 或远端节点成员"
                  >
                    <Plus className="w-3.5 h-3.5" />
                  </button>
                </div>
                <div className="space-y-1.5 text-xs">
                  {agents.map((a: Agent) => (
                    <div
                      key={a.id}
                      onClick={() => toggleMention(a.handle)}
                      title={hasMention(input, a.handle) ? "点击取消 @" : "点击 @ 提及该成员"}
                      className={`p-2 rounded-lg border cursor-pointer flex items-center gap-2 transition ${
                        hasMention(input, a.handle)
                          ? "border-[var(--primary)] bg-[var(--primary)]/10"
                          : "border-[var(--border)] bg-[var(--card)] hover:border-[var(--fg)]/25"
                      }`}
                    >
                      <div className="w-6 h-6 rounded-md bg-[var(--bg)] border border-[var(--border)] flex items-center justify-center font-mono font-semibold shrink-0">
                        {initials(a.handle)}
                      </div>
                      <div className="min-w-0 flex-1">
                        <div className="flex items-center gap-1.5">
                          <span className="font-medium truncate">@{a.handle}</span>
                          <span
                            className={`px-1 py-0.2 rounded border text-[9px] font-mono shrink-0 ${agentKindBadge(a).cls}`}
                          >
                            {agentKindBadge(a).label}
                          </span>
                        </div>
                        <div className="text-[var(--muted)] truncate">
                          {a.adapter_type === "mcp_client"
                            ? "外部 IDE 客户端"
                            : a.adapter_type === "http_openai"
                              ? "HTTP 模型接口"
                              : a.write_mode === "worktree"
                                ? "Worktree 编码"
                                : "只读审查"}
                        </div>
                      </div>
                      <span
                        className={`w-1.5 h-1.5 rounded-full shrink-0 ${
                          a.status === "working" || a.status === "thinking"
                            ? "bg-[#eab308] animate-pulse"
                            : a.status === "idle"
                              ? "bg-[#22c55e]"
                              : "bg-[var(--muted)]/40"
                        }`}
                      />
                    </div>
                  ))}
                </div>
              </div>
            )}
          </div>

          <div className="p-2.5 rounded-lg border border-[var(--border)] bg-[var(--bg)]/60 text-xs space-y-1.5 text-[var(--muted)]">
            <div className="flex items-center justify-between">
              <span>IPC 管道</span>
              <span className="text-[#22c55e]">在线</span>
            </div>
            <div className="font-mono truncate opacity-75">
              {boot?.pipe_name ?? "\\\\.\\pipe\\agora-hub"}
            </div>
          </div>
        </aside>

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
                      a.status === "working" || a.status === "thinking"
                        ? "px-1.5 py-0.5 rounded bg-[#eab308]/15 text-[#eab308] font-medium"
                        : ""
                    }
                  >
                    @{a.handle}
                  </span>
                </span>
              ))}
            </div>
            <span className="font-mono text-[var(--muted)] shrink-0">
              {room ? `Max Hops: ${room.max_auto_hops}` : "未选择工作区"}
            </span>
          </div>

          {errorBanner && (
            <div className="px-3.5 py-2 bg-[#ef4444]/15 border-b border-[#ef4444]/40 text-xs text-[#f87171] flex justify-between">
              <span>{errorBanner}</span>
              <button onClick={() => setErrorBanner(null)}>关闭</button>
            </div>
          )}

          {/* Messages */}
          <div className="flex-1 min-h-0 p-3.5 space-y-3 overflow-y-auto scroll-thin select-text">
            {!room ? (
              <div className="h-full flex flex-col items-center justify-center text-center gap-3 text-xs text-[var(--muted)]">
                <p>选择一个本地 Git 仓库创建 Agora 协作房间</p>
                <button
                  onClick={() => setNewRoomOpen(true)}
                  className="px-3.5 py-2 rounded-lg bg-[var(--primary)] text-white font-medium"
                >
                  新建项目工作区
                </button>
              </div>
            ) : (
              <>
                {messages.map(renderMessage)}

                {/* Mid-Task Steering Card while an agent is working */}
                {workingAgent && (
                  <div className="rounded-xl border border-[#eab308]/40 bg-[var(--card)] p-3 text-xs space-y-2">
                    <div className="flex items-center justify-between">
                      <span className="font-semibold text-[#eab308]">
                        @{workingAgent.handle} 正在执行中...
                      </span>
                      <span className="font-mono text-[var(--muted)]">
                        {(liveTraces[workingAgent.handle] ?? []).length} 步工具调用
                      </span>
                    </div>
                    <div className="flex gap-1.5">
                      <input
                        value={steerText}
                        onChange={(e) => setSteerText(e.target.value)}
                        onKeyDown={async (e) => {
                          if (e.key === "Enter" && steerText.trim() && !steeringBusy) {
                            e.preventDefault();
                            setSteeringBusy(true);
                            try {
                              await api.steerAgent(room.id, workingAgent.handle, steerText.trim());
                              setSteerText("");
                            } catch (err) {
                              setErrorBanner(`注入失败: ${String(err)}`);
                            } finally {
                              setSteeringBusy(false);
                            }
                          }
                        }}
                        placeholder="输入纠偏指令后点击注入（或按 Enter）..."
                        className="flex-1 px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] text-xs focus:outline-none focus:border-[var(--primary)]"
                      />
                      <button
                        disabled={!steerText.trim() || steeringBusy}
                        onClick={async () => {
                          if (!steerText.trim() || steeringBusy) return;
                          setSteeringBusy(true);
                          try {
                            await api.steerAgent(room.id, workingAgent.handle, steerText.trim());
                            setSteerText("");
                          } catch (err) {
                            setErrorBanner(`注入失败: ${String(err)}`);
                          } finally {
                            setSteeringBusy(false);
                          }
                        }}
                        className="px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] font-medium disabled:opacity-40 disabled:cursor-not-allowed"
                      >
                        {steeringBusy ? "注入中..." : "注入"}
                      </button>
                    </div>
                  </div>
                )}
                <div ref={endRef} />
              </>
            )}
          </div>

          {/* Composer */}
          <div className="shrink-0 p-3 border-t border-[var(--border)] bg-[var(--card)]">
            {pastedImage && (
              <div className="mb-2 px-2 py-1 rounded bg-[var(--bg)] border border-[var(--border)] text-xs flex items-center justify-between text-[var(--muted)]">
                <span className="truncate">已附带截图: {pastedImage}</span>
                <button onClick={() => setPastedImage(null)}>移除</button>
              </div>
            )}
            <div className="rounded-lg border border-[var(--border)] bg-[var(--bg)] p-2 focus-within:border-[var(--primary)] transition">
              <input
                value={input}
                onChange={(e) => setInput(e.target.value)}
                onPaste={handlePaste}
                onKeyDown={(e) => {
                  if (e.key === "Enter" && !e.shiftKey) {
                    e.preventDefault();
                    handleSend();
                  }
                }}
                disabled={!room}
                placeholder="输入指令，@ 提及成员，Ctrl+V 粘贴截图，Enter 发送..."
                className="w-full bg-transparent text-xs px-1 pb-2 focus:outline-none disabled:opacity-50"
              />
              <div className="flex items-center justify-between pt-1.5 border-t border-[var(--border)]/60 text-xs">
                <div className="relative flex items-center gap-1 text-[var(--muted)]">
                  <button
                    disabled={!room}
                    onClick={() => setMentionPickerOpen((v) => !v)}
                    className={`px-2 py-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] disabled:opacity-40 ${
                      mentionPickerOpen ? "bg-[var(--card)] text-[var(--fg)]" : ""
                    }`}
                  >
                    @ 成员
                  </button>
                  {mentionPickerOpen && room && (
                    <div className="absolute bottom-8 left-0 z-30 min-w-[200px] p-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)] shadow-xl space-y-0.5">
                      <button
                        onClick={() => {
                          toggleMention("all");
                          setMentionPickerOpen(false);
                        }}
                        className={`w-full px-2 py-1 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                          hasMention(input, "all") ? "text-[var(--primary)] font-medium" : "text-[var(--fg)]"
                        }`}
                      >
                        <span>@all（全体成员）</span>
                        {hasMention(input, "all") && <span>已选</span>}
                      </button>
                      {agents.map((a) => {
                        const selected = hasMention(input, a.handle);
                        return (
                          <button
                            key={a.id}
                            onClick={() => toggleMention(a.handle)}
                            className={`w-full px-2 py-1 rounded text-left flex items-center justify-between hover:bg-[var(--bg)] ${
                              selected ? "text-[var(--primary)] font-medium" : "text-[var(--fg)]"
                            }`}
                          >
                            <span className="truncate">@{a.handle}</span>
                            <span className="inline-flex items-center gap-1 shrink-0">
                              <span
                                className={`px-1 rounded border text-[9px] font-mono ${agentKindBadge(a).cls}`}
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
                  <button
                    disabled={!room}
                    onClick={() => {
                      setInput((p) => {
                        if (p.includes("双脑盲审")) return p;
                        const prefix = "@agy @hermes-arch 请进行双脑盲审：";
                        return p.trim() ? `${prefix}${p.trim()}` : prefix;
                      });
                    }}
                    className="px-2 py-0.5 rounded hover:bg-[var(--card)] hover:text-[var(--fg)] disabled:opacity-40"
                  >
                    /blind
                  </button>
                  <span className="px-2 py-0.5 inline-flex items-center gap-1">
                    <Paperclip className="w-3 h-3" /> 粘贴截图
                  </span>
                </div>
                <div className="flex items-center gap-1.5">
                  <button
                    disabled={!room}
                    onClick={() => room && api.stopRoom(room.id)}
                    className="inline-flex items-center gap-1 px-2.5 py-1 rounded-md border border-[var(--border)] text-[#ef4444] hover:bg-[#ef4444]/10 font-medium disabled:opacity-40"
                  >
                    <Square className="w-3 h-3" /> 中止
                  </button>
                  <button
                    disabled={!room || !input.trim()}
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

        {/* Right Inspector */}
        <InspectorPane
          room={room}
          agents={agents}
          worktrees={snapshot?.worktrees ?? []}
          skills={skills}
          mcpServers={mcpServers}
          meshInfo={meshInfo}
          onRefreshRoom={() => activeRoomId && loadSnapshot(activeRoomId)}
          onSyncAssets={syncAssets}
          onSendInlineComment={(handle, file, line, note) => {
            if (room) {
              api.postMessage(
                room.id,
                `@${handle} 请修改 ${file} 第 ${line} 行：${note}`,
                null,
              );
            }
          }}
        />
      </div>

      {/* Add Universal Harness / Remote Node Agent Modal */}
      {addAgentOpen && (
        <div className="fixed inset-0 bg-black/60 flex items-center justify-center z-50">
          <div className="w-[430px] rounded-xl border border-[var(--border)] bg-[var(--card)] p-4 space-y-3 text-xs shadow-2xl">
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
                  <option value="worktree">独立 Worktree（可写）</option>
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

      {/* New Room Modal */}
      {newRoomOpen && (
        <div className="fixed inset-0 bg-black/60 flex items-center justify-center z-50">
          <div className="w-[420px] rounded-xl border border-[var(--border)] bg-[var(--card)] p-4 space-y-3 text-xs shadow-2xl">
            <div className="font-semibold text-sm">新建项目工作区</div>
            <div className="space-y-1">
              <label className="text-[var(--muted)]">项目名称</label>
              <input
                value={newRoomName}
                onChange={(e) => setNewRoomName(e.target.value)}
                placeholder="例如 my-backend"
                className="w-full px-2.5 py-1.5 rounded-md border border-[var(--border)] bg-[var(--bg)] focus:outline-none focus:border-[var(--primary)]"
              />
            </div>
            <div className="space-y-1">
              <label className="text-[var(--muted)]">本地 Git 仓库路径</label>
              <div className="flex gap-1.5">
                <input
                  value={newRoomPath}
                  onChange={(e) => setNewRoomPath(e.target.value)}
                  placeholder="例如 H:\my-backend"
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
                onClick={handleCreateRoom}
                className="px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium"
              >
                创建房间
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
}
