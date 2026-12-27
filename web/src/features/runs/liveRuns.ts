import type { QueryClient } from "@tanstack/react-query";
import type { Role } from "../../protocol/generated";
import { LiveRun } from "./liveRun";
import { RunWindow, type Written } from "./runWindow";

const WRITTEN = "yunta.run.written.";

/**
 * The windows one person opened, one per run, and whether the side chat stands beside them: it
 * stays as they left it while they go from one run to another.
 */
export class LiveRuns {
  sideChatIsOpen = false;
  private readonly runs = new Map<string, LiveRun>();
  /** What the start of a run warned of, until its window opens to say it. */
  private readonly warnings = new Map<string, readonly string[]>();

  constructor(
    readonly actor: string,
    private readonly queries: QueryClient,
  ) {}

  /**
   * The window of `run` for a reader of this `role`. A person whose role changed gets another one,
   * with what they wrote in it.
   */
  of(run: string, role: Role): LiveRun {
    const key = JSON.stringify([run, role]);
    const live = this.runs.get(key) ?? this.opens(run, role);
    this.runs.set(key, live);
    const warnings = this.warnings.get(run);
    if (warnings) live.model.beganWith(warnings);
    this.warnings.delete(run);
    return live;
  }

  private opens(run: string, role: Role): LiveRun {
    const storedAt = `${WRITTEN}${this.actor}:${run}`;
    const model = reopened(() => new RunWindow(run, role, crypto.randomUUID()), stored(storedAt));
    return new LiveRun(model, this.queries, (kept) => store(storedAt, kept));
  }

  /** The person started `run` just now, and nobody told them of these `warnings` yet. */
  began(run: string, warnings: readonly string[]): void {
    this.warnings.set(run, warnings);
  }
}

/** A window with what the page kept of it. A tab that lives through an update can hold a shape this app does not read. */
function reopened(opens: () => RunWindow, written: Written | null): RunWindow {
  const model = opens();
  if (!written) return model;
  try {
    model.restore(written);
    return model;
  } catch {
    return opens();
  }
}

/** The page keeps it for as long as its tab lives. A browser that keeps nothing loses it there. */
function store(key: string, written: Written | null): void {
  try {
    if (written) window.sessionStorage.setItem(key, JSON.stringify(written));
    else window.sessionStorage.removeItem(key);
  } catch {
    // The text is on screen all the same.
  }
}

function stored(key: string): Written | null {
  try {
    const held = window.sessionStorage.getItem(key);
    return held === null ? null : (JSON.parse(held) as Written);
  } catch {
    return null;
  }
}

const LIVE_RUNS = new WeakMap<QueryClient, LiveRuns>();

/** The windows of `actor`. The ones of whoever used this browser before are dropped. */
export function liveRunsOf(queries: QueryClient, actor: string): LiveRuns {
  let runs = LIVE_RUNS.get(queries);
  if (runs?.actor !== actor) {
    runs = new LiveRuns(actor, queries);
    LIVE_RUNS.set(queries, runs);
  }
  return runs;
}
