import type { LaneView, Share, Tick } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";
import { aboutSteps, percent, WHOLE } from "../card";
import { StepsInText } from "../StepChips";

/** Letters that stay beside a lane on a phone, in lines of a word or two. */
const A_FEW_WORDS = 24;
/** The width of a letter of a moment, and of the line of moments on a phone, in pixels. */
const [LETTER, ON_A_PHONE] = [6.5, 200];

/** Moments along one line of time, a strip for each way: a long wait is an empty stretch. */
export function Strips({ lanes, ticks }: { lanes: readonly LaneView[]; ticks: readonly Tick[] }) {
  const isLong = lanes.some(({ name, says }) => Math.max(name.length, says.length) > A_FEW_WORDS);
  return (
    <div className="plan-strips" data-told={isLong ? "long" : "short"}>
      {lanes.map((lane) => (
        <Strip key={lane.name} lane={lane} />
      ))}
      <div aria-hidden="true" className="plan-strips-axis" data-turns={wouldTouch(ticks)}>
        <span>
          {ticks.map(({ at, label }) => (
            <span key={label} data-side={sideOf(at)} style={{ left: percent(at) }}>
              {label}
            </span>
          ))}
        </span>
      </div>
    </div>
  );
}

function Strip({ lane: { name, says, after, steps, end, at, gap } }: { lane: LaneView }) {
  return (
    <div className="plan-strip" data-after={after} data-steps={aboutSteps(steps)}>
      <p>
        <b>
          <PlainText text={name} />
        </b>{" "}
        <PlainText text={says} />
        <StepsInText steps={steps} />
      </p>{" "}
      <div>
        <div className="plan-band" style={{ width: percent(end) }}>
          <svg aria-hidden="true">
            {at.map((moment) => (
              <line
                key={moment}
                x1={within(moment, end)}
                x2={within(moment, end)}
                y1="0"
                y2="100%"
              />
            ))}
          </svg>
          {gap ? (
            <span style={{ left: within(gap.from, end), right: within(end - gap.to, end) }}>
              {gap.says}
            </span>
          ) : null}
        </div>
      </div>
    </div>
  );
}

/** Within this share of an end, a name around its moment would go out of the line. */
const NEAR = 500;

function sideOf(at: Share): "start" | "end" | undefined {
  return at < NEAR ? "start" : at > WHOLE - NEAR ? "end" : undefined;
}

/** Whether two names in a row are too near each other for one line of a phone. */
function wouldTouch(ticks: readonly Tick[]): boolean {
  return ticks.slice(1).some(({ at, label }, before) => {
    const other = ticks[before];
    if (!other) return false;
    const half = ((other.label.length + label.length) / 2) * LETTER;
    return ((at - other.at) / WHOLE) * ON_A_PHONE < half;
  });
}

/** A share of the whole line, as a share of the strip that ends at `end`. */
function within(at: Share, end: Share): string {
  return `${end > 0 ? (at / end) * 100 : 0}%`;
}
