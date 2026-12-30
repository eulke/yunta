import { createContext, type MouseEventHandler, use } from "react";
import type { ProjectTarget } from "./projectTargets";

/** A second trigger for the shell's project dialog shares its selection and switch guard. */
export interface ProjectChoices {
  readonly selected: ProjectTarget;
  readonly label: string;
  readonly status: "loading" | "unavailable" | "ready";
  readonly pickerOpen: boolean;
  readonly openPicker: MouseEventHandler<HTMLButtonElement>;
}

export const ProjectChoicesContext = createContext<ProjectChoices | null>(null);

export function useProjectChoices(): ProjectChoices {
  const choices = use(ProjectChoicesContext);
  if (!choices) throw new Error("The project picker requires AppShell.");
  return choices;
}
