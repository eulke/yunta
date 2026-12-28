import { partKey } from "../../../lib/format";
import type { Part, Passage, ReferenceTarget, RunThread } from "../../../protocol/generated";
import { type PlanEntry, stepsOf } from "../plan/card";

export const RECORD_SECTIONS = ["events", "receipt", "usage", "steps", "details"] as const;
export type RecordSection = (typeof RECORD_SECTIONS)[number];

/** What a plan says that is of no step alone, by its name in the address. */
const OF_THE_PLAN = ["proofs", "touches", "cost", "sources"] as const;

/**
 * What the pane beside the thread shows, one thing at a time. `document` names the plan it is of,
 * and `null` stands for the last one of the thread that has it.
 */
export type Evidence =
  | { readonly kind: "step"; readonly document: string | null; readonly step: string }
  | { readonly kind: (typeof OF_THE_PLAN)[number]; readonly document: string | null }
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
   * The block they are in, for evidence that has several: `BASE_LINES`, or the part it shows by
   * its `partKey`. Empty for the only one, or the first.
   */
  readonly block: string;
  readonly passage: Passage;
}

/** The name `part` has among the blocks of its evidence, and what a person chose in it. */
export function blockOf(
  part: Part,
  chosen: Chosen | null,
): { readonly block: string; readonly chosen: Chosen | null } {
  const block = partKey(part);
  return { block, chosen: chosen?.block === block ? chosen : null };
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
    case "step":
      return `step:${evidence.step}`;
    case "proofs":
    case "touches":
    case "cost":
    case "sources":
      return evidence.kind;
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
 * What an address opens. `null` for a place that is no evidence: the whole decision, its questions,
 * what a plan's card says and the person's own notes stand in the thread and in the box.
 */
export function evidenceAt(search: EvidenceSearch): Evidence | null {
  if (search.record) return { kind: "record", section: search.record };
  const { place, of: document = null } = search;
  if (!place) return null;
  const [kind, id] = [place.split(":", 1)[0], place.slice(place.indexOf(":") + 1)];
  if (place.includes(":") && id) {
    switch (kind) {
      case "step":
        return { kind, document, step: id };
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
  if (place === "findings") return { kind: "findings", finding: null };
  const ofThePlan = OF_THE_PLAN.find((one) => one === place);
  return ofThePlan ? { kind: ofThePlan, document } : null;
}

export function chosenAt({ lines, in: block = "" }: EvidenceSearch): Chosen | null {
  const [, from, to] = /^(\d+)(?:-(\d+))?$/.exec(lines?.trim() ?? "") ?? [];
  if (from === undefined) return null;
  const [one, other] = [Number(from), Number(to ?? from)];
  if (one < 1 || other < 1) return null;
  return { block, passage: { start: Math.min(one, other), end: Math.max(one, other) } };
}

/**
 * What opens from something an answer of the side chat cites. `null` for what stands in the thread:
 * an entry, or a choice of a plan's card.
 */
export function evidenceCited(
  target: ReferenceTarget,
): { evidence: Evidence; chosen: Chosen | null } | null {
  switch (target.kind) {
    case "entry":
    case "choice":
      return null;
    case "task":
      return {
        evidence: { kind: "step", document: target.document, step: target.task },
        chosen: null,
      };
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

/** A plan of the thread, with the entry that shows it. */
export interface PlanInThread {
  readonly entry: string;
  readonly plan: PlanEntry;
}

/** The plan that `evidence` is of: the one it names, or the last that has it. */
export function planOf(thread: RunThread | null, evidence: Evidence): PlanInThread | null {
  if (!("document" in evidence)) return null;
  const { document } = evidence;
  const step = evidence.kind === "step" ? evidence.step : null;
  return lastPlan(
    thread,
    ({ plan }) =>
      (document === null || plan.document === document) &&
      (step === null || stepsOf(plan.card.blocks).some((row) => row.step.id === step)),
  );
}

/** The last plan of the thread that is the one asked for. */
export function lastPlan(
  thread: RunThread | null,
  isIt: (plan: PlanInThread) => boolean = () => true,
): PlanInThread | null {
  const plans = (thread?.entries ?? []).flatMap(({ id, body }) =>
    body.kind === "plan" ? [{ entry: id, plan: body }] : [],
  );
  return plans.findLast(isIt) ?? null;
}

/** Whether `evidence` is of the plan `document`, or names none. */
export function isOf(evidence: { readonly document: string | null }, document: string): boolean {
  return evidence.document === null || evidence.document === document;
}

export function sameEvidence(one: Evidence | null, other: Evidence | null): boolean {
  return JSON.stringify(one) === JSON.stringify(other);
}
