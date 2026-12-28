// @vitest-environment jsdom
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { PastLine } from "./PastUsage";

afterEach(cleanup);

const dollars = (amount: number) => ({ amount, says: `$${amount}` });
const tokens = (amount: number) => ({ amount, says: `${amount}M tokens` });

// Two labels in one place would cover each other.
it.each([
  ["each one", [2, 10, 20].map(dollars), ["$2", "$10", "$20"]],
  ["close ones together", [3, 4, 26].map(dollars), ["$3 and $4", "$26"]],
  ["the unit of close ones once", [2, 3, 27].map(tokens), ["2M and 3M tokens", "27M tokens"]],
  ["only the ends of many", [1, 5, 9, 20].map(dollars), ["$1", "$20"]],
  ["one range for many that are close", [8, 9, 9, 10].map(dollars), ["$8 to $10"]],
  ["once what they all used", [7, 7, 7, 7].map(dollars), ["$7"]],
])("names %s under the line of the past runs", (_, runs, labels) => {
  render(<PastLine runs={runs} limit={null} reader="What they used" />);
  const line = screen.getByRole("img", { name: "What they used" });
  expect([...line.querySelectorAll("span")].map((label) => label.textContent)).toEqual(labels);
});
