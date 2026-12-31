// What the record of a run says: what each session used, its steps, its receipt and where it works, from the
// types of the protocol to words and data. No painting and no reads.
//
// `crates/render/src/run_window/record.rs` is its twin, which the terminal and the desktop read.
// `crates/testkit/data/run_words.json` holds what that one says of every recorded state of a run,
// and `runWords.test.ts` proves that this one says the same.

import { type Breakdown, breakdownOf, type Noun, STEPS, totalOf } from "../../lib/breakdown";
import { microsOf, shortCommit } from "../../lib/format";
import { answererOf, markedAs, markWord, type SCREEN_MARKS } from "../../lib/marks";
import { grouped } from "../../lib/words";
import type {
  AcceptedDeviation,
  DecisionSummaryView,
  Event,
  NodeRouteView,
  Receipt,
  RunTarget,
  RunThread,
  RunView,
  SessionView,
  TaskView,
  ThreadEntry,
  VisitLine,
} from "../../protocol/generated";
import { alone, figureOf, plainFigure } from "../models/relay";
import { capital } from "../models/words";
import { stepStands, taskStands, tasksOf } from "./runView";
import type { TonedLine } from "./runWindow";
import { partsOf, TOKEN_KINDS, type TokenKind, UNCERTAIN, usedBy, usedSays } from "./usageWords";

/** The sentences that take no data. */
export const SENTENCES = {
  uncertain: UNCERTAIN,
  nothing_used: "This run used nothing yet.",
  output_counts_reasoning: "The output of a finished turn counts its reasoning too.",
  record:
    "The run’s own record, in order. The thread is drawn from it. Side chat questions never enter it.",
  verifying: "Verifying compares what it recorded with the history of the run up to that event.",
  no_receipt: "No receipt yet",
  receipt_comes: "The run issues one when it delivers.",
  no_events: "No events match these filters.",
} as const;

export type RecordFact = { readonly name: string } & (
  | { readonly words: string }
  /** A commit, a branch or an id, which reads as code. */
  | { readonly code: string }
  /** A total that fills up: `✓ 2/3`. */
  | { readonly filled: Breakdown; readonly noun: Noun }
);

function fact(name: string, words: string | null | undefined): RecordFact[] {
  return words ? [{ name, words }] : [];
}

function codeFact(name: string, code: string | null | undefined): RecordFact[] {
  return code ? [{ name, code }] : [];
}

function filledFact(name: string, filled: Breakdown, noun: Noun): RecordFact[] {
  return totalOf(filled) > 0 ? [{ name, filled, noun }] : [];
}

// ---- Usage.

/**
 * The rows `By session` starts with: what cost most is in the first ones, and all of them push the
 * rest of the record away.
 */
export const SESSIONS_SHOWN = 5;

export interface SessionUse {
  readonly session: SessionView;
  /** The step of the plan it was at, the reviewer it was, or its step of the workflow. */
  readonly about: string;
  /** What tells it from the others: `reviewed`, `uncertain`. */
  readonly marks: readonly string[];
  /** `$2.48`, or its tokens where they have no price. `null` when it used nothing. */
  readonly cost: string | null;
  /**
   * How many tokens of each kind its turns used. `null` is what nobody said: the turn under way
   * says its kinds when it ends.
   */
  readonly counts: Readonly<Record<TokenKind, number | null>>;
  /** `overflow · Opus 5.6 · High · visit 1 · reviewed`. */
  readonly title: string;
  /**
   * What its row opens, a line each: its amounts, every kind of token to the last one, what it did,
   * and the text it was given.
   */
  readonly lines: readonly string[];
}

/**
 * What each session of the run used, the one that cost most first. One that counted nothing is left
 * out. A screen starts with `SESSIONS_SHOWN` of them, and `showAll` is the button that brings the
 * rest.
 */
export function bySession({ sessions, head_commit: head }: RunView): readonly SessionUse[] {
  const used = (session: SessionView) => usedBy(session) ?? { cost: "0", tokens: 0 };
  return sessions
    .toSorted((one, other) => {
      const [a, b] = [used(one), used(other)];
      return microsOf(b.cost) - microsOf(a.cost) || b.tokens - a.tokens;
    })
    .flatMap((session) => useOf(session, head));
}

/** `Show all 28`, when there are more sessions than the ones shown first. */
export function showAll(sessions: number): string | null {
  return sessions > SESSIONS_SHOWN ? `Show all ${grouped(sessions)}` : null;
}

