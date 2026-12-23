import { useSyncExternalStore } from "react";

export interface AppSettings {
  autoFixMaxRounds: 1 | 2 | 3;
}

const AUTO_FIX_KEY = "agora.autofix_max_rounds";

function readInitial(): AppSettings {
  if (typeof window === "undefined") return { autoFixMaxRounds: 2 };
  try {
    const raw = Number(localStorage.getItem(AUTO_FIX_KEY));
    if (raw === 1 || raw === 2 || raw === 3) {
      return { autoFixMaxRounds: raw };
    }
  } catch {
    // ignore storage errors
  }
  return { autoFixMaxRounds: 2 };
}

let state: AppSettings = readInitial();
const listeners = new Set<() => void>();

function subscribe(listener: () => void): () => void {
  listeners.add(listener);
  return () => {
    listeners.delete(listener);
  };
}

export function getAppSettings(): AppSettings {
  return state;
}

export function setAutoFixMaxRounds(rounds: 1 | 2 | 3): void {
  if (state.autoFixMaxRounds === rounds) return;
  state = { ...state, autoFixMaxRounds: rounds };
  try {
    localStorage.setItem(AUTO_FIX_KEY, String(rounds));
  } catch {
    // ignore storage errors
  }
  for (const listener of listeners) {
    listener();
  }
}

export function useAppSettings(): AppSettings {
  return useSyncExternalStore(subscribe, getAppSettings, getAppSettings);
}
