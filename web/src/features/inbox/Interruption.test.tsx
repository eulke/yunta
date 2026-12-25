// @vitest-environment jsdom
// The bell of the shell counts the runs that stopped on something, says them aloud once and leads
// each to the window of its run, at the decision that waits there.

import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, expect, it } from "vitest";
import type { RunView } from "../../protocol/generated";
import { Interruption } from "./Interruption";
import type { InboxCase } from "./inbox";

afterEach(cleanup);

function stopped(run: string, decision?: string): InboxCase {
  return {
    key: `${run}:${decision ?? ""}`,
    run: {
      id: run,
      workflow: "deliver",
      request: `Request of ${run}`,
      status: "stopped",
    } as RunView,
    ...(decision ? { decision: { id: decision, kind: "failure" } } : {}),
  } as InboxCase;
}

/** Shows the bell with `cases`. What it gives changes them, as another answer of the daemon does. */
async function ring(cases: InboxCase[]) {
  let shown = cases;
  const root = createRootRoute({ component: () => <Interruption cases={shown} live /> });
  const page = (path: string) =>
    createRoute({ getParentRoute: () => root, path, component: () => null });
  const router = createRouter({
    routeTree: root.addChildren([
      page("/"),
      page("/runs/$runId"),
      page("/runs/$runId/decisions/$decisionId"),
    ]),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  await act(async () => {
    render(<RouterProvider router={router} />);
  });
  const now = async (next: InboxCase[]) => {
    shown = next;
    await act(() => router.invalidate());
  };
  return { router, now, user: userEvent.setup() };
}

it("leads to the only one, at its decision", async () => {
  const { router, user } = await ring([stopped("RUN1", "FAILURE")]);
  await user.click(screen.getByRole("link", { name: "Review failures · 1" }));
  expect(router.state.location.pathname).toBe("/runs/RUN1/decisions/FAILURE");
});

it("asks which one when there are several, and leads to a run that asks nothing", async () => {
  const { router, user } = await ring([stopped("RUN1", "FAILURE"), stopped("RUN2")]);
  await user.click(screen.getByRole("button", { name: "Review failures · 2" }));
  await user.click(screen.getByRole("menuitem", { name: /Request of RUN2/ }));
  expect(router.state.location.pathname).toBe("/runs/RUN2");
});

it("is not there while no run stopped on something", async () => {
  await ring([]);
  expect(screen.queryByRole("link")).toBeNull();
  expect(screen.getByRole("status").textContent).toBe("");
});
