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
import type { RunView, VisitsSign } from "../../protocol/generated";
import { Interruption } from "./Interruption";
import type { InboxCase } from "./inbox";

afterEach(cleanup);

const FAILED_4_TIMES: VisitsSign = {
  title: "Visited 4 times",
  total: 4,
  parts: [{ count: 4, mark: "failed", said: "failed every time" }],
};

function stopped(run: string, decision?: string): InboxCase {
  return {
    key: `${run}:${decision ?? ""}`,
    run: {
      id: run,
      workflow: "deliver",
      request: `Request of ${run}`,
      status: "stopped",
      failures: [
        { kind: "command", node: "upload", visit: 4, at: 9, exit_code: 7, sign: FAILED_4_TIMES },
      ],
    } as RunView,
    ...(decision ? { decision: { id: decision, node: "upload", kind: "failure" } } : {}),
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
  await user.click(screen.getByRole("link", { name: "1 failed. Review" }));
  expect(router.state.location.pathname).toBe("/runs/RUN1/decisions/FAILURE");
});

it("asks which one when there are several, and leads to a run that asks nothing", async () => {
  const { router, user } = await ring([stopped("RUN1", "FAILURE"), stopped("RUN2")]);
  const bell = screen.getByRole("button", { name: "2 runs: 1 failed, 1 stopped. Review" });
  expect(bell.textContent).toMatch(/^2/);
  await user.click(bell);
  await user.click(screen.getByRole("menuitem", { name: /Request of RUN2/ }));
  expect(router.state.location.pathname).toBe("/runs/RUN2");
});

it("shows the visits beside the step that failed, and says them aloud in words", async () => {
  const { user } = await ring([stopped("RUN1", "FAILURE"), stopped("RUN2", "OTHER")]);
  expect(screen.getByRole("status").textContent).toBe(
    Array(2)
      .fill("upload · Command failed · Exit 7 · visited 4 times: failed every time")
      .join(". "),
  );
  await user.click(screen.getByRole("button", { name: "2 failed. Review" }));
  const [first] = screen.getAllByRole("menuitem");
  expect(first?.querySelector(".visits-pill")?.textContent).toBe("4");
  expect(first?.textContent).toContain("Visited 4 times: failed every time");
  expect(first?.textContent).not.toMatch(/attempt/i);
});

it("opens the card of the visits of the run the keyboard is on", async () => {
  const { user } = await ring([stopped("RUN1", "FAILURE"), stopped("RUN2")]);
  await user.tab();
  await user.keyboard("{Enter}");
  expect(document.activeElement?.textContent).toContain("Request of RUN1");
  expect(document.querySelector(".count-card")?.textContent).toContain("failed every time");
  await user.keyboard("{ArrowDown}");
  expect(document.querySelector(".count-card")).toBeNull();
});

it("is not there while no run stopped on something", async () => {
  await ring([]);
  expect(screen.queryByRole("link")).toBeNull();
  expect(screen.getByRole("status").textContent).toBe("");
});
