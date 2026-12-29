// What a piece of evidence says: the proof of a step, a finding, the round before, from the types of
// the protocol to words and data. No painting and no reads.
//
// `crates/render/src/run_window/evidence.rs` is its twin, which the terminal and the desktop read.
// `crates/testkit/data/run_words.json` holds what that one says of every recorded state of a run,
// and `runWords.test.ts` proves that this one says the same.

import { shortCommit } from "../../lib/format";
import { counted } from "../../lib/words";
import type {
  BaseCriterionView,
  BaseStatus,
  DecisionView,
  FindingView,
  NoteView,
  PartDiffState,
  Passage,
  PlanStep,
  RunPlan,
  TaskCriterion,
  ThreadEntry,
  ThreadEntryBody,
} from "../../protocol/generated";
import { type PlanEntry, stepsOf } from "./plan/card";
import { insideOf, placeLabel, printedSays, type TonedLine } from "./runWindow";

export type Step = Extract<ThreadEntryBody, { kind: "step" }>;
export type Decision = Extract<ThreadEntryBody, { kind: "decision" }>;
type Entries = readonly ThreadEntry[];
/** What was judged of the proofs of a plan, and the files that show it. */
type Judged = Pick<RunPlan, "base_criteria" | "proof_files">;

/** The sentences that take no data. */
export const SENTENCES = {
  nothing_before_this_round: "Nothing came before this round.",
  no_findings: "No reviewer found anything.",
  no_step: "This plan does not have the step.",
  no_plan: "No plan of this run has it.",
  no_change: "This run does not change the file.",
  no_lines: "It has no lines to show: only its name, its mode or its bytes changed.",
} as const;

/** What stands over each thing a plan opens beside its card, and over each part of a step. */
export const HEADINGS = {
  proofs: "How each change is checked",
  touches: "What it touches",
  sources: "Where this plan comes from",
  findings: "Findings",
  round: "The round before",
  changes: "What it changes",
  leaves: "What it leaves",
  risks: "What could go wrong here",
  choices: "Decided for this step",
  proof: "Its proof",
  invariants: "What it keeps true",
  scope: "Where it may write",
  uses: "What it is built on",
  shapes: "Shapes",
  notes: "For its agent",
  talk: "What its agent said",
  outside: "Outside",
  read: "Read",
  missed: "Could not read",
  planned_by: "Planned by",
} as const;

// ---- The proof of a step.

export interface Proves {
  readonly proves: string;
  /** The command that tells. */
  readonly how: string;
  /** What it gave before the work. `null` when nobody lists it. */
  readonly before: string | null;
}

export function provesOf({ id, criteria = [] }: PlanStep, judged: Judged): readonly Proves[] {
  const ofStep = judged.base_criteria.filter(({ task_id }) => task_id === id);
  return criteria.map((criterion, at) => {
    // The engine numbers the criteria of a step from one, after the id of the plan and the step.
    const base = ofStep.find(({ criterion_id }) => criterion_id.endsWith(`:c${at + 1}`));
    return {
      proves: criterion.proves,
      how: howOf(criterion),
      before: base ? baseSays(base) : null,
    };
  });
}

function howOf(criterion: TaskCriterion): string {
  if ("cmd" in criterion) return criterion.cmd;
  if ("run" in criterion) return criterion.run;
  return `no ${criterion.gone} in ${criterion.in}`;
}

// by hand: what a check gave before the work
const BEFORE_THE_WORK: Readonly<Record<BaseStatus, string>> = {
  pending: "Nobody has judged it yet",
  red: "Fails before the work",
  green: "Passes before the work",
  skipped: "Skipped before the work",
  no_result: "Gave no result before the work",
};

/** What a criterion gave before the work. */
export function baseSays({ base_status: status, is_guard }: BaseCriterionView): string {
  const says = BEFORE_THE_WORK[status];
  return is_guard ? `${says}, and it has to keep passing` : says;
}

