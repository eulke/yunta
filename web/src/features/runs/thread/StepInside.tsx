import { markOf } from "../../../lib/marks";
import { emptySays, type Step } from "../evidenceWords";
import { Fact } from "./Fact";
import { FindingRow } from "./FindingRow";
import { Talk } from "./SessionTalk";

/** What a step said and did in one visit. */
export function StepInside({ entry, step }: { entry: string; step: Step }) {
  const { sessions, state, output, findings, why } = step;
  return (
    <>
      <Talk of={entry} sessions={sessions} working={state.kind === "running"} hasBy={!!step.by} />
      {output ? <pre className="run-output">{output}</pre> : null}
      {findings.length > 0 ? (
        <div className="run-findings">
          {findings.map((finding) => (
            <FindingRow key={finding.id} finding={finding} />
          ))}
        </div>
      ) : null}
      {sessions.length === 0 && !output && findings.length === 0 ? (
        <p className="run-quiet">{emptySays(step)}</p>
      ) : null}
      {why ? <Fact mark={markOf("VisitState", state)}>{why}</Fact> : null}
    </>
  );
}
