import { Sign } from "../../../components/count/Sign";
import { markOf } from "../../../lib/marks";
import type { OutcomeRow } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { placeKey, SIGNS } from "./card";
import { PlaceActs } from "./Place";
import { useFollow } from "./useFollow";
import { Worded } from "./Worded";

/** Each thing that will be different, as it is and as it will be, with how it is checked. */
export function Outcomes({
  named,
  heads: [what = "", today = "", after = ""],
  rows,
  note,
}: {
  /** The id of the heading. */
  named: string;
  heads: readonly string[];
  rows: readonly OutcomeRow[];
  note?: string | null | undefined;
}) {
  return (
    <>
      <table className="plan-table plan-outcomes" aria-labelledby={named}>
        <thead>
          <tr>
            <th scope="col">{what}</th>
            <th scope="col">{today}</th>
            <th scope="col">{after}</th>
          </tr>
        </thead>
        <tbody>
          {rows.map((row) => (
            <tr key={placeKey(row.place)} data-place={placeKey(row.place)} data-stands={row.stands}>
              <th scope="row">
                <span className="plan-what">
                  <PlainText text={row.what} />
                </span>
                <Checked row={row} />
              </th>
              <td data-head={today}>
                <PlainText text={row.today} />
              </td>
              <td data-head={after} className="plan-after">
                {row.stands === "dropped" ? (
                  <s>
                    <Worded worded={row.after} />
                  </s>
                ) : (
                  <Worded worded={row.after} />
                )}
                {row.worse ? <em className="plan-worse">{SIGNS.worse}</em> : null}
                <PlaceActs place={row.place} words={row.what} />
              </td>
            </tr>
          ))}
        </tbody>
      </table>
      {note ? (
        <p className="plan-table-note">
          <PlainText text={note} />
        </p>
      ) : null}
    </>
  );
}

/** How it is checked, or what came of it. The words say it: the sign only finds it sooner. */
function Checked({ row: { checked, stands, evidence } }: { row: OutcomeRow }) {
  const follow = useFollow();
  const isJudged = stands === "holds" || stands === "fails";
  const says = (
    <>
      {isJudged ? <Sign of={markOf("OutcomeStands", stands)} /> : null}
      <span>
        <PlainText text={checked} />
      </span>
    </>
  );
  return evidence ? (
    <button
      type="button"
      className="plan-checked"
      onClick={() => follow({ kind: "evidence", evidence })}
    >
      {says}
    </button>
  ) : (
    <span className="plan-checked">{says}</span>
  );
}
