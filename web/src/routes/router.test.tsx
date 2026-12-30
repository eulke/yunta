// @vitest-environment jsdom
// The links that a bridge writes in its tool open here what they name.
//
// Reached by: `crates/bridge/src/links.rs`.

import {
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
  Outlet,
  RouterProvider,
} from "@tanstack/react-router";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { router } from "./router";

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const RUN = "/runs/run-1";

it("opens the personal defaults for pull requests under Delivery", () => {
  const match = router
    .matchRoutes("/settings/delivery", router.options.parseSearch("?layer=person"))
    .at(-1);
  expect(match?.params).toEqual({ scope: "delivery" });
  expect(match?.search).toEqual({ layer: "person" });
});

it("keeps the project layer and the named agent profile when opening its fallbacks", () => {
  const match = router
    .matchRoutes(
      "/settings/execution",
      router.options.parseSearch("?layer=project&takes_over_from=code.review"),
    )
    .at(-1);
  expect(match?.params).toEqual({ scope: "execution" });
  expect(match?.search).toEqual({ layer: "project", takes_over_from: "code.review" });
});

it.each([
  ["the receipt of a run", RUN, "?record=receipt", { record: "receipt" }],
  ["the workflow builder", "/editor", "?create=true", { create: true }],
  ["a finished run in the workflow builder", "/editor", "?fromRun=001", { fromRun: "001" }],
  ["the catalog without creation", "/editor", "?create=false", { create: false }],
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

it("configures defaultErrorComponent and recovers when a route error resets", async () => {
  vi.spyOn(console, "error").mockImplementation(() => {});
  expect(router.options.defaultErrorComponent).toBeDefined();
  const DefaultError = router.options.defaultErrorComponent;
  if (!DefaultError) {
    throw new Error("defaultErrorComponent missing");
  }

  let shouldFail = true;
  const rootRoute = createRootRoute({ component: () => <Outlet /> });
  const boomRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/boom",
    component: () => {
      if (shouldFail) {
        throw new Error("Route render exploded");
      }
      return <p>Route healthy</p>;
    },
  });
  const inboxRoute = createRoute({
    getParentRoute: () => rootRoute,
    path: "/inbox",
    component: () => <p>Inbox</p>,
  });
  const testRouter = createRouter({
    routeTree: rootRoute.addChildren([boomRoute, inboxRoute]),
    defaultErrorComponent: DefaultError,
    history: createMemoryHistory({ initialEntries: ["/boom"] }),
  });

  render(<RouterProvider router={testRouter} />);

  await waitFor(() => {
    expect(screen.getByRole("heading", { name: "Something went wrong" })).toBeTruthy();
  });
  expect(screen.getByRole("alert").textContent).toContain("Route render exploded");

  shouldFail = false;
  fireEvent.click(screen.getByRole("button", { name: /retry/i }));
  await waitFor(() => {
    expect(screen.getByText("Route healthy")).toBeTruthy();
  });
});
