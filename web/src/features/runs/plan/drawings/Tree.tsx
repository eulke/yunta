import type { TreeResultView } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";
import { StepChip } from "../StepChips";

/** The results that stand side by side, each still as wide as the words of a step need. */
const IN_A_ROW = 4;

/** A goal, what has to be true for it, and who does what to make it true. */
export function Tree({
  goal,
  today,
  results,
}: {
  goal: string;
  today?: string | null | undefined;
  results: readonly TreeResultView[];
}) {
  return (
    <div className="plan-tree">
      <p>
        <b>
          <PlainText text={goal} />
        </b>{" "}
        {today ? (
          <span>
            <PlainText text={today} />
          </span>
        ) : null}
      </p>
      <ol style={{ "--results": results.length }} data-in-a-row={results.length <= IN_A_ROW}>
        {results.map(({ what, measure, actions }) => (
          <li key={what}>
            <p>
              <b>
                <PlainText text={what} />
              </b>{" "}
              <span>
                <PlainText text={measure} />
              </span>
            </p>
            <ul>
              {actions.map(({ step, what: does, who }) => (
                <li key={step.id} data-steps={step.id}>
                  <StepChip step={step} />
                  <p>
                    <PlainText text={does} /> <small>{who}</small>
                  </p>
                </li>
              ))}
            </ul>
          </li>
        ))}
      </ol>
    </div>
  );
}
