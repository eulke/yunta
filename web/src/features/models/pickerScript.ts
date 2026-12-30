// The model picker's script, `crates/testkit/data/model_picker_script.json`, and what a picker
// shows as every script states it, read for the suites that run them.
// `yunta_testkit::model_picker` reads the same file for the Rust suites and says what each step
// means. The picker of New run has its cases in `../new-run/newRunScript`, which reads the same
// pieces from here.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type {
  ConfigAgentProfileChoice,
  ConfigEdit,
  ConfigForm,
  LaunchIssueView,
  Model,
  ModelPick,
  ProviderModelsView,
  ProviderStatusView,
  Refresh,
  StoppedSessionView,
} from "../../protocol/generated";
import { providerName } from "./model";
import { type Dock, type PickerAction, type Row, type Section, shownRows } from "./modelPicker";

/** How the list of one provider differs from the script's. What it leaves out stays. */
export interface ListChange {
  /** Its CLI has not listed anything: no models, no default, no moment. */
  missing?: boolean;
  /** The profile that takes the place of its CLI, whose list this is then. */
  profile?: string;
  models?: Model[];
  default_model?: string;
  refused?: string[];
  checked_ms_ago?: number;
  ran_out_ms_ago?: number;
  note?: string;
}

/** What `provider.models` answers in one case. */
export interface CaseLists {
  /**
   * The case takes and answers each `provider.models` itself, with its `models_asked` and
   * `models_listed` steps.
   */
  by_step?: boolean;
  /** What its answers say that the lists of the script do not, by the provider's ID. */
  changes?: Record<string, ListChange>;
}

export interface ShownRow {
  label: string;
  tag?: string;
  picked?: boolean;
  forbidden?: string;
}

export interface ShownSection {
  provider: string;
  status?: string;
  rows?: ShownRow[];
  older?: { label: string; rows?: ShownRow[] };
  /** Its last line, which no key stops at: `2 not allowed by your organization`. */
  refused?: string;
}

/** The rows of a picker. */
export interface ShownList {
  sections?: ShownSection[];
  no_match?: string;
}

/** What stands under the list. */
export interface ShownDock {
  about: string;
  levels?: string[];
  level?: string;
  /** What it says beside the levels, or in their place for a model that has none. */
  note?: string;
  /** The same when taking it does something: `Model default is High`. */
  action?: string;
}

/** What a person does in an open picker, wherever it is. */
export type PersonStep =
  | { step: "pick_model"; provider: string; model: string }
  | { step: "next_model" }
  | { step: "previous_model" }
  | { step: "search_models"; text: string }
  | { step: "enter_in_search" }
  | { step: "fold_older"; provider: string }
  | { step: "take_effort"; level: string }
  | { step: "raise_effort" }
  | { step: "lower_effort" }
  | { step: "take_own_effort" }
  | { step: "look_for_models" };

/** The lists a case answers itself. */
export type ListsStep =
  | { step: "models_listed"; changes?: Record<string, ListChange> }
  | { step: "models_asked"; refresh: Refresh };

/** What an open picker shows, wherever it is. */
export type ShownStep =
  | { step: "picked_model_is"; provider: string; model: string }
  | ({ step: "dock_shows" } & ShownDock)
  | { step: "models_footer_says"; scope: string; checked: string };

/** A step on an open picker over the models of a run or of a rule. */
export type PickerStep = PersonStep | ShownStep | ({ step: "models_show" } & ShownList);

export interface ShownAgentProfile {
  name: string;
  model?: string;
  provider?: string;
  today?: string;
  newer?: string;
  fallbacks?: string;
  inherited?: boolean;
  named_by?: string;
  problem?: string;
}

export interface ShownFallback {
  /** Absent for a model that takes over by itself: `model` is all it shows. */
  name?: string;
  model?: string;
  problem?: string;
}

export type Step =
  | PickerStep
  | ListsStep
  // What the person does.
  | { step: "open_models"; agent_profile?: string }
  | { step: "close_models" }
  | { step: "show_tab"; tab: string }
  | { step: "follow_latest" }
  | { step: "open_fallbacks"; agent_profile: string }
  | { step: "close_fallbacks" }
  | { step: "add_fallback"; agent_profile: string }
  | { step: "another_model" }
  | { step: "move_fallback_up"; entry: string }
  | { step: "move_fallback_down"; entry: string }
  | { step: "remove_fallback"; entry: string }
  | { step: "remove_agent_profile"; agent_profile: string }
  | { step: "add_agent_profile" }
  | { step: "name_agent_profile"; name: string }
  | { step: "create_agent_profile" }
  | { step: "cancel_agent_profile" }
  // What the screen shows and sends.
  | { step: "models_open"; open: boolean }
  | { step: "goes_on_with"; provider?: string; model?: string }
  | { step: "pick_sent"; pick?: ModelPick | null }
  | { step: "lead_says"; words: string }
  | { step: "agent_profiles_show"; agent_profiles: ShownAgentProfile[] }
  | ({ step: "agent_profile_shows" } & ShownAgentProfile)
  | { step: "rule_shows"; title: string; tab: string; yaml?: string; follow_latest?: string }
  | { step: "checked_says"; words: string }
  | {
      step: "fallbacks_show";
      title: string;
      entries?: ShownFallback[];
      /** Whether an entry can be moved up or down. */
      moves?: boolean;
      empty?: string;
      add: string;
      others?: ShownFallback[];
      foot: string;
    }
  | { step: "can_save"; can: boolean }
  | { step: "edits_made"; edits: ConfigEdit[] };

