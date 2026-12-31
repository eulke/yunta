// The New run screen's script, `crates/testkit/data/new_run_script.json`, read for the suites that
// run it: a project, the workflows and models it offers, and the cases every New run screen runs.
// How it states a model picker comes from `../models/pickerScript`, which both scripts share.
// `yunta_testkit::new_run` reads the same file for the Rust suites and says what each step means.
//
// Not a fake daemon: nothing here judges a value. Each report a case gives is one the engine gives
// for what the screen sent, in the engine's own words.

import { YuntaRpcError } from "../../protocol/client";
import {
  type ExactModel,
  type ExecutionAgentProfile,
  type ExecutionProvider,
  type ExecutionStep,
  type KnownCli,
  type LimitOrigin,
  type LowQuotaView,
  type Measure,
  type ModelPick,
  PREFLIGHT_REFUSAL_RULE,
  type PreflightIssue,
  type PreflightIssueKind,
  type PreflightMode,
  type PreflightReport,
  type ProjectView,
  type ProviderModelsView,
  type RunOutline,
  type RunRequest,
  type RunView,
  type SpendLimit,
  type WorkflowSummaryView,
  type WorkflowUsageView,
  type WrittenLimit,
} from "../../protocol/generated";
import {
  type CaseLists,
  changedLists,
  type ListChange,
  type ListsStep,
  type PersonStep,
  readScript,
  type ShownList,
  type ShownStep,
} from "../models/pickerScript";
import type { PillState } from "./newRun";

/** The field name a step uses for the text of the run. */
export const REQUEST_FIELD = "request";
/** The field names a step uses for the two amounts of the limit. An input's name has no space. */
export const LIMIT_FIELDS: Readonly<Record<string, Measure>> = {
  "cost limit": "cost",
  "token limit": "tokens",
};

type Blocked = NonNullable<ExecutionProvider["blocked"]>;

/** What the daemon says of a request. */
export interface Verdict {
  /** What stops it: none when it can start. */
  issues?: PreflightIssue[];
  /**
   * The providers no session starts on, each with why under the `loads` of a step. The profiles of
   * one, and the ones that fall back to those, do not launch either.
   */
  cannot_launch?: Record<string, Blocked>;
  /** The profiles the configuration does not declare, which the report leaves out. */
  not_declared?: string[];
  /** The model an agent profile stands for, where it is not the script's: none when no list says it. */
  stands_for?: Record<string, ExactModel | null>;
  /** The providers whose account ran out of quota lately, each with how long ago. */
  ran_out_ms_ago?: Record<string, number>;
  /** The run has more steps than the report lists. */
  truncated?: boolean;
  warnings?: string[];
  /** What the run may use, and who set it. */
  limit?: SpendLimit;
  limit_from?: Partial<Record<Measure, LimitOrigin>>;
  low_quotas?: LowQuotaView[];
}

/** Every value a request carries. One a step leaves out is one the request does not hold. */
export interface Sent {
  workflow: string;
  request?: string;
  inputs?: Record<string, string>;
  models?: ModelPick[];
  gates?: Record<string, string>;
  ask_always?: boolean;
  base?: string;
  with_changes?: boolean;
  limit?: WrittenLimit;
}

export interface ShownPill {
  name: string;
  label: string;
  state: PillState;
}

/** The model's pill: how it reads, and what a reader who sees no mark is told. */
export interface ShownModelPill {
  label: string;
  /** What a terminal reads after the label. The mark says it here. */
  provider?: string;
  marks: KnownCli[];
  spoken: string;
  state: PillState;
}

/** The rows of a run in its model picker. */
export interface ShownStepModels {
  /** What the row over the others reads. */
  all?: string;
  rows: { steps: string; model: string; changed?: boolean; stop?: string }[];
  keep?: string;
  back_to_defaults?: boolean;
}

/** The models of one row, or of the one step of the run. */
export interface ShownModels extends ShownList {
  title: string;
  goes_back?: boolean;
  by_step?: boolean;
}

/** An amount on the line of the past runs, where it is and with the words it has. */
export interface ShownOnLine {
  at: number;
  says: string;
}

/** The past runs on their line, from the one that used least. */
export interface ShownPastRuns {
  says: string;
  runs: ShownOnLine[];
  limit?: ShownOnLine;
  /** What the whole line stands for, in millionths of a dollar or in tokens. */
  of: number;
  /** What a screen reader says. */
  reader: string;
}

