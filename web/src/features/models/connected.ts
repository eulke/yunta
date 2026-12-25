import { yuntaClient } from "../../protocol/client";
import type { ModelRefresh, ProviderModelsView } from "../../protocol/generated";

/** The state of a place that offers models, and asks for their lists: `NextModel`, `RunnerSettings`. */
interface AsksForLists {
  modelsListed(
    refresh: ModelRefresh,
    lists: ReadonlyArray<ProviderModelsView>,
  ): ModelRefresh | null;
  modelsUnlisted(refresh: ModelRefresh): void;
}

/**
 * Such a state connected to the daemon and to React: it sends each `provider.models` the state asks
 * for, hands back the answer, and tells the screen when to paint.
 */
export class Connected<M extends AsksForLists> {
  private changes = 0;
  private readonly painters = new Set<() => void>();

  constructor(readonly model: M) {}

  /** For `useSyncExternalStore`, with `version` as its snapshot. */
  readonly subscribe = (paint: () => void): (() => void) => {
    this.painters.add(paint);
    return () => this.painters.delete(paint);
  };

  readonly version = (): number => this.changes;

  /** Takes a step that asks for no list. */
  change(step: (model: M) => void): void {
    step(this.model);
    this.changes += 1;
    for (const paint of this.painters) paint();
  }

  /** Takes a step, and sends the `provider.models` it gives. */
  ask(step: (model: M) => ModelRefresh | null): void {
    let refresh: ModelRefresh | null = null;
    this.change((model) => {
      refresh = step(model);
    });
    this.list(refresh);
  }

  private list(refresh: ModelRefresh | null): void {
    if (refresh === null) return;
    yuntaClient.call("provider.models", { refresh }).then(
      (lists) => this.ask((model) => model.modelsListed(refresh, lists)),
      () => this.change((model) => model.modelsUnlisted(refresh)),
    );
  }
}
