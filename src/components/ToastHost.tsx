import { AlertTriangle, CheckCircle2, Copy, Info, Terminal, X, XCircle } from "lucide-react";
import { useI18n } from "../i18n";
import {
  dismissToast,
  openLogDrawer,
  type ToastItem,
  useLogDrawerState,
  useToasts,
} from "../logStore";

function toastStyle(level: ToastItem["level"]) {
  switch (level) {
    case "error":
      return {
        border: "border-[#ef4444]/45",
        accent: "text-[#ef4444]",
        Icon: XCircle,
      };
    case "warn":
      return {
        border: "border-[#eab308]/45",
        accent: "text-[#eab308]",
        Icon: AlertTriangle,
      };
    case "success":
      return {
        border: "border-[#22c55e]/40",
        accent: "text-[#22c55e]",
        Icon: CheckCircle2,
      };
    default:
      return {
        border: "border-[var(--primary)]/40",
        accent: "text-[var(--primary)]",
        Icon: Info,
      };
  }
}

/**
 * Floating bottom-right Toast host.
 * Lifts automatically above the bottom LogDrawer when open and subscribes only to toast slices.
 */
export function ToastHost() {
  const { tr } = useI18n();
  const toasts = useToasts();
  const { open: drawerOpen, height: drawerHeight } = useLogDrawerState();

  if (toasts.length === 0) return null;

  const bottomOffset = drawerOpen ? drawerHeight + 14 : 16;

  return (
    <div
      style={{ bottom: bottomOffset }}
      className="fixed right-4 z-50 flex flex-col gap-2 w-[340px] max-w-[calc(100vw-2rem)] pointer-events-none"
    >
      {toasts.map((t) => {
        const { border, accent, Icon } = toastStyle(t.level);
        const isAlert = t.level === "error" || t.level === "warn";
        return (
          <div
            key={t.id}
            role={isAlert ? "alert" : "status"}
            aria-live={isAlert ? "assertive" : "polite"}
            className={`pointer-events-auto rounded-lg border ${border} bg-[var(--card)]/96 backdrop-blur-xs shadow-xl px-3 py-2.5 text-xs flex items-start gap-2.5`}
          >
            <Icon className={`w-4 h-4 shrink-0 mt-0.5 ${accent}`} />
            <div className="flex-1 min-w-0 space-y-1">
              <div className="font-medium text-[var(--fg)] leading-snug break-words">
                {t.title}
              </div>
              {t.detail && (
                <div className="text-[11px] text-[var(--muted)] font-mono line-clamp-2 break-all">
                  {t.detail}
                </div>
              )}
              {t.level === "error" && (
                <div className="flex items-center gap-2 pt-0.5 text-[11px]">
                  <button
                    type="button"
                    onClick={() => {
                      openLogDrawer("error");
                      dismissToast(t.id);
                    }}
                    className="inline-flex items-center gap-1 text-[var(--primary)] hover:underline font-medium"
                  >
                    <Terminal className="w-3 h-3" />
                    {tr("查看日志", "View Logs")}
                  </button>
                  <button
                    type="button"
                    onClick={() => {
                      const text = t.detail ? `${t.title}\n${t.detail}` : t.title;
                      navigator.clipboard.writeText(text).catch(() => {});
                    }}
                    className="inline-flex items-center gap-1 text-[var(--muted)] hover:text-[var(--fg)]"
                  >
                    <Copy className="w-3 h-3" />
                    {tr("复制报错", "Copy Error")}
                  </button>
                </div>
              )}
            </div>
            <button
              type="button"
              onClick={() => dismissToast(t.id)}
              aria-label={tr("关闭提示", "Dismiss")}
              className="p-0.5 rounded text-[var(--muted)] hover:text-[var(--fg)] hover:bg-[var(--bg)] shrink-0"
            >
              <X className="w-3.5 h-3.5" />
            </button>
          </div>
        );
      })}
    </div>
  );
}
