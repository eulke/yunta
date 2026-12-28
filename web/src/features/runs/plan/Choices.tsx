import { Check } from "lucide-react";
import { type ReactNode, useRef } from "react";
import type { ChoiceView, OptionView } from "../../../protocol/generated";
import { PlainText } from "../PlainText";
import { headingId, placeKey, useCardOnScreen } from "./card";
import { Place } from "./Place";
import { PlanLink } from "./PlanLink";
import { StepsInText } from "./StepChips";
import { useMoreAside } from "./useMoreAside";
import { Changed } from "./Worded";

/** What the plan chose for the person, with the other ways: any of them can go in their note. */
export function Choices({ rows }: { rows: readonly ChoiceView[] }) {
  return rows.map((choice) => <Choice key={placeKey(choice.place)} choice={choice} />);
}

function Choice({ choice }: { choice: ChoiceView }) {
  const { question, steps, changed, compared_on: criteria, options, place } = choice;
  const { entry } = useCardOnScreen();
  const named = headingId(entry, placeKey(place));
  // A note on a choice is about what the plan took.
  const words = options.find(({ picked }) => picked)?.name ?? question;
  return (
    <Place place={place} words={words} steps={steps} className="plan-choice">
      <h4>
        <span id={named}>
          <PlainText text={question} />
        </span>
        <StepsInText steps={steps} />
        {changed ? <Changed /> : null}
      </h4>
      {criteria.length > 0 ? (
        <Compared named={named} criteria={criteria} options={options} />
      ) : (
        <ul className="plan-options">
          {options.map((option) => (
            <li key={option.name} data-option data-picked={option.picked ?? false}>
              <span className="plan-radio">{option.picked ? <Check aria-hidden /> : null}</span>
              <p>
                <b>
                  <PlainText text={option.name} />
                </b>
                <Taken option={option} /> <PlainText text={option.says} />
              </p>
              {option.link ? <PlanLink link={option.link} about={option.name} /> : null}
            </li>
          ))}
        </ul>
      )}
    </Place>
  );
}

/** The options that fit side by side in the narrowest card, with their words still whole. */
const FIT = 3;

/** Options compared on the same things, side by side. */
function Compared({
  named,
  criteria,
  options,
}: {
  named: string;
  criteria: readonly string[];
  options: readonly OptionView[];
}) {
  const table = (
    <table
      className="plan-table plan-compared"
      aria-labelledby={named}
      style={{ "--options": options.length }}
    >
      <thead>
        <tr>
          <td />
          {options.map((option) => (
            <th key={option.name} scope="col" data-picked={option.picked ?? false}>
              <span>
                {option.picked ? <Check aria-hidden /> : null}
                <PlainText text={option.name} />
              </span>
              <Taken option={option} />
              {option.says ? (
                <small>
                  <PlainText text={option.says} />
                </small>
              ) : null}
            </th>
          ))}
        </tr>
      </thead>
      <tbody>
        {criteria.map((criterion, at) => (
          <tr key={criterion}>
            <th scope="row">
              <PlainText text={criterion} />
            </th>
            {options.map(({ name, picked = false, values }) => (
              <td key={name} data-picked={picked}>
                <PlainText text={values[at] ?? ""} />
              </td>
            ))}
          </tr>
        ))}
      </tbody>
      {options.some(({ link }) => link) ? (
        <tfoot>
          <tr>
            <td />
            {options.map(({ name, picked = false, link }) => (
              <td key={name} data-picked={picked}>
                {link ? <PlanLink link={link} about={name} /> : null}
              </td>
            ))}
          </tr>
        </tfoot>
      ) : null}
    </table>
  );
  return options.length > FIT ? <MoreOptions named={named}>{table}</MoreOptions> : table;
}

/** More options than fit, which go on past the edge. */
function MoreOptions({ named, children }: { named: string; children: ReactNode }) {
  const box = useRef<HTMLElement>(null);
  useMoreAside(box, named);
  return (
    // biome-ignore lint/a11y/noNoninteractiveTabindex: a keyboard scrolls what has the focus
    <section ref={box} className="plan-more-options" aria-labelledby={named} tabIndex={0}>
      {children}
    </section>
  );
}

/** The one the plan takes, for who cannot see its sign. */
function Taken({ option }: { option: OptionView }) {
  return option.picked ? <span className="sr-only"> the plan takes it</span> : null;
}
