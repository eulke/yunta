import type { AmountBar, MoneyView } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { aboutSteps, percent } from "./card";
import { Place } from "./Place";
import { StepsInText } from "./StepChips";

/** Where the money of a plan goes, and what is left of its limit. */
export function Money({ money: { title, cap, rows, note, place } }: { money: MoneyView }) {
  return (
    <Place place={place} words={title}>
      <h4>
        <PlainText text={title} />
      </h4>
      {cap ? (
        <div className="plan-cap">
          <i aria-hidden="true">
            <i style={{ width: percent(cap.used) }} />
          </i>
          <p>
            <PlainText text={cap.says} />
          </p>
        </div>
      ) : null}
      <AmountBars rows={rows} />
      {note ? (
        <p className="plan-quiet plan-note">
          <PlainText text={note} />
        </p>
      ) : null}
    </Place>
  );
}

/** Amounts one under the other, each with its bar. */
export function AmountBars({ rows }: { rows: readonly AmountBar[] }) {
  return (
    <dl className="plan-amounts">
      {rows.map(({ what, steps, bar, amount }) => (
        <div key={what} data-steps={aboutSteps(steps)}>
          <dt>
            <PlainText text={what} />
            <StepsInText steps={steps} />
          </dt>{" "}
          <dd>{amount}</dd>
          <i aria-hidden="true">{bar > 0 ? <i style={{ width: percent(bar) }} /> : null}</i>
        </div>
      ))}
    </dl>
  );
}
