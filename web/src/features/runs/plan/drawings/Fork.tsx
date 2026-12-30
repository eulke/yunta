import { ArrowRight } from "lucide-react";
import type { BranchView, StepRef } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";
import { aboutSteps } from "../card";
import { StepsInText } from "../StepChips";

/** A question nobody can answer yet, and what the plan does with each answer. */
export function Fork({
  question,
  step,
  branches,
}: {
  question: string;
  step?: StepRef | null | undefined;
  branches: readonly BranchView[];
}) {
  const steps = step ? [step] : [];
  return (
    <div className="plan-fork" data-steps={aboutSteps(steps)}>
      <p>
        <PlainText text={question} />
        <StepsInText steps={steps} />
      </p>
      <ul>
        {branches.map(({ answer, then, odd = false }) => (
          <li key={answer} data-odd={odd}>
            <p>
              <PlainText text={answer} />
            </p>
            <ArrowRight aria-hidden />{" "}
            <p>
              <PlainText text={then} />
            </p>
          </li>
        ))}
      </ul>
    </div>
  );
}
