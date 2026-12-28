import type { DiffersRow } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { aboutSteps } from "./card";
import { PlanLink } from "./PlanLink";

/** What came out other than the plan said, with where to see it. */
export function Differs({ rows }: { rows: readonly DiffersRow[] }) {
  return (
    <ul className="plan-differs">
      {rows.map(({ what, why, step, link }) => (
        <li key={what} data-steps={aboutSteps(step ? [step] : [])}>
          <b>
            <PlainText text={what} />
          </b>
          <p>
            <PlainText text={why} /> <PlanLink link={link} about={what} />
          </p>
        </li>
      ))}
    </ul>
  );
}
