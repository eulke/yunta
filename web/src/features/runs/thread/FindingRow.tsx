import type { FindingSeverity, FindingView } from "../../../protocol/generated";
import { useRunScreen } from "../runScreen";

/** What a reviewer found, as a row that opens it. */
export function FindingRow({ finding }: { finding: FindingView }) {
  const { open } = useRunScreen();
  return (
    <button
      type="button"
      className="run-row run-finding"
      onClick={() => open({ kind: "findings", finding: finding.id })}
    >
      <Severity of={finding.severity} />
      <strong>{finding.summary}</strong>
      <em>{finding.settled ? "settled" : ""}</em>
      {finding.location ? (
        <small>
          <code>{finding.location}</code>
        </small>
      ) : null}
    </button>
  );
}

export function Severity({ of }: { of: FindingSeverity }) {
  return (
    <span className="run-severity" data-severity={of}>
      {of}
    </span>
  );
}
