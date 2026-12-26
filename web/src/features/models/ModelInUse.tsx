import type { KnownCli } from "../../protocol/generated";
import { modelWords } from "./model";
import { ProviderMark } from "./ProviderMark";
import { type Figure, signOf, spokenFigure } from "./relay";

/**
 * Who answers, beside the mark of its CLI: `Opus 5.6 · High`. Where another model answers, the one
 * a person picked reads muted before it: `Opus 5.6 → Opus 4.8`.
 */
export function ModelInUse({ of }: { of: Figure }) {
  const [first, ...rest] = of.parts;
  if (rest.length === 0) {
    return (
      <span className="inline-flex min-w-0 items-start gap-1.5">
        <Mark cli={first.cli} />
        <span className="min-w-0 whitespace-normal">{modelWords(first)}</span>
      </span>
    );
  }
  return (
    <span
      role="img"
      aria-label={spokenFigure(of)}
      className="inline-flex min-w-0 items-start gap-1.5"
    >
      <Mark cli={first.cli} />
      <span className="min-w-0 whitespace-normal">
        <Name of={first} />
        {rest.map((part) => (
          <span key={part.name}>
            {" "}
            {part.joint ? <span className="text-ink-muted">{signOf(part.joint)} </span> : null}
            {part.marked ? (
              <span className="mr-1 inline-flex h-lh items-center align-top">
                <ProviderMark cli={part.cli} size={14} />
              </span>
            ) : null}
            <Name of={part} />
          </span>
        ))}
      </span>
    </span>
  );
}

/** A name on one line: a figure breaks between its names and never inside one. */
function Name({ of }: { of: Figure["parts"][number] }) {
  return (
    <span className={`whitespace-nowrap ${of.muted ? "text-ink-muted" : "text-ink-primary"}`}>
      {modelWords(of)}
    </span>
  );
}

/** The mark of a CLI in the middle of the first line of what it stands beside. */
function Mark({ cli }: { cli: KnownCli | null }) {
  return (
    <span className="flex h-lh shrink-0 items-center">
      <ProviderMark cli={cli} size={14} />
    </span>
  );
}
