import { createContext, useContext, useEffect, useState } from "react";

export type ThemePreference =
  "system" | "light" | "dark" | "high-contrast-light" | "high-contrast-dark";

export type DensityPreference = "compact" | "default" | "comfortable";

const THEME_STORAGE_KEY = "yunta.web.theme";
const DENSITY_STORAGE_KEY = "yunta.web.density";

export function applyThemeAttributes(theme: ThemePreference, density: DensityPreference): void {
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

export interface ThemeContextValue {
  theme: ThemePreference;
  density: DensityPreference;
  setTheme: (theme: ThemePreference) => void;
  setDensity: (density: DensityPreference) => void;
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

  useEffect(() => {
    applyThemeAttributes(theme, density);
  }, [theme, density]);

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

  const cycleTheme = () => {
    const idx = CYCLE_ORDER.indexOf(theme);
    const next = CYCLE_ORDER[(idx + 1) % CYCLE_ORDER.length] ?? "system";
    setTheme(next);
  };

  return (
    <ThemeContext.Provider value={{ theme, density, setTheme, setDensity, cycleTheme }}>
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