function useOf(session: SessionView, head: string): SessionUse[] {
  const { accounting, node, visit } = session;
  if (!accounting) return [];
  const { meter, tokens, reasoning, prompt_bytes: bytes, prompt_parts: parts = {} } = accounting;
  const used = usedBy(session);
  const cost = used && (used.tokens > 0 || microsOf(used.cost) > 0) ? usedSays(used) : null;
  const isAnOpenTurn = cost !== null && TOKEN_KINDS.every(({ tokens: of }) => of(tokens) === 0);
  const counts = TOKEN_KINDS.map(
    ({ kind, name, tokens: of }) => [kind, name, isAnOpenTurn ? null : of(tokens)] as const,
  );
  const about = accounting.task ?? accounting.review_role ?? node;
  const marks = [
    ...(accounting.reviewed_commit === head ? ["reviewed"] : []),
    ...(accounting.uncertain ? ["uncertain"] : []),
  ];
  const amounts = meter ? partsOf(meter).map(({ name, says }) => [name, says] as const) : [];
  const read = Object.entries(parts).map(([part, count]) => `${part} ${grouped(count)}`);
  return [
    {
      session,
      about,
      marks,
      cost,
      counts: Object.fromEntries(counts.map(([kind, , count]) => [kind, count])) as Record<
        TokenKind,
        number | null
      >,
      title: [about, plainFigure(figureOf(alone(session))), `visit ${visit}`, ...marks].join(" · "),
      lines: [
        ...(amounts.length > 0 ? [inALine(amounts)] : []),
        inALine([
          ...counts.map(([, name, count]) => [name, countSays(count)] as const),
          ["Reasoning", countSays(reasoning)],
        ]),
        inALine([
          ["Turns", grouped(accounting.turns)],
          ["Repairs", grouped(accounting.repair_turns)],
          ["Tools", grouped(accounting.tool_calls)],
          ["Tool errors", grouped(accounting.tool_errors)],
        ]),
        `Prompt ${grouped(bytes)} bytes${read.length > 0 ? `: ${read.join(", ")}` : ""}`,
      ],
    },
  ];
}

function countSays(count: number | null | undefined): string {
  return count == null ? "not reported" : grouped(count);
}

function inALine(named: readonly (readonly [string, string])[]): string {
  return named
    .map(([name, value], at) => `${at === 0 ? name : name.toLowerCase()} ${value}`)
    .join(" · ");
}

// ---- Steps.

/** Over the steps of the run's plans, before how many of them are done. The record has the steps of
 *  the workflow under `Steps`. */
export const PLAN_STEPS = "Steps of the plan";

/** How far the run is, over its steps: the steps of its plans that are done, and the reports that
 *  the reviewers owe on the commit it is at. */
export function stepsFacts(run: RunView): readonly RecordFact[] {
  return [
    ...filledFact(PLAN_STEPS, tasksOf(run), STEPS),
    ...filledFact("Review reports", reviewReportsOf(run), ["review report", "review reports"]),
  ];
}

function reviewReportsOf({ route }: RunView): Breakdown {
  const reports = route.nodes
    .filter(({ in_walk }) => in_walk)
    .flatMap(({ review_roles }) => Object.values(review_roles ?? {}));
  return breakdownOf(reports.map((by) => markedAs(by ? "done" : "not_started")));
}

/** The steps as the rail of the window has them, and after them the ones it leaves out. */
export function stepsInOrder({ route: { nodes, stops = [] } }: RunView): readonly NodeRouteView[] {
  const order = ({ path }: NodeRouteView) => {
    const at = stops.findIndex(({ node }) => node === path);
    return at < 0 ? stops.length : at;
  };
  return nodes.toSorted((one, other) => order(one) - order(other));
}

/** How a step stands, and why when the run did not enter it: `done`, `not needed · the plan has no
 *  docs`. */
export function stepSays(run: RunView, { path, standing, excluded_reason: why }: NodeRouteView) {
  const { word } = stepStands(run, path, standing);
  return why ? `${word} · ${why}` : word;
}

/** The visits of a step that tell more than how it stands: all of them once the run came to it
 *  again, and a single one that failed, which has its exit code. */
export function visitsOf(
  { visits }: Pick<RunThread, "visits">,
  step: string,
): readonly VisitLine[] {
  const ofTheStep = visits?.find(
    ({ target }) => (target.kind === "step" || target.kind === "check") && target.node === step,
  );
  const [first, ...rest] = ofTheStep?.visits ?? [];
  if (!first) return [];
  const isWorthALine = rest.length > 0 || markWord(first.mark) === markWord("failed");
  return isWorthALine ? [first, ...rest] : [];
}

/** `at event 91`. */
export function atEvent(seq: number): string {
  return `at event ${seq}`;
}

/** After what a decision came to, where the record of the run has it. */
export function decidedAt(decision: string, events: readonly Event[]): string {
  const resolved = events.find(
    ({ body }) => body.kind === "decision_resolved" && body.decision === decision,
  );
  return resolved ? ` ${atEvent(resolved.seq)}` : "";
}

/**
 * What a decision of a step came to, as the thread says it, or what one that is open asks. One that
 * the thread does not have, not read yet or older than the run, can tell neither.
 */
export function decisionCame(
  { id, open, can_resolve }: DecisionSummaryView,
  entries: readonly ThreadEntry[],
): string {
  const [told] = entries.flatMap(({ body }) =>
    body.kind === "decision" && body.decision === id ? [body] : [],
  );
  if (open) return told?.question ?? capital(markWord("needs_you", answererOf(can_resolve)));
  const { state } = told ?? {};
  // by hand: what was answered
  switch (state?.kind) {
    case "answered":
      return `Decided: ${state.answer}`;
    case "closed":
      return "Decided: closed";
    default:
      return "Decided";
  }
}

