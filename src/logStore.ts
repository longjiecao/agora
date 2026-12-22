import { invoke } from "@tauri-apps/api/core";
import { useSyncExternalStore } from "react";
import type { LogCategory, LogEntry, LogLevel } from "./types";

export type ToastLevel = "info" | "success" | "warn" | "error";

export interface ToastItem {
  id: string;
  level: ToastLevel;
  title: string;
  detail?: string;
  logId?: string;
  createdAt: number;
}

export type LogFilterCategory = "all" | "action" | "system" | "error";

interface BadgeSnapshot {
  drawerOpen: boolean;
  unreadErrors: number;
  unreadWarns: number;
}

interface DrawerSnapshot {
  open: boolean;
  height: number;
  categoryFilter: LogFilterCategory;
}

const MAX_LOG_ENTRIES = 1000;
const MAX_VISIBLE_TOASTS = 4;
const DRAWER_HEIGHT_KEY = "agora-log-drawer-h";

function readInitialHeight(): number {
  try {
    const n = Number(localStorage.getItem(DRAWER_HEIGHT_KEY));
    if (Number.isFinite(n) && n >= 140 && n <= 540) return n;
  } catch {
    // ignore storage errors
  }
  return 240;
}

let entries: LogEntry[] = [];
const seenIds = new Set<string>();
let toasts: ToastItem[] = [];
const toastTimers = new Map<string, number>();

let drawerOpen = false;
let drawerHeight = readInitialHeight();
let drawerFilter: LogFilterCategory = "all";
let unreadErrors = 0;
let unreadWarns = 0;

let badgeSnap: BadgeSnapshot = {
  drawerOpen,
  unreadErrors,
  unreadWarns,
};
let drawerSnap: DrawerSnapshot = {
  open: drawerOpen,
  height: drawerHeight,
  categoryFilter: drawerFilter,
};

const entryListeners = new Set<() => void>();
const badgeListeners = new Set<() => void>();
const drawerListeners = new Set<() => void>();
const toastListeners = new Set<() => void>();

function emitEntries() {
  for (const fn of entryListeners) fn();
}

function emitBadge() {
  if (
    badgeSnap.drawerOpen === drawerOpen &&
    badgeSnap.unreadErrors === unreadErrors &&
    badgeSnap.unreadWarns === unreadWarns
  ) {
    return;
  }
  badgeSnap = {
    drawerOpen,
    unreadErrors,
    unreadWarns,
  };
  for (const fn of badgeListeners) fn();
}

function emitDrawer() {
  drawerSnap = {
    open: drawerOpen,
    height: drawerHeight,
    categoryFilter: drawerFilter,
  };
  for (const fn of drawerListeners) fn();
}

function emitToasts() {
  for (const fn of toastListeners) fn();
}

function makeId(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  return `log-${Date.now()}-${Math.random().toString(36).slice(2, 8)}`;
}

// ---------------------------------------------------------------------------
// Frontend secret redaction — mirrors the backend `log_bus::redact_sensitive`
// pipeline so the LogDrawer, toasts and "复制报错" never expose raw secrets
// (API keys, Bearer/Basic tokens, pairing codes, key=value credentials).
// ---------------------------------------------------------------------------

function isKeyChar(c: string): boolean {
  return /^[A-Za-z0-9_\-]$/.test(c);
}

function redactPrefixedTokens(input: string): string {
  return input.replace(
    /(?<![A-Za-z0-9_\-])(sk-proj-|sk-ant-|github_pat_|sk-|ghp_|gho_|ghu_|ghs_|xoxb-|xoxp-|AIza)([A-Za-z0-9_\-\.\+\/=]{12,})/g,
    "$1***",
  );
}

function redactAuthSchemes(input: string): string {
  return input.replace(/(?<![A-Za-z])(Bearer|Basic)([ \t]+)([A-Za-z0-9_\-\.\+\/=]{4,})/gi, "$1$2***");
}

function redactCliFlags(input: string): string {
  return input.replace(
    /(--token|--api-key|--pair-code|--peer-token|--invite|--auth-key)(\s+|=)("([^"]*)"|'([^']*)'|[^\s"',)\]]+)/gi,
    (_m, flag: string, sep: string, _val: string, dq?: string, sq?: string) => {
      if (dq !== undefined) return `${flag}${sep}"***"`;
      if (sq !== undefined) return `${flag}${sep}'***'`;
      return `${flag}${sep}***`;
    },
  );
}

const SENSITIVE_KEYS = new Set([
  "token",
  "peer_token",
  "auth_token",
  "access_token",
  "refresh_token",
  "pair_code",
  "pairing_code",
  "relay_auth_key",
  "auth_key",
  "relay_psk",
  "relay_secret",
  "api_key",
  "apikey",
  "openai_api_key",
  "anthropic_api_key",
  "deepseek_api_key",
  "secret",
  "client_secret",
  "password",
  "passwd",
  "authorization",
  "access_key",
  "private_key",
]);

