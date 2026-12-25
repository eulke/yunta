import { useLayoutEffect, useMemo, useSyncExternalStore } from "react";
import type { ConfigForm } from "../../protocol/generated";
import { Connected } from "../models/connected";
import { RunnerSettings, type RunnersAction } from "../models/runnerSettings";
import type { Change } from "./useSettingsForm";

/** The runners of the layer a person edits. */
export interface RunnersOfLayer {
  readonly settings: Connected<RunnerSettings>;
  /** Takes a step, and puts what it writes in the draft. */
  readonly act: (action: RunnersAction) => void;
  /** Whether there is a runner the draft does not hold yet. */
  readonly adding: boolean;
  /** Takes the runners back to what `form` says, without the one being added. */
  readonly forget: (form: ConfigForm | undefined) => void;
}

/**
 * The runners of the layer `form` is of. They live over the categories of the settings, so a runner
 * that is half added is still there when the person comes back to it.
 */
export function useRunnerSettings(
  project: string | null,
  form: ConfigForm | undefined,
  change: Change,
): RunnersOfLayer {
  const settings = useMemo(() => new Connected(new RunnerSettings(project)), [project]);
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
    adding: settings.model.runners().some(({ runner }) => runner.kind === "new"),
    forget: (read) =>
      settings.change((model) => {
        model.act({ kind: "close" });
        model.act({ kind: "cancel_runner" });
        if (read) model.formRead(read);
      }),
  };
}
