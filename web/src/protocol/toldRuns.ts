import type { RunView } from "./generated";

/** What the daemon told of each run: how it stands, or `null` once it is deleted. */
export type ToldOfRuns = ReadonlyMap<string, RunView | null>;

const waiting = new Set<Map<string, RunView | null>>();

/** The daemon says by itself how a run stands, or, with `null`, that it is deleted. */
export function runIsTold(id: string, run: RunView | null): void {
  for (const told of waiting) told.set(id, run);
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
