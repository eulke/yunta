// What a piece of evidence says: the plan, a task, a finding, the round before, from the types of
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
  RunPlan,
  TaskItem,
  ThreadEntry,
  ThreadEntryBody,
  ThreadTask,
} from "../../protocol/generated";
import { insideOf, placeLabel, printedSays, type TonedLine } from "./runWindow";

export type Plan = Extract<ThreadEntryBody, { kind: "plan" }>;
export type Step = Extract<ThreadEntryBody, { kind: "step" }>;
export type Decision = Extract<ThreadEntryBody, { kind: "decision" }>;
type Entries = readonly ThreadEntry[];
/** What was judged of the proofs of a plan, and the files that show it. */
type Judged = Pick<RunPlan, "base_criteria" | "proof_files">;

/** The sentences that take no data. */
export const SENTENCES = {
  nothing_before_this_round: "Nothing came before this round.",
  no_findings: "No reviewer found anything.",
  no_task: "This plan does not have the task.",
  no_plan: "No plan of this run has it.",
  no_change: "This run does not change the file.",
  no_lines: "It has no lines to show: only its name, its mode or its bytes changed.",
} as const;

// ---- A plan.

/** Who wrote the plan `document`: the last visit of its step that began before it was there. */
export function preparedBy(entries: Entries, document: string): string | null {
  const shown = entries.findLast(({ body }) => body.kind === "plan" && body.document === document);
  if (shown?.body.kind !== "plan") return null;
  const { node } = shown.body;
  // A visit can be inside the row of a later one, so its place says nothing of when it was.
  const wrote = everyRow(entries).flatMap(({ at, body }) =>
    body.kind === "step" && body.node === node && at <= shown.at ? [body] : [],
  );
  return wrote.toSorted((one, other) => one.visit - other.visit).at(-1)?.by ?? null;
}

/** Every row of the thread, the ones that others hold too: these before the one that holds them. */
function everyRow(entries: Entries): readonly ThreadEntry[] {
  return entries.flatMap((entry) => [...insideOf(entry), entry]);
}

/** What a plan says besides its tasks, for the last row of its card. `null` when it says nothing. */
export function restSays({ plan }: Pick<RunPlan, "plan">): string | null {
  const { design, description, risks = [], out_of_scope: left = [] } = plan;
  const says = [
    ...(design || description ? ["How it works"] : []),
    ...(risks.length > 0 ? [counted(risks.length, "risk", "risks")] : []),
    ...(left.length > 0 ? [`${left.length} left out`] : []),
  ];
  return says.length > 0 ? says.join(" · ") : null;
}

export function proofsSay({ plan: { tasks }, base_criteria: judged }: RunPlan): string {
  const proven = tasks.filter(({ criteria, unproven }) => criteria.length > 0 && !unproven).length;
  const says = `${proven} of ${counted(tasks.length, "task has", "tasks have")} a proof.`;
  const known = [
    ["red", "fails before the work", "fail before the work"],
    ["green", "passes before it", "pass before it"],
    ["pending", "waits for somebody to judge it", "wait for somebody to judge them"],
  ] as const;
  const told = known.flatMap(([status, one, many]) => {
    const some = judged.filter(({ base_status }) => base_status === status).length;
    return some > 0 ? [counted(some, one, many)] : [];
  });
  return told.length > 0 ? `${says} Of their checks, ${told.join(", ")}.` : says;
}

// ---- A task.

export function proofSays({ proof, commit }: ThreadTask): string {
  switch (proof) {
    case "no proof":
      return "It has no proof. Nothing but a reader can tell whether it is done.";
    case "with a proof":
      return "Nobody has judged its proof yet. The task closes when it passes.";
    case "proof fails today":
      return "Its proof fails today. The task closes when it passes.";
    case "proof passes":
      return `Its proof passes${commit ? ` since commit ${shortCommit(commit)}` : ""}.`;
    case "proof fails":
      return `Its proof fails${commit ? `, at commit ${shortCommit(commit)}` : ""}.`;
  }
}

export interface Proves {
  readonly proves: string;
  /** The command that tells. */
  readonly how: string;
  /** What it gave before the work. `null` when nobody lists it. */
  readonly before: string | null;
}

export function provesOf({ id, criteria }: TaskItem, judged: Judged): readonly Proves[] {
  const ofTask = judged.base_criteria.filter(({ task_id }) => task_id === id);
  return criteria.map((criterion, at) => {
    // The engine numbers the criteria of a task from one, after the id of the plan and the task.
    const base = ofTask.find(({ criterion_id }) => criterion_id.endsWith(`:c${at + 1}`));
    return {
      proves: criterion.proves,
      how: howOf(criterion),
      before: base ? baseSays(base) : null,
    };
  });
}

function howOf(criterion: TaskItem["criteria"][number]): string {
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

/** The files that show the proof of `task`, once each, of the ones the run has. */
export function proofFilesOf({ id, criteria }: TaskItem, judged: Judged): readonly string[] {
  const paths = [
    ...criteria.flatMap((one) => ("proof" in one && one.proof) || []),
    ...judged.base_criteria.flatMap((one) => (one.task_id === id && one.proof_files) || []),
  ];
  return [...new Set(paths)].filter((path) => path in judged.proof_files);
}

/** What `task` waits for, by the title its plan gives each. */
export function waitsFor({ depends_on: waits = [] }: TaskItem, { plan }: Pick<RunPlan, "plan">) {
  return waits.map((one) => plan.tasks.find(({ id }) => id === one)?.title ?? one);
}

// ---- What the reviewers found.

/** Every finding of the run as its last review left it: the open ones first. */
export function findingsOf(entries: Entries): readonly FindingView[] {
  const found = everyRow(entries).flatMap(({ body }) =>
    body.kind === "step" ? body.findings : [],
  );
  const all = [...new Map(found.map((one) => [one.id, one])).values()];
  return [...all.filter(({ settled }) => !settled), ...all.filter(({ settled }) => settled)];
}

/** Whether what is at `location` is of `task`: it names the task, or a file the task touches. */
export function isAbout(
  location: string | null | undefined,
  { id, changes = [], scope }: TaskItem,
): boolean {
  const at = location?.trim();
  if (!at) return false;
  const [, named] = /^(?:task|proof|proof_file|change):([^:/]+)(?:[:/].*)?$/.exec(at) ?? [];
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

/** `task:cap` by the title its card gives it, which the last plan that has it says. */
function titleOf(part: string, entries: Entries): string {
  const plans = entries.toReversed().flatMap(({ body }) => (body.kind === "plan" ? [body] : []));
  const named = plans.flatMap(({ tasks }) => tasks).find(({ id }) => part === `task:${id}`);
  return named?.title ?? part.replace(":", " ").replaceAll("_", " ");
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
