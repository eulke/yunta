// The control of what a step does outside its plan, for the suites that show it, in the words of
// `LeewaySetting::of` in `crates/domain/src/settings/leeway.rs`. Of the layers above it stands only
// for the organization's, and it judges no value: whoever tests a refusal answers with one.

import type { ConfigField, LeewaySetting, OutsidePlan } from "../../protocol/generated";

export const OUTSIDE_PLAN_PATH = ["permissions", "outside_plan"];

const FROM_LOOSE_TO_STRICT = [
  {
    key: "go_on",
    name: "Go on and say so",
    says: "You see it on the step, and again before it ships. Changes to existing tests come first.",
    tag: "Default",
    value: "go_on",
  },
  {
    key: "ask_in_some_cases",
    name: "Ask first in some cases",
    says: "It goes on in the rest.",
    needs: "Name a place or a number of files.",
  },
  {
    key: "ask",
    name: "Always ask first",
    says: "The step waits. Steps that don’t depend on it go on.",
    value: "ask",
  },
  {
    key: "never",
    name: "Stay inside the plan",
    says: "The step does without it and says so.",
    value: "never",
  },
] as const;

type Cases = { ask_in?: string[]; ask_after_files?: number; go_on_in?: string[] };

const casesOf = (value: OutsidePlan | undefined): Cases =>
  typeof value === "object" ? (value as Cases) : {};

function keyOf(value: OutsidePlan): string {
  if (typeof value === "string") return value;
  return "go_on_in" in value ? "ask" : "ask_in_some_cases";
}

/** `value` as the daemon writes it: asking everywhere but in no place is asking everywhere. */
export function asWritten(value: OutsidePlan): OutsidePlan {
  return casesOf(value).go_on_in?.length === 0 ? "ask" : value;
}

/** What a layer that says `own` shows, under an organization that says `above`. */
export function layerSaying(own?: OutsidePlan, above?: OutsidePlan): LeewaySetting {
  const inForce = own ?? above ?? "go_on";
  const at = (value: OutsidePlan) =>
    FROM_LOOSE_TO_STRICT.findIndex(({ key }) => key === keyOf(value));
  const floor =
    above && above !== "go_on"
      ? `Your organization picked “${FROM_LOOSE_TO_STRICT[at(above)]?.name}”. Here you can only be stricter.`
      : undefined;
  const places = { example: "docs/**", add: "Add a place", remove: "Remove" };
  return {
    whom: "For the runs you start.",
    locked:
      "Whatever you pick, the plan’s proofs and your project’s judges stay locked, and a person decides anything that can’t be undone.",
    note: floor,
    status: own ? "Set here" : above ? "From your organization" : "Not set here",
    reset: own ? "Reset" : undefined,
    options: FROM_LOOSE_TO_STRICT.map((option, rank) => {
      const mine = own && keyOf(own) === option.key ? own : undefined;
      const { ask_in = [], ask_after_files, go_on_in = [] } = casesOf(mine);
      return {
        ...option,
        picked: at(inForce) === rank,
        ...(above && rank < at(above) ? { blocked: floor } : {}),
        ...(mine ? { value: mine } : {}),
        ...(option.key === "ask_in_some_cases"
          ? {
              places: { ...places, key: "ask_in", title: "In these places", places: ask_in },
              files: {
                key: "ask_after_files",
                before: "Or past",
                most: ask_after_files,
                after: "files in one step",
              },
            }
          : {}),
        ...(option.key === "ask"
          ? {
              places: {
                ...places,
                key: "go_on_in",
                title: "Except in these places",
                opens: "Except in some places",
                places: go_on_in,
              },
            }
          : {}),
      };
    }),
  };
}

/** The field of the settings that carries the control of a layer. */
export function fieldSaying(own?: OutsidePlan, above?: OutsidePlan): ConfigField {
  return {
    label: "When a step needs something outside the plan",
    path: OUTSIDE_PLAN_PATH,
    section: "Permissions",
    kind: "outside_plan",
    description: "What a step does with a file its plan does not name.",
    options: [],
    effective: JSON.stringify(own ?? above ?? "go_on"),
    leeway: layerSaying(own, above),
  };
}
