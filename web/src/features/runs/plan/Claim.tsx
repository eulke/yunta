import type { PlanPlace } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { Place } from "./Place";

/** What is true when the plan is done. */
export function Claim({
  text,
  before,
  place,
}: {
  text: string;
  before?: string | null | undefined;
  place: PlanPlace;
}) {
  return (
    <Place place={place} words={text}>
      <h3 className="plan-claim">
        <PlainText text={text} />
      </h3>
      {before ? (
        <p className="plan-quiet">
          <PlainText text={before} />
        </p>
      ) : null}
    </Place>
  );
}
