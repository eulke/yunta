import type { ReactNode } from "react";
import type { TouchesPane, TouchRow } from "../../../protocol/generated";
import { HEADINGS } from "../evidenceWords";
import { PlainText } from "../PlainText";
import { aboutSteps } from "../plan/card";
import { StepChips } from "../plan/StepChips";

/** Every file a plan touches and everything outside of the repository, with the step that does. */
export function TouchesEvidence({ touches }: { touches: TouchesPane }) {
  const { rows, outside, nothing_outside: nothing } = touches;
  return (
    <>
      {rows.length > 0 ? (
        <section>
          <Rows rows={rows} name={({ what }) => <code>{what}</code>} />
        </section>
      ) : null}
      {outside.length > 0 || nothing ? (
        <section>
          <h3>{HEADINGS.outside}</h3>
          <Rows rows={outside} name={({ what }) => <PlainText text={what} />} />
          {nothing ? (
            <p>
              <PlainText text={nothing} />
            </p>
          ) : null}
        </section>
      ) : null}
    </>
  );
}

function Rows({ rows, name }: { rows: readonly TouchRow[]; name: (row: TouchRow) => ReactNode }) {
  if (rows.length === 0) return null;
  return (
    <ul className="plan-touches">
      {rows.map((row) => (
        <li key={`${row.touch}:${row.what}`} data-steps={aboutSteps(row.steps)}>
          <em data-touch={row.touch}>{row.says}</em>
          <p>
            {name(row)}
            {row.note ? (
              <small>
                <PlainText text={row.note} />
              </small>
            ) : null}
          </p>
          <StepChips steps={row.steps} />
        </li>
      ))}
    </ul>
  );
}