/**
 * The files that show the proof of a step, once each, of the ones the run has. The ones no step
 * names can prove any step an agent builds that names none.
 */
export function proofFilesOf(step: PlanStep, read: Judged & Pick<RunPlan, "plan">): string[] {
  const own = proofsNamedBy(step, read);
  const others = new Set(read.plan.steps.flatMap((one) => proofsNamedBy(one, read)));
  const ofNobody = Object.keys(read.proof_files).filter((path) => !others.has(path));
  const paths = own.length > 0 || step.who ? own : ofNobody;
  return [...new Set(paths)].filter((path) => path in read.proof_files);
}

function proofsNamedBy({ id, criteria = [] }: PlanStep, judged: Judged): readonly string[] {
  return [
    ...criteria.flatMap((one) => ("proof" in one && one.proof) || []),
    ...judged.base_criteria.flatMap((one) => (one.task_id === id && one.proof_files) || []),
  ];
}

/** Who worked on a step of a plan, and whether somebody does now. */
export function workOn(
  { card, sessions }: PlanEntry,
  step: string,
): { readonly sessions: readonly string[]; readonly working: boolean } {
  const line = stepsOf(card.blocks).find((one) => one.step.id === step);
  return { sessions: sessions?.[step] ?? [], working: line?.state.kind === "running" };
}

// ---- What the reviewers found.

/** Every row of the thread, the ones that others hold too: these before the one that holds them. */
function everyRow(entries: Entries): readonly ThreadEntry[] {
  return entries.flatMap((entry) => [...insideOf(entry), entry]);
}

/** Every finding of the run as its last review left it: the open ones first. */
export function findingsOf(entries: Entries): readonly FindingView[] {
  const found = everyRow(entries).flatMap(({ body }) =>
    body.kind === "step" ? body.findings : [],
  );
  const all = [...new Map(found.map((one) => [one.id, one])).values()];
  return [...all.filter(({ settled }) => !settled), ...all.filter(({ settled }) => settled)];
}

/** Whether what is at `location` is of a step: it names the step, or a file the step touches. */
export function isAbout(
  location: string | null | undefined,
  { id, changes = [], scope = [] }: PlanStep,
): boolean {
  const at = location?.trim();
  if (!at) return false;
  const [, named] = /^(?:step|proof|proof_file|change):([^:/]+)(?:[:/].*)?$/.exec(at) ?? [];
  if (named !== undefined) return named === id;
  const { path } = linesAt(at);
  return at === id || changes.some((change) => change.at === path) || scope.includes(path);
}

/** A file a finding is in, and the lines of it when it names some. */
interface Place {
  readonly path: string;
  readonly lines: Passage | null;
}

function linesAt(location: string): Place {
  const [, path = location, from, to] = /^(.*?)(?::(\d+)(?:-(\d+))?)?$/.exec(location) ?? [];
  if (from === undefined) return { path, lines: null };
  const [one, other] = [Number(from), Number(to ?? from)];
  return { path, lines: { start: Math.min(one, other), end: Math.max(one, other) } };
}

/** Where a finding is, when it is in a file the run changed. */
export function placeIn(entries: Entries, { location }: FindingView): Place | null {
  if (!location) return null;
  const at = linesAt(location.trim());
  const changed = entries.some(
    ({ body }) => body.kind === "changes" && body.files.some(({ path }) => path === at.path),
  );
  return changed ? at : null;
}

/** What stands beside the severity of a finding. */
export function besideSays({ id, settled }: FindingView): string {
  return settled ? `${id} · settled` : id;
}

/** What a finding adds under what it says: the check it asks for and the answer it got. */
export function findingAdds({ proposed_criterion: check, answer }: FindingView): readonly string[] {
  return [
    ...(check ? [`It proposes to check: ${check}`] : []),
    ...(answer ? [`Answered: ${answer}`] : []),
  ];
}

// ---- The round before.

