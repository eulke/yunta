import { createContext } from "react";

export interface ProjectChoice {
  /** `null` is the default project, the directory the daemon was started in. */
  readonly name: string | null;
  /** Where it lives, for a person who may see it. */
  readonly path: string | null;
}

/** The projects a person can switch to, and the switch. */
export interface ProjectChoices {
  readonly offered: readonly ProjectChoice[];
  /** The name of the one in use. */
  readonly selected: string | null;
  /** Switches, after asking about edits the switch would lose. */
  select(name: string | null): void;
}

/** The choices of the shell's project selector, for a page that offers them too. */
export const ProjectChoicesContext = createContext<ProjectChoices>({
  offered: [],
  selected: null,
  select: () => {},
});
