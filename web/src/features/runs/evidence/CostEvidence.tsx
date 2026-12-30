import type { CostPane } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { AmountBars } from "../plan/Money";

/** What the cost of a plan pays for, and where the figure comes from. */
export function CostEvidence({ cost: { rows, notes } }: { cost: CostPane }) {
  return (
    <>
      {rows.length > 0 ? <AmountBars rows={rows} /> : null}
      {notes.map((note) => (
        <p key={note} className="run-quiet">
          <PlainText text={note} />
        </p>
      ))}
    </>
  );
}
