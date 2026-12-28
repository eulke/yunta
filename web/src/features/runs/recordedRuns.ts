// The runs that the daemon's own suite records, one in each state, for the suites that paint them.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import type { DecisionView, RunThread, RunView } from "../../protocol/generated";
import { RunDaemon } from "./runWindowApp";
import type { VoicePage } from "./runWindowScript";

/** What a daemon answers about a run in one state. */
export interface RecordedState {
  state: string;
  run: RunView;
  thread: RunThread;
  decision: DecisionView | null;
  plan: unknown;
  changes: { files: { path: string }[] } | null;
  voice: Record<string, VoicePage["items"]> | null;
}

export const RECORDED_STATES: RecordedState[] = JSON.parse(
  readFileSync(
    join(
      dirname(fileURLToPath(import.meta.url)),
      "../../../../crates/testkit/data/run_thread.json",
    ),
    "utf8",
  ),
);

/** The daemon of a run that stays in one of those states. */
export class RecordedDaemon extends RunDaemon {
  constructor(private readonly recorded: RecordedState) {
    super("planning");
    const { run, thread, decision, plan, changes } = recorded;
    this.at = { run, thread, decisions: decision ? [decision] : [], models: [] };
    if (plan) this.answers["run.plan"] = () => plan;
    if (changes) this.answers["run.changes"] = () => changes;
  }

  protected override thread(): RunThread {
    return this.at.thread;
  }

  protected override voice({ session_id }: { session_id: string }): VoicePage {
    return { items: this.recorded.voice?.[session_id] ?? [], next_cursor: null } as VoicePage;
  }
}
