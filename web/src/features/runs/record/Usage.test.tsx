// @vitest-environment jsdom
// What a run spent, in its record. A price waits for the policy of the machine, which may hide it.
//
// Reached by: `web/src/protocol/queries.tsx`, `crates/protocol/src/views.rs`.

import { act, cleanup } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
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

/** What stands beside `name`. */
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
