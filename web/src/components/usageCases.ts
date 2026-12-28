// A meter in every state it can be in, as the daemon says it, for the tests of what draws one.

import type { Meter, Used } from "../protocol/generated";

type UsageState =
  | "nothing"
  | "normal"
  | "working"
  | "reserved"
  | "near"
  | "passed"
  | "no_limit"
  | "missing"
  | "unpriced"
  | "mixed"
  | "hidden"
  | "tokens";

const NOTHING: Used = { cost: "0", tokens: 0 };

function dollars(cost: string, tokens = 0): Used {
  return { cost, tokens };
}

const base = {
  in_progress: NOTHING,
  reserved: NOTHING,
  limit: { cost: "25" },
  measure: "cost",
  level: "clear",
} satisfies Partial<Meter>;

const METERS: Record<UsageState, Meter> = {
  nothing: {
    ...base,
    spent: NOTHING,
    percent: 0,
    bar: { spent: 0, in_progress: 0, reserved: 0, limit: 25_000_000 },
    amount: "$0.00 of $25",
    left: "$25 left",
    reader: "$0.00 of $25, $25 left",
  },
  normal: {
    ...base,
    spent: dollars("3.945", 2_203_007),
    percent: 15,
    bar: { spent: 3_945_000, in_progress: 0, reserved: 0, limit: 25_000_000 },
    amount: "$3.95 of $25",
    left: "$21.05 left",
    reader: "$3.95 of $25, $21.05 left",
  },
  working: {
    ...base,
    spent: dollars("8.5", 5_100_000),
    in_progress: dollars("2.64", 1_310_000),
    percent: 44,
    bar: { spent: 8_500_000, in_progress: 2_640_000, reserved: 0, limit: 25_000_000 },
    amount: "$11.14 of $25",
    left: "$13.86 left",
    reader: "$11.14 of $25, $2.64 of it in progress, $13.86 left",
  },
  reserved: {
    ...base,
    spent: dollars("8.5", 5_100_000),
    in_progress: dollars("2.64", 1_310_000),
    reserved: dollars("4"),
    percent: 44,
    bar: { spent: 8_500_000, in_progress: 2_640_000, reserved: 4_000_000, limit: 25_000_000 },
    amount: "$11.14 of $25",
    left: "$9.86 left",
    reader: "$11.14 of $25, $2.64 of it in progress, $4 reserved, $9.86 left",
  },
  near: {
    ...base,
    spent: dollars("16.75", 8_679_906),
    in_progress: dollars("5.56", 2_410_000),
    level: "near",
    percent: 89,
    bar: { spent: 16_750_000, in_progress: 5_560_000, reserved: 0, limit: 25_000_000 },
    amount: "$22.31 of $25",
    left: "$2.69 left",
    reader: "$22.31 of $25, $5.56 of it in progress, $2.69 left",
  },
  passed: {
    ...base,
    spent: dollars("26.445347", 12_204_310),
    level: "reached",
    percent: 105,
    bar: { spent: 26_445_347, in_progress: 0, reserved: 0, limit: 25_000_000 },
    amount: "$26.45 of $25",
    left: "$1.45 over",
    reader: "$26.45 of $25, $1.45 over",
  },
  no_limit: {
    ...base,
    limit: {},
    spent: dollars("3.945", 2_203_007),
    amount: "$3.95",
    reader: "$3.95",
  },
  missing: {
    ...base,
    limit: {},
    at_least: true,
    spent: dollars("26.445347", 12_204_310),
    amount: "at least $26.45",
    reader: "at least $26.45",
  },
  unpriced: {
    ...base,
    limit: {},
    measure: "tokens",
    spent: { cost: "0", tokens: 4_100_000, unpriced_tokens: 4_100_000 },
    amount: "4.10M tokens",
    aside: "no price",
    reader: "4.10M tokens, no price",
  },
  mixed: {
    ...base,
    limit: {},
    spent: { cost: "16.75", tokens: 10_779_906, unpriced_tokens: 2_100_000 },
    amount: "$16.75",
    aside: "+ 2.10M tokens",
    reader: "$16.75 and 2.10M tokens with no price",
  },
  hidden: {
    ...base,
    limit: {},
    measure: "tokens",
    spent: { cost: "0", tokens: 11_089_906 },
    level: "near",
    percent: 89,
    bar: { spent: 67, in_progress: 22, reserved: 0, limit: 100 },
    amount: "89% of its limit",
    reader: "89% of its limit",
  },
  tokens: {
    ...base,
    limit: { tokens: 40_000_000 },
    measure: "tokens",
    spent: dollars("3.945", 8_679_906),
    percent: 21,
    bar: { spent: 8_679_906, in_progress: 0, reserved: 0, limit: 40_000_000 },
    amount: "8.68M of 40M tokens",
    aside: "$3.95",
    left: "31.3M left",
    reader: "8.68M of 40M tokens, 31.3M left, $3.95",
  },
};

export function meterOf(state: UsageState): Meter {
  return METERS[state];
}