/** What was answered the last time a plan came to be read, and what came of it. */
export interface RoundBefore {
  /** The name of the option that was chosen. `null` when this decision no longer offers it. */
  readonly took: string | null;
  readonly text: string | null;
  readonly notes: readonly NoteBefore[];
  /** What moved since, one line each, and how much stands. */
  readonly moved: readonly string[];
}

export interface NoteBefore {
  /** The place it is on, with what came of that place. */
  readonly place: string;
  readonly words: string;
  readonly by: string;
  /** What each agent that read it said, or that none did. */
  readonly says: readonly TonedLine[];
}

const CAME_OF_IT: Readonly<Record<PartDiffState, string>> = {
  new: "new",
  changed: "changed",
  gone: "gone",
  stands: "stands as it was",
};

/** The round before the one `decision` asks about, with the titles that the plans of `entries` give. */
export function roundBefore(
  { menu, previous_round: before }: DecisionView,
  entries: Entries,
): RoundBefore | null {
  if (!before) return null;
  const parts = Object.entries(before.part_changes);
  const moved = parts.filter(([, state]) => state !== "stands");
  const stands = parts.length - moved.length;
  return {
    took: menu.find(({ option }) => option === before.option_taken)?.label ?? null,
    text: before.answer_text ?? null,
    notes: before.notes.map(noteBefore),
    moved: [
      ...moved.map(([part, state]) => `${titleOf(part, entries)} · ${CAME_OF_IT[state]}`),
      ...(stands > 0 ? [counted(stands, "more stands as it was", "more stand as they were")] : []),
    ],
  };
}

function noteBefore(note: NoteView): NoteBefore {
  const { author, text, state, answers = [], part, passage_status: status } = note;
  // A whole decision has no passage that changes: what its note got is said under it.
  const came = part.kind === "decision" || !status ? "" : ` · ${CAME_OF_IT[status]}`;
  return {
    place: `${placeLabel(note)}${came}`,
    words: text,
    by: author,
    says: [
      ...(state === "reached_no_session"
        ? [{ tone: "caution", text: "No agent read it." } as const]
        : []),
      ...answers.map(({ followed, commit, text: said, work_not_kept: lost }): TonedLine => {
        const verdict = followed ? "Followed" : "Not followed";
        const at = commit ? ` in ${shortCommit(commit)}` : "";
        const end = lost ? " Its work was not kept." : "";
        return { tone: followed ? "plain" : "caution", text: `${verdict}${at}: ${said}${end}` };
      }),
    ],
  };
}

/** `step:cap` by the title its card gives it, which the last plan that has it says. */
function titleOf(part: string, entries: Entries): string {
  const plans = entries.toReversed().flatMap(({ body }) => (body.kind === "plan" ? [body] : []));
  const steps = plans.flatMap(({ card }) => stepsOf(card.blocks));
  const named = steps.find(({ step }) => part === `step:${step.id}`);
  return named?.title.text ?? part.replace(":", " ").replaceAll("_", " ");
}

// ---- What a step and a file say.

/** What stands in a step that has nothing inside. */
export function emptySays({ does, state }: Pick<Step, "does" | "state">): string {
  if (state.kind === "running") {
    return does === "agent" ? "Its agent is starting." : "Nothing printed yet.";
  }
  return does === "agent" ? "Its agent said nothing." : printedSays(null);
}

/** How much of a change is not in sight. */
export function cutSays(cut: number): string {
  const more = counted(cut, "more line is", "more lines are");
  return `${more} left out. Read the whole file in the run’s branch.`;
}

/** How to go on after a failure that waits to be answered, and where to try it for free. */
export function recoverySays({ decision_kind: about, state }: Decision): readonly string[] {
  if (about !== "failure" || state.kind !== "open") return [];
  return [
    "To change the code, answer with what should change, or stop the run and start over.",
    "`yunta practice --failure` practices it in a project of its own, with no provider.",
  ];
}
