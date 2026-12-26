// What the record of a run says: what it spent, its steps, its receipt and where it works, from the
// types of the protocol to words and data. No painting and no reads.
//
// `crates/render/src/run_window/record.rs` is its twin, which the terminal and the desktop read.
// `crates/testkit/data/run_words.json` holds what that one says of every recorded state of a run,
// and `runWords.test.ts` proves that this one says the same.

import { shortCommit } from "../../lib/format";
import type {
  AcceptedDeviation,
  DecisionSummaryView,
  Event,
  NodeFailureView,
  NodeRouteView,
  Receipt,
  RunTarget,
  RunView,
  SessionAccounting,
  SessionView,
  TaskView,
  ThreadEntry,
} from "../../protocol/generated";
import { baselineCents } from "../health/healthHistory";
import { grouped } from "../models/words";
import { stepState } from "./runView";
import type { TonedLine } from "./runWindow";

/** The sentences that take no data. */
export const SENTENCES = {
  uncertain: "A provider did not say what one of its turns spent, so the count can be higher.",
  output_counts_reasoning: "The output of a finished turn counts its reasoning too.",
  record:
    "The run’s own record, in order. The thread is drawn from it. Side chat questions never enter it.",
  verifying: "Verifying compares what it recorded with the history of the run up to that event.",
  no_receipt: "No receipt yet",
  receipt_comes: "The run issues one when it delivers.",
  no_events: "No events match these filters.",
} as const;

/** A name and what stands beside it. */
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

/** What the run spent, against its limit. `shows` is whether the policy lets a price show. */
export function usageFacts(run: RunView, shows: boolean | null): readonly RecordFact[] {
  const { weighted_tokens: spent, cap } = run.usage;
  const sum = (count: (counts: SessionAccounting) => number) =>
    run.sessions.reduce((total, { accounting }) => total + (accounting ? count(accounting) : 0), 0);
  const live = sum((counts) => counts.in_flight_weighted);
  const reserved = sum((counts) => counts.reserved_weighted ?? 0);
  const left = Math.max(0, cap - spent - live - reserved);
  const passed = run.tasks.filter(({ status }) => status === "passed").length;
  const reports = run.route.nodes
    .filter(({ in_walk }) => in_walk)
    .flatMap(({ review_roles }) => Object.values(review_roles ?? {}));
  const done = reports.filter(Boolean).length;
  return [
    ...fact("Weighted tokens", grouped(spent)),
    ...fact("Limit", cap > 0 ? `${grouped(cap)}, ${grouped(left)} left` : "None"),
    ...fact("In progress", live > 0 ? grouped(live) : null),
    ...fact("Reserved", reserved > 0 ? grouped(reserved) : null),
    ...fact("Cost", costSays(shows, spent)),
    ...fact("Tasks", run.tasks.length > 0 ? `${passed} of ${run.tasks.length} passed` : null),
    ...fact(
      "Review reports",
      reports.length > 0 ? `${done} of ${reports.length} on this candidate` : null,
    ),
  ];
}

/** The price of `tokens`. `shows` is `null` until the policy of this machine is read. */
export function costSays(shows: boolean | null, tokens: number): string {
  if (shows === null) return "Reading…";
  if (!shows) return "Not shown on this machine";
  if (tokens === 0) return "Nothing spent yet";
  const cents = Math.floor(baselineCents(tokens));
  const [dollars, rest] = [grouped(Math.floor(cents / 100)), String(cents % 100).padStart(2, "0")];
  return `About $${dollars}.${rest}, at $3 per million weighted tokens`;
}

/** What one session spent. */
export interface SessionCounts {
  readonly session: SessionView;
  readonly accounting: SessionAccounting;
  /** The task it was at, the reviewer it was, or its step. */
  readonly about: string;
  readonly marks: readonly string[];
  /** In the order of `COUNT_NAMES`. `null` is what the provider did not say. */
  readonly counts: readonly (number | null)[];
  readonly prompt: string;
}

const COUNTS: readonly (readonly [
  string,
  (counts: SessionAccounting, session: SessionView) => number | null | undefined,
])[] = [
  ["Visit", (_, { visit }) => visit],
  ["Turns", ({ turns }) => turns],
  ["Repairs", ({ repair_turns }) => repair_turns],
  ["Weighted", ({ tokens }) => tokens.weighted_tokens],
  ["In progress", ({ in_flight_weighted }) => in_flight_weighted],
  ["Reserved", ({ reserved_weighted }) => reserved_weighted ?? 0],
  ["New input", ({ tokens }) => tokens.uncached_input],
  ["Cache read", ({ tokens }) => tokens.cache_read],
  ["Cache write", ({ tokens }) => tokens.cache_write],
  ["Output", ({ tokens }) => tokens.output],
  ["Reasoning", ({ reasoning }) => reasoning],
  ["Tools", ({ tool_calls }) => tool_calls],
  ["Tool errors", ({ tool_errors }) => tool_errors],
];

export const COUNT_NAMES: readonly string[] = COUNTS.map(([name]) => name);

/** What each session of the run spent, in the order they started. */
export function sessionCounts({ sessions, head_commit: head }: RunView): readonly SessionCounts[] {
  return sessions.flatMap((session) => {
    const { accounting: counts } = session;
    if (!counts) return [];
    const reviewed = counts.reviewed_commit === head;
    return [
      {
        session,
        accounting: counts,
        about: counts.task ?? counts.review_role ?? session.node,
        marks: [...(reviewed ? ["reviewed"] : []), ...(counts.uncertain ? ["uncertain"] : [])],
        counts: COUNTS.map(([, count]) => count(counts, session) ?? null),
        prompt: promptSays(counts),
      },
    ];
  });
}

function promptSays({ prompt_bytes: bytes, prompt_parts: parts = {} }: SessionAccounting): string {
  const each = Object.entries(parts).map(([part, count]) => `${part} ${grouped(count)}`);
  return `Prompt ${grouped(bytes)} bytes${each.length > 0 ? `: ${each.join(", ")}` : ""}`;
}

// ---- Steps.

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

/** What a run may read. */
export function readsSay(target: RunTarget): string {
  const { read_paths: paths = [], knowledge_sources: knowledge = [], read_mode: mode } = target;
  const parts = [...paths, ...(knowledge.length > 0 ? [`knowledge: ${knowledge.join(", ")}`] : [])];
  if (!mode) return parts.join(", ");
  return `${parts.join(", ") || "The repository"} (${READ_MODES[mode]})`;
}

/** What a run may write. */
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
    default:
      return "visit" in body && typeof body.visit === "number" && body.visit > 1
        ? `${body.kind} visit ${body.visit}`
        : body.kind;
  }
}
