import type { RunPlan } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { StepChip } from "../plan/StepChips";
import type { Chosen } from "./evidence";
import { StepProofs } from "./StepProofs";

/** Each step of a plan with what proves it, or why nothing does. */
export function ProofsEvidence({ read, chosen }: { read: RunPlan; chosen: Chosen | null }) {
  const { panes, plan } = read;
  return panes.steps.map(({ step: { id, number } }) => {
    const step = plan.steps.find((one) => one.id === id);
    const proves = !!step?.criteria?.length;
    if (!step || (!proves && !step.unproven)) return null;
    return (
      <section key={id} className="plan-proven">
        <h3>
          <StepChip step={{ id, number }} /> <PlainText text={step.title} />
        </h3>
        {step.unproven ? (
          <p>
            <PlainText text={step.unproven} />
          </p>
        ) : null}
        {proves ? <StepProofs step={step} read={read} chosen={chosen} /> : null}
      </section>
    );
  });
}
