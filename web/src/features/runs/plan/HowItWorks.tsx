import type { FollowView, PlanPlace, TitledParts } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { aboutSteps } from "./card";
import { Parts } from "./drawings/Parts";
import { Place } from "./Place";
import { StepsInText } from "./StepChips";
import { Changed } from "./Worded";

/** How it works once it is done: in words, by its parts, and with a real case followed. */
export function HowItWorks({
  heading,
  text,
  parts,
  follow,
  changed,
  place,
}: {
  heading: string;
  text?: string | null | undefined;
  parts?: TitledParts | null | undefined;
  follow?: FollowView | null | undefined;
  changed: boolean;
  place: PlanPlace;
}) {
  return (
    <Place place={place} words={text || heading}>
      {text || changed ? (
        <p className="plan-prose">
          {text ? <PlainText text={text} /> : null}
          {changed ? <Changed /> : null}
        </p>
      ) : null}
      {parts ? (
        <div className="plan-under">
          <h4>
            <PlainText text={parts.title} />
          </h4>
          <Parts parts={parts.parts} />
        </div>
      ) : null}
      {follow ? (
        <div className="plan-under">
          <h4>
            <PlainText text={follow.title} />
          </h4>
          <ol className="plan-follow">
            {follow.rows.map(({ at, what, steps }) => (
              <li key={`${at}:${what}`} data-steps={aboutSteps(steps)}>
                <b>
                  <PlainText text={at} />
                </b>{" "}
                <p>
                  <PlainText text={what} />
                  <StepsInText steps={steps} />
                </p>
              </li>
            ))}
          </ol>
        </div>
      ) : null}
    </Place>
  );
}
