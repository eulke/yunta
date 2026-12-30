import type { SourcesPane } from "../../../protocol/generated";
import { HEADINGS } from "../evidenceWords";
import { PlainText } from "../PlainText";
import { PlainItems } from "./PlainItems";

/** What the planner read to write the plan, what it could not, and who it was. */
export function SourcesEvidence({ sources: { read, missed, planned_by: by } }: Props) {
  return (
    <>
      <PlainItems title={HEADINGS.read} items={read} />
      <PlainItems title={HEADINGS.missed} items={missed} />
      {by ? (
        <section>
          <h3>{HEADINGS.planned_by}</h3>
          <p>
            <PlainText text={by} />
          </p>
        </section>
      ) : null}
    </>
  );
}

interface Props {
  readonly sources: SourcesPane;
}
