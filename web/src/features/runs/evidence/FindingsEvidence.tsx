import { memo } from "react";
import type { FindingView } from "../../../protocol/generated";
import { besideSays, findingAdds, placeIn, SENTENCES } from "../evidenceWords";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { Severity } from "../thread/FindingRow";
import { NotesOn, PlaceActs } from "./PlaceActs";

/** What the reviewers found, whole. */
export const FindingsEvidence = memo(function FindingsEvidence({
  findings,
}: {
  findings: readonly FindingView[];
}) {
  if (findings.length === 0) return <p className="run-quiet">{SENTENCES.no_findings}</p>;
  return findings.map((finding) => <Finding key={finding.id} finding={finding} />);
});

function Finding({ finding }: { finding: FindingView }) {
  const { id, severity, summary, detail } = finding;
  const part = { kind: "finding", id } as const;
  return (
    <section>
      <p>
        <Severity of={severity} /> <code>{id}</code>
        {besideSays(finding).slice(id.length)}
      </p>
      <p>
        <b>
          <PlainText text={summary} />
        </b>
      </p>
      {detail ? (
        <p>
          <PlainText text={detail} />
        </p>
      ) : null}
      <Place of={finding} />
      {findingAdds(finding).map((says) => (
        <p key={says} className="run-quiet">
          <PlainText text={says} />
        </p>
      ))}
      <NotesOn part={part} document={null} />
      <PlaceActs place={{ part, passage: null, document: null, removed: false, words: summary }} />
    </section>
  );
}

/** Where a finding is. A file the run changed opens at its line. */
function Place({ of }: { of: FindingView }) {
  const { live, open } = useRunScreen();
  const { location } = of;
  if (!location) return null;
  const place = placeIn(live.model.thread?.entries ?? [], of);
  const chosen = place?.lines ? { block: "", passage: place.lines } : null;
  return (
    <p>
      {place ? (
        <button
          type="button"
          className="run-link"
          onClick={() => open({ kind: "file", path: place.path }, chosen)}
        >
          <code>{location}</code>
        </button>
      ) : (
        <code>{location}</code>
      )}
    </p>
  );
}
