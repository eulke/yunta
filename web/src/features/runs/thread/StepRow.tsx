import { ArrowRightLeft, ChevronDown } from "lucide-react";
import { useRef } from "react";
import { UsageMeter } from "../../../components/UsageMeter";
import type { ThreadEntry } from "../../../protocol/generated";
import { spoken } from "../../models/relay";
import { emptySays, type Step } from "../evidenceWords";
import { useRunScreen } from "../runScreen";
import { attemptSays } from "../runWindow";
import { span } from "../timeWords";
import { useClock, useWindow } from "../useLiveRun";
import { FindingRow } from "./FindingRow";
import { Mark } from "./Mark";
import { Talk } from "./SessionTalk";

/** The work of one agent or command: a line, with everything it said and did inside. */
export function StepRow({
  entry,
  step,
  open,
}: {
  entry: ThreadEntry;
  step: Step;
  /** `undefined` until the person opens or closes it: what works or failed is open. */
  open: boolean | undefined;
}) {
  const { fold } = useRunScreen();
  const row = useRef<HTMLButtonElement>(null);
  const shows = open ?? opensByItself(step);
  const says = shows ? (step.by ?? step.summary) : step.summary || step.by;
  return (
    <div className="run-step">
      <button
        ref={row}
        type="button"
        aria-expanded={shows}
        onClick={() => row.current && fold(entry.id, row.current, !shows)}
      >
        <Mark state={step.state} />
        <b>{step.label}</b>
        <span className="run-step-says">{says}</span>
        <span className="run-step-used">
          {step.model_changed && step.by && says !== step.by ? <ModelChanged by={step.by} /> : null}
          <StepAmount step={step} />
        </span>
        <StepTime at={entry.at} step={step} />
        <ChevronDown aria-hidden className="run-chevron" />
      </button>
      {shows ? <StepInside entry={entry.id} step={step} /> : null}
    </div>
  );
}

/** Whether a step shows what is inside before anybody opens it. */
export function opensByItself({ state }: Step): boolean {
  return state === "working" || state === "failed";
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
function StepAmount({ step }: { step: Step }) {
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

function StepTime({ at, step }: { at: number; step: Step }) {
  const began = new Date(at).toLocaleString();
  if (step.ended_at == null && step.state !== "working") return null;
  return (
    <span className="run-time" title={`Started ${began}`}>
      {step.ended_at == null ? <Elapsed since={at} /> : span(step.ended_at - at)}
    </span>
  );
}

export function Elapsed({ since }: { since: number }) {
  return span(Math.max(0, useClock(useRunScreen().live) - since));
}

function StepInside({ entry, step }: { entry: string; step: Step }) {
  return (
    <div className="run-inside">
      <EarlierAttempts step={step} />
      <Talk of={entry} sessions={step.sessions} working={step.state === "working"} />
      {step.output ? <pre className="run-output">{step.output}</pre> : null}
      {step.findings.length > 0 ? (
        <div className="run-findings">
          {step.findings.map((finding) => (
            <FindingRow key={finding.id} finding={finding} />
          ))}
        </div>
      ) : null}
      {step.sessions.length === 0 && !step.output && step.findings.length === 0 ? (
        <p className="run-quiet">{emptySays(step)}</p>
      ) : null}
      {step.why ? (
        <p className="run-fact">
          <Mark state={step.state} />
          <span>{step.why}</span>
        </p>
      ) : null}
    </div>
  );
}

/** The attempts of this visit that failed before the one the row tells. */
function EarlierAttempts({ step }: { step: Step }) {
  const run = useWindow(useRunScreen().live).run;
  // A step out of visits also failed, and tried nothing.
  const failed = (run?.failures ?? []).filter(
    ({ node, visit, kind }) => node === step.node && visit === step.visit && kind !== "cap",
  );
  const earlier = step.state === "failed" ? failed.slice(0, -1) : failed;
  if (earlier.length === 0) return null;
  return (
    <ul className="run-attempts">
      {earlier.map((failure, at) => (
        // biome-ignore lint/suspicious/noArrayIndexKey: the attempts of a visit only grow
        <li key={at}>
          <Mark state="failed" />
          <span>{attemptSays(at + 1, failure.exit_code)}</span>
        </li>
      ))}
    </ul>
  );
}
