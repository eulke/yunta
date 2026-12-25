import { ChevronDown } from "lucide-react";
import { useRef } from "react";
import type { ThreadEntry, ThreadEntryBody } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";
import { span } from "../runWindow";
import { useClock, useWindow } from "../useLiveRun";
import { FindingRow } from "./FindingRow";
import { Mark } from "./Mark";
import { SessionTalk } from "./SessionTalk";

export type Step = Extract<ThreadEntryBody, { kind: "step" }>;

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
        <StepTime at={entry.at} step={step} />
        <ChevronDown aria-hidden className="run-chevron" />
      </button>
      {shows ? <StepInside step={step} /> : null}
    </div>
  );
}

/** Whether a step shows what is inside before anybody opens it. */
export function opensByItself({ state }: Step): boolean {
  return state === "working" || state === "failed";
}

function StepTime({ at, step }: { at: number; step: Step }) {
  const began = new Date(at).toLocaleString();
  if (step.ended_at == null && step.state !== "working") return <span />;
  return (
    <span className="run-time" title={`Started ${began}`}>
      {step.ended_at == null ? <Elapsed since={at} /> : span(step.ended_at - at)}
    </span>
  );
}

export function Elapsed({ since }: { since: number }) {
  return span(Math.max(0, useClock(useRunScreen().live) - since));
}

function StepInside({ step }: { step: Step }) {
  return (
    <div className="run-inside">
      <EarlierAttempts step={step} />
      {step.sessions.map((session, at) => (
        <SessionTalk
          key={session}
          session={session}
          working={step.state === "working" && at === step.sessions.length - 1}
        />
      ))}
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
    </div>
  );
}

function emptySays({ does, state }: Step): string {
  if (state === "working") {
    return does === "agent" ? "Its agent is starting." : "Nothing printed yet.";
  }
  return does === "agent" ? "Its agent said nothing." : "It printed nothing.";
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
          <span>
            Attempt {at + 1} failed
            {failure.exit_code == null ? "" : ` · exit ${failure.exit_code}`}
          </span>
        </li>
      ))}
    </ul>
  );
}
