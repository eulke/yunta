import type { StepRef } from "../../../protocol/generated";
import { useFollow } from "./useFollow";

/** Steps of the plan by their numbers. Each opens its step beside the card. */
export function StepChips({ steps }: { steps: readonly StepRef[] }) {
  if (steps.length === 0) return null;
  return (
    <span className="plan-chips">
      {steps.map((step) => (
        <StepChip key={step.id} step={step} />
      ))}
    </span>
  );
}

/** The same after a text, where a number alone would read as an amount: the word goes before it. */
export function StepsInText({ steps }: { steps: readonly StepRef[] }) {
  if (steps.length === 0) return null;
  return (
    <>
      {/* The room before them is of the space, which goes away when they start a line. */}
      <span className="plan-gap"> </span>
      <span className="plan-chips">
        <small aria-hidden="true">{steps.length > 1 ? "steps" : "step"}</small>
        {steps.map((step) => (
          <StepChip key={step.id} step={step} />
        ))}
      </span>
    </>
  );
}

export function StepChip({ step: { id, number } }: { step: StepRef }) {
  const follow = useFollow();
  return (
    <button
      type="button"
      className="plan-chip"
      aria-label={`Step ${number}`}
      data-steps={id}
      onClick={() => follow({ kind: "evidence", evidence: { kind: "step", step: id } })}
    >
      <span className="plan-number">{number}</span>
    </button>
  );
}
