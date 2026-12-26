import type { KnownCli, SessionView } from "../../protocol/generated";
import { modelWords } from "./model";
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
    <span className="inline-flex min-w-0 items-start gap-1.5">
      <Mark cli={cli} />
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

/** The model a session was asked to run, on one line: a cell has no room for who else answered. */
export function ModelInCell({ of: { cli, model_name, effort } }: { of: SessionView }) {
  return (
    <span className="inline-flex items-start gap-1.5 whitespace-nowrap">
      <Mark cli={cli ?? null} />
      {modelWords({ name: model_name, effort })}
    </span>
  );
}

/** What a cell leaves out of `sessions`, a line each: why one took over, and who else answered. */
export function modelNotes(
  sessions: readonly { readonly label: string; readonly session: SessionView }[],
): string[] {
  const notes = sessions.flatMap(({ label, session }) => {
    const { pick, others } = sessionModelWords(session);
    if (!session.took_over && others.length === 0) return [];
    return [`${label}: ${[pick, ...others].join(". ")}`];
  });
  return [...new Set(notes)];
}

/** The mark of a CLI in the middle of the first line of what it stands beside. */
function Mark({ cli }: { cli: KnownCli | null }) {
  return (
    <span className="flex h-lh shrink-0 items-center">
      <ProviderMark cli={cli} size={14} />
    </span>
  );
}
