import { ArrowRightLeft } from "lucide-react";
import { UsageMeter } from "../../../components/UsageMeter";
import { markOf } from "../../../lib/marks";
import type { ThreadEntry } from "../../../protocol/generated";
import { spoken } from "../../models/relay";
import type { Step } from "../evidenceWords";
import { opensByItself } from "../rowsKept";
import { useRunScreen } from "../runScreen";
import { visitStands } from "../runView";
import { useOfWindow, useWindow } from "../useLiveRun";
import { Earlier } from "./Earlier";
import { StepBy } from "./SessionTalk";
import { StepInside } from "./StepInside";
import { Took, VisitRow } from "./VisitRow";

/** The work of one agent or command: a line, with everything it said and did inside, and last the
 *  visits before it. */
export function StepRow({
  entry,
  step,
  open,
}: {
  entry: ThreadEntry;
  step: Step;
  /** `undefined` until the person opens or closes it. */
  open: boolean | undefined;
}) {
  const { live } = useRunScreen();
  const { state } = step;
  // One that waits says who must answer, which only the run knows.
  const word = useOfWindow(live, ({ run }) => visitStands(run, step).word);
  const shows = open ?? opensByItself(step);
  const showsAuthor = step.by && (shows || !step.summary);
  return (
    <VisitRow
      id={entry.id}
      of={{ mark: markOf("VisitState", state), word }}
      label={step.label}
      visits={step.sign}
      over={step.over}
      says={showsAuthor ? <StepBy step={step} /> : step.summary}
      used={
        <>
          {step.model_changed && step.by && !showsAuthor ? <ModelChanged by={step.by} /> : null}
          <StepAmount step={step} />
        </>
      }
      when={<StepTook at={entry.at} step={step} />}
      open={shows}
    >
      <StepInside entry={entry.id} step={step} />
      <Earlier entry={entry.id} holder={step} />
    </VisitRow>
  );
}

/** Another model worked in a step whose row has no words left to say so. */
function ModelChanged({ by }: { by: string }) {
  const words = spoken(by);
  return (
    <span role="img" className="run-model-changed" aria-label={words} title={words}>
      <ArrowRightLeft aria-hidden />
    </span>
  );
}

/** What the step cost. One that works against a limit of its own shows how close it is to it. */
export function StepAmount({ step }: { step: Step }) {
  const amount = useWindow(useRunScreen().live).stepAmount(step);
  if (amount?.kind !== "of_its_limit") return amount?.says;
  return (
    <>
      <span aria-hidden="true">
        <UsageMeter of={amount.meter} size="line" />
      </span>
      <span className="sr-only">Used {amount.meter.reader}</span>
    </>
  );
}

/** Nothing for one that neither works nor ended: it waits, and nobody counts that as its time. */
export function StepTook({ at, step }: { at: number; step: Step }) {
  if (step.ended_at == null && step.state.kind !== "running") return null;
  return <Took at={at} ended={step.ended_at} />;
}
