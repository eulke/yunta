import { ArrowRight } from "lucide-react";
import type { PieceView } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";
import { aboutSteps } from "../card";
import { StepChips } from "../StepChips";

/** The parts that stand side by side, each still as wide as a word is. */
const IN_A_ROW = 5;

/** The parts of something in the order it goes through them, and what the plan does with each. */
export function Parts({ parts }: { parts: readonly PieceView[] }) {
  return (
    <ol className="plan-parts" data-in-a-row={parts.length <= IN_A_ROW}>
      {parts.map(({ name, is, says, does, steps }, at) => (
        <li key={name} data-is={is} data-steps={aboutSteps(steps)}>
          {at > 0 ? <ArrowRight aria-hidden /> : null}
          <div>
            <p>
              {says}
              <StepChips steps={steps} />
            </p>{" "}
            <b>
              <PlainText text={name} />
            </b>{" "}
            <p>
              <PlainText text={does} />
            </p>
          </div>
        </li>
      ))}
    </ol>
  );
}
