import { useSyncExternalStore } from "react";

export type Locale = "zh" | "en";

const STORAGE_KEY = "agora.locale";

function detectInitialLocale(): Locale {
  if (typeof window === "undefined") return "zh";
  try {
    const saved = localStorage.getItem(STORAGE_KEY);
    if (saved === "zh" || saved === "en") return saved;
  } catch {
    // ignore storage errors
  }
  const navLang = (typeof navigator !== "undefined" ? navigator.language : "zh") || "zh";
  return navLang.toLowerCase().startsWith("zh") ? "zh" : "en";
}

let currentLocale: Locale = detectInitialLocale();
const listeners = new Set<() => void>();

function syncDocumentLang(locale: Locale) {
  if (typeof document !== "undefined") {
    document.documentElement.lang = locale === "zh" ? "zh-CN" : "en";
  }
}

syncDocumentLang(currentLocale);

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function getLocale(): Locale {
  return currentLocale;
}

export function setLocale(next: Locale): void {
  if (next === currentLocale) return;
  currentLocale = next;
  syncDocumentLang(next);
  try {
    localStorage.setItem(STORAGE_KEY, next);
  } catch {
    // ignore storage errors
  }
  for (const listener of listeners) {
    listener();
  }
}

/**
 * Translate inline bilingual copy outside React components.
 */
export function tr(zh: string, en: string): string {
  return currentLocale === "en" ? en : zh;
}

/**
 * Subscribe to the active locale inside React components.
 * Using `useI18n()` triggers an immediate re-render whenever the user toggles language.
 */
export function useI18n() {
  const locale = useSyncExternalStore(subscribe, getLocale, getLocale);
  const translate = (zh: string, en: string): string => (locale === "en" ? en : zh);
  return {
    locale,
    isEn: locale === "en",
    setLocale,
    tr: translate,
  };
}