function isSensitiveKey(rawKey: string): boolean {
  const k = rawKey.toLowerCase().replace(/-/g, "_");
  if (SENSITIVE_KEYS.has(k) || k === "x_api_key") return true;
  return (
    k.endsWith("_api_key") ||
    k.endsWith("_token") ||
    k.endsWith("_secret") ||
    k.endsWith("_password")
  );
}

function redactKvSecrets(input: string): string {
  let out = "";
  let i = 0;
  const n = input.length;
  while (i < n) {
    const c = input[i];
    if (/[A-Za-z_]/.test(c)) {
      const keyStart = i;
      const boundaryOk = keyStart === 0 || !isKeyChar(input[keyStart - 1]);
      let keyEnd = keyStart;
      while (keyEnd < n && isKeyChar(input[keyEnd])) keyEnd += 1;
      if (boundaryOk && keyEnd > keyStart) {
        const keyLower = input.slice(keyStart, keyEnd).toLowerCase();
        if (isSensitiveKey(keyLower)) {
          let p = keyEnd;
          if (p + 1 < n && input[p] === "\\" && (input[p + 1] === '"' || input[p + 1] === "'")) {
            p += 2;
          } else if (p < n && (input[p] === '"' || input[p] === "'")) {
            p += 1;
          }
          while (p < n && /\s/.test(input[p])) p += 1;
          if (p < n && (input[p] === "=" || input[p] === ":")) {
            p += 1;
            while (p < n && /\s/.test(input[p])) p += 1;
            if (p + 1 < n && input[p] === "\\" && (input[p + 1] === '"' || input[p + 1] === "'")) {
              const quote = input[p + 1];
              const valStart = p + 2;
              let valEnd = valStart;
              while (valEnd < n && !(input[valEnd] === "\\" && input[valEnd + 1] === quote)) {
                valEnd += 1;
              }
              if (valEnd > valStart) {
                out += input.slice(keyStart, valStart) + "***" + (valEnd + 1 < n ? `\\${quote}` : "");
                i = valEnd + 1 < n ? valEnd + 2 : valEnd;
                continue;
              }
            } else if (p < n && (input[p] === '"' || input[p] === "'")) {
              const quote = input[p];
              const valStart = p + 1;
              let valEnd = valStart;
              while (valEnd < n && input[valEnd] !== quote) {
                if (input[valEnd] === "\\" && valEnd + 1 < n) valEnd += 2;
                else valEnd += 1;
              }
              if (valEnd > valStart) {
                out += input.slice(keyStart, valStart) + "***" + (valEnd < n ? quote : "");
                i = valEnd < n ? valEnd + 1 : valEnd;
                continue;
              }
            } else {
              const valStart = p;
              let valEnd = valStart;
              while (valEnd < n && !/[\s&,;)\]}"']/.test(input[valEnd])) valEnd += 1;
              if (valEnd > valStart) {
                const rawVal = input.slice(valStart, valEnd);
                if (
                  rawVal !== "null" &&
                  rawVal !== "true" &&
                  rawVal !== "false" &&
                  rawVal !== "None" &&
                  rawVal !== "***" &&
                  rawVal.toLowerCase() !== "bearer" &&
                  rawVal.toLowerCase() !== "basic"
                ) {
                  out += input.slice(keyStart, valStart) + "***";
                  i = valEnd;
                  continue;
                }
              }
            }
          }
        }
      }
    }
    out += input[i];
    i += 1;
  }
  return out;
}

