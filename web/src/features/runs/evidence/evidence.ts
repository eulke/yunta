import type { Passage, ReferenceTarget, RunThread, ThreadEntry } from "../../../protocol/generated";

export const RECORD_SECTIONS = ["events", "receipt", "usage", "steps", "details"] as const;
export type RecordSection = (typeof RECORD_SECTIONS)[number];

/** The parts of a plan that are no task, in the order its pane shows them. */
const PLAN_SECTIONS = ["design", "choices", "out_of_scope", "risks"] as const;
export type PlanSection = (typeof PLAN_SECTIONS)[number];

/**
 * What the pane beside the thread shows, one thing at a time. `document` names the plan it is of,
 * and `null` stands for the last one of the thread that has it.
 */
export type Evidence =
  | { readonly kind: "task"; readonly document: string | null; readonly task: string }
  | { readonly kind: "choice"; readonly document: string | null; readonly choice: string }
  | {
      readonly kind: "plan";
      readonly document: string | null;
      readonly section: PlanSection | null;
    }
  | { readonly kind: "file"; readonly path: string }
  /** One finding, or every one of the decision in the box. */
  | { readonly kind: "findings"; readonly finding: string | null }
  /** What the last answer to this decision asked for, and what came of it. */
  | { readonly kind: "round"; readonly decision: string }
  | { readonly kind: "record"; readonly section: RecordSection };

/** The block of a diff that numbers its lines as the base has them: the ones the run took out. */
export const BASE_LINES = "base";

/** Lines a person chose inside a piece of evidence. */
export interface Chosen {
  /**
   * The block they are in, for evidence that has several: `BASE_LINES`, or the file of a task by
   * `blockOf`. Empty for the only one, or the first.
   */
  readonly block: string;
  readonly passage: Passage;
}

/** Evidence in the address of the run's window. */
export interface EvidenceSearch {
  place?: string;
  lines?: string;
  /** The block `lines` is in. */
  in?: string;
  /** The plan `place` is of, when it is not the last one that has it. */
  of?: string;
  record?: RecordSection;
}

/** The block of a file of a task: one it plans to change, or one of its proof. */
export function blockOf(kind: "change" | "proof_file", path: string): string {
  return `${kind}:${path}`;
}

/** The address of `evidence`, and of the lines chosen in it. */
export function searchOf(evidence: Evidence | null, chosen: Chosen | null = null): EvidenceSearch {
  if (!evidence) return {};
  if (evidence.kind === "record") return { record: evidence.section };
  const document = "document" in evidence ? evidence.document : null;
  return {
    place: placeOf(evidence),
    ...(chosen ? { lines: linesOf(chosen.passage) } : {}),
    ...(chosen?.block ? { in: chosen.block } : {}),
    ...(document ? { of: document } : {}),
  };
}

function placeOf(evidence: Exclude<Evidence, { kind: "record" }>): string {
  switch (evidence.kind) {
    case "task":
      return `task:${evidence.task}`;
    case "choice":
      return `choice:${evidence.choice}`;
    case "plan":
      return evidence.section === null ? "plan" : evidence.section;
    case "file":
      return `file:${evidence.path}`;
    case "findings":
      return evidence.finding === null ? "findings" : `finding:${evidence.finding}`;
    case "round":
      return `round:${evidence.decision}`;
  }
}

function linesOf({ start, end }: Passage): string {
  return start === end ? String(start) : `${start}-${end}`;
}

/**
 * What an address opens. `null` for a place that is no evidence: the whole decision, its questions
 * and the person's own notes stand in the thread and in the box.
 */
export function evidenceAt(search: EvidenceSearch): Evidence | null {
  if (search.record) return { kind: "record", section: search.record };
  const { place, of: document = null } = search;
  if (!place) return null;
  const [kind, id] = [place.split(":", 1)[0], place.slice(place.indexOf(":") + 1)];
  if (place.includes(":") && id) {
    switch (kind) {
      case "task":
        return { kind, document, task: id };
      case "choice":
        return { kind, document, choice: id };
      case "file":
        return { kind, path: id };
      case "finding":
        return { kind: "findings", finding: id };
      case "round":
        return { kind, decision: id };
      default:
        return null;
    }
  }
  if (place === "plan") return { kind: "plan", document, section: null };
  if (place === "findings") return { kind: "findings", finding: null };
  const section = PLAN_SECTIONS.find((one) => one === place);
  return section ? { kind: "plan", document, section } : null;
}

/** The lines an address chooses. */
export function chosenAt({ lines, in: block = "" }: EvidenceSearch): Chosen | null {
  const [, from, to] = /^(\d+)(?:-(\d+))?$/.exec(lines?.trim() ?? "") ?? [];
  if (from === undefined) return null;
  const [one, other] = [Number(from), Number(to ?? from)];
  if (one < 1 || other < 1) return null;
  return { block, passage: { start: Math.min(one, other), end: Math.max(one, other) } };
}

/** What opens from something an answer of the side chat cites. `null` for an entry of the thread. */
export function evidenceCited(
  target: ReferenceTarget,
): { evidence: Evidence; chosen: Chosen | null } | null {
  switch (target.kind) {
    case "entry":
      return null;
    case "task":
      return { evidence: { ...target }, chosen: null };
    case "choice":
      return { evidence: { ...target }, chosen: null };
    case "file":
      return { evidence: { ...target }, chosen: null };
    case "line": {
      const { path, line, removed } = target;
      return {
        evidence: { kind: "file", path },
        chosen: { block: removed ? BASE_LINES : "", passage: { start: line, end: line } },
      };
    }
    case "finding":
      return { evidence: { kind: "findings", finding: target.id }, chosen: null };
    case "record":
      return { evidence: { kind: "record", section: "events" }, chosen: null };
  }
}

type PlanEntry = Extract<ThreadEntry["body"], { kind: "plan" }>;

/** The plan `evidence` is of: the one it names, else the last one of the thread that has it. */
export function planOf(thread: RunThread | null, evidence: Evidence): PlanEntry | null {
  const plans = (thread?.entries ?? []).flatMap(({ body }) => (body.kind === "plan" ? [body] : []));
  switch (evidence.kind) {
    case "task":
      return (
        plans.findLast(
          ({ document, tasks }) =>
            (evidence.document ?? document) === document &&
            tasks.some(({ id }) => id === evidence.task),
        ) ?? null
      );
    case "choice":
      return (
        plans.findLast(
          ({ document, choices }) =>
            (evidence.document ?? document) === document &&
            choices.some(({ id }) => id === evidence.choice),
        ) ?? null
      );
    case "plan":
      return plans.findLast(({ document }) => (evidence.document ?? document) === document) ?? null;
    default:
      return null;
  }
}

/** How the proofs of a plan stand, in one string: another one says that something was judged. */
export function proofsOf(tasks: PlanEntry["tasks"]): string {
  return tasks.map(({ id, proof }) => `${id}:${proof}`).join();
}

export function sameEvidence(one: Evidence | null, other: Evidence | null): boolean {
  return JSON.stringify(one) === JSON.stringify(other);
}