type Stops = Record<string, LaunchIssueView>;

export interface StoppedRunPlace {
  stopped_on: StoppedSessionView;
  /** What `provider.status` says no session of a provider starts for, by its ID. */
  stops?: Stops;
}

export interface SettingsPlace {
  /** The project of the layer. Absent for the layer of every project. */
  project?: string;
  /** What this layer writes under `agent_profiles:`. */
  agent_profiles?: Record<string, unknown>;
  /** What the layers below write there. */
  inherited?: Record<string, unknown>;
  stops?: Stops;
}

export interface PickerCase {
  name: string;
  /** The rule it proves, in a sentence. */
  rule: string;
  place: { stopped_run: StoppedRunPlace } | { settings: SettingsPlace };
  lists?: CaseLists;
  steps: Step[];
}

interface Script {
  /** The moment every case happens at. */
  now: number;
  /** What `provider.models` answers, in the order the daemon gives the providers. */
  lists: ProviderModelsView[];
  cases: PickerCase[];
}

/** What the file `name` of `crates/testkit/data` holds. */
export function readScript(name: string): unknown {
  const here = dirname(fileURLToPath(import.meta.url));
  return JSON.parse(readFileSync(join(here, "../../../../crates/testkit/data", name), "utf8"));
}

export const PICKER_SCRIPT = readScript("model_picker_script.json") as Script;

/** `lists` as `by` changes them, in order, at the moment `now`. */
export function changedLists(
  lists: ReadonlyArray<ProviderModelsView>,
  now: number,
  ...by: ReadonlyArray<Record<string, ListChange> | undefined>
): ProviderModelsView[] {
  return lists.map((list) =>
    by.reduce((changed, changes) => {
      const change = changes?.[list.provider];
      return change ? changedList(changed, change, now) : changed;
    }, list),
  );
}

function changedList(list: ProviderModelsView, by: ListChange, now: number): ProviderModelsView {
  const cleared = { source: "unavailable", models: [], default_model: null, checked_at: null };
  return {
    ...list,
    ...(by.missing ? (cleared as Partial<ProviderModelsView>) : {}),
    ...(by.profile
      ? {
          provider: by.profile,
          provider_name: providerName(by.profile, list.cli ?? null),
          aliases: [...(list.aliases ?? []), list.provider],
        }
      : {}),
    ...(by.models ? { models: by.models } : {}),
    ...(by.default_model ? { default_model: by.default_model } : {}),
    ...(by.refused ? { refused: by.refused } : {}),
    ...(by.checked_ms_ago === undefined ? {} : { checked_at: now - by.checked_ms_ago }),
    ...(by.ran_out_ms_ago === undefined ? {} : { out_of_quota_at: now - by.ran_out_ms_ago }),
    ...(by.note === undefined ? {} : { note: by.note }),
  };
}

/** What `provider.status` answers when `stops` is what no session of a provider starts for. */
export function statusesOf(stops: Stops = {}): ProviderStatusView[] {
  return PICKER_SCRIPT.lists.map(({ provider }) => {
    const issue = stops[provider];
    return {
      id: provider,
      binary: provider,
      available: !issue,
      hosts: [],
      loopback_ipc: false,
      issues: issue ? [issue] : [],
    };
  });
}

/** The form for the agent profiles this layer writes and the profiles it inherits. */
export function formOf(place: SettingsPlace, written: Record<string, unknown>): ConfigForm {
  const inForce = Object.entries({ ...place.inherited, ...written });
  return {
    source: "",
    values: { version: 1, agent_profiles: written },
    fields: [],
    catalog: {
      commands: [],
      environments: [],
      secrets: [],
      providers: PICKER_SCRIPT.lists.map(({ provider, cli }) => ({
        id: provider,
        cli: cli ?? null,
        efforts: [],
      })),
      agent_profiles: inForce.map(([name, value]) => {
        const entry = value as Partial<ConfigAgentProfileChoice>;
        return {
          name,
          provider: entry.provider ?? "",
          model: entry.model ?? null,
          effort: entry.effort ?? null,
          fallback: entry.fallback ?? [],
          icon: entry.icon,
          personality: entry.personality,
        };
      }),
    },
  };
}

