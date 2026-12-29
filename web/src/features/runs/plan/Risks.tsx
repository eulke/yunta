import type { RiskRow } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { aboutSteps, placeKey } from "./card";
import { PlaceActs } from "./Place";
import { StepsInText } from "./StepChips";
import { Changed } from "./Worded";

/** What could go wrong, how it would show and what is done then. */
export function Risks({
  named,
  heads: [what = "", shows = "", then = ""],
  rows,
}: {
  /** The id of the heading. */
  named: string;
  heads: readonly string[];
  rows: readonly RiskRow[];
}) {
  return (
    <table className="plan-table plan-risks" aria-labelledby={named}>
      <thead>
        <tr>
          <th scope="col">{what}</th>
          <th scope="col">{shows}</th>
          <th scope="col">{then}</th>
        </tr>
      </thead>
      <tbody>
        {rows.map((row) => (
          <tr
            key={placeKey(row.place)}
            data-place={placeKey(row.place)}
            data-steps={aboutSteps(row.steps)}
          >
            <th scope="row">
              <PlainText text={row.what} />
              <StepsInText steps={row.steps} />
              {row.changed ? <Changed /> : null}
            </th>
            <td data-head={shows}>
              <PlainText text={row.shows} />
            </td>
            <td data-head={then}>
              <PlainText text={row.then} />
              <PlaceActs place={row.place} words={row.what} />
            </td>
          </tr>
        ))}
      </tbody>
    </table>
  );
}
