import { X } from "lucide-react";
import { useMemo } from "react";
import type { FindingView, RunThread } from "../../../protocol/generated";
import { findingsOf, HEADINGS, SENTENCES } from "../evidenceWords";
import { PlainText } from "../PlainText";
import { stepsOf } from "../plan/card";
import { RecordEvidence } from "../record/RecordEvidence";
import { useRunScreen } from "../runScreen";
import { useWindow } from "../useLiveRun";
import { type Chosen, type Evidence, type PlanInThread, planOf, searchOf } from "./evidence";
import { FileEvidence } from "./FileEvidence";
import { FindingsEvidence } from "./FindingsEvidence";
import { PlanEvidence, useReadPlan } from "./PlanEvidence";
import { RoundEvidence } from "./RoundEvidence";

/** The id of the button that closes the evidence, which takes the focus when it opens. */
export const CLOSE_EVIDENCE = "run-close-evidence";

/** One thing of the run, beside its thread or over it. */
export function EvidencePane({
  evidence,
  chosen,
  onClose,
}: {
  evidence: Evidence;
  chosen: Chosen | null;
  onClose: () => void;
}) {
  const { live } = useRunScreen();
  const { thread } = useWindow(live);
  const of = useSamePlan(planOf(thread, evidence));
  const title = useTitle(evidence, of);
  return (
    <aside className="run-side" aria-label={title.replaceAll("`", "")}>
      <header>
        <h2>
          <PlainText text={title} />
        </h2>
        <button type="button" id={CLOSE_EVIDENCE} onClick={onClose}>
          <X aria-hidden />
          Close
        </button>
      </header>
      {/* Another thing starts at its top. */}
      <div key={JSON.stringify(searchOf(evidence))} className="run-side-body">
        <Shown thread={thread} evidence={evidence} of={of} chosen={chosen} />
      </div>
    </aside>
  );
}

function useTitle(evidence: Evidence, of: PlanInThread | null): string {
  const { data } = useReadPlan(of);
  switch (evidence.kind) {
    case "step": {
      const row = of && stepsOf(of.plan.card.blocks).find(({ step }) => step.id === evidence.step);
      return row ? `${row.step.number}. ${row.title.text}` : evidence.step;
    }
    case "proofs":
      return HEADINGS.proofs;
    case "touches":
      return HEADINGS.touches;
    case "cost":
      return data?.panes.cost.title ?? (of && nameOfTheCost(of)) ?? "";
    case "sources":
      return HEADINGS.sources;
    case "file":
      return evidence.path;
    case "findings":
      return evidence.finding === null ? HEADINGS.findings : "Finding";
    case "round":
      return HEADINGS.round;
    case "record":
      return "Record";
  }
}

/** What the card calls the cost of its plan, until its pane is read. */
function nameOfTheCost({ plan: { card } }: PlanInThread): string | undefined {
  const facts = card.blocks.flatMap(({ body }) => (body.kind === "facts" ? body.facts : []));
  return facts.find(({ evidence }) => evidence?.kind === "cost")?.name;
}

function Shown({
  thread,
  evidence,
  of,
  chosen,
}: {
  thread: RunThread | null;
  evidence: Evidence;
  /** The plan it is of. */
  of: PlanInThread | null;
  chosen: Chosen | null;
}) {
  const findings = useFindings(thread);
  switch (evidence.kind) {
    case "file":
      return <FileEvidence path={evidence.path} chosen={chosen} />;
    case "record":
      return <RecordEvidence section={evidence.section} />;
    case "round":
      return <RoundEvidence decision={evidence.decision} />;
    default:
  }
  if (!thread) return null;
  if (evidence.kind === "findings") {
    const { finding } = evidence;
    const shown = finding === null ? findings : findings.filter(({ id }) => id === finding);
    return <FindingsEvidence findings={shown} />;
  }
  if (!of) return <p className="run-quiet">{SENTENCES.no_plan}</p>;
  return <PlanEvidence of={of} evidence={evidence} chosen={chosen} findings={findings} />;
}

/** The same plan while its entry says the same, for what it shows not to be painted again. */
function useSamePlan(of: PlanInThread | null): PlanInThread | null {
  const { entry, plan } = of ?? {};
  return useMemo(() => (entry !== undefined && plan ? { entry, plan } : null), [entry, plan]);
}

/** The same list while the thread stays the same. */
function useFindings(thread: RunThread | null): readonly FindingView[] {
  const entries = thread?.entries;
  return useMemo(() => findingsOf(entries ?? []), [entries]);
}
