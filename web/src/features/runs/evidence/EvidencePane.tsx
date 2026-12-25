import { X } from "lucide-react";
import { useMemo } from "react";
import type { FindingView, RunThread } from "../../../protocol/generated";
import { RecordEvidence } from "../record/RecordEvidence";
import { useRunScreen } from "../runScreen";
import { useWindow } from "../useLiveRun";
import { ChoiceWords } from "./ChoiceWords";
import { type Chosen, type Evidence, planOf, proofsOf } from "./evidence";
import { FileEvidence } from "./FileEvidence";
import { FindingsEvidence, findingsOf } from "./FindingsEvidence";
import { PlanEvidence, preparedBy } from "./PlanEvidence";
import { RoundEvidence } from "./RoundEvidence";
import { TaskEvidence } from "./TaskEvidence";

/** The id of the button that closes the evidence, which takes the focus when it opens. */
export const CLOSE_EVIDENCE = "run-close-evidence";
/** The id of the part of the pane that scrolls. */
const EVIDENCE_BODY = "run-evidence-body";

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
  const title = titleOf(thread, evidence);
  return (
    <aside className="run-side" aria-label={title}>
      <header>
        <h2>{title}</h2>
        <button type="button" id={CLOSE_EVIDENCE} onClick={onClose}>
          <X aria-hidden />
          Close
        </button>
      </header>
      {/* Another thing starts at its top. */}
      <div
        key={evidence.kind === "record" ? evidence.section : title}
        id={EVIDENCE_BODY}
        className="run-side-body"
      >
        <Shown thread={thread} evidence={evidence} chosen={chosen} />
      </div>
    </aside>
  );
}

function titleOf(thread: RunThread | null, evidence: Evidence): string {
  const plan = planOf(thread, evidence);
  switch (evidence.kind) {
    case "task":
      return plan?.tasks.find(({ id }) => id === evidence.task)?.title ?? evidence.task;
    case "choice":
      return plan?.choices.find(({ id }) => id === evidence.choice)?.question ?? evidence.choice;
    case "plan":
      return "The rest of the plan";
    case "file":
      return evidence.path;
    case "findings":
      return evidence.finding === null ? "Findings" : "Finding";
    case "round":
      return "The round before";
    case "record":
      return "Record";
  }
}

function Shown({
  thread,
  evidence,
  chosen,
}: {
  thread: RunThread | null;
  evidence: Evidence;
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
  const plan = planOf(thread, evidence);
  if (!plan) return <p className="run-quiet">No plan of this run has it.</p>;
  if (evidence.kind === "plan") {
    return (
      <PlanEvidence
        plan={plan}
        preparedBy={preparedBy(thread.entries, plan)}
        section={evidence.section}
        chosen={chosen}
      />
    );
  }
  if (evidence.kind === "choice") {
    const choice = plan.choices.find(({ id }) => id === evidence.choice);
    return choice ? (
      <>
        <p>
          <b>{choice.choice}</b>
        </p>
        <ChoiceWords document={plan.document} choice={choice} />
      </>
    ) : null;
  }
  const task = plan.tasks.find(({ id }) => id === evidence.task);
  return task ? (
    <TaskEvidence
      document={plan.document}
      proofs={proofsOf(plan.tasks)}
      task={task}
      chosen={chosen}
      findings={findings}
    />
  ) : null;
}

/** The same list while the thread stays the same. */
function useFindings(thread: RunThread | null): readonly FindingView[] {
  const entries = thread?.entries;
  return useMemo(
    () => findingsOf((entries ?? []).flatMap(({ body }) => (body.kind === "step" ? [body] : []))),
    [entries],
  );
}
