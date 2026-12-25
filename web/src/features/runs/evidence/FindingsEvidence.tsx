import { memo } from "react";
import type { FindingView } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { useRunScreen } from "../runScreen";
import { Severity } from "../thread/FindingRow";
import { chosenAt } from "./evidence";
import { NotesOn, PlaceActs } from "./PlaceActs";

/** What the reviewers found, whole. */
export const FindingsEvidence = memo(function FindingsEvidence({
  findings,
}: {
  findings: readonly FindingView[];
}) {
  if (findings.length === 0) return <p className="run-quiet">No reviewer found anything.</p>;
  return findings.map((finding) => <Finding key={finding.id} finding={finding} />);
});

function Finding({ finding }: { finding: FindingView }) {
  const {
    id,
    severity,
    summary,
    detail,
    location,
    answer,
    settled,
    proposed_criterion: check,
  } = finding;
  const part = { kind: "finding", id } as const;
  return (
    <section>
      <p>
        <Severity of={severity} /> <code>{id}</code>
        {settled ? " · settled" : ""}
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
      {location ? <Place at={location} /> : null}
      {check ? (
        <p className="run-quiet">
          It proposes to check: <PlainText text={check} />
        </p>
      ) : null}
      {answer ? (
        <p className="run-quiet">
          Answered: <PlainText text={answer} />
        </p>
      ) : null}
      <NotesOn part={part} />
      <PlaceActs place={{ part, passage: null, document: null, removed: false, words: summary }} />
    </section>
  );
}

/** Where a finding is. A file the run changed opens at its line. */
function Place({ at }: { at: string }) {
  const { live, open } = useRunScreen();
  const [, path = at, lines] = /^(.*?)(?::(\d+(?:-\d+)?))?$/.exec(at) ?? [];
  const isChanged = live.model.thread?.entries.some(
    ({ body }) => body.kind === "changes" && body.files.some((file) => file.path === path),
  );
  return (
    <p>
      {isChanged ? (
        <button
          type="button"
          className="run-link"
          onClick={() => open({ kind: "file", path }, lines ? chosenAt({ lines }) : null)}
        >
          <code>{at}</code>
        </button>
      ) : (
        <code>{at}</code>
      )}
    </p>
  );
}

/** Every finding of the thread, as its last review left it: the open ones first. */
export function findingsOf(
  steps: readonly { readonly findings: readonly FindingView[] }[],
): readonly FindingView[] {
  const last = new Map(steps.flatMap(({ findings }) => findings).map((one) => [one.id, one]));
  const all = [...last.values()];
  return [...all.filter(({ settled }) => !settled), ...all.filter(({ settled }) => settled)];
}
