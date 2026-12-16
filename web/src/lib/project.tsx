import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";

const ACTIVE_PROJECT_STORAGE_KEY = "yunta.web.activeProject";

export interface ParsedProjectEntry {
  id: string;
  root: string | null;
}

/** Parses `project.list` entries formatted as `"<project_id>=<path>"` or `"<project_id>"`. */
export function parseProjectEntry(entry: string): ParsedProjectEntry {
  const eq = entry.indexOf("=");
  if (eq > 0) {
    return {
      id: entry.slice(0, eq).trim(),
      root: entry.slice(eq + 1).trim() || null,
    };
  }
  return { id: entry.trim(), root: null };
}

function readStoredProject(): string | null {
  try {
    const raw = window.localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY);
    if (raw && raw.trim().length > 0) {
      return raw.trim();
    }
  } catch {
    // Storage unavailable in private contexts.
  }
  return null;
}

export type ProjectSwitchGuard = () => string | null;

export interface ActiveProjectContextValue {
  activeProject: string | null;
  setActiveProject: (project: string | null) => void;
  registerSwitchGuard: (guard: ProjectSwitchGuard) => () => void;
  checkSwitchGuard: () => string | null;
}

const ActiveProjectContext = createContext<ActiveProjectContextValue | null>(null);

export function ActiveProjectProvider({ children }: { children: React.ReactNode }) {
  const [activeProject, setActiveProjectState] = useState<string | null>(readStoredProject);
  const guardsRef = useRef<Set<ProjectSwitchGuard>>(new Set());

  const setActiveProject = useCallback((next: string | null) => {
    const normalized = next && next.trim().length > 0 ? next.trim() : null;
    setActiveProjectState(normalized);
    try {
      if (normalized) {
        window.localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, normalized);
      } else {
        window.localStorage.removeItem(ACTIVE_PROJECT_STORAGE_KEY);
      }
    } catch {
      // Ignore storage quota errors.
    }
  }, []);

  const registerSwitchGuard = useCallback((guard: ProjectSwitchGuard) => {
    guardsRef.current.add(guard);
    return () => {
      guardsRef.current.delete(guard);
    };
  }, []);

  const checkSwitchGuard = useCallback((): string | null => {
    for (const guard of guardsRef.current) {
      const warning = guard();
      if (warning) {
        return warning;
      }
    }
    return null;
  }, []);

  return (
    <ActiveProjectContext.Provider
      value={{ activeProject, setActiveProject, registerSwitchGuard, checkSwitchGuard }}
    >
      {children}
    </ActiveProjectContext.Provider>
  );
}

/** Returns the active workspace project selection, or null when unmounted outside a provider. */
export function useOptionalActiveProject(): ActiveProjectContextValue {
  const ctx = useContext(ActiveProjectContext);
  if (!ctx) {
    return {
      activeProject: null,
      setActiveProject: () => {},
      registerSwitchGuard: () => () => {},
      checkSwitchGuard: () => null,
    };
  }
  return ctx;
}

export function useActiveProject(): ActiveProjectContextValue {
  return useOptionalActiveProject();
}

/** Registers an unsaved-work warning checked before switching the active workspace project. */
export function useProjectSwitchGuard(isDirty: boolean, message: string): void {
  const { registerSwitchGuard } = useOptionalActiveProject();
  const dirtyRef = useRef(isDirty);
  const messageRef = useRef(message);
  dirtyRef.current = isDirty;
  messageRef.current = message;

  useEffect(() => {
    return registerSwitchGuard(() => (dirtyRef.current ? messageRef.current : null));
  }, [registerSwitchGuard]);
}
