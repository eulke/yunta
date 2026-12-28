// @vitest-environment jsdom
// What the web says of what a run used, over the cases the terminal and the desktop pass too. The
// amounts alone, which open the file, are read by the test of `web/src/lib/format.ts`, and what the
// control of a limit reads by the screen that has it.
//
// Reached by: `crates/testkit/data/usage_words.json`, `crates/render/src/usage.rs`,
// `web/src/components/UsageMeter.tsx`.

import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { cleanup, render } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { MeterAmount } from "../../components/UsageMeter";
import { formatLimit } from "../../lib/format";
import type {
  MeterLevel,
  ModelUsageView,
  ProviderQuotaView,
  SessionView,
  SpendLimit,
  StepUsageView,
  UsageView,
  Used,
} from "../../protocol/generated";
import * as usage from "./usageWords";

interface Words {
  readonly limits: readonly { readonly limit: SpendLimit; says: string; raised?: string }[];
  readonly used: readonly { readonly used: Used; readonly says: string }[];
  readonly usages: readonly {
    readonly when: string;
    readonly usage: Partial<UsageView>;
    readonly figure?: string;
    readonly against?: string;
    readonly parts: readonly usage.NamedAmount[];
    readonly who_pays?: string;
    readonly notes: readonly string[];
  }[];
  readonly models: readonly {
    readonly when: string;
    readonly models: readonly ModelUsageView[];
    readonly rows: readonly object[];
  }[];
  readonly steps: readonly {
    readonly when: string;
    readonly steps: StepUsageView[];
    readonly sessions: readonly (Pick<SessionView, "node" | "visit" | "model_name"> & {
      readonly used: Used;
    })[];
    readonly rows: readonly object[];
  }[];
  readonly plans: readonly {
    readonly when: string;
    readonly now: number;
    readonly models: ModelUsageView[];
    readonly quotas: ProviderQuotaView[];
    readonly shown: readonly { readonly level: MeterLevel }[];
  }[];
}

const data = join(dirname(fileURLToPath(import.meta.url)), "../../../../crates/testkit/data");
const words: Words = JSON.parse(readFileSync(join(data, "usage_words.json"), "utf8"));

afterEach(cleanup);

/** `value` without what says nothing, which the file leaves out. */
function said(value: object): object {
  return Object.fromEntries(Object.entries(value).filter(([, one]) => one !== null));
}

it.each(words.limits)("says what limits a run: $says", ({ limit, says, raised }) => {
  expect(formatLimit(limit) ?? "no limit").toBe(says);
  expect(usage.raisedSays(limit)).toBe(raised ?? null);
});

it.each(words.used)("says what was used in dollars where it has a price: $says", (one) => {
  expect(usage.usedSays(one.used)).toBe(one.says);
});

it.each(words.usages)("says what a run used when $when", (one) => {
  const view: UsageView = { models: [], steps: [], ...one.usage };
  const { meter } = view;
  if (meter) {
    const { container } = render(<MeterAmount of={meter} />);
    const amount = container.querySelector(".usage-amount")?.textContent;
    expect(amount).toBe([one.figure, one.against].filter(Boolean).join(" "));
  }
  expect(meter ? usage.partsOf(meter) : []).toEqual(one.parts);
  expect(usage.whoPays(view)).toBe(one.who_pays ?? null);
  expect(usage.notesOn(view)).toEqual(one.notes);
});

function bar({ says, of, parts, reader }: usage.Bar): object {
  return { says, of, parts: parts.map(said), reader };
}

it.each(words.models)("draws each model at the scale of the run when $when", (one) => {
  const rows = usage.byModel(one.models).map((row) =>
    said({
      model: row.model_name,
      sessions: row.sessions,
      used: row.used,
      in_progress: row.in_progress?.says ?? null,
      tokens: bar(row.tokens),
      cost: row.cost && bar(row.cost),
    }),
  );
  expect(rows).toEqual(one.rows);
});

it.each(words.steps)("draws each step against the one that used most when $when", (one) => {
  const nothing: Used = { cost: "0", tokens: 0 };
  const sessions = one.sessions.map(
    ({ used, ...session }) =>
      ({ ...session, accounting: { meter: { spent: used, in_progress: nothing } } }) as SessionView,
  );
  const rows = usage.byStep({ usage: { models: [], steps: one.steps }, sessions });
  expect(rows.map((row) => said({ ...row, bar: bar(row.bar) }))).toEqual(one.rows);
});

it.each(words.plans)("shows of the plans that $when", ({ models, quotas, now, shown }) => {
  const run = { usage: { models, steps: [] }, sessions: [] };
  const windows = usage.planWindows(run, { providers: quotas }, now);
  expect(
    windows.map(({ provider_name, window, used, level, reader }) => ({
      provider: provider_name,
      name: window.name,
      used,
      level,
      reader,
      ...(window.resets_at == null ? {} : { resets_at: window.resets_at }),
    })),
  ).toEqual(shown);
});
