// What the record of a run says: what each session used, its steps, its receipt and where it works, from the
// types of the protocol to words and data. No painting and no reads.
//
// `crates/render/src/run_window/record.rs` is its twin, which the terminal and the desktop read.
// `crates/testkit/data/run_words.json` holds what that one says of every recorded state of a run,
// and `runWords.test.ts` proves that this one says the same.

import { microsOf, shortCommit } from "../../lib/format";
import type {
  AcceptedDeviation,
  DecisionSummaryView,
  Event,
  NodeFailureView,
  NodeRouteView,
  Receipt,
  RunTarget,
  RunView,
  SessionView,
  TaskView,
  ThreadEntry,
} from "../../protocol/generated";
import { alone, figureOf, plainFigure } from "../models/relay";
import { grouped } from "../models/words";
import { stepState } from "./runView";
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

export interface RecordFact {
  readonly name: string;
  readonly value: string;
  /** A commit, a branch or an id, which reads as code. */
  readonly code: boolean;
}

function fact(name: string, value: string | null | undefined, code = false): RecordFact[] {
  return value ? [{ name, value, code }] : [];
}

// ---- Usage.

/**
 * The rows `By session` starts with: what cost most is in the first ones, and all of them push the
 * rest of the record away.
 */
export const SESSIONS_SHOWN = 5;

export interface SessionUse {
  readonly session: SessionView;
  /** The task it was at, the reviewer it was, or its step. */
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

/**
 * How far the run is, over its steps: the tasks that passed, and the reviews of the commit it is at.
 */
export function stepsFacts({ tasks, route: { nodes } }: RunView): readonly RecordFact[] {
  const passed = tasks.filter(({ status }) => status === "passed").length;
  const reports = nodes
    .filter(({ in_walk }) => in_walk)
    .flatMap(({ review_roles }) => Object.values(review_roles ?? {}));
  const done = reports.filter(Boolean).length;
  return [
    ...fact("Tasks", tasks.length > 0 ? `${passed} of ${tasks.length} passed` : null),
    ...fact(
      "Review reports",
      reports.length > 0 ? `${done} of ${reports.length} on this candidate` : null,
    ),
  ];
}

/** The steps as the rail of the window has them, and after them the ones it leaves out. */
export function stepsInOrder({ route: { nodes, stops = [] } }: RunView): readonly NodeRouteView[] {
  const order = ({ path }: NodeRouteView) => {
    const at = stops.findIndex(({ node }) => node === path);
    return at < 0 ? stops.length : at;
  };
  return nodes.toSorted((one, other) => order(one) - order(other));
}

/** How a step stands, how many times the run came to it, and why the run left it out. */
export function stepSays(run: RunView, { path, visits, excluded_reason: why }: NodeRouteView) {
  return [
    stepState(run, path),
    ...(visits > 1 ? [`${visits} visits`] : []),
    ...(why ? [why] : []),
  ].join(" · ");
}

/** When the run came to the step at `path`, when it came more than once. */
export function visitsSay(path: string, events: readonly Event[]): string {
  const began = events.flatMap(({ seq, body }) =>
    body.kind === "node_started" && body.node === path
      ? [`Visit ${body.visit} at event ${seq}`]
      : [],
  );
  return began.length > 1 ? began.join(" · ") : "";
}

/** After what a decision came to, where the record of the run has it. */
export function decidedAt(decision: string, events: readonly Event[]): string {
  const resolved = events.find(
    ({ body }) => body.kind === "decision_resolved" && body.decision === decision,
  );
  return resolved ? ` at event ${resolved.seq}` : "";
}

/**
 * What a decision of a step came to, by the name of the option as the thread says it. A thread that
 * is not read yet, or is older than the run, cannot tell.
 */
export function decisionCame(
  { id, open }: DecisionSummaryView,
  entries: readonly ThreadEntry[],
): string {
  if (open) return "Open decision";
  const [state] = entries.flatMap(({ body }) =>
    body.kind === "decision" && body.decision === id ? [body.state] : [],
  );
  switch (state?.kind) {
    case "answered":
      return `Decided: ${state.answer}`;
    case "closed":
      return "Decided: closed";
    default:
      return "Decided";
  }
}

/** A task under its title: `overflow · passed · 8b3e2f2`. */
export function taskSays({ id, status, commit }: TaskView): string {
  return [id, status, ...(commit ? [shortCommit(commit)] : [])].join(" · ");
}

/** An attempt that failed, without its time, which each screen tells by its own clock. */
export function failedAttempt({ node, visit, kind, exit_code: exit }: NodeFailureView): {
  readonly title: string;
  readonly says: string;
} {
  return {
    title: `${node} · attempt ${visit}`,
    says: `${kind.replaceAll("_", " ")}${exit == null ? "" : ` · exit ${exit}`}`,
  };
}

// ---- The receipt.

/** How a receipt stands on this machine. */
export type ReceiptStanding = "not_verified" | "checking" | "verified" | "unavailable" | "failed";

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
  const decides = run.decisions.some(({ open, can_resolve: can }) => open && can !== false);
  return [
    ...fact("Project", target?.project_id ?? run.project),
    ...fact("Workspace", target?.workspace),
    ...fact("Repository", target?.repository ?? target?.repository_id),
    ...fact("Work item", target?.work_item),
    ...fact("Workflow", run.workflow),
    ...fact("Branch", run.branch, true),
    ...fact("Base", run.base_sha, true),
    ...fact("Commit", run.head_commit, true),
    ...fact("Run", run.id, true),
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
