import type { QueryClient } from "@tanstack/react-query";
import type { ProjectTarget } from "../../components/projectTargets";
import type { RunView } from "../../protocol/generated";
import { Draft } from "./draft";
import { NewRun } from "./newRun";

/**
 * The drafts one person has: one per project and workspace, and one per run they follow, so none
 * writes into another.
 */
export class Drafts {
  private readonly runs = new Map<string, Draft>();
  private readonly next = new Map<string, Draft>();

  constructor(
    readonly actor: string,
    private readonly queries: QueryClient,
  ) {}

  /** The draft of a run in `target`. */
  of(target: ProjectTarget): Draft {
    return kept(this.runs, targetKey(target), () => this.draft(NewRun.of(target)));
  }

  /**
   * The draft that follows `earlier`. It keeps one idempotency key until its run starts, so a
   * start sent again never starts two, and the next one after the same run is another.
   */
  following(earlier: RunView): Draft {
    return kept(this.next, earlier.id, () => {
      const model = NewRun.following(earlier, crypto.randomUUID());
      const draft = this.draft(model);
      draft.onStarted(() => this.next.delete(earlier.id));
      return draft;
    });
  }

  private draft(model: NewRun): Draft {
    return new Draft(model, this.actor, this.queries);
  }

  /** Forgets what is held for `target`, or for the run that follows `follows`. */
  discard(target: Pick<ProjectTarget, "project" | "workspace">, follows: string | null): void {
    if (follows === null) this.runs.delete(targetKey(target));
    else this.next.delete(follows);
  }
}

function targetKey({ workspace, project }: Pick<ProjectTarget, "project" | "workspace">): string {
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
