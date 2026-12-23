import { useEffect, useState } from "react";
import {
  Download,
  ExternalLink,
  FolderOpen,
  Globe,
  Info,
  Keyboard,
  Palette,
  Settings,
  ShieldCheck,
  Wrench,
  X,
} from "lucide-react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { api } from "../api";
import { type Locale, useI18n } from "../i18n";
import { logUiError, logUiSuccess } from "../logStore";
import { setAutoFixMaxRounds, useAppSettings } from "../settingsStore";

export type ThemeId = "dark" | "light" | "warm" | "dopamine";

interface SettingsModalProps {
  open: boolean;
  onClose: () => void;
  theme: ThemeId;
  onSelectTheme: (theme: ThemeId) => void;
  appVersion?: string;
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
}: SettingsModalProps) {
  const { locale, setLocale, tr } = useI18n();
  const settings = useAppSettings();
  const [section, setSection] = useState<"general" | "collab" | "shortcuts">("general");
  const [busyAction, setBusyAction] = useState<string | null>(null);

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
    id: "general" | "collab" | "shortcuts";
    label: string;
    Icon: typeof Globe;
  }[] = [
    { id: "general", label: tr("通用与外观", "General & Appearance"), Icon: Palette },
    { id: "collab", label: tr("协作与诊断", "Workflow & Diagnostics"), Icon: Wrench },
    { id: "shortcuts", label: tr("快捷键与关于", "Shortcuts & About"), Icon: Keyboard },
  ];

  const shortcuts: { keys: string; desc: string }[] = [
    { keys: "Ctrl + ,", desc: tr("打开 / 关闭设置", "Open / close Settings") },
    { keys: "Ctrl + `", desc: tr("打开 / 收起底部日志抽屉", "Toggle bottom Log Drawer") },
    { keys: "Enter", desc: tr("发送群聊消息", "Send message") },
    { keys: "Shift + Enter", desc: tr("输入框换行", "Insert newline in composer") },
    { keys: "Esc", desc: tr("关闭弹窗或取消引用", "Close modal or cancel quote") },
  ];

  return (
    <div
      className="fixed inset-0 z-50 bg-black/50 flex items-center justify-center p-4"
      onClick={onClose}
    >
      <div
        className="w-full max-w-[660px] max-h-[82vh] rounded-2xl border border-[var(--border)] bg-[var(--card)] shadow-2xl flex flex-col overflow-hidden text-xs"
        onClick={(e) => e.stopPropagation()}
      >
        {/* Header */}
        <div className="px-4 py-3 border-b border-[var(--border)] flex items-center justify-between shrink-0">
          <div className="flex items-center gap-2">
            <Settings className="w-4 h-4 text-[var(--primary)]" />
            <span className="font-semibold text-sm text-[var(--fg)]">
              {tr("偏好设置", "Settings")}
            </span>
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
          <nav className="w-[176px] shrink-0 border-r border-[var(--border)] bg-[var(--sidebar)]/60 p-2 space-y-1">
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
                <section className="space-y-2">
                  <div className="flex items-center gap-1.5 font-semibold text-[var(--fg)]">
                    <ShieldCheck className="w-3.5 h-3.5 text-[var(--primary)]" />
                    <span>{tr("变更验证与 Auto-Fix 上限", "Verification & Auto-Fix Cap")}</span>
                  </div>
                  <p className="text-[11px] text-[var(--muted)] leading-relaxed">
                    {tr(
                      "在「变更审查」开启自动复检时，验证失败后最多自动回抛修复的轮数，达到上限后自动暂停交还人工确认，防止死循环消耗额度。",
                      "Maximum automatic retry rounds when Auto-Reverify is enabled in Diff Review. Pauses for human review once reached.",
                    )}
                  </p>
                  <div className="flex items-center gap-2 pt-1">
                    {([1, 2, 3] as const).map((n) => {
                      const active = settings.autoFixMaxRounds === n;
                      return (
                        <button
                          key={n}
                          type="button"
                          onClick={() => setAutoFixMaxRounds(n)}
                          className={`px-3 py-1.5 rounded-lg border font-medium transition ${
                            active
                              ? "border-[var(--primary)] bg-[var(--primary)]/12 text-[var(--primary)]"
                              : "border-[var(--border)] bg-[var(--bg)] text-[var(--muted)] hover:text-[var(--fg)]"
                          }`}
                        >
                          {tr(`最多 ${n} 轮`, `Up to ${n} round${n > 1 ? "s" : ""}`)}
                        </button>
                      );
                    })}
                  </div>
                </section>

                <section className="space-y-2 pt-2 border-t border-[var(--border)]/70">
                  <div className="font-semibold text-[var(--fg)]">
                    {tr("日志与排障工具", "Logs & Diagnostics")}
                  </div>
                  <p className="text-[11px] text-[var(--muted)] leading-relaxed">
                    {tr(
                      "所有导出的诊断包均经过自动密钥脱敏，不含 API Key、个人 Token 或明文配对码。",
                      "Exported diagnostic bundles automatically redact API keys, tokens, and pairing secrets.",
                    )}
                  </p>
                  <div className="flex flex-wrap gap-2 pt-1">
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