export type Step =
  | PersonStep
  | ListsStep
  | ShownStep
  // What the person does.
  | { step: "open" }
  | { step: "type"; field: string; text: string }
  | { step: "leave_field"; field: string }
  | { step: "choose"; field: string; value: string }
  | { step: "pick_workflow"; workflow: string }
  | { step: "open_models" }
  | { step: "enter_models"; row: string }
  | { step: "back_to_steps" }
  | { step: "choose_by_step" }
  | { step: "back_to_defaults" }
  | { step: "close_models" }
  | { step: "open_limit" }
  | { step: "decide"; gate: string; answer?: string | null }
  | { step: "ask_at_every_gate"; on: boolean }
  | { step: "start_from"; branch: string }
  | { step: "include_uncommitted"; on: boolean }
  | { step: "pick_recent"; request: string }
  | { step: "start" }
  | { step: "take_way_out"; label: string }
  | { step: "leave" }
  | { step: "come_back" }
  // What the daemon answers.
  | ({ step: "report" } & Verdict)
  | ({ step: "late_report" } & Verdict)
  | ({ step: "refuse_start" } & Verdict)
  | { step: "run_started"; warnings?: string[]; says?: string[] }
  // What the screen sent and shows.
  | ({ step: "preflight_sent" } & Sent)
  | ({ step: "start_sent" } & Sent)
  | { step: "nothing_sent" }
  | { step: "field_shows"; field: string; text: string }
  | { step: "field_says"; field: string; words?: string | null }
  | { step: "field_focused"; field: string }
  | { step: "way_out_focused"; label: string }
  | { step: "text_reads_as"; label?: string | null }
  | { step: "box_says"; words: string }
  | { step: "title_says"; words: string }
  | { step: "pills_show"; pills: ShownPill[] }
  | ({ step: "model_pill_shows" } & ShownModelPill)
  | ({ step: "step_models_show" } & ShownStepModels)
  | ({ step: "models_show" } & ShownModels)
  | { step: "models_open"; open: boolean }
  | { step: "limit_reads"; spoken: string }
  | ({ step: "limit_set_by" } & Partial<Record<Measure, string>>)
  | { step: "past_runs_show"; past?: ShownPastRuns | null }
  | {
      step: "low_plans_show";
      plans?: { says: string; resets_at?: number }[];
      text?: string | null;
    }
  | { step: "summary_says"; words: string }
  | { step: "stops_show"; stops: string[] }
  | { step: "warnings_show"; words: string[] }
  | { step: "notice_says"; words?: string | null }
  | { step: "ways_out"; labels: string[] }
  | { step: "recents_show"; runs: { request: string; workflow: string }[] }
  | { step: "start_says"; words: string }
  | { step: "screen_open"; open: boolean };

export interface ScriptCase {
  name: string;
  /** The rule it proves, in a sentence. */
  rule: string;
  lists?: CaseLists;
  steps: Step[];
}

interface Script {
  /** What `project.get` answers. Every request the screen sends names this project. */
  project: ProjectView;
  /** The moment every case happens at. */
  now: number;
  /** What `provider.models` answers, in the order the daemon gives the providers. */
  lists: ProviderModelsView[];
  /** The profiles every report lists, all of which launch unless a `Verdict` says otherwise. */
  agent_profiles: ExecutionAgentProfile[];
  /** What `run.list` answers. */
  recent_runs: RunView[];
  /** In the order `workflow.list` gives them; the first is the one a screen opens on. */
  workflows: {
    listed: WorkflowSummaryView;
    steps: ExecutionStep[];
    outline: RunOutline;
    /** What `workflow.usage` answers. An error while the script gives none. */
    usage?: WorkflowUsageView;
  }[];
  cases: ScriptCase[];
}

export const SCRIPT = readScript("new_run_script.json") as Script;

/** The base commit every report the script gives names. */
const BASE_SHA = "abc1234";

/** The issues the caller fixes by changing the request, which make a refusal `invalid`. */
const CALLER_ERRORS: ReadonlySet<PreflightIssueKind["code"]> = new Set([
  "workflow_not_found",
  "input_missing",
  "input_invalid",
  "override_invalid",
  "limit_invalid",
]);

/** What `workflow.list` answers. */
export function scriptSummaries(): WorkflowSummaryView[] {
  return SCRIPT.workflows.map((workflow) => workflow.listed);
}

