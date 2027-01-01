import { useEffect, useMemo, useState } from "react";
import {
  ArrowRightLeft,
  Download,
  ExternalLink,
  FolderOpen,
  Globe,
  Info,
  Keyboard,
  Layers,
  Palette,
  Plus,
  RefreshCw,
  RotateCcw,
  Settings,
  ShieldCheck,
  Sparkles,
  Wrench,
  X,
} from "lucide-react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { api } from "../api";
import { type Locale, useI18n } from "../i18n";
import { logUiError, logUiSuccess } from "../logStore";
import { setAutoFixMaxRounds, useAppSettings } from "../settingsStore";
import type {
  Agent,
  AgentModelsInfo,
  CollabPolicy,
  FallbackPersistence,
  OnModelSwitchResume,
  Room,
  RoomPolicyOverrides,
  TimeoutAction,
} from "../types";

export type ThemeId = "dark" | "light" | "warm" | "dopamine";
export type SettingsSection = "general" | "collab" | "shortcuts";
export type SettingsScope = "global" | "room";

interface SettingsModalProps {
  open: boolean;
  onClose: () => void;
  theme: ThemeId;
  onSelectTheme: (theme: ThemeId) => void;
  appVersion?: string;
  initialSection?: SettingsSection;
  initialScope?: SettingsScope;
  room?: Room | null;
  agents?: Agent[];
  onPolicySaved?: () => void;
}

const DEFAULT_COLLAB_POLICY: CollabPolicy = {
  on_model_switch_resume: "error_card_only",
  fallback_persistence: "turn_only",
  transient_retry_count: 2,
  max_auto_hops: -1,
  auto_review_enabled: true,
  auto_review_rounds: 3,
  auto_review_allow_refresh: true,
  timeout_action: "soft_warn",
  idle_timeout_secs: 300,
  tool_idle_timeout_secs: 900,
  auto_summary_enabled: false,
  auto_summary_interval: 6,
  engine_fallback_models: {},
};

const GLOBAL_ENGINES: { key: string; label: string; probePreset: string }[] = [
  { key: "hermes", label: "Hermes CLI", probePreset: "hermes" },
  { key: "agy", label: "Antigravity (ACP / CLI)", probePreset: "agy-acp" },
  { key: "claude", label: "Claude Code", probePreset: "claude" },
  { key: "codex", label: "Codex CLI", probePreset: "codex" },
  { key: "gemini", label: "Gemini CLI", probePreset: "gemini" },
  { key: "opencode", label: "OpenCode", probePreset: "opencode" },
  { key: "http_openai", label: "OpenAI API", probePreset: "http_openai" },
];

export function canonicalEngineKey(agent: Agent): string {
  if (agent.adapter_type === "cli_hermes") return "hermes";
  if (agent.adapter_type === "http_openai") return "http_openai";
  if (agent.adapter_type === "mcp_client") return "mcp_client";
  const preset =
    typeof agent.adapter_config?.preset === "string"
      ? agent.adapter_config.preset.trim().toLowerCase()
      : "";
  if (preset.startsWith("agy")) return "agy";
  if (preset.startsWith("claude")) return "claude";
  if (preset.startsWith("codex")) return "codex";
  if (preset.startsWith("gemini")) return "gemini";
  if (preset.startsWith("opencode")) return "opencode";
  if (preset.startsWith("kiro")) return "kiro";
  if (preset.startsWith("cursor")) return "cursor";
  if (preset.startsWith("aider")) return "aider";
  return preset || "custom";
}

const THEME_CARDS: {
  id: ThemeId;
  zh: string;
  en: string;
  descZh: string;
  descEn: string;
  bg: string;
  accent: string;
  border: string;
}[] = [
  {
    id: "warm",
    zh: "暖色",
    en: "Warm",
    descZh: "柔和纸感，适合长时间阅读",
    descEn: "Soft paper tone for long sessions",
    bg: "#f7f2ea",
    accent: "#c86d3b",
    border: "#e3d6c4",
  },
  {
    id: "light",
    zh: "亮白",
    en: "Light",
    descZh: "清晰利落，日间高对比",
    descEn: "Crisp neutral daylight palette",
    bg: "#ffffff",
    accent: "#2563eb",
    border: "#e5e7eb",
  },
  {
    id: "dark",
    zh: "暗黑",
    en: "Dark",
    descZh: "低眩光深色，夜间沉浸开发",
    descEn: "Low-glare dark workspace",
    bg: "#111318",
    accent: "#3b82f6",
    border: "#262b36",
  },
  {
    id: "dopamine",
    zh: "多巴胺",
    en: "Vibrant",
    descZh: "明快暖橙，高辨识度活力感",
    descEn: "Energetic warm orange accents",
    bg: "#fff7ed",
    accent: "#f97316",
    border: "#fed7aa",
  },
];

