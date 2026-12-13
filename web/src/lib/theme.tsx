import { createContext, useContext, useEffect, useState } from "react";
import { SURCO_THEMES, type SurcoThemeTokens, type ThemeMode } from "../tokens/surco";

export type ThemePreference =
  "system" | "light" | "dark" | "high-contrast-light" | "high-contrast-dark";

export type DensityPreference = "compact" | "default" | "comfortable";

const THEME_STORAGE_KEY = "yunta.web.theme";
const DENSITY_STORAGE_KEY = "yunta.web.density";
const MOTION_STORAGE_KEY = "yunta.web.reducedMotion";
const NOTIFY_STORAGE_KEY = "yunta.web.notifications";

export function resolveThemeMode(theme: ThemePreference, systemDark: boolean): ThemeMode {
  if (theme === "system") {
    return systemDark ? "dark" : "light";
  }
  return theme;
}

export function applyThemeAttributes(
  theme: ThemePreference,
  density: DensityPreference,
  reducedMotion = false,
): void {
  const root = document.documentElement;
  if (theme === "system") {
    root.removeAttribute("data-theme");
    root.removeAttribute("data-contrast");
  } else if (theme === "light") {
    root.setAttribute("data-theme", "light");
    root.removeAttribute("data-contrast");
  } else if (theme === "dark") {
    root.setAttribute("data-theme", "dark");
    root.removeAttribute("data-contrast");
  } else if (theme === "high-contrast-light") {
    root.setAttribute("data-theme", "light");
    root.setAttribute("data-contrast", "high");
  } else {
    root.setAttribute("data-theme", "dark");
    root.setAttribute("data-contrast", "high");
  }
  root.setAttribute("data-density", density);
  if (reducedMotion) {
    root.setAttribute("data-reduced-motion", "true");
  } else {
    root.removeAttribute("data-reduced-motion");
  }
}

function readStoredTheme(): ThemePreference {
  try {
    const raw = window.localStorage.getItem(THEME_STORAGE_KEY);
    if (
      raw === "system" ||
      raw === "light" ||
      raw === "dark" ||
      raw === "high-contrast-light" ||
      raw === "high-contrast-dark"
    ) {
      return raw;
    }
  } catch {
    // Storage unavailable in private contexts.
  }
  return "system";
}

function readStoredDensity(): DensityPreference {
  try {
    const raw = window.localStorage.getItem(DENSITY_STORAGE_KEY);
    if (raw === "compact" || raw === "default" || raw === "comfortable") {
      return raw;
    }
  } catch {
    // Storage unavailable.
  }
  return "default";
}

function readStoredBool(key: string, fallback: boolean): boolean {
  try {
    const raw = window.localStorage.getItem(key);
    if (raw === "true") return true;
    if (raw === "false") return false;
  } catch {
    // Storage unavailable.
  }
  return fallback;
}

function readSystemDark(): boolean {
  if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
    return false;
  }
  return window.matchMedia("(prefers-color-scheme: dark)").matches;
}

export interface ThemeContextValue {
  theme: ThemePreference;
  resolvedTheme: ThemeMode;
  tokens: SurcoThemeTokens;
  density: DensityPreference;
  reducedMotion: boolean;
  notificationsEnabled: boolean;
  setTheme: (theme: ThemePreference) => void;
  setDensity: (density: DensityPreference) => void;
  setReducedMotion: (reduced: boolean) => void;
  setNotificationsEnabled: (enabled: boolean) => void;
  cycleTheme: () => void;
}

const ThemeContext = createContext<ThemeContextValue | null>(null);

const CYCLE_ORDER: readonly ThemePreference[] = [
  "system",
  "light",
  "dark",
  "high-contrast-light",
  "high-contrast-dark",
];

export function ThemeProvider({ children }: { children: React.ReactNode }) {
  const [theme, setThemeState] = useState<ThemePreference>(readStoredTheme);
  const [density, setDensityState] = useState<DensityPreference>(readStoredDensity);
  const [reducedMotion, setReducedMotionState] = useState<boolean>(() =>
    readStoredBool(MOTION_STORAGE_KEY, false),
  );
  const [notificationsEnabled, setNotificationsEnabledState] = useState<boolean>(() =>
    readStoredBool(NOTIFY_STORAGE_KEY, true),
  );
  const [systemDark, setSystemDark] = useState<boolean>(readSystemDark);

  useEffect(() => {
    if (typeof window === "undefined" || typeof window.matchMedia !== "function") {
      return;
    }
    const mq = window.matchMedia("(prefers-color-scheme: dark)");
    const onChange = () => setSystemDark(mq.matches);
    onChange();
    mq.addEventListener("change", onChange);
    return () => mq.removeEventListener("change", onChange);
  }, []);

  useEffect(() => {
    applyThemeAttributes(theme, density, reducedMotion);
  }, [theme, density, reducedMotion]);

  const setTheme = (next: ThemePreference) => {
    setThemeState(next);
    try {
      window.localStorage.setItem(THEME_STORAGE_KEY, next);
    } catch {
      // Ignore storage quota errors.
    }
  };

  const setDensity = (next: DensityPreference) => {
    setDensityState(next);
    try {
      window.localStorage.setItem(DENSITY_STORAGE_KEY, next);
    } catch {
      // Ignore storage quota errors.
    }
  };

  const setReducedMotion = (next: boolean) => {
    setReducedMotionState(next);
    try {
      window.localStorage.setItem(MOTION_STORAGE_KEY, String(next));
    } catch {
      // Ignore storage quota errors.
    }
  };

  const setNotificationsEnabled = (next: boolean) => {
    setNotificationsEnabledState(next);
    try {
      window.localStorage.setItem(NOTIFY_STORAGE_KEY, String(next));
    } catch {
      // Ignore storage quota errors.
    }
  };

  const cycleTheme = () => {
    const idx = CYCLE_ORDER.indexOf(theme);
    const next = CYCLE_ORDER[(idx + 1) % CYCLE_ORDER.length] ?? "system";
    setTheme(next);
  };

  const resolvedTheme = resolveThemeMode(theme, systemDark);
  const tokens = SURCO_THEMES[resolvedTheme];

  return (
    <ThemeContext.Provider
      value={{
        theme,
        resolvedTheme,
        tokens,
        density,
        reducedMotion,
        notificationsEnabled,
        setTheme,
        setDensity,
        setReducedMotion,
        setNotificationsEnabled,
        cycleTheme,
      }}
    >
      {children}
    </ThemeContext.Provider>
  );
}

export function useTheme(): ThemeContextValue {
  const ctx = useContext(ThemeContext);
  if (!ctx) {
    throw new Error("useTheme must be used within ThemeProvider");
  }
  return ctx;
}