/** What `provider.models` answers in a case that says `lists`, with `changes` on top of its own. */
export function scriptLists(
  lists?: CaseLists,
  changes?: Record<string, ListChange>,
): ProviderModelsView[] {
  return changedLists(SCRIPT.lists, SCRIPT.now, lists?.changes, changes);
}

/** What `workflow.usage` answers of `workflow`, when the script says. */
export function scriptUsage(workflow: string): WorkflowUsageView | null {
  return SCRIPT.workflows.find(({ listed }) => listed.name === workflow)?.usage ?? null;
}

/** The request the daemon receives when a screen sends exactly `sent`. */
export function requestOf(sent: Sent): RunRequest {
  const { workflow, ...held } = sent;
  return { workflow, project: SCRIPT.project.name, ...held } as RunRequest;
}

/** The report the daemon answers `run` with in `mode`, which a test can change as its own. */
export function reportOf(run: RunRequest, mode: PreflightMode, verdict: Verdict): PreflightReport {
  const listed = SCRIPT.workflows.find((candidate) => candidate.listed.name === run.workflow);
  const workflow = listed && structuredClone(listed);
  const steps = workflow?.steps ?? [];
  const issues = verdict.issues ?? [];
  return {
    mode,
    ok: issues.length === 0,
    workflow: run.workflow,
    base_sha: BASE_SHA,
    warnings: verdict.warnings ?? [],
    issues,
    project_initialized: true,
    inputs: workflow?.listed.inputs ?? [],
    execution: {
      steps,
      agent_profiles: steps.length > 0 ? reportedAgentProfiles(verdict) : [],
      providers: steps.length > 0 ? reportedProviders(verdict) : [],
      truncated: verdict.truncated ?? false,
      limit: verdict.limit ?? {},
      limit_from: verdict.limit_from ?? {},
      low_quotas: verdict.low_quotas ?? [],
    },
    ...(workflow ? { outline: workflow.outline } : {}),
  };
}

/**
 * The profiles a report lists. One on a provider that cannot launch cannot either, and neither does
 * one that falls back to it, which says so with the code of its own.
 */
function reportedAgentProfiles(verdict: Verdict): ExecutionAgentProfile[] {
  const blocked = (on?: { provider: string }): Blocked =>
    (on && verdict.cannot_launch?.[on.provider]) ?? {};
  return SCRIPT.agent_profiles
    .filter((profile) => !verdict.not_declared?.includes(profile.name))
    .map((profile) => {
      const stops: Blocked = { ...blocked(profile) };
      for (const entry of profile.fallback) {
        const next = blocked(
          entry.kind === "agent_profile"
            ? SCRIPT.agent_profiles.find((each) => each.name === entry.name)
            : entry,
        );
        for (const loads of ["run", "person"] as const) {
          const issue = next[loads];
          if (issue) {
            stops[loads] ??= {
              code: "fallback_cannot_launch",
              message: `its fallback cannot launch: ${issue.message}`,
              fix: issue.fix,
            };
          }
        }
      }
      const { stands_for = {} } = verdict;
      const model = profile.name in stands_for ? stands_for[profile.name] : profile.model;
      return { ...profile, model, blocked: stops };
    });
}

function reportedProviders(verdict: Verdict): ExecutionProvider[] {
  return SCRIPT.lists.map(({ provider, provider_name, cli }) => {
    const ago = verdict.ran_out_ms_ago?.[provider];
    return {
      id: provider,
      name: provider_name,
      cli,
      blocked: verdict.cannot_launch?.[provider] ?? {},
      out_of_quota_at: ago === undefined ? null : SCRIPT.now - ago,
    };
  });
}

/** The error the daemon refuses a start of `run` with: its launch report as data. */
export function refusalOf(run: RunRequest, verdict: Verdict): YuntaRpcError {
  const issues = verdict.issues ?? [];
  const leading = issues.find((issue) => issue.kind.code === "policy_denied") ?? issues[0];
  if (!leading) {
    throw new Error("a refusal has an issue");
  }
  return new YuntaRpcError({
    code: issues.some((issue) => CALLER_ERRORS.has(issue.kind.code)) ? "invalid" : "refused",
    rule: PREFLIGHT_REFUSAL_RULE,
    problem: leading.message,
    fix: leading.fix,
    data: reportOf(run, "launch", verdict),
  });
}
