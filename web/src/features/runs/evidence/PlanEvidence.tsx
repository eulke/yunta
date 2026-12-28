import { memo, useMemo } from "react";
import type { FindingView, RunPlan } from "../../../protocol/generated";
import { useRunPlan } from "../../../protocol/queries";
import { SENTENCES } from "../evidenceWords";
import { CardOnScreenContext, versionOf } from "../plan/card";
import { useRunScreen } from "../runScreen";
import { CostEvidence } from "./CostEvidence";
import type { Chosen, Evidence, PlanInThread } from "./evidence";
import { ProofsEvidence } from "./ProofsEvidence";
import { Reading } from "./Reading";
import { SourcesEvidence } from "./SourcesEvidence";
import { StepEvidence } from "./StepEvidence";
import { TouchesEvidence } from "./TouchesEvidence";

/** The plan `of` with what it says beside its card. Another card of it reads it again. */
export function useReadPlan(of: PlanInThread | null) {
  const { live } = useRunScreen();
  return useRunPlan(live.model.id, of?.plan.document ?? null, of ? versionOf(of.plan.card) : 0);
}

/** What stands beside a plan's card: one of its steps, or what one of its links leads to. */
export const PlanEvidence = memo(function PlanEvidence({
  of,
  evidence,
  chosen,
  findings,
}: {
  of: PlanInThread;
  evidence: Extract<Evidence, { document: string | null }>;
  chosen: Chosen | null;
  findings: readonly FindingView[];
}) {
  const query = useReadPlan(of);
  const {
    entry,
    plan: { document },
  } = of;
  const on = useMemo(() => ({ entry, document }), [entry, document]);
  const shown = (read: RunPlan) => {
    switch (evidence.kind) {
      case "step": {
        const pane = read.panes.steps.find(({ step }) => step.id === evidence.step);
        return pane ? (
          <StepEvidence
            plan={of.plan}
            pane={pane}
            read={read}
            chosen={chosen}
            findings={findings}
          />
        ) : (
          <p className="run-quiet">{SENTENCES.no_step}</p>
        );
      }
      case "proofs":
        return <ProofsEvidence read={read} chosen={chosen} />;
      case "touches":
        return <TouchesEvidence touches={read.panes.touches} />;
      case "cost":
        return <CostEvidence cost={read.panes.cost} />;
      case "sources":
        return <SourcesEvidence sources={read.panes.sources} />;
    }
  };
  return (
    <CardOnScreenContext value={on}>
      <Reading query={query} what="the plan">
        {shown}
      </Reading>
    </CardOnScreenContext>
  );
});
