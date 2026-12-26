import type { KnownCli, SessionView, TookOverView } from "../../protocol/generated";
import { modelWords } from "./model";
import { ProviderMark } from "./ProviderMark";

/** The model something runs on, as a run says it. */
export interface InUse {
  readonly cli: KnownCli | null;
  /** `Opus 5.6 · High`. */
  readonly words: string;
  readonly tookOver: TookOverView | null;
}

export function sessionInUse({ cli, model_name, effort, took_over }: SessionView): InUse {
  return {
    cli: cli ?? null,
    words: modelWords({ name: model_name, effort }),
    tookOver: took_over ?? null,
  };
}

/**
 * A model beside the mark of its CLI: `Opus 5.6 · High`. One that runs in place of another says
 * why: `GPT 6.2 Sol · Medium, because Haiku 5.5 ran out of quota`.
 */
export function ModelInUse({ of: { cli, words, tookOver } }: { of: InUse }) {
  return (
    <span className="inline-flex min-w-0 items-baseline gap-1.5 [&>svg]:relative [&>svg]:top-0.5">
      <ProviderMark cli={cli} size={14} />
      <span className="min-w-0 whitespace-normal">
        <span className="whitespace-nowrap">{words}</span>
        {tookOver ? `, because ${tookOver.from} ${tookOver.because}` : null}
      </span>
    </span>
  );
}
