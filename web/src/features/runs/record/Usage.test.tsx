// @vitest-environment jsdom
// What a run spent, in its record. A price waits for the policy of the machine, which may hide it.
//
// Reached by: `web/src/protocol/queries.tsx`, `crates/protocol/src/views.rs`.

import { act, cleanup, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import type { SessionAccounting } from "../../../protocol/generated";
import {
  Layout,
  offScreen,
  onScreen,
  RUN_ADDRESS,
  RunDaemon,
  renderRunApp,
  settle,
} from "../runWindowApp";

beforeEach(() => vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true));
afterEach(() => {
  cleanup();
  offScreen();
});

function beside(name: string): string | null | undefined {
  const named = [...document.querySelectorAll(".run-facts dt")].find(
    ({ textContent }) => textContent === name,
  );
  return named?.nextElementSibling?.textContent;
}

it("shows no price and denies none until the policy of the machine is read", async () => {
  onScreen();
  new Layout();
  const daemon = new RunDaemon("building");
  renderRunApp(daemon, `${RUN_ADDRESS}?record=usage`);
  await settle();
  expect(beside("Cost")).toBe("Reading…");
  await act(async () => {
    const asked = daemon.next(({ method }) => method === "policy.status");
    asked.answer({ policy: { metrics_groups_deny: ["economics"] } });
  });
  await settle();
  expect(beside("Cost")).toBe("Not shown on this machine");
});

it("says of each session the model it ran and the one that answered there, and nothing else of it", async () => {
  onScreen();
  new Layout();
  const daemon = new RunDaemon("capping_on_sol");
  const accounting: SessionAccounting = {
    tokens: { uncached_input: 10, output: 5, cache_read: 0, cache_write: 0, weighted_tokens: 40 },
    turns: 1,
    repair_turns: 0,
    tool_calls: 0,
    tool_errors: 0,
    prompt_bytes: 9,
    in_flight_weighted: 0,
  };
  const stand_in = { model_name: "Opus 4.8", from: "Opus 5.6", because: "flagged" } as const;
  daemon.at.run.sessions = daemon.at.run.sessions.map((session, at) => ({
    ...session,
    accounting,
    ...(at === 0 ? { stand_in } : {}),
  }));
  renderRunApp(daemon, `${RUN_ADDRESS}?record=usage`);
  await settle();
  const usage = screen.getByRole("region", { name: "Usage by session" });
  const rows = [...usage.querySelectorAll("tbody tr")];
  const models = rows.map((row) => row.querySelector("td")?.textContent);
  expect(models).toEqual(["Opus 5.6 then Opus 4.8", "GPT 6.2 Sol · Medium", "Opus 5.6 · High"]);
  expect(usage.textContent).not.toContain("flagged");
});
