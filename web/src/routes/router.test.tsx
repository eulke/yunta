// @vitest-environment jsdom
// The links that a bridge writes on GitHub, in Jira and in Slack open here what they name.
//
// Reached by: `crates/client/src/bridge.rs`.

import { expect, it } from "vitest";
import { router } from "./router";

const RUN = "/runs/run-1";

it.each([
  ["the receipt of a run", RUN, "?record=receipt", { record: "receipt" }],
  ["the form that raises its limit", RUN, "?raise=limit", { raise: "limit" }],
  [
    "a decision at the lines of a place",
    `${RUN}/decisions/dec-1`,
    "?place=plan&lines=3-5",
    { place: "plan", lines: "3-5" },
  ],
])("opens %s", (_, path, query, shows) => {
  const last = router.matchRoutes(path, router.options.parseSearch(query)).at(-1);
  expect(last?.pathname).toBe(path);
  expect(last?.search).toEqual(shows);
});
