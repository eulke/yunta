// The New run screen's script, `crates/testkit/data/new_run_script.json`, read for the suites that
// run it: a project, the workflows and models it offers, and the cases every New run screen runs.
// `yunta_testkit::new_run` reads the same file for the Rust suites and says what each step means.
//
// Not a fake daemon: nothing here judges a value. Each report a case gives is one the engine gives
// for what the screen sent, in the engine's own words.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { YuntaRpcError } from "../../protocol/client";
import {
  type ExecutionRunner,
  type ExecutionStep,
  PREFLIGHT_REFUSAL_RULE,
  type PreflightIssue,
  type PreflightIssueKind,
  type PreflightMode,
  type PreflightReport,
  type ProjectView,
  type RunOutline,
  type RunRequest,
  type RunView,
  type WorkflowSummaryView,
} from "../../protocol/generated";
import type { PillState } from "./newRun";

/** The field name a step uses for the text of the run. */
export const REQUEST_FIELD = "request";

/** What the daemon says of a request. */
export interface Verdict {
  /** What stops it: none when it can start. */
  issues?: PreflightIssue[];
  /** The runners that cannot launch, each with why under the `loads` of a step. */
  cannot_launch?: Record<string, NonNullable<ExecutionRunner["blocked"]>>;
  /** The runners the configuration does not declare, which leaves them out of the choices. */
  not_declared?: string[];
  /** The runners whose provider ran out of quota lately, each with what is said of it. */
  ran_out?: Record<string, string>;
  /** The run has more steps than the report lists. */
  truncated?: boolean;
  warnings?: string[];
}

/** Every value a request carries. One a step leaves out is one the request does not hold. */
export interface Sent {
  workflow: string;
  request?: string;
  inputs?: Record<string, string>;
  runners?: Record<string, string>;
  gates?: Record<string, string>;
  ask_always?: boolean;
  base?: string;
  with_changes?: boolean;
}

export interface ShownPill {
  name: string;
  label: string;
  state: PillState;
}

export type Step =
  // What the person does.
  | { step: "open" }
  | { step: "type"; field: string; text: string }
  | { step: "leave_field"; field: string }
  | { step: "choose"; field: string; value: string }
  | { step: "pick_workflow"; workflow: string }
  | { step: "pick_model"; path?: string | null; runner?: string | null }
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
  | { step: "run_started" }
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
  steps: Step[];
}

interface Script {
  /** What `project.get` answers. Every request the screen sends names this project. */
  project: ProjectView;
  /** The models every report offers, all of which launch unless a `Verdict` says otherwise. */
  models: ExecutionRunner[];
  /** What `run.list` answers. */
  recent_runs: RunView[];
  /** In the order `workflow.list` gives them; the first is the one a screen opens on. */
  workflows: { listed: WorkflowSummaryView; steps: ExecutionStep[]; outline: RunOutline }[];
  cases: ScriptCase[];
}

export const SCRIPT = JSON.parse(
  readFileSync(
    join(
      dirname(fileURLToPath(import.meta.url)),
      "../../../../crates/testkit/data/new_run_script.json",
    ),
    "utf8",
  ),
) as Script;

/** The base commit every report the script gives names. */
const BASE_SHA = "abc1234";

/** The issues the caller fixes by changing the request, which make a refusal `invalid`. */
const CALLER_ERRORS: ReadonlySet<PreflightIssueKind["code"]> = new Set([
  "workflow_not_found",
  "input_missing",
  "input_invalid",
  "override_invalid",
]);

/** What `workflow.list` answers. */
export function scriptSummaries(): WorkflowSummaryView[] {
  return SCRIPT.workflows.map((workflow) => workflow.listed);
}

/** The request the daemon receives when a screen sends exactly `sent`. */
export function requestOf(sent: Sent): RunRequest {
  const { workflow, ...held } = sent;
  return { workflow, project: SCRIPT.project.name, ...held } as RunRequest;
}

/** The report the daemon answers `run` with in `mode`, with the models `run` picks. */
export function reportOf(run: RunRequest, mode: PreflightMode, verdict: Verdict): PreflightReport {
  const workflow = SCRIPT.workflows.find((candidate) => candidate.listed.name === run.workflow);
  const steps = (workflow?.steps ?? []).map((step) => {
    const picked = run.runners?.[step.path];
    return picked ? { ...step, replaces: step.runners, runners: [picked] } : step;
  });
  const declared = SCRIPT.models.filter((model) => !verdict.not_declared?.includes(model.name));
  const choices = declared.map((model) => {
    const blocked = verdict.cannot_launch?.[model.name];
    const warning = verdict.ran_out?.[model.name];
    return { ...model, ...(blocked ? { blocked } : {}), ...(warning ? { warning } : {}) };
  });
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
      choices: steps.length > 0 ? choices : [],
      truncated: verdict.truncated ?? false,
    },
    ...(workflow ? { outline: workflow.outline } : {}),
  };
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
    fix: leading.fix,
    data: reportOf(run, "launch", verdict),
  });
}
