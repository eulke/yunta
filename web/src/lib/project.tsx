import { createContext, useCallback, useContext, useEffect, useRef, useState } from "react";

const ACTIVE_PROJECT_STORAGE_KEY = "yunta.web.activeProject";
const WORKSPACE_PROJECT_STORAGE_KEY = "yunta.web.workspaceProject";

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

type Selection =
  | { activeWorkspace: string; activeProject: string }
  | { activeWorkspace: null; activeProject: string | null };

function readSelection(): Selection {
  try {
    const raw = window.localStorage.getItem(WORKSPACE_PROJECT_STORAGE_KEY);
    if (raw) {
      const { activeWorkspace, activeProject } = JSON.parse(raw);
      if (
        typeof activeWorkspace === "string" &&
        activeWorkspace &&
        typeof activeProject === "string" &&
        activeProject
      ) {
        return { activeWorkspace, activeProject };
      }
    }
    return {
      activeWorkspace: null,
      activeProject: window.localStorage.getItem(ACTIVE_PROJECT_STORAGE_KEY)?.trim() || null,
    };
  } catch {
    return { activeWorkspace: null, activeProject: null };
  }
}

export type ProjectSwitchGuard = () => string | null;

export type ActiveProjectContextValue = Selection & {
  setActiveProject: (project: string | null, workspace?: string | null) => void;
  registerSwitchGuard: (guard: ProjectSwitchGuard) => () => void;
  checkSwitchGuard: () => string | null;
};

const ActiveProjectContext = createContext<ActiveProjectContextValue | null>(null);

export function ActiveProjectProvider({ children }: { children: React.ReactNode }) {
  const [selection, setSelection] = useState(readSelection);
  const guardsRef = useRef<Set<ProjectSwitchGuard>>(new Set());

  const setActiveProject = useCallback((project: string | null, workspace?: string | null) => {
    const activeProject = project?.trim() || null;
    const next: Selection =
      workspace && activeProject
        ? { activeWorkspace: workspace, activeProject }
        : { activeWorkspace: null, activeProject };
    setSelection(next);
    try {
      if (next.activeWorkspace) {
        window.localStorage.setItem(WORKSPACE_PROJECT_STORAGE_KEY, JSON.stringify(next));
        window.localStorage.removeItem(ACTIVE_PROJECT_STORAGE_KEY);
      } else {
        window.localStorage.removeItem(WORKSPACE_PROJECT_STORAGE_KEY);
        if (activeProject) window.localStorage.setItem(ACTIVE_PROJECT_STORAGE_KEY, activeProject);
        else window.localStorage.removeItem(ACTIVE_PROJECT_STORAGE_KEY);
      }
    } catch {
      // Storage is optional in private contexts.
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
      value={{ ...selection, setActiveProject, registerSwitchGuard, checkSwitchGuard }}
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
      activeWorkspace: null,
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
