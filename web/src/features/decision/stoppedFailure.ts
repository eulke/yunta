// What the tests of a session that ran out of quota read: the session, a decision about it, and the
// models of a machine whose Claude Code account has none left.

import type {
  DecisionView,
  ProviderModelsView,
  StoppedSessionView,
} from "../../protocol/generated";
import { PICKER_SCRIPT } from "../models/pickerScript";

/** The lists of a daemon whose Claude Code account ran out of quota a minute ago. */
export const LISTS_OUT_OF_QUOTA: ProviderModelsView[] = PICKER_SCRIPT.lists.map((list) =>
  list.provider === "claude" ? { ...list, out_of_quota_at: Date.now() - 60_000 } : list,
);

export const STOPPED_ON: StoppedSessionView = {
  step: "sort",
  runner: "triage",
  provider: "claude",
  model: {
    provider: "claude",
    cli: "claude",
    id: "claude-haiku-5-5",
    name: "Haiku 5.5",
    effort: "low",
  },
};

/** What `failure` reads as when the session that failed ran out of quota, and nothing took over. */
export function outOfQuota({ config_drift: _none, ...failure }: DecisionView): DecisionView {
  return {
    ...failure,
    question:
      "Claude Code ran out of quota\nThe sort step was using Haiku 5.5, and triage has no fallback. " +
      "Wait and retry, or go on with another model.",
    menu: failure.menu
      .filter(({ option }) => option !== "rebind")
      .map((entry) => ({ ...entry, label: null })),
    stopped_on: STOPPED_ON,
  };
}