function redactUrlQueryAndInvites(input: string): string {
  return input
    .replace(/agora:\/\/v1\/[A-Za-z0-9\-_]{4,}/g, "agora://v1/***")
    .replace(/([?&](?:key|token|pair_code|psk|secret|auth_key)=)[^&#\s"')\]\n]+/gi, "$1***");
}

export function sanitizeSecrets(input: string): string {
  if (!input) return "";
  return redactKvSecrets(
    redactCliFlags(redactAuthSchemes(redactPrefixedTokens(redactUrlQueryAndInvites(input)))),
  );
}

function appendEntry(entry: LogEntry, countUnread: boolean) {
  if (seenIds.has(entry.id)) return;
  seenIds.add(entry.id);
  const next = [...entries, entry];
  if (next.length > MAX_LOG_ENTRIES) {
    const removed = next.splice(0, next.length - MAX_LOG_ENTRIES);
    for (const r of removed) seenIds.delete(r.id);
  }
  entries = next;

  let badgeChanged = false;
  if (countUnread && !drawerOpen && entry.category !== "debug") {
    if (entry.level === "error" || entry.category === "error") {
      unreadErrors += 1;
      badgeChanged = true;
    } else if (entry.level === "warn") {
      unreadWarns += 1;
      badgeChanged = true;
    }
  }
  emitEntries();
  if (badgeChanged) {
    emitBadge();
  }
}

function persistToBackend(entry: LogEntry) {
  // Fire-and-forget persistence into daily rotating JSONL; emit=false on backend prevents echo duplicate.
  void invoke("cmd_record_client_log", {
    id: entry.id,
    level: entry.level,
    category: entry.category,
    source: entry.source,
    title: entry.title,
    detail: entry.detail ?? null,
    roomId: entry.room_id ?? null,
    durationMs: entry.duration_ms ?? null,
  }).catch(() => {
    // Never recurse on logging transport failures
  });
}

export function hydrateLogs(initial: LogEntry[]) {
  if (!Array.isArray(initial) || initial.length === 0) return;
  const merged: LogEntry[] = [];
  const mergedIds = new Set<string>();
  for (const e of [...initial, ...entries]) {
    if (!mergedIds.has(e.id)) {
      mergedIds.add(e.id);
      merged.push(e);
    }
  }
  merged.sort((a, b) => a.ts - b.ts);
  const trimmed =
    merged.length > MAX_LOG_ENTRIES
      ? merged.slice(merged.length - MAX_LOG_ENTRIES)
      : merged;
  seenIds.clear();
  for (const e of trimmed) seenIds.add(e.id);
  entries = trimmed;
  emitEntries();
  emitBadge();
}

export function ingestBackendLog(entry: LogEntry) {
  appendEntry(entry, true);
}

export function pushToast(opts: {
  level: ToastLevel;
  title: string;
  detail?: string;
  logId?: string;
  durationMs?: number;
}): string {
  const id = makeId();
  const item: ToastItem = {
    id,
    level: opts.level,
    title: opts.title,
    detail: opts.detail,
    logId: opts.logId,
    createdAt: Date.now(),
  };
  const next = [...toasts, item];
  if (next.length > MAX_VISIBLE_TOASTS) {
    const dropped = next.splice(0, next.length - MAX_VISIBLE_TOASTS);
    for (const d of dropped) {
      const t = toastTimers.get(d.id);
      if (t !== undefined) {
        window.clearTimeout(t);
        toastTimers.delete(d.id);
      }
    }
  }
  toasts = next;
  emitToasts();

  const autoMs =
    opts.durationMs !== undefined
      ? opts.durationMs
      : opts.level === "error"
        ? 0 // Errors persist until manually dismissed or user clicks "查看日志"
        : opts.level === "warn"
          ? 5200
          : 3200;

  if (autoMs > 0) {
    const timer = window.setTimeout(() => {
      dismissToast(id);
    }, autoMs);
    toastTimers.set(id, timer);
  }
  return id;
}

export function dismissToast(id: string) {
  const t = toastTimers.get(id);
  if (t !== undefined) {
    window.clearTimeout(t);
    toastTimers.delete(id);
  }
  const next = toasts.filter((x) => x.id !== id);
  if (next.length !== toasts.length) {
    toasts = next;
    emitToasts();
  }
}

export function recordLog(opts: {
  level?: LogLevel;
  category: LogCategory;
  source: string;
  title: string;
  detail?: string;
  roomId?: string;
  durationMs?: number;
  persist?: boolean;
  toast?: ToastLevel | false;
}): LogEntry {
  const level: LogLevel =
    opts.level ??
    (opts.category === "error"
      ? "error"
      : opts.category === "debug"
        ? "debug"
        : "info");
  const title = sanitizeSecrets(opts.title);
  const detail = opts.detail !== undefined ? sanitizeSecrets(opts.detail) : undefined;
  const entry: LogEntry = {
    id: makeId(),
    ts: Date.now(),
    level,
    category: opts.category,
    source: opts.source,
    title,
    detail,
    room_id: opts.roomId,
    duration_ms: opts.durationMs,
  };
  appendEntry(entry, true);
  if (opts.persist) {
    persistToBackend(entry);
  }
  if (opts.toast) {
    pushToast({
      level: opts.toast,
      title,
      detail,
      logId: entry.id,
    });
  }
  return entry;
}

export function logUiSuccess(title: string, opts?: { detail?: string; source?: string }) {
  return recordLog({
    level: "info",
    category: "action",
    source: opts?.source ?? "UI",
    title,
    detail: opts?.detail,
    persist: true,
    toast: "success",
  });
}

export function logUiWarn(title: string, opts?: { detail?: string; source?: string }) {
  return recordLog({
    level: "warn",
    category: "system",
    source: opts?.source ?? "UI",
    title,
    detail: opts?.detail,
    persist: true,
    toast: "warn",
  });
}

export function logUiError(
  title: string,
  err: unknown,
  opts?: { source?: string; roomId?: string; durationMs?: number; silentToast?: boolean },
) {
  const detail =
    err instanceof Error ? err.stack || err.message : err !== undefined ? String(err) : undefined;
  return recordLog({
    level: "error",
    category: "error",
    source: opts?.source ?? "UI",
    title,
    detail,
    roomId: opts?.roomId,
    durationMs: opts?.durationMs,
    persist: true,
    toast: opts?.silentToast ? false : "error",
  });
}

export function openLogDrawer(filter?: LogFilterCategory) {
  let changed = false;
  if (!drawerOpen) {
    drawerOpen = true;
    changed = true;
  }
  if (filter && drawerFilter !== filter) {
    drawerFilter = filter;
    changed = true;
  }
  if (unreadErrors > 0 || unreadWarns > 0) {
    unreadErrors = 0;
    unreadWarns = 0;
    emitBadge();
  } else if (changed) {
    emitBadge();
  }
  if (changed) {
    emitDrawer();
  }
}

export function closeLogDrawer() {
  if (!drawerOpen) return;
  drawerOpen = false;
  emitDrawer();
  emitBadge();
}

export function toggleLogDrawer() {
  if (drawerOpen) {
    closeLogDrawer();
  } else {
    openLogDrawer();
  }
}

export function setLogDrawerFilter(filter: LogFilterCategory) {
  if (drawerFilter === filter) return;
  drawerFilter = filter;
  emitDrawer();
}

export function setLogDrawerHeight(height: number) {
  const clamped = Math.max(140, Math.min(540, Math.round(height)));
  if (drawerHeight === clamped) return;
  drawerHeight = clamped;
  try {
    localStorage.setItem(DRAWER_HEIGHT_KEY, String(clamped));
  } catch {
    // ignore storage errors
  }
  emitDrawer();
}

export async function clearAllLogs() {
  entries = [];
  seenIds.clear();
  unreadErrors = 0;
  unreadWarns = 0;
  emitEntries();
  emitBadge();
  try {
    await invoke("cmd_clear_logs");
  } catch {
    // ignore
  }
}

let globalHandlersInstalled = false;
const loggedErrorObjects = new WeakSet<object>();
const loggedErrorTimers = new Map<string, number>();

export function markErrorLogged(err: unknown) {
  if (err && typeof err === "object") {
    loggedErrorObjects.add(err);
    return;
  }
  const key = String(err ?? "");
  if (!key) return;
  const prev = loggedErrorTimers.get(key);
  if (prev !== undefined) window.clearTimeout(prev);
  loggedErrorTimers.set(
    key,
    window.setTimeout(() => loggedErrorTimers.delete(key), 1500),
  );
}

export function installGlobalErrorHandlers() {
  if (globalHandlersInstalled || typeof window === "undefined") return;
  globalHandlersInstalled = true;
  window.addEventListener("error", (ev) => {
    const msg = ev.message || "未捕获的前端运行异常";
    const loc = ev.filename ? `${ev.filename}:${ev.lineno}:${ev.colno}` : "";
    const detail = ev.error?.stack || loc || msg;
    logUiError(`前端异常: ${msg}`, detail, { source: "UI" });
  });
  window.addEventListener("unhandledrejection", (ev) => {
    const reason = ev.reason;
    const text = reason instanceof Error ? reason.message : String(reason ?? "Promise rejection");
    if (reason && typeof reason === "object" && loggedErrorObjects.has(reason)) {
      ev.preventDefault();
      return;
    }
    if (typeof reason === "string" && loggedErrorTimers.has(reason)) {
      ev.preventDefault();
      return;
    }
    const detail = reason instanceof Error ? reason.stack || reason.message : text;
    logUiError(`未处理的异步异常: ${text}`, detail, { source: "UI" });
  });
}

// React subscriptions (each isolated so App.tsx chat canvas NEVER re-renders on log events)
export function useLogEntries(): LogEntry[] {
  return useSyncExternalStore(
    (cb) => {
      entryListeners.add(cb);
      return () => entryListeners.delete(cb);
    },
    () => entries,
  );
}

export function useLogBadge(): BadgeSnapshot {
  return useSyncExternalStore(
    (cb) => {
      badgeListeners.add(cb);
      return () => badgeListeners.delete(cb);
    },
    () => badgeSnap,
  );
}

export function useLogDrawerState(): DrawerSnapshot {
  return useSyncExternalStore(
    (cb) => {
      drawerListeners.add(cb);
      return () => drawerListeners.delete(cb);
    },
    () => drawerSnap,
  );
}

export function useToasts(): ToastItem[] {
  return useSyncExternalStore(
    (cb) => {
      toastListeners.add(cb);
      return () => toastListeners.delete(cb);
    },
    () => toasts,
  );
}
