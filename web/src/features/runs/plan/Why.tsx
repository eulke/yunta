import { Fragment } from "react";
import type { PlanPlace } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { Place } from "./Place";

/** Why it is worth doing, and where that comes from. */
export function Why({
  text,
  from,
  place,
}: {
  text: string;
  from: readonly string[];
  place: PlanPlace;
}) {
  return (
    <Place place={place} words={text}>
      <p className="plan-prose">
        <PlainText text={text} />
      </p>
      {from.length > 0 ? (
        <p className="plan-from">
          {from.map((source, at) => (
            <Fragment key={source}>
              {at > 0 ? " · " : null}
              <PlainText text={source} />
            </Fragment>
          ))}
        </p>
      ) : null}
    </Place>
  );
}
