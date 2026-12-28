// @vitest-environment jsdom
// What the Inbox says of a run that a limit of its project stopped: what was used, and when the
// limit has room again. Nobody raises that limit from here, so when is all there is to know.
//
// Reached by: `web/src/features/runs/limitWords.ts`.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { ActiveProjectProvider } from "../../lib/project";
import { yuntaClient } from "../../protocol/client";
import { type InitializeResult, PROTOCOL_VERSION } from "../../protocol/generated";
import { RealtimeProvider } from "../../protocol/queries";
import { momentCalled, SCRIPT } from "../runs/runWindowScript";
import { InboxPage } from "./InboxPage";

const HOUR = 3_600_000;

class IdleSocket {
  readyState = 1;
  onopen = null;
  onmessage = null;
  onerror = null;
  onclose = null;
  send() {}
  close() {}
}

async function open(now: number) {
  vi.setSystemTime(now);
  const { run } = momentCalled("stopped_at_the_limit_of_its_project");
  const initialized: InitializeResult = {
    protocol_version: PROTOCOL_VERSION,
    server_version: "0.1.0",
    capabilities: ["web"],
    role: "admin",
    actor_id: "ana",
  };
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue(initialized);
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
    if (method === "daemon.status") return { version: "0.1.0", live_runs: 0 } as never;
    if (method === "run.list") return { items: [run] } as never;
    return { items: [] } as never;
  });
  const router = createRouter({
    routeTree: createRootRoute({ component: () => <InboxPage /> }),
    history: createMemoryHistory({ initialEntries: ["/"] }),
  });
  await act(async () => {
    render(
      <QueryClientProvider client={new QueryClient()}>
        <ActiveProjectProvider>
          <RealtimeProvider wsFactory={() => new IdleSocket() as unknown as WebSocket}>
            <RouterProvider router={router as never} />
          </RealtimeProvider>
        </ActiveProjectProvider>
      </QueryClientProvider>,
    );
  });
  await screen.findByRole("heading", { name: "The project reached its daily limit" });
}

beforeEach(() => {
  vi.useFakeTimers({ toFake: ["Date"] });
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
});
afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

it("says when the limit of the project has room again", async () => {
  await open(SCRIPT.now);
  expect(
    screen.getByText("$50.20, over the project's limit of $50 a day. It starts again in 3 h."),
  ).toBeTruthy();
});

it("says that it has room once its day began again", async () => {
  await open(SCRIPT.now + 4 * HOUR);
  expect(screen.getByText(/a day\. It started again, so the run can go on\.$/)).toBeTruthy();
});
