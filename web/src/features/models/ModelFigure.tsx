import { ArrowRight, Plus } from "lucide-react";
import { Fragment } from "react";
import { effortName, modelWords } from "./model";
import { ProviderMark } from "./ProviderMark";
import type { Figure, Joint } from "./relay";
import "./model-figure.css";

/**
 * Who answers, each model beside the mark of its CLI: `Opus 5.6 → Opus 4.8 · High`, where the one a
 * person picked and gave its place reads muted.
 *
 * It breaks between its names, and inside one only when that one alone is wider than its place.
 */
export function ModelFigure({ of: { parts } }: { of: Figure }) {
  const isAlone = parts.length === 1;
  return (
    <span className="model-figure" data-alone={isAlone}>
      {parts.map((part) => (
        <Fragment key={part.name}>
          {part.joint ? (
            <>
              {" "}
              <JointSign of={part.joint} />{" "}
            </>
          ) : null}
          <span className="model-name" data-muted={part.muted}>
            {part.marked ? <ProviderMark cli={part.cli} size={14} /> : null}
            <span>{isAlone ? modelWords(part) : part.name}</span>
          </span>
          {!isAlone && part.effort !== null ? <span> · {effortName(part.effort)}</span> : null}
        </Fragment>
      ))}
    </span>
  );
}

function JointSign({ of }: { of: Joint }) {
  const Sign = of === "then" ? ArrowRight : Plus;
  return (
    <span className="model-joint" data-joint={of}>
      <Sign aria-hidden />
      <span className="sr-only">{of}</span>
    </span>
  );
}
