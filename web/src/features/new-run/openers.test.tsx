// @vitest-environment jsdom
// Every place that opens the New run screen leads to its one address, with the run to correct when
// there is one, and shows only to a person who may start a run.
//
// Reached by: `web/src/components/AppShell.tsx`, `web/src/components/CommandPalette.tsx`,
// `web/src/features/inbox`, `web/src/features/runs/RunDetailPage.tsx`,
// `web/src/features/work/WorkPage.tsx`.

import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
  RouterProvider,
} from "@tanstack/react-router";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, it, vi } from "vitest";
import { AppShell } from "../../components/AppShell";
import { ActiveProjectProvider } from "../../lib/project";
import { ThemeProvider } from "../../lib/theme";
import { yuntaClient } from "../../protocol/client";
import type { InitializeResult, RunView } from "../../protocol/generated";
import { RealtimeProvider } from "../../protocol/queries";
import { CaseDialog } from "../inbox/CaseDialog";
import { InboxPage } from "../inbox/InboxPage";
import { RunDetailPage } from "../runs/RunDetailPage";
import { WorkPage } from "../work/WorkPage";
import { ADMIN } from "./newRunApp";

const STOPPED = {
  id: "01JSTOPPED0000000000000001",
  workflow: "tidy",
  request: "Round refunds",
  status: "stopped",
  revision: 3,
  base_sha: "abc1234",
  head_commit: "abc1234",
  route: { nodes: [], stops: [] },
  decisions: [],
  delivery: [],
  findings: [],
  sessions: [],
  tasks: [],
  trees: [],
  usage: {
    cache_hit_rate: 0,
    cap: 100,
    weighted_tokens: 1,
    tokens: { uncached_input: 1, output: 0, cache_read: 0, cache_write: 0, weighted_tokens: 1 },
  },
} as unknown as RunView;

class IdleSocket {
  readyState = 1;
  onopen = null;
  onmessage = null;
  onerror = null;
  onclose = null;
  send() {}
  close() {}
}

const closed = vi.fn();

/** Opens the app at `at`. `/slow` is a page that never finishes loading. */
async function open(at: string, person: Partial<InitializeResult> = {}, runs: RunView[] = []) {
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue({ ...ADMIN, ...person });
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
    if (method === "daemon.status") return { version: "0.1.0", live_runs: 0 } as never;
    if (method === "policy.status") return { policy: {} } as never;
    if (method === "provider.status") return [] as never;
    if (method === "run.get") return STOPPED as never;
    if (method === "run.list") return { items: runs } as never;
    if (method === "workflow.graph") return { workflow: "tidy", nodes: [], edges: [] } as never;
    return { items: [] } as never;
  });
  const rootRoute = createRootRoute({
    component: () => (
      <AppShell>
        <Outlet />
      </AppShell>
    ),
  });
  const route = (path: string, component: () => React.ReactNode, loader?: () => unknown) =>
    createRoute({
      getParentRoute: () => rootRoute,
      path,
      component,
      ...(loader ? { loader } : {}),
    });
  const router = createRouter({
    routeTree: rootRoute.addChildren([
      route("/new", () => <p>New run screen</p>),
      route("/work", () => <WorkPage search={{}} />),
      route("/inbox", () => <InboxPage />),
      route("/runs/$runId", () => <RunDetailPage runId={STOPPED.id} tab="map" />),
      route("/case", () => (
        <CaseDialog
          item={{ run: STOPPED, key: "case" }}
          live
          cases={[]}
          choose={() => {}}
          close={closed}
        />
      )),
      route(
        "/slow",
        () => null,
        () => new Promise(() => {}),
      ),
    ]),
    history: createMemoryHistory({ initialEntries: [at] }),
  });
  render(
    <ThemeProvider>
      <ActiveProjectProvider>
        <QueryClientProvider
          client={new QueryClient({ defaultOptions: { queries: { retry: false } } })}
        >
          <RealtimeProvider wsFactory={() => new IdleSocket() as unknown as WebSocket}>
            <RouterProvider router={router} />
          </RealtimeProvider>
        </QueryClientProvider>
      </ActiveProjectProvider>
    </ThemeProvider>,
  );
  return router;
}

type Router = Awaited<ReturnType<typeof open>>;

async function expectScreen(router: Router, search: object = {}) {
  await waitFor(() => expect(router.state.location.pathname).toBe("/new"));
  expect(router.state.location.search).toEqual(search);
  expect(await screen.findByText("New run screen")).toBeTruthy();
}

beforeEach(() => {
  window.localStorage.clear();
  Element.prototype.scrollIntoView = () => {};
  (globalThis as unknown as { ResizeObserver: unknown }).ResizeObserver = class {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
});
afterEach(() => {
  cleanup();
  closed.mockReset();
  vi.restoreAllMocks();
});

it("opens from the header, which marks it as the page on screen until the next one is", async () => {
  const router = await open("/inbox");
  fireEvent.click(await screen.findByRole("link", { name: "New run" }));
  await expectScreen(router);
  const link = () => screen.getByRole("link", { name: "New run" });
  expect(link().getAttribute("aria-current")).toBe("page");
  // The layout of the page on screen stays while another one loads.
  act(() => void router.navigate({ to: "/slow" as never }));
  await waitFor(() => expect(router.state.location.pathname).toBe("/slow"));
  expect(link().getAttribute("aria-current")).toBe("page");
});

it("opens from the commands of a person who may start a run, and of nobody else", async () => {
  const router = await open("/inbox");
  await screen.findByRole("link", { name: "New run" });
  fireEvent.keyDown(document.body, { key: "k", metaKey: true });
  fireEvent.click(await screen.findByRole("option", { name: /New run/ }));
  await expectScreen(router);
  cleanup();

  await open("/inbox", { role: "viewer" });
  await screen.findByText(/Read-only/);
  fireEvent.keyDown(document.body, { key: "k", metaKey: true });
  await screen.findByRole("option", { name: /Inbox/ });
  expect(screen.queryByRole("option", { name: /New run/ })).toBeNull();
  expect(screen.queryByRole("link", { name: "New run" })).toBeNull();
});

it("opens from the runs", async () => {
  const router = await open("/work");
  fireEvent.click(await screen.findByRole("button", { name: "New run" }));
  await expectScreen(router);
});

it("opens from the first steps of a person with no run", async () => {
  const router = await open("/inbox");
  fireEvent.click(await screen.findByRole("button", { name: /My repository/ }));
  fireEvent.click(await screen.findByRole("button", { name: "Choose a workflow" }));
  await expectScreen(router);
});

it("opens from a stopped run as its correction", async () => {
  const router = await open(`/runs/${STOPPED.id}`);
  fireEvent.click(await screen.findByRole("button", { name: "Prepare correction" }));
  await expectScreen(router, { corrects: STOPPED.id });
});

it("opens from the case of a stopped run as its correction, and closes the case", async () => {
  const router = await open("/case");
  const prepare = await screen.findByRole<HTMLButtonElement>("button", {
    name: "Prepare correction",
  });
  await waitFor(() => expect(prepare.disabled).toBe(false));
  fireEvent.click(prepare);
  await expectScreen(router, { corrects: STOPPED.id });
  expect(closed).toHaveBeenCalledOnce();
});
