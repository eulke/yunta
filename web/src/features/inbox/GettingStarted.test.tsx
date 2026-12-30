// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import {
  createMemoryHistory,
  createRootRoute,
  createRouter,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it } from "vitest";
import { queryKeys } from "../../protocol/queries";
import { GettingStarted } from "./GettingStarted";

afterEach(cleanup);

it.each([true, false])(
  "offers workflow creation only when the visitor can run (%s)",
  async (canRun) => {
    const client = new QueryClient();
    client.setQueryData(queryKeys.initialize, {
      role: canRun ? "runner" : "viewer",
      actor_id: "alice",
    });
    const router = createRouter({
      routeTree: createRootRoute({
        component: () => <GettingStarted firstVisit canRun={canRun} />,
      }),
      history: createMemoryHistory({ initialEntries: ["/"] }),
    });
    render(
      <QueryClientProvider client={client}>
        <RouterProvider router={router} />
      </QueryClientProvider>,
    );
    await screen.findByRole("region", { name: "Getting started" });
    const link = screen.queryByRole("link", { name: "Create your first workflow" });
    if (canRun) expect(link?.getAttribute("href")).toBe("/editor?create=true");
    else expect(link).toBeNull();
  },
);
