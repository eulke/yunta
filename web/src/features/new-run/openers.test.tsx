// @vitest-environment jsdom
// Every place that opens the New run screen leads to its one address and shows only to a person who
// may start a run. The window of a run leads there with the run to follow, and its script proves it.
//
// Reached by: `web/src/components/AppShell.tsx`, `web/src/components/CommandPalette.tsx`,
// `web/src/features/inbox`, `web/src/features/work/WorkPage.tsx`.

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
import type { InitializeResult } from "../../protocol/generated";
import { RealtimeProvider } from "../../protocol/queries";
import { InboxPage } from "../inbox/InboxPage";
import { WorkPage } from "../work/WorkPage";
import { ADMIN } from "./newRunApp";

class IdleSocket {
  readyState = 1;
  onopen = null;
  onmessage = null;
  onerror = null;
  onclose = null;
  send() {}
  close() {}
}

/** Opens the app at `at`. `/slow` is a page that never finishes loading. */
async function open(at: string, person: Partial<InitializeResult> = {}) {
  vi.spyOn(yuntaClient, "initialize").mockResolvedValue({ ...ADMIN, ...person });
  vi.spyOn(yuntaClient, "call").mockImplementation(async (method) => {
    if (method === "daemon.status") return { version: "0.1.0", live_runs: 0 } as never;
    if (method === "project.list") return { items: ["default=/code/payments-api"] } as never;
    if (method === "policy.status") return { policy: {} } as never;
    if (method === "provider.status") return [] as never;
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

async function expectScreen(router: Router) {
  await waitFor(() => expect(router.state.location.pathname).toBe("/new"));
  expect(router.state.location.search).toEqual({});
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