/** A step of a plan under its title: `overflow · done · 8b3e2f2`. */
export function taskSays(run: RunView, { id, state, commit }: TaskView): string {
  const { word } = taskStands(run, state);
  return [id, word, ...(commit ? [shortCommit(commit)] : [])].join(" · ");
}

// ---- The receipt.

/** How a receipt stands on this machine. */
export type ReceiptStanding = keyof typeof SCREEN_MARKS.ReceiptStanding;

// by hand: the title of a card, whose subject is the receipt
const RECEIPT_SAYS: Readonly<Record<ReceiptStanding, string>> = {
  not_verified: "Not verified on this machine yet",
  checking: "Verifying the receipt…",
  verified: "Verified receipt",
  unavailable: "Could not verify the receipt",
  failed: "The receipt does not verify",
};

export function receiptSays(standing: ReceiptStanding): string {
  return RECEIPT_SAYS[standing];
}

/** What a receipt covers: the commit it delivers, and how far it reads the record of the run. */
export function receiptCovers({ delivered_commit: commit, through }: Receipt): string {
  return `${commit ? `Commit ${commit} · ` : ""}through event ${through}`;
}

/** What a person let pass without its evidence: the step, the criterion, why, and who. */
export function acceptedSays(accepted: AcceptedDeviation): string {
  const { node, criterion, reason, accepted_by: by } = accepted;
  return [node, criterion, reason, by].join(" · ");
}

/** What to do about a receipt that does not stand. */
export function receiptExplains(standing: ReceiptStanding): readonly TonedLine[] {
  switch (standing) {
    case "failed":
      return [{ tone: "bad", text: KEEP_AS_UNVERIFIED }];
    case "unavailable":
      return [{ tone: "plain", text: "Check the connection and verify it again." }];
    default:
      return [];
  }
}

const KEEP_AS_UNVERIFIED =
  "Keep it as unverified. A change of the format of the events also breaks the match, so compare what it recorded, and the version that issued it, before you conclude anything.";

/** What `Copy diagnostic` copies: the run, and each reason on a line of its own. */
export function diagnosticOf({ id }: RunView, reasons: readonly string[]): string {
  return [`Run ${id} · receipt`, ...reasons].join("\n");
}

// ---- Details.

/** Where the run works, what it may touch, and what the reader can do with it. */
export function detailsFacts(run: RunView, onlyReads: boolean): readonly RecordFact[] {
  const { target } = run;
  const decides = run.decisions.some(
    ({ open, kind, can_resolve: can }) => open && kind !== "pull_request" && can !== false,
  );
  return [
    ...fact("Project", target?.project_id ?? run.project),
    ...fact("Workspace", target?.workspace),
    ...fact("Repository", target?.repository ?? target?.repository_id),
    ...fact("Work item", target?.work_item),
    ...fact("Workflow", run.workflow),
    ...codeFact("Branch", run.branch),
    ...codeFact("Base", run.base_sha),
    ...codeFact("Commit", run.head_commit),
    ...codeFact("Run", run.id),
    ...fact("Revision", String(run.revision)),
    ...fact("Control", onlyReads ? "You can read this run" : "You can control this run"),
    ...fact(
      "Decisions",
      decides && !onlyReads
        ? "You can answer the ones that wait"
        : "An approver of the project signs them",
    ),
    ...fact("Reads", target && readsSay(target)),
    ...fact("Writes", target && writesSay(target)),
  ];
}

// by hand: what a run may read, which is no state of anything
const READ_MODES = {
  open: "open",
  "private-home": "private home",
  allowlist: "allowlist",
} as const;

export function readsSay(target: RunTarget): string {
  const { read_paths: paths = [], knowledge_sources: knowledge = [], read_mode: mode } = target;
  const parts = [...paths, ...(knowledge.length > 0 ? [`knowledge: ${knowledge.join(", ")}`] : [])];
  if (!mode) return parts.join(", ");
  return `${parts.join(", ") || "The repository"} (${READ_MODES[mode]})`;
}

export function writesSay({ writable_paths: paths, dynamic_scope: dynamic }: RunTarget): string {
  if (paths.length === 0) return dynamic ? "Chosen as it runs" : "Nothing";
  return `${paths.join(", ")}${dynamic ? ", and paths chosen as it runs" : ""}`;
}

// ---- Events.

/** The kind of an event, with what tells one from another of the same kind. */
export function eventSays({ body }: Event): string {
  switch (body.kind) {
    case "decision_resolved":
      return `${body.kind} ${body.option}`;
    case "node_routed":
      return `${body.kind} ${body.from} → ${body.to}`;
    case "run_finished":
      return `${body.kind} ${body.outcome}`;
    case "session_model_resolved":
      return `${body.kind} ${body.model_name}`;
    default:
      return "visit" in body && typeof body.visit === "number" && body.visit > 1
        ? `${body.kind} visit ${body.visit}`
        : body.kind;
  }
}
