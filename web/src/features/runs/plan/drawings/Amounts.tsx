import type { AmountChange } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";
import { aboutSteps, percent } from "../card";
import { StepsInText } from "../StepChips";

/** Letters that an amount of each column may have in all, for the names to keep a third of a phone
 *  beside them. */
const BESIDE_THE_NAMES = 24;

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
  const longest = (side: "today" | "after") =>
    Math.max(...[...rows, total].map((row) => row[side].length));
  const isLong = longest("today") + longest("after") > BESIDE_THE_NAMES;
  return (
    <table className={`plan-table plan-moved${isLong ? " plan-moved-long" : ""}`}>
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
          <Amount key={row.what} heads={[today, after]} row={row} />
        ))}
      </tbody>
      <tfoot>
        <Amount heads={[today, after]} row={total} />
      </tfoot>
    </table>
  );
}

function Amount({ heads, row }: { heads: readonly [string, string]; row: AmountChange }) {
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
            {was > 0 ? <i data-was style={{ width: percent(was) }} /> : null}
            {is > 0 ? <i style={{ width: percent(is) }} /> : null}
          </span>
        ) : null}
      </th>
      <td data-head={heads[0]}>{today}</td>
      <td data-head={heads[1]}>{after}</td>
    </tr>
  );
}
