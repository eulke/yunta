import { useState } from "react";
import type { ScreenCaseView, ScreenItemView, ScreenView } from "../../../../protocol/generated";
import { PlainText } from "../../PlainText";
import { aboutSteps } from "../card";
import { StepChip } from "../StepChips";
import { NumbersKey } from "./NumbersKey";

/** A screen of the product as it is and as it will be, in each case the person chooses to see. */
export function Screens({
  heads: [before = "", after = ""],
  today,
  after: cases,
  choose,
  numbers,
}: {
  heads: readonly string[];
  today?: ScreenView | null | undefined;
  after: readonly ScreenCaseView[];
  choose?: string | null | undefined;
  numbers: string | null;
}) {
  // By its name, which outlives another card with the cases in another order.
  const [asked, setAsked] = useState<string | null>(null);
  const shown = cases.find(({ when }) => when === asked) ?? cases[0];
  return (
    <>
      <div className="plan-screens">
        {today ? (
          <div>
            <p>{before}</p>
            <Screen screen={today} />
          </div>
        ) : null}
        {shown ? (
          <div data-after>
            <p>
              <b>{after}</b> {numbers ? <NumbersKey says={numbers} /> : null}
            </p>
            <Screen screen={shown.screen} />
          </div>
        ) : null}
      </div>
      {choose ? (
        <p className="plan-cases">
          <span>{choose}</span>
          {cases.map(({ when }) => (
            <button
              key={when}
              type="button"
              aria-pressed={when === shown?.when}
              onClick={() => setAsked(when)}
            >
              {when}
            </button>
          ))}
        </p>
      ) : null}
    </>
  );
}

/** What stands over the lines of a table reads as one panel. */
function Screen({ screen: { name, items } }: { screen: ScreenView }) {
  const first = items[0]?.is === "button" ? items[0] : null;
  const under = first ? items.slice(1) : items;
  const from = under.findIndex(({ is }) => is === "row");
  const panel = from < 0 ? under : under.slice(0, from);
  const rows = from < 0 ? [] : under.slice(from);
  return (
    <div className="plan-screen">
      <header>
        <b>
          <PlainText text={name} />
        </b>
        {first ? <Item item={first} /> : null}
      </header>
      {panel.length > 0 ? (
        <div className="plan-panel" data-new={panel.some(({ step }) => step) || undefined}>
          {panel.map((item) => (
            <Item key={`${item.is}:${item.says.join()}`} item={item} />
          ))}
        </div>
      ) : null}
      {rows.length > 0 ? (
        <ul style={{ "--cells": Math.max(...rows.map(cellsOf)) }}>
          {rows.map((item) => (
            <Item key={`${item.is}:${item.says.join()}`} item={item} />
          ))}
        </ul>
      ) : null}
    </div>
  );
}

/** The columns a line of a table takes, one for the step that brings it included. */
function cellsOf({ says, step }: ScreenItemView): number {
  return says.length + (step ? 1 : 0);
}

/** One thing of a screen. It does nothing here: it is what the screen would show. */
function Item({ item: { is, says, step } }: { item: ScreenItemView }) {
  const chip = step ? <StepChip step={step} /> : null;
  const about = aboutSteps(step ? [step] : []);
  if (is === "row") {
    return (
      <li data-steps={about}>
        {says.map((text) => (
          <span key={text}>
            <PlainText text={text} />{" "}
          </span>
        ))}
        {chip}
      </li>
    );
  }
  return (
    <span className="plan-item" data-is={is} data-steps={about}>
      <span>
        <PlainText text={says.join(" ")} />
      </span>
      {chip}
    </span>
  );
}
