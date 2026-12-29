// The rows of the thread as somebody reads them: a later visit does nothing to the ones they have in
// front of them. `crates/render/src/run_window/rows_kept.rs` is the twin that the other screens read
// and says why, and `crates/testkit/data/rows_kept.json` has the cases that both answer to.

import type { RunThread, ThreadEntry, ThreadEntryBody } from "../../protocol/generated";
import { isVisit, stands } from "./earlier";
import { insideOf } from "./runWindow";

/**
 * `now` for somebody who has `before` on their screen and `keeps` some of its rows. A later visit
 * does nothing to those: each stands under the row it was under, with what it had inside. Of a run
 * that did nothing since, they keep every row.
 */
export function rowsKept(
  before: RunThread | null,
  now: RunThread,
  keeps: (row: ThreadEntry) => boolean,
): RunThread {
  if (!before) return now;
  const keepsAll = !wentOn(before, now);
  const entries = apart(before.entries, now.entries, (row) => keepsAll || keeps(row));
  return { ...now, entries };
}

/**
 * The rows of `now` that are over and stay open for that person, who keeps them. Before, they were
 * open by themselves or in `held`.
 */
export function heldOpen(
  before: RunThread | null,
  held: ReadonlySet<string>,
  now: RunThread,
  keeps: (row: ThreadEntry) => boolean,
): ReadonlySet<string> {
  if (!before || !wentOn(before, now)) return held;
  const were = before.entries.filter(({ id, body }) => opensByItself(body) || held.has(id));
  const wereOpen = new Set(were.map(({ id }) => id));
  const isHeld = (row: ThreadEntry) => wereOpen.has(row.id) && keeps(row);
  const stay = now.entries.filter((row) => !opensByItself(row.body) && isHeld(row));
  return new Set(stay.map(({ id }) => id));
}

/**
 * Whether what `body` tells shows what it has inside when nobody touched it: somebody works in it
 * now, or it failed and what it did says why. Not one that is over, which a later visit made part of
 * the past. A plan shows its card until another round replaces it.
 */
export function opensByItself(body: ThreadEntryBody): boolean {
  if (body.kind === "plan") return body.card.standing !== "replaced";
  if (!isVisit(body) || body.over) return false;
  const { mark } = stands(body);
  return mark === "running" || mark === "failed" || mark === "failed_needs_you";
}

function wentOn(before: RunThread, now: RunThread): boolean {
  return now.revision > before.revision;
}

/** The rows of `now` with the ones that somebody `keeps` out of the later visits that hold them. */
function apart(
  before: readonly ThreadEntry[],
  now: readonly ThreadEntry[],
  keeps: (row: ThreadEntry) => boolean,
): ThreadEntry[] {
  const alone = new Set(now.map(({ id }) => id));
  const kept = new Map(before.filter(keeps).map((row) => [row.id, row]));

  // What later visits took in comes out of them, each row with the ones it had inside.
  const taken = [...kept.values()].filter(({ id }) => !alone.has(id));
  const out = new Set(taken.flatMap((row) => [row, ...insideOf(row)]).map(({ id }) => id));
  const held = new Map(now.flatMap(insideOf).map((row) => [row.id, row]));

  // Under each row of `now`, the ones that go there. `null` is over all of them.
  const under = new Map<string | null, ThreadEntry[]>();
  let place: string | null = null;
  for (const was of before) {
    const row = kept.has(was.id) && held.get(was.id);
    if (alone.has(was.id)) {
      place = was.id;
    } else if (row) {
      const inside = insideOf(was).flatMap(({ id }) => held.get(id) ?? []);
      under.set(place, [...(under.get(place) ?? []), asItStood(withInside(row, inside), was)]);
    }
  }
  const rows = now.flatMap((row) => {
    const was = kept.get(row.id);
    const inside = insideOf(row);
    const left = inside.filter(({ id }) => !out.has(id));
    const its = left.length < inside.length ? withInside(row, left) : row;
    const isOver = isVisit(row.body) && row.body.over;
    return [was && isOver ? asItStood(its, was) : its, ...(under.get(row.id) ?? [])];
  });
  return [...(under.get(null) ?? []), ...rows];
}

/**
 * `row` out of the past, where a later visit put it since it said `was`. Its sign says how the
 * visits up to it ended, so one from before it ended, or was sent back, is not true any more.
 */
function asItStood(row: ThreadEntry, was: ThreadEntry): ThreadEntry {
  const { body } = row;
  if (!isVisit(body) || !isVisit(was.body)) return row;
  const { over, sign } = was.body;
  const { mark } = stands(was.body);
  const endedSo = mark === "failed_needs_you" || mark === stands(body).mark;
  return { ...row, body: { ...body, over, sign: endedSo ? sign : body.sign } };
}

function withInside(row: ThreadEntry, inside: ThreadEntry[]): ThreadEntry {
  return isVisit(row.body) ? { ...row, body: { ...row.body, inside } } : row;
}
