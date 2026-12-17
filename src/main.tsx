import "@fontsource/inter/400.css";
import "@fontsource/inter/500.css";
import "@fontsource/inter/600.css";
import "@fontsource/jetbrains-mono/400.css";
import "@fontsource/jetbrains-mono/500.css";
import React from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { installGlobalErrorHandlers, logUiError } from "./logStore";
import "./index.css";

installGlobalErrorHandlers();

interface ErrorBoundaryState {
  error: Error | null;
}

class ErrorBoundary extends React.Component<
  { children: React.ReactNode },
  ErrorBoundaryState
> {
  constructor(props: { children: React.ReactNode }) {
    super(props);
    this.state = { error: null };
  }

  static getDerivedStateFromError(error: Error): ErrorBoundaryState {
    return { error };
  }

  componentDidCatch(error: Error, info: React.ErrorInfo) {
    logUiError(`界面渲染异常: ${error.message}`, info.componentStack || error.stack, {
      source: "UI",
      silentToast: true,
    });
  }

  render() {
    if (this.state.error) {
      return (
        <div className="h-screen w-screen flex items-center justify-center bg-[var(--bg)] text-[var(--fg)] p-6">
          <div className="max-w-md w-full rounded-xl border border-[var(--border)] bg-[var(--card)] p-5 space-y-3 text-xs">
            <div className="text-sm font-semibold text-[#ef4444]">
              界面渲染遇到异常（已拦截防黑屏）
            </div>
            <pre className="p-2.5 rounded bg-[var(--bg)] border border-[var(--border)] font-mono text-[11px] overflow-auto max-h-40 whitespace-pre-wrap text-[var(--muted)]">
              {this.state.error.message}
            </pre>
            <button
              onClick={() => window.location.reload()}
              className="px-3 py-1.5 rounded-md bg-[var(--primary)] text-white font-medium"
            >
              重新加载界面
            </button>
          </div>
        </div>
      );
    }
    return this.props.children;
  }
}

ReactDOM.createRoot(document.getElementById("root") as HTMLElement).render(
  <React.StrictMode>
    <ErrorBoundary>
      <App />
    </ErrorBoundary>
  </React.StrictMode>,
);