export function SettingsModal({
  open,
  onClose,
  theme,
  onSelectTheme,
  appVersion = "0.7.0",
  initialSection = "general",
  initialScope = "global",
  room = null,
  agents = [],
  onPolicySaved,
}: SettingsModalProps) {
  const { locale, setLocale, tr } = useI18n();
  const settings = useAppSettings();
  const [section, setSection] = useState<SettingsSection>(initialSection);
  const [scope, setScope] = useState<SettingsScope>(initialScope);
  const [busyAction, setBusyAction] = useState<string | null>(null);

  // Two-tier policy state (SQLite backed)
  const [globalPolicy, setGlobalPolicy] = useState<CollabPolicy>(DEFAULT_COLLAB_POLICY);
  const [roomOverrides, setRoomOverrides] = useState<RoomPolicyOverrides>({});
  const [savingPolicy, setSavingPolicy] = useState(false);

  // Fallback model editor inputs (per engine in global scope, per agentId in room scope)
  const [engineInput, setEngineInput] = useState<Record<string, string>>({});
  const [engineSuggestions, setEngineSuggestions] = useState<Record<string, string[]>>({});
  const [agentInput, setAgentInput] = useState<Record<string, string>>({});
  const [agentModelsInfo, setAgentModelsInfo] = useState<Record<string, AgentModelsInfo>>({});
  const [selectedGlobalEngine, setSelectedGlobalEngine] = useState<string>("hermes");

  useEffect(() => {
    if (!open) return;
    setSection(initialSection);
    setScope(initialScope === "room" && room ? "room" : "global");
    api
      .getCollabPolicyDefaults()
      .then((p) => setGlobalPolicy(p))
      .catch(() => {});
    setRoomOverrides(room?.policy_overrides ?? {});
  }, [open, initialSection, initialScope, room?.id]);

  // Keep room overrides synced when snapshot updates while modal is open
  useEffect(() => {
    if (open && room) {
      setRoomOverrides(room.policy_overrides ?? {});
    }
  }, [open, room?.policy_overrides]);

  // Lazily probe preset models when viewing Global Fallback section
  useEffect(() => {
    if (!open || section !== "collab" || scope !== "global") return;
    const eng = GLOBAL_ENGINES.find((e) => e.key === selectedGlobalEngine);
    if (!eng || engineSuggestions[eng.key]) return;
    api
      .listPresetModels(eng.probePreset, false)
      .then((info) => {
        setEngineSuggestions((prev) => ({
          ...prev,
          [eng.key]: info.models.map((m) => m.id),
        }));
      })
      .catch(() => {});
  }, [open, section, scope, selectedGlobalEngine, engineSuggestions]);

  // Lazily probe live models for non-GUI agents in the current room
  const configurableAgents = useMemo(
    () => agents.filter((a) => a.adapter_type !== "mcp_client"),
    [agents],
  );
  useEffect(() => {
    if (!open || section !== "collab" || scope !== "room" || !room) return;
    for (const a of configurableAgents) {
      if (agentModelsInfo[a.id]) continue;
      api
        .listAgentModels(room.id, a.id, false)
        .then((info) => {
          setAgentModelsInfo((prev) => ({ ...prev, [a.id]: info }));
        })
        .catch(() => {});
    }
  }, [open, section, scope, room?.id, configurableAgents, agentModelsInfo]);

  useEffect(() => {
    if (!open) return;
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "Escape") {
        e.preventDefault();
        onClose();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [open, onClose]);

  if (!open) return null;

  const isRoomScope = scope === "room" && room !== null;

  // Effective value for a policy field in current view
  function effectiveVal<K extends keyof RoomPolicyOverrides>(
    key: K,
  ): CollabPolicy[K] {
    if (isRoomScope && roomOverrides[key] !== undefined && roomOverrides[key] !== null) {
      return roomOverrides[key] as CollabPolicy[K];
    }
    return globalPolicy[key];
  }

  function isFieldOverridden<K extends keyof RoomPolicyOverrides>(key: K): boolean {
    return isRoomScope && roomOverrides[key] !== undefined && roomOverrides[key] !== null;
  }

  async function saveGlobalPatch(patch: Partial<CollabPolicy>) {
    const next: CollabPolicy = { ...globalPolicy, ...patch };
    setGlobalPolicy(next);
    setSavingPolicy(true);
    try {
      const saved = await api.setCollabPolicyDefaults(next);
      setGlobalPolicy(saved);
      onPolicySaved?.();
    } catch {
      // already toasted
    } finally {
      setSavingPolicy(false);
    }
  }

  async function saveRoomOverridePatch(patch: Partial<RoomPolicyOverrides>) {
    if (!room) return;
    const next: RoomPolicyOverrides = { ...roomOverrides, ...patch };
    // Strip explicit null/undefined entries so JSON stays sparse
    for (const k of Object.keys(next) as (keyof RoomPolicyOverrides)[]) {
      if (next[k] === null || next[k] === undefined) {
        delete next[k];
      }
    }
    setRoomOverrides(next);
    setSavingPolicy(true);
    try {
      await api.updateRoomPolicyOverrides(room.id, next);
      onPolicySaved?.();
    } catch {
      // already toasted
    } finally {
      setSavingPolicy(false);
    }
  }

  async function updatePolicyField<K extends keyof RoomPolicyOverrides>(
    key: K,
    val: CollabPolicy[K],
  ) {
    if (isRoomScope) {
      await saveRoomOverridePatch({ [key]: val } as Partial<RoomPolicyOverrides>);
    } else {
      await saveGlobalPatch({ [key]: val } as Partial<CollabPolicy>);
    }
  }

  async function resetFieldToGlobal<K extends keyof RoomPolicyOverrides>(key: K) {
    if (!isRoomScope) return;
    await saveRoomOverridePatch({ [key]: null } as Partial<RoomPolicyOverrides>);
  }

  async function addGlobalEngineFallback(engineKey: string, modelId: string) {
    const clean = modelId.trim();
    if (!clean) return;
    const cur = globalPolicy.engine_fallback_models[engineKey] ?? [];
    if (cur.includes(clean) || cur.length >= 3) return;
    const nextMap = {
      ...globalPolicy.engine_fallback_models,
      [engineKey]: [...cur, clean],
    };
    setEngineInput((prev) => ({ ...prev, [engineKey]: "" }));
    await saveGlobalPatch({ engine_fallback_models: nextMap });
  }

  async function removeGlobalEngineFallback(engineKey: string, modelId: string) {
    const cur = globalPolicy.engine_fallback_models[engineKey] ?? [];
    const nextList = cur.filter((x) => x !== modelId);
    const nextMap = { ...globalPolicy.engine_fallback_models };
    if (nextList.length === 0) {
      delete nextMap[engineKey];
    } else {
      nextMap[engineKey] = nextList;
    }
    await saveGlobalPatch({ engine_fallback_models: nextMap });
  }

  async function saveAgentFallbacks(agent: Agent, nextList: string[] | null) {
    if (!room) return;
    setSavingPolicy(true);
    try {
      await api.setAgentFallbackModels(room.id, agent.id, nextList);
      onPolicySaved?.();
    } catch {
      // already toasted
    } finally {
      setSavingPolicy(false);
    }
  }

  async function handleOpenLogDir() {
    setBusyAction("openDir");
    try {
      const dir = await api.openLogDir();
      logUiSuccess(tr("已打开日志目录", "Opened log directory"), { detail: dir, source: "UI" });
    } catch (e) {
      logUiError(tr("打开日志目录失败", "Failed to open log directory"), e, { source: "UI" });
    } finally {
      setBusyAction(null);
    }
  }

  async function handleExportDiagnostics() {
    setBusyAction("export");
    try {
      const path = await api.exportDiagnosticBundle();
      logUiSuccess(tr("已导出脱敏诊断包", "Diagnostic bundle exported"), {
        detail: path,
        source: "UI",
      });
    } catch (e) {
      logUiError(tr("导出诊断包失败", "Failed to export diagnostics"), e, { source: "UI" });
    } finally {
      setBusyAction(null);
    }
  }

  const navItems: {
    id: SettingsSection;
    label: string;
    Icon: typeof Globe;
  }[] = [
    { id: "general", label: tr("通用与外观", "General & Appearance"), Icon: Palette },
    { id: "collab", label: tr("协作与容错", "Collaboration & Resilience"), Icon: Wrench },
    { id: "shortcuts", label: tr("快捷键与关于", "Shortcuts & About"), Icon: Keyboard },
  ];

  const shortcuts: { keys: string; desc: string }[] = [
    { keys: "Ctrl + ,", desc: tr("打开 / 关闭设置", "Open / close Settings") },
    { keys: "Ctrl + `", desc: tr("打开 / 收起底部日志抽屉", "Toggle bottom Log Drawer") },
    { keys: "Enter", desc: tr("发送群聊消息", "Send message") },
    { keys: "Shift + Enter", desc: tr("输入框换行", "Insert newline in composer") },
    { keys: "Esc", desc: tr("关闭弹窗或取消引用", "Close modal or cancel quote") },
  ];

  function renderScopeBadge<K extends keyof RoomPolicyOverrides>(key: K) {
    if (!isRoomScope) return null;
    if (isFieldOverridden(key)) {
      return (
        <span className="inline-flex items-center gap-1.5">
          <span className="px-1.5 py-0.5 rounded bg-[var(--primary)]/15 text-[var(--primary)] text-[10px] font-medium">
            {tr("本聊天自定义", "Room Override")}
          </span>
          <button
            type="button"
            onClick={() => void resetFieldToGlobal(key)}
            className="text-[10px] text-[var(--muted)] hover:text-[var(--primary)] hover:underline"
          >
            {tr("恢复全局", "Reset")}
          </button>
        </span>
      );
    }
    return (
      <span className="px-1.5 py-0.5 rounded bg-[var(--bg)] border border-[var(--border)] text-[var(--muted)] text-[10px]">
        {tr("跟随全局", "Inherited")}
      </span>
    );
  }

  return (
    <div
      className="fixed inset-0 z-50 bg-black/50 flex items-center justify-center p-4"
      onClick={onClose}
    >
      <div
        className="w-full max-w-[740px] max-h-[85vh] rounded-2xl border border-[var(--border)] bg-[var(--card)] shadow-2xl flex flex-col overflow-hidden text-xs"
        onClick={(e) => e.stopPropagation()}
      >
        {/* Header */}
        <div className="px-4 py-3 border-b border-[var(--border)] flex items-center justify-between shrink-0">
          <div className="flex items-center gap-2">
            <Settings className="w-4 h-4 text-[var(--primary)]" />
            <span className="font-semibold text-sm text-[var(--fg)]">
              {tr("偏好设置", "Settings")}
            </span>
            {savingPolicy && (
              <span className="inline-flex items-center gap-1 text-[10px] text-[var(--muted)]">
                <RefreshCw className="w-3 h-3 animate-spin" />
                {tr("保存中...", "Saving...")}
              </span>
            )}
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label={tr("关闭设置", "Close settings")}
            className="p-1 rounded-md text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)] transition"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        {/* Body */}
        <div className="flex-1 min-h-0 flex">
          {/* Left Navigation */}
          <nav className="w-[180px] shrink-0 border-r border-[var(--border)] bg-[var(--sidebar)]/60 p-2 space-y-1">
            {navItems.map(({ id, label, Icon }) => {
              const active = section === id;
              return (
                <button
                  key={id}
                  type="button"
                  onClick={() => setSection(id)}
                  className={`w-full px-2.5 py-2 rounded-lg flex items-center gap-2 text-left transition ${
                    active
                      ? "bg-[var(--card)] border border-[var(--border)] text-[var(--primary)] font-semibold shadow-xs"
                      : "text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--card)]/50 border border-transparent"
                  }`}
                >
                  <Icon className="w-3.5 h-3.5 shrink-0" />
                  <span className="truncate">{label}</span>
                </button>
              );
            })}
          </nav>

          {/* Right Content */}
          <div className="flex-1 min-w-0 p-4 overflow-y-auto scroll-thin space-y-5">
            {section === "general" && (
              <>
                {/* Language Switcher */}
                <section className="space-y-2">
                  <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                    <Globe className="w-3.5 h-3.5 text-[var(--primary)]" />
                    <span>{tr("界面语言", "Interface Language")}</span>
                  </div>
                  <p className="text-[11px] text-[var(--muted)]">
                    {tr(
                      "即时切换全局界面语言，无需重启应用。",
                      "Switch interface language immediately without restarting.",
                    )}
                  </p>
                  <div className="grid grid-cols-2 gap-2 pt-0.5">
                    {(
                      [
                        { id: "zh" as Locale, title: "简体中文", sub: "Chinese (Simplified)" },
                        { id: "en" as Locale, title: "English", sub: "English (US)" },
                      ] as const
                    ).map((opt) => {
                      const active = locale === opt.id;
                      return (
                        <button
                          key={opt.id}
                          type="button"
                          onClick={() => setLocale(opt.id)}
                          className={`px-3 py-2.5 rounded-xl border text-left transition ${
                            active
                              ? "border-[var(--primary)] bg-[var(--primary)]/10 text-[var(--fg)]"
                              : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:border-[var(--fg)]/30 hover:text-[var(--fg)]"
                          }`}
                        >
                          <div className="flex items-center justify-between">
                            <span className="font-semibold text-[13px]">{opt.title}</span>
                            {active && (
                              <span className="px-1.5 py-0.5 rounded bg-[var(--primary)] text-white text-[10px] font-medium">
                                {tr("当前", "Active")}
                              </span>
                            )}
                          </div>
                          <div className="text-[11px] text-[var(--muted)] mt-0.5">{opt.sub}</div>
                        </button>
                      );
                    })}
                  </div>
                </section>

                {/* Theme Selector */}
                <section className="space-y-2 pt-1 border-t border-[var(--border)]/70">
                  <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                    <Palette className="w-3.5 h-3.5 text-[var(--primary)]" />
                    <span>{tr("外观主题", "Appearance Theme")}</span>
                  </div>
                  <div className="grid grid-cols-2 gap-2">
                    {THEME_CARDS.map((card) => {
                      const active = theme === card.id;
                      return (
                        <button
                          key={card.id}
                          type="button"
                          onClick={() => onSelectTheme(card.id)}
                          className={`p-2.5 rounded-xl border text-left transition flex items-start gap-2.5 ${
                            active
                              ? "border-[var(--primary)] bg-[var(--primary)]/10"
                              : "border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30"
                          }`}
                        >
                          <span
                            className="w-7 h-7 rounded-lg shrink-0 border flex items-center justify-center mt-0.5"
                            style={{ backgroundColor: card.bg, borderColor: card.border }}
                          >
                            <span
                              className="w-3 h-3 rounded-full"
                              style={{ backgroundColor: card.accent }}
                            />
                          </span>
                          <div className="min-w-0 flex-1">
                            <div className="flex items-center justify-between gap-1">
                              <span className="font-semibold text-[var(--fg)]">
                                {locale === "en" ? card.en : card.zh}
                              </span>
                              {active && (
                                <span className="text-[10px] text-[var(--primary)] font-semibold">
                                  {tr("已选", "On")}
                                </span>
                              )}
                            </div>
                            <div className="text-[11px] text-[var(--muted)] leading-snug mt-0.5">
                              {locale === "en" ? card.descEn : card.descZh}
                            </div>
                          </div>
                        </button>
                      );
                    })}
                  </div>
                </section>
              </>
            )}

            {section === "collab" && (
              <>
                {/* Two-tier Scope Switcher: Global Default vs Current Room Override */}
                <div className="flex items-center justify-between gap-2 pb-2 border-b border-[var(--border)]/80">
                  <div className="inline-flex items-center rounded-lg border border-[var(--border)] bg-[var(--bg)] p-0.5">
                    <button
                      type="button"
                      onClick={() => setScope("global")}
                      className={`px-3 py-1 rounded-md text-[11px] font-medium transition ${
                        !isRoomScope
                          ? "bg-[var(--card)] text-[var(--primary)] shadow-xs border border-[var(--border)]"
                          : "text-[var(--muted)] hover:text-[var(--fg)]"
                      }`}
                    >
                      {tr("全局默认", "Global Defaults")}
                    </button>
                    <button
                      type="button"
                      disabled={!room}
                      onClick={() => room && setScope("room")}
                      className={`px-3 py-1 rounded-md text-[11px] font-medium transition disabled:opacity-40 ${
                        isRoomScope
                          ? "bg-[var(--card)] text-[var(--primary)] shadow-xs border border-[var(--border)]"
                          : "text-[var(--muted)] hover:text-[var(--fg)]"
                      }`}
                    >
                      {room
                        ? tr(`当前聊天 · ${room.name}`, `This Chat · ${room.name}`)
                        : tr("当前聊天（未选中）", "This Chat (None)")}
                    </button>
                  </div>
                  {isRoomScope && Object.keys(roomOverrides).length > 0 && (
                    <button
                      type="button"
                      onClick={() => void saveRoomOverridePatch({
                        on_model_switch_resume: null,
                        fallback_persistence: null,
                        transient_retry_count: null,
                        max_auto_hops: null,
                        auto_review_enabled: null,
                        auto_review_rounds: null,
                        auto_review_allow_refresh: null,
                        timeout_action: null,
                        idle_timeout_secs: null,
                        tool_idle_timeout_secs: null,
                        auto_summary_enabled: null,
                        auto_summary_interval: null,
                        auto_summary_agent_handle: null,
                      })}
                      className="inline-flex items-center gap-1 text-[11px] text-[var(--muted)] hover:text-[var(--primary)]"
                    >
                      <RotateCcw className="w-3 h-3" />
                      <span>{tr("本聊天全部恢复默认", "Reset all overrides")}</span>
                    </button>
                  )}
                </div>

                {/* 1. Post-model-switch Resume Trigger */}
                <section className="space-y-2">
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                      <ArrowRightLeft className="w-3.5 h-3.5 text-[var(--primary)]" />
                      <span>{tr("手动换模后，挂起失败任务的触发方式", "Resume Policy After Switching Model")}</span>
                    </div>
                    {renderScopeBadge("on_model_switch_resume")}
                  </div>
                  <div className="grid grid-cols-1 gap-1.5">
                    {(
                      [
                        {
                          id: "error_card_only" as OnModelSwitchResume,
                          title: tr("仅从报错卡点换模时自动续跑（推荐）", "Auto-resume only when switched from an error card (Recommended)"),
                          sub: tr("救急换模一步到位；从左侧栏日常换模则仅切模型不误触发", "Seamless rescue from error cards; normal sidebar switches won't fire unexpectedly"),
                        },
                        {
                          id: "always_auto" as OnModelSwitchResume,
                          title: tr("换模后始终自动续跑", "Always auto-resume on model switch"),
                          sub: tr("只要该成员存在挂起失败轮次，任何入口换模后立刻续跑", "Any model switch immediately retries the agent's parked turn"),
                        },
                        {
                          id: "manual_only" as OnModelSwitchResume,
                          title: tr("仅切换模型，始终手动点「重试本轮」", "Switch model only (always manual retry)"),
                          sub: tr("切完模型后等待你手动确认并点击重试按钮", "Never auto-runs; you always click Retry manually"),
                        },
                      ] as const
                    ).map((opt) => {
                      const active = effectiveVal("on_model_switch_resume") === opt.id;
                      return (
                        <button
                          key={opt.id}
                          type="button"
                          onClick={() => void updatePolicyField("on_model_switch_resume", opt.id)}
                          className={`px-3 py-2 rounded-xl border text-left transition ${
                            active
                              ? "border-[var(--primary)] bg-[var(--primary)]/10 text-[var(--fg)]"
                              : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                          }`}
                        >
                          <div className="font-medium text-[12px] text-[var(--fg)]">{opt.title}</div>
                          <div className="text-[10.5px] text-[var(--muted)] mt-0.5">{opt.sub}</div>
                        </button>
                      );
                    })}
                  </div>
                </section>

                {/* 2. Fallback Model Pool (Global per-engine OR Room per-member) */}
                <section className="space-y-2.5 pt-2 border-t border-[var(--border)]/70">
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                      <Layers className="w-3.5 h-3.5 text-[var(--primary)]" />
                      <span>
                        {isRoomScope
                          ? tr("本聊天成员备用模型池（最多 3 级）", "Per-Member Fallback Models in This Chat (up to 3)")
                          : tr("全局引擎默认备用模型池（最多 3 级）", "Global Engine Default Fallback Models (up to 3)")}
                      </span>
                    </div>
                  </div>
                  <p className="text-[11px] text-[var(--muted)] leading-relaxed">
                    {isRoomScope
                      ? tr(
                          "默认继承全局引擎备胎；你也可以为本房间的单个成员自定义备胎顺序，或设为「本聊天禁用」强制只用主模型。",
                          "Inherits global engine defaults unless customized per member or explicitly disabled for this chat.",
                        )
                      : tr(
                          "遇到 429 限流退避仍失败或模型失效（404/402）时，按顺序自动切到备用模型续跑，不中断讨论与复检。",
                          "Automatically fails over in order when retries exhaust on 429 or a primary model is invalid (404/402).",
                        )}
                  </p>

                  {!isRoomScope ? (
                    <div className="rounded-xl border border-[var(--border)] bg-[var(--bg)] p-2.5 space-y-2.5">
                      <div className="flex flex-wrap gap-1.5">
                        {GLOBAL_ENGINES.map((eng) => {
                          const active = selectedGlobalEngine === eng.key;
                          const count = (globalPolicy.engine_fallback_models[eng.key] ?? []).length;
                          return (
                            <button
                              key={eng.key}
                              type="button"
                              onClick={() => setSelectedGlobalEngine(eng.key)}
                              className={`px-2 py-1 rounded-lg border text-[11px] transition flex items-center gap-1 ${
                                active
                                  ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                                  : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)]"
                              }`}
                            >
                              <span>{eng.label}</span>
                              {count > 0 && (
                                <span className="px-1 rounded bg-[var(--primary)]/15 text-[var(--primary)] text-[10px]">
                                  {count}
                                </span>
                              )}
                            </button>
                          );
                        })}
                      </div>

                      {(() => {
                        const list = globalPolicy.engine_fallback_models[selectedGlobalEngine] ?? [];
                        const sugg = (engineSuggestions[selectedGlobalEngine] ?? []).filter(
                          (s) => !list.includes(s),
                        );
                        const draft = engineInput[selectedGlobalEngine] ?? "";
                        return (
                          <div className="space-y-2">
                            <div className="flex flex-wrap items-center gap-1.5 min-h-[24px]">
                              {list.length === 0 ? (
                                <span className="text-[11px] text-[var(--muted)]">
                                  {tr("暂未配置默认备用模型（失败后将直接弹出急救卡）", "No default fallbacks set (shows rescue card on failure)")}
                                </span>
                              ) : (
                                list.map((m, idx) => (
                                  <span
                                    key={m}
                                    className="inline-flex items-center gap-1 px-2 py-0.5 rounded-md border border-[var(--primary)]/35 bg-[var(--card)] font-mono text-[11px] text-[var(--fg)]"
                                  >
                                    <span className="text-[10px] text-[var(--primary)] font-sans">#{idx + 1}</span>
                                    <span>{m}</span>
                                    <button
                                      type="button"
                                      onClick={() => void removeGlobalEngineFallback(selectedGlobalEngine, m)}
                                      className="text-[var(--muted)] hover:text-[#ef4444]"
                                    >
                                      <X className="w-3 h-3" />
                                    </button>
                                  </span>
                                ))
                              )}
                            </div>

                            {list.length < 3 && (
                              <div className="flex items-center gap-1.5">
                                <input
                                  value={draft}
                                  list={`global-fb-${selectedGlobalEngine}`}
                                  onChange={(e) =>
                                    setEngineInput((prev) => ({
                                      ...prev,
                                      [selectedGlobalEngine]: e.target.value,
                                    }))
                                  }
                                  onKeyDown={(e) => {
                                    if (e.key === "Enter" && draft.trim()) {
                                      e.preventDefault();
                                      void addGlobalEngineFallback(selectedGlobalEngine, draft);
                                    }
                                  }}
                                  placeholder={tr("选择或输入备用模型 ID...", "Pick or type fallback model ID...")}
                                  className="flex-1 px-2.5 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--card)] text-[11px] font-mono focus:outline-none focus:border-[var(--primary)]"
                                />
                                <datalist id={`global-fb-${selectedGlobalEngine}`}>
                                  {sugg.map((s) => (
                                    <option key={s} value={s} />
                                  ))}
                                </datalist>
                                <button
                                  type="button"
                                  disabled={!draft.trim()}
                                  onClick={() => void addGlobalEngineFallback(selectedGlobalEngine, draft)}
                                  className="inline-flex items-center gap-1 px-2.5 py-1.5 rounded-lg bg-[var(--primary)] text-white text-[11px] font-medium disabled:opacity-40"
                                >
                                  <Plus className="w-3 h-3" />
                                  <span>{tr("添加", "Add")}</span>
                                </button>
                              </div>
                            )}
                          </div>
                        );
                      })()}
                    </div>
                  ) : (
                    <div className="space-y-2">
                      {configurableAgents.length === 0 ? (
                        <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--bg)] text-[11px] text-[var(--muted)]">
                          {tr("当前房间暂无可配置备用模型的 CLI / ACP / API 成员。", "No CLI/ACP/API members in this chat.")}
                        </div>
                      ) : (
                        configurableAgents.map((agent) => {
                          const engKey = canonicalEngineKey(agent);
                          const inherited = globalPolicy.engine_fallback_models[engKey] ?? [];
                          const custom = agent.fallback_models ?? null; // null = inherited, [] = disabled, [...] = custom
                          const effectiveList = custom !== null ? custom : inherited;
                          const draft = agentInput[agent.id] ?? "";
                          const probed = (agentModelsInfo[agent.id]?.models ?? [])
                            .map((m) => m.id)
                            .filter((id) => id !== agent.model && !effectiveList.includes(id));

                          return (
                            <div
                              key={agent.id}
                              className="p-2.5 rounded-xl border border-[var(--border)] bg-[var(--bg)] space-y-2"
                            >
                              <div className="flex items-center justify-between gap-2">
                                <div className="flex items-center gap-1.5 min-w-0">
                                  <span className="font-semibold text-[var(--fg)]">@{agent.handle}</span>
                                  <span className="text-[10px] font-mono text-[var(--muted)] truncate">
                                    {tr("主模型", "Primary")}: {agent.model || tr("引擎默认", "Default")}
                                  </span>
                                </div>
                                <div className="flex items-center gap-1.5 shrink-0">
                                  {custom === null ? (
                                    <span className="px-1.5 py-0.5 rounded bg-[var(--card)] border border-[var(--border)] text-[10px] text-[var(--muted)]">
                                      {tr("跟随全局", "Inherited")}
                                    </span>
                                  ) : custom.length === 0 ? (
                                    <span className="px-1.5 py-0.5 rounded bg-[#ef4444]/12 text-[#ef4444] text-[10px] font-medium">
                                      {tr("本聊天已禁用", "Disabled")}
                                    </span>
                                  ) : (
                                    <span className="px-1.5 py-0.5 rounded bg-[var(--primary)]/15 text-[var(--primary)] text-[10px] font-medium">
                                      {tr("本聊天自定义", "Custom")}
                                    </span>
                                  )}
                                  {custom !== null && (
                                    <button
                                      type="button"
                                      onClick={() => void saveAgentFallbacks(agent, null)}
                                      className="text-[10px] text-[var(--muted)] hover:text-[var(--primary)] hover:underline"
                                    >
                                      {tr("恢复全局", "Inherit")}
                                    </button>
                                  )}
                                  {!(custom !== null && custom.length === 0) && (
                                    <button
                                      type="button"
                                      onClick={() => void saveAgentFallbacks(agent, [])}
                                      className="text-[10px] text-[var(--muted)] hover:text-[#ef4444] hover:underline"
                                    >
                                      {tr("本聊天禁用", "Disable")}
                                    </button>
                                  )}
                                </div>
                              </div>

                              <div className="flex flex-wrap items-center gap-1.5 min-h-[22px]">
                                {effectiveList.length === 0 ? (
                                  <span className="text-[10.5px] text-[var(--muted)]">
                                    {custom !== null
                                      ? tr("已显式禁用自动切模，失败后仅弹急救卡", "Auto-fallback disabled for this member")
                                      : tr("全局暂未配置该引擎备用模型", "No global fallback set for this engine")}
                                  </span>
                                ) : (
                                  effectiveList.map((m, idx) => (
                                    <span
                                      key={m}
                                      className="inline-flex items-center gap-1 px-2 py-0.5 rounded-md border border-[var(--border)] bg-[var(--card)] font-mono text-[11px] text-[var(--fg)]"
                                    >
                                      <span className="text-[10px] text-[var(--primary)] font-sans">#{idx + 1}</span>
                                      <span>{m}</span>
                                      <button
                                        type="button"
                                        onClick={() =>
                                          void saveAgentFallbacks(
                                            agent,
                                            effectiveList.filter((x) => x !== m),
                                          )
                                        }
                                        className="text-[var(--muted)] hover:text-[#ef4444]"
                                      >
                                        <X className="w-3 h-3" />
                                      </button>
                                    </span>
                                  ))
                                )}
                              </div>

                              {effectiveList.length < 3 && (
                                <div className="flex items-center gap-1.5">
                                  <input
                                    value={draft}
                                    list={`agent-fb-${agent.id}`}
                                    onChange={(e) =>
                                      setAgentInput((prev) => ({
                                        ...prev,
                                        [agent.id]: e.target.value,
                                      }))
                                    }
                                    onKeyDown={(e) => {
                                      if (e.key === "Enter" && draft.trim()) {
                                        e.preventDefault();
                                        const clean = draft.trim();
                                        setAgentInput((prev) => ({ ...prev, [agent.id]: "" }));
                                        void saveAgentFallbacks(agent, [...effectiveList, clean]);
                                      }
                                    }}
                                    placeholder={tr("选择探测到的模型或输入 ID 添加备胎...", "Pick probed model or type ID...")}
                                    className="flex-1 px-2 py-1 rounded-lg border border-[var(--border)] bg-[var(--card)] text-[11px] font-mono focus:outline-none focus:border-[var(--primary)]"
                                  />
                                  <datalist id={`agent-fb-${agent.id}`}>
                                    {probed.map((id) => (
                                      <option key={id} value={id} />
                                    ))}
                                  </datalist>
                                  <button
                                    type="button"
                                    disabled={!draft.trim()}
                                    onClick={() => {
                                      const clean = draft.trim();
                                      if (!clean) return;
                                      setAgentInput((prev) => ({ ...prev, [agent.id]: "" }));
                                      void saveAgentFallbacks(agent, [...effectiveList, clean]);
                                    }}
                                    className="inline-flex items-center gap-1 px-2 py-1 rounded-lg bg-[var(--primary)] text-white text-[11px] font-medium disabled:opacity-40"
                                  >
                                    <Plus className="w-3 h-3" />
                                    <span>{tr("添加", "Add")}</span>
                                  </button>
                                </div>
                              )}
                            </div>
                          );
                        })
                      )}
                    </div>
                  )}

                  {/* 3. Fallback Persistence */}
                  <div className="pt-1 space-y-1.5">
                    <div className="flex items-center justify-between gap-2 text-[11px]">
                      <span className="font-medium text-[var(--fg)]">
                        {tr("备用模型接管后的生效范围", "Fallback Takeover Scope")}
                      </span>
                      {renderScopeBadge("fallback_persistence")}
                    </div>
                    <div className="grid grid-cols-2 gap-2">
                      {(
                        [
                          {
                            id: "turn_only" as FallbackPersistence,
                            label: tr("仅本轮临时兜底（推荐）", "This turn only (Recommended)"),
                            hint: tr("下轮回主模型；主模型确诊失效时气泡内提示一键转正", "Returns to primary next turn; prompts to promote if primary is invalid"),
                          },
                          {
                            id: "update_primary" as FallbackPersistence,
                            label: tr("自动切为当前主模型", "Update primary model"),
                            hint: tr("切过去后后续轮次直接沿用该模型", "Persists the fallback model as the new primary"),
                          },
                        ] as const
                      ).map((opt) => {
                        const active = effectiveVal("fallback_persistence") === opt.id;
                        return (
                          <button
                            key={opt.id}
                            type="button"
                            onClick={() => void updatePolicyField("fallback_persistence", opt.id)}
                            className={`p-2 rounded-xl border text-left transition ${
                              active
                                ? "border-[var(--primary)] bg-[var(--primary)]/10"
                                : "border-[var(--border)] bg-[var(--bg)] hover:border-[var(--fg)]/30"
                            }`}
                          >
                            <div className="font-medium text-[11.5px] text-[var(--fg)]">{opt.label}</div>
                            <div className="text-[10px] text-[var(--muted)] mt-0.5 leading-snug">{opt.hint}</div>
                          </button>
                        );
                      })}
                    </div>
                  </div>
                </section>

                {/* 4. Transient Retry Count */}
                <section className="space-y-2 pt-2 border-t border-[var(--border)]/70">
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-semibold text-[var(--fg)]">
                      {tr("瞬时异常（429 / 503）自动退避重试", "Auto Backoff Retries (429 / 503)")}
                    </span>
                    {renderScopeBadge("transient_retry_count")}
                  </div>
                  <p className="text-[11px] text-[var(--muted)]">
                    {tr(
                      "优先遵循服务端 retry_after（否则 3s → 10s 退避）；遇到模型失效（404/402）会跳过无效重试直接切备用模型。",
                      "Honors server retry_after (or 3s → 10s backoff). Permanent model errors skip retries and jump straight to fallbacks.",
                    )}
                  </p>
                  <div className="flex items-center gap-2">
                    {[0, 1, 2, 3].map((n) => {
                      const active = effectiveVal("transient_retry_count") === n;
                      return (
                        <button
                          key={n}
                          type="button"
                          onClick={() => void updatePolicyField("transient_retry_count", n)}
                          className={`px-3 py-1.5 rounded-lg border font-medium transition ${
                            active
                              ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)]"
                              : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                          }`}
                        >
                          {n === 0
                            ? tr("不重试", "Off")
                            : tr(`${n} 次${n === 2 ? "（推荐）" : ""}`, `${n}x${n === 2 ? " (Rec)" : ""}`)}
                        </button>
                      );
                    })}
                  </div>
                </section>

                {/* 5. Auto-Debate Hops (Two-tier: Global Default + Per-Room Override) */}
                {(() => {
                  const curHops = effectiveVal("max_auto_hops");
                  return (
                    <section className="space-y-2.5 pt-2 border-t border-[var(--border)]/70">
                      <div className="flex items-center justify-between gap-2">
                        <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                          <ArrowRightLeft className="w-3.5 h-3.5 text-[var(--primary)]" />
                          <span>{tr("自动轮数（自动互辩上限）", "Auto Hops (Debate Limit)")}</span>
                        </div>
                        {renderScopeBadge("max_auto_hops")}
                      </div>
                      <p className="text-[11px] text-[var(--muted)] leading-relaxed">
                        {isRoomScope
                          ? tr(
                              "覆盖本房间的自动互辩轮数；未覆盖时自动继承全局默认。设为 0 表示每次自动转交都需人工确认。",
                              "Overrides auto-debate hop limit for this chat; inherits Global Default when unset. Set to 0 for manual approval on every handoff.",
                            )
                          : tr(
                              "所有未单独覆盖的房间默认生效（默认不限：自由互辩直至达成共识；0 = 每轮人工确认）。",
                              "Applies to all chats without a room override (default Unlimited; 0 = manual approval each turn).",
                            )}
                      </p>
                      <div className="flex flex-wrap items-center gap-2">
                        {[
                          { value: -1, label: tr("不限（默认）", "Unlimited (Default)") },
                          { value: 0, label: tr("0（人工确认）", "0 (Manual)") },
                          { value: 4, label: tr("4 轮", "4") },
                          { value: 6, label: tr("6 轮", "6") },
                          { value: 10, label: tr("10 轮", "10") },
                        ].map((opt) => (
                          <button
                            key={opt.value}
                            type="button"
                            onClick={() => void updatePolicyField("max_auto_hops", opt.value)}
                            className={`px-2.5 py-1 rounded-lg border text-[11px] transition ${
                              curHops === opt.value
                                ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                                : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                            }`}
                          >
                            {opt.label}
                          </button>
                        ))}
                        <div className="inline-flex items-center rounded-lg border border-[var(--border)] bg-[var(--bg)] overflow-hidden text-[11px]">
                          <button
                            type="button"
                            onClick={() =>
                              void updatePolicyField(
                                "max_auto_hops",
                                curHops < 0 ? 6 : Math.max(0, curHops - 1),
                              )
                            }
                            className="px-2 py-1 hover:bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            −
                          </button>
                          <span className="px-2 py-1 font-semibold tabular-nums border-x border-[var(--border)] min-w-[36px] text-center">
                            {curHops < 0 ? tr("不限", "∞") : curHops}
                          </span>
                          <button
                            type="button"
                            onClick={() =>
                              void updatePolicyField(
                                "max_auto_hops",
                                curHops < 0 ? -1 : curHops >= 20 ? -1 : curHops + 1,
                              )
                            }
                            className="px-2 py-1 hover:bg-[var(--card)] text-[var(--muted)] hover:text-[var(--fg)]"
                          >
                            +
                          </button>
                        </div>
                      </div>
                    </section>
                  );
                })()}

                <section className="space-y-2.5 pt-2 border-t border-[var(--border)]/70">
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                      <Sparkles className="w-3.5 h-3.5 text-[var(--primary)]" />
                      <span>{tr("改后自动复检（融入圆桌模式 · 自主优先保底）", "Post-Edit Auto-Review (Roundtable Safety Net)")}</span>
                    </div>
                    {renderScopeBadge("auto_review_enabled")}
                  </div>
                  <p className="text-[11px] text-[var(--muted)] leading-relaxed">
                    {tr(
                      "成员改完代码若已主动 @ 同伴复检或同步，引擎完全退让；仅当改动文件却未 @ 任何人时，由引擎保底拉起独立复检。",
                      "Backs off completely if the worker already @mentioned a peer; only steps in as a safety net when files changed without any peer mention.",
                    )}
                  </p>
                  {isRoomScope && !room?.repo_path && (
                    <div className="px-2.5 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] text-[10.5px] text-[var(--muted)]">
                      {tr("当前为纯讨论工作区（未绑定 Git 仓库），不会触发代码改后复检。", "No Git repository bound in this chat; code auto-review will stay inactive.")}
                    </div>
                  )}
                  <div className="flex flex-wrap items-center gap-2">
                    <button
                      type="button"
                      onClick={() => void updatePolicyField("auto_review_enabled", true)}
                      className={`px-3 py-1.5 rounded-lg border font-medium transition ${
                        effectiveVal("auto_review_enabled")
                          ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)]"
                          : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)]"
                      }`}
                    >
                      {tr("开启保底复检", "Enabled")}
                    </button>
                    <button
                      type="button"
                      onClick={() => void updatePolicyField("auto_review_enabled", false)}
                      className={`px-3 py-1.5 rounded-lg border font-medium transition ${
                        !effectiveVal("auto_review_enabled")
                          ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)]"
                          : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)]"
                      }`}
                    >
                      {tr("关闭", "Off")}
                    </button>
                  </div>

                  {effectiveVal("auto_review_enabled") && (
                    <div className="p-2.5 rounded-xl border border-[var(--border)] bg-[var(--bg)] space-y-2.5">
                      <div className="flex items-center justify-between gap-2">
                        <span className="text-[11px] font-medium text-[var(--fg)]">
                          {tr("单周期改-审上限", "Review rounds per cycle")}
                        </span>
                        <div className="flex items-center gap-1.5">
                          {renderScopeBadge("auto_review_rounds")}
                          {[2, 3, 5].map((r) => (
                            <button
                              key={r}
                              type="button"
                              onClick={() => void updatePolicyField("auto_review_rounds", r)}
                              className={`px-2 py-0.5 rounded border text-[11px] transition ${
                                effectiveVal("auto_review_rounds") === r
                                  ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                                  : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)]"
                              }`}
                            >
                              {tr(`${r} 轮`, `${r}`)}
                            </button>
                          ))}
                        </div>
                      </div>

                      <label className="flex items-center justify-between gap-2 cursor-pointer">
                        <span className="text-[11px] text-[var(--fg)]">
                          {tr(
                            "允许复检者在有实质推进时动态刷新预算（硬上限 12 轮）",
                            "Allow reviewer to refresh cycle budget on real progress (hard cap 12)",
                          )}
                        </span>
                        <input
                          type="checkbox"
                          checked={effectiveVal("auto_review_allow_refresh")}
                          onChange={(e) =>
                            void updatePolicyField("auto_review_allow_refresh", e.target.checked)
                          }
                          className="accent-[var(--primary)]"
                        />
                      </label>
                    </div>
                  )}
                </section>

                {/* 5B. AI Auto Rolling Context Summary (R-32) */}
                <section className="space-y-2 pt-2 border-t border-[var(--border)]/70">
                  <div className="flex items-center justify-between gap-2">
                    <span className="font-semibold text-[var(--fg)]">
                      {tr("后台 AI 自动归纳背景纪要", "Background AI Context Summarization")}
                    </span>
                    {renderScopeBadge("auto_summary_enabled")}
                  </div>
                  <p className="text-[11px] text-[var(--muted)] leading-relaxed">
                    {tr(
                      `每累积 ${effectiveVal("auto_summary_interval")} 条实质对话自动按左侧成员顺位（首位可用成员优先）在后台无感提炼结构化背景纪要，替代死板截断；绝不覆写已钉选的房间铁律。`,
                      `Every ${effectiveVal("auto_summary_interval")} substantive turns, uses the top sidebar runnable agent in read-only bypass mode to synthesize rolling context without overwriting pinned iron rules.`,
                    )}
                  </p>
                  <label className="inline-flex items-center gap-2 cursor-pointer text-[11px] text-[var(--fg)]">
                    <input
                      type="checkbox"
                      checked={effectiveVal("auto_summary_enabled")}
                      onChange={(e) =>
                        void updatePolicyField("auto_summary_enabled", e.target.checked)
                      }
                      className="accent-[var(--primary)]"
                    />
                    <span>
                      {tr("启用里程碑后台 AI 自动归纳", "Enable milestone background AI summaries")}
                    </span>
                  </label>
                  {effectiveVal("auto_summary_enabled") && (
                    <div className="flex items-center justify-between gap-2 pt-1">
                      <span className="text-[11px] text-[var(--muted)] flex items-center gap-1.5">
                        {tr("触发间隔（条实质回复）", "Trigger interval (substantive turns)")}
                        {renderScopeBadge("auto_summary_interval")}
                      </span>
                      <input
                        type="number"
                        min={2}
                        max={100}
                        step={1}
                        value={effectiveVal("auto_summary_interval")}
                        onChange={(e) => {
                          const raw = Number.parseInt(e.target.value, 10);
                          if (!Number.isNaN(raw)) {
                            const clamped = Math.min(100, Math.max(2, raw));
                            void updatePolicyField("auto_summary_interval", clamped);
                          }
                        }}
                        className="w-20 px-2 py-1 rounded-lg border border-[var(--border)] bg-[var(--bg)] text-[11px] text-[var(--fg)] text-right focus:outline-none focus:border-[var(--primary)]"
                      />
                    </div>
                  )}
                  {effectiveVal("auto_summary_enabled") && isRoomScope && configurableAgents.length > 0 && (
                    <div className="flex items-center justify-between gap-2 pt-1">
                      <span className="text-[11px] text-[var(--muted)]">
                        {tr("后台归纳执行成员", "Background summarizer")}
                      </span>
                      <select
                        value={effectiveVal("auto_summary_agent_handle") ?? ""}
                        onChange={(e) =>
                          void updatePolicyField(
                            "auto_summary_agent_handle",
                            e.target.value ? e.target.value : null,
                          )
                        }
                        className="px-2 py-1 rounded-lg border border-[var(--border)] bg-[var(--bg)] text-[11px] text-[var(--fg)] focus:outline-none focus:border-[var(--primary)]"
                      >
                        <option value="">
                          {tr("跟随左侧首位可用成员（默认）", "Follow top sidebar member (Default)")}
                        </option>
                        {configurableAgents.map((a) => (
                          <option key={a.id} value={a.handle}>
                            @{a.handle}
                            {a.model ? ` (${a.model})` : ""}
                          </option>
                        ))}
                      </select>
                    </div>
                  )}
                </section>

                {/* 6. Tool-Aware Timeouts & Verify Auto-Fix */}
                <section className="space-y-2.5 pt-2 border-t border-[var(--border)]/70">
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                      <ShieldCheck className="w-3.5 h-3.5 text-[var(--primary)]" />
                      <span>{tr("长任务超时策略与变更验证上限", "Long-Task Timeout Policy & Verify Cap")}</span>
                    </div>
                    {renderScopeBadge("timeout_action")}
                  </div>
                  <div className="grid grid-cols-1 gap-1.5">
                    {(
                      [
                        {
                          id: "soft_warn" as TimeoutAction,
                          title: tr("仅软提醒，不自动强杀（推荐长任务）", "Soft warning only, never kill (Recommended)"),
                          sub: tr("进程存活期间只提示已静默时长并保留「中止」按钮，绝不打断克隆/安装/编译等后台任务", "Alerts when silent with a manual Stop button; never kills healthy long-running jobs"),
                        },
                        {
                          id: "first_token_only" as TimeoutAction,
                          title: tr("仅首响应未动时熔断，开始干活后仅软提醒", "Hard-abort only before first tool step"),
                          sub: tr("模型连第一步都没响应时自动熔断重试；一旦调用工具干活就不再强杀", "Aborts initial silent LLM hangs; once tools execute, switches to soft warning only"),
                        },
                        {
                          id: "hard_abort" as TimeoutAction,
                          title: tr("严格硬超时熔断（无人值守模式）", "Strict hard abort (unattended mode)"),
                          sub: tr("达到静默或总预算上限时自动中止进程并弹出急救卡", "Automatically terminates when silence or wall-clock cap is exceeded"),
                        },
                      ] as const
                    ).map((opt) => {
                      const active = (effectiveVal("timeout_action") ?? "soft_warn") === opt.id;
                      return (
                        <button
                          key={opt.id}
                          type="button"
                          onClick={() => void updatePolicyField("timeout_action", opt.id)}
                          className={`px-3 py-2 rounded-xl border text-left transition ${
                            active
                              ? "border-[var(--primary)] bg-[var(--primary)]/10 text-[var(--fg)]"
                              : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                          }`}
                        >
                          <div className="font-medium text-[11.5px] text-[var(--fg)]">{opt.title}</div>
                          <div className="text-[10.5px] text-[var(--muted)] mt-0.5">{opt.sub}</div>
                        </button>
                      );
                    })}
                  </div>
                  <div className="grid grid-cols-2 gap-2.5">
                    <div className="p-2.5 rounded-xl border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                      <div className="flex items-center justify-between gap-1 text-[11px] font-medium text-[var(--fg)]">
                        <span>{tr("工具/后台任务静默阈值", "Tool / task silence threshold")}</span>
                        {renderScopeBadge("tool_idle_timeout_secs")}
                      </div>
                      <div className="flex flex-wrap gap-1">
                        {[
                          { secs: 0, label: tr("不限", "None") },
                          { secs: 600, label: tr("10 分钟", "10m") },
                          { secs: 900, label: tr("15 分钟", "15m") },
                          { secs: 1800, label: tr("30 分钟", "30m") },
                          { secs: 3600, label: tr("60 分钟", "60m") },
                        ].map((opt) => (
                          <button
                            key={opt.secs}
                            type="button"
                            onClick={() => void updatePolicyField("tool_idle_timeout_secs", opt.secs)}
                            className={`px-2 py-1 rounded border text-[11px] transition ${
                              effectiveVal("tool_idle_timeout_secs") === opt.secs
                                ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                                : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)]"
                            }`}
                          >
                            {opt.label}
                          </button>
                        ))}
                      </div>
                    </div>

                    <div className="p-2.5 rounded-xl border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                      <div className="flex items-center justify-between gap-1 text-[11px] font-medium text-[var(--fg)]">
                        <span>{tr("纯思考无输出阈值", "Thinking silence threshold")}</span>
                        {renderScopeBadge("idle_timeout_secs")}
                      </div>
                      <div className="flex flex-wrap gap-1">
                        {[
                          { secs: 0, label: tr("不限", "None") },
                          { secs: 180, label: tr("3 分钟", "3m") },
                          { secs: 300, label: tr("5 分钟", "5m") },
                          { secs: 600, label: tr("10 分钟", "10m") },
                        ].map((opt) => (
                          <button
                            key={opt.secs}
                            type="button"
                            onClick={() => void updatePolicyField("idle_timeout_secs", opt.secs)}
                            className={`px-2 py-1 rounded border text-[11px] transition ${
                              effectiveVal("idle_timeout_secs") === opt.secs
                                ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)] font-medium"
                                : "border-[var(--border)] bg-[var(--card)] text-[var(--muted)]"
                            }`}
                          >
                            {opt.label}
                          </button>
                        ))}
                      </div>
                    </div>
                  </div>

                  {/* Existing Verify Auto-Fix cap */}
                  <div className="flex items-center justify-between gap-2 pt-1">
                    <span className="text-[11px] text-[var(--muted)]">
                      {tr("右栏变更验证 Auto-Fix 最大回抛轮数", "Diff Review Auto-Fix max rounds")}
                    </span>
                    <div className="flex items-center gap-1.5">
                      {([1, 2, 3] as const).map((n) => (
                        <button
                          key={n}
                          type="button"
                          onClick={() => setAutoFixMaxRounds(n)}
                          className={`px-2.5 py-1 rounded-lg border text-[11px] font-medium transition ${
                            settings.autoFixMaxRounds === n
                              ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)]"
                              : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                          }`}
                        >
                          {tr(`${n} 轮`, `${n}`)}
                        </button>
                      ))}
                    </div>
                  </div>
                </section>

                {/* Diagnostics */}
                <section className="space-y-2 pt-2 border-t border-[var(--border)]/70">
                  <div className="font-semibold text-[var(--fg)]">
                    {tr("日志与排障工具", "Logs & Diagnostics")}
                  </div>
                  <div className="flex flex-wrap gap-2">
                    <button
                      type="button"
                      disabled={busyAction !== null}
                      onClick={handleOpenLogDir}
                      className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[var(--fg)] font-medium transition disabled:opacity-50"
                    >
                      <FolderOpen className="w-3.5 h-3.5 text-[var(--primary)]" />
                      <span>{tr("打开日志目录", "Open Log Folder")}</span>
                    </button>
                    <button
                      type="button"
                      disabled={busyAction !== null}
                      onClick={handleExportDiagnostics}
                      className="inline-flex items-center gap-1.5 px-3 py-1.5 rounded-lg border border-[var(--border)] bg-[var(--bg)] hover:border-[var(--primary)] text-[var(--fg)] font-medium transition disabled:opacity-50"
                    >
                      <Download className="w-3.5 h-3.5 text-[var(--primary)]" />
                      <span>
                        {busyAction === "export"
                          ? tr("导出中...", "Exporting...")
                          : tr("导出脱敏诊断包", "Export Diagnostic Bundle")}
                      </span>
                    </button>
                  </div>
                </section>
              </>
            )}

            {section === "shortcuts" && (
              <>
                <section className="space-y-2">
                  <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                    <Keyboard className="w-3.5 h-3.5 text-[var(--primary)]" />
                    <span>{tr("快捷键速查", "Keyboard Shortcuts")}</span>
                  </div>
                  <div className="rounded-xl border border-[var(--border)] bg-[var(--bg)] divide-y divide-[var(--border)]/60">
                    {shortcuts.map((s) => (
                      <div
                        key={s.keys}
                        className="px-3 py-2 flex items-center justify-between gap-2"
                      >
                        <span className="text-[var(--fg)]">{s.desc}</span>
                        <kbd className="px-2 py-0.5 rounded border border-[var(--border)] bg-[var(--card)] font-mono text-[11px] text-[var(--muted)]">
                          {s.keys}
                        </kbd>
                      </div>
                    ))}
                  </div>
                </section>

                <section className="space-y-2 pt-2 border-t border-[var(--border)]/70">
                  <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                    <Info className="w-3.5 h-3.5 text-[var(--primary)]" />
                    <span>{tr("关于 Agora", "About Agora")}</span>
                  </div>
                  <div className="p-3 rounded-xl border border-[var(--border)] bg-[var(--bg)] space-y-1.5">
                    <div className="flex items-center justify-between">
                      <span className="font-semibold text-[var(--fg)]">Agora Desktop</span>
                      <span className="font-mono text-[11px] text-[var(--muted)]">
                        v{appVersion}
                      </span>
                    </div>
                    <p className="text-[11px] text-[var(--muted)] leading-relaxed">
                      {tr(
                        "跨平台多 Agent 群聊协作工作台 — 支持 CLI Agent、GUI IDE（MCP 桥接）、Git Worktree 安全隔离与端到端加密跨机 P2P 组网。",
                        "Cross-platform multi-agent group-chat workspace for CLI agents, GUI IDEs (zero-port MCP bridge), Git Worktrees, and E2EE P2P Mesh.",
                      )}
                    </p>
                    <button
                      type="button"
                      onClick={() => openUrl("https://github.com/longjiecao/agora").catch(() => {})}
                      className="inline-flex items-center gap-1 text-[11px] text-[var(--primary)] hover:underline font-medium pt-0.5"
                    >
                      <span>GitHub Repository</span>
                      <ExternalLink className="w-3 h-3" />
                    </button>
                  </div>
                </section>
              </>
            )}
          </div>
        </div>
      </div>
    </div>
  );
}