/** `edits` applied to what a layer writes under `agent_profiles:`. */
export function editedAgentProfiles(
  written: Record<string, unknown>,
  edits: ReadonlyArray<ConfigEdit>,
): Record<string, unknown> {
  const after = structuredClone(written) as Record<string, unknown>;
  for (const edit of edits) {
    if (edit.path[0] !== "agent_profiles") {
      throw new Error(`Expected an agent profile edit, received ${edit.path.join(".")}`);
    }
    const path = edit.path.slice(1);
    const key = path.at(-1) ?? "";
    let at = after;
    for (const step of path.slice(0, -1)) {
      at[step] ??= {};
      at = at[step] as Record<string, unknown>;
    }
    if (edit.op === "set") {
      at[key] = edit.value;
    } else {
      delete at[key];
    }
  }
  return after;
}

/**
 * `value` without what a script leaves out because it is what the field reads by default: nothing,
 * `false`, an empty text and an empty list.
 */
export function bare(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map(bare);
  }
  if (typeof value !== "object" || value === null) {
    return value;
  }
  const isDefault = (held: unknown) =>
    held == null || held === false || held === "" || (Array.isArray(held) && held.length === 0);
  return Object.fromEntries(
    Object.entries(value)
      .filter(([, held]) => !isDefault(held))
      .map(([key, held]) => [key, bare(held)]),
  );
}

// A picker of the pure model in the words the scripts state it.

export function shownSection<P>(section: Section<P>): ShownSection {
  const { name, status, rows, older, refused } = section;
  const shown = (each: Row<P>) => ({
    label: each.label,
    tag: each.tag,
    picked: each.picked,
    forbidden: each.forbidden,
  });
  return bare({
    provider: name,
    status,
    rows: rows.map(shown),
    older: older && { label: older.label, rows: older.rows.map(shown) },
    refused,
  }) as ShownSection;
}

/** The provider's name and the label of each picked row on screen. */
export function pickedRows<P>(
  sections: ReadonlyArray<Section<P>>,
): { provider: string; model: string }[] {
  return sections.flatMap((section) =>
    shownRows(section)
      .filter((row) => row.picked)
      .map((row) => ({ provider: section.name, model: row.label })),
  );
}

export function shownDock({ about, effort }: Dock): ShownDock {
  if (effort.kind !== "levels") {
    return bare({ about: about.text, note: effort.kind === "none" && effort.words }) as ShownDock;
  }
  const { levels, note } = effort;
  return bare({
    about: about.text,
    levels: levels.map((level) => level.label),
    level: levels.find((level) => level.picked)?.label,
    note: note?.kind === "says" && note.words,
    action: note?.kind === "take_own" && note.words,
  }) as ShownDock;
}

/**
 * What a step of a person is for the model of an open picker, found in what the picker offers. It
 * throws when no person could take it.
 */
export function actionOf<P>(
  step: PersonStep,
  sections: ReadonlyArray<Section<P>>,
  dock: Dock,
): PickerAction<P> {
  const under = (provider: string) => {
    const found = sections.find((section) => section.name === provider);
    return found ?? missing(`section of ${provider}`);
  };
  switch (step.step) {
    case "pick_model": {
      const row = shownRows(under(step.provider)).find((each) => each.label === step.model);
      if (!row || row.forbidden !== null) {
        return missing(`free row of ${step.model}`);
      }
      return { kind: "pick", picks: row.picks };
    }
    case "fold_older": {
      const { older, provider } = under(step.provider);
      return older ? { kind: "fold_older", provider } : missing("older versions");
    }
    case "take_effort": {
      const levels = dock.effort.kind === "levels" ? dock.effort.levels : [];
      const found = levels.find((level) => level.label === step.level);
      return found ? { kind: "take_effort", level: found.level } : missing(step.level);
    }
    case "take_own_effort":
      return shownDock(dock).action
        ? { kind: "take_own_effort" }
        : missing("default to go back to");
    case "search_models":
      return { kind: "search", text: step.text };
    case "next_model":
      return { kind: "pick_next" };
    case "previous_model":
      return { kind: "pick_previous" };
    case "enter_in_search":
      return { kind: "take_first_match" };
    case "raise_effort":
      return { kind: "raise_effort" };
    case "lower_effort":
      return { kind: "lower_effort" };
    case "look_for_models":
      return { kind: "look_for_new" };
  }
}

function missing(what: string): never {
  throw new Error(`the picker offers no ${what}`);
}

/** Runs each step of a case with `take`, and says which one failed. */
export async function runSteps<S>(
  steps: ReadonlyArray<S>,
  take: (step: S) => unknown,
): Promise<void> {
  for (const [index, step] of steps.entries()) {
    try {
      await take(step);
    } catch (failure) {
      if (failure instanceof Error) {
        failure.message = `step ${index + 1} ${JSON.stringify(step)}: ${failure.message}`;
      }
      throw failure;
    }
  }
}
