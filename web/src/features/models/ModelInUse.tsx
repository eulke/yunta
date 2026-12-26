import type { KnownCli, SessionView } from "../../protocol/generated";
import { ProviderMark } from "./ProviderMark";
import { sessionModelWords } from "./sessionModel";

/** The model something runs on, as a run says it. */
export interface InUse {
  readonly cli: KnownCli | null;
  /** `Opus 5.6 · High`, the one a person picked, with what it took over from. */
  readonly words: string;
  /** A sentence for each model that its CLI put in its place. */
  readonly others: readonly string[];
}

export function sessionInUse(session: SessionView): InUse {
  const { pick, others } = sessionModelWords(session);
  return { cli: session.cli ?? null, words: pick, others };
}

/**
 * A model beside the mark of its CLI: `Opus 5.6 · High`. One that runs in place of another says
 * why: `GPT 6.2 Sol · Medium, because Haiku 5.5 ran out of quota`. The models its CLI moved to go
 * below, because nobody picked them.
 */
export function ModelInUse({ of: { cli, words, others } }: { of: InUse }) {
  return (
    <span className="inline-flex min-w-0 items-baseline gap-1.5">
      <ProviderMark cli={cli} size={14} />
      <span className="min-w-0 whitespace-normal">
        {words}
        {others.map((sentence) => (
          <span key={sentence} className="block text-ink-muted">
            {sentence}
          </span>
        ))}
      </span>
    </span>
  );
}
