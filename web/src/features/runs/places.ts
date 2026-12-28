import type { RunThread } from "../../protocol/generated";
import {
  type Evidence,
  type EvidenceSearch,
  evidenceAt,
  lastPlan,
  sameEvidence,
} from "./evidence/evidence";
import { blockOfPlace, stepsOf } from "./plan/card";
import type { RunWindow } from "./runWindow";

/** Something of the run that opens beside its thread, and whether the reader did. */
interface OpenPlace {
  readonly evidence: Evidence;
  readonly opened: boolean;
}

/**
 * What the reader can go through, in the order the thread shows it: what the decision in the box
 * is about, or the last plan and the last change of a run that asks nothing.
 */
export function placesOf(model: RunWindow): readonly OpenPlace[] {
  const box = model.decisionInTheBox();
  const asked = box === null ? [] : model.places(box);
  const places = asked.flatMap(({ id, opened }) => {
    const evidence = evidenceAt(addressOf(model, box, id));
    return evidence ? [{ evidence, opened }] : [];
  });
  if (places.length > 0) return places;
  const plan = lastPlan(model.thread)?.plan;
  const changes = (model.thread?.entries ?? []).findLast(
    ({ body }) => body.kind === "changes",
  )?.body;
  return [
    ...(plan
      ? stepsOf(plan.card.blocks).map(
          ({ step }) => ({ kind: "step", document: plan.document, step: step.id }) as const,
        )
      : []),
    ...(changes?.kind === "changes"
      ? changes.files.map(({ path }) => ({ kind: "file", path }) as const)
      : []),
  ].map((evidence) => ({ evidence, opened: true }));
}

/** The address of a `place` that `decision` shows: it is of the plan the decision is about. */
export function addressOf(
  model: RunWindow,
  decision: string | null,
  place: string,
): EvidenceSearch {
  const plan = decision && model.planOf(decision);
  return { place, ...(plan ? { of: plan } : {}) };
}

/** A part of a plan's card. */
export interface CardPart {
  readonly entry: string;
  readonly block: string;
}

/**
 * Where a plan's card says what an address names: the card of the plan it is of, or of the last one
 * when it says none. `null` for a place that is no part of a card, as the ones that open beside it.
 */
export function cardPartAt(
  thread: RunThread | null,
  { place, of: document }: EvidenceSearch,
): CardPart | null {
  const its = lastPlan(thread, ({ plan }) => document === undefined || plan.document === document);
  const block = place && its && blockOfPlace(its.plan.card.blocks, place);
  return block ? { entry: its.entry, block } : null;
}

/** The first part of its plan's card the decision in the box waits for the reader to read. */
export function unreadPart(model: RunWindow): CardPart | null {
  const box = model.decisionInTheBox();
  const unread = box === null ? [] : model.places(box).filter(({ opened }) => !opened);
  const parts = unread.flatMap(
    ({ id }) => cardPartAt(model.thread, addressOf(model, box, id)) ?? [],
  );
  return parts[0] ?? null;
}

/** The place after `at`, or before it. The first one when `at` is none of them. */
export function placeBeside(
  places: readonly OpenPlace[],
  at: Evidence | null,
  step: 1 | -1,
): Evidence | null {
  const now = places.findIndex(({ evidence }) => isAt(evidence, at));
  const next = now < 0 ? 0 : now + step;
  return places[next]?.evidence ?? null;
}

/** The next place after `at` nobody opened, going on from the first one after the last. */
export function nextUnopened(places: readonly OpenPlace[], at: Evidence | null): Evidence | null {
  const now = places.findIndex(({ evidence }) => isAt(evidence, at));
  const inOrder = [...places.slice(now + 1), ...places.slice(0, now + 1)];
  return inOrder.find(({ opened }) => !opened)?.evidence ?? null;
}

/** Whether both are one place: the same step is one whether its plan is named or not. */
function isAt(place: Evidence, at: Evidence | null): boolean {
  if (at === null) return false;
  const nameless = (one: Evidence) => ("document" in one ? { ...one, document: null } : one);
  return sameEvidence(nameless(place), nameless(at));
}
