import { type Evidence, evidenceAt, sameEvidence } from "./evidence/evidence";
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
    const evidence = evidenceAt({ place: id });
    return evidence ? [{ evidence, opened }] : [];
  });
  if (places.length > 0) return places;
  const entries = model.thread?.entries ?? [];
  const last = (kind: "plan" | "changes") =>
    entries.findLast(({ body }) => body.kind === kind)?.body;
  const [plan, changes] = [last("plan"), last("changes")];
  return [
    ...(plan?.kind === "plan"
      ? plan.tasks.map(({ id }) => ({ kind: "task", document: plan.document, task: id }) as const)
      : []),
    ...(changes?.kind === "changes"
      ? changes.files.map(({ path }) => ({ kind: "file", path }) as const)
      : []),
  ].map((evidence) => ({ evidence, opened: true }));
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

/** Whether both are one place: the same task is one whether its plan is named or not. */
function isAt(place: Evidence, at: Evidence | null): boolean {
  if (at === null) return false;
  const nameless = (one: Evidence) => ("document" in one ? { ...one, document: null } : one);
  return sameEvidence(nameless(place), nameless(at));
}
