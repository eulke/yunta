// What the run uses: the meter and the card it opens into. The card says how much,
// who used it, what is left of their plans and who pays, and leads to the limit and to the record.

import { Picker, PickerList } from "../../components/Picker";
import { resetsAt } from "../../components/QuotaWindows";
import { LevelMark, LimitBar, MeterAmount, UsageMeter } from "../../components/UsageMeter";
import { ALL_OF_IT } from "../../lib/meterLevel";
import type { Meter } from "../../protocol/generated";
import { ProviderMark } from "../models/ProviderMark";
import { useRunScreen } from "./runScreen";
import { OPEN_USAGE, RAISE_THE_LIMIT, type UsageAct, type UsageCard } from "./runWindow";
import { lengthOf, type ModelRow, type NamedAmount, type PlanWindow } from "./usageWords";
import { useClock, useWindow } from "./useLiveRun";

/** The id of the meter, which takes the focus back from what its card opened. */
export const USAGE_BUTTON = "run-usage-button";
const USAGE_CARD = "run-usage-card";

export function RunMeter() {
  const { live } = useRunScreen();
  const model = useWindow(live);
  const now = useClock(live);
  const meter = model.run?.usage.meter;
  if (!meter) return null;
  const card = model.usageCard(now);
  const { level, percent } = meter;
  const act = (does: UsageAct) => live.act({ kind: "usage", act: does });
  return (
    <Picker
      label="Usage"
      sheetTitle="Usage"
      align="end"
      startAt={USAGE_CARD}
      open={card !== null}
      onOpenChange={(open) => act(open ? "open" : "close")}
      trigger={
        <button
          type="button"
          id={USAGE_BUTTON}
          className="run-meter"
          data-level={level}
          title={`Run usage · ${meter.reader}`}
          aria-label={`Used ${spoken(meter)}`}
        >
          {percent != null ? (
            <svg
              className="run-arc usage-mark"
              data-level={level}
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              strokeWidth="2.6"
              aria-hidden
            >
              <circle cx="10" cy="10" r="7.5" opacity=".23" />
              <circle
                cx="10"
                cy="10"
                r="7.5"
                pathLength={ALL_OF_IT}
                strokeDasharray={`${Math.min(percent, ALL_OF_IT)} ${ALL_OF_IT}`}
                transform="rotate(-90 10 10)"
              />
              {level !== "clear" ? (
                <path d="M10 6.5v4M10 13.5v.1" strokeWidth="2" strokeLinecap="round" />
              ) : null}
            </svg>
          ) : level === "clear" ? (
            "Used "
          ) : (
            <LevelMark level={level} />
          )}
          <MeterAmount of={meter} compact />
        </button>
      }
    >
      {card ? <Card card={card} now={now} act={act} /> : null}
    </Picker>
  );
}

function spoken({ amount, aside, reader }: Meter): string {
  const seen = [amount, aside].filter(Boolean).join(" ");
  return reader.startsWith(seen) ? reader : `${seen}, ${reader}`;
}

function Card({
  card: { meter, parts, models, plans, whoPays, raisesTheLimit },
  now,
  act,
}: {
  card: UsageCard;
  now: number;
  act: (does: UsageAct) => void;
}) {
  return (
    <>
      <PickerList id={USAGE_CARD} tabIndex={0}>
        <section className="usage-card-part">
          <UsageMeter of={meter} size="block" />
          {parts.length > 0 ? <Parts of={meter} parts={parts} /> : null}
        </section>
        {models.length > 0 ? <Models models={models} /> : null}
        {plans.length > 0 ? <Plans plans={plans} now={now} /> : null}
      </PickerList>
      <footer className="usage-card-foot">
        {whoPays ? <p>{whoPays}</p> : null}
        {raisesTheLimit ? (
          <button type="button" className="picker-link" onClick={() => act("raise_the_limit")}>
            {RAISE_THE_LIMIT}
          </button>
        ) : null}
        <button type="button" className="picker-link" onClick={() => act("open_record")}>
          {OPEN_USAGE}
        </button>
      </footer>
    </>
  );
}

const DRAWN_AS = {
  Spent: "spent",
  "In progress": "in_progress",
  Reserved: "reserved",
  Left: null,
  Limit: null,
} as const satisfies Record<NamedAmount["name"], string | null>;

function Parts({ of: { bar, level }, parts }: { of: Meter; parts: readonly NamedAmount[] }) {
  return (
    <ul className="usage-card-parts">
      {parts.map(({ name, says }) => {
        const part = bar ? DRAWN_AS[name] : null;
        return (
          <li key={name}>
            {part ? <LimitBar parts={{ [part]: 1 }} limit={1} level={level} aria-hidden /> : null}
            {name} {says}
          </li>
        );
      })}
    </ul>
  );
}

function Models({ models }: { models: readonly ModelRow[] }) {
  // One of several that has no price has no length beside the dollars of the others.
  const measure = models.some(({ cost }) => cost) ? "cost" : "tokens";
  return (
    <section className="usage-card-part">
      <h2>By provider</h2>
      <ul className="usage-card-rows">
        {models.map((row) => {
          const { provider_name, model_name, in_progress: open } = row;
          const bar = models.length > 1 ? row[measure] : null;
          const unsettled = open?.amount[measure] ?? 0;
          return (
            <li key={row.key}>
              <ProviderMark cli={row.cli} />
              <span>
                <b>{provider_name}</b> {model_name}
                {open ? `, ${open.says}` : ""}
              </span>
              <strong>{row.used}</strong>
              {bar ? (
                <LimitBar
                  parts={{ spent: lengthOf(bar) - unsettled, in_progress: unsettled }}
                  limit={bar.of}
                  size="line"
                  aria-hidden
                />
              ) : null}
            </li>
          );
        })}
      </ul>
    </section>
  );
}

function Plans({ plans, now }: { plans: readonly PlanWindow[]; now: number }) {
  return (
    <section className="usage-card-part">
      <h2>Your plans</h2>
      <ul className="usage-card-plans">
        {plans.map(({ key, provider_name, cli, window, used, level }) => {
          const resets = resetsAt(window, now);
          return (
            <li key={key} title={provider_name}>
              <ProviderMark cli={cli} />
              <span>{window.name}</span>
              <LimitBar
                role="meter"
                aria-label={`${provider_name}, ${window.name}`}
                aria-valuemin={0}
                aria-valuemax={ALL_OF_IT}
                aria-valuenow={Math.min(window.used_percent, ALL_OF_IT)}
                aria-valuetext={[used, resets].filter(Boolean).join(". ")}
                parts={{ spent: window.used_percent }}
                limit={ALL_OF_IT}
                level={level}
                size="line"
              />
              <strong data-level={level}>
                <LevelMark level={level} />
                {used}
              </strong>
              {resets ? <small>{resets}</small> : null}
            </li>
          );
        })}
      </ul>
    </section>
  );
}
