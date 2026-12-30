import type { QueryClient } from "@tanstack/react-query";
import { offeredPlaces, YuntaRpcError, yuntaClient } from "../../protocol/client";
import type {
  ProjectView,
  RunRequest,
  RunStartParams,
  RunView,
  WorkflowSummaryView,
} from "../../protocol/generated";
import { queryKeys } from "../../protocol/queries";
import { latest } from "../../protocol/toldRuns";
import { liveRunsOf } from "../runs/liveRuns";
import type { Action, Call, DaemonError, Focus, NewRun, Question, Reaction } from "./newRun";

/**
 * A `NewRun` connected to the daemon and to React. It sends what the model asks to send, hands
 * each answer back, and tells the screen that shows it when to paint.
 *
 * It outlives that screen: what a person wrote waits for them to come back, and a start goes on
 * after they leave, with its answer landing on the draft it belongs to.
 */
export class Draft {
  private changes = 0;
  private readonly painters = new Set<() => void>();
  private readonly openers = new Set<(run: RunView) => unknown>();
  private focus: Focus | null = null;
  private unanswered: Question | null = null;
  private linkedWorkflow: string | null = null;
  /** The answers kept back, or `null` while each lands as it comes. */
  private keptBack: (() => void)[] | null = null;
  /** The workspaces the last error offered, when nobody said which one the run is for. */
  private offered: readonly string[] = [];
  /** The one the person chose, for each call until the run starts. */
  private workspace: string | null = null;

  constructor(
    readonly model: NewRun,
    private readonly actor: string,
    private readonly queries: QueryClient,
  ) {}

  /** For `useSyncExternalStore`, with `version` as its snapshot. */
  readonly subscribe = (paint: () => void): (() => void) => {
    this.painters.add(paint);
    return () => this.painters.delete(paint);
  };

  readonly version = (): number => this.changes;

  /**
   * Calls `open` with each run this draft starts, until the function it returns is called. The
   * draft stays as it was while the promise `open` returns is pending, so the screen it leaves
   * does not empty itself on the way out.
   */
  onStarted(open: (run: RunView) => unknown): () => void {
    this.openers.add(open);
    return () => this.openers.delete(open);
  }

  /** Whether the daemon still owes the answer to the last check. */
  isChecking(): boolean {
    return this.unanswered !== null;
  }

  /** The focus the last step gave, once. */
  takeFocus(): Focus | null {
    const { focus } = this;
    this.focus = null;
    return focus;
  }

  /** The workspaces a failed start can be tried again in. */
  workspacesToChoose(): readonly string[] {
    return this.offered;
  }

  /** Tries the failed start again, in `workspace`. */
  startIn(workspace: string): void {
    this.workspace = workspace;
    this.act({ kind: "take", remedy: { kind: "try_again" } });
  }

  act(action: Action): void {
    this.react(this.model.act(action));
  }

  projectRead(project: ProjectView): void {
    this.land(() => {
      this.model.projectRead(project);
      this.changed();
    });
  }

  pickFromLink(workflow: string): void {
    if (this.model.awaitsWorkflows()) this.linkedWorkflow = workflow;
    else this.act({ kind: "pick_workflow", workflow });
  }

  workflowsListed(workflows: readonly WorkflowSummaryView[]): void {
    this.land(() => {
      this.react(this.model.workflowsListed(workflows));
      if (this.linkedWorkflow) {
        this.act({ kind: "pick_workflow", workflow: this.linkedWorkflow });
        this.linkedWorkflow = null;
      }
    });
  }

  runsListed(runs: readonly RunView[]): void {
    this.land(() => {
      this.model.runsListed(runs);
      this.changed();
    });
  }

  /**
   * Keeps the daemon's answers back until `letAnswersLand`, while the start control is pressed.
   * An answer that paints a notice moves that control, and a press that ends on another element
   * is no click: the start would be lost.
   */
  keepAnswersBack(): void {
    this.keptBack ??= [];
  }

  letAnswersLand(): void {
    const answers = this.keptBack ?? [];
    this.keptBack = null;
    for (const land of answers) land();
  }

  private land(answer: () => void): void {
    if (this.keptBack) this.keptBack.push(answer);
    else answer();
  }

  private react({ send, focus }: Reaction): void {
    this.focus = focus ?? this.focus;
    for (const call of send) this.send(call);
    this.changed();
  }

  private send(call: Call): void {
    if (call.kind === "start") {
      void this.start(call.params);
      return;
    }
    if (call.kind === "list_models") {
      const { refresh } = call;
      yuntaClient.call("provider.models", { refresh }).then(
        (lists) => this.land(() => this.react(this.model.modelsListed(refresh, lists))),
        () =>
          this.land(() => {
            this.model.modelsUnlisted(refresh);
            this.changed();
          }),
      );
      return;
    }
    if (call.kind === "read_usage") {
      const { workflow } = call.params;
      const answered = (tell: () => void) =>
        this.land(() => {
          tell();
          this.changed();
        });
      yuntaClient.call("workflow.usage", call.params).then(
        (usage) => answered(() => this.model.usageRead(workflow, usage)),
        () => answered(() => this.model.usageUnread(workflow)),
      );
      return;
    }
    const { question, params } = call;
    this.unanswered = question;
    const answered = (tell: () => Reaction) =>
      this.land(() => {
        if (this.unanswered === question) this.unanswered = null;
        this.react(tell());
      });
    yuntaClient.call("run.preflight", this.placed(params)).then(
      (report) => answered(() => this.model.checked(question, report)),
      (error) =>
        answered(() => {
          this.offered = workspacesOf(params, error);
          return this.model.checkFailed(question, daemonError(error));
        }),
    );
  }

  private async start(params: RunStartParams): Promise<void> {
    // Somebody else may use this browser by the time the answer comes.
    const windows = liveRunsOf(this.queries, this.actor);
    let run: RunView;
    try {
      const { warnings = [], ...started } = await yuntaClient.call(
        "run.start",
        this.placed(params),
      );
      run = started;
      windows.began(run.id, this.model.notShown(warnings));
    } catch (error) {
      this.offered = workspacesOf(params, error);
      this.react(this.model.startFailed(daemonError(error)));
      return;
    }
    // The run's page paints whole at once. The daemon may have told of a later state meanwhile.
    this.queries.setQueryData<RunView>(queryKeys.run(run.id), (held) => latest(run, held));
    void this.queries.invalidateQueries({ queryKey: ["runs"] });
    await Promise.allSettled([...this.openers].map((open) => open(run)));
    this.model.started();
    this.workspace = null;
    this.changed();
  }

  private placed<P extends RunRequest>(params: P): P {
    return this.workspace === null ? params : { ...params, workspace: this.workspace };
  }

  private changed(): void {
    this.changes += 1;
    for (const paint of this.painters) paint();
  }
}

function workspacesOf(request: RunStartParams, error: unknown): string[] {
  if (request.workspace || request.follows) return [];
  return offeredPlaces(error).flatMap((place) => ("workspace" in place ? [place.workspace] : []));
}

function daemonError(error: unknown): DaemonError {
  if (error instanceof YuntaRpcError) return error;
  return {
    code: "internal",
    problem: error instanceof Error ? error.message : "An unexpected error occurred.",
  };
}
