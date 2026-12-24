import type { QueryClient } from "@tanstack/react-query";
import type { RunView } from "../../protocol/generated";
import { Draft } from "./draft";
import { NewRun, type Target } from "./newRun";

/**
 * The drafts one person has: one per project and workspace, and one per stopped run they correct,
 * so none writes into another.
 */
export class Drafts {
  private readonly runs = new Map<string, Draft>();
  private readonly corrections = new Map<string, Draft>();

  constructor(
    readonly actor: string,
    private readonly queries: QueryClient,
  ) {}

  /** The draft of a run in `target`. */
  of(target: Target): Draft {
    return kept(this.runs, targetKey(target), () => new Draft(NewRun.of(target), this.queries));
  }

  /**
   * The draft that corrects `stopped`. It keeps one idempotency key until its run starts, so a
   * start sent again never starts two, and the next correction of the same run is another.
   */
  correcting(stopped: RunView, target: Target): Draft {
    return kept(this.corrections, stopped.id, () => {
      const model = NewRun.correcting(target, stopped, crypto.randomUUID());
      const draft = new Draft(model, this.queries);
      draft.onStarted(() => this.corrections.delete(stopped.id));
      return draft;
    });
  }

  /** Forgets what is held for `target`, or for the correction of the run `corrects`. */
  discard(target: Target, corrects: string | null): void {
    if (corrects === null) this.runs.delete(targetKey(target));
    else this.corrections.delete(corrects);
  }
}

function targetKey({ workspace, project }: Target): string {
  return JSON.stringify([workspace, project]);
}

function kept(drafts: Map<string, Draft>, key: string, start: () => Draft): Draft {
  const draft = drafts.get(key) ?? start();
  drafts.set(key, draft);
  return draft;
}

const DRAFTS = new WeakMap<QueryClient, Drafts>();

/** The drafts of `actor`. The ones of whoever used this browser before are dropped. */
export function draftsOf(queries: QueryClient, actor: string): Drafts {
  let drafts = DRAFTS.get(queries);
  if (drafts?.actor !== actor) {
    drafts = new Drafts(actor, queries);
    DRAFTS.set(queries, drafts);
  }
  return drafts;
}
