import type { RunView } from "./generated";

/** What the daemon told of each run: how it stands, or `null` once it is deleted. */
export type ToldOfRuns = ReadonlyMap<string, RunView | null>;

const waiting = new Set<Map<string, RunView | null>>();

/**
 * A turn accumulates tokens between log entries. The next revision can settle them and
 * start again at zero. A finished run can still see its pull request merge.
 */
export function isOlder(run: RunView, other: RunView): boolean {
  const merged = (seen: RunView) => seen.pull_request?.state === "merged";
  if (run.revision !== other.revision) return run.revision < other.revision;
  if (merged(run) !== merged(other)) return merged(other);
  return (run.usage.meter?.in_progress.tokens ?? 0) < (other.usage.meter?.in_progress.tokens ?? 0);
}

/** The latest of a run as it was read just now and as it was `held`, if it was. */
export function latest(run: RunView, held: RunView | undefined): RunView {
  return held && isOlder(run, held) ? held : run;
}

/**
 * The daemon says by itself how a run stands, or, with `null`, that it is deleted, which is the
 * last it says of it. How a run stood can come after how it stands now.
 */
export function runIsTold(id: string, run: RunView | null): void {
  for (const told of waiting) {
    const held = told.get(id);
    if (!(run && held && isOlder(run, held))) told.set(id, run);
  }
}

/**
 * Asks the daemon, and hands its answer to `bring` with what the daemon told of runs meanwhile.
 * What it tells comes by another road than its answers, so an answer can be older than something
 * already told.
 */
export async function askAboutRuns<T>(
  ask: () => Promise<T>,
  bring: (answer: T, told: ToldOfRuns) => T,
): Promise<T> {
  const told = new Map<string, RunView | null>();
  waiting.add(told);
  try {
    return bring(await ask(), told);
  } finally {
    waiting.delete(told);
  }
}
