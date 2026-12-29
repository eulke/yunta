import type { FirstRow } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { placeKey } from "./card";
import { Place } from "./Place";
import { PlanLink } from "./PlanLink";
import { Changed } from "./Worded";

/** What a person looks at before they answer. */
export function LookFirst({ rows }: { rows: readonly FirstRow[] }) {
  return rows.map(({ what, why, links, place, changed }, at) => (
    <Place key={keyOf(rows, at)} place={place} words={what}>
      <p>
        <b>
          <PlainText text={what} />
        </b>
        {changed ? <Changed /> : null}
      </p>
      <p>
        <PlainText text={why} />
        {links.map((link) => (
          <span key={link.label}>
            {" "}
            <PlanLink link={link} about={what} />
          </span>
        ))}
      </p>
    </Place>
  ));
}

/** Two rows can be about one place: a step nobody can take back that also changes a test. */
function keyOf(rows: readonly FirstRow[], at: number): string {
  const keys = rows.slice(0, at + 1).map(({ place }) => placeKey(place));
  const own = keys.at(-1) ?? "";
  return `${own}:${keys.filter((key) => key === own).length}`;
}
