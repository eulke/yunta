import { useLayoutEffect, useMemo, useSyncExternalStore } from "react";
import type { ConfigForm } from "../../protocol/generated";
import { AgentProfileSettings, type AgentProfilesAction } from "../models/agentProfileSettings";
import { Connected } from "../models/connected";
import type { Change } from "./useSettingsForm";

/** The profiles of the layer a person edits. */
export interface AgentProfilesOfLayer {
  readonly settings: Connected<AgentProfileSettings>;
  /** Takes a step, and puts what it writes in the draft. */
  readonly act: (action: AgentProfilesAction) => void;
  /** Whether there is an agent profile the draft does not hold yet. */
  readonly adding: boolean;
  /** Takes the profiles back to what `form` says, without the one being added. */
  readonly forget: (form: ConfigForm | undefined) => void;
}

/** Keep a profile draft alive across category changes within a settings layer. */
export function useAgentProfileSettings(
  project: string | null,
  form: ConfigForm | undefined,
  change: Change,
): AgentProfilesOfLayer {
  const settings = useMemo(() => new Connected(new AgentProfileSettings(project)), [project]);
  useSyncExternalStore(settings.subscribe, settings.version);
  useLayoutEffect(() => {
    if (form) settings.change((model) => model.formRead(form));
  }, [settings, form]);
  return {
    settings,
    act: (action) =>
      settings.ask((model) => {
        const { edits, ask } = model.act(action);
        if (edits.length > 0) change(...edits);
        return ask;
      }),
    adding: settings.model.profiles().some(({ profile }) => profile.kind === "new"),
    forget: (read) =>
      settings.change((model) => {
        model.act({ kind: "close" });
        model.act({ kind: "cancel_agent_profile" });
        if (read) model.formRead(read);
      }),
  };
}
