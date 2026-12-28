import type { AmountChange } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";
import { aboutSteps, percent } from "../card";
import { StepsInText } from "../StepChips";

/** Amounts as they are and as the plan leaves them, each pair with its two bars. */
export function Amounts({
  heads: [today = "", after = ""],
  rows,
  total,
}: {
  heads: readonly string[];
  rows: readonly AmountChange[];
  total: AmountChange;
}) {
  return (
    <table className="plan-table plan-moved">
      <thead>
        <tr>
          <td />
          <th scope="col">
            <i aria-hidden="true" data-was />
            {today}
          </th>
          <th scope="col">
            <i aria-hidden="true" />
            {after}
          </th>
        </tr>
      </thead>
      <tbody>
        {rows.map((row) => (
          <Amount key={row.what} row={row} />
        ))}
      </tbody>
      <tfoot>
        <Amount row={total} />
      </tfoot>
    </table>
  );
}

function Amount({ row }: { row: AmountChange }) {
  const { what, steps, today, after, today_bar: was, after_bar: is } = row;
  return (
    <tr data-steps={aboutSteps(steps)}>
      <th scope="row">
        <span>
          <PlainText text={what} />
          <StepsInText steps={steps} />
        </span>
        {was > 0 || is > 0 ? (
          <span aria-hidden="true" className="plan-pair">
            <i data-was style={{ width: percent(was) }} />
            <i style={{ width: percent(is) }} />
          </span>
        ) : null}
      </th>
      <td>{today}</td>
      <td>{after}</td>
    </tr>
  );
}
